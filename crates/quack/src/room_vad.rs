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
const FLOOR_DBFS: f32 = -39.0;
const FLOOR_MARGIN_DB: f32 = 8.0;
const NOISY_ROOM_GATE_DBFS: f32 = -32.;
const PEAK_MARGIN_DB: f32 = 10.;
/// Sustained below-gate silence (`80 ms` = four 20 ms capture frames) required to hard-reset
/// noisy-room interruption evidence: survives `40–60 ms` mid-word AEC3 double-talk dips while
/// still resetting cleanly inside `120 ms` gaps between separate short transients.
const RESET_SAMPLES: usize = 80 * 16;
const NOISY_TTS_MIN_SUPPORT_WINDOWS: u32 = 6;
const MEDIA_MIN_SUPPORT_WINDOWS: u32 = 7;
const NOISY_CORROBORATED_MIN_SUPPORT_WINDOWS: u32 = NOISY_TTS_MIN_SUPPORT_WINDOWS;
const NOISY_CORROBORATED_MIN_SUSTAINED_MS: u32 = 208;
const FOLLOWUP_FLOOR_DBFS: f32 = -45.0;
const FOLLOWUP_MARGIN_DB: f32 = 4.5;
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
    windows_since_reset: u32,
    support: u8,
    high_conf: u8,
    near: u8,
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

    fn observe_mode(
        &mut self,
        probability: f32,
        rms: f32,
        floor: f32,
        min_speech_ms: u32,
        quiet_followup: bool,
    ) -> bool {
        self.windows_since_reset = self.windows_since_reset.saturating_add(1);
        let above_floor = rms.is_finite() && rms >= floor;
        self.support =
            (self.support << 1) | u8::from(above_floor && probability >= SUPPORT_CONFIDENCE);
        self.near = (self.near << 1) | u8::from(above_floor && rms >= NEAR_SPEECH_DBFS);
        // Active speaker playback/echo-tail keeps the strict 0.90 barge-in gate so residual
        // TTS/media echo never self-interrupts; quiet-room post-media follow-up listening
        // (zero speaker audio for > 500 ms) uses Silero's 0.62 speech gate plus the +4.5 dB
        // above-floor RMS and 260 ms sustained duration requirements so crisp adult follow-ups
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
        self.voiced && self.streak >= min_speech_ms
    }

    /// Duration of the current acoustic candidate in either decision path.
    /// A positive candidate need not qualify for an interruption.
    fn candidate_ms(&self) -> u32 {
        self.streak.max(self.support.trailing_ones() * WINDOW_MS)
    }

    /// Echo attenuation can break up individual model and energy streaks.
    /// Require sustained first-stage speech plus agreement over recent
    /// windows. Only a strongly periodic signal can bridge a model dropout.
    fn corroborated(&self, base: VadFrameUpdate) -> bool {
        let harmonic = self.periodic.count_ones();
        // Deep cancellation can leave just one clear recurrent window.
        // The independent detector may supply one vote only when there
        // were multiple strong windows and it still hears speech now.
        let near_voice = self.near.count_ones() >= 2 && base.peak_prob >= MIN_CONFIDENCE;
        let supported = self.support.count_ones() + u32::from(near_voice);
        self.near != 0
            && base.sustained_speech_ms >= 160
            && ((harmonic >= 3 && supported >= 3 && base.barge_in_streak_ms >= 80)
                || (harmonic >= 4 && supported >= 2 && base.barge_in_streak_ms >= 48))
    }

    /// Six high-confidence (`>= MIN_CONFIDENCE`) above-floor windows within the last 8 windows
    /// (`256 ms`), ending on a voiced window: bridges up to a `64 ms` (2-window) mid-word AEC3
    /// double-talk dip while remaining mathematically impossible for `< 192 ms` transients
    /// (`<= 5` windows) or pauses `>= 96 ms` (`>= 3` silent windows).
    fn bridged_high_conf(&self) -> bool {
        self.voiced && self.high_conf.count_ones() >= NOISY_TTS_MIN_SUPPORT_WINDOWS
    }

    /// Strong near-field harmonic rescue for noisy-room TTS barge-in when an AEC3 echo-boundary
    /// dip drops 1–2 Silero windows below `MIN_CONFIDENCE`. Requires `>= 208 ms` sustained
    /// first-stage speech, `>= 6` post-reset windows (`>= 192 ms` since any noisy-room silence
    /// wipe, preventing a `140 ms` transient burst after a `120 ms` gap from inheriting prior
    /// first-stage hangover), `>= 3` near-field windows, `>= 3` periodic windows, `>= 6/8`
    /// above-floor Silero support windows ending on speech, and high-confidence Silero agreement
    /// so steady kitchen noise and self-echo stay rejected.
    fn noisy_corroborated(&self, base: VadFrameUpdate, peak_prob: f32) -> bool {
        self.corroborated(base)
            && base.sustained_speech_ms >= NOISY_CORROBORATED_MIN_SUSTAINED_MS
            && self.windows_since_reset >= NOISY_CORROBORATED_MIN_SUPPORT_WINDOWS
            && self.near.count_ones() >= 3
            && self.periodic.count_ones() >= 3
            && (self.support & 1 != 0)
            && self.support.count_ones() >= NOISY_CORROBORATED_MIN_SUPPORT_WINDOWS
            && (self.voiced || peak_prob >= MIN_CONFIDENCE || self.high_conf.count_ones() >= 2)
    }
}

struct Stream {
    model: SileroVad,
    started: bool,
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
                if tts_harmonic {
                    let voiced = rms >= gate && periodic(&self.pending);
                    self.evidence.periodic =
                        (self.evidence.periodic << 1 | u8::from(voiced)) & 0b1_1111;
                }
                let observed = self.evidence.observe_mode(
                    probability,
                    rms,
                    gate,
                    min_speech_ms,
                    quiet_followup,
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
        if let Some(stream) = self.stream.as_mut() {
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
                    // overlapping 32 ms model windows. Brief 40-60 ms mid-word
                    // AEC3 dips survive without wiping evidence; sustained
                    // >= 80 ms silence below gate hard-resets before separate
                    // short transients can merge.
                    let gate = floor.max(stream.recent_peak - PEAK_MARGIN_DB);
                    verified.barge_in_threshold_dbfs = Some(gate);
                    if Level::of(samples).rms_dbfs < gate {
                        stream.below_gate = stream.below_gate.saturating_add(samples.len());
                        if stream.below_gate >= RESET_SAMPLES {
                            stream.evidence = Evidence::default();
                            verified.barge_in_streak_ms = 0;
                            verified.barge_in_triggered = false;
                        }
                    } else {
                        stream.below_gate = 0;
                    }
                }
                if followup {
                    verified.sustained_speech_ms = stream.evidence.streak;
                    verified.followup_speech_triggered =
                        stream.evidence.streak >= self.extension_ms;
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
}

#[cfg(all(test, any(feature = "webrtc-system", feature = "webrtc")))]
#[path = "room_vad/acoustic_tests.rs"]
mod acoustic_tests;
