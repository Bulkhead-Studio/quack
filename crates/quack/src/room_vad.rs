// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Local interruption evidence from post-echo-cancellation frames. Silero runs
//! only on an armed interruption or an unconfirmed follow-up. Ordinary capture,
//! endpointing and idle wake gating retain their timing without the runtime.

use audio::{Level, NeuralVad, VadConfig, VadFrameUpdate};
use wakeword::SileroVad;

const WINDOW: usize = 512;
const WINDOW_MS: u32 = 32;
const MIN_CONFIDENCE: f32 = 0.90;
const SUPPORT_CONFIDENCE: f32 = 0.62;
// The low-confidence rescue is only for close speech. Require a window
// 8 dB above the conventional -30 dBFS playback threshold. Residual speech
// from the speaker is periodic too, particularly in a reverberant room.
const NEAR_SPEECH_DBFS: f32 = -22.;
/// Coincident near-field speech level (`-24.5 dBFS`) for dual-neural corroboration: stays
/// `+5.5 dB` above the `-30 dBFS` echo gate and `+3.5 dB` above `-28 dBFS` distant residual echo
/// while capturing real `-22 dBFS` near speech whose 32 ms frames straddle `-20..-24 dBFS`.
const DUAL_NEURAL_NEAR_DBFS: f32 = -24.5;
/// Trailing release Silero probability floor (`0.50`) permitted on the final frame of a short
/// word (e.g. unvoiced `/t/` release in `"Wait,"`) ONLY when the immediately prior window cleared
/// `SUPPORT_CONFIDENCE` (`0.62`), coincident near-field support is active, and Earshot still
/// reports high-confidence (`>= 0.90`) speech.
const TRAILING_SUPPORT_CONFIDENCE: f32 = 0.50;
const FLOOR_DBFS: f32 = -39.0;
const FLOOR_MARGIN_DB: f32 = 8.0;
const NOISY_ROOM_GATE_DBFS: f32 = -32.;
const PEAK_MARGIN_DB: f32 = 10.;
/// Sustained below-gate silence (`40 ms` = two 20 ms capture frames) required to hard-reset
/// noisy-room interruption evidence on uncorroborated gaps (e.g. a 120 ms inter-burst gap where
/// room reverb keeps the first 80 ms above gate, leaving only 40 ms below gate).
const RESET_SAMPLES: usize = 40 * 16;
/// Extended below-gate bridge (`60 ms` = three 20 ms capture frames) permitted ONLY when
/// continuing neural speech corroboration is still active right across a brief 40 ms unvoiced
/// stop consonant (`/k/`, `/t/`) inside a single word.
const CONSONANT_BRIDGE_RESET_SAMPLES: usize = 60 * 16;
const NOISY_TTS_MIN_SUPPORT_WINDOWS: u32 = 6;
const MEDIA_MIN_SUPPORT_WINDOWS: u32 = 7;
const NOISY_CORROBORATED_MIN_SUPPORT_WINDOWS: u32 = NOISY_TTS_MIN_SUPPORT_WINDOWS;
const NOISY_CORROBORATED_MIN_SUSTAINED_MS: u32 = 208;
const FOLLOWUP_FLOOR_DBFS: f32 = -45.0;
const FOLLOWUP_MARGIN_DB: f32 = 4.5;
const CRISP_FOLLOWUP_MIN_MS: u32 = 6 * WINDOW_MS;
const CRISP_FOLLOWUP_MIN_PROB: f32 = 0.85;
const CRISP_FOLLOWUP_FLOOR_MARGIN_DB: f32 = 15.0;
pub const MIN_SPEECH_MS: u32 = 6 * WINDOW_MS;

/// A delayed confirmation can cut the beginning off a soft request. Keep
/// the previous 560 ms lookback and extend it through connected syllables
/// only. The entire local ring stays below half the steady uplink budget.
pub const FOLLOWUP_RING_FRAMES: usize = 64;
pub fn followup_frames(voiced: impl DoubleEndedIterator<Item = bool>, local: bool) -> usize {
    const USUAL: usize = 28;
    if !local {
        return USUAL;
    }
    (phrase_frames(voiced) + 6).clamp(USUAL, FOLLOWUP_RING_FRAMES)
}

/// Count backwards to the earliest connected syllable. A pause wider than
/// 120 ms separates an earlier sound from the current speech.
pub(crate) fn phrase_frames(voiced: impl DoubleEndedIterator<Item = bool>) -> usize {
    let mut length = 0;
    let mut gap = 0;
    for (i, human) in voiced.rev().enumerate() {
        if human {
            length = i + 1;
            gap = 0;
        } else if length > 0 {
            gap += 1;
            if gap > 6 {
                break;
            }
        }
    }
    length
}

#[derive(Default)]
struct Evidence {
    streak: u32,
    support: u8,
    soft_support: u8,
    high_conf: u8,
    near: u8,
    crisp_near_voiced: u8,
    peak_coincident_windows: u8,
    harmonic_voiced_windows: u32,
    joint_near_support: u8,
    periodic: u8,
    gap: u8,
    voiced: bool,
}

// Only the assisted path uses this check. A cough can cross both voice
// thresholds briefly. Test for a periodic waveform across a broad range,
// without assigning a pitch, age or identity to a speaker.
fn periodic(samples: &[i16; WINDOW]) -> bool {
    // Decimate through a [1,2,1] low-pass and remove slow changes in level.
    let mut x = [0.0f32; WINDOW / 2];
    let mut previous = samples[0] as f32;
    let mut hp = 0.;
    for (i, out) in x.iter_mut().enumerate() {
        let j = i * 2;
        let mid = 0.25
            * (samples[j.saturating_sub(1)] as f32
                + 2. * samples[j] as f32
                + samples[j + 1] as f32);
        hp = mid - previous + 0.93 * hp;
        previous = mid;
        *out = hp;
    }
    let mut past_trough = false;
    // 70–800 Hz at 8 kHz. Even the longest lag retains 142 overlapping samples.
    for lag in 1..=114 {
        let (mut xx, mut yy, mut xy) = (0f32, 0f32, 0f32);
        for (&a, &b) in x.iter().zip(&x[lag..]) {
            xx += a * a;
            yy += b * b;
            xy += a * b;
        }
        if xy <= 0. {
            past_trough = true;
        } else if past_trough && lag >= 10 && xy * xy >= 0.75 * 0.75 * xx * yy {
            return true;
        }
    }
    false
}

impl Evidence {
    #[cfg(test)]
    fn observe(&mut self, probability: f32, rms: f32, floor: f32, min_speech_ms: u32) -> bool {
        self.observe_mode(probability, rms, floor, min_speech_ms, false)
    }

    #[cfg(test)]
    fn observe_mode(
        &mut self,
        probability: f32,
        rms: f32,
        floor: f32,
        min_speech_ms: u32,
        quiet_followup: bool,
    ) -> bool {
        self.observe_window(probability, rms, floor, min_speech_ms, quiet_followup, false)
    }

    fn observe_window(
        &mut self,
        probability: f32,
        rms: f32,
        floor: f32,
        min_speech_ms: u32,
        quiet_followup: bool,
        harmonic: bool,
    ) -> bool {
        let above_floor = rms.is_finite() && rms >= floor;
        let supported_now = above_floor && probability >= SUPPORT_CONFIDENCE;
        self.support = (self.support << 1) | u8::from(supported_now);
        self.soft_support =
            (self.soft_support << 1) | u8::from(above_floor && probability >= TRAILING_SUPPORT_CONFIDENCE);
        self.near = (self.near << 1) | u8::from(above_floor && rms >= NEAR_SPEECH_DBFS);
        self.joint_near_support = (self.joint_near_support << 1)
            | u8::from(supported_now && rms >= DUAL_NEURAL_NEAR_DBFS);
        // Active speaker playback/echo-tail keeps the strict 0.90 barge-in gate so residual
        // TTS/media echo never self-interrupts; quiet-room post-media follow-up listening
        // (zero speaker audio for > 500 ms) uses Silero's 0.62 speech gate plus the +4.5 dB
        // above-floor RMS and 256 ms sustained duration requirements so crisp adult follow-ups
        // ("Again!", "עוד פעם!") never drop on 0.70–0.88 unstressed syllables.
        let min_conf = if quiet_followup {
            SUPPORT_CONFIDENCE
        } else {
            MIN_CONFIDENCE
        };
        self.voiced = probability >= min_conf && above_floor;
        self.high_conf = (self.high_conf << 1) | u8::from(self.voiced);
        // In quiet-room post-media follow-up mode (zero speaker echo tail), bridge a brief
        // plosive stop consonant inside a short command (e.g. English "Again!" [uh - /g/ - gain]
        // with <= 64 ms gap after >= 64 ms, or Hebrew "עוד פעם!" with <= 96 ms gap after
        // >= 128 ms) while keeping echo-tail, barge-in, and baby grunts/clinks strictly bounded.
        let max_gap = if quiet_followup && self.streak >= 128 {
            3
        } else if quiet_followup && self.streak >= 64 {
            2
        } else {
            1
        };
        if self.voiced {
            self.streak = self.streak.saturating_add(WINDOW_MS);
            self.gap = 0;
        } else if self.gap >= max_gap {
            self.streak = 0;
        } else {
            self.gap = self.gap.saturating_add(1);
        }
        // Track coincident crisp near-field voiced evidence ONLY on quiet-followup windows inside
        // the active candidate streak so unrelated bumps, distant speech, or echo-tail windows
        // can never combine into a promotion.
        if !quiet_followup || self.streak == 0 {
            self.crisp_near_voiced = 0;
        } else {
            let coincident_crisp = above_floor
                && harmonic
                && probability >= CRISP_FOLLOWUP_MIN_PROB
                && rms >= NEAR_SPEECH_DBFS
                && rms >= floor + CRISP_FOLLOWUP_FLOOR_MARGIN_DB;
            self.crisp_near_voiced = (self.crisp_near_voiced << 1) | u8::from(coincident_crisp);
            self.peak_coincident_windows = self
                .peak_coincident_windows
                .max(self.crisp_near_voiced.count_ones() as u8);
        }
        if quiet_followup && above_floor && harmonic && probability >= SUPPORT_CONFIDENCE {
            self.harmonic_voiced_windows = self.harmonic_voiced_windows.saturating_add(1);
        }
        self.voiced && self.streak >= min_speech_ms
    }

    /// Duration of the current acoustic candidate in either decision path.
    /// A positive candidate need not qualify for an interruption.
    fn candidate_ms(&self) -> u32 {
        self.streak.max(self.support.trailing_ones() * WINDOW_MS)
    }

    /// Echo attenuation can break up individual model and energy streaks.
    /// Require sustained first-stage speech plus agreement over recent
    /// windows. Only a strongly periodic signal — or joint high-confidence
    /// agreement from both independent neural speech detectors (`Silero` and
    /// `Earshot`) across near-field voiced speech exceeding 160 ms — can
    /// bridge a dropout or pitch-gliding short command (e.g. `"Wait, ..."`).
    fn corroborated(&self, base: VadFrameUpdate) -> bool {
        let harmonic = self.periodic.count_ones();
        // Deep cancellation can leave just one clear recurrent window.
        // The independent detector may supply one vote only when there
        // were multiple strong windows and it still hears speech now.
        let near_voice = self.near.count_ones() >= 2 && base.peak_prob >= MIN_CONFIDENCE;
        let supported = self.support.count_ones() + u32::from(near_voice);
        // Joint agreement from both independent neural VADs (`Silero` + `Earshot`) over
        // coincident near-field speech windows (`joint_near_support`: same 32 ms window clears
        // BOTH `>= -24.5 dBFS` AND Silero `>= 0.62`): rescues short pitch-gliding opening words
        // before a comma pause (e.g. `"Wait, ..."`, ~180 ms diphthong at `-22 dBFS`) across all
        // 16 ms/32 ms/TTS echo phases while strictly rejecting disjoint loud-bump + distant-echo
        // (`-28 dBFS`) masks (`joint_near_support == 0`), expired bumps, single bumps, `<= 140 ms`
        // transient bursts (`barge_in_streak < 160`), and unvoiced coughs (`soft_support == 0`).
        let joint_votes = self.joint_near_support.count_ones();
        let support_votes = self.support.count_ones();
        let recent_joint = (self.joint_near_support & 0b0000_0111) != 0;
        let active_silero = (self.support & 1 != 0)
            || ((self.soft_support & 1 != 0)
                && (self.support & 0b0000_0110 != 0)
                && base.peak_prob >= MIN_CONFIDENCE);
        let high_conf_near = self.voiced
            && ((self.high_conf.trailing_ones() >= 3
                && ((self.joint_near_support & self.high_conf) & 0b0000_0111) != 0
                && self.near.count_ones() >= 2)
                || (self.high_conf.trailing_ones() >= 2
                    && self.support.trailing_ones() >= 3
                    && recent_joint
                    && joint_votes >= 2))
            && base.sustained_speech_ms >= 160;
        let sustained_joint_near = recent_joint
            && joint_votes >= 2
            && (support_votes >= 3 || base.sustained_speech_ms >= 192)
            && base.sustained_speech_ms >= 176;
        let dual_neural_near_speech = active_silero
            && (self.near & self.support) != 0
            && (high_conf_near || sustained_joint_near)
            && base.barge_in_streak_ms >= 160
            && base.peak_prob >= SUPPORT_CONFIDENCE;
        self.near != 0
            && (dual_neural_near_speech
                || (base.sustained_speech_ms >= 160
                    && ((harmonic >= 3 && supported >= 3 && base.barge_in_streak_ms >= 80)
                        || (harmonic >= 4 && supported >= 2 && base.barge_in_streak_ms >= 48))))
    }

    /// Crisp near-field periodic command in a quiet post-media follow-up window
    /// (`echo_tail = false`): requires `>= 4` coincident 32 ms windows within the current
    /// `>= 192 ms` quiet candidate streak where the SAME window simultaneously clears
    /// `>= -22 dBFS`, `>= floor + 15 dB`, `Silero >= 0.85`, and harmonic `periodic()`, with at
    /// least one coincident window in the latest 64 ms. Rejects mixed bump+distant sequences,
    /// music/echo tails, aperiodic coughs/clatter, distant chatter, and `< 192 ms` grunts.
    fn crisp_near_followup(&self) -> bool {
        self.voiced
            && self.streak >= CRISP_FOLLOWUP_MIN_MS
            && self.crisp_near_voiced.count_ones() >= 4
            && (self.crisp_near_voiced & 0b0000_0011) != 0
    }

    /// Six high-confidence (`>= MIN_CONFIDENCE`) above-floor windows within the last 8 windows
    /// (`256 ms`), ending on a voiced window: bridges up to a `64 ms` (2-window) mid-word AEC3
    /// double-talk dip while rejecting pauses `>= 96 ms` (`>= 3` silent windows) and keeping
    /// short transients below the 6-window support bar.
    fn bridged_high_conf(&self) -> bool {
        self.voiced && self.high_conf.count_ones() >= NOISY_TTS_MIN_SUPPORT_WINDOWS
    }

    /// Strong near-field harmonic rescue for noisy-room TTS barge-in when an AEC3 echo-boundary
    /// dip drops 1–2 Silero windows below `MIN_CONFIDENCE`. Requires `>= 208 ms` sustained
    /// first-stage speech, `>= 3` near-field windows, `>= 3` periodic windows, `>= 6/8`
    /// above-floor Silero support windows ending on speech, and high-confidence Silero agreement
    /// so steady kitchen noise, short transient bursts, and self-echo stay rejected.
    fn noisy_corroborated(&self, base: VadFrameUpdate, peak_prob: f32) -> bool {
        self.corroborated(base)
            && base.sustained_speech_ms >= NOISY_CORROBORATED_MIN_SUSTAINED_MS
            && self.near.count_ones() >= 3
            && self.periodic.count_ones() >= 3
            && (self.support & 1 != 0)
            && self.support.count_ones() >= NOISY_CORROBORATED_MIN_SUPPORT_WINDOWS
            && (self.voiced || peak_prob >= MIN_CONFIDENCE || self.high_conf.count_ones() >= 2)
    }
    /// Returns the below-gate hard-reset sample limit in noisy-room playback mode:
    /// preserves the strict `40 ms` (`RESET_SAMPLES`) reset on uncorroborated gaps (so two
    /// `140 ms` bursts separated by `80 ms` above-gate reverb tail + `40 ms` below-gate silence
    /// never merge), and permits a `60 ms` (`CONSONANT_BRIDGE_RESET_SAMPLES`) bridge ONLY while
    /// recent high-confidence (`>= 0.90`) or continuing neural speech spans a `<= 40 ms` stop
    /// consonant (`1..2` Silero windows) inside one word.
    fn noisy_below_gate_reset_limit(
        &self,
        last_chunk_voiced: bool,
        sustained_speech_ms: u32,
    ) -> usize {
        let continuing_speech = (self.support & 1 != 0)
            || last_chunk_voiced
            || (self.high_conf & 0b0111 != 0)
            || ((self.support & 0b0111 != 0) && sustained_speech_ms > 0);
        if continuing_speech {
            CONSONANT_BRIDGE_RESET_SAMPLES
        } else {
            RESET_SAMPLES
        }
    }
}

struct Stream {
    model: SileroVad,
    started: bool,
    last_echo_tail: bool,
    pending: [i16; WINDOW],
    used: usize,
    evidence: Evidence,
    recent_peak: f32,
    below_gate: usize,
}

impl Stream {
    fn reset(&mut self) {
        self.model.reset();
        self.started = false;
        self.last_echo_tail = false;
        self.evidence = Evidence::default();
        self.recent_peak = -120.;
        self.below_gate = 0;
        self.pending.fill(0);
        self.used = 0;
    }

    fn feed(
        &mut self,
        mut samples: &[i16],
        floor: f32,
        playback: bool,
        tts_harmonic: bool,
        noisy_room: bool,
        quiet_followup: bool,
        min_speech_ms: u32,
        mut update: VadFrameUpdate,
    ) -> Option<VadFrameUpdate> {
        // Never let a 16 ms first-stage flag interrupt before a full recurrent
        // window. A single missing consonant window can bridge two vowels.
        update.barge_in_triggered = false;
        update.barge_in_threshold_dbfs = Some(floor);
        update.peak_prob = 0.0;
        while !samples.is_empty() {
            let n = samples.len().min(WINDOW - self.used);
            self.pending[self.used..self.used + n].copy_from_slice(&samples[..n]);
            samples = &samples[n..];
            self.used += n;
            if self.used == WINDOW {
                self.used = 0;
                let probability = self.model.predict(&self.pending)?;
                let rms = Level::of(&self.pending).rms_dbfs;
                // In a loud room, gain recovery after a close burst can make
                // the room itself cross the absolute floor. Hold a relative
                // floor briefly, decaying by 1 dB per 32 ms. Keep the normal
                // floor for far-field speech and ordinary follow-ups.
                self.recent_peak = (self.recent_peak - 1.).max(rms);
                let gate = if playback && noisy_room {
                    floor.max(self.recent_peak - PEAK_MARGIN_DB)
                } else {
                    floor
                };
                update.barge_in_threshold_dbfs = Some(gate);
                let harmonic = if tts_harmonic || quiet_followup {
                    let voiced = rms >= gate && periodic(&self.pending);
                    self.evidence.periodic =
                        (self.evidence.periodic << 1 | u8::from(voiced)) & 0b1_1111;
                    voiced
                } else {
                    false
                };
                let observed = self.evidence.observe_window(
                    probability,
                    rms,
                    gate,
                    min_speech_ms,
                    quiet_followup,
                    harmonic,
                );
                update.barge_in_triggered |=
                    observed || (tts_harmonic && self.evidence.bridged_high_conf());
                update.peak_prob = update.peak_prob.max(probability);
            }
        }
        update.barge_in_streak_ms = self.evidence.candidate_ms();
        Some(update)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefineMode {
    Armed { tts: bool },
    MediaBargeIn,
    Followup { echo_tail: bool },
}

pub struct RoomVad {
    base: NeuralVad,
    stream: Option<Box<Stream>>,
    extension_ms: u32,
}

impl RoomVad {
    pub fn new(cfg: VadConfig) -> Self {
        let stream = SileroVad::open(None).ok().map(|model| {
            Box::new(Stream {
                model,
                started: false,
                last_echo_tail: false,
                pending: [0; WINDOW],
                used: 0,
                evidence: Evidence::default(),
                recent_peak: -120.,
                below_gate: 0,
            })
        });
        let this = Self {
            base: NeuralVad::new(cfg),
            stream,
            extension_ms: cfg.followup_min_speech_ms,
        };
        log::info!(event="quack_interruption_detector", detector=this.detector();
            "Initialized local interruption detector");
        this
    }

    #[cfg(any(test, feature = "qa"))]
    pub fn without_runtime(cfg: VadConfig) -> Self {
        Self {
            base: NeuralVad::new(cfg),
            stream: None,
            extension_ms: cfg.followup_min_speech_ms,
        }
    }

    pub fn is_recurrent(&self) -> bool {
        self.stream.is_some()
    }

    pub fn detector(&self) -> &'static str {
        if self.is_recurrent() {
            "silero_v6_3"
        } else {
            "earshot"
        }
    }

    pub fn reset(&mut self) {
        self.base.reset();
        if let Some(stream) = self.stream.as_mut() {
            stream.reset();
        }
    }

    pub fn feed_armed(&mut self, samples: &[i16], tts: bool) -> VadFrameUpdate {
        // A wall-clock render grace can expire in the middle of an arbitrary
        // silence run. Anchor both detectors to the first audible capture
        // frame so the initial 16 ms and 32 ms windows share a sample origin.
        if tts
            && let Some(stream) = self.stream.as_mut()
            && !stream.started
        {
            let floor = (self.base.noise_floor_dbfs() + FLOOR_MARGIN_DB).max(FLOOR_DBFS);
            let rms = Level::of(samples).rms_dbfs;
            if floor <= NOISY_ROOM_GATE_DBFS && rms < floor - 6. {
                return VadFrameUpdate {
                    peak_rms_dbfs: rms.is_finite().then_some(rms),
                    barge_in_threshold_dbfs: Some(floor),
                    ..Default::default()
                };
            }
            stream.started = true;
        }
        self.refine(samples, RefineMode::Armed { tts })
    }

    /// Evaluate post-AEC3 capture audio while a Sound Pack / media clip is playing.
    ///
    /// Always freezes downward noise-floor adaptation (`feed_during_playback`), enforces
    /// the configured media floor (`>= cfg.barge_in_min_rms_dbfs`, `-30 dBFS`) and requires
    /// sustained Silero speech (`>= 192 ms` at `>= 0.90` plus `>= 7/8` windows `>= 0.62`
    /// above the media floor), engages noisy-room peak-decay / below-gate resets only when
    /// the adaptive ambient floor itself exceeds `-32 dBFS` (leaving quiet rooms free of
    /// spurious inter-syllable wipes), and omits the TTS harmonic `corroborated()` rescue so
    /// periodic animal/vehicle sound effects cannot self-interrupt.
    pub fn feed_media_barge_in(&mut self, samples: &[i16]) -> VadFrameUpdate {
        let cfg = self.base.config();
        let adaptive_floor = self.base.noise_floor_dbfs() + FLOOR_MARGIN_DB;
        let floor = adaptive_floor.max(cfg.barge_in_min_rms_dbfs);
        if let Some(stream) = self.stream.as_mut()
            && !stream.started
        {
            let rms = Level::of(samples).rms_dbfs;
            if adaptive_floor <= NOISY_ROOM_GATE_DBFS && rms < floor - 6. {
                return VadFrameUpdate {
                    peak_rms_dbfs: rms.is_finite().then_some(rms),
                    barge_in_threshold_dbfs: Some(floor),
                    ..Default::default()
                };
            }
            stream.started = true;
        }
        self.refine(samples, RefineMode::MediaBargeIn)
    }

    /// Guard the very first uplink of a follow-up. The duplex controller owns
    /// the two confirmation durations. After confirmation, the ordinary VAD
    /// has already seen every sample and takes over endpointing immediately.
    pub fn feed_followup(&mut self, samples: &[i16], echo_tail: bool) -> VadFrameUpdate {
        self.refine(samples, RefineMode::Followup { echo_tail })
    }

    fn refine(&mut self, samples: &[i16], mode: RefineMode) -> VadFrameUpdate {
        let use_playback_vad = match mode {
            RefineMode::Armed { tts } => tts,
            RefineMode::MediaBargeIn => true,
            RefineMode::Followup { echo_tail } => echo_tail,
        };
        let update = if use_playback_vad {
            self.base.feed_during_playback(samples)
        } else {
            self.base.feed(samples)
        };
        let adaptive_floor = self.base.noise_floor_dbfs() + FLOOR_MARGIN_DB;
        let noisy_room = adaptive_floor > NOISY_ROOM_GATE_DBFS;
        let floor = match mode {
            RefineMode::Followup { .. } => {
                (self.base.noise_floor_dbfs() + FOLLOWUP_MARGIN_DB).max(FOLLOWUP_FLOOR_DBFS)
            }
            RefineMode::MediaBargeIn => {
                adaptive_floor.max(self.base.config().barge_in_min_rms_dbfs)
            }
            RefineMode::Armed { .. } => adaptive_floor.max(FLOOR_DBFS),
        };
        let playback_guards = matches!(
            mode,
            RefineMode::Armed { tts: true } | RefineMode::MediaBargeIn
        );
        let tts_harmonic = matches!(mode, RefineMode::Armed { tts: true });
        let followup = matches!(mode, RefineMode::Followup { .. });
        let quiet_followup = matches!(mode, RefineMode::Followup { echo_tail: false });
        let is_echo_tail = matches!(mode, RefineMode::Followup { echo_tail: true });
        if let Some(stream) = self.stream.as_mut() {
            // Reset the recurrent stream (pending PCM ring, GRU state, and evidence) when
            // exiting echo-tail into quiet follow-up so buffered echo samples cannot blend into
            // the first quiet 32 ms window or carry a partial streak across the boundary.
            if stream.last_echo_tail && quiet_followup {
                stream.reset();
            }
            stream.last_echo_tail = is_echo_tail;
            if let Some(mut verified) = stream.feed(
                samples,
                floor,
                playback_guards,
                tts_harmonic,
                noisy_room,
                quiet_followup,
                MIN_SPEECH_MS,
                update,
            ) {
                if playback_guards && noisy_room {
                    // Observe the 20 ms capture boundary as well as the
                    // overlapping 32 ms model windows. Two quiet frames below
                    // gate hard-reset before separate short transients can merge.
                    let gate = floor.max(stream.recent_peak - PEAK_MARGIN_DB);
                    verified.barge_in_threshold_dbfs = Some(gate);
                    if Level::of(samples).rms_dbfs < gate {
                        stream.below_gate = stream.below_gate.saturating_add(samples.len());
                        let reset_limit = stream.evidence.noisy_below_gate_reset_limit(
                            self.base.last_chunk_voiced(),
                            update.sustained_speech_ms,
                        );
                        if stream.below_gate >= reset_limit {
                            stream.evidence = Evidence::default();
                            verified.barge_in_streak_ms = 0;
                            verified.barge_in_triggered = false;
                        }
                    } else {
                        stream.below_gate = 0;
                    }
                }
                if followup {
                    let promoted_ms = if quiet_followup && stream.evidence.crisp_near_followup() {
                        stream
                            .evidence
                            .streak
                            .max(crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS)
                    } else {
                        stream.evidence.streak
                    };
                    verified.sustained_speech_ms = promoted_ms;
                    verified.followup_speech_triggered = promoted_ms >= self.extension_ms;
                    verified.barge_in_triggered = false;
                } else if matches!(mode, RefineMode::Armed { tts: true }) {
                    if verified.barge_in_triggered && stream.evidence.bridged_high_conf() {
                        verified.barge_in_streak_ms = verified
                            .barge_in_streak_ms
                            .max(stream.evidence.high_conf.count_ones() * WINDOW_MS);
                    }
                    if noisy_room {
                        // Loud-room TTS requires >= 6/8 (192 ms, matching MIN_SPEECH_MS)
                        // above-floor Silero support windows ending on speech, or a strict
                        // near-field harmonic corroborated rescue across AEC3 phase dips.
                        let votes = stream.evidence.support;
                        let support_ok = votes & 1 != 0
                            && votes.count_ones() >= NOISY_TTS_MIN_SUPPORT_WINDOWS;
                        let corroborated_rescue =
                            stream.evidence.noisy_corroborated(update, verified.peak_prob);
                        verified.barge_in_triggered =
                            (verified.barge_in_triggered && support_ok) || corroborated_rescue;
                        if corroborated_rescue {
                            verified.barge_in_streak_ms =
                                verified.barge_in_streak_ms.max(update.sustained_speech_ms);
                        }
                    } else if stream.evidence.corroborated(update) {
                        verified.barge_in_triggered = true;
                        verified.barge_in_streak_ms =
                            verified.barge_in_streak_ms.max(update.sustained_speech_ms);
                    }
                } else if matches!(mode, RefineMode::MediaBargeIn) {
                    // Media barge-in keeps the stricter >= 7/8 (224 ms) above-floor model
                    // vote bar and omits TTS harmonic rescue so periodic SFX never self-barge.
                    let votes = stream.evidence.support;
                    verified.barge_in_triggered &=
                        votes & 1 != 0 && votes.count_ones() >= MEDIA_MIN_SUPPORT_WINDOWS;
                } else if noisy_room {
                    let votes = stream.evidence.support;
                    verified.barge_in_triggered &=
                        votes & 1 != 0 && votes.count_ones() >= NOISY_TTS_MIN_SUPPORT_WINDOWS;
                }
                return verified;
            }
            // Fail back once. The first-stage detector has seen every frame,
            // including this one. Never reload a model in the capture loop.
            self.stream = None;
            log::warn!(event="quack_interruption_detector_fallback",detector="earshot";
                "Recurrent speech scoring unavailable");
        }
        update
    }

    pub fn interruption_voiced(&self) -> bool {
        self.stream.as_ref().map_or_else(
            || self.base.last_chunk_voiced(),
            |s| s.evidence.voiced || (s.evidence.support & 1 != 0 && self.base.last_chunk_voiced()),
        )
    }

    /// A lower-cost candidate can preserve an opening consonant in RAM.
    /// Only the sustained high-confidence streak can cause an uplink.
    pub fn followup_candidate(&self) -> bool {
        self.base.last_chunk_voiced() || self.interruption_voiced()
    }

    pub fn barge_in_speech_ms(&self) -> u32 {
        self.stream.as_ref().map_or_else(
            || self.base.barge_in_speech_ms(),
            |s| s.evidence.candidate_ms(),
        )
    }

    pub fn peak_coincident_windows(&self) -> u8 {
        self.stream
            .as_ref()
            .map_or(0, |s| s.evidence.peak_coincident_windows)
    }

    pub fn harmonic_voiced_windows(&self) -> u32 {
        self.stream
            .as_ref()
            .map_or(0, |s| s.evidence.harmonic_voiced_windows)
    }

    // Preserve the listening path separately from active speaker interruption.
    pub fn feed(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.base.feed(samples)
    }
    pub fn feed_during_playback(&mut self, samples: &[i16]) -> VadFrameUpdate {
        self.base.feed_during_playback(samples)
    }
    pub fn last_chunk_voiced(&self) -> bool {
        self.base.last_chunk_voiced()
    }
    pub fn noise_floor_dbfs(&self) -> f32 {
        self.base.noise_floor_dbfs()
    }
    pub fn seed_noise_floor_dbfs(&mut self, db: f32) {
        self.base.seed_noise_floor_dbfs(db)
    }

    /// One-shot recurrent Silero check over a recently buffered listening burst (`16 kHz` PCM)
    /// when local endpointing fires near `listen_deadline`. Fails closed when Silero is absent or
    /// fails prediction so Earshot music false-positives cannot earn extra grace. Admits short
    /// crisp commands (`>= 128 ms` at `MIN_CONFIDENCE = 0.90`) on initial listening and sustained
    /// speech (`>= FOLLOWUP_SPEECH_CONFIRM_MS` at `SUPPORT_CONFIDENCE = 0.62`) across all modes.
    pub fn verify_speech_burst(&mut self, samples: &[i16], strict_media: bool) -> bool {
        let Some(stream) = self.stream.as_mut() else {
            return false;
        };
        if samples.len() < WINDOW {
            return false;
        }
        let floor = (self.base.noise_floor_dbfs() + FOLLOWUP_MARGIN_DB).max(FOLLOWUP_FLOOR_DBFS);
        let min_sustained_ms = crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS;
        const SHORT_HIGH_CONF_MS: u32 = 4 * WINDOW_MS;
        stream.reset();
        let mut sustained = Evidence::default();
        let mut high_conf = Evidence::default();
        let mut confirmed = false;
        for chunk in samples.chunks_exact(WINDOW) {
            let arr: &[i16; WINDOW] = chunk.try_into().unwrap();
            let Some(prob) = stream.model.predict(arr) else {
                stream.reset();
                return false;
            };
            let rms = Level::of(chunk).rms_dbfs;
            let harmonic = rms >= floor && periodic(arr);
            sustained.periodic = (sustained.periodic << 1 | u8::from(harmonic)) & 0b1_1111;
            let sustained_hit =
                sustained.observe_window(prob, rms, floor, min_sustained_ms, true, harmonic)
                    || sustained.crisp_near_followup();
            let high_conf_hit = !strict_media
                && high_conf.observe_window(prob, rms, floor, SHORT_HIGH_CONF_MS, false, false);
            if sustained_hit || high_conf_hit {
                confirmed = true;
                break;
            }
        }
        stream.reset();
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harmonic_support_covers_low_and_high_voices_and_excludes_a_single_bump() {
        let mut bump = [0; WINDOW];
        bump[256] = 32000;
        assert!(!periodic(&bump));
        assert!(!periodic(&[0; WINDOW]));
        for hz in [80., 140., 220., 340., 440., 600.] {
            let tone = std::array::from_fn(|i| {
                let angle = std::f32::consts::TAU * hz * i as f32 / 16000.;
                (7200. * angle.sin() + 2600. * (angle * 2.).sin()) as i16
            });
            assert!(periodic(&tone), "{hz} Hz");
            let mut evidence = Evidence {
                periodic: 31,
                ..Default::default()
            };
            for _ in 0..10 {
                assert!(!evidence.observe(0.35, -12., -39., MIN_SPEECH_MS));
            }
            assert!(!evidence.corroborated(VadFrameUpdate {
                sustained_speech_ms: 320,
                barge_in_streak_ms: 320,
                ..Default::default()
            }));
        }
    }

    #[test]
    fn partial_model_evidence_is_measured_but_cannot_interrupt_on_its_own() {
        let mut e = Evidence::default();
        for p in [0.87, 0.85, 0.84] {
            assert!(!e.observe(p, -19., -28., MIN_SPEECH_MS));
        }
        assert_eq!(e.candidate_ms(), 96);
        assert_eq!(e.streak, 0);
        assert!(!e.corroborated(VadFrameUpdate::default()));
        assert!(!e.observe(0.9, -34., -28., MIN_SPEECH_MS));
        assert_eq!(e.candidate_ms(), 0);
    }

    #[test]
    fn attenuation_dips_need_joint_evidence_and_neither_detector_can_force_a_short_cutoff() {
        let base = VadFrameUpdate {
            sustained_speech_ms: 208,
            barge_in_streak_ms: 128,
            ..Default::default()
        };
        let mut e = Evidence {
            periodic: 0b10101,
            ..Default::default()
        };
        for p in [0.80, 0.7, 0.3, 0.5] {
            assert!(!e.observe(p, -20., -39., MIN_SPEECH_MS));
            assert!(!e.corroborated(base));
        }
        assert!(!e.observe(0.9, -24., -39., MIN_SPEECH_MS));
        assert!(e.corroborated(base));
        assert!(!e.corroborated(VadFrameUpdate {
            sustained_speech_ms: 144,
            ..base
        }));
        assert!(!e.corroborated(VadFrameUpdate {
            barge_in_streak_ms: 64,
            ..base
        }));
        e.periodic = 0b101;
        assert!(!e.corroborated(base));
        e.periodic = 0b10101;
        for _ in 0..4 {
            assert!(!e.observe(0.99, -57., -39., MIN_SPEECH_MS));
        }
        assert!(!e.corroborated(base));
    }

    #[test]
    fn a_strong_first_stage_can_replace_only_one_corroborating_window() {
        let strong = VadFrameUpdate {
            peak_prob: 0.96,
            sustained_speech_ms: 192,
            barge_in_streak_ms: 64,
            ..Default::default()
        };
        let mut e = Evidence {
            periodic: 0b11011,
            ..Default::default()
        };
        assert!(!e.observe(0.71, -18., -39., MIN_SPEECH_MS));
        assert!(!e.corroborated(strong));
        assert!(!e.observe(0.35, -17., -39., MIN_SPEECH_MS));
        assert!(e.corroborated(strong));
        assert!(!e.corroborated(VadFrameUpdate {
            peak_prob: 0.76,
            ..strong
        }));
        e.support = 0;
        assert!(!e.corroborated(strong));
    }

    #[test]
    fn periodic_echo_cannot_use_near_speech_rescue_or_borrow_an_expired_peak() {
        let base = VadFrameUpdate {
            sustained_speech_ms: 240,
            barge_in_streak_ms: 96,
            ..Default::default()
        };
        let mut e = Evidence {
            periodic: 0b11111,
            ..Default::default()
        };
        for _ in 0..8 {
            assert!(!e.observe(0.82, -26., -39., MIN_SPEECH_MS));
            assert!(!e.corroborated(base));
        }
        assert!(!e.observe(0.82, -19., -39., MIN_SPEECH_MS));
        assert!(e.corroborated(base));
        for _ in 0..8 {
            assert!(!e.observe(0.82, -26., -39., MIN_SPEECH_MS));
        }
        assert!(!e.corroborated(base));
        // Far-field speech still takes the normal high-confidence path.
        for _ in 1..6 {
            assert!(!e.observe(0.99, -36., -39., MIN_SPEECH_MS));
        }
        assert!(e.observe(0.99, -36., -39., MIN_SPEECH_MS));
    }

    #[test]
    fn delayed_confirmation_keeps_connected_words_without_reviving_an_earlier_aside() {
        let mut samples = [true; 64];
        samples[8..15].fill(false);
        samples[35..41].fill(false);
        assert_eq!(followup_frames(samples.into_iter(), true), 49 + 6);
        assert_eq!(followup_frames(samples.into_iter(), false), 28);
        samples[41] = false;
        assert_eq!(followup_frames(samples.into_iter(), true), 28);
        assert_eq!(followup_frames([false; 64].into_iter(), true), 28);
        assert_eq!(followup_frames([true; 90].into_iter(), true), 64);
    }

    #[test]
    fn one_gap_joins_syllables_but_two_gaps_reset_and_a_loud_bump_never_suffices() {
        let mut evidence = Evidence::default();
        for _ in 0..50 {
            assert!(!evidence.observe(0.1, -8., -35., MIN_SPEECH_MS));
            assert!(!evidence.observe(0.99, -42., -35., MIN_SPEECH_MS));
        }
        for _ in 0..5 {
            assert!(!evidence.observe(0.99, -30., -35., MIN_SPEECH_MS));
        }
        assert!(!evidence.observe(0.0, -30., -35., MIN_SPEECH_MS));
        assert!(!evidence.observe(0.0, -30., -35., MIN_SPEECH_MS));
        assert_eq!(evidence.streak, 0);
        for _ in 0..5 {
            assert!(!evidence.observe(0.99, -30., -35., MIN_SPEECH_MS));
        }
        assert!(!evidence.observe(0.2, -35., -35., MIN_SPEECH_MS));
        assert!(evidence.observe(0.99, -30., -35., MIN_SPEECH_MS));
        assert!(!evidence.observe(0.99, f32::NAN, -35., MIN_SPEECH_MS));
    }

    #[test]
    fn media_barge_in_requires_seven_support_windows_and_freezes_seeded_kitchen_noise_floor() {
        let mut vad = RoomVad::without_runtime(VadConfig::for_media_barge_in());

        // 6-window (192 ms) high-confidence burst does not reach the 7/8 (224 ms) media support
        // gate; 7 windows (224 ms, including a single consonant dip >= 0.62) satisfy both
        // >= 192 ms high-confidence streak and >= 7/8 above-floor support votes.
        let mut e = Evidence::default();
        for _ in 0..6 {
            let hit = e.observe(0.96, -24.0, -30.0, MIN_SPEECH_MS);
            assert!(!(hit && e.support.count_ones() >= 7));
        }
        assert_eq!(e.support.count_ones(), 6);
        // 7th window triggers once both >= 192 ms streak AND >= 7/8 support votes are met.
        assert!(e.observe(0.96, -24.0, -30.0, MIN_SPEECH_MS));
        assert_eq!(e.support.count_ones(), 7);

        // Seeded kitchen floor (-34 dBFS) stays frozen under AEC3 digital silence squelch when
        // feeding `feed_media_barge_in` (whereas `feed_armed(..., false)` would pull it down).
        vad.seed_noise_floor_dbfs(-34.0);
        let silence = [0i16; 320];
        for _ in 0..40 {
            let upd = vad.feed_media_barge_in(&silence);
            assert!(!upd.barge_in_triggered);
            assert!(
                upd.barge_in_threshold_dbfs.is_some_and(|t| t >= -26.01),
                "expected seeded kitchen media floor >= -26 dBFS, got {:?}",
                upd.barge_in_threshold_dbfs
            );
        }
        assert!(
            (vad.noise_floor_dbfs() - -34.0).abs() < 0.01,
            "feed_media_barge_in must freeze downward noise-floor adaptation during playback"
        );
    }

    #[test]
    fn quiet_followup_confirms_unstressed_adult_speech_while_echo_tail_keeps_strict_gate() {
        // Adult "Again!" in a quiet room: unstressed syllable (0.76) -> brief /g/ dip ->
        // stressed vowel (0.96) -> trailing nasal (0.74). Quiet follow-up confirms >= 260 ms
        // while echo-tail / barge-in stays strict at 0.90 and < 260 ms bursts never confirm.
        let probs = [0.76, 0.80, 0.20, 0.20, 0.96, 0.97, 0.94, 0.84, 0.78, 0.74, 0.70];
        let mut quiet = Evidence::default();
        let mut echo = Evidence::default();
        for p in probs {
            quiet.observe_mode(p, -24.0, -45.0, MIN_SPEECH_MS, true);
            echo.observe_mode(p, -24.0, -45.0, MIN_SPEECH_MS, false);
        }
        assert!(quiet.streak >= 260, "quiet followup streak={}", quiet.streak);
        assert!(echo.streak < 260, "echo_tail must stay strict at 0.90 (streak={})", echo.streak);

        // Echo-tail follow-up must keep max_gap=1: 4 qualifying windows + 3 silent windows +
        // 5 qualifying windows must reset across the silence and stay at 160 ms (< 260 ms).
        let mut echo_gap = Evidence::default();
        for p in [0.96, 0.96, 0.96, 0.96, 0.0, 0.0, 0.0, 0.96, 0.96, 0.96, 0.96, 0.96] {
            echo_gap.observe_mode(p, -24.0, -45.0, MIN_SPEECH_MS, false);
        }
        assert_eq!(echo_gap.streak, 160);

        // Short 96 ms baby grunt + silence still resets cleanly below 260 ms.
        let mut grunt = Evidence::default();
        for p in [0.95, 0.92, 0.85, 0.10, 0.10, 0.10, 0.10] {
            grunt.observe_mode(p, -24.0, -45.0, MIN_SPEECH_MS, true);
        }
        assert_eq!(grunt.streak, 0);
    }

    #[test]
    fn noisy_room_bridged_high_conf_and_corroborated_rescue_reject_140ms_transients_and_noise() {
        // 1. 4 high-conf windows (128 ms) + 2 dipped AEC3 windows (64 ms) + 2 high-conf windows
        //    (64 ms) reaches 6/8 high-confidence windows (`bridged_high_conf == true`) in 256 ms.
        let mut e = Evidence::default();
        for _ in 0..4 {
            assert!(!e.observe(0.96, -18.0, -26.0, MIN_SPEECH_MS));
            assert!(!e.bridged_high_conf());
        }
        for _ in 0..2 {
            assert!(!e.observe(0.20, -34.0, -26.0, MIN_SPEECH_MS));
            assert!(!e.bridged_high_conf());
        }
        assert!(!e.observe(0.96, -18.0, -26.0, MIN_SPEECH_MS));
        assert!(!e.bridged_high_conf());
        assert!(!e.observe(0.96, -18.0, -26.0, MIN_SPEECH_MS));
        assert!(e.bridged_high_conf());

        // 2. A >= 96 ms (3-window) pause between two <= 160 ms bursts can NEVER satisfy 6/8.
        let mut split = Evidence::default();
        for _ in 0..4 {
            split.observe(0.96, -18.0, -26.0, MIN_SPEECH_MS);
        }
        for _ in 0..3 {
            split.observe(0.10, -34.0, -26.0, MIN_SPEECH_MS);
            assert!(!split.bridged_high_conf());
        }
        for _ in 0..4 {
            split.observe(0.96, -18.0, -26.0, MIN_SPEECH_MS);
            assert!(!split.bridged_high_conf());
        }

        // 3. Noisy-room corroborated rescue requires >= 208 ms sustained first-stage speech,
        //    >= 6 post-reset windows, >= 3 near windows, >= 3 periodic windows, and >= 6/8
        //    support windows ending voiced (rejecting <= 5-window 140-160 ms transient bursts).
        let mut rescued = Evidence {
            periodic: 0b1_0111,
            ..Default::default()
        };
        let sustained = VadFrameUpdate {
            peak_prob: 0.95,
            sustained_speech_ms: 208,
            barge_in_streak_ms: 96,
            ..Default::default()
        };
        for p in [0.95, 0.94, 0.40, 0.80, 0.78, 0.84] {
            rescued.observe(p, -18.0, -26.0, MIN_SPEECH_MS);
        }
        assert_eq!(rescued.support.count_ones(), 5);
        assert!(
            !rescued.noisy_corroborated(sustained, 0.84),
            "5/8 support windows (160 ms) must not trigger noisy-room corroborated rescue"
        );
        rescued.observe(0.82, -18.0, -26.0, MIN_SPEECH_MS);
        assert_eq!(rescued.support.count_ones(), 6);
        assert_eq!(rescued.high_conf.count_ones(), 2);
        assert!(rescued.noisy_corroborated(sustained, 0.82));
        // 140-160 ms transient burst (< 208 ms sustained) MUST be rejected.
        assert!(!rescued.noisy_corroborated(
            VadFrameUpdate {
                sustained_speech_ms: 176,
                ..sustained
            },
            0.95
        ));
        // Distant/echo audio (not near-field >= -22 dBFS) MUST be rejected.
        rescued.near = 0;
        assert!(!rescued.noisy_corroborated(sustained, 0.95));
    }

    #[test]
    fn dual_neural_near_speech_triggers_on_diphthong_glide_and_rejects_short_bursts_and_echo() {
        // Positive: pitch-gliding ~180 ms opening word ("Wait") where fixed-lag periodic()
        // passes on 0–1 windows and Silero dips mid-diphthong (0.78 -> 0.40 -> 0.72 -> 0.85),
        // while near-field energy (>= -22 dBFS) and Earshot stay continuous (>= 176 ms).
        let mut glide = Evidence {
            periodic: 0b00001,
            ..Default::default()
        };
        for p in [0.78, 0.40, 0.72, 0.85] {
            assert!(!glide.observe(p, -19.0, -39.0, MIN_SPEECH_MS));
        }
        let earshot_ok = VadFrameUpdate {
            peak_prob: 0.85,
            sustained_speech_ms: 176,
            barge_in_streak_ms: 160,
            ..Default::default()
        };
        assert!(glide.corroborated(earshot_ok));

        // Positive: heavy double-talk where only 2 Silero support windows clear 0.62, requiring
        // >= 192 ms sustained Earshot speech and active support on the latest window.
        let mut heavy_dt = Evidence::default();
        for p in [0.65, 0.45, 0.60, 0.70] {
            assert!(!heavy_dt.observe(p, -20.0, -39.0, MIN_SPEECH_MS));
        }
        assert!(!heavy_dt.corroborated(earshot_ok)); // 176 ms < 192 ms
        assert!(heavy_dt.corroborated(VadFrameUpdate {
            sustained_speech_ms: 192,
            ..earshot_ok
        }));

        // Negative: 140 ms transient burst (< 176 ms sustained / < 160 ms barge-in streak).
        assert!(!glide.corroborated(VadFrameUpdate {
            sustained_speech_ms: 144,
            barge_in_streak_ms: 144,
            ..earshot_ok
        }));
        // Negative: trailing silence (first-stage prob dropped below SUPPORT_CONFIDENCE).
        assert!(!glide.corroborated(VadFrameUpdate {
            peak_prob: 0.20,
            ..earshot_ok
        }));
        // Negative: far-end residual echo (below -22 dBFS near-field gate).
        let mut echo = Evidence::default();
        for p in [0.80, 0.85, 0.88, 0.90] {
            echo.observe(p, -30.0, -39.0, MIN_SPEECH_MS);
        }
        assert!(!echo.corroborated(VadFrameUpdate {
            sustained_speech_ms: 208,
            barge_in_streak_ms: 192,
            ..earshot_ok
        }));
        // Negative: unvoiced cough / non-speech (latest Silero window below 0.62).
        glide.observe(0.20, -18.0, -39.0, MIN_SPEECH_MS);
        assert!(!glide.corroborated(earshot_ok));

        // Negative (P1 #3): disjoint loud non-speech bumps (`near=0b111000`) followed by distant
        // echo (`support=0b000111`, `near & support == 0`) must NEVER trigger — even if the
        // distant echo hits high confidence (>= 0.90).
        for echo_prob in [0.75f32, 0.95] {
            let mut disjoint = Evidence::default();
            for _ in 0..3 {
                disjoint.observe(0.15, -18.0, -39.0, MIN_SPEECH_MS);
            }
            for _ in 0..3 {
                disjoint.observe(echo_prob, -28.0, -39.0, MIN_SPEECH_MS);
            }
            assert_eq!(disjoint.near & disjoint.support, 0);
            assert!(
                !disjoint.corroborated(VadFrameUpdate {
                    sustained_speech_ms: 208,
                    barge_in_streak_ms: 192,
                    ..earshot_ok
                }),
                "disjoint near and support windows (echo_prob={echo_prob}) must never corroborate"
            );
        }

        // Negative: single loud bump + distant high-conf echo (only 1 near window) stays rejected.
        let mut single_bump = Evidence::default();
        single_bump.observe(0.95, -18.0, -39.0, MIN_SPEECH_MS);
        single_bump.observe(0.95, -28.0, -39.0, MIN_SPEECH_MS);
        single_bump.observe(0.95, -28.0, -39.0, MIN_SPEECH_MS);
        assert!(
            !single_bump.corroborated(VadFrameUpdate {
                sustained_speech_ms: 160,
                barge_in_streak_ms: 160,
                ..earshot_ok
            }),
            "single near bump with trailing distant echo must not trigger"
        );

        // Positive: crisp 180 ms opening word ("Wait,") with Silero GRU onset lag (2 near onset
        // windows warming up + 3 high-conf >= 0.90 windows with >= 1 recent coincident near
        // window) triggers cleanly at 160 ms before the comma pause.
        let mut short_wait = Evidence::default();
        short_wait.observe(0.55, -20.5, -39.0, MIN_SPEECH_MS);
        short_wait.observe(0.45, -20.8, -39.0, MIN_SPEECH_MS);
        short_wait.observe(0.92, -22.5, -39.0, MIN_SPEECH_MS);
        short_wait.observe(0.91, -21.0, -39.0, MIN_SPEECH_MS);
        short_wait.observe(0.95, -26.0, -39.0, MIN_SPEECH_MS);
        assert!(short_wait.corroborated(VadFrameUpdate {
            sustained_speech_ms: 160,
            barge_in_streak_ms: 160,
            ..earshot_ok
        }));
        assert!(!short_wait.corroborated(VadFrameUpdate {
            sustained_speech_ms: 144,
            barge_in_streak_ms: 144,
            ..earshot_ok
        }));

        // Negative (R2 P2 #1): loud non-speech clink (-18 dBFS, p=0.15) followed by moderate
        // -24 dBFS echo (p=0.65..0.90) has joint_near_support != 0 but near & support == 0;
        // dual-neural corroboration must reject it.
        let mut clink_then_echo = Evidence::default();
        clink_then_echo.observe(0.15, -18.0, -39.0, MIN_SPEECH_MS);
        for _ in 0..3 {
            clink_then_echo.observe(0.65, -24.0, -39.0, MIN_SPEECH_MS);
        }
        assert_eq!(clink_then_echo.near & clink_then_echo.support, 0);
        assert!(
            !clink_then_echo.corroborated(VadFrameUpdate {
                sustained_speech_ms: 208,
                barge_in_streak_ms: 192,
                ..earshot_ok
            }),
            "disjoint loud clink followed by -24 dBFS echo must not trigger dual-neural barge-in"
        );

        // Negative (P1 #3): expired joint windows followed by distant echo (`joint & 0b111 == 0`).
        let mut expired_joint = Evidence::default();
        for _ in 0..2 {
            expired_joint.observe(0.85, -18.0, -39.0, MIN_SPEECH_MS);
        }
        for _ in 0..3 {
            expired_joint.observe(0.75, -28.0, -39.0, MIN_SPEECH_MS);
        }
        assert_eq!(expired_joint.joint_near_support & 0b0111, 0);
        assert!(
            !expired_joint.corroborated(VadFrameUpdate {
                sustained_speech_ms: 208,
                barge_in_streak_ms: 192,
                ..earshot_ok
            }),
            "expired near+support overlap must not combine with later distant echo"
        );

        // Positive: `-22 dBFS` opening word whose 32 ms frames straddle `-20..-24 dBFS` with
        // trailing `/t/` release dipping to `0.55` while Earshot stays `>= 0.90` triggers cleanly.
        let mut straddle = Evidence::default();
        straddle.observe(0.68, -20.5, -39.0, MIN_SPEECH_MS);
        straddle.observe(0.78, -23.0, -39.0, MIN_SPEECH_MS);
        straddle.observe(0.55, -25.5, -39.0, MIN_SPEECH_MS);
        assert!(straddle.corroborated(VadFrameUpdate {
            peak_prob: 0.95,
            sustained_speech_ms: 192,
            barge_in_streak_ms: 160,
            ..earshot_ok
        }));
        // Negative: trailing unvoiced cough (`0.20 < 0.50`) still rejected.
        straddle.observe(0.20, -18.0, -39.0, MIN_SPEECH_MS);
        assert!(!straddle.corroborated(VadFrameUpdate {
            peak_prob: 0.95,
            sustained_speech_ms: 208,
            barge_in_streak_ms: 176,
            ..earshot_ok
        }));
    }

    #[test]
    fn reverberant_gap_enforces_40ms_reset_while_active_consonant_bridges_to_60ms() {
        // Codex P1 #4 counterexample: 140 ms burst (~4 Silero windows) followed by 80 ms
        // above-gate unvoiced reverb + 40 ms below-gate silence (= 120 ms = 3..4 Silero
        // windows without speech, Earshot sustained_speech_ms == 0). Every window cadence
        // (3 or 4 non-speech windows) must enforce the strict 40 ms hard reset.
        for unvoiced_windows in [3usize, 4] {
            let mut ev = Evidence::default();
            for _ in 0..4 {
                ev.observe(0.95, -18.0, -32.0, MIN_SPEECH_MS);
            }
            for _ in 0..unvoiced_windows {
                ev.observe(0.10, -28.0, -32.0, MIN_SPEECH_MS);
            }
            assert_eq!(
                ev.noisy_below_gate_reset_limit(false, 0),
                RESET_SAMPLES,
                "80 ms reverb + 40 ms below-gate ({unvoiced_windows} unvoiced windows) must hard-reset at 40 ms"
            );
        }

        // Positive: active vowel immediately followed by a 40 ms stop consonant (1..2 below-gate
        // Silero windows) retains recent high-confidence evidence and bridges to 60 ms.
        for consonant_windows in [1usize, 2] {
            let mut ev = Evidence::default();
            for _ in 0..3 {
                ev.observe(0.95, -18.0, -32.0, MIN_SPEECH_MS);
            }
            for _ in 0..consonant_windows {
                ev.observe(0.10, -40.0, -32.0, MIN_SPEECH_MS);
            }
            assert_eq!(
                ev.noisy_below_gate_reset_limit(false, 0),
                CONSONANT_BRIDGE_RESET_SAMPLES,
                "fresh 40 ms stop consonant ({consonant_windows} windows) must bridge to 60 ms"
            );
        }
    }

    #[test]
    fn crisp_near_followup_admits_loud_short_voiced_commands_and_rejects_music_tail_cough_clatter_and_soft_chatter() {
        // Synthetic voiced harmonic vowel (180 Hz + 360 Hz) is periodic; broadband noise cough
        // and impulsive kitchen clatter are aperiodic.
        let vowel: [i16; WINDOW] = std::array::from_fn(|i| {
            let a = std::f32::consts::TAU * 180.0 * i as f32 / 16000.0;
            (8_500.0 * a.sin() + 3_200.0 * (2.0 * a).sin()) as i16
        });
        assert!(periodic(&vowel), "synthetic voiced vowel must be periodic");

        let mut seed: u32 = 0x5EED_CAFE;
        let cough: [i16; WINDOW] = std::array::from_fn(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) as i16) / 2
        });
        assert!(!periodic(&cough), "broadband cough noise must stay aperiodic");

        let mut clatter = [0i16; WINDOW];
        clatter[80] = 28_000;
        clatter[81] = -24_000;
        clatter[290] = 22_000;
        assert!(!periodic(&clatter), "impulsive kitchen clatter must stay aperiodic");

        // Positive (Kitchen Dec 28 07:58:45 & 07:57:36 shapes): 192 ms (6 windows) and 224 ms
        // (7 windows) loud near-field voiced speech (-11.1 / -9.6 dBFS over -45 dBFS floor,
        // prob 0.88..0.89) promotes cleanly to FOLLOWUP_SPEECH_CONFIRM_MS in quiet follow-up.
        for (windows, rms, prob) in [(6usize, -11.1f32, 0.88f32), (7, -9.6, 0.89)] {
            let mut ev = Evidence::default();
            for _ in 0..windows {
                let p = periodic(&vowel);
                ev.observe_window(prob, rms, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, p);
            }
            assert_eq!(ev.streak, windows as u32 * WINDOW_MS);
            assert!(
                ev.crisp_near_followup(),
                "{windows} crisp near-field periodic windows ({rms} dBFS, prob={prob}) must promote"
            );
            let promoted = ev.streak.max(crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS);
            assert!(promoted >= crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS);
        }

        // Negative 1: Music / echo tail (`echo_tail = true` -> `quiet_followup = false`) keeps
        // the strict 0.90 gate and NEVER accumulates crisp_near_voiced even on loud periodic frames.
        let mut echo_tail = Evidence::default();
        for _ in 0..7 {
            echo_tail.observe_window(0.88, -11.1, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, false, true);
        }
        assert_eq!(echo_tail.streak, 0, "echo_tail must stay strict at 0.90");
        assert!(!echo_tail.crisp_near_followup());
        // Even a 0.95 loud periodic echo tail clears crisp_near_voiced across echo-tail windows.
        let mut echo_loud = Evidence::default();
        for _ in 0..6 {
            echo_loud.observe_window(0.95, -11.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, false, true);
        }
        assert_eq!(echo_loud.crisp_near_voiced, 0);
        assert!(!echo_loud.crisp_near_followup());

        // Negative 2: Aperiodic cough (loud -11 dBFS, 224 ms, high Silero prob) has harmonic == false.
        let mut cough_ev = Evidence::default();
        for _ in 0..7 {
            let p = periodic(&cough);
            cough_ev.observe_window(0.88, -11.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, p);
        }
        assert!(
            !cough_ev.crisp_near_followup(),
            "aperiodic cough must NOT promote crisp_near_followup"
        );
        assert!(cough_ev.streak < crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS);

        // Negative 3: Loud -6.2 dBFS kitchen clatter (impulsive, low/intermittent Silero prob).
        let mut clatter_ev = Evidence::default();
        for prob in [0.55f32, 0.62, 0.31, 0.45, 0.28, 0.40, 0.35] {
            let p = periodic(&clatter);
            clatter_ev.observe_window(prob, -6.2, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, p);
        }
        assert!(!clatter_ev.crisp_near_followup());
        assert!(clatter_ev.streak < crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS);

        // Negative 4: Mixed non-coincident sequence (2 aperiodic loud bumps at -11/0.20, 2 aperiodic
        // loud bursts at -11/0.88, then 4 periodic distant windows at -32/0.88): zero single windows
        // satisfy all four conditions simultaneously -> MUST NOT promote!
        let mut mixed = Evidence::default();
        for (prob, rms, harm) in [
            (0.20f32, -11.0f32, false),
            (0.20, -11.0, false),
            (0.88, -11.0, false),
            (0.88, -11.0, false),
            (0.88, -32.0, true),
            (0.88, -32.0, true),
            (0.88, -32.0, true),
            (0.88, -32.0, true),
        ] {
            mixed.observe_window(prob, rms, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, harm);
        }
        assert_eq!(mixed.streak, 192);
        assert_eq!(mixed.crisp_near_voiced, 0);
        assert!(
            !mixed.crisp_near_followup(),
            "non-coincident loud bumps + distant periodic speech must NEVER promote"
        );

        // Negative 5: Soft/distant chatter (-28 dBFS < -22 dBFS), < 192 ms baby grunt (5 windows),
        // marginal Silero confidence (0.76 < 0.85), and low-SNR noisy room (+10 dB < +15 dB)
        // all stay rejected.
        for (label, windows, rms, floor, prob) in [
            ("distant chatter", 7usize, -28.0f32, FOLLOWUP_FLOOR_DBFS, 0.89f32),
            ("160ms short grunt", 5, -11.0, FOLLOWUP_FLOOR_DBFS, 0.90),
            ("marginal prob", 7, -11.0, FOLLOWUP_FLOOR_DBFS, 0.76),
            ("noisy room low SNR", 7, -18.0, -28.0, 0.89),
        ] {
            let mut ev = Evidence::default();
            for _ in 0..windows {
                ev.observe_window(prob, rms, floor, MIN_SPEECH_MS, true, true);
            }
            assert!(
                !ev.crisp_near_followup(),
                "{label} must NOT promote crisp_near_followup"
            );
            assert!(
                ev.streak < crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS,
                "{label} must stay below FOLLOWUP_SPEECH_CONFIRM_MS"
            );
        }
    }

    #[test]
    fn quiet_followup_short_utterance_telemetry_tracks_coincident_and_harmonic_windows_and_resets()
    {
        // 1. Unit-level Evidence accounting: ignores echo-tail, aperiodic, below-floor, and
        //    sub-support windows; increments harmonic_voiced_windows on quiet-followup harmonic
        //    speech >= SUPPORT_CONFIDENCE and peak_coincident_windows on coincident crisp windows;
        //    retains peak across subsequent streak resets.
        let mut ev = Evidence::default();
        // Echo-tail loud harmonic speech does NOT count as quiet-followup telemetry.
        for _ in 0..4 {
            ev.observe_window(0.95, -14.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, false, true);
        }
        assert_eq!(ev.peak_coincident_windows, 0);
        assert_eq!(ev.harmonic_voiced_windows, 0);

        // Aperiodic, below-floor, and sub-support quiet-followup windows do NOT count.
        ev.observe_window(0.95, -14.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, false);
        ev.observe_window(0.95, -50.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, true);
        ev.observe_window(0.50, -14.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, true);
        assert_eq!(ev.peak_coincident_windows, 0);
        assert_eq!(ev.harmonic_voiced_windows, 0);

        // Two quiet-followup harmonic windows at SUPPORT_CONFIDENCE <= prob < CRISP_FOLLOWUP_MIN_PROB.
        for _ in 0..2 {
            ev.observe_window(0.72, -16.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, true);
        }
        assert_eq!(ev.harmonic_voiced_windows, 2);
        assert_eq!(ev.peak_coincident_windows, 0);

        // Three coincident crisp near-field harmonic windows advance both counters.
        for _ in 0..3 {
            ev.observe_window(0.90, -16.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, true);
        }
        assert_eq!(ev.harmonic_voiced_windows, 5);
        assert_eq!(ev.peak_coincident_windows, 3);

        // Silence clears active streak and bitmask, while peak telemetry survives until reset.
        for _ in 0..5 {
            ev.observe_window(0.05, -60.0, FOLLOWUP_FLOOR_DBFS, MIN_SPEECH_MS, true, false);
        }
        assert_eq!(ev.streak, 0);
        assert_eq!(ev.crisp_near_voiced, 0);
        assert_eq!(ev.peak_coincident_windows, 3);
        assert_eq!(ev.harmonic_voiced_windows, 5);

        // 2. Without-runtime RoomVad always returns 0.
        let no_rt = RoomVad::without_runtime(VadConfig::for_speaking_barge_in());
        assert_eq!(no_rt.peak_coincident_windows(), 0);
        assert_eq!(no_rt.harmonic_voiced_windows(), 0);

        // 3. Full RoomVad with Silero runtime increments both counters on quiet-followup harmonic
        //    speech and clears both on `reset()`.
        let mut vad = RoomVad::new(VadConfig::for_speaking_barge_in());
        if vad.is_recurrent() {
            vad.seed_noise_floor_dbfs(-55.0);
            let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/e2e-okay-alfred-what-time.wav");
            let samples: Vec<i16> = hound::WavReader::open(&wav_path)
                .unwrap()
                .samples::<i16>()
                .map(Result::unwrap)
                .collect();
            for chunk in samples.chunks_exact(320) {
                let _ = vad.feed_followup(chunk, false);
            }
            assert!(
                vad.harmonic_voiced_windows() > 0,
                "expected quiet-followup harmonic_voiced_windows > 0"
            );
            assert!(
                vad.peak_coincident_windows() > 0,
                "expected quiet-followup peak_coincident_windows > 0"
            );
            vad.reset();
            assert_eq!(vad.peak_coincident_windows(), 0);
            assert_eq!(vad.harmonic_voiced_windows(), 0);
        }
    }
}

#[cfg(all(test, any(feature = "webrtc-system", feature = "webrtc")))]
#[path = "room_vad/acoustic_tests.rs"]
mod acoustic_tests;
