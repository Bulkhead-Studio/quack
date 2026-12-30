// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Studio-clean bidirectional audio gate for `Phase::Listening`, plus bounded `.qturn`
//! mid-thought pause holding so natural compound pauses (`650–850 ms`) survive realtime
//! provider `server_vad` without adding latency to finished utterances.

use std::collections::VecDeque;

use audio::CaptureFrame;

/// Rolling pre-speech raw PCM pre-roll (`16 × 20 ms = 320 ms`) buffered while
/// [`ListeningAudioGate`] sends digital silence (`0i16`) during pre-speech ambient noise.
pub(crate) const PRE_SPEECH_PREROLL_FRAMES: usize = 16;
/// Extended pre-roll ceiling (`32 × 20 ms = 640 ms`) when `push_wake_preroll` supplies up to
/// 28 frames (`560 ms`) of WhisperWake chatter-backoff pre-roll plus `PRE_SPEECH_WARMUP_FRAMES`
/// (`3` frames = `60 ms`), so opening post-wake command syllables never get truncated.
pub(crate) const WAKE_PREROLL_MAX_FRAMES: usize = 32;
/// Minimum contiguous unvoiced silence valley (`7 × 20 ms = 140 ms`, matching `room_vad::phrase_frames`'s
/// `> 120 ms` syllable-separation rule) inside a wake pre-roll ring that separates stale `"Hey Quack"`
/// audio from the post-wake command. Zero-pause commands (`"Hey Quack what time is it"`) have no
/// `>= 140 ms` valley and flush intact.
pub(crate) const WAKE_PREROLL_SILENCE_VALLEY_FRAMES: usize = 7;
/// Quiet room lead-in (`8 × 20 ms = 160 ms`) retained immediately ahead of post-wake command onset
/// after stripping stale wake-word audio before a silence valley, preserving soft opening Hebrew
/// prefixes (`ת־/ש־/ל־/ב־`) without replaying `"Quack"` or `640 ms` of dead air.
pub(crate) const WAKE_PREROLL_LEAD_IN_FRAMES: usize = 8;
/// Speech-vs-silence energy margin (`+4.5 dB` above post-AGC2 `noise_floor_dbfs`, floored at
/// `-52.0 dBFS` so soft 3 m opening consonants stay preserved in quiet rooms while busy rooms
/// remain anchored above their true post-AGC2 idle floor) used to detect the silence valley inside
/// `wake_preroll`.
pub(crate) const WAKE_PREROLL_SPEECH_MARGIN_DB: f32 = 4.5;
pub(crate) const WAKE_PREROLL_MIN_SPEECH_DBFS: f32 = -52.0;
/// Initial frames (`3 × 20 ms = 60 ms`) after `reset()` kept in the pre-roll ring before
/// pre-speech onset unlocking, matching `WakeVadGate` so `earshot` GRU cold-start never leaks
/// noise while real speech at `t=0` is preserved in the `320 ms` ring and flushed intact.
pub(crate) const PRE_SPEECH_WARMUP_FRAMES: usize = 3;
/// Extended pre-speech warmup (`9 × 20 ms = 180 ms`) when a hands-free wake chime plays: covers
/// speaker-to-mic delay (`~40 ms`) plus the cold-AEC3 chime attack clamp (`~140 ms`) while
/// preserving all frames in the rolling pre-roll ring so continuous speech flushes from `t=0`
/// intact while trailing `"Quack"` syllables + chime clamp cannot flush `"Hey Quack"` prematurely
/// ahead of a short post-wake breath pause.
pub(crate) const WAKE_CHIME_WARMUP_FRAMES: usize = 9;
/// Pre-roll ceiling when wake chime warmup is armed (`28` wake pre-roll + `9` warmup + `1` slack).
pub(crate) const WAKE_CHIME_PREROLL_MAX_FRAMES: usize = 38;
/// Minimum voiced frames (`3 × 20 ms = 60 ms`) observed during `WAKE_CHIME_WARMUP_FRAMES` that
/// prove a crisp short command (e.g. `"stop"`) was spoken inside the 180 ms warmup window and must
/// unlock immediately on warmup expiry instead of being dropped as dead air, while rejecting a
/// 1-frame trailing `"Quack"` syllable or `-35..-40 dBFS` residual chime attack.
pub(crate) const WAKE_CHIME_WARMUP_SHORT_COMMAND_FRAMES: usize = 3;
/// Minimum post-AGC2 RMS level (dBFS) and SNR margin (dB) required for a frame inside the 180 ms
/// wake-chime warmup to count toward `WAKE_CHIME_WARMUP_SHORT_COMMAND_FRAMES`, rejecting `-35..-40 dBFS`
/// residual chime attack while admitting real post-AGC2 near/mid-field speech (`-28..-14 dBFS`).
pub(crate) const WAKE_CHIME_WARMUP_SHORT_COMMAND_MIN_RMS_DBFS: f32 = -32.0;
pub(crate) const WAKE_CHIME_WARMUP_SHORT_COMMAND_MARGIN_DB: f32 = 8.0;
/// Sustained neural-VAD speech duration (ms) required before [`ListeningAudioGate`] arms
/// trailing post-speech noise-floor zeroing for the current `Listening` sub-turn.
pub(crate) const POST_SPEECH_CONFIRM_MS: u32 = 120;
/// Number of consecutive `20 ms` non-speech frames (`28 × 20 ms = 560 ms`) passed raw after
/// confirmed speech before [`ListeningAudioGate`] switches room noise to comfort noise when
/// trailing audio has borderline voice probability or energy (`prob >= 0.20` or `rms > floor + 3 dB`).
pub(crate) const POST_SPEECH_HOLD_FRAMES: usize = 28;
/// Shorter post-speech raw hold (`18 × 20 ms = 360 ms`) in noisy rooms (`noise_floor > -42 dBFS`)
/// when consecutive trailing frames are unambiguous steady ambient noise
/// (`!chunk_voiced && prob < 0.20 && rms <= noise_floor + 3 dB`), cutting 200 ms of noisy-kitchen
/// EOS drag while keeping a 760 ms spoken-correction pause strictly below the 450 ms downstream
/// server-VAD cutoff (`760 - (64 + 360) = 336 ms`) and leaving quiet rooms at the full 560 ms hold.
pub(crate) const POST_SPEECH_FAST_GATE_MIN_NOISE_FLOOR_DBFS: f32 = -42.0;
pub(crate) const POST_SPEECH_FAST_GATE_NOISE_FRAMES: usize = 18;
pub(crate) const POST_SPEECH_FAST_GATE_MAX_PROB: f32 = 0.20;
pub(crate) const POST_SPEECH_FAST_GATE_MARGIN_DB: f32 = 3.0;
/// Shorter trailing raw hold (`10 × 20 ms = 200 ms`) for unconfirmed (`< 120 ms`) transients
/// before re-arming pre-speech digital silence (`0i16`).
pub(crate) const UNCONFIRMED_TRAILING_HOLD_FRAMES: usize = 10;
/// Raw rolling lookback (`7 × 20 ms = 140 ms`) flushed when the speaker resumes talking after
/// [`ListeningAudioGate`] has gated room noise or held a `.qturn` pause so soft Hebrew prefixes
/// (`ת־/ש־/ל־/ב־`) and Russian fricatives are preserved intact.
pub(crate) const POST_SPEECH_LOOKBACK_FRAMES: usize = 7;
/// Ultra-low triangular-dithered comfort-noise peak (`±8` PCM16 ≈ `-75 dBFS`) emitted during
/// `PostSpeechGated` instead of abrupt `0i16` digital cliffs.
pub(crate) const COMFORT_NOISE_PEAK: i16 = 8;
/// Smooth fade-in length (`128` samples = `8 ms` at 16 kHz) applied to the leading edge of the
/// first flushed lookback/pre-roll frame when transitioning out of gated silence.
pub(crate) const EDGE_FADE_IN_SAMPLES: usize = 128;
/// Trailing unvoiced 20 ms frames (`5 * 20 ms = 100 ms`) after confirmed speech that mark
/// local neural-VAD end-of-speech (`local_vad_eos_ms`) before the server VAD can end the turn
/// and `QuackVoiceThinking` resets the gate.
pub(crate) const LOCAL_VAD_EOS_UNVOICED_FRAMES: usize = 5;
/// Allow a full second of confirmed-speech silence before using the local endpoint fallback.
pub(crate) const LOCAL_VAD_COMMIT_UNVOICED_FRAMES: usize =
    quack_agent::voice::room::LOCAL_COMMIT_SILENCE_MS.div_ceil(20) as usize;
/// Hard cap on `.qturn` pause-hold extensions per listening turn so ambient chatter can never
/// chain holds indefinitely.
pub(crate) const MAX_QTURN_HOLDS_PER_TURN: u8 = 2;
/// Short comfort-noise tail (`12 × 20 ms = 240 ms`) emitted when a false-positive `.qturn`
/// pause-hold expires without resumed speech so downstream `server_vad` closes promptly.
pub(crate) const QTURN_HOLD_EXPIRY_CNG_FRAMES: usize = 12;

#[derive(Debug)]
pub(crate) enum ListeningGateOutput {
    Raw,
    Zeroed(CaptureFrame),
    FlushWithPreRoll(Vec<CaptureFrame>),
    /// Active `.qturn` mid-thought pause hold: pause sending silent frames to downstream
    /// `server_vad` while buffering rolling `140 ms` lookback locally.
    HoldSilence,
    /// A `.qturn` pause hold expired without resumed speech; flush a bounded comfort-noise
    /// release burst so downstream `server_vad` closes cleanly.
    FlushHeldSilence(Vec<CaptureFrame>),
}

#[derive(Debug)]
pub(crate) enum ListeningGateState {
    PreSpeechBuffering {
        warmup_remaining: usize,
        warmup_voiced_frames: usize,
        warmup_saw_unvoiced: bool,
        chime_warmup_armed: bool,
        preroll: VecDeque<CaptureFrame>,
        preroll_cap: usize,
        has_wake_preroll: bool,
        last_noise_floor_dbfs: f32,
    },
    UnconfirmedTransient {
        trailing_nonspeech: usize,
        rearm_preroll: VecDeque<CaptureFrame>,
    },
    SpeechConfirmed {
        trailing_nonspeech: usize,
        unambiguous_noise_frames: usize,
        locally_confirmed: bool,
    },
    /// Bounded `.qturn`-triggered pause hold bridging mid-thought pauses (`650–850 ms`) without
    /// letting downstream `server_vad` cut the speaker off.
    PauseHold {
        lookback: VecDeque<CaptureFrame>,
        cng_state: u64,
        held_frames: usize,
        max_hold_frames: usize,
        trailing_nonspeech_at_enter: usize,
        locally_confirmed: bool,
    },
    PostSpeechGated {
        lookback: VecDeque<CaptureFrame>,
        cng_state: u64,
        trailing_nonspeech: usize,
        locally_confirmed: bool,
        local_commit_emitted: bool,
    },
}

/// Studio-clean bidirectional audio gate for `Phase::Listening` in noisy rooms
/// (`-32..-38 dBFS` kitchen/hood/TV) with optional `.qturn` mid-thought pause holding.
#[derive(Debug)]
pub(crate) struct ListeningAudioGate {
    pub(crate) state: ListeningGateState,
    qturn_holds_used: u8,
    active_turn_probe_seq: Option<u64>,
    /// True only while the current post-speech/active utterance has accumulated fresh local
    /// sustained speech (`>= POST_SPEECH_CONFIRM_MS` or explicit local confirmation). Cleared
    /// upon entering `PostSpeechGated` so a later short transient cannot inherit confirmation.
    fresh_confirmed_speech: bool,
}

impl Default for ListeningAudioGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ListeningAudioGate {
    pub(crate) fn new() -> Self {
        Self {
            state: ListeningGateState::PreSpeechBuffering {
                warmup_remaining: PRE_SPEECH_WARMUP_FRAMES,
                warmup_voiced_frames: 0,
                warmup_saw_unvoiced: false,
                chime_warmup_armed: false,
                preroll: VecDeque::with_capacity(PRE_SPEECH_PREROLL_FRAMES),
                preroll_cap: PRE_SPEECH_PREROLL_FRAMES,
                has_wake_preroll: false,
                last_noise_floor_dbfs: f32::NEG_INFINITY,
            },
            qturn_holds_used: 0,
            active_turn_probe_seq: None,
            fresh_confirmed_speech: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// Extend `PreSpeechBuffering` warmup across a hands-free wake chime's speaker-to-mic delay
    /// and cold-AEC3 transient clamp while keeping every captured frame in the pre-roll ring.
    pub(crate) fn arm_wake_chime_warmup(&mut self) {
        if let ListeningGateState::PreSpeechBuffering {
            warmup_remaining,
            chime_warmup_armed,
            preroll_cap,
            ..
        } = &mut self.state
        {
            *warmup_remaining = (*warmup_remaining).max(WAKE_CHIME_WARMUP_FRAMES);
            *chime_warmup_armed = true;
            *preroll_cap = (*preroll_cap).max(WAKE_CHIME_PREROLL_MAX_FRAMES);
        }
    }

    /// Hold trailing wake audio inside `PreSpeechBuffering` without emitting raw `"Quack"` PCM
    /// before post-wake speech opens the gate. Raises the ring ceiling to at least
    /// `WAKE_PREROLL_MAX_FRAMES` (`32` frames = `640 ms`) so WhisperWake's `28`-frame (`560 ms`)
    /// pre-roll plus warmup survives intact.
    pub(crate) fn push_wake_preroll(&mut self, frame: &CaptureFrame) {
        if let ListeningGateState::PreSpeechBuffering {
            preroll,
            preroll_cap,
            has_wake_preroll,
            ..
        } = &mut self.state
        {
            *preroll_cap = (*preroll_cap).max(WAKE_PREROLL_MAX_FRAMES);
            *has_wake_preroll = true;
            Self::push_ring(preroll, frame, *preroll_cap);
        }
    }

    pub(crate) fn is_speech_seen(&self) -> bool {
        !matches!(self.state, ListeningGateState::PreSpeechBuffering { .. })
    }

    /// True only when local neural VAD has confirmed sustained human speech (`>= 120 ms` in
    /// initial listening or confirmed follow-up speech), excluding silence, `< 120 ms` clinks,
    /// and uncorroborated server-only activity notices.
    pub(crate) fn is_locally_confirmed(&self) -> bool {
        match &self.state {
            ListeningGateState::SpeechConfirmed { locally_confirmed, .. }
            | ListeningGateState::PauseHold { locally_confirmed, .. }
            | ListeningGateState::PostSpeechGated { locally_confirmed, .. } => *locally_confirmed,
            _ => false,
        }
    }

    /// True only when the utterance that just reached EOS accumulated fresh local confirmation
    /// (`>= POST_SPEECH_CONFIRM_MS`), preventing a short transient after an earlier utterance
    /// from renewing `LocalEosIdleGrace`.
    pub(crate) fn is_freshly_locally_confirmed(&self) -> bool {
        self.fresh_confirmed_speech && self.is_locally_confirmed()
    }

    #[cfg(test)]
    pub(crate) fn is_post_speech_gated(&self) -> bool {
        matches!(self.state, ListeningGateState::PostSpeechGated { .. })
    }

    pub(crate) fn is_pause_held(&self) -> bool {
        matches!(self.state, ListeningGateState::PauseHold { .. })
    }

    pub(crate) fn trailing_nonspeech_after_speech(&self) -> Option<usize> {
        match &self.state {
            ListeningGateState::SpeechConfirmed { trailing_nonspeech, .. }
            | ListeningGateState::PostSpeechGated { trailing_nonspeech, .. } => {
                Some(*trailing_nonspeech)
            }
            ListeningGateState::PauseHold {
                trailing_nonspeech_at_enter,
                ..
            } => Some(*trailing_nonspeech_at_enter),
            _ => None,
        }
    }

    /// Records the sequence ID of an in-flight `.qturn` pause request for the current pause.
    pub(crate) fn arm_turn_probe_seq(&mut self, seq: u64) {
        self.active_turn_probe_seq = Some(seq);
    }

    /// Clears any pending `.qturn` pause request (e.g. when speech resumes).
    pub(crate) fn clear_turn_probe_seq(&mut self) {
        self.active_turn_probe_seq = None;
    }

    /// Applies an arriving `.qturn` verdict iff `seq` still matches the active pause and
    /// `verdict.should_hold` is true, returning `true` if `PauseHold` was engaged.
    pub(crate) fn apply_turn_probe_verdict(
        &mut self,
        seq: u64,
        verdict: wakeword::TurnProbeVerdict,
    ) -> bool {
        if self.active_turn_probe_seq != Some(seq) {
            return false;
        }
        self.active_turn_probe_seq = None;
        if !verdict.should_hold {
            return false;
        }
        self.engage_qturn_pause_hold(verdict.max_hold_ms)
    }

    /// Engages a bounded `.qturn` mid-thought pause hold if the gate is currently inside a
    /// post-speech pause (`SpeechConfirmed` with `trailing_nonspeech > 0`) and under the
    /// per-turn hold cap (`MAX_QTURN_HOLDS_PER_TURN = 2`).
    pub(crate) fn engage_qturn_pause_hold(&mut self, max_hold_ms: u32) -> bool {
        if self.qturn_holds_used >= MAX_QTURN_HOLDS_PER_TURN {
            return false;
        }
        let ListeningGateState::SpeechConfirmed {
            trailing_nonspeech,
            locally_confirmed,
            ..
        } = self.state
        else {
            return false;
        };
        if trailing_nonspeech == 0 {
            return false;
        }
        let clamped_ms = max_hold_ms.clamp(wakeword::QTURN_MIN_HOLD_MS, wakeword::QTURN_MAX_HOLD_MS);
        let max_hold_frames = (clamped_ms.div_ceil(20) as usize).max(1);
        self.qturn_holds_used = self.qturn_holds_used.saturating_add(1);
        self.state = ListeningGateState::PauseHold {
            lookback: VecDeque::with_capacity(POST_SPEECH_LOOKBACK_FRAMES),
            cng_state: 0x51a7_c0de_2026_u64 ^ u64::from(self.qturn_holds_used),
            held_frames: 0,
            max_hold_frames,
            trailing_nonspeech_at_enter: trailing_nonspeech,
            locally_confirmed,
        };
        true
    }

    /// Returns `true` exactly once when post-speech confirmed silence reaches or crosses
    /// `LOCAL_VAD_COMMIT_UNVOICED_FRAMES` (`1,000 ms`). Never fires during an active `PauseHold`.
    pub(crate) fn take_local_commit_boundary(&mut self) -> bool {
        if let ListeningGateState::PostSpeechGated {
            trailing_nonspeech,
            locally_confirmed,
            local_commit_emitted,
            ..
        } = &mut self.state
            && *locally_confirmed
            && !*local_commit_emitted
            && *trailing_nonspeech >= LOCAL_VAD_COMMIT_UNVOICED_FRAMES
        {
            *local_commit_emitted = true;
            return true;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn reached_local_commit_boundary(&self) -> bool {
        matches!(
            self.state,
            ListeningGateState::PostSpeechGated {
                trailing_nonspeech: LOCAL_VAD_COMMIT_UNVOICED_FRAMES,
                locally_confirmed: true,
                ..
            }
        )
    }

    pub(crate) fn mark_speech_seen(&mut self, locally_confirmed: bool) -> Vec<CaptureFrame> {
        if locally_confirmed {
            self.fresh_confirmed_speech = true;
        }
        match &mut self.state {
            ListeningGateState::PreSpeechBuffering {
                preroll,
                has_wake_preroll,
                last_noise_floor_dbfs,
                ..
            } => {
                let wake = *has_wake_preroll;
                let floor = *last_noise_floor_dbfs;
                let flushed =
                    Self::finalize_pre_speech_flush(preroll.drain(..).collect(), wake, floor);
                self.state = ListeningGateState::SpeechConfirmed {
                    trailing_nonspeech: 0,
                    unambiguous_noise_frames: 0,
                    locally_confirmed,
                };
                flushed
            }
            ListeningGateState::UnconfirmedTransient { .. } => {
                self.state = ListeningGateState::SpeechConfirmed {
                    trailing_nonspeech: 0,
                    unambiguous_noise_frames: 0,
                    locally_confirmed,
                };
                Vec::new()
            }
            ListeningGateState::SpeechConfirmed {
                locally_confirmed: confirmed,
                ..
            } => {
                *confirmed |= locally_confirmed;
                Vec::new()
            }
            // Never yank an active PauseHold or PostSpeechGated back open on a late server ASR delta.
            ListeningGateState::PauseHold { .. } | ListeningGateState::PostSpeechGated { .. } => {
                Vec::new()
            }
        }
    }

    fn zero_frame_like(frame: &CaptureFrame) -> CaptureFrame {
        let zeros = vec![0i16; frame.samples.len()];
        CaptureFrame {
            level: audio::Level::of(&zeros),
            samples: zeros.into(),
            index: frame.index,
        }
    }

    #[inline]
    fn next_cng_sample(state: &mut u64) -> i16 {
        let mut step = || -> i32 {
            *state ^= *state >> 12;
            *state ^= *state << 25;
            *state ^= *state >> 27;
            let raw = (*state).wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56;
            (raw as i32) - 128
        };
        let tri = (step() + step()) * i32::from(COMFORT_NOISE_PEAK) / 256;
        tri.clamp(-i32::from(COMFORT_NOISE_PEAK), i32::from(COMFORT_NOISE_PEAK)) as i16
    }

    fn comfort_noise_frame_like(
        frame: &CaptureFrame,
        cng_state: &mut u64,
        fade_from_raw: bool,
    ) -> CaptureFrame {
        let n = frame.samples.len();
        let mut out = Vec::with_capacity(n);
        let denom = n.saturating_sub(1).max(1) as f32;
        for (i, &raw) in frame.samples.iter().enumerate() {
            let cng = Self::next_cng_sample(cng_state);
            let sample = if fade_from_raw {
                let t = i as f32 / denom;
                let w = 0.5 * (1.0 + (std::f32::consts::PI * t).cos());
                (raw as f32 * w + cng as f32 * (1.0 - w))
                    .round()
                    .clamp(-32768.0, 32767.0) as i16
            } else {
                cng
            };
            out.push(sample);
        }
        CaptureFrame {
            level: audio::Level::of(&out),
            samples: out.into(),
            index: frame.index,
        }
    }

    fn apply_edge_fade_in(flushed: &mut [CaptureFrame]) {
        let Some(first) = flushed.first_mut() else {
            return;
        };
        let n = first.samples.len().min(EDGE_FADE_IN_SAMPLES);
        if n <= 1 {
            return;
        }
        let mut samples = first.samples.to_vec();
        let denom = (n - 1) as f32;
        for (i, s) in samples.iter_mut().take(n).enumerate() {
            let t = i as f32 / denom;
            let gain = 0.5 * (1.0 - (std::f32::consts::PI * t).cos());
            *s = (*s as f32 * gain).round().clamp(-32768.0, 32767.0) as i16;
        }
        first.level = audio::Level::of(&samples);
        first.samples = samples.into();
    }

    fn push_ring(ring: &mut VecDeque<CaptureFrame>, frame: &CaptureFrame, cap: usize) {
        if ring.len() >= cap {
            ring.pop_front();
        }
        ring.push_back(frame.clone());
    }

    pub(crate) fn trim_wake_preroll(
        preroll: Vec<CaptureFrame>,
        noise_floor_dbfs: f32,
    ) -> Vec<CaptureFrame> {
        if preroll.len() <= WAKE_PREROLL_LEAD_IN_FRAMES {
            return preroll;
        }
        let speech_thr = if noise_floor_dbfs.is_finite() {
            (noise_floor_dbfs + WAKE_PREROLL_SPEECH_MARGIN_DB).max(WAKE_PREROLL_MIN_SPEECH_DBFS)
        } else {
            WAKE_PREROLL_MIN_SPEECH_DBFS
        };
        let voiced =
            |f: &CaptureFrame| f.level.rms_dbfs.is_finite() && f.level.rms_dbfs >= speech_thr;
        let mut i = preroll.len();
        while i > 0 {
            while i > 0 && voiced(&preroll[i - 1]) {
                i -= 1;
            }
            let sil_end = i;
            while i > 0 && !voiced(&preroll[i - 1]) {
                i -= 1;
            }
            let sil_len = sil_end - i;
            if sil_len >= WAKE_PREROLL_SILENCE_VALLEY_FRAMES {
                let cut = i.max(sil_end.saturating_sub(WAKE_PREROLL_LEAD_IN_FRAMES));
                return preroll.into_iter().skip(cut).collect();
            }
        }
        preroll
    }

    fn finalize_pre_speech_flush(
        preroll: Vec<CaptureFrame>,
        has_wake_preroll: bool,
        noise_floor_dbfs: f32,
    ) -> Vec<CaptureFrame> {
        let mut flushed = if has_wake_preroll {
            Self::trim_wake_preroll(preroll, noise_floor_dbfs)
        } else {
            preroll
        };
        Self::apply_edge_fade_in(&mut flushed);
        flushed
    }

    fn flush_or_raw(flushed: Vec<CaptureFrame>) -> ListeningGateOutput {
        if flushed.is_empty() {
            ListeningGateOutput::Raw
        } else {
            ListeningGateOutput::FlushWithPreRoll(flushed)
        }
    }

    #[cfg(test)]
    pub(crate) fn process(
        &mut self,
        frame: &CaptureFrame,
        update: audio::VadFrameUpdate,
    ) -> ListeningGateOutput {
        self.process_with_noise_floor(frame, update, update.voice_active, f32::NEG_INFINITY)
    }

    pub(crate) fn process_with_noise_floor(
        &mut self,
        frame: &CaptureFrame,
        update: audio::VadFrameUpdate,
        chunk_voiced: bool,
        noise_floor_dbfs: f32,
    ) -> ListeningGateOutput {
        match &mut self.state {
            ListeningGateState::PreSpeechBuffering {
                warmup_remaining,
                warmup_voiced_frames,
                warmup_saw_unvoiced,
                chime_warmup_armed,
                preroll,
                preroll_cap,
                has_wake_preroll,
                last_noise_floor_dbfs,
            } => {
                *last_noise_floor_dbfs = noise_floor_dbfs;
                if *warmup_remaining > 0 {
                    *warmup_remaining -= 1;
                    let cmd_min_rms = if noise_floor_dbfs.is_finite() {
                        (noise_floor_dbfs + WAKE_CHIME_WARMUP_SHORT_COMMAND_MARGIN_DB)
                            .max(WAKE_CHIME_WARMUP_SHORT_COMMAND_MIN_RMS_DBFS)
                    } else {
                        WAKE_CHIME_WARMUP_SHORT_COMMAND_MIN_RMS_DBFS
                    };
                    if !chunk_voiced {
                        // Separate trailing wake-word syllables contiguous with warmup frame 0
                        // (e.g. a 60 ms `"-ack"` tail) from a distinct post-wake command.
                        *warmup_saw_unvoiced = true;
                    } else if *warmup_saw_unvoiced
                        && frame.level.rms_dbfs.is_finite()
                        && frame.level.rms_dbfs >= cmd_min_rms
                    {
                        *warmup_voiced_frames = warmup_voiced_frames.saturating_add(1);
                    }
                    Self::push_ring(preroll, frame, *preroll_cap);
                    return ListeningGateOutput::Zeroed(Self::zero_frame_like(frame));
                }
                if update.sustained_speech_ms >= POST_SPEECH_CONFIRM_MS {
                    let wake = *has_wake_preroll;
                    let flushed = Self::finalize_pre_speech_flush(
                        preroll.drain(..).collect(),
                        wake,
                        noise_floor_dbfs,
                    );
                    self.fresh_confirmed_speech = true;
                    self.state = ListeningGateState::SpeechConfirmed {
                        trailing_nonspeech: 0,
                        unambiguous_noise_frames: 0,
                        locally_confirmed: true,
                    };
                    return Self::flush_or_raw(flushed);
                }
                // After a hands-free wake chime warmup, ignore stale 250 ms VAD hangover carried
                // over from `"Quack"`'s trailing syllable before the chime clamped cold AEC3, but
                // unlock immediately if >= 3 voiced frames (`>= 60 ms`) arrived during warmup so a
                // crisp `"stop"` spoken inside the 180 ms warmup is never lost as dead air.
                let short_cmd_during_warmup = *chime_warmup_armed
                    && *warmup_voiced_frames >= WAKE_CHIME_WARMUP_SHORT_COMMAND_FRAMES;
                let onset_detected = if *chime_warmup_armed {
                    chunk_voiced || update.sustained_speech_ms > 0 || short_cmd_during_warmup
                } else {
                    update.voice_active || update.sustained_speech_ms > 0
                };
                if onset_detected {
                    let wake = *has_wake_preroll;
                    let flushed = Self::finalize_pre_speech_flush(
                        preroll.drain(..).collect(),
                        wake,
                        noise_floor_dbfs,
                    );
                    self.state = ListeningGateState::UnconfirmedTransient {
                        trailing_nonspeech: 0,
                        rearm_preroll: VecDeque::with_capacity(PRE_SPEECH_PREROLL_FRAMES),
                    };
                    return Self::flush_or_raw(flushed);
                }
                Self::push_ring(preroll, frame, *preroll_cap);
                ListeningGateOutput::Zeroed(Self::zero_frame_like(frame))
            }
            ListeningGateState::UnconfirmedTransient {
                trailing_nonspeech,
                rearm_preroll,
            } => {
                if update.sustained_speech_ms >= POST_SPEECH_CONFIRM_MS {
                    self.fresh_confirmed_speech = true;
                    self.state = ListeningGateState::SpeechConfirmed {
                        trailing_nonspeech: 0,
                        unambiguous_noise_frames: 0,
                        locally_confirmed: true,
                    };
                    return ListeningGateOutput::Raw;
                }
                let onset_detected = update.voice_active || update.sustained_speech_ms > 0;
                if onset_detected {
                    *trailing_nonspeech = 0;
                    rearm_preroll.clear();
                    return ListeningGateOutput::Raw;
                }
                Self::push_ring(rearm_preroll, frame, PRE_SPEECH_PREROLL_FRAMES);
                *trailing_nonspeech = trailing_nonspeech.saturating_add(1);
                if *trailing_nonspeech <= UNCONFIRMED_TRAILING_HOLD_FRAMES {
                    return ListeningGateOutput::Raw;
                }
                let preroll = std::mem::take(rearm_preroll);
                self.state = ListeningGateState::PreSpeechBuffering {
                    warmup_remaining: 0,
                    warmup_voiced_frames: 0,
                    warmup_saw_unvoiced: false,
                    chime_warmup_armed: false,
                    preroll,
                    preroll_cap: PRE_SPEECH_PREROLL_FRAMES,
                    has_wake_preroll: false,
                    last_noise_floor_dbfs: noise_floor_dbfs,
                };
                ListeningGateOutput::Zeroed(Self::zero_frame_like(frame))
            }
            ListeningGateState::SpeechConfirmed {
                trailing_nonspeech,
                unambiguous_noise_frames,
                locally_confirmed,
            } => {
                if update.sustained_speech_ms >= POST_SPEECH_CONFIRM_MS {
                    *locally_confirmed = true;
                    self.fresh_confirmed_speech = true;
                }
                if update.sustained_speech_ms > 0 {
                    *trailing_nonspeech = 0;
                    *unambiguous_noise_frames = 0;
                    self.active_turn_probe_seq = None;
                    return ListeningGateOutput::Raw;
                }
                *trailing_nonspeech = trailing_nonspeech.saturating_add(1);
                let rms_dbfs = frame.level.rms_dbfs;
                let is_noisy_room = noise_floor_dbfs.is_finite()
                    && noise_floor_dbfs > POST_SPEECH_FAST_GATE_MIN_NOISE_FLOOR_DBFS;
                let is_unambiguous_noise = is_noisy_room
                    && !chunk_voiced
                    && update.peak_prob < POST_SPEECH_FAST_GATE_MAX_PROB
                    && !rms_dbfs.is_nan()
                    && rms_dbfs <= noise_floor_dbfs + POST_SPEECH_FAST_GATE_MARGIN_DB;
                if is_unambiguous_noise {
                    *unambiguous_noise_frames = unambiguous_noise_frames.saturating_add(1);
                } else {
                    *unambiguous_noise_frames = 0;
                }
                if *trailing_nonspeech <= POST_SPEECH_HOLD_FRAMES
                    && *unambiguous_noise_frames <= POST_SPEECH_FAST_GATE_NOISE_FRAMES
                {
                    return ListeningGateOutput::Raw;
                }
                let mut lookback = VecDeque::with_capacity(POST_SPEECH_LOOKBACK_FRAMES);
                Self::push_ring(&mut lookback, frame, POST_SPEECH_LOOKBACK_FRAMES);
                let mut cng_state =
                    frame.index.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x51a7_c0de_2026_u64;
                if cng_state == 0 {
                    cng_state = 0x51a7_c0de_2026_u64;
                }
                let faded = Self::comfort_noise_frame_like(frame, &mut cng_state, true);
                self.fresh_confirmed_speech = false;
                self.state = ListeningGateState::PostSpeechGated {
                    lookback,
                    cng_state,
                    trailing_nonspeech: *trailing_nonspeech,
                    locally_confirmed: *locally_confirmed,
                    local_commit_emitted: false,
                };
                ListeningGateOutput::Zeroed(faded)
            }
            ListeningGateState::PauseHold {
                lookback,
                cng_state,
                held_frames,
                max_hold_frames,
                trailing_nonspeech_at_enter,
                locally_confirmed,
            } => {
                // Match `SpeechConfirmed`'s non-hangover speech signal (`sustained_speech_ms > 0`)
                // so VAD's 250 ms `voice_active` hangover never cancels a PauseHold during silence.
                if update.sustained_speech_ms > 0 {
                    let mut flushed: Vec<CaptureFrame> = lookback.drain(..).collect();
                    Self::apply_edge_fade_in(&mut flushed);
                    let confirmed =
                        *locally_confirmed || update.sustained_speech_ms >= POST_SPEECH_CONFIRM_MS;
                    self.state = ListeningGateState::SpeechConfirmed {
                        trailing_nonspeech: 0,
                        unambiguous_noise_frames: 0,
                        locally_confirmed: confirmed,
                    };
                    return Self::flush_or_raw(flushed);
                }
                Self::push_ring(lookback, frame, POST_SPEECH_LOOKBACK_FRAMES);
                *held_frames = held_frames.saturating_add(1);
                if *held_frames < *max_hold_frames {
                    return ListeningGateOutput::HoldSilence;
                }
                let mut burst = Vec::with_capacity(QTURN_HOLD_EXPIRY_CNG_FRAMES);
                for _ in 0..QTURN_HOLD_EXPIRY_CNG_FRAMES {
                    burst.push(Self::comfort_noise_frame_like(frame, cng_state, false));
                }
                let total_trailing = trailing_nonspeech_at_enter.saturating_add(*held_frames);
                let next_lookback = std::mem::take(lookback);
                let next_cng = *cng_state;
                let confirmed = *locally_confirmed;
                self.state = ListeningGateState::PostSpeechGated {
                    lookback: next_lookback,
                    cng_state: next_cng,
                    trailing_nonspeech: total_trailing,
                    locally_confirmed: confirmed,
                    local_commit_emitted: false,
                };
                ListeningGateOutput::FlushHeldSilence(burst)
            }
            ListeningGateState::PostSpeechGated {
                lookback,
                cng_state,
                trailing_nonspeech,
                locally_confirmed,
                ..
            } => {
                if update.sustained_speech_ms > 0 {
                    let mut flushed: Vec<CaptureFrame> = lookback.drain(..).collect();
                    Self::apply_edge_fade_in(&mut flushed);
                    let fresh_now = update.sustained_speech_ms >= POST_SPEECH_CONFIRM_MS;
                    self.fresh_confirmed_speech = fresh_now;
                    let confirmed = *locally_confirmed || fresh_now;
                    self.state = ListeningGateState::SpeechConfirmed {
                        trailing_nonspeech: 0,
                        unambiguous_noise_frames: 0,
                        locally_confirmed: confirmed,
                    };
                    return Self::flush_or_raw(flushed);
                }
                *trailing_nonspeech = trailing_nonspeech.saturating_add(1);
                Self::push_ring(lookback, frame, POST_SPEECH_LOOKBACK_FRAMES);
                ListeningGateOutput::Zeroed(Self::comfort_noise_frame_like(
                    frame, cng_state, false,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_frame(index: u64, val: i16) -> CaptureFrame {
        let samples = vec![val; audio::FRAME_SAMPLES];
        CaptureFrame {
            level: audio::Level::of(&samples),
            samples: samples.into(),
            index,
        }
    }

    fn speech_upd(ms: u32) -> audio::VadFrameUpdate {
        audio::VadFrameUpdate {
            voice_active: true,
            sustained_speech_ms: ms,
            peak_prob: 0.92,
            ..Default::default()
        }
    }

    fn quiet_upd() -> audio::VadFrameUpdate {
        audio::VadFrameUpdate {
            voice_active: false,
            sustained_speech_ms: 0,
            peak_prob: 0.04,
            ..Default::default()
        }
    }

    #[test]
    fn qturn_pause_hold_bridges_650ms_pause_under_strict_450ms_server_vad() {
        // Without PauseHold, a 650 ms pause sends 32 silent frames (640 ms) to a 450 ms server VAD -> SPLIT!
        // With PauseHold engaged at 180 ms (frame 9), uplink sees only 180 ms + 140 ms lookback = 320 ms < 450 ms -> ONE TURN!
        let mut gate = ListeningAudioGate::new();
        for i in 0..PRE_SPEECH_WARMUP_FRAMES {
            let _ = gate.process(&mk_frame(i as u64, 0), quiet_upd());
        }
        // Clause 1: 400 ms confirmed speech
        for i in 0..20 {
            let _ = gate.process(&mk_frame(10 + i, 4000), speech_upd(200));
        }
        let mut uplink_silent_frames_during_pause = 0usize;
        // 650 ms pause (~33 frames of 20 ms)
        for i in 0..33usize {
            let f = mk_frame(100 + i as u64, 5);
            if i == 9 {
                // `.qturn` verdict arrives at ~180 ms into pause!
                assert!(gate.engage_qturn_pause_hold(700));
                assert!(gate.is_pause_held());
            }
            match gate.process(&f, quiet_upd()) {
                ListeningGateOutput::Raw | ListeningGateOutput::Zeroed(_) => {
                    uplink_silent_frames_during_pause += 1;
                }
                ListeningGateOutput::HoldSilence => {}
                other => panic!("unexpected output during pause: {other:?}"),
            }
            assert!(!gate.take_local_commit_boundary());
        }
        // Clause 2 resumes at t = 660 ms!
        match gate.process(&mk_frame(200, 4500), speech_upd(40)) {
            ListeningGateOutput::FlushWithPreRoll(pre) => {
                assert_eq!(pre.len(), POST_SPEECH_LOOKBACK_FRAMES);
                uplink_silent_frames_during_pause += pre.len();
            }
            other => panic!("expected FlushWithPreRoll on clause 2 resume, got {other:?}"),
        }
        assert!(!gate.is_pause_held());
        // Total silence delivered to downstream server_vad: 9 pre-verdict + 7 lookback = 16 frames (320 ms < 450 ms!)
        assert_eq!(uplink_silent_frames_during_pause, 16);
    }

    #[test]
    fn qturn_false_positive_pause_hold_expires_and_commits_cleanly() {
        let mut gate = ListeningAudioGate::new();
        for i in 0..PRE_SPEECH_WARMUP_FRAMES {
            let _ = gate.process(&mk_frame(i as u64, 0), quiet_upd());
        }
        for i in 0..10 {
            let _ = gate.process(&mk_frame(10 + i, 4000), speech_upd(200));
        }
        for i in 0..9 {
            let _ = gate.process(&mk_frame(50 + i, 0), quiet_upd());
        }
        assert!(gate.engage_qturn_pause_hold(600)); // 30 frames = 600 ms
        let mut expiry_burst = 0usize;
        let mut commits = 0usize;
        for i in 0..50usize {
            match gate.process(&mk_frame(100 + i as u64, 0), quiet_upd()) {
                ListeningGateOutput::HoldSilence => {}
                ListeningGateOutput::FlushHeldSilence(burst) => {
                    expiry_burst = burst.len();
                }
                ListeningGateOutput::Zeroed(_) => {}
                other => panic!("unexpected output after hold: {other:?}"),
            }
            if gate.take_local_commit_boundary() {
                commits += 1;
            }
        }
        assert_eq!(expiry_burst, QTURN_HOLD_EXPIRY_CNG_FRAMES);
        assert!(gate.is_post_speech_gated());
        assert_eq!(commits, 1, "local commit must fire exactly once even after PauseHold expiry");
    }

    #[test]
    fn qturn_pause_hold_is_capped_per_turn() {
        let mut gate = ListeningAudioGate::new();
        for i in 0..PRE_SPEECH_WARMUP_FRAMES {
            let _ = gate.process(&mk_frame(i as u64, 0), quiet_upd());
        }
        for round in 0..3u64 {
            for i in 0..8 {
                let _ = gate.process(&mk_frame(round * 100 + i, 4000), speech_upd(200));
            }
            let _ = gate.process(&mk_frame(round * 100 + 20, 0), quiet_upd());
            let ok = gate.engage_qturn_pause_hold(400);
            if round < u64::from(MAX_QTURN_HOLDS_PER_TURN) {
                assert!(ok, "hold {round} should be allowed");
                let _ = gate.process(&mk_frame(round * 100 + 21, 4000), speech_upd(40));
            } else {
                assert!(!ok, "hold beyond MAX_QTURN_HOLDS_PER_TURN must be rejected");
            }
        }
    }

    #[test]
    fn qturn_pause_hold_ignores_vad_hangover_during_continuous_silence() {
        let mut gate = ListeningAudioGate::new();
        for i in 0..PRE_SPEECH_WARMUP_FRAMES {
            let _ = gate.process(&mk_frame(i as u64, 0), quiet_upd());
        }
        for i in 0..10 {
            let _ = gate.process(&mk_frame(10 + i, 4000), speech_upd(200));
        }
        // Enter pause with VAD hangover still asserting voice_active=true while sustained_speech_ms=0.
        let mut hangover_upd = quiet_upd();
        hangover_upd.voice_active = true;
        for i in 0..LOCAL_VAD_EOS_UNVOICED_FRAMES {
            let _ = gate.process(&mk_frame(30 + i as u64, 5), hangover_upd);
        }
        assert!(gate.engage_qturn_pause_hold(700));
        assert!(gate.is_pause_held());
        // Hangover frames during continuous silence MUST stay in PauseHold without false resume.
        for i in 0..8 {
            assert!(matches!(
                gate.process(&mk_frame(40 + i, 5), hangover_upd),
                ListeningGateOutput::HoldSilence
            ));
            assert!(gate.is_pause_held());
        }
    }

    #[test]
    fn wake_chime_warmup_blocks_stale_hangover_on_pause_and_preserves_continuous_speech() {
        // Case A: Post-wake pause with stale 250 ms VAD hangover from trailing "Quack" syllable.
        let mut gate = ListeningAudioGate::new();
        gate.arm_wake_chime_warmup();
        for idx in 0..20u64 {
            gate.push_wake_preroll(&mk_frame(idx, 3500));
        }
        let mut hangover_upd = quiet_upd();
        hangover_upd.voice_active = true;
        // During 9 warmup frames (180 ms): frame 0 has trailing "Quack", frames 1..8 are AEC3-clamped.
        assert!(matches!(
            gate.process_with_noise_floor(&mk_frame(20, 3500), speech_upd(20), true, -52.0),
            ListeningGateOutput::Zeroed(_)
        ));
        for idx in 21..(20 + WAKE_CHIME_WARMUP_FRAMES as u64) {
            assert!(matches!(
                gate.process_with_noise_floor(&mk_frame(idx, 20), hangover_upd, false, -52.0),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        // Frame 9 (after warmup): stale hangover (voice_active=true, chunk_voiced=false, sustained=0)
        // must NOT unlock PreSpeechBuffering prematurely.
        assert!(matches!(
            gate.process_with_noise_floor(&mk_frame(29, 20), hangover_upd, false, -52.0),
            ListeningGateOutput::Zeroed(_)
        ));
        assert!(!gate.is_speech_seen());
        // Once actual post-wake speech begins, gate unlocks and trim_wake_preroll strips "Hey Quack".
        match gate.process_with_noise_floor(&mk_frame(30, 3800), speech_upd(20), true, -52.0) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(
                    flushed.len(),
                    WAKE_PREROLL_LEAD_IN_FRAMES,
                    "stale wake phrase before silence valley must be trimmed to 160 ms lead-in"
                );
                assert_eq!(flushed.first().unwrap().index, 22);
            }
            other => panic!("expected trimmed FlushWithPreRoll, got {other:?}"),
        }

        // Case B: Continuous zero-pause speech across the 180 ms warmup flushes intact from t=0.
        let mut cont = ListeningAudioGate::new();
        cont.arm_wake_chime_warmup();
        for idx in 0..28u64 {
            cont.push_wake_preroll(&mk_frame(idx, 3500));
        }
        for idx in 28..(28 + WAKE_CHIME_WARMUP_FRAMES as u64) {
            assert!(matches!(
                cont.process_with_noise_floor(&mk_frame(idx, 3500), speech_upd(200), true, -52.0),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match cont.process_with_noise_floor(&mk_frame(37, 3500), speech_upd(220), true, -52.0) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(
                    flushed.len(),
                    28 + WAKE_CHIME_WARMUP_FRAMES,
                    "all 28 wake_preroll + 9 warmup frames must survive intact for continuous speech"
                );
                assert_eq!(flushed.first().unwrap().index, 0);
            }
            other => panic!("expected full FlushWithPreRoll, got {other:?}"),
        }
    }

    #[test]
    fn wake_chime_warmup_preserves_short_command_ending_inside_180ms_and_rejects_chime_residue() {
        // Case A: A crisp one-word command ("stop", 4 voiced frames = 80 ms) after a 20 ms
        // inter-word gap starts and finishes inside the 9-frame (180 ms) chime warmup. On warmup
        // expiry, even with quiet frames afterwards, the gate must open and flush the buffered
        // command rather than dropping it.
        let mut gate = ListeningAudioGate::new();
        gate.arm_wake_chime_warmup();
        for idx in 0..4u64 {
            gate.push_wake_preroll(&mk_frame(idx, 120));
        }
        // Frame 4 unvoiced inter-word dip, frames 5..9 (80 ms) crisp "stop", frames 9..13 quiet.
        assert!(matches!(
            gate.process_with_noise_floor(&mk_frame(4, 20), quiet_upd(), false, -52.0),
            ListeningGateOutput::Zeroed(_)
        ));
        for idx in 5..9u64 {
            assert!(matches!(
                gate.process_with_noise_floor(&mk_frame(idx, 3600), speech_upd(80), true, -52.0),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        for idx in 9..(4 + WAKE_CHIME_WARMUP_FRAMES as u64) {
            assert!(matches!(
                gate.process_with_noise_floor(&mk_frame(idx, 20), quiet_upd(), false, -52.0),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match gate.process_with_noise_floor(
            &mk_frame(4 + WAKE_CHIME_WARMUP_FRAMES as u64, 20),
            quiet_upd(),
            false,
            -52.0,
        ) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert!(
                    flushed.iter().any(|f| f.index == 6 && f.samples[0] == 3600),
                    "crisp 80 ms command spoken inside 180 ms chime warmup must flush intact"
                );
            }
            other => panic!("expected FlushWithPreRoll for short command during warmup, got {other:?}"),
        }
        assert!(gate.is_speech_seen());

        // Case A2: A 60 ms `"-ack"` wake tail contiguous with warmup frame 0 followed by 6 quiet
        // frames (no post-wake command) must NOT unlock PreSpeechBuffering and replay wake frames.
        let mut tail_gate = ListeningAudioGate::new();
        tail_gate.arm_wake_chime_warmup();
        for idx in 0..4u64 {
            tail_gate.push_wake_preroll(&mk_frame(idx, 2400));
        }
        for idx in 4..7u64 {
            assert!(matches!(
                tail_gate.process_with_noise_floor(&mk_frame(idx, 3200), speech_upd(60), true, -52.0),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        for idx in 7..=(4 + WAKE_CHIME_WARMUP_FRAMES as u64) {
            assert!(
                matches!(
                    tail_gate.process_with_noise_floor(&mk_frame(idx, 20), quiet_upd(), false, -52.0),
                    ListeningGateOutput::Zeroed(_)
                ),
                "60 ms contiguous wake-word tail at warmup frame 0 must not unlock gate at idx={idx}"
            );
        }
        assert!(!tail_gate.is_speech_seen());

        // Case B: Real wake.wav chime residue (495 ms chime attenuated -18 dB by AEC3 coupling)
        // must NOT unlock PreSpeechBuffering after the 180 ms warmup ends.
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/system-cues/wake.wav");
        let mut reader = hound::WavReader::open(&wav_path).expect("wake.wav asset must exist");
        let spec = reader.spec();
        let raw: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
        let mono_48k: Vec<f32> = if spec.channels == 2 {
            raw.chunks_exact(2)
                .map(|c| 0.5 * (c[0] as f32 + c[1] as f32) / 32768.0)
                .collect()
        } else {
            raw.iter().map(|&s| s as f32 / 32768.0).collect()
        };
        let step = (spec.sample_rate as usize / 16_000).max(1);
        let chime_16k: Vec<i16> = mono_48k
            .iter()
            .step_by(step)
            .map(|&s| (s * 0.125 * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();

        let mut chime_vad = audio::NeuralVad::new(audio::VadConfig::for_speaking_barge_in());
        chime_vad.seed_noise_floor_dbfs(-52.0);
        let mut chime_gate = ListeningAudioGate::new();
        chime_gate.arm_wake_chime_warmup();
        for (i, chunk) in chime_16k.chunks_exact(320).enumerate() {
            let f = CaptureFrame {
                level: audio::Level::of(chunk),
                samples: chunk.to_vec().into(),
                index: i as u64,
            };
            let upd = chime_vad.feed(&f.samples);
            let out = chime_gate.process_with_noise_floor(
                &f,
                upd,
                chime_vad.last_chunk_voiced(),
                chime_vad.noise_floor_dbfs(),
            );
            assert!(
                matches!(out, ListeningGateOutput::Zeroed(_)),
                "wake.wav residual chime frame {i} (t={}ms, rms={:.1}dBFS, prob={:.2}) must not unlock ListeningAudioGate",
                i * 20,
                f.level.rms_dbfs,
                upd.peak_prob
            );
        }
        assert!(
            !chime_gate.is_speech_seen(),
            "attenuated wake.wav chime residue across full 495 ms must not mark speech seen"
        );
    }

    #[test]
    fn trim_wake_preroll_strips_wake_over_post_agc_room_floor_and_keeps_soft_3m_openings() {
        // Case A: ThinkSmart post-AGC2 idle room floor at -41 dBFS (amplitude ~290):
        // With the true post-AGC2 floor passed in, speech_thr = -41 + 4.5 = -36.5 dBFS so the
        // 180 ms (9-frame) -41 dBFS pause cleanly trims "Hey Quack" (amp 3500) before the command.
        let mut busy_preroll = Vec::new();
        for idx in 0..16u64 {
            busy_preroll.push(mk_frame(idx, 3500));
        }
        for idx in 16..25u64 {
            busy_preroll.push(mk_frame(idx, 290)); // ~ -41 dBFS post-AGC2 room floor
        }
        for idx in 25..29u64 {
            busy_preroll.push(mk_frame(idx, 2400)); // post-wake Hebrew/English command
        }
        let trimmed_busy = ListeningAudioGate::trim_wake_preroll(busy_preroll, -41.0);
        assert!(
            trimmed_busy.first().unwrap().index >= 16,
            "post-AGC2 -41 dBFS valley must strip all 'Hey Quack' frames (0..16), kept from {}",
            trimmed_busy.first().unwrap().index
        );
        assert_eq!(trimmed_busy.last().unwrap().index, 28);

        // Case B: Quiet 3 m room (-58 dBFS floor, speech_thr = max(-58+4.5, -52.0) = -52.0 dBFS):
        // 14 soft opening frames at -48 dBFS (amp ~130) followed by a louder vowel (amp 600) so
        // the 8-frame lead-in CANNOT hide dropping the opening: with the old -45 dBFS floor,
        // frames 23..28 would be classified as silence and truncated; with -52 dBFS, frame 23 survives.
        let mut quiet_preroll = Vec::new();
        for idx in 0..14u64 {
            quiet_preroll.push(mk_frame(idx, 1800));
        }
        for idx in 14..23u64 {
            quiet_preroll.push(mk_frame(idx, 41)); // ~ -58 dBFS quiet pause
        }
        for idx in 23..37u64 {
            quiet_preroll.push(mk_frame(idx, 130)); // ~ -48 dBFS soft 3 m opening syllables (14 frames)
        }
        for idx in 37..40u64 {
            quiet_preroll.push(mk_frame(idx, 600)); // ~ -35 dBFS louder vowel
        }
        let trimmed_quiet = ListeningAudioGate::trim_wake_preroll(quiet_preroll, -58.0);
        assert!(
            trimmed_quiet.first().unwrap().index >= 14 && trimmed_quiet.first().unwrap().index <= 23,
            "quiet 3 m valley must trim 'Hey Quack' without dropping -48 dBFS opening speech, got first={}",
            trimmed_quiet.first().unwrap().index
        );
        assert!(
            trimmed_quiet.iter().any(|f| f.index == 23 && f.samples[0] == 130),
            "soft -48 dBFS 3 m opening syllable at index 23 must survive intact (fails under old -45 dBFS floor)"
        );
    }
}
