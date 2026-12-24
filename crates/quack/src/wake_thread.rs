// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The wake word thread: consumes the capture frames. In `Wake` mode it runs the detector(s)
//! and reports detections; in `Stream` mode it bypasses the detector and forwards the frames
//! to the core; in `Enroll` mode it forwards frames non-blockingly to the on-device enrollment
//! worker; in `Off` mode it drops them.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio::{CaptureFrame, WakeCaptureFrame};

use crate::core::{CoreEvent, MicControl, MicMode};

/// Frames of audio from before a detection sent with the utterance (8 x 20 ms).
const PRE_ROLL_FRAMES: usize = 8;
/// Start-of-sound grace window before arming local neural-VAD barge-in during `MediaPlaying`
/// so WebRTC AEC3 settles on speaker onset transients (matches `FollowupPolicy::media_barge_in_grace`).
const MEDIA_BARGE_IN_GRACE_MS: u32 = 650;
/// Pre-roll frames buffered during `MediaPlaying` VAD confirmation (16 x 20 ms = 320 ms) so
/// the user's interrupting opening words reach Gemini Live cleanly once `LocalBargeIn` fires.
const MEDIA_BARGE_IN_PREROLL_FRAMES: usize = 16;
/// Pre-AGC2 quiet-room RMS floor (dBFS) for Sound Pack `MediaBargeInGuard`.
/// WHY: `ambient_noise_floor_dbfs` is measured on pre-AGC2 `wake_samples`, whereas `frame.samples`
/// carries up to +24 dB of AGC2 gain. Requiring real pre-AGC2 speech energy (`>= floor + 8 dB`
/// and `>= -38 dBFS`) prevents `-44 dBFS` residual echo or distant room murmurs boosted by AGC2
/// from cutting off Sound Packs mid-play and jumping prematurely into `Listening`.
const MEDIA_BARGE_IN_PRE_AGC_FLOOR_DBFS: f32 = -38.0;
const MEDIA_BARGE_IN_PRE_AGC_MARGIN_DB: f32 = 8.0;
const MEDIA_BARGE_IN_PRE_AGC_MIN_MS: u32 = 160;
const MEDIA_BARGE_IN_PRE_AGC_GAP_MS: u32 = 60;
/// Hangover window (ms) keeping [`WakeVadGate`] open after observed human speech so a
/// `microWakeWord` sliding window completing ~240 ms after a voiceless final plosive (`/k/`)
/// still clears the gate without depending on trailing silence frames.
const WAKE_VAD_HANGOVER_MS: u32 = 650;
/// Tighter hangover window (ms) for neural `WhisperWake` dispatch after voiced speech drops:
/// bridges brief inter-word pauses while letting `WhisperWakeGroup`'s single post-speech tail
/// evaluation finish cleanly without burning CPU over 650 ms of trailing silence.
const WAKE_NEURAL_HANGOVER_MS: u32 = 220;
/// Bounded neural `WhisperWake` hangover window (ms) while external media plays so brief AEC3
/// residual-echo-suppressor dips between `"Hey"` and `"Quack"` survive without self-latching over
/// continuous media bleed.
const WAKE_NEURAL_MEDIA_HANGOVER_MS: u32 = 260;
/// Minimum onset SNR margin (dB) above `WakeVadGate`'s adaptive noise floor required before
/// opening neural `WhisperWake` dispatch, matching `VadConfig::for_wake_gate().voiced_margin_db`
/// so active-music AEC3 double-talk still dispatches cleanly while keeping ambient duty under 15%.
const WAKE_NEURAL_ONSET_MARGIN_DB: f32 = 2.5;
/// Relaxed VAD voiced SNR margin (dB) during active external media playback when residual speaker
/// bleed lifts `noise_floor_dbfs`, preventing far-field `"Hey Quack"` from being choked off before
/// reaching `WhisperWake`.
const WAKE_MEDIA_VOICED_MARGIN_DB: f32 = 1.5;
/// Initial neural onset SNR margin (dB) during active external media playback before sustained
/// low-level media bleed is observed.
const WAKE_NEURAL_MEDIA_ONSET_MARGIN_DB: f32 = 2.0;
/// Moderate neural onset SNR margin (dB) above the adaptive media-bleed floor during sustained
/// low-level media bleed (`+3.0 dB` instead of `+6.0 dB`), paired with a 3-frame (`60 ms`)
/// consecutive onset streak so single-frame `-45 dBFS` dialogue crests stay well below 25% eval
/// duty while AEC3-attenuated `"Hey Quack"` over `-36 dBFS` music bleed opens cleanly.
const WAKE_NEURAL_MEDIA_SUSTAINED_ONSET_MARGIN_DB: f32 = 3.0;
/// Consecutive voiced frames (`3 x 20 ms = 60 ms`) above the sustained-bleed onset threshold
/// required before opening neural dispatch during sustained media bleed, rejecting brief bleed
/// vowel crests while admitting real foreground syllables within 60 ms.
const WAKE_NEURAL_MEDIA_SUSTAINED_STREAK_FRAMES: u32 = 3;
/// Bounded post-onset hangover refresh budget (ms) granted once a real foreground speech transient
/// clears the sustained-bleed onset gate, keeping neural dispatch alive through `"Quack"` right
/// after `"Hey"` without self-latching over continuous music bleed.
const WAKE_NEURAL_MEDIA_REFRESH_BUDGET_MS: u32 = 220;
/// Short hangover floor (ms) maintained while consuming [`WAKE_NEURAL_MEDIA_REFRESH_BUDGET_MS`].
const WAKE_NEURAL_MEDIA_REFRESH_HANGOVER_MS: u32 = 200;
/// Continuation SNR margin (dB) above `media_bleed_floor_dbfs` eligible for bounded post-onset
/// hangover refresh during active media playback.
const WAKE_NEURAL_MEDIA_REFRESH_MARGIN_DB: f32 = 1.5;
/// Residual pre-AGC media bleed ceiling (`-38.0 dBFS`) below which AEC3 echo suppression is clean
/// enough to relax stacked media bypass margins.
const WAKE_MEDIA_LOW_BLEED_FLOOR_DBFS: f32 = -38.0;
/// Cumulative voiced duration (ms) of low-level media bleed before tightening to
/// [`WAKE_NEURAL_MEDIA_SUSTAINED_ONSET_MARGIN_DB`].
const WAKE_MEDIA_SUSTAINED_BLEED_MS: u32 = 600;
/// Upper/lower bounds (dBFS) for the low-level media-bleed floor tracker so real near/mid-field
/// wake speech (`-26 dBFS`) never pulls the bleed floor up against itself.
const WAKE_MEDIA_BLEED_FLOOR_MAX_DBFS: f32 = -36.0;
const WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS: f32 = -65.0;
const WAKE_MEDIA_BLEED_ALPHA_UP: f32 = 0.08;
const WAKE_MEDIA_BLEED_ALPHA_DOWN: f32 = 0.01;
/// Sentinel quiet-NaN bit pattern representing `None` for atomic `adapt_max_neg_margin` storage.
const NO_MARGIN_BITS: u32 = 0x7fc0_0000;
/// Rolling 1.0 s (50 x 20 ms) utterance peak RMS buffer used by high-confidence bypass so
/// post-word silence (+180..+300 ms after `"Quack"`) never masks the actual wake phrase energy.
const UTTERANCE_RMS_WINDOW_FRAMES: usize = 50;
/// Cold-start warmup frames (3 x 20 ms = 60 ms) skipped after `new()`/`reset()` so `earshot`'s
/// RNN hidden state settles on ambient room noise without opening the gate on step onset.
const WAKE_VAD_WARMUP_FRAMES: u32 = 3;
/// Consecutive voiced / high-prob frames (`2 x 20 ms = 40 ms`) required to open [`WakeVadGate`],
/// rejecting isolated 16 ms broadband spikes while opening within the first vowel of speech.
const WAKE_VAD_MIN_STREAK_FRAMES: u32 = 2;
/// Grace period (in audio ms) after entering `MicMode::Stream` before re-wake detections can
/// fire, ensuring the triggering wake utterance tail never double-fires while allowing a user
/// to say "Hey Quack" again during a stale `Listening` or follow-up window.
const STREAM_REWAKE_GRACE_MS: u64 = 2_000;
/// Consecutive non-speech window (ms, on top of `WakeVadGate`'s 650 ms hangover = ~1.65 s total)
/// during `MicMode::Stream` before relaxing the MVDR covariance freeze so long Gemini Live
/// conversations seamlessly adapt if a range hood or kitchen faucet turns on/off mid-chat, while
/// keeping `Wake -> Stream` transitions and natural spoken pauses 100% frozen.
const STREAM_SPATIAL_UNFREEZE_SILENCE_MS: u64 = 1_000;

/// ESPHome-style dual-stage neural VAD gate: requires `NeuralVad` to observe genuine
/// RMS + SNR-qualified human speech (`update.voice_active`) within the last `650 ms` before a
/// `microWakeWord` detection fires, and enforces a tighter onset + `220 ms` hangover gate
/// (`neural_speech_active`) for `WhisperWake` ONNX dispatch.
pub struct WakeVadGate {
    vad: audio::NeuralVad,
    warmup_frames_left: u32,
    speech_streak_frames: u32,
    hangover_remaining_ms: u32,
    neural_hangover_remaining_ms: u32,
    media_mode: bool,
    media_bleed_floor_dbfs: f32,
    /// Unbounded slow-decay media-level envelope (including frames > -36 dBFS such as loud vocals)
    /// used strictly to decide whether residual playback bleed is genuinely quiet enough to relax
    /// media-mode wake penalties.
    media_bleed_relax_dbfs: f32,
    media_active_ms: u32,
    media_voiced_ms: u32,
    media_onset_streak_frames: u32,
    media_refresh_budget_ms: u32,
}

impl WakeVadGate {
    pub fn new() -> Self {
        Self {
            // Inner VAD keeps hangover_ms = 0 so WakeVadGate owns the exact hangover windows,
            // with relaxed SNR margin (`VadConfig::for_wake_gate()`) for noisy kitchen recall.
            vad: audio::NeuralVad::new(audio::VadConfig::for_wake_gate()),
            warmup_frames_left: WAKE_VAD_WARMUP_FRAMES,
            speech_streak_frames: 0,
            hangover_remaining_ms: 0,
            neural_hangover_remaining_ms: 0,
            media_mode: false,
            media_bleed_floor_dbfs: WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS,
            media_bleed_relax_dbfs: -20.0,
            media_active_ms: 0,
            media_voiced_ms: 0,
            media_onset_streak_frames: 0,
            media_refresh_budget_ms: 0,
        }
    }

    pub fn reset(&mut self) {
        self.vad.reset();
        self.warmup_frames_left = WAKE_VAD_WARMUP_FRAMES;
        self.speech_streak_frames = 0;
        self.hangover_remaining_ms = 0;
        self.neural_hangover_remaining_ms = 0;
        self.media_bleed_floor_dbfs = WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS;
        self.media_bleed_relax_dbfs = -20.0;
        self.media_active_ms = 0;
        self.media_voiced_ms = 0;
        self.media_onset_streak_frames = 0;
        self.media_refresh_budget_ms = 0;
    }

    pub fn is_warmed_up(&self) -> bool {
        self.warmup_frames_left == 0
    }

    pub fn feed(&mut self, samples: &[i16]) -> bool {
        self.feed_with_playback(samples, false, false)
    }

    /// Feeds one pre-AGC2 capture frame with awareness of active external media playback.
    /// When `external_media_playing` is `true`, freezes downward noise-floor adaptation, tracks
    /// low-level media bleed, and requires fresh `onset_energy_ok` to re-arm bounded (`<= 260 ms`)
    /// neural hangover so continuous `-45 dBFS` dialogue bleed never self-latches while overlaid
    /// wake speech still opens cleanly.
    pub fn feed_with_media(&mut self, samples: &[i16], external_media_playing: bool) -> bool {
        self.feed_with_playback(samples, external_media_playing, external_media_playing)
    }

    /// Feeds one capture frame while optionally freezing downward noise-floor adaptation
    /// (`freeze_floor_down = true` during `MicMode::Stream` / TTS / Sound Packs / external media)
    /// so WebRTC AEC3 silence squelch (`-55..-60 dBFS`) never collapses a kitchen noise floor.
    pub fn feed_with_playback(
        &mut self,
        samples: &[i16],
        external_media_playing: bool,
        freeze_floor_down: bool,
    ) -> bool {
        if external_media_playing != self.media_mode {
            self.media_mode = external_media_playing;
            let mut cfg = audio::VadConfig::for_wake_gate();
            if external_media_playing {
                cfg.voiced_margin_db = WAKE_MEDIA_VOICED_MARGIN_DB;
                self.media_bleed_relax_dbfs = -20.0;
                self.media_active_ms = 0;
            } else {
                self.media_bleed_floor_dbfs = WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS;
                self.media_bleed_relax_dbfs = -20.0;
                self.media_active_ms = 0;
                self.media_voiced_ms = 0;
                self.media_onset_streak_frames = 0;
                self.media_refresh_budget_ms = 0;
            }
            self.vad.set_config(cfg);
        }
        let frame_ms = ((samples.len() as u64 * 1000) / audio::CAPTURE_RATE as u64) as u32;
        let frame_rms_dbfs = audio::Level::of(samples).rms_dbfs;
        let update = if freeze_floor_down {
            self.vad.feed_during_playback(samples)
        } else {
            self.vad.feed(samples)
        };
        if self.warmup_frames_left > 0 {
            self.warmup_frames_left -= 1;
            self.speech_streak_frames = 0;
            self.hangover_remaining_ms = 0;
            self.neural_hangover_remaining_ms = 0;
            self.media_onset_streak_frames = 0;
            self.media_refresh_budget_ms = 0;
            return false;
        }
        if external_media_playing {
            self.media_active_ms = self.media_active_ms.saturating_add(frame_ms).min(10_000);
            if frame_rms_dbfs.is_finite() {
                let clamped = frame_rms_dbfs.clamp(WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS, 0.0);
                let relax_alpha = if clamped > self.media_bleed_relax_dbfs { 0.35 } else { 0.03 };
                self.media_bleed_relax_dbfs = (self.media_bleed_relax_dbfs
                    + relax_alpha * (clamped - self.media_bleed_relax_dbfs))
                    .clamp(WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS, 0.0);
            }
            if frame_rms_dbfs.is_finite() && frame_rms_dbfs <= WAKE_MEDIA_BLEED_FLOOR_MAX_DBFS {
                let target = frame_rms_dbfs
                    .clamp(WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS, WAKE_MEDIA_BLEED_FLOOR_MAX_DBFS);
                let alpha = if target > self.media_bleed_floor_dbfs {
                    WAKE_MEDIA_BLEED_ALPHA_UP
                } else {
                    WAKE_MEDIA_BLEED_ALPHA_DOWN
                };
                self.media_bleed_floor_dbfs = (self.media_bleed_floor_dbfs
                    + alpha * (target - self.media_bleed_floor_dbfs))
                    .clamp(WAKE_MEDIA_BLEED_FLOOR_MIN_DBFS, WAKE_MEDIA_BLEED_FLOOR_MAX_DBFS);
            }
            if update.voice_active
                && frame_rms_dbfs.is_finite()
                && frame_rms_dbfs <= WAKE_MEDIA_BLEED_FLOOR_MAX_DBFS
            {
                self.media_voiced_ms = self.media_voiced_ms.saturating_add(frame_ms).min(4_000);
            } else if !update.voice_active {
                self.media_voiced_ms = self.media_voiced_ms.saturating_sub(frame_ms / 4);
            }
        }
        if update.voice_active {
            self.speech_streak_frames = self.speech_streak_frames.saturating_add(1);
            let sustained_media_bleed =
                external_media_playing && self.media_voiced_ms >= WAKE_MEDIA_SUSTAINED_BLEED_MS;
            let vad_thresh = self.vad.noise_floor_dbfs()
                + if external_media_playing {
                    WAKE_NEURAL_MEDIA_ONSET_MARGIN_DB
                } else {
                    WAKE_NEURAL_ONSET_MARGIN_DB
                };
            let threshold_dbfs = if external_media_playing {
                // Keep the sustained-bleed SNR margin strictly anchored to the capped low-level
                // `media_bleed_floor_dbfs` so loud media raising `vad.noise_floor_dbfs()` never
                // stacks extra margin onto the higher VAD floor.
                let bleed_margin = if sustained_media_bleed {
                    WAKE_NEURAL_MEDIA_SUSTAINED_ONSET_MARGIN_DB
                } else {
                    WAKE_NEURAL_MEDIA_ONSET_MARGIN_DB
                };
                vad_thresh.max(self.media_bleed_floor_dbfs + bleed_margin)
            } else {
                vad_thresh
            };
            let frame_above_threshold =
                frame_rms_dbfs.is_finite() && frame_rms_dbfs >= threshold_dbfs;
            if external_media_playing && frame_above_threshold {
                self.media_onset_streak_frames = self.media_onset_streak_frames.saturating_add(1);
            } else {
                self.media_onset_streak_frames = 0;
            }
            if self.speech_streak_frames >= WAKE_VAD_MIN_STREAK_FRAMES {
                self.hangover_remaining_ms = WAKE_VAD_HANGOVER_MS;
                let neural_hangover_ms = if external_media_playing {
                    WAKE_NEURAL_MEDIA_HANGOVER_MS
                } else {
                    WAKE_NEURAL_HANGOVER_MS
                };
                let onset_energy_ok = if sustained_media_bleed {
                    self.media_onset_streak_frames >= WAKE_NEURAL_MEDIA_SUSTAINED_STREAK_FRAMES
                } else {
                    frame_above_threshold
                };
                if external_media_playing {
                    // During external media playback, require confirmed foreground onset energy
                    // above the bleed floor, then allow a bounded post-onset hangover refresh
                    // (`<= 220 ms`) while voiced continuation stays above the bleed floor so the
                    // second syllable (`"Quack"`) isn't cut off without self-latching on music.
                    let refresh_threshold_dbfs = vad_thresh
                        .max(self.media_bleed_floor_dbfs + WAKE_NEURAL_MEDIA_REFRESH_MARGIN_DB);
                    let refresh_ok = self.neural_hangover_remaining_ms > 0
                        && self.media_refresh_budget_ms > 0
                        && frame_rms_dbfs.is_finite()
                        && frame_rms_dbfs >= refresh_threshold_dbfs;
                    if onset_energy_ok {
                        self.neural_hangover_remaining_ms = neural_hangover_ms;
                        self.media_refresh_budget_ms = WAKE_NEURAL_MEDIA_REFRESH_BUDGET_MS;
                    } else if refresh_ok {
                        self.neural_hangover_remaining_ms = self
                            .neural_hangover_remaining_ms
                            .max(WAKE_NEURAL_MEDIA_REFRESH_HANGOVER_MS);
                        self.media_refresh_budget_ms =
                            self.media_refresh_budget_ms.saturating_sub(frame_ms);
                    } else {
                        self.neural_hangover_remaining_ms =
                            self.neural_hangover_remaining_ms.saturating_sub(frame_ms);
                        if self.neural_hangover_remaining_ms == 0 {
                            self.media_refresh_budget_ms = 0;
                        }
                    }
                } else if self.neural_hangover_remaining_ms > 0 || onset_energy_ok {
                    self.neural_hangover_remaining_ms = neural_hangover_ms;
                } else {
                    self.neural_hangover_remaining_ms =
                        self.neural_hangover_remaining_ms.saturating_sub(frame_ms);
                }
            } else {
                self.hangover_remaining_ms = self.hangover_remaining_ms.saturating_sub(frame_ms);
                self.neural_hangover_remaining_ms =
                    self.neural_hangover_remaining_ms.saturating_sub(frame_ms);
                if self.neural_hangover_remaining_ms == 0 {
                    self.media_refresh_budget_ms = 0;
                }
            }
        } else {
            self.speech_streak_frames = 0;
            self.media_onset_streak_frames = 0;
            self.hangover_remaining_ms = self.hangover_remaining_ms.saturating_sub(frame_ms);
            self.neural_hangover_remaining_ms =
                self.neural_hangover_remaining_ms.saturating_sub(frame_ms);
            if self.neural_hangover_remaining_ms == 0 {
                self.media_refresh_budget_ms = 0;
            }
        }
        self.is_open()
    }

    #[cfg(test)]
    fn seed_noise_floor_dbfs(&mut self, floor_dbfs: f32) {
        self.vad.seed_noise_floor_dbfs(floor_dbfs);
    }

    pub fn is_open(&self) -> bool {
        self.hangover_remaining_ms > 0
    }

    /// True strictly when `NeuralVad` confirmed speech-like onset energy above the adaptive
    /// noise floor (`+WAKE_NEURAL_ONSET_MARGIN_DB`), held only for `WAKE_NEURAL_HANGOVER_MS`
    /// (`220 ms`) to keep `WhisperWake` ONNX dispatch bounded well under 15% in ambient rooms.
    pub fn neural_speech_active(&self) -> bool {
        self.neural_hangover_remaining_ms > 0
    }

    pub fn hangover_remaining_ms(&self) -> u64 {
        u64::from(self.hangover_remaining_ms)
    }

    pub fn noise_floor_dbfs(&self) -> f32 {
        self.vad.noise_floor_dbfs()
    }

    /// Effective pre-AGC residual media-bleed level (dBFS) used for wake threshold relaxation:
    /// requires >= 1 s of measured playback and includes loud vocal frames (> -36 dBFS) so loud
    /// vocal music or initial startup frames can never falsely relax media wake penalties.
    pub fn effective_media_bleed_dbfs(&self) -> f32 {
        if !self.media_mode || self.media_active_ms < 1_000 {
            return -20.0;
        }
        self.media_bleed_floor_dbfs
            .max(self.media_bleed_relax_dbfs)
            .max(self.vad.noise_floor_dbfs())
    }
}

/// Zero-PII wake engine runtime & online-adaptation health snapshot for `core.rs` / `quackctl health`.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeTelemetrySnapshot {
    /// Total wake detector evaluations completed across active sessions.
    pub evals_total: u64,
    /// Total `MicMode::Wake` frames during which neural wake dispatch (`WhisperWake`) was active.
    pub eval_frames_total: u64,
    /// Total `MicMode::Wake` frames observed by the wake thread.
    pub wake_frames_total: u64,
    /// Cumulative multi-thread wake CPU time in microseconds across active sessions.
    pub eval_total_cpu_us: u64,
    /// Percentage of `MicMode::Wake` frames with active neural wake dispatch (`0.0..=100.0`).
    pub eval_duty_pct: f32,
    /// Multi-thread wake CPU utilization as `%` of 1 core over `MicMode::Wake` audio duration
    /// (sum of `wake-whisper` coordinator + ONNX Runtime intra-op worker pool threads).
    pub eval_total_cpu_pct: f32,
    /// Confirmed positive-turn embeddings retained across active `WhisperWake` slots.
    pub adapt_pos: u32,
    /// Rejected false-wake embeddings retained across active `WhisperWake` slots.
    pub adapt_fp: u32,
    /// Minimum negative-bank safety margin (`threshold - max_neg_score`) across adapted slots.
    pub adapt_max_neg_margin: Option<f32>,
}

/// Per-interval wake duty & CPU rollup computed by diffing two [`WakeTelemetrySnapshot`]s.
///
/// Prevents process-lifetime cumulative averages from masking burst spikes or smearing a noisy
/// boot window across hours of quiet silence.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WakeRollupInterval {
    /// Wake detector evaluations completed during this rollup interval.
    pub evals_delta: u64,
    /// Wake detector evaluation rate during this interval (`None` if `elapsed_secs <= 0` or non-finite).
    pub evals_per_min: Option<f32>,
    /// Percentage of `MicMode::Wake` frames in this interval with active neural wake dispatch.
    pub eval_duty_pct: f32,
    /// Multi-thread wake CPU utilization as `%` of 1 core over this interval's `MicMode::Wake` audio.
    pub eval_total_cpu_pct: f32,
}

impl WakeTelemetrySnapshot {
    /// Computes per-interval wake rollup metrics since an earlier snapshot `prev` over
    /// `elapsed_secs`. Safe across counter resets, zero-frame intervals, and non-finite inputs.
    pub fn interval_since(&self, prev: &Self, elapsed_secs: f32) -> WakeRollupInterval {
        let evals_delta = self.evals_total.saturating_sub(prev.evals_total);
        let delta_eval_frames = self.eval_frames_total.saturating_sub(prev.eval_frames_total);
        let delta_wake_frames = self.wake_frames_total.saturating_sub(prev.wake_frames_total);
        let delta_cpu_us = self.eval_total_cpu_us.saturating_sub(prev.eval_total_cpu_us);

        let eval_duty_pct = if delta_wake_frames == 0 {
            0.0
        } else {
            let pct = ((delta_eval_frames as f64 / delta_wake_frames as f64) * 100.0) as f32;
            if pct.is_finite() {
                pct.clamp(0.0, 100.0)
            } else {
                0.0
            }
        };

        let eval_total_cpu_pct = if delta_wake_frames == 0 {
            0.0
        } else {
            let wake_audio_s = delta_wake_frames as f64 * (audio::FRAME_MS as f64 / 1000.0);
            let cpu_s = delta_cpu_us as f64 / 1_000_000.0;
            let pct = ((cpu_s / wake_audio_s) * 100.0) as f32;
            if pct.is_finite() { pct.max(0.0) } else { 0.0 }
        };

        let evals_per_min = (elapsed_secs.is_finite() && elapsed_secs > 0.0)
            .then(|| evals_delta as f32 / (elapsed_secs / 60.0))
            .filter(|v| v.is_finite());

        WakeRollupInterval {
            evals_delta,
            evals_per_min,
            eval_duty_pct,
            eval_total_cpu_pct,
        }
    }
}

/// Lock-free atomic wake engine telemetry accumulator updated on the wake thread.
pub struct WakeTelemetry {
    evals_total: AtomicU64,
    eval_frames_total: AtomicU64,
    wake_frames_total: AtomicU64,
    eval_total_cpu_us: AtomicU64,
    adapt_pos: AtomicU32,
    adapt_fp: AtomicU32,
    adapt_max_neg_margin_bits: AtomicU32,
}

impl Default for WakeTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeTelemetry {
    pub const fn new() -> Self {
        Self {
            evals_total: AtomicU64::new(0),
            eval_frames_total: AtomicU64::new(0),
            wake_frames_total: AtomicU64::new(0),
            eval_total_cpu_us: AtomicU64::new(0),
            adapt_pos: AtomicU32::new(0),
            adapt_fp: AtomicU32::new(0),
            adapt_max_neg_margin_bits: AtomicU32::new(NO_MARGIN_BITS),
        }
    }

    pub fn snapshot(&self) -> WakeTelemetrySnapshot {
        let evals_total = self.evals_total.load(Ordering::Acquire);
        let eval_frames_total = self.eval_frames_total.load(Ordering::Acquire);
        let wake_frames_total = self.wake_frames_total.load(Ordering::Acquire);
        let eval_total_cpu_us = self.eval_total_cpu_us.load(Ordering::Acquire);
        let eval_duty_pct = if wake_frames_total == 0 {
            0.0
        } else {
            ((eval_frames_total as f64 / wake_frames_total as f64) * 100.0) as f32
        };
        let eval_total_cpu_pct = if wake_frames_total == 0 {
            0.0
        } else {
            let wake_audio_s = wake_frames_total as f64 * (audio::FRAME_MS as f64 / 1000.0);
            let cpu_s = eval_total_cpu_us as f64 / 1_000_000.0;
            ((cpu_s / wake_audio_s) * 100.0) as f32
        };
        let margin = f32::from_bits(self.adapt_max_neg_margin_bits.load(Ordering::Acquire));
        WakeTelemetrySnapshot {
            evals_total,
            eval_frames_total,
            wake_frames_total,
            eval_total_cpu_us,
            eval_duty_pct,
            eval_total_cpu_pct,
            adapt_pos: self.adapt_pos.load(Ordering::Acquire),
            adapt_fp: self.adapt_fp.load(Ordering::Acquire),
            adapt_max_neg_margin: margin.is_finite().then_some(margin),
        }
    }

    pub fn reset(&self) {
        self.evals_total.store(0, Ordering::Release);
        self.eval_frames_total.store(0, Ordering::Release);
        self.wake_frames_total.store(0, Ordering::Release);
        self.eval_total_cpu_us.store(0, Ordering::Release);
        self.adapt_pos.store(0, Ordering::Release);
        self.adapt_fp.store(0, Ordering::Release);
        self.adapt_max_neg_margin_bits
            .store(NO_MARGIN_BITS, Ordering::Release);
    }

    pub(crate) fn record_wake_frame(&self, neural_eval_active: bool) {
        self.wake_frames_total.fetch_add(1, Ordering::Relaxed);
        if neural_eval_active {
            self.eval_frames_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn add_evals(&self, delta: u64) {
        if delta > 0 {
            self.evals_total.fetch_add(delta, Ordering::Relaxed);
        }
    }

    pub(crate) fn add_eval_cpu_s(&self, delta_s: f64) {
        if delta_s.is_finite() && delta_s > 0.0 {
            let delta_us = (delta_s * 1_000_000.0).round() as u64;
            if delta_us > 0 {
                self.eval_total_cpu_us
                    .fetch_add(delta_us, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn sync_adaptation(&self, stats: wakeword::WakeAdaptationStats) {
        self.adapt_pos.store(stats.adapt_pos, Ordering::Release);
        self.adapt_fp.store(stats.adapt_fp, Ordering::Release);
        let bits = stats
            .adapt_max_neg_margin
            .filter(|v| v.is_finite())
            .map_or(NO_MARGIN_BITS, f32::to_bits);
        self.adapt_max_neg_margin_bits
            .store(bits, Ordering::Release);
    }
}

static GLOBAL_WAKE_TELEMETRY: WakeTelemetry = WakeTelemetry::new();

/// Returns the process-wide lock-free wake telemetry accumulator updated by `spawn_manager*`.
pub fn global_wake_telemetry() -> &'static WakeTelemetry {
    &GLOBAL_WAKE_TELEMETRY
}

/// Returns a point-in-time zero-PII wake telemetry snapshot for `core.rs` / `quackctl health`.
pub fn wake_telemetry_snapshot() -> WakeTelemetrySnapshot {
    GLOBAL_WAKE_TELEMETRY.snapshot()
}

/// Resets the process-wide wake telemetry accumulator (intended for tests and session restarts).
pub fn reset_global_wake_telemetry() {
    GLOBAL_WAKE_TELEMETRY.reset();
}

struct UtterancePeakRms {
    ring: [f32; UTTERANCE_RMS_WINDOW_FRAMES],
    next: usize,
    len: usize,
}

impl UtterancePeakRms {
    fn new() -> Self {
        Self {
            ring: [f32::NEG_INFINITY; UTTERANCE_RMS_WINDOW_FRAMES],
            next: 0,
            len: 0,
        }
    }

    fn push(&mut self, rms_dbfs: f32) {
        self.ring[self.next] = if rms_dbfs.is_finite() {
            rms_dbfs
        } else {
            f32::NEG_INFINITY
        };
        self.next = (self.next + 1) % UTTERANCE_RMS_WINDOW_FRAMES;
        self.len = (self.len + 1).min(UTTERANCE_RMS_WINDOW_FRAMES);
    }

    fn peak_dbfs(&self) -> f32 {
        self.ring[..self.len]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max)
    }

    fn clear(&mut self) {
        self.ring.fill(f32::NEG_INFINITY);
        self.next = 0;
        self.len = 0;
    }
}

fn mode_name(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Wake => "wake",
        MicMode::Stream => "stream",
        MicMode::Enroll => "enroll",
        MicMode::Off => "off",
    }
}

#[derive(Clone, Copy)]
struct WakeSpatialLogCtx {
    tdoa_samples: f64,
    coherence: f64,
    mvdr_suppression_db: f64,
    pre_agc_rms_dbfs: f64,
    noise_floor_dbfs: f64,
    speech_gate: bool,
    media_playing: bool,
}

fn log_spatial_speech_gate_transition(
    speech_gate: bool,
    mode: MicMode,
    ctx: WakeSpatialLogCtx,
) {
    let mode_str = mode_name(mode);
    log::debug!(
        event = "spatial_speech_gate",
        speech_gate = speech_gate,
        mode = mode_str,
        tdoa_samples = ctx.tdoa_samples,
        coherence = ctx.coherence,
        mvdr_suppression_db = ctx.mvdr_suppression_db,
        pre_agc_rms_dbfs = ctx.pre_agc_rms_dbfs,
        noise_floor_dbfs = ctx.noise_floor_dbfs,
        media_playing = ctx.media_playing;
        "spatial speech gate -> {} (mode={}, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, pre_agc={:.1}dBFS, floor={:.1}dBFS, media={})",
        speech_gate,
        mode_str,
        ctx.tdoa_samples,
        ctx.coherence,
        ctx.mvdr_suppression_db,
        ctx.pre_agc_rms_dbfs,
        ctx.noise_floor_dbfs,
        ctx.media_playing
    );
}

pub(crate) fn redacted_wake_id(id: &str) -> &'static str {
    wakeword::redacted_wake_id(id)
}

fn log_keyword_action_spatial(
    event_name: &'static str,
    det: &wakeword::WakeDetection,
    ctx: WakeSpatialLogCtx,
) {
    let safe_id = redacted_wake_id(&det.id);
    log::info!(
        event = event_name,
        id = safe_id,
        engine = det.engine.as_str(),
        score = det.score as f64,
        threshold = det.threshold as f64,
        tdoa_samples = ctx.tdoa_samples,
        coherence = ctx.coherence,
        mvdr_suppression_db = ctx.mvdr_suppression_db,
        pre_agc_rms_dbfs = ctx.pre_agc_rms_dbfs,
        noise_floor_dbfs = ctx.noise_floor_dbfs,
        speech_gate = ctx.speech_gate,
        media_playing = ctx.media_playing;
        "{} {} ({}, score={:.3}, thr={:.3}, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, pre_agc={:.1}dBFS, floor={:.1}dBFS, gate={}, media={})",
        event_name,
        safe_id,
        det.engine.as_str(),
        det.score,
        det.threshold,
        ctx.tdoa_samples,
        ctx.coherence,
        ctx.mvdr_suppression_db,
        ctx.pre_agc_rms_dbfs,
        ctx.noise_floor_dbfs,
        ctx.speech_gate,
        ctx.media_playing
    );
}

fn log_wake_spatial(
    det: &wakeword::WakeDetection,
    mode: &'static str,
    ctx: WakeSpatialLogCtx,
) {
    let safe_id = redacted_wake_id(&det.id);
    log::info!(
        event = "wake_spatial",
        id = safe_id,
        engine = det.engine.as_str(),
        score = det.score as f64,
        threshold = det.threshold as f64,
        mode = mode,
        tdoa_samples = ctx.tdoa_samples,
        coherence = ctx.coherence,
        mvdr_suppression_db = ctx.mvdr_suppression_db,
        pre_agc_rms_dbfs = ctx.pre_agc_rms_dbfs,
        noise_floor_dbfs = ctx.noise_floor_dbfs,
        speech_gate = ctx.speech_gate,
        media_playing = ctx.media_playing;
        "wake spatial {} ({}, mode={}, score={:.3}, thr={:.3}, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, pre_agc={:.1}dBFS, floor={:.1}dBFS, gate={}, media={})",
        safe_id,
        det.engine.as_str(),
        mode,
        det.score,
        det.threshold,
        ctx.tdoa_samples,
        ctx.coherence,
        ctx.mvdr_suppression_db,
        ctx.pre_agc_rms_dbfs,
        ctx.noise_floor_dbfs,
        ctx.speech_gate,
        ctx.media_playing
    );
}

#[allow(clippy::too_many_arguments)]
fn log_wake_vad_suppressed(
    det: &wakeword::WakeDetection,
    mode: &'static str,
    utterance_rms_dbfs: f32,
    frame_rms_dbfs: f32,
    ctx: WakeSpatialLogCtx,
) {
    let safe_id = redacted_wake_id(&det.id);
    log::info!(
        event = "wake_vad_suppressed",
        id = safe_id,
        engine = det.engine.as_str(),
        score = det.score as f64,
        threshold = det.threshold as f64,
        rms_dbfs = utterance_rms_dbfs as f64,
        frame_rms_dbfs = frame_rms_dbfs as f64,
        noise_floor_dbfs = ctx.noise_floor_dbfs,
        tdoa_samples = ctx.tdoa_samples,
        coherence = ctx.coherence,
        mvdr_suppression_db = ctx.mvdr_suppression_db,
        pre_agc_rms_dbfs = ctx.pre_agc_rms_dbfs,
        speech_gate = ctx.speech_gate,
        media_playing = ctx.media_playing,
        mode = mode;
        "wake word {} suppressed by WakeVadGate (mode={}, score={:.3}, thr={:.3}, utt_rms={:.1} dBFS, frame_rms={:.1} dBFS, pre_agc={:.1} dBFS, floor={:.1} dBFS, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, gate={}, media={})",
        safe_id,
        mode,
        det.score,
        det.threshold,
        utterance_rms_dbfs,
        frame_rms_dbfs,
        ctx.pre_agc_rms_dbfs,
        ctx.noise_floor_dbfs,
        ctx.tdoa_samples,
        ctx.coherence,
        ctx.mvdr_suppression_db,
        ctx.speech_gate,
        ctx.media_playing
    );
}

trait IntoWakeFrame: Send + 'static {
    fn into_wake_frame(self) -> WakeCaptureFrame;
}

impl IntoWakeFrame for CaptureFrame {
    fn into_wake_frame(self) -> WakeCaptureFrame {
        let pre_agc_samples = Arc::clone(&self.samples);
        let pre_agc_level = self.level;
        WakeCaptureFrame {
            frame: self,
            pre_agc_samples,
            pre_agc_level,
            coherence: 1.0,
            tdoa_samples: 0.0,
            mvdr_suppression_db: 0.0,
            speech_gate: None,
        }
    }
}

impl IntoWakeFrame for WakeCaptureFrame {
    fn into_wake_frame(self) -> WakeCaptureFrame {
        self
    }
}

/// High-confidence `microWakeWord` bypass for far-field quiet-room speech (e.g. `-46 dBFS`) when
/// PCAN + CNN strongly cleared a real production cutoff (`threshold >= 0.50`), while keeping
/// ultra-low debug/test cutoffs (`0.01`) and digital silence blocked behind `WakeVadGate`.
/// When external media (AirPlay/Music/YouTube) is playing, require `+0.08` and `-48.0 dBFS` by
/// default, or a calibrated `+0.06` and `-50.0 dBFS` when AEC3 already suppresses residual bleed
/// below [`WAKE_MEDIA_LOW_BLEED_FLOOR_DBFS`] (`-38 dBFS`).
fn high_confidence_mww_bypass_for_media_bleed(
    score: f32,
    threshold: f32,
    rms_dbfs: f32,
    external_media_playing: bool,
    media_bleed_floor_dbfs: f32,
) -> bool {
    let (margin, min_rms_dbfs) = if external_media_playing {
        if media_bleed_floor_dbfs.is_finite()
            && media_bleed_floor_dbfs < WAKE_MEDIA_LOW_BLEED_FLOOR_DBFS
        {
            (0.06, -50.0)
        } else {
            (0.08, -48.0)
        }
    } else {
        (0.04, -52.0)
    };
    threshold >= 0.50
        && score >= threshold + margin
        && rms_dbfs.is_finite()
        && rms_dbfs >= min_rms_dbfs
}

#[cfg(test)]
fn high_confidence_mww_bypass_with_media(
    score: f32,
    threshold: f32,
    rms_dbfs: f32,
    external_media_playing: bool,
) -> bool {
    high_confidence_mww_bypass_for_media_bleed(
        score,
        threshold,
        rms_dbfs,
        external_media_playing,
        0.0,
    )
}

#[cfg(test)]
fn high_confidence_mww_bypass(score: f32, threshold: f32, rms_dbfs: f32) -> bool {
    high_confidence_mww_bypass_with_media(score, threshold, rms_dbfs, false)
}

/// Minimum pre-AGC SNR (dB above `WakeVadGate`'s ambient noise floor) required for a local
/// stop-word trigger while external media playback (AirPlay/YouTube/Music) is active.
/// Calibrated to `+3.0 dB` (still rejecting `-0.3 dB` media bleed cleanly while preserving genuine
/// `"stop"` commands when playback elevates `noise_floor_dbfs`).
pub const STOP_WORD_MEDIA_MIN_SNR_DB: f32 = 3.0;
/// High-confidence score margin cap (`+0.06`) above the active media cutoff that bypasses the
/// `+3.0 dB` single-frame SNR floor when pre-AGC energy is non-silent and strictly above the
/// ambient noise floor (protecting post-vowel `/p/` closure dips and room-distance `"Stop!"`).
pub const STOP_WORD_MEDIA_HIGH_CONF_MARGIN: f32 = 0.06;
/// Minimum positive SNR (dB above ambient noise floor) required for the high-confidence media
/// stop-word bypass, rejecting below-floor (`-0.3 dB`) and steady-floor (`0.0 dB`) music bleed
/// while accepting room-distance speech (`+0.93 dB` and up).
pub const STOP_WORD_MEDIA_HIGH_CONF_MIN_SNR_DB: f32 = 0.5;
/// Minimum pre-AGC RMS (dBFS) required for the high-confidence media stop-word bypass: accepts
/// far-field room speech post-AEC3 (`-57..-60 dBFS`) while rejecting near/digital silence (`-80 dBFS`).
pub const STOP_WORD_MEDIA_MIN_PRE_AGC_DBFS: f32 = -62.0;
/// Fraction of remaining probability headroom `(1.0 - threshold)` required when elevated media
/// thresholds (`0.92..=0.96`) compress the flat `+0.06` margin toward `1.0`.
const STOP_WORD_MEDIA_HIGH_CONF_HEADROOM_FRAC: f32 = 0.30;
/// Absolute floor on the high-confidence score margin so hair-trigger hits (`+0.005`) never pass
/// even near the `1.0` probability ceiling.
const STOP_WORD_MEDIA_MIN_ABS_MARGIN: f32 = 0.015;

/// Returns `true` when a local stop-word hit clears the media-playback pre-AGC SNR floor.
///
/// When `media_playing` is `false`, returns `true` unconditionally so quiet-room alarm/timer
/// stop words keep full recall. While external media plays, requires finite pre-AGC RMS and
/// ambient noise-floor readings with `pre_agc_rms_dbfs - noise_floor_dbfs >= 3.0 dB`.
pub fn stop_word_passes_media_snr_gate(
    media_playing: bool,
    pre_agc_rms_dbfs: f32,
    noise_floor_dbfs: f32,
) -> bool {
    if !media_playing {
        return true;
    }
    if !pre_agc_rms_dbfs.is_finite() || !noise_floor_dbfs.is_finite() {
        return false;
    }
    (pre_agc_rms_dbfs - noise_floor_dbfs) >= STOP_WORD_MEDIA_MIN_SNR_DB
}

/// Full media-playback gate for offline stop words: passes when the pre-AGC frame clears
/// [`STOP_WORD_MEDIA_MIN_SNR_DB`] (`+3.0 dB`) OR when the stop model achieved high-confidence
/// separation above a real `>= 0.50` cutoff (scaled cleanly by remaining probability headroom
/// `1.0 - threshold` so `0.92..=0.96` cutoffs aren't compressed past `1.0`) with non-silent
/// room-distance energy (`>= -62.0 dBFS`) strictly above the ambient floor (`>= +0.5 dB` SNR).
pub fn stop_word_passes_media_gate(
    media_playing: bool,
    pre_agc_rms_dbfs: f32,
    noise_floor_dbfs: f32,
    score: f32,
    threshold: f32,
) -> bool {
    if stop_word_passes_media_snr_gate(media_playing, pre_agc_rms_dbfs, noise_floor_dbfs) {
        return true;
    }
    if !pre_agc_rms_dbfs.is_finite()
        || !noise_floor_dbfs.is_finite()
        || !score.is_finite()
        || !threshold.is_finite()
    {
        return false;
    }
    let required_margin = if threshold >= 1.0 {
        STOP_WORD_MEDIA_HIGH_CONF_MARGIN
    } else {
        STOP_WORD_MEDIA_HIGH_CONF_MARGIN.min(
            ((1.0 - threshold) * STOP_WORD_MEDIA_HIGH_CONF_HEADROOM_FRAC)
                .max(STOP_WORD_MEDIA_MIN_ABS_MARGIN),
        )
    };
    let snr_db = pre_agc_rms_dbfs - noise_floor_dbfs;
    threshold >= 0.50
        && score >= threshold + required_margin
        && pre_agc_rms_dbfs >= STOP_WORD_MEDIA_MIN_PRE_AGC_DBFS
        && snr_db >= STOP_WORD_MEDIA_HIGH_CONF_MIN_SNR_DB
}

struct MediaBargeInGuard {
    vad: crate::room_vad::RoomVad,
    armed_epoch: u64,
    elapsed_ms: u32,
    fired: bool,
    seeded_ambient_floor_dbfs: f32,
    pre_agc_speech_ms: u32,
    pre_agc_gap_ms: u32,
    preroll: VecDeque<CaptureFrame>,
}

impl MediaBargeInGuard {
    fn new() -> Self {
        Self {
            vad: crate::room_vad::RoomVad::new(audio::VadConfig::for_media_barge_in()),
            armed_epoch: 0,
            elapsed_ms: 0,
            fired: false,
            seeded_ambient_floor_dbfs: -55.0,
            pre_agc_speech_ms: 0,
            pre_agc_gap_ms: 0,
            preroll: VecDeque::with_capacity(MEDIA_BARGE_IN_PREROLL_FRAMES + 1),
        }
    }

    fn disarm(&mut self) {
        if self.armed_epoch != 0 {
            self.vad.reset();
            self.preroll.clear();
        }
        self.armed_epoch = 0;
        self.elapsed_ms = 0;
        self.fired = false;
        self.pre_agc_speech_ms = 0;
        self.pre_agc_gap_ms = 0;
    }

    /// Evaluates one post-AEC3 capture frame while `MicMode::Wake` with a nonzero `epoch`.
    ///
    /// Re-arms cleanly whenever `epoch` changes (including back-to-back Sound Packs), seeding
    /// both the private `RoomVad` and the pre-AGC2 SNR gate from `WakeVadGate`'s live ambient
    /// floor so noisy kitchens (`-34 dBFS`) and AGC2-boosted residual echo (`-44 dBFS` pre-AGC)
    /// can never cut off Sound Packs mid-play.
    fn feed(
        &mut self,
        epoch: u64,
        frame: &CaptureFrame,
        pre_agc_rms_dbfs: f32,
        ambient_noise_floor_dbfs: f32,
    ) -> Option<(f32, u32, Vec<CaptureFrame>)> {
        if epoch == 0 {
            self.disarm();
            return None;
        }
        if self.armed_epoch != epoch {
            self.vad.reset();
            self.vad.seed_noise_floor_dbfs(ambient_noise_floor_dbfs);
            self.preroll.clear();
            self.armed_epoch = epoch;
            self.elapsed_ms = 0;
            self.fired = false;
            self.seeded_ambient_floor_dbfs = if ambient_noise_floor_dbfs.is_finite() {
                ambient_noise_floor_dbfs.clamp(-65.0, -30.0)
            } else {
                -55.0
            };
            self.pre_agc_speech_ms = 0;
            self.pre_agc_gap_ms = 0;
        }
        if self.fired {
            return None;
        }
        let frame_ms = (frame.samples.len() as u64 * 1000 / audio::CAPTURE_RATE as u64) as u32;
        self.elapsed_ms = self.elapsed_ms.saturating_add(frame_ms);
        if self.elapsed_ms <= MEDIA_BARGE_IN_GRACE_MS {
            return None;
        }
        self.preroll.push_back(frame.clone());
        while self.preroll.len() > MEDIA_BARGE_IN_PREROLL_FRAMES {
            self.preroll.pop_front();
        }
        let pre_agc_gate = (self.seeded_ambient_floor_dbfs + MEDIA_BARGE_IN_PRE_AGC_MARGIN_DB)
            .max(MEDIA_BARGE_IN_PRE_AGC_FLOOR_DBFS);
        if pre_agc_rms_dbfs.is_finite() && pre_agc_rms_dbfs >= pre_agc_gate {
            self.pre_agc_speech_ms = self.pre_agc_speech_ms.saturating_add(frame_ms);
            self.pre_agc_gap_ms = 0;
        } else {
            self.pre_agc_gap_ms = self.pre_agc_gap_ms.saturating_add(frame_ms);
            if self.pre_agc_gap_ms > MEDIA_BARGE_IN_PRE_AGC_GAP_MS {
                self.pre_agc_speech_ms = 0;
            }
        }
        let update = self.vad.feed_media_barge_in(&frame.samples);
        if update.barge_in_triggered && self.pre_agc_speech_ms >= MEDIA_BARGE_IN_PRE_AGC_MIN_MS {
            self.fired = true;
            let preroll: Vec<CaptureFrame> = self.preroll.drain(..).collect();
            self.vad.reset();
            return Some((update.peak_prob, update.barge_in_streak_ms, preroll));
        }
        None
    }
}

/// Legacy single-detector wake thread (preserved for stock Alfred mode & legacy integration tests).
pub fn spawn(
    frames: Receiver<CaptureFrame>,
    mut detector: Option<wakeword::Detector>,
    mut stop_detectors: Vec<wakeword::Detector>,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wakeword".into())
        .spawn(move || {
            let mut last_stats = Instant::now();
            let mut stop_was_on = false;
            let mut barge_in = MediaBargeInGuard::new();
            let mut wake_vad = WakeVadGate::new();
            let mut idle_ambient_floor_dbfs: Option<f32> = None;
            let mut utterance_rms = UtterancePeakRms::new();
            let mut last_sensitivity: Option<crate::settings::WakeSensitivity> = None;
            let mut stream_audio_ms: Option<u64> = None;
            // The last frames heard by the detector: sent after a detection, so the phrase keeps
            // a first word said without a pause (the detector fires a little after "Alfred").
            let mut recent: VecDeque<CaptureFrame> = VecDeque::with_capacity(PRE_ROLL_FRAMES + 1);
            // Ends when the audio subsystem stops (its sender is dropped).
            while let Ok(frame) = frames.recv() {
                // Live microWakeWord model hot-swap from Settings / voice / MCP (zero restart).
                if let Some((manifest_path, dc)) = mic.take_wake_model() {
                    match wakeword::Model::load(&manifest_path)
                        .map_err(|e| e.to_string())
                        .and_then(|m| {
                            wakeword::Detector::new(&m, &dc)
                                .map(|d| (m, d))
                                .map_err(|e| e.to_string())
                        }) {
                        Ok((m, mut new_det)) => {
                            if let Some(s) = last_sensitivity {
                                let cutoff = s.cutoff(new_det.base_cutoff());
                                new_det.set_cutoff(cutoff);
                            }
                            let safe_name = redacted_wake_id(&m.name);
                            log::info!(
                                event = "wake_model_switched",
                                name = safe_name;
                                "wake word hot-swapped to {}",
                                safe_name
                            );
                            detector = Some(new_det);
                            wake_vad.reset();
                            utterance_rms.clear();
                            recent.clear();
                        }
                        Err(_) => {
                            log::warn!(
                                event = "wake_model_switch_error";
                                "wake word hot-swap failed"
                            );
                        }
                    }
                }
                if mic.take_reset() {
                    if let Some(d) = &mut detector {
                        d.soft_reset();
                    }
                    wake_vad.reset();
                    utterance_rms.clear();
                }
                // Settings → the wake word's sensitivity: a step around the detector's own cutoff.
                if let Some(s) = mic.take_wake_sensitivity() {
                    last_sensitivity = Some(s);
                    if let Some(d) = &mut detector {
                        let (was, cutoff) = (d.cutoff(), s.cutoff(d.base_cutoff()));
                        d.set_cutoff(cutoff);
                        let safe_name = redacted_wake_id(d.name());
                        log::info!(
                            event = "wake_sensitivity", sensitivity = s.key(), cutoff = cutoff as f64;
                            "wake word {}: {} sensitivity, cutoff {was:.2} -> {cutoff:.2}", safe_name, s.key()
                        );
                    }
                }
                // The stop words: only while the core asks for them, from a clean state each time;
                // any of them stops.
                let mode = mic.mode();
                let stop_on = mic.stop_listening() && mode == MicMode::Wake;
                let mut gone = false;
                let mut stop_fired = false;
                if stop_on {
                    for s in &mut stop_detectors {
                        if !stop_was_on {
                            s.soft_reset();
                        }
                        match s.feed(&frame.samples) {
                            Ok(Some(det)) => {
                                stop_fired = true;
                                if core.send(CoreEvent::StopWord(det)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("stop word: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                stop_was_on = stop_on;
                if stop_fired {
                    barge_in.disarm();
                    wake_vad.reset();
                    utterance_rms.clear();
                } else if mode == MicMode::Wake && mic.local_barge_in_enabled() {
                    let barge_epoch = mic.local_barge_in_epoch();
                    let ambient_floor = idle_ambient_floor_dbfs
                        .or_else(|| mic.ambient_noise_floor_dbfs())
                        .unwrap_or_else(|| wake_vad.noise_floor_dbfs());
                    if let Some((peak_prob, sustained_ms, preroll)) =
                        barge_in.feed(barge_epoch, &frame, frame.level.rms_dbfs, ambient_floor)
                    {
                        barge_in.disarm();
                        mic.set_local_barge_in(false);
                        mic.set(MicMode::Stream);
                        if let Some(d) = &mut detector {
                            d.soft_reset();
                        }
                        wake_vad.reset();
                        utterance_rms.clear();
                        stream_audio_ms = Some(0);
                        recent.clear();
                        if core
                            .send(CoreEvent::LocalBargeIn {
                                peak_prob,
                                sustained_ms,
                            })
                            .is_err()
                        {
                            break;
                        }
                        for f in preroll {
                            if core
                                .send(CoreEvent::MicFrame {
                                    frame: f,
                                    wake_preroll: false,
                                })
                                .is_err()
                            {
                                gone = true;
                                break;
                            }
                        }
                        if gone {
                            break;
                        }
                        continue;
                    }
                } else {
                    barge_in.disarm();
                }
                match mode {
                    MicMode::Wake => {
                        stream_audio_ms = None;
                        let Some(d) = &mut detector else { continue };
                        let frame_rms_dbfs = frame.level.rms_dbfs;
                        utterance_rms.push(frame_rms_dbfs);
                        let utterance_rms_dbfs = utterance_rms.peak_dbfs();
                        let ext_media = mic.external_media_playing();
                        let local_barge = mic.local_barge_in_enabled();
                        let wake_vad_open = wake_vad.feed_with_playback(
                            &frame.samples,
                            ext_media,
                            local_barge || ext_media,
                        );
                        let noise_floor_dbfs = wake_vad.noise_floor_dbfs();
                        if !local_barge && !ext_media && wake_vad.is_warmed_up() {
                            idle_ambient_floor_dbfs = Some(noise_floor_dbfs);
                            if frame.index % 10 == 0 {
                                mic.set_ambient_noise_floor_dbfs(noise_floor_dbfs);
                            }
                        }
                        let result = d.feed(&frame.samples);
                        recent.push_back(frame);
                        if recent.len() > PRE_ROLL_FRAMES {
                            recent.pop_front();
                        }
                        match result {
                            Ok(Some(det))
                                if !wake_vad_open
                                    && !high_confidence_mww_bypass_for_media_bleed(
                                        det.probability,
                                        d.cutoff(),
                                        utterance_rms_dbfs,
                                        ext_media,
                                        wake_vad.effective_media_bleed_dbfs(),
                                    ) =>
                            {
                                d.cancel_last_refractory();
                                let safe_name = redacted_wake_id(&det.name);
                                log::info!(
                                    event = "wake_vad_suppressed",
                                    id = safe_name,
                                    score = det.probability as f64,
                                    threshold = d.cutoff() as f64,
                                    rms_dbfs = utterance_rms_dbfs as f64,
                                    frame_rms_dbfs = frame_rms_dbfs as f64,
                                    noise_floor_dbfs = noise_floor_dbfs as f64,
                                    mode = "wake";
                                    "wake word {} suppressed by WakeVadGate (score={:.3}, thr={:.3}, utt_rms={:.1} dBFS, frame_rms={:.1} dBFS, floor={:.1} dBFS)",
                                    safe_name,
                                    det.probability,
                                    d.cutoff(),
                                    utterance_rms_dbfs,
                                    frame_rms_dbfs,
                                    noise_floor_dbfs
                                );
                            }
                            Ok(Some(det)) => {
                                mic.set_last_wake_utterance_rms_dbfs(utterance_rms_dbfs);
                                mic.set(MicMode::Stream);
                                d.soft_reset();
                                wake_vad.reset();
                                utterance_rms.clear();
                                stream_audio_ms = Some(0);
                                if core.send(CoreEvent::WakeWord(det)).is_err() {
                                    break;
                                }
                                let mut gone = false;
                                for f in recent.drain(..) {
                                    if core.send(CoreEvent::MicFrame { frame: f, wake_preroll: true }).is_err() {
                                        gone = true;
                                        break;
                                    }
                                }
                                if gone {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("wake word: {e}"),
                        }
                    }
                    MicMode::Stream => {
                        recent.clear();
                        if stream_audio_ms.is_none() {
                            if let Some(d) = &mut detector {
                                d.soft_reset();
                            }
                            wake_vad.reset();
                            utterance_rms.clear();
                            stream_audio_ms = Some(0);
                        }
                        let frame_ms =
                            (frame.samples.len() as u64 * 1000) / audio::CAPTURE_RATE as u64;
                        let elapsed_ms = stream_audio_ms.unwrap_or(0).saturating_add(frame_ms);
                        stream_audio_ms = Some(elapsed_ms);
                        let frame_rms_dbfs = frame.level.rms_dbfs;
                        utterance_rms.push(frame_rms_dbfs);
                        let utterance_rms_dbfs = utterance_rms.peak_dbfs();
                        let ext_media = mic.external_media_playing();
                        let wake_vad_open =
                            wake_vad.feed_with_playback(&frame.samples, ext_media, true);
                        let noise_floor_dbfs = wake_vad.noise_floor_dbfs();
                        let mut rewake = None;
                        if let Some(d) = &mut detector {
                            match d.feed(&frame.samples) {
                                Ok(Some(_det)) if elapsed_ms < STREAM_REWAKE_GRACE_MS => {
                                    d.soft_reset();
                                }
                                Ok(Some(det))
                                    if !wake_vad_open
                                        && !high_confidence_mww_bypass_for_media_bleed(
                                            det.probability,
                                            d.cutoff(),
                                            utterance_rms_dbfs,
                                            ext_media,
                                            wake_vad.effective_media_bleed_dbfs(),
                                        ) =>
                                {
                                    d.cancel_last_refractory();
                                    let safe_name = redacted_wake_id(&det.name);
                                    log::info!(
                                        event = "wake_vad_suppressed",
                                        id = safe_name,
                                        score = det.probability as f64,
                                        threshold = d.cutoff() as f64,
                                        rms_dbfs = utterance_rms_dbfs as f64,
                                        frame_rms_dbfs = frame_rms_dbfs as f64,
                                        noise_floor_dbfs = noise_floor_dbfs as f64,
                                        mode = "stream";
                                        "stream re-wake {} suppressed by WakeVadGate (score={:.3}, thr={:.3}, utt_rms={:.1} dBFS, frame_rms={:.1} dBFS, floor={:.1} dBFS)",
                                        safe_name,
                                        det.probability,
                                        d.cutoff(),
                                        utterance_rms_dbfs,
                                        frame_rms_dbfs,
                                        noise_floor_dbfs
                                    );
                                }
                                Ok(Some(det)) => {
                                    rewake = Some(det);
                                }
                                Ok(None) => {}
                                Err(e) => log::warn!("wake word (stream): {e}"),
                            }
                        }
                        if core.send(CoreEvent::MicFrame { frame, wake_preroll: false }).is_err() {
                            break;
                        }
                        if let Some(det) = rewake {
                            mic.set_last_wake_utterance_rms_dbfs(utterance_rms_dbfs);
                            if let Some(d) = &mut detector {
                                d.soft_reset();
                            }
                            wake_vad.reset();
                            utterance_rms.clear();
                            stream_audio_ms = Some(0);
                            if core.send(CoreEvent::WakeWord(det)).is_err() {
                                break;
                            }
                        }
                    }
                    MicMode::Enroll | MicMode::Off => {
                        stream_audio_ms = None;
                        wake_vad.reset();
                        utterance_rms.clear();
                        recent.clear();
                    }
                }
                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let (Some(d), Ok(mut s)) = (&detector, stats.lock()) {
                        *s = Some(d.stats());
                    }
                }
            }
            if let (Some(d), Ok(mut s)) = (&detector, stats.lock()) {
                *s = Some(d.stats());
            }
            log::debug!("wake word thread stopped");
        })
}

/// Pluggable multi-slot wake thread: runs up to 4 concurrent `WhisperWake` wake words
/// via [`wakeword::WakeManager`], runs an offline `microWakeWord v2` stop-word
/// [`wakeword::WakeManager`] (`stop` / `basta`) only while timer/alarm ringing or media plays,
/// supports zero-restart atomic slot swaps, and routes `MicMode::Enroll` frames non-blockingly
/// to the on-device enrollment worker.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager(
    frames: Receiver<CaptureFrame>,
    manager: Option<wakeword::WakeManager>,
    stop_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_manager_with_snooze(
        frames,
        manager,
        stop_manager,
        None,
        refractory,
        mic,
        core,
        enroll_tx,
        stats,
    )
}

/// Pluggable multi-slot wake thread consuming [`WakeCaptureFrame`] so wake detectors receive
/// clean post-AEC3 **pre-AGC2** beamformed audio while `Core` receives standard AGC2-leveled
/// [`CaptureFrame`]s. Updates the process-wide [`global_wake_telemetry`] accumulator.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager_wake(
    frames: Receiver<WakeCaptureFrame>,
    manager: Option<wakeword::WakeManager>,
    stop_manager: Option<wakeword::WakeManager>,
    snooze_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_manager_generic(
        frames,
        manager,
        stop_manager,
        snooze_manager,
        refractory,
        mic,
        core,
        enroll_tx,
        stats,
        None,
    )
}

/// Pluggable multi-slot wake thread consuming [`WakeCaptureFrame`] with an explicit lock-free
/// [`WakeTelemetry`] accumulator for runtime health and dispatch-duty reporting.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager_wake_with_telemetry(
    frames: Receiver<WakeCaptureFrame>,
    manager: Option<wakeword::WakeManager>,
    stop_manager: Option<wakeword::WakeManager>,
    snooze_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
    telemetry: Arc<WakeTelemetry>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_manager_generic(
        frames,
        manager,
        stop_manager,
        snooze_manager,
        refractory,
        mic,
        core,
        enroll_tx,
        stats,
        Some(telemetry),
    )
}

/// Pluggable multi-slot wake thread with optional dedicated `"Snooze"` quick-phrase manager
/// armed strictly during `Phase::Ringing`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_manager_with_snooze(
    frames: Receiver<CaptureFrame>,
    manager: Option<wakeword::WakeManager>,
    stop_manager: Option<wakeword::WakeManager>,
    snooze_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
) -> std::io::Result<JoinHandle<()>> {
    spawn_manager_generic(
        frames,
        manager,
        stop_manager,
        snooze_manager,
        refractory,
        mic,
        core,
        enroll_tx,
        stats,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_manager_generic<F: IntoWakeFrame>(
    frames: Receiver<F>,
    mut manager: Option<wakeword::WakeManager>,
    mut stop_manager: Option<wakeword::WakeManager>,
    mut snooze_manager: Option<wakeword::WakeManager>,
    refractory: Duration,
    mic: Arc<MicControl>,
    core: Sender<CoreEvent>,
    enroll_tx: Option<SyncSender<CaptureFrame>>,
    stats: Arc<Mutex<Option<wakeword::Stats>>>,
    telemetry: Option<Arc<WakeTelemetry>>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wakeword".into())
        .spawn(move || {
            let active_telemetry: &WakeTelemetry =
                telemetry.as_deref().unwrap_or(&GLOBAL_WAKE_TELEMETRY);
            let mut last_mgr_invocations: u64 = manager
                .as_ref()
                .map_or(0, |m| m.stats().invocations);
            let mut last_mgr_cpu_s: f64 = manager.as_ref().map_or(0.0, |m| m.stats().cpu_s);
            if let Some(m) = &manager {
                active_telemetry.sync_adaptation(m.adaptation_stats());
            }
            let mut last_stats = Instant::now();
            let mut stop_was_on = false;
            let mut snooze_was_on = false;
            let mut barge_in = MediaBargeInGuard::new();
            let mut wake_vad = WakeVadGate::new();
            let mut idle_ambient_floor_dbfs: Option<f32> = None;
            let mut utterance_rms = UtterancePeakRms::new();
            let mut pre_agc_utterance_rms = UtterancePeakRms::new();
            let mut stream_audio_ms: Option<u64> = None;
            let mut pre_roll_limit = manager
                .as_ref()
                .map_or(PRE_ROLL_FRAMES, wakeword::WakeManager::recommended_pre_roll_frames);
            let mut recent: VecDeque<CaptureFrame> = VecDeque::with_capacity(pre_roll_limit.max(40));
            let mut speech_gate: Option<Arc<std::sync::atomic::AtomicBool>> = None;
            let mut last_spatial_speech = false;
            let mut stream_silence_ms: u64 = 0;
            let mut stream_hangover_carry_ms: u64 = 0;

            while let Ok(raw_frame) = frames.recv() {
                let wf = raw_frame.into_wake_frame();
                if speech_gate.is_none()
                    && let Some(g) = &wf.speech_gate
                {
                    speech_gate = Some(Arc::clone(g));
                }
                let frame = wf.frame;
                let wake_samples = wf.pre_agc_samples;
                let wake_level = wf.pre_agc_level;
                let wake_tdoa_samples = wf.tdoa_samples as f64;
                let wake_coherence = wf.coherence as f64;
                let wake_mvdr_suppression_db = wf.mvdr_suppression_db as f64;
                let pre_agc_rms_dbfs = wake_level.rms_dbfs as f64;
                if let Some(new_snooze) = mic.take_snooze_manager() {
                    snooze_manager = Some(new_snooze);
                    snooze_was_on = false;
                }
                // Zero-restart atomic multi-slot hot-swap (1..=4 WhisperWake slots).
                if let Some((slots, sens)) = mic.take_wake_slots() {
                    let mut adjusted = slots;
                    for s in &mut adjusted {
                        s.sensitivity = sens;
                    }
                    // Fast path (<1 ms): in-place WhisperWake probe swap without reloading ONNX or stalling capture.
                    if let Some(cur) = manager.as_mut()
                        && cur.try_hot_update_whisper_wake(&adjusted)
                    {
                        let ids: Vec<&'static str> = cur
                            .active_metas()
                            .iter()
                            .map(|m| redacted_wake_id(&m.id))
                            .collect();
                        pre_roll_limit = cur.recommended_pre_roll_frames();
                        active_telemetry.sync_adaptation(cur.adaptation_stats());
                        log::info!(
                            event = "wake_slots_switched",
                            count = ids.len() as u64,
                            sensitivity = sens.as_str();
                            "WhisperWake probes hot-reloaded in place to [{}] (sensitivity={})",
                            ids.join(", "),
                            sens.as_str()
                        );
                        wake_vad.reset();
                        stream_hangover_carry_ms = 0;
                        utterance_rms.clear();
                        pre_agc_utterance_rms.clear();
                        recent.clear();
                    } else {
                        match wakeword::WakeManager::from_slots(&adjusted, refractory) {
                            Ok(new_mgr) => {
                                let ids: Vec<&'static str> = new_mgr
                                    .active_metas()
                                    .iter()
                                    .map(|m| redacted_wake_id(&m.id))
                                    .collect();
                                pre_roll_limit = new_mgr.recommended_pre_roll_frames();
                                let new_stats = new_mgr.stats();
                                last_mgr_invocations = new_stats.invocations;
                                last_mgr_cpu_s = new_stats.cpu_s;
                                active_telemetry.sync_adaptation(new_mgr.adaptation_stats());
                                log::info!(
                                    event = "wake_slots_switched",
                                    count = ids.len() as u64,
                                    sensitivity = sens.as_str();
                                    "wake word slots hot-swapped to [{}] (sensitivity={}, pre_roll={} frames)",
                                    ids.join(", "),
                                    sens.as_str(),
                                    pre_roll_limit
                                );
                                // Drop replaced manager off-thread so worker join never stalls 20 ms capture.
                                if let Some(old_mgr) = manager.replace(new_mgr) {
                                    let _ = std::thread::Builder::new()
                                        .name("wake-retire".into())
                                        .spawn(move || drop(old_mgr));
                                }
                                wake_vad.reset();
                                stream_hangover_carry_ms = 0;
                                utterance_rms.clear();
                                pre_agc_utterance_rms.clear();
                                recent.clear();
                            }
                            Err(e) => {
                                log::warn!(
                                    event = "wake_slots_switch_error",
                                    error_kind = wakeword::redacted_error_kind(&e);
                                    "wake word multi-slot hot-swap failed ({})",
                                    wakeword::redacted_error_kind(&e)
                                );
                            }
                        }
                    }
                }
                // Legacy single-slot swap path (kept compatible if triggered).
                if let Some((manifest_path, dc)) = mic.take_wake_model() {
                    if let Some(meta) = wakeword::inspect_mww_manifest(&manifest_path, true) {
                        let spec = wakeword::WakeSlotSpec {
                            meta,
                            detector_cfg: dc,
                            sensitivity: wakeword::WakeSensitivityLevel::Normal,
                        };
                        match wakeword::WakeManager::from_slots(&[spec], refractory) {
                            Ok(new_mgr) => {
                                pre_roll_limit = new_mgr.recommended_pre_roll_frames();
                                let new_stats = new_mgr.stats();
                                last_mgr_invocations = new_stats.invocations;
                                last_mgr_cpu_s = new_stats.cpu_s;
                                active_telemetry.sync_adaptation(new_mgr.adaptation_stats());
                                manager = Some(new_mgr);
                                wake_vad.reset();
                                stream_hangover_carry_ms = 0;
                                utterance_rms.clear();
                                pre_agc_utterance_rms.clear();
                                recent.clear();
                            }
                            Err(e) => log::warn!(
                                "single wake swap failed ({})",
                                wakeword::redacted_error_kind(&e)
                            ),
                        }
                    }
                }
                if mic.take_reset() {
                    if let Some(m) = &mut manager {
                        m.soft_reset();
                    }
                    wake_vad.reset();
                    stream_hangover_carry_ms = 0;
                    utterance_rms.clear();
                    pre_agc_utterance_rms.clear();
                }
                if let Some(m) = &mut manager {
                    let feedbacks = mic.take_wake_feedback();
                    let had_feedback = !feedbacks.is_empty();
                    for fb in feedbacks {
                        m.record_feedback(fb);
                    }
                    if had_feedback {
                        active_telemetry.sync_adaptation(m.adaptation_stats());
                    }
                }
                if let Some(level) = mic.take_wake_sensitivity_level() {
                    if let Some(m) = &mut manager {
                        m.set_sensitivity(level);
                        log::info!(
                            event = "wake_sensitivity",
                            sensitivity = level.as_str();
                            "wake manager sensitivity set to {}",
                            level.as_str()
                        );
                    }
                }
                if let Some(s) = mic.take_wake_sensitivity() {
                    let level = match s {
                        crate::settings::WakeSensitivity::Less => wakeword::WakeSensitivityLevel::Less,
                        crate::settings::WakeSensitivity::Normal => wakeword::WakeSensitivityLevel::Normal,
                        crate::settings::WakeSensitivity::More => wakeword::WakeSensitivityLevel::More,
                    };
                    if let Some(m) = &mut manager {
                        m.set_sensitivity(level);
                    }
                }

                let mode = mic.mode();
                let external_media_playing = mic.external_media_playing();
                let stop_on = mic.stop_listening() && mode == MicMode::Wake;
                let snooze_on = mic.snooze_listening() && mode == MicMode::Wake;
                match mode {
                    MicMode::Wake => {
                        stream_audio_ms = None;
                        stream_silence_ms = 0;
                        stream_hangover_carry_ms = 0;
                    }
                    MicMode::Stream => {
                        recent.clear();
                        if stream_audio_ms.is_none() {
                            if let Some(m) = &mut manager {
                                m.soft_reset();
                            }
                            stream_hangover_carry_ms = wake_vad.hangover_remaining_ms();
                            wake_vad.reset();
                            utterance_rms.clear();
                            pre_agc_utterance_rms.clear();
                            stream_audio_ms = Some(0);
                            stream_silence_ms = 0;
                        }
                    }
                    MicMode::Enroll | MicMode::Off => {
                        stream_audio_ms = None;
                        stream_silence_ms = 0;
                        stream_hangover_carry_ms = 0;
                        wake_vad.reset();
                        utterance_rms.clear();
                        pre_agc_utterance_rms.clear();
                    }
                }
                let run_wake_vad = matches!(mode, MicMode::Wake | MicMode::Stream)
                    && (manager.is_some()
                        || stop_on
                        || speech_gate.is_some()
                        || telemetry.is_some());
                let local_barge_active = mic.local_barge_in_enabled();
                let freeze_floor_down =
                    mode == MicMode::Stream || local_barge_active || external_media_playing;
                let wake_vad_open = if run_wake_vad {
                    // Feed clean post-AEC3 pre-AGC2 audio to WakeVadGate so AGC2's +24 dB quiet-room
                    // gain never lifts fridge/fan ambience above the VAD noise floor ceiling, while
                    // freezing downward floor adaptation during Stream/TTS/Sound Pack playback so
                    // AEC3 squelch never collapses the idle ambient floor before MediaBargeInGuard arms.
                    let open = wake_vad.feed_with_playback(
                        &wake_samples,
                        external_media_playing,
                        freeze_floor_down,
                    );
                    utterance_rms.push(frame.level.rms_dbfs);
                    pre_agc_utterance_rms.push(wake_level.rms_dbfs);
                    if mode == MicMode::Wake
                        && !local_barge_active
                        && !external_media_playing
                        && wake_vad.is_warmed_up()
                    {
                        let floor = wake_vad.noise_floor_dbfs();
                        idle_ambient_floor_dbfs = Some(floor);
                        if frame.index % 10 == 0 {
                            mic.set_ambient_noise_floor_dbfs(floor);
                        }
                    }
                    open
                } else {
                    false
                };
                // Gate WhisperWake strictly on WakeVadGate's confirmed neural speech onset above
                // the adaptive noise floor (with tighter 220 ms hangover) so ambient room hum,
                // kitchen clatter, and distant chatter never trigger continuous high-CPU dispatch.
                let neural_speech_active = wake_vad_open && wake_vad.neural_speech_active();
                if mode == MicMode::Wake && run_wake_vad {
                    active_telemetry.record_wake_frame(neural_speech_active);
                }
                let frame_ms = (frame.samples.len() as u64 * 1000) / audio::CAPTURE_RATE as u64;
                if mode == MicMode::Stream {
                    if wake_vad_open {
                        stream_hangover_carry_ms = 0;
                        stream_silence_ms = 0;
                    } else {
                        let used = frame_ms.min(stream_hangover_carry_ms);
                        stream_hangover_carry_ms -= used;
                        stream_silence_ms = stream_silence_ms.saturating_add(frame_ms - used);
                    }
                }
                let spatial_speech_active = match mode {
                    MicMode::Wake => wake_vad_open,
                    MicMode::Stream => {
                        wake_vad_open
                            || stream_hangover_carry_ms > 0
                            || stream_silence_ms < STREAM_SPATIAL_UNFREEZE_SILENCE_MS
                    }
                    MicMode::Enroll | MicMode::Off => false,
                };
                let any_media_playing = external_media_playing || local_barge_active;
                let noise_floor_dbfs = wake_vad.noise_floor_dbfs();
                let mut spatial_log_ctx = WakeSpatialLogCtx {
                    tdoa_samples: wake_tdoa_samples,
                    coherence: wake_coherence,
                    mvdr_suppression_db: wake_mvdr_suppression_db,
                    pre_agc_rms_dbfs,
                    noise_floor_dbfs: noise_floor_dbfs as f64,
                    speech_gate: spatial_speech_active,
                    media_playing: any_media_playing,
                };
                if spatial_speech_active != last_spatial_speech {
                    last_spatial_speech = spatial_speech_active;
                    if let Some(gate) = &speech_gate {
                        gate.store(spatial_speech_active, std::sync::atomic::Ordering::Release);
                    }
                    log_spatial_speech_gate_transition(spatial_speech_active, mode, spatial_log_ctx);
                }

                // Local offline stop words (`microWakeWord v2`: `stop` / `basta`) while ringing or
                // media plays, gated on WakeVadGate so unvoiced music/room transients never drop AirPlay.
                let mut gone = false;
                let mut stop_fired = false;
                if stop_on {
                    if let Some(sm) = &mut stop_manager {
                        if !stop_was_on {
                            sm.soft_reset();
                        }
                        sm.set_media_playing(any_media_playing);
                        sm.set_speech_active(wake_vad_open);
                        match sm.feed_with_taps(&frame.samples, &wake_samples) {
                            Ok(Some(det)) if !wake_vad_open => {
                                sm.cancel_last_refractory();
                                let safe_id = redacted_wake_id(&det.id);
                                log::debug!(
                                    event = "stop_vad_suppressed",
                                    id = safe_id,
                                    engine = det.engine.as_str(),
                                    score = det.score as f64,
                                    threshold = det.threshold as f64,
                                    tdoa_samples = spatial_log_ctx.tdoa_samples,
                                    coherence = spatial_log_ctx.coherence,
                                    mvdr_suppression_db = spatial_log_ctx.mvdr_suppression_db,
                                    pre_agc_rms_dbfs = spatial_log_ctx.pre_agc_rms_dbfs,
                                    noise_floor_dbfs = spatial_log_ctx.noise_floor_dbfs,
                                    speech_gate = spatial_log_ctx.speech_gate,
                                    media_playing = spatial_log_ctx.media_playing;
                                    "stop word {} suppressed by WakeVadGate (no voiced speech in last {} ms, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, pre_agc={:.1}dBFS, floor={:.1}dBFS, gate={}, media={})",
                                    safe_id,
                                    WAKE_VAD_HANGOVER_MS,
                                    spatial_log_ctx.tdoa_samples,
                                    spatial_log_ctx.coherence,
                                    spatial_log_ctx.mvdr_suppression_db,
                                    spatial_log_ctx.pre_agc_rms_dbfs,
                                    spatial_log_ctx.noise_floor_dbfs,
                                    spatial_log_ctx.speech_gate,
                                    spatial_log_ctx.media_playing
                                );
                            }
                            Ok(Some(det))
                                if !stop_word_passes_media_gate(
                                    any_media_playing,
                                    wake_level.rms_dbfs,
                                    noise_floor_dbfs,
                                    det.score,
                                    det.threshold,
                                ) =>
                            {
                                sm.cancel_last_refractory();
                                let safe_id = redacted_wake_id(&det.id);
                                let snr_db = wake_level.rms_dbfs - noise_floor_dbfs;
                                log::info!(
                                    target: "quack::wake",
                                    event = "stop_word_snr_reject",
                                    id = safe_id,
                                    engine = det.engine.as_str(),
                                    score = det.score as f64,
                                    threshold = det.threshold as f64,
                                    snr_db = snr_db as f64,
                                    pre_agc_dbfs = wake_level.rms_dbfs as f64,
                                    floor_dbfs = noise_floor_dbfs as f64;
                                    "stop word rejected under media bleed"
                                );
                            }
                            Ok(Some(det)) => {
                                stop_fired = true;
                                log_keyword_action_spatial("stop_spatial", &det, spatial_log_ctx);
                                let legacy = wakeword::Detection {
                                    name: det.id,
                                    probability: det.score,
                                    at: det.at,
                                    at_samples: det.at_samples,
                                };
                                if core.send(CoreEvent::StopWord(legacy)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("stop word manager: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                stop_was_on = stop_on;

                let mut snooze_fired = false;
                if snooze_on && !stop_fired {
                    if let Some(snz) = &mut snooze_manager {
                        if !snooze_was_on {
                            snz.soft_reset();
                        }
                        snz.set_media_playing(external_media_playing);
                        snz.set_speech_active(wake_vad_open);
                        match snz.feed_with_taps(&frame.samples, &wake_samples) {
                            Ok(Some(det)) => {
                                snooze_fired = true;
                                log_keyword_action_spatial("snooze_spatial", &det, spatial_log_ctx);
                                let legacy = wakeword::Detection {
                                    name: det.id,
                                    probability: det.score,
                                    at: det.at,
                                    at_samples: det.at_samples,
                                };
                                if core.send(CoreEvent::SnoozeWord(legacy)).is_err() {
                                    gone = true;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("snooze quick-phrase manager: {e}"),
                        }
                    }
                }
                if gone {
                    break;
                }
                snooze_was_on = snooze_on;

                if stop_fired || snooze_fired {
                    barge_in.disarm();
                    wake_vad.reset();
                    stream_hangover_carry_ms = 0;
                    stream_silence_ms = 0;
                    utterance_rms.clear();
                    pre_agc_utterance_rms.clear();
                    if let Some(m) = &mut manager {
                        m.soft_reset();
                    }
                    recent.clear();
                } else {
                    if mode == MicMode::Wake && mic.local_barge_in_enabled() {
                        let barge_epoch = mic.local_barge_in_epoch();
                        let ambient_floor = idle_ambient_floor_dbfs
                            .or_else(|| mic.ambient_noise_floor_dbfs())
                            .unwrap_or_else(|| wake_vad.noise_floor_dbfs());
                        if let Some((peak_prob, sustained_ms, preroll)) =
                            barge_in.feed(barge_epoch, &frame, wake_level.rms_dbfs, ambient_floor)
                        {
                            barge_in.disarm();
                            mic.set_local_barge_in(false);
                            mic.set(MicMode::Stream);
                            spatial_log_ctx.speech_gate = true;
                            if !last_spatial_speech {
                                last_spatial_speech = true;
                                log_spatial_speech_gate_transition(
                                    true,
                                    MicMode::Stream,
                                    spatial_log_ctx,
                                );
                            }
                            if let Some(gate) = &speech_gate {
                                gate.store(true, std::sync::atomic::Ordering::Release);
                            }
                            log::info!(
                                event = "barge_in_spatial",
                                peak_prob = peak_prob as f64,
                                sustained_ms = sustained_ms as u64,
                                tdoa_samples = spatial_log_ctx.tdoa_samples,
                                coherence = spatial_log_ctx.coherence,
                                mvdr_suppression_db = spatial_log_ctx.mvdr_suppression_db,
                                pre_agc_rms_dbfs = spatial_log_ctx.pre_agc_rms_dbfs,
                                noise_floor_dbfs = spatial_log_ctx.noise_floor_dbfs,
                                speech_gate = true,
                                media_playing = spatial_log_ctx.media_playing;
                                "barge-in spatial (prob={:.3}, dur={}ms, tdoa={:+.2}, coh={:.3}, mvdr={:.2}dB, pre_agc={:.1}dBFS, floor={:.1}dBFS, gate=true, media={})",
                                peak_prob,
                                sustained_ms,
                                spatial_log_ctx.tdoa_samples,
                                spatial_log_ctx.coherence,
                                spatial_log_ctx.mvdr_suppression_db,
                                spatial_log_ctx.pre_agc_rms_dbfs,
                                spatial_log_ctx.noise_floor_dbfs,
                                spatial_log_ctx.media_playing
                            );
                            if let Some(m) = &mut manager {
                                m.soft_reset();
                            }
                            stream_hangover_carry_ms = wake_vad
                                .hangover_remaining_ms()
                                .max(u64::from(WAKE_VAD_HANGOVER_MS));
                            wake_vad.reset();
                            utterance_rms.clear();
                            pre_agc_utterance_rms.clear();
                            stream_audio_ms = Some(0);
                            stream_silence_ms = 0;
                            recent.clear();
                            if core
                                .send(CoreEvent::LocalBargeIn {
                                    peak_prob,
                                    sustained_ms,
                                })
                                .is_err()
                            {
                                break;
                            }
                            for f in preroll {
                                if core
                                    .send(CoreEvent::MicFrame {
                                        frame: f,
                                        wake_preroll: false,
                                    })
                                    .is_err()
                                {
                                    gone = true;
                                    break;
                                }
                            }
                            if gone {
                                break;
                            }
                            continue;
                        }
                    } else {
                        barge_in.disarm();
                    }
                    let frame_rms_dbfs = frame.level.rms_dbfs;
                    let utterance_rms_dbfs = utterance_rms.peak_dbfs();
                    let pre_agc_utterance_rms_dbfs = pre_agc_utterance_rms.peak_dbfs();
                    match mode {
                        MicMode::Wake => {
                            stream_audio_ms = None;
                            let Some(m) = &mut manager else { continue };
                            let media_bleed_dbfs = wake_vad.effective_media_bleed_dbfs();
                            m.set_media_playing(external_media_playing);
                            m.set_media_bleed_dbfs(media_bleed_dbfs);
                            m.set_speech_active(neural_speech_active);
                            let result = m.feed_with_taps(&frame.samples, &wake_samples);
                            let cur_stats = m.stats();
                            if cur_stats.invocations >= last_mgr_invocations {
                                active_telemetry.add_evals(cur_stats.invocations - last_mgr_invocations);
                            }
                            last_mgr_invocations = cur_stats.invocations;
                            if cur_stats.cpu_s > last_mgr_cpu_s {
                                active_telemetry.add_eval_cpu_s(cur_stats.cpu_s - last_mgr_cpu_s);
                                last_mgr_cpu_s = cur_stats.cpu_s;
                            }
                            recent.push_back(frame);
                            while recent.len() > pre_roll_limit {
                                recent.pop_front();
                            }
                            match result {
                                Ok(Some(det))
                                    if det.engine == wakeword::WakeEngineKind::MicroWakeWord
                                        && !wake_vad_open
                                        && !high_confidence_mww_bypass_for_media_bleed(
                                            det.score,
                                            det.threshold,
                                            utterance_rms_dbfs,
                                            external_media_playing,
                                            media_bleed_dbfs,
                                        ) =>
                                {
                                    m.cancel_last_refractory();
                                    log_wake_vad_suppressed(
                                        &det,
                                        "wake",
                                        utterance_rms_dbfs,
                                        frame_rms_dbfs,
                                        spatial_log_ctx,
                                    );
                                }
                                Ok(Some(det)) => {
                                    mic.set_last_wake_utterance_rms_dbfs(pre_agc_utterance_rms_dbfs);
                                    mic.set(MicMode::Stream);
                                    spatial_log_ctx.speech_gate = true;
                                    if !last_spatial_speech {
                                        last_spatial_speech = true;
                                        log_spatial_speech_gate_transition(
                                            true,
                                            MicMode::Stream,
                                            spatial_log_ctx,
                                        );
                                    }
                                    if let Some(gate) = &speech_gate {
                                        gate.store(true, std::sync::atomic::Ordering::Release);
                                    }
                                    m.soft_reset();
                                    stream_hangover_carry_ms = wake_vad.hangover_remaining_ms();
                                    wake_vad.reset();
                                    utterance_rms.clear();
                                    pre_agc_utterance_rms.clear();
                                    stream_audio_ms = Some(0);
                                    stream_silence_ms = 0;
                                    log_wake_spatial(&det, "wake", spatial_log_ctx);
                                    if core.send(CoreEvent::QuackWakeDetected(det)).is_err() {
                                        break;
                                    }
                                    let mut gone = false;
                                    for f in recent.drain(..) {
                                        if core.send(CoreEvent::MicFrame { frame: f, wake_preroll: true }).is_err() {
                                            gone = true;
                                            break;
                                        }
                                    }
                                    if gone {
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => log::warn!("wake manager: {e}"),
                            }
                        }
                        MicMode::Stream => {
                            recent.clear();
                            let frame_ms =
                                (frame.samples.len() as u64 * 1000) / audio::CAPTURE_RATE as u64;
                            let elapsed_ms = stream_audio_ms.unwrap_or(0).saturating_add(frame_ms);
                            stream_audio_ms = Some(elapsed_ms);
                            let mut rewake = None;
                            if let Some(m) = &mut manager {
                                let media_bleed_dbfs = wake_vad.effective_media_bleed_dbfs();
                                m.set_media_playing(external_media_playing);
                                m.set_media_bleed_dbfs(media_bleed_dbfs);
                                // Suppress neural WhisperWake ONNX dispatch during active Stream
                                // turns to prevent mid-turn chatter re-wakes and unnecessary CPU.
                                m.set_speech_active(false);
                                match m.feed_with_taps(&frame.samples, &wake_samples) {
                                    Ok(Some(det))
                                        if det.engine == wakeword::WakeEngineKind::WhisperWake =>
                                    {
                                        m.soft_reset();
                                        let safe_id = redacted_wake_id(&det.id);
                                        log::debug!(
                                            event = "wake_stream_suppressed",
                                            id = safe_id,
                                            engine = det.engine.as_str(),
                                            score = det.score as f64,
                                            threshold = det.threshold as f64;
                                            "suppressed mid-turn WhisperWake re-wake for {} during MicMode::Stream",
                                            safe_id
                                        );
                                    }
                                    Ok(Some(_det)) if elapsed_ms < STREAM_REWAKE_GRACE_MS => {
                                        m.soft_reset();
                                    }
                                    Ok(Some(det))
                                        if det.engine == wakeword::WakeEngineKind::MicroWakeWord
                                            && !wake_vad_open
                                            && !high_confidence_mww_bypass_for_media_bleed(
                                                det.score,
                                                det.threshold,
                                                utterance_rms_dbfs,
                                                external_media_playing,
                                                media_bleed_dbfs,
                                            ) =>
                                    {
                                        m.cancel_last_refractory();
                                        log_wake_vad_suppressed(
                                            &det,
                                            "stream",
                                            utterance_rms_dbfs,
                                            frame_rms_dbfs,
                                            spatial_log_ctx,
                                        );
                                    }
                                    Ok(Some(det)) => {
                                        rewake = Some(det);
                                    }
                                    Ok(None) => {}
                                    Err(e) => log::warn!("wake manager (stream): {e}"),
                                }
                                let cur_stats = m.stats();
                                last_mgr_invocations = cur_stats.invocations;
                                last_mgr_cpu_s = cur_stats.cpu_s;
                            }
                            if core.send(CoreEvent::MicFrame { frame, wake_preroll: false }).is_err() {
                                break;
                            }
                            if let Some(det) = rewake {
                                mic.set_last_wake_utterance_rms_dbfs(pre_agc_utterance_rms_dbfs);
                                if let Some(m) = &mut manager {
                                    m.soft_reset();
                                }
                                spatial_log_ctx.speech_gate = true;
                                if !last_spatial_speech {
                                    last_spatial_speech = true;
                                    log_spatial_speech_gate_transition(
                                        true,
                                        MicMode::Stream,
                                        spatial_log_ctx,
                                    );
                                }
                                if let Some(gate) = &speech_gate {
                                    gate.store(true, std::sync::atomic::Ordering::Release);
                                }
                                stream_hangover_carry_ms = wake_vad.hangover_remaining_ms();
                                wake_vad.reset();
                                utterance_rms.clear();
                                pre_agc_utterance_rms.clear();
                                stream_audio_ms = Some(0);
                                stream_silence_ms = 0;
                                log_wake_spatial(&det, "stream", spatial_log_ctx);
                                if core.send(CoreEvent::QuackWakeDetected(det)).is_err() {
                                    break;
                                }
                            }
                        }
                        MicMode::Enroll => {
                            stream_audio_ms = None;
                            wake_vad.reset();
                            utterance_rms.clear();
                            pre_agc_utterance_rms.clear();
                            recent.clear();
                            if let Some(tx) = &enroll_tx {
                                // Never block capture thread during enrollment.
                                let _ = tx.try_send(frame);
                            }
                        }
                        MicMode::Off => {
                            stream_audio_ms = None;
                            wake_vad.reset();
                            utterance_rms.clear();
                            pre_agc_utterance_rms.clear();
                            recent.clear();
                        }
                    }
                }

                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let Some(m) = &manager {
                        let cur_stats = m.stats();
                        if let Ok(mut s) = stats.lock() {
                            *s = Some(cur_stats);
                        }
                        if cur_stats.invocations >= last_mgr_invocations {
                            active_telemetry.add_evals(cur_stats.invocations - last_mgr_invocations);
                        }
                        last_mgr_invocations = cur_stats.invocations;
                        if cur_stats.cpu_s > last_mgr_cpu_s {
                            active_telemetry.add_eval_cpu_s(cur_stats.cpu_s - last_mgr_cpu_s);
                            last_mgr_cpu_s = cur_stats.cpu_s;
                        }
                        active_telemetry.sync_adaptation(m.adaptation_stats());
                    }
                }
            }
            if let Some(gate) = &speech_gate {
                gate.store(false, std::sync::atomic::Ordering::Release);
            }
            if let Some(m) = &manager {
                let cur_stats = m.stats();
                if let Ok(mut s) = stats.lock() {
                    *s = Some(cur_stats);
                }
                if cur_stats.invocations >= last_mgr_invocations {
                    active_telemetry.add_evals(cur_stats.invocations - last_mgr_invocations);
                }
                if cur_stats.cpu_s > last_mgr_cpu_s {
                    active_telemetry.add_eval_cpu_s(cur_stats.cpu_s - last_mgr_cpu_s);
                }
                active_telemetry.sync_adaptation(m.adaptation_stats());
            }
            let final_snap = active_telemetry.snapshot();
            log::debug!(
                event = "wake_thread_stopped",
                evals_total = final_snap.evals_total,
                eval_duty_pct = final_snap.eval_duty_pct as f64,
                eval_total_cpu_pct = final_snap.eval_total_cpu_pct as f64;
                "wake word manager thread stopped (eval_duty_pct={:.2}, eval_total_cpu_pct={:.2})",
                final_snap.eval_duty_pct,
                final_snap.eval_total_cpu_pct
            );
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn load_speech_fixture() -> Vec<i16> {
        let wav = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        hound::WavReader::open(&wav)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect()
    }

    fn run_manager_with_pcm(samples: &[i16], local_barge_in: bool) -> (Vec<CoreEvent>, Arc<MicControl>) {
        let (tx, rx) = mpsc::sync_channel(samples.len() / audio::FRAME_SAMPLES + 2);
        for (i, chunk) in samples.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: chunk.to_vec().into(),
                index: i as u64,
                level: audio::Level::of(chunk),
            })
            .unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_local_barge_in(local_barge_in);
        let (core_tx, core_rx) = mpsc::channel();
        let h = spawn_manager(
            rx,
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap();
        h.join().unwrap();
        (core_rx.try_iter().collect(), mic)
    }

    #[test]
    fn media_local_barge_in_fires_only_when_armed_and_past_450ms_grace_window() {
        let speech = load_speech_fixture();
        // Prepend 500 ms of silence (simulating Sound Pack onset grace window) before speech.
        let mut after_grace = vec![0i16; 8_000];
        after_grace.extend_from_slice(&speech);

        // 1. Disarmed (e.g. AEC disabled or idle): zero LocalBargeIn events.
        let (idle_events, idle_mic) = run_manager_with_pcm(&after_grace, false);
        assert!(
            idle_events.is_empty(),
            "disarmed local_barge_in must never emit events"
        );
        assert_eq!(idle_mic.mode(), MicMode::Wake);

        // 2. Armed, speech ONLY during first 440 ms grace window followed by silence: zero LocalBargeIn.
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let mut only_during_grace = speech[active_start..active_start + 7_040].to_vec(); // 440 ms
        only_during_grace.extend(std::iter::repeat_n(0i16, 16_000));
        let (grace_events, grace_mic) = run_manager_with_pcm(&only_during_grace, true);
        assert!(
            !grace_events
                .iter()
                .any(|e| matches!(e, CoreEvent::LocalBargeIn { .. })),
            "speech solely within 450 ms Sound Pack onset grace must not trigger LocalBargeIn"
        );
        assert_eq!(grace_mic.mode(), MicMode::Wake);

        // 3. Armed, sustained speech AFTER 450 ms grace: emits LocalBargeIn, switches mic to
        //    Stream, disarms local_barge_in, and forwards pre-roll MicFrames right after it.
        let (events, mic) = run_manager_with_pcm(&after_grace, true);
        let first_barge_pos = events
            .iter()
            .position(|e| matches!(e, CoreEvent::LocalBargeIn { .. }))
            .expect("expected CoreEvent::LocalBargeIn on sustained speech after grace window");
        assert_eq!(first_barge_pos, 0, "LocalBargeIn must precede forwarded MicFrames");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, CoreEvent::LocalBargeIn { .. }))
                .count(),
            1,
            "LocalBargeIn must fire once"
        );
        assert!(
            events[1..]
                .iter()
                .any(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. })),
            "expected pre-roll / live MicFrames forwarded right after LocalBargeIn"
        );
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!mic.local_barge_in_enabled());
    }

    #[test]
    fn snooze_quick_phrase_fires_strictly_when_snooze_listening_and_wake_mode() {
        let alfred_manifest =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let mut cfg = wakeword::DetectorConfig::default();
        cfg.cooloff = crate::STOP_WORD_COOLOFF;
        let spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let speech = load_speech_fixture();

        let run_snooze = |mode: MicMode, snooze_on: bool| -> Vec<CoreEvent> {
            let mgr = wakeword::WakeManager::from_slots_with_limit(
                &[spec.clone()],
                crate::STOP_WORD_REFRACTORY,
                4,
            )
            .unwrap();
            let (tx, rx) = mpsc::sync_channel(speech.len() / audio::FRAME_SAMPLES + 2);
            for (i, chunk) in speech.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
                tx.send(CaptureFrame {
                    samples: chunk.to_vec().into(),
                    index: i as u64,
                    level: audio::Level::of(chunk),
                })
                .unwrap();
            }
            drop(tx);
            let mic = Arc::new(MicControl::default());
            mic.set(mode);
            mic.set_snooze_listening(snooze_on);
            let (core_tx, core_rx) = mpsc::channel();
            let h = spawn_manager_with_snooze(
                rx,
                None,
                None,
                Some(mgr),
                Duration::from_secs(2),
                mic,
                core_tx,
                None,
                Arc::new(Mutex::new(None)),
            )
            .unwrap();
            h.join().unwrap();
            core_rx.try_iter().collect()
        };

        assert!(
            run_snooze(MicMode::Wake, false)
                .iter()
                .all(|e| !matches!(e, CoreEvent::SnoozeWord(_))),
            "snooze must never fire when snooze_listening is false"
        );
        assert!(
            run_snooze(MicMode::Off, true)
                .iter()
                .all(|e| !matches!(e, CoreEvent::SnoozeWord(_))),
            "snooze must never fire when MicMode::Off"
        );
        assert!(
            run_snooze(MicMode::Wake, true)
                .iter()
                .any(|e| matches!(e, CoreEvent::SnoozeWord(_))),
            "expected SnoozeWord when snooze_listening is true and MicMode::Wake"
        );
    }

    fn synth_pink_noise_pcm(duration_ms: usize, seed: u32, target_rms_dbfs: f32) -> Vec<i16> {
        let len = (audio::CAPTURE_RATE as usize * duration_ms) / 1000;
        let mut lcg = seed;
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = (((lcg >> 16) as i16) as f64) / 32768.0;
            b0 = 0.99886 * b0 + white * 0.0555179;
            b1 = 0.99332 * b1 + white * 0.0750759;
            b2 = 0.96900 * b2 + white * 0.1538520;
            b3 = 0.86650 * b3 + white * 0.3104856;
            b4 = 0.55000 * b4 + white * 0.5329522;
            b5 = -0.7616 * b5 - white * 0.0168980;
            let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
            b6 = white * 0.115926;
            raw.push(pink);
        }
        let rms = (raw.iter().map(|&x| x * x).sum::<f64>() / raw.len().max(1) as f64).sqrt();
        let target_lin = 10.0f64.powf(target_rms_dbfs as f64 / 20.0) * 32768.0;
        let scale = if rms > 1e-9 { target_lin / rms } else { 0.0 };
        raw.into_iter()
            .map(|x| (x * scale).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    fn send_pcm_frames(tx: &mpsc::SyncSender<CaptureFrame>, pcm: &[i16]) {
        for (i, chunk) in pcm.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
            tx.send(CaptureFrame {
                samples: chunk.to_vec().into(),
                index: i as u64,
                level: audio::Level::of(chunk),
            })
            .unwrap();
        }
    }

    #[test]
    fn wake_vad_gate_tracks_450ms_speech_hangover_and_rejects_room_noise() {
        let mut gate = WakeVadGate::new();

        // 2.0 s of -34 dBFS pink room noise must keep WakeVadGate strictly closed.
        let noise = synth_pink_noise_pcm(2000, 0xA010_0001, -34.0);
        for chunk in noise.chunks_exact(audio::FRAME_SAMPLES) {
            assert!(
                !gate.feed(chunk),
                "WakeVadGate must stay closed on -34 dBFS room noise"
            );
        }

        // Real speech opens the gate and holds for 450 ms of trailing silence before closing.
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .expect("voiced region in speech fixture");
        let active_slice = &speech[active_start..(active_start + 8_000).min(speech.len())];
        let mut opened = false;
        for chunk in active_slice.chunks_exact(audio::FRAME_SAMPLES) {
            opened |= gate.feed(chunk);
        }
        assert!(opened && gate.is_open(), "WakeVadGate must open on active human speech");

        // Silence frames drain earshot's 1-2 frame GRU decay plus the 650 ms hangover cleanly.
        let silence = [0i16; audio::FRAME_SAMPLES];
        let mut closed_at_ms = None;
        for step in 1..=45 {
            if !gate.feed(&silence) && closed_at_ms.is_none() {
                closed_at_ms = Some(step * 20);
            }
        }
        assert!(
            closed_at_ms.is_some_and(|ms| (640..=740).contains(&ms)),
            "expected WakeVadGate hangover near 650 ms, closed at {closed_at_ms:?} ms"
        );
        assert!(!gate.is_open(), "WakeVadGate must remain closed after hangover drains");
    }

    #[test]
    fn room_noise_wake_is_suppressed_by_wake_vad_gate_while_real_speech_wakes() {
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        // Ultra-low cutoff (0.01) forces microWakeWord to emit detections on -34 dBFS pink noise,
        // proving WakeVadGate actively suppresses non-speech false wakes in both spawn() and
        // spawn_manager_with_snooze().
        let mut forced_fp_cfg = wakeword::DetectorConfig::default();
        forced_fp_cfg.cutoff = Some(0.01);
        let noise = synth_pink_noise_pcm(2200, 0xA020_0002, -34.0);
        let silence_pad = vec![0i16; audio::CAPTURE_RATE as usize];

        // 1a. Legacy spawn(): room noise suppressed.
        let det_noise = wakeword::Detector::new(
            &wakeword::Model::load(&alfred_manifest).unwrap(),
            &forced_fp_cfg,
        )
        .unwrap();
        let (tx, rx) = mpsc::sync_channel(noise.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &noise);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn(rx, Some(det_noise), Vec::new(), Arc::clone(&mic), core_tx, Arc::new(Mutex::new(None)))
            .unwrap()
            .join()
            .unwrap();
        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            events.iter().all(|e| !matches!(e, CoreEvent::WakeWord(_))),
            "spawn() must suppress room-noise wake detections via WakeVadGate"
        );
        assert_eq!(mic.mode(), MicMode::Wake);

        // 1b. spawn_manager_with_snooze(): room noise suppressed.
        let forced_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: forced_fp_cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let mgr_noise = wakeword::WakeManager::from_slots(&[forced_spec], Duration::from_secs(2))
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(noise.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &noise);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_with_snooze(
            rx,
            Some(mgr_noise),
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, CoreEvent::QuackWakeDetected(_))),
            "spawn_manager_with_snooze() must suppress room-noise wake detections via WakeVadGate"
        );
        assert_eq!(mic.mode(), MicMode::Wake);

        // 2. Real human speech wakes cleanly through WakeVadGate in both spawn() and
        //    spawn_manager_with_snooze() at default production cutoff.
        let speech = load_speech_fixture();
        let mut speech_stream = silence_pad;
        speech_stream.extend_from_slice(&speech);

        let det_real = wakeword::Detector::new(
            &wakeword::Model::load(&alfred_manifest).unwrap(),
            &wakeword::DetectorConfig::default(),
        )
        .unwrap();
        let (tx, rx) = mpsc::sync_channel(speech_stream.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &speech_stream);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn(rx, Some(det_real), Vec::new(), Arc::clone(&mic), core_tx, Arc::new(Mutex::new(None)))
            .unwrap()
            .join()
            .unwrap();
        let ev_spawn: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            ev_spawn.iter().any(|e| matches!(e, CoreEvent::WakeWord(_))),
            "spawn() must emit WakeWord on real speech through WakeVadGate"
        );

        let real_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: wakeword::DetectorConfig::default(),
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let mgr_real =
            wakeword::WakeManager::from_slots(&[real_spec], Duration::from_secs(2)).unwrap();
        let (tx, rx) = mpsc::sync_channel(speech_stream.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &speech_stream);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_with_snooze(
            rx,
            Some(mgr_real),
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        let ev_mgr: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            ev_mgr
                .iter()
                .any(|e| matches!(e, CoreEvent::QuackWakeDetected(_))),
            "spawn_manager_with_snooze() must emit QuackWakeDetected on real speech through WakeVadGate"
        );
    }

    #[test]
    fn stream_mode_rewake_fires_after_grace_without_interrupting_mic_frames() {
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: wakeword::DetectorConfig::default(),
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let speech = load_speech_fixture();

        let run_stream = |pcm: &[i16], spec: &wakeword::WakeSlotSpec| -> Vec<CoreEvent> {
            let mgr = wakeword::WakeManager::from_slots(&[spec.clone()], Duration::from_secs(2))
                .unwrap();
            let (tx, rx) = mpsc::sync_channel(pcm.len() / audio::FRAME_SAMPLES + 2);
            send_pcm_frames(&tx, pcm);
            drop(tx);
            let mic = Arc::new(MicControl::default());
            mic.set(MicMode::Stream);
            let (core_tx, core_rx) = mpsc::channel();
            let h = spawn_manager(
                rx,
                Some(mgr),
                None,
                Duration::from_secs(2),
                mic,
                core_tx,
                None,
                Arc::new(Mutex::new(None)),
            )
            .unwrap();
            h.join().unwrap();
            core_rx.try_iter().collect()
        };

        // 1. Wake phrase spoken strictly inside the 2.0 s Stream entry grace window must be
        //    suppressed while every MicFrame streams uninterrupted.
        let mut inside_grace =
            speech[..speech.len().min(audio::CAPTURE_RATE as usize * 18 / 10)].to_vec();
        inside_grace.truncate((inside_grace.len() / audio::FRAME_SAMPLES) * audio::FRAME_SAMPLES);
        let expected_inside_frames = inside_grace.len() / audio::FRAME_SAMPLES;
        let early_events = run_stream(&inside_grace, &spec);
        assert_eq!(
            early_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. }))
                .count(),
            expected_inside_frames,
            "every MicFrame must stream uninterrupted during Stream grace"
        );
        assert!(
            early_events
                .iter()
                .all(|e| !matches!(e, CoreEvent::QuackWakeDetected(_))),
            "re-wake inside 2.0 s Stream entry grace must be suppressed"
        );

        // 2. Wake phrase spoken > 2.0 s into MicMode::Stream emits QuackWakeDetected while
        //    every single MicFrame still streams uninterrupted.
        let mut after_grace = vec![0i16; audio::CAPTURE_RATE as usize * 22 / 10]; // 2.2 s
        after_grace.extend_from_slice(&speech);
        let expected_after_frames = after_grace.len() / audio::FRAME_SAMPLES;
        let late_events = run_stream(&after_grace, &spec);
        assert_eq!(
            late_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. }))
                .count(),
            expected_after_frames,
            "every MicFrame must stream uninterrupted even when Stream re-wake fires"
        );
        assert_eq!(
            late_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::QuackWakeDetected(_)))
                .count(),
            1,
            "expected QuackWakeDetected once wake word is spoken > 2.0 s into MicMode::Stream"
        );

        // 3. Room noise past the 2.0 s Stream entry grace is still suppressed by WakeVadGate even
        //    with an ultra-low 0.01 cutoff, while every MicFrame streams uninterrupted.
        let mut forced_fp_cfg = wakeword::DetectorConfig::default();
        forced_fp_cfg.cutoff = Some(0.01);
        let noise_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: forced_fp_cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let noise_after_grace = synth_pink_noise_pcm(4_000, 0xA030_0003, -34.0);
        let expected_noise_frames = noise_after_grace.len() / audio::FRAME_SAMPLES;
        let noise_events = run_stream(&noise_after_grace, &noise_spec);
        assert_eq!(
            noise_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. }))
                .count(),
            expected_noise_frames
        );
        assert!(
            noise_events
                .iter()
                .all(|e| !matches!(e, CoreEvent::QuackWakeDetected(_))),
            "room noise past 2.0 s Stream grace must be suppressed by WakeVadGate"
        );

        // 4. Legacy spawn() also emits CoreEvent::WakeWord after 2.0 s Stream grace without
        //    dropping any MicFrame.
        let det = wakeword::Detector::new(
            &wakeword::Model::load(&alfred_manifest).unwrap(),
            &wakeword::DetectorConfig::default(),
        )
        .unwrap();
        let (tx, rx) = mpsc::sync_channel(after_grace.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &after_grace);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Stream);
        let (core_tx, core_rx) = mpsc::channel();
        spawn(rx, Some(det), Vec::new(), mic, core_tx, Arc::new(Mutex::new(None)))
            .unwrap()
            .join()
            .unwrap();
        let legacy_events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert_eq!(
            legacy_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. }))
                .count(),
            expected_after_frames
        );
        assert_eq!(
            legacy_events
                .iter()
                .filter(|e| matches!(e, CoreEvent::WakeWord(_)))
                .count(),
            1,
            "legacy spawn() must emit WakeWord after 2.0 s Stream grace"
        );
    }

    #[test]
    fn wake_vad_gate_rejects_quiet_minus_56dbfs_speech_and_accepts_midfield_pre_agc_speech() {
        let mut gate = WakeVadGate::new();
        gate.seed_noise_floor_dbfs(-60.0);
        let speech = load_speech_fixture();
        // 1. Scale active speech region to -56 dBFS so every frame stays strictly below the
        //    pre-AGC -48 dBFS quiet-room floor: must never open regardless of earshot probability.
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .expect("voiced region in speech fixture");
        let active_slice = &speech[active_start..(active_start + 16_000).min(speech.len())];
        let sq_sum: f64 = active_slice
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        let cur_rms = (sq_sum / active_slice.len().max(1) as f64).sqrt().max(1.0);
        let scale_slice = |target_db: f64| -> Vec<i16> {
            let target_rms = 10.0f64.powf(target_db / 20.0) * 32768.0;
            let gain = target_rms / cur_rms;
            active_slice
                .iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };
        let quiet_speech = scale_slice(-56.0);
        for chunk in quiet_speech.chunks_exact(audio::FRAME_SAMPLES) {
            assert!(
                audio::Level::of(chunk).rms_dbfs < -48.0,
                "scaled quiet fixture chunk reached {:.2} dBFS",
                audio::Level::of(chunk).rms_dbfs
            );
            assert!(
                !gate.feed(chunk),
                "WakeVadGate must never open on sub--48 dBFS silent-room audio regardless of raw earshot probability"
            );
        }
        assert!(!gate.is_open());

        // 2. Casual mid-field pre-AGC office speech (-51 dBFS average, +9 dB above -60 dBFS
        //    ambient floor) must open BOTH WakeVadGate and neural_speech_active under the -48 dBFS
        //    pre-AGC floor while the legacy -42 dBFS post-AGC floor rejects every frame (proving
        //    the regression test actually fails if the floor regresses to -42 dBFS).
        gate.reset();
        gate.seed_noise_floor_dbfs(-60.0);
        let midfield_speech = scale_slice(-51.0);
        let mut legacy_vad = audio::NeuralVad::new(audio::VadConfig {
            hangover_ms: 0,
            voiced_margin_db: 2.5,
            ..audio::VadConfig::default()
        });
        legacy_vad.seed_noise_floor_dbfs(-60.0);
        let mut saw_open = false;
        let mut neural_frames = 0usize;
        let mut legacy_neural_frames = 0usize;
        for chunk in midfield_speech.chunks_exact(audio::FRAME_SAMPLES) {
            if gate.feed(chunk) {
                saw_open = true;
            }
            if gate.neural_speech_active() {
                neural_frames += 1;
            }
            if legacy_vad.feed(chunk).voice_active {
                legacy_neural_frames += 1;
            }
        }
        assert_eq!(
            legacy_neural_frames, 0,
            "control check: -42 dBFS post-AGC floor must produce 0 voiced frames on -51 dBFS pre-AGC speech"
        );
        assert!(
            saw_open && neural_frames >= 5,
            "mid-field -51 dBFS pre-AGC speech over -60 dBFS floor must open WakeVadGate and neural dispatch (open={saw_open}, neural_frames={neural_frames})"
        );
    }

    #[test]
    fn stop_manager_suppresses_unvoiced_room_noise_while_allowing_voiced_stop_word() {
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let mut forced_cfg = wakeword::DetectorConfig::default();
        forced_cfg.cutoff = Some(0.01);
        let noise_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: forced_cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let stop_noise_mgr = wakeword::WakeManager::from_slots_with_limit(
            &[noise_spec],
            crate::STOP_WORD_REFRACTORY,
            4,
        )
        .unwrap();
        let noise = synth_pink_noise_pcm(2_200, 0xA040_0004, -34.0);
        let (tx, rx) = mpsc::sync_channel(noise.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &noise);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_stop_listening(true);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_with_snooze(
            rx,
            None,
            Some(stop_noise_mgr),
            None,
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        let noise_events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            noise_events
                .iter()
                .all(|e| !matches!(e, CoreEvent::StopWord(_))),
            "unvoiced -34 dBFS noise must never fire StopWord when gated by WakeVadGate"
        );

        let speech = load_speech_fixture();
        let mut real_cfg = wakeword::DetectorConfig::default();
        real_cfg.cooloff = crate::STOP_WORD_COOLOFF;
        let speech_spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: real_cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let stop_speech_mgr = wakeword::WakeManager::from_slots_with_limit(
            &[speech_spec],
            crate::STOP_WORD_REFRACTORY,
            4,
        )
        .unwrap();
        let (tx, rx) = mpsc::sync_channel(speech.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &speech);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_stop_listening(true);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_with_snooze(
            rx,
            None,
            Some(stop_speech_mgr),
            None,
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        let speech_events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            speech_events
                .iter()
                .any(|e| matches!(e, CoreEvent::StopWord(_))),
            "real voiced utterance must still fire StopWord through WakeVadGate"
        );
    }

    #[test]
    fn high_confidence_mww_bypass_rescues_far_field_quiet_room_while_blocking_noise_floor_cutoffs() {
        // Strong far-field detection at -46 dBFS against real cutoff (0.80) bypasses cleanly.
        assert!(high_confidence_mww_bypass(0.85, 0.80, -46.0));
        assert!(high_confidence_mww_bypass(0.841, 0.80, -46.0));
        // Marginal detections strictly below threshold + 0.04 remain subject to WakeVadGate.
        assert!(!high_confidence_mww_bypass(0.82, 0.80, -46.0));
        // Sub-production/debug cutoffs (e.g. 0.01 torture tests) never bypass stationary-noise checks.
        assert!(!high_confidence_mww_bypass(0.10, 0.01, -34.0));
        // Near-digital silence stays blocked.
        assert!(!high_confidence_mww_bypass(0.95, 0.80, -60.0));

        // When external media is playing, bypass tightens to +0.08 and >= -48.0 dBFS.
        assert!(!high_confidence_mww_bypass_with_media(0.85, 0.80, -46.0, true));
        assert!(!high_confidence_mww_bypass_with_media(0.89, 0.80, -50.0, true));
        assert!(high_confidence_mww_bypass_with_media(0.89, 0.80, -46.0, true));
    }

    #[test]
    fn wake_vad_suppression_does_not_deafen_immediate_retry() {
        // After pink-noise wake suppression (cutoff=0.01, no reset wiping detector/preroll),
        // switching immediately into real speech wakes cleanly without a 1.0 s cooldown blackout.
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let mut cfg = wakeword::DetectorConfig::default();
        cfg.cutoff = Some(0.01);
        let spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: cfg,
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let mgr = wakeword::WakeManager::from_slots(&[spec], Duration::from_millis(200)).unwrap();

        let mut combined = synth_pink_noise_pcm(1_800, 0xA050_0005, -34.0);
        // Immediately follow suppressed pink noise with real voiced speech (< 250 ms gap).
        combined.extend_from_slice(&vec![0i16; audio::CAPTURE_RATE as usize / 5]);
        combined.extend_from_slice(&load_speech_fixture());

        let (tx, rx) = mpsc::sync_channel(combined.len() / audio::FRAME_SAMPLES + 2);
        send_pcm_frames(&tx, &combined);
        drop(tx);

        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_with_snooze(
            rx,
            Some(mgr),
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();

        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CoreEvent::QuackWakeDetected(_))),
            "voiced retry immediately after WakeVadGate noise suppression must wake without 1s cooldown"
        );
    }

    #[test]
    fn utterance_peak_rms_preserves_phrase_energy_across_trailing_silence() {
        let mut utt = UtterancePeakRms::new();
        // Utterance peaks at -44.0 dBFS, followed by 300 ms (15 frames) of -58 dBFS silence
        // while the MWW sliding window completes.
        utt.push(-44.0);
        for _ in 0..15 {
            utt.push(-58.0);
        }
        assert!(
            (utt.peak_dbfs() - (-44.0)).abs() < 1e-3,
            "peak must retain -44 dBFS utterance energy, got {}",
            utt.peak_dbfs()
        );
        assert!(high_confidence_mww_bypass(0.90, 0.82, utt.peak_dbfs()));
        assert!(!high_confidence_mww_bypass(0.90, 0.82, -58.0));
        // After 50 frames (1.0 s) of silence, the old utterance peak ages out cleanly.
        for _ in 0..50 {
            utt.push(-58.0);
        }
        assert!((utt.peak_dbfs() - (-58.0)).abs() < 1e-3);
    }

    #[test]
    fn wake_vad_uses_pre_agc_tap_so_agc_boosted_room_noise_stays_idle() {
        // Real kitchen bug regression: AGC2 boosts -54 dBFS room noise up to -26 dBFS.
        // WakeVadGate must stay closed when fed pre-AGC2 room noise, while still opening
        // immediately on genuine speech.
        let mut gate = WakeVadGate::new();
        let pre_agc_quiet = synth_pink_noise_pcm(1500, 0xA050_0005, -54.0);
        let post_agc_loud = synth_pink_noise_pcm(1500, 0xA050_0005, -26.0);
        for (pre, post) in pre_agc_quiet
            .chunks_exact(audio::FRAME_SAMPLES)
            .zip(post_agc_loud.chunks_exact(audio::FRAME_SAMPLES))
        {
            assert!(audio::Level::of(post).rms_dbfs > -30.0);
            assert!(
                !gate.feed(pre),
                "pre-AGC2 quiet kitchen noise must never open WakeVadGate"
            );
        }
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let mut opened = false;
        for chunk in speech[active_start..(active_start + 6_400).min(speech.len())]
            .chunks_exact(audio::FRAME_SAMPLES)
        {
            opened |= gate.feed(chunk);
        }
        assert!(opened, "real pre-AGC2 speech must open WakeVadGate cleanly");
    }

    #[test]
    fn wake_thread_drives_spatial_speech_freeze_gate_across_idle_speech_and_stream() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let gate = Arc::new(AtomicBool::new(false));
        let quiet = synth_pink_noise_pcm(800, 0xA050_0099, -54.0);
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let speech_clip = &speech[active_start..(active_start + 8_000).min(speech.len())];

        let (tx, rx) = mpsc::sync_channel::<WakeCaptureFrame>(16);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        let h = spawn_manager_wake(
            rx,
            None,
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap();

        let make_wf = |idx: u64, chunk: &[i16], gate: &Arc<AtomicBool>| -> WakeCaptureFrame {
            let arc: Arc<[i16]> = chunk.to_vec().into();
            let level = audio::Level::of(chunk);
            WakeCaptureFrame {
                frame: CaptureFrame {
                    samples: Arc::clone(&arc),
                    index: idx,
                    level,
                },
                pre_agc_samples: arc,
                pre_agc_level: level,
                coherence: 0.8,
                tdoa_samples: 0.0,
                mvdr_suppression_db: 0.0,
                speech_gate: Some(Arc::clone(gate)),
            }
        };

        let mut idx = 0u64;
        // 1. Quiet kitchen idle in MicMode::Wake -> speech_gate must stay false (MVDR adapts).
        for chunk in quiet.chunks_exact(audio::FRAME_SAMPLES) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            !gate.load(Ordering::Acquire),
            "quiet kitchen idle must keep MVDR speech_gate false so noise covariance adapts"
        );

        // 1b. Loud unvoiced kitchen range hood (-20 dBFS, well above WakeVadGate's -30 dBFS floor
        //     cap) in MicMode::Wake must NOT falsely freeze MVDR speech_gate to true!
        let loud_hood = synth_pink_noise_pcm(800, 0xA050_00AA, -20.0);
        for chunk in loud_hood.chunks_exact(audio::FRAME_SAMPLES) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            !gate.load(Ordering::Acquire),
            "loud unvoiced kitchen range hood (-20 dBFS) must not falsely freeze MVDR speech_gate"
        );

        // 2. Real household speech in MicMode::Wake -> speech_gate must flip true (MVDR freezes).
        for chunk in speech_clip.chunks_exact(audio::FRAME_SAMPLES) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            gate.load(Ordering::Acquire),
            "real household speech must freeze MVDR speech_gate to true"
        );

        // 3. MicMode::Stream -> speech_gate carries over WakeVadGate's trailing hangover past
        //    1.0 s of stream silence, then relaxes after hangover + 1.0 s (<= 1.65 s total) so
        //    long Gemini Live conversations adapt if a kitchen appliance turns on/off mid-chat,
        //    and re-freezes immediately on speech!
        mic.set(MicMode::Stream);
        for chunk in quiet.chunks_exact(audio::FRAME_SAMPLES) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            gate.load(Ordering::Acquire),
            "MicMode::Stream must keep MVDR speech_gate frozen across short spoken pauses (800 ms)"
        );

        // Send another 220 ms of quiet (total 1.02 s > 1.0 s unfreeze window alone): carried-over
        // WakeVadGate hangover must keep the freeze gate closed past 1.0 s.
        for chunk in quiet.chunks_exact(audio::FRAME_SAMPLES).take(11) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            gate.load(Ordering::Acquire),
            "MicMode::Stream must carry WakeVadGate hangover across Wake->Stream beyond 1.0 s (total 1.02 s)"
        );

        // Send another 780 ms of quiet (total 1.80 s > 650 ms max hangover + 1.0 s unfreeze threshold).
        for chunk in quiet.chunks_exact(audio::FRAME_SAMPLES).take(39) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            !gate.load(Ordering::Acquire),
            "MicMode::Stream must relax MVDR speech_gate after carried hangover + 1.0 s silence (1.80 s)"
        );

        // Speaking again mid-conversation must immediately re-freeze MVDR speech_gate.
        for chunk in speech_clip.chunks_exact(audio::FRAME_SAMPLES) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            gate.load(Ordering::Acquire),
            "resumed conversation speech in MicMode::Stream must immediately re-freeze MVDR speech_gate"
        );

        // 4. MicMode::Off -> speech_gate clears back to false.
        mic.set(MicMode::Off);
        for chunk in quiet.chunks_exact(audio::FRAME_SAMPLES).take(4) {
            tx.send(make_wf(idx, chunk, &gate)).unwrap();
            idx += 1;
        }
        drop(tx);
        h.join().unwrap();
        let _ = core_rx;
        assert!(
            !gate.load(Ordering::Acquire),
            "MicMode::Off / thread stop must release MVDR speech_gate back to false"
        );
    }

    #[test]
    fn spatial_frontend_preserves_wake_detection_across_clean_hood_and_reverb_kitchen() {
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let model = wakeword::Model::load(&alfred_manifest).unwrap();
        let speech = load_speech_fixture();
        let kitchen = audio::VirtualSpatialKitchen::thinksmart_kitchen();

        let idle_len = audio::CAPTURE_RATE as usize; // 1.0 s idle
        let total = idle_len + speech.len();
        let mut speech_full = vec![0.0f32; total];
        for (dst, &s) in speech_full[idle_len..].iter_mut().zip(speech.iter()) {
            *dst = s as f32 / 32768.0;
        }
        let active_rms = {
            let active: Vec<f32> = speech
                .iter()
                .map(|&s| s as f32 / 32768.0)
                .filter(|x| x.abs() > 0.01)
                .collect();
            (active.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
                / active.len().max(1) as f64)
                .sqrt() as f32
        };

        let eval_wake = |label: &str, left: &[i16], right: &[i16], cfg: audio::SpatialConfig| -> (bool, f32) {
            let mut proc = audio::DualMicSpatialProcessor::with_config(cfg);
            let mut vad = WakeVadGate::new();
            let mut det = wakeword::Detector::new(&model, &wakeword::DetectorConfig::default()).unwrap();
            let mut out = [0i16; audio::FRAME_SAMPLES];
            let mut detected = false;
            let mut max_prob = 0.0f32;
            let mut peak_tdoa = 0.0f32;
            let mut peak_supp = 0.0f32;
            let mut vad_open = false;
            for start in (0..(left.len() / audio::FRAME_SAMPLES) * audio::FRAME_SAMPLES)
                .step_by(audio::FRAME_SAMPLES)
            {
                // Drive external speech freeze from the real production WakeVadGate feedback loop!
                proc.process_stereo_16k_into(
                    &left[start..start + audio::FRAME_SAMPLES],
                    &right[start..start + audio::FRAME_SAMPLES],
                    vad_open,
                    false,
                    &mut out,
                );
                vad_open = vad.feed(&out);
                if let Ok(Some(_)) = det.feed(&out) {
                    detected = true;
                }
                let p = det.last_probability();
                if p > max_prob {
                    max_prob = p;
                    let t = proc.telemetry();
                    peak_tdoa = t.tdoa_samples;
                    peak_supp = t.mvdr_suppression_db;
                }
            }
            eprintln!(
                "Wake Kitchen A/B [{label}]: detected={detected}, max_prob={max_prob:.3}, \
                 peak_tdoa={peak_tdoa:.2}, peak_mvdr_supp={peak_supp:.1} dB, \
                 noise_hops={}, rollbacks={}",
                proc.noise_hops_learned(),
                proc.rollback_count()
            );
            (detected, max_prob)
        };

        let to_i16 = |xs: &[f32]| -> Vec<i16> {
            xs.iter()
                .map(|&x| (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        // Scenario A: Clean off-axis (+40°) real wake fixture.
        let (clean_l, clean_r) = kitchen.place_point_source(&speech_full, 40.0);
        let (det_clean, prob_clean) =
            eval_wake("clean +40°", &to_i16(&clean_l), &to_i16(&clean_r), audio::SpatialConfig::default());
        assert!(
            det_clean,
            "production spatial front-end must preserve clean off-axis wake detection (max_prob={prob_clean:.3})"
        );

        // Scenario B: Reverberant tiled kitchen (RT60=500ms, DRR=+3dB) + diffuse noise.
        let (rev_l, rev_r, _) = kitchen.render_reverberant_source(&speech_full, 25.0, 500, 3.0, 0x7701);
        let (diff_l, diff_r) = kitchen.synth_diffuse_noise(total, 0x7702, active_rms * 0.12);
        let rev_l_i16: Vec<i16> = rev_l
            .iter()
            .zip(diff_l.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let rev_r_i16: Vec<i16> = rev_r
            .iter()
            .zip(diff_r.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let (det_rev, prob_rev) =
            eval_wake("reverb RT60=500ms", &rev_l_i16, &rev_r_i16, audio::SpatialConfig::default());
        assert!(
            det_rev,
            "production spatial front-end with CDR must preserve reverberant wake detection (max_prob={prob_rev:.3})"
        );

        // Scenario C: Loud directional range hood (-55°) while talker is at +25°.
        let (talk_l, talk_r) = kitchen.place_point_source(&speech_full, 25.0);
        let hood = kitchen.synth_range_hood(total, 0x7703, active_rms * 0.45);
        let (hood_l, hood_r) = kitchen.place_point_source(&hood, -55.0);
        let hood_l_i16: Vec<i16> = talk_l
            .iter()
            .zip(hood_l.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let hood_r_i16: Vec<i16> = talk_r
            .iter()
            .zip(hood_r.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let (det_hood, prob_hood) = eval_wake(
            "range hood -55° MVDR+CDR (g_min=0.32)",
            &hood_l_i16,
            &hood_r_i16,
            audio::SpatialConfig::default(),
        );
        let _ = eval_wake(
            "range hood -55° MVDR-only",
            &hood_l_i16,
            &hood_r_i16,
            audio::SpatialConfig::mvdr_only(),
        );
        let mut cfg_035 = audio::SpatialConfig::default();
        cfg_035.cdr_g_min = 0.35;
        let _ = eval_wake("range hood -55° MVDR+CDR (g_min=0.35)", &hood_l_i16, &hood_r_i16, cfg_035);
        let (det_das, prob_das) = eval_wake(
            "range hood -55° DAS baseline",
            &hood_l_i16,
            &hood_r_i16,
            audio::SpatialConfig::das_only(),
        );
        assert!(
            det_hood && prob_hood >= prob_das,
            "MVDR+CDR must recover real wake detection under directional range hood and beat DAS \
             (mvdr_cdr={prob_hood:.3} det={det_hood}, das={prob_das:.3} det={det_das})"
        );

        // Scenario D: Talker standing co-located beside the -55° range hood must also wake cleanly
        // (regression guard ensuring the ±1.5-sample interferer notch never self-nulls a co-located user).
        let (co_talk_l, co_talk_r) = kitchen.place_point_source(&speech_full, -55.0);
        let co_l_i16: Vec<i16> = co_talk_l
            .iter()
            .zip(hood_l.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let co_r_i16: Vec<i16> = co_talk_r
            .iter()
            .zip(hood_r.iter())
            .map(|(&a, &b)| ((a + b) * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect();
        let (det_co, prob_co) = eval_wake(
            "co-located hood -55° MVDR+CDR",
            &co_l_i16,
            &co_r_i16,
            audio::SpatialConfig::default(),
        );
        assert!(
            det_co,
            "MVDR+CDR must preserve wake detection when talker stands co-located beside the -55° hood (max_prob={prob_co:.3})"
        );
    }

    struct MockWhisperWakeGroup {
        speech_active_frames: Arc<AtomicU64>,
        speech_active: bool,
        emit_after_samples: Option<u64>,
        emitted: bool,
        adapt: wakeword::WakeAdaptationStats,
        stats: wakeword::Stats,
    }

    impl MockWhisperWakeGroup {
        fn new(
            speech_active_frames: Arc<AtomicU64>,
            emit_after_samples: Option<u64>,
            adapt: wakeword::WakeAdaptationStats,
        ) -> Self {
            Self {
                speech_active_frames,
                speech_active: false,
                emit_after_samples,
                emitted: false,
                adapt,
                stats: wakeword::Stats::default(),
            }
        }
    }

    impl wakeword::WakeDetectorGroup for MockWhisperWakeGroup {
        fn kind(&self) -> wakeword::WakeEngineKind {
            wakeword::WakeEngineKind::WhisperWake
        }

        fn feed(
            &mut self,
            samples: &[i16],
            at_samples: u64,
        ) -> Result<Option<wakeword::WakeDetection>, wakeword::Error> {
            self.stats.samples += samples.len() as u64;
            if self.speech_active {
                self.speech_active_frames.fetch_add(1, Ordering::Relaxed);
                self.stats.invocations += 1;
            }
            if let Some(after) = self.emit_after_samples
                && !self.emitted
                && at_samples >= after
            {
                self.emitted = true;
                self.stats.detections += 1;
                return Ok(Some(wakeword::WakeDetection {
                    id: "hey_quack".into(),
                    phrase: "Hey Quack".into(),
                    engine: wakeword::WakeEngineKind::WhisperWake,
                    language_hint: None,
                    score: 2.1,
                    threshold: 1.2,
                    at_samples,
                    at: Duration::from_secs_f64(at_samples as f64 / audio::CAPTURE_RATE as f64),
                }));
            }
            Ok(None)
        }

        fn set_sensitivity(&mut self, _sensitivity: wakeword::WakeSensitivityLevel) {}

        fn reset(&mut self) {
            self.emitted = false;
        }

        fn set_speech_active(&mut self, active: bool) {
            self.speech_active = active;
        }

        fn prefers_pre_agc(&self) -> bool {
            true
        }

        fn adaptation_stats(&self) -> wakeword::WakeAdaptationStats {
            self.adapt
        }

        fn stats(&self) -> wakeword::Stats {
            self.stats
        }

        fn slot_count(&self) -> usize {
            1
        }
    }

    fn mock_whisper_manager(
        speech_active_frames: Arc<AtomicU64>,
        emit_after_samples: Option<u64>,
        adapt: wakeword::WakeAdaptationStats,
    ) -> wakeword::WakeManager {
        let meta = wakeword::WakeModelMeta {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::WhisperWake,
            path: std::path::PathBuf::from("tiny-encoder.int8.onnx"),
            cluster_paths: vec![std::path::PathBuf::from("hey_quack.qwake")],
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
        };
        wakeword::WakeManager::from_groups(
            vec![Box::new(MockWhisperWakeGroup::new(
                speech_active_frames,
                emit_after_samples,
                adapt,
            ))],
            vec![meta],
            Duration::from_secs(2),
        )
    }

    fn send_wake_pcm_frames(tx: &mpsc::SyncSender<WakeCaptureFrame>, pcm: &[i16]) {
        for (i, chunk) in pcm.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
            let arc: Arc<[i16]> = chunk.to_vec().into();
            let level = audio::Level::of(chunk);
            tx.send(WakeCaptureFrame {
                frame: CaptureFrame {
                    samples: Arc::clone(&arc),
                    index: i as u64,
                    level,
                },
                pre_agc_samples: arc,
                pre_agc_level: level,
                coherence: 0.85,
                tdoa_samples: 0.0,
                mvdr_suppression_db: 0.0,
                speech_gate: None,
            })
            .unwrap();
        }
    }

    #[test]
    fn ambient_noise_and_clatter_keep_neural_wake_dispatch_duty_well_below_15pct() {
        // 1. Quiet -46 dBFS hum (previously kept `quiet_whisper_active` pinned!) +
        //    -34 dBFS pink kitchen noise + periodic 20 ms -18 dBFS dish clinks every 300 ms.
        let mut ambient = synth_pink_noise_pcm(3_000, 0xB010_0001, -46.0);
        ambient.extend_from_slice(&synth_pink_noise_pcm(3_000, 0xB010_0002, -34.0));
        let mut clatter = synth_pink_noise_pcm(3_000, 0xB010_0003, -34.0);
        let spike = synth_pink_noise_pcm(20, 0xB010_0004, -18.0);
        for offset in (0..clatter.len().saturating_sub(spike.len())).step_by(4_800) {
            clatter[offset..offset + spike.len()].copy_from_slice(&spike);
        }
        ambient.extend_from_slice(&clatter);

        let total_frames = (ambient.len() / audio::FRAME_SAMPLES) as u64;
        let speech_active_frames = Arc::new(AtomicU64::new(0));
        let mgr = mock_whisper_manager(
            Arc::clone(&speech_active_frames),
            None,
            wakeword::WakeAdaptationStats::default(),
        );
        let telemetry = Arc::new(WakeTelemetry::new());
        let (tx, rx) = mpsc::sync_channel(ambient.len() / audio::FRAME_SAMPLES + 2);
        send_wake_pcm_frames(&tx, &ambient);
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, _core_rx) = mpsc::channel();
        spawn_manager_wake_with_telemetry(
            rx,
            Some(mgr),
            None,
            None,
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
            Arc::clone(&telemetry),
        )
        .unwrap()
        .join()
        .unwrap();

        let snap = telemetry.snapshot();
        assert_eq!(snap.wake_frames_total, total_frames);
        assert!(
            snap.eval_duty_pct < 15.0,
            "ambient room hum + kitchen noise + dish clatter must keep neural wake duty < 15%, got {:.2}% ({}/{})",
            snap.eval_duty_pct,
            snap.eval_frames_total,
            snap.wake_frames_total
        );
        assert_eq!(
            speech_active_frames.load(Ordering::Acquire),
            snap.eval_frames_total
        );

        // 2. Real human speech opens `neural_speech_active` cleanly and closes tightly after
        //    ~220 ms hangover instead of lingering across 650 ms of trailing silence.
        let mut gate = WakeVadGate::new();
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let mut opened = false;
        for chunk in speech[active_start..(active_start + 8_000).min(speech.len())]
            .chunks_exact(audio::FRAME_SAMPLES)
        {
            gate.feed(chunk);
            opened |= gate.neural_speech_active();
        }
        assert!(opened && gate.neural_speech_active());
        let silence = [0i16; audio::FRAME_SAMPLES];
        let mut closed_at_ms = None;
        for step in 1..=25 {
            gate.feed(&silence);
            if !gate.neural_speech_active() && closed_at_ms.is_none() {
                closed_at_ms = Some(step * 20);
            }
        }
        assert!(
            closed_at_ms.is_some_and(|ms| (200..=320).contains(&ms)),
            "expected neural wake dispatch hangover near 220 ms, closed at {closed_at_ms:?} ms"
        );
    }

    #[test]
    fn stream_mode_suppresses_whisper_wake_dispatch_and_midturn_rewake() {
        let mut pcm = vec![0i16; audio::CAPTURE_RATE as usize * 22 / 10]; // 2.2 s past grace
        pcm.extend_from_slice(&load_speech_fixture());
        let expected_frames = pcm.len() / audio::FRAME_SAMPLES;

        let speech_active_frames = Arc::new(AtomicU64::new(0));
        // Even if WhisperWake tried to emit a synthetic detection at 2.3 s, MicMode::Stream must
        // keep `speech_active == false` and suppress mid-turn WhisperWake re-wakes while streaming
        // every MicFrame uninterrupted.
        let mgr = mock_whisper_manager(
            Arc::clone(&speech_active_frames),
            Some(audio::CAPTURE_RATE as u64 * 23 / 10),
            wakeword::WakeAdaptationStats::default(),
        );
        let (tx, rx) = mpsc::sync_channel(expected_frames + 2);
        send_wake_pcm_frames(&tx, &pcm);
        drop(tx);

        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Stream);
        let (core_tx, core_rx) = mpsc::channel();
        let telemetry = Arc::new(WakeTelemetry::new());
        spawn_manager_wake_with_telemetry(
            rx,
            Some(mgr),
            None,
            None,
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
            telemetry,
        )
        .unwrap()
        .join()
        .unwrap();

        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert_eq!(
            speech_active_frames.load(Ordering::Acquire),
            0,
            "MicMode::Stream must never dispatch WhisperWake with speech_active=true"
        );
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, CoreEvent::QuackWakeDetected(_))),
            "MicMode::Stream must suppress mid-turn WhisperWake chatter re-wakes"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, CoreEvent::MicFrame { wake_preroll: false, .. }))
                .count(),
            expected_frames,
            "every MicFrame must stream uninterrupted during MicMode::Stream"
        );
    }

    #[test]
    fn wake_telemetry_snapshot_tracks_evals_duty_and_adaptation_stats() {
        let speech = load_speech_fixture();
        let total_frames = (speech.len() / audio::FRAME_SAMPLES) as u64;
        let speech_active_frames = Arc::new(AtomicU64::new(0));
        let adapt = wakeword::WakeAdaptationStats {
            adapt_pos: 3,
            adapt_fp: 1,
            adapt_max_neg_margin: Some(0.72),
        };
        let mgr = mock_whisper_manager(Arc::clone(&speech_active_frames), None, adapt);
        let telemetry = Arc::new(WakeTelemetry::new());

        let (tx, rx) = mpsc::sync_channel(speech.len() / audio::FRAME_SAMPLES + 2);
        send_wake_pcm_frames(&tx, &speech);
        drop(tx);

        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, _core_rx) = mpsc::channel();
        spawn_manager_wake_with_telemetry(
            rx,
            Some(mgr),
            None,
            None,
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
            Arc::clone(&telemetry),
        )
        .unwrap()
        .join()
        .unwrap();

        let snap = telemetry.snapshot();
        assert_eq!(snap.wake_frames_total, total_frames);
        assert!(snap.eval_frames_total > 0);
        assert_eq!(snap.evals_total, snap.eval_frames_total);
        assert!(snap.eval_duty_pct > 0.0 && snap.eval_duty_pct <= 100.0);
        assert_eq!(snap.adapt_pos, 3);
        assert_eq!(snap.adapt_fp, 1);
        assert!(
            snap.adapt_max_neg_margin
                .is_some_and(|m| (m - 0.72).abs() < 1e-6),
            "expected adapt_max_neg_margin Some(0.72), got {:?}",
            snap.adapt_max_neg_margin
        );
    }

    #[test]
    fn wake_telemetry_computes_eval_total_cpu_pct_and_resets_cleanly() {
        let tel = WakeTelemetry::new();
        assert_eq!(tel.snapshot().eval_total_cpu_pct, 0.0);
        // 500 frames * 20 ms = 10.0 s of wake audio; 0.25 s total CPU = 2.5% of 1 core.
        for _ in 0..500 {
            tel.record_wake_frame(false);
        }
        tel.add_eval_cpu_s(0.25);
        tel.add_eval_cpu_s(f64::NAN);
        tel.add_eval_cpu_s(-1.0);
        let snap = tel.snapshot();
        assert_eq!(snap.eval_total_cpu_us, 250_000);
        assert!(
            (snap.eval_total_cpu_pct - 2.5).abs() < 1e-3,
            "expected 2.5% total CPU, got {}",
            snap.eval_total_cpu_pct
        );
        tel.reset();
        let reset_snap = tel.snapshot();
        assert_eq!(reset_snap.eval_total_cpu_us, 0);
        assert_eq!(reset_snap.eval_total_cpu_pct, 0.0);
    }

    #[test]
    fn wake_rollup_interval_reports_zero_for_quiet_window_after_hot_boot() {
        // Reproduces live distortion where a noisy 15-min boot window (27.16% duty) bled into
        // subsequent silent 15-min rollups (`0.0 evals/min`).
        let tel = WakeTelemetry::new();
        for i in 0..45_000u64 {
            tel.record_wake_frame(i < 12_222);
        }
        tel.add_evals(1_200);
        tel.add_eval_cpu_s(180.0); // 180 s / 900 s = 20.0% of 1 core
        let after_boot = tel.snapshot();
        assert!((after_boot.eval_duty_pct - 27.16).abs() < 0.01);
        assert!((after_boot.eval_total_cpu_pct - 20.0).abs() < 1e-3);
        assert_eq!(after_boot.eval_total_cpu_us, 180_000_000);

        // Next 15-min interval: 45,000 quiet wake frames, 0 neural eval frames, 0 evals, 0 CPU.
        for _ in 0..45_000u64 {
            tel.record_wake_frame(false);
        }
        let after_quiet = tel.snapshot();
        // Lifetime cumulative fields remain smeared > 10%, while interval_since reports exact 0.0%.
        assert!(after_quiet.eval_duty_pct > 13.0);
        assert!(after_quiet.eval_total_cpu_pct > 9.0);

        let interval = after_quiet.interval_since(&after_boot, 900.0);
        assert_eq!(interval.evals_delta, 0);
        assert_eq!(interval.evals_per_min, Some(0.0));
        assert_eq!(interval.eval_duty_pct, 0.0);
        assert_eq!(interval.eval_total_cpu_pct, 0.0);
    }

    #[test]
    fn wake_rollup_interval_exposes_burst_spike_without_uptime_dilution() {
        // 4 hours of quiet uptime (720,000 frames @ 20 ms = 14,400 s).
        let prev = WakeTelemetrySnapshot {
            evals_total: 120,
            eval_frames_total: 3_600,
            wake_frames_total: 720_000,
            eval_total_cpu_us: 36_000_000,
            eval_duty_pct: 0.5,
            eval_total_cpu_pct: 0.25,
            adapt_pos: 12,
            adapt_fp: 1,
            adapt_max_neg_margin: Some(0.80),
        };
        // 15-min burst interval (45,000 frames = 900 s): 3,330 evals (222.0/min), 80% duty, 50% CPU.
        let cur = WakeTelemetrySnapshot {
            evals_total: prev.evals_total + 3_330,
            eval_frames_total: prev.eval_frames_total + 36_000,
            wake_frames_total: prev.wake_frames_total + 45_000,
            eval_total_cpu_us: prev.eval_total_cpu_us + 450_000_000,
            // Lifetime cumulative averages would dilute this burst to ~5.18% duty / ~3.18% CPU!
            eval_duty_pct: ((39_600.0_f64 / 765_000.0) * 100.0) as f32,
            eval_total_cpu_pct: ((486.0_f64 / 15_300.0) * 100.0) as f32,
            ..prev
        };

        let interval = cur.interval_since(&prev, 900.0);
        assert_eq!(interval.evals_delta, 3_330);
        assert!(
            interval
                .evals_per_min
                .is_some_and(|r| (r - 222.0).abs() < 1e-3),
            "expected 222.0 evals/min, got {:?}",
            interval.evals_per_min
        );
        assert!(
            (interval.eval_duty_pct - 80.0).abs() < 1e-3,
            "expected 80.0% interval duty (not diluted lifetime {:.2}%), got {:.2}%",
            cur.eval_duty_pct,
            interval.eval_duty_pct
        );
        assert!(
            (interval.eval_total_cpu_pct - 50.0).abs() < 1e-3,
            "expected 50.0% interval CPU (not diluted lifetime {:.2}%), got {:.2}%",
            cur.eval_total_cpu_pct,
            interval.eval_total_cpu_pct
        );

        // Multi-thread CPU > 100% of 1 core (e.g. 4 ORT threads = 150%) is preserved accurately,
        // while duty cycle clamps cleanly at 100% across non-atomic adjacent frame reads.
        let heavy = WakeTelemetrySnapshot {
            evals_total: cur.evals_total + 100,
            eval_frames_total: cur.eval_frames_total + 1_001,
            wake_frames_total: cur.wake_frames_total + 1_000,
            eval_total_cpu_us: cur.eval_total_cpu_us + 30_000_000, // 30 s CPU over 20 s audio = 150%
            ..cur
        };
        let heavy_interval = heavy.interval_since(&cur, 20.0);
        assert_eq!(heavy_interval.eval_duty_pct, 100.0);
        assert!((heavy_interval.eval_total_cpu_pct - 150.0).abs() < 1e-3);
    }

    #[test]
    fn wake_rollup_interval_handles_zero_frames_counter_reset_and_non_finite_elapsed() {
        let base = WakeTelemetrySnapshot {
            evals_total: 5_000,
            eval_frames_total: 25_000,
            wake_frames_total: 100_000,
            eval_total_cpu_us: 200_000_000,
            eval_duty_pct: 25.0,
            eval_total_cpu_pct: 10.0,
            adapt_pos: 5,
            adapt_fp: 0,
            adapt_max_neg_margin: None,
        };

        // 1. Zero delta_wake_frames (even if eval/cpu counters moved) never divides by zero.
        let same_wake = WakeTelemetrySnapshot {
            evals_total: base.evals_total + 10,
            eval_frames_total: base.eval_frames_total + 10,
            wake_frames_total: base.wake_frames_total,
            eval_total_cpu_us: base.eval_total_cpu_us + 500_000,
            ..base
        };
        let zero_frames = same_wake.interval_since(&base, 900.0);
        assert_eq!(zero_frames.evals_delta, 10);
        assert_eq!(zero_frames.eval_duty_pct, 0.0);
        assert_eq!(zero_frames.eval_total_cpu_pct, 0.0);
        assert!(zero_frames.eval_duty_pct.is_finite() && zero_frames.eval_total_cpu_pct.is_finite());

        // 2. Full counter reset (current counters smaller than prev) saturates cleanly at 0.
        let post_reset = WakeTelemetrySnapshot {
            evals_total: 20,
            eval_frames_total: 100,
            wake_frames_total: 500,
            eval_total_cpu_us: 250_000,
            eval_duty_pct: 20.0,
            eval_total_cpu_pct: 2.5,
            ..WakeTelemetrySnapshot::default()
        };
        let reset_interval = post_reset.interval_since(&base, 900.0);
        assert_eq!(reset_interval.evals_delta, 0);
        assert_eq!(reset_interval.evals_per_min, Some(0.0));
        assert_eq!(reset_interval.eval_duty_pct, 0.0);
        assert_eq!(reset_interval.eval_total_cpu_pct, 0.0);

        // 3. Partial counter drop (only eval_frames/cpu dropped) saturates cleanly without underflow.
        let partial_drop = WakeTelemetrySnapshot {
            evals_total: base.evals_total,
            eval_frames_total: 0,
            wake_frames_total: base.wake_frames_total + 1_000,
            eval_total_cpu_us: 0,
            ..base
        };
        let partial_interval = partial_drop.interval_since(&base, 20.0);
        assert_eq!(partial_interval.eval_duty_pct, 0.0);
        assert_eq!(partial_interval.eval_total_cpu_pct, 0.0);

        // 4. Zero, negative, NaN, and infinite elapsed_secs yield evals_per_min = None safely.
        for bad_elapsed in [0.0f32, -15.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let interval = same_wake.interval_since(&base, bad_elapsed);
            assert_eq!(
                interval.evals_per_min, None,
                "elapsed_secs={bad_elapsed} must yield evals_per_min=None"
            );
            assert!(interval.eval_duty_pct.is_finite());
            assert!(interval.eval_total_cpu_pct.is_finite());
        }
    }

    #[test]
    fn stop_word_media_snr_gate_rejects_low_snr_bleed_and_passes_double_talk() {
        // 2026-12-08 Kitchen incident: -50.4 dBFS pre-AGC vs -50.1 dBFS ambient floor (-0.3 dB SNR).
        assert!(!stop_word_passes_media_snr_gate(true, -50.4, -50.1));
        // Just below the 3.0 dB SNR floor (+2.9 dB SNR).
        assert!(!stop_word_passes_media_snr_gate(true, -47.2, -50.1));
        // Exact 3.0 dB boundary passes cleanly (rescuing genuine "stop" over elevated media floor).
        assert!(stop_word_passes_media_snr_gate(
            true,
            -50.0 + STOP_WORD_MEDIA_MIN_SNR_DB,
            -50.0
        ));
        // Genuine +4.5 dB SNR over elevated -35 dBFS media floor passes cleanly.
        assert!(stop_word_passes_media_snr_gate(true, -30.5, -35.0));
        // Nearby double-talk "stop" (+26.1 dB SNR) passes cleanly.
        assert!(stop_word_passes_media_snr_gate(true, -24.0, -50.1));
        // Quiet-room alarm/timer stop words (media_playing = false) are not gated.
        assert!(stop_word_passes_media_snr_gate(false, -50.4, -50.1));
        // Non-finite telemetry fails closed while external media plays.
        assert!(!stop_word_passes_media_snr_gate(true, f32::NAN, -50.1));
        assert!(!stop_word_passes_media_snr_gate(true, f32::NEG_INFINITY, -50.1));
        assert!(!stop_word_passes_media_snr_gate(true, -24.0, f32::NAN));

        // High-confidence media gate bypass (`score >= cutoff + 0.06`):
        // - Rescues a clear "Stop!" (score=0.91 vs thr=0.84) whose trailing /p/ frame dipped to +1.0 dB SNR.
        assert!(stop_word_passes_media_gate(true, -34.0, -35.0, 0.91, 0.84));
        // - Still rejects low-margin score (+0.02 < +0.06) below 3.0 dB SNR.
        assert!(!stop_word_passes_media_gate(true, -34.0, -35.0, 0.86, 0.84));
        // - Still rejects negative-SNR / quiet -50.4 dBFS bleed even with inflated score.
        assert!(!stop_word_passes_media_gate(true, -50.4, -50.1, 0.96, 0.84));
        // - Still rejects synthetic/debug ultra-low cutoffs (< 0.50).
        assert!(!stop_word_passes_media_gate(true, -34.0, -35.0, 0.25, 0.05));
    }

    #[test]
    fn stop_word_media_gate_room_distance_stop_and_pure_music_negatives() {
        // Live Kitchen 2026-12-10 06:11:46 UTC failure signature:
        // room-distance "stop" during music (score=0.947 > thr=0.920, pre_agc=-57.3, floor=-58.3, snr=+1.0 dB).
        assert!(
            stop_word_passes_media_gate(true, -57.3, -58.3, 0.947, 0.920),
            "room-distance high-confidence stop during music must pass media gate"
        );
        // Exact logged floats from Kitchen incident (snr=+0.930 dB).
        assert!(
            stop_word_passes_media_gate(true, -57.328, -58.258, 0.947, 0.920),
            "exact Kitchen 2026-12-10 stop signature must pass media gate"
        );
        // Far-field room stop at -60 dBFS (+1.2 dB over -61.2 dBFS floor) with clear confidence.
        assert!(stop_word_passes_media_gate(true, -60.0, -61.2, 0.950, 0.920));
        // High media cutoff cap (thr=0.960) where flat +0.06 would exceed 1.0: score=0.980 passes.
        assert!(stop_word_passes_media_gate(true, -56.0, -57.5, 0.980, 0.960));

        // Pure-music negative controls MUST still be rejected:
        // 1. Below-floor music bleed (`pre_agc < floor`).
        assert!(!stop_word_passes_media_gate(true, -58.6, -58.3, 0.970, 0.920));
        // 2. Steady-floor music bleed (`snr_db == 0.0`).
        assert!(!stop_word_passes_media_gate(true, -58.3, -58.3, 0.970, 0.920));
        // 3. Tiny/zero score margin above high threshold (`+0.005`, `+0.000`).
        assert!(!stop_word_passes_media_gate(true, -57.3, -58.3, 0.925, 0.920));
        assert!(!stop_word_passes_media_gate(true, -57.3, -58.3, 0.920, 0.920));
        // 4. Extreme silence (`-80 dBFS`), even with positive relative delta and high score.
        assert!(!stop_word_passes_media_gate(true, -80.0, -82.0, 0.990, 0.920));
        // 5. Non-finite inputs fail closed.
        assert!(!stop_word_passes_media_gate(true, f32::NAN, -58.3, 0.960, 0.920));
        assert!(!stop_word_passes_media_gate(true, -57.3, f32::INFINITY, 0.960, 0.920));
        assert!(!stop_word_passes_media_gate(true, -57.3, -58.3, f32::NAN, 0.920));
        assert!(!stop_word_passes_media_gate(true, -57.3, -58.3, 0.960, f32::NEG_INFINITY));
    }

    #[test]
    fn wake_vad_gate_keeps_neural_dispatch_open_for_speech_over_elevated_media_floor() {
        let speech = load_speech_fixture();
        // Collect continuous active voiced chunks (no mid-phrase pauses) and normalize to
        // -29.8 dBFS (+2.2 dB above a -32.0 dBFS media-elevated floor): previously choked by the
        // 2.5 dB quiet margin; media mode must open WakeVadGate and neural_speech_active!
        let active_samples: Vec<i16> = speech
            .chunks_exact(audio::FRAME_SAMPLES)
            .filter(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .take(25)
            .flatten()
            .copied()
            .collect();
        assert!(
            active_samples.len() >= audio::FRAME_SAMPLES * 10,
            "expected >= 200 ms active speech frames"
        );
        let sq_sum: f64 = active_samples
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum();
        let cur_rms = (sq_sum / active_samples.len().max(1) as f64).sqrt().max(1.0);
        let target_rms = 10.0f64.powf(-29.8 / 20.0) * 32768.0;
        let gain = target_rms / cur_rms;
        let media_speech: Vec<i16> = active_samples
            .iter()
            .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
            .collect();

        let mut gate = WakeVadGate::new();
        let silence = vec![0i16; audio::FRAME_SAMPLES];
        // Burn through 3-frame warmup, then seed an elevated -32.0 dBFS media noise floor.
        for _ in 0..4 {
            let _ = gate.feed_with_media(&silence, true);
        }
        gate.seed_noise_floor_dbfs(-32.0);

        let mut saw_open = false;
        let mut saw_neural = false;
        for chunk in media_speech.chunks_exact(audio::FRAME_SAMPLES) {
            if gate.feed_with_media(chunk, true) {
                saw_open = true;
            }
            if gate.neural_speech_active() {
                saw_neural = true;
                break;
            }
        }
        assert!(
            saw_open && saw_neural,
            "media-mode WakeVadGate must open neural_speech_active for +2.2 dB speech over -32 dBFS floor (open={saw_open}, neural={saw_neural})"
        );

        // Verify bounded 260 ms neural hangover survives a 200 ms AEC3 double-talk dip between
        // words and expires cleanly by 300 ms of silence without self-latching.
        for _ in 0..10 {
            let _ = gate.feed_with_media(&silence, true);
        }
        assert!(
            gate.neural_speech_active(),
            "media-mode neural_speech_active must survive a 200 ms inter-word AEC3 dip (260 ms hangover)"
        );
        for _ in 0..5 {
            let _ = gate.feed_with_media(&silence, true);
        }
        assert!(
            !gate.neural_speech_active(),
            "media-mode neural_speech_active must expire cleanly by 300 ms of silence"
        );
    }

    #[test]
    fn wake_vad_gate_bounds_continuous_45dbfs_media_dialogue_bleed_and_passes_26dbfs_wake() {
        let speech = load_speech_fixture();
        let active_samples: Vec<i16> = speech
            .chunks_exact(audio::FRAME_SAMPLES)
            .filter(|w| audio::Level::of(w).rms_dbfs > -26.0)
            .flatten()
            .copied()
            .collect();
        let scale_to_dbfs = |src: &[i16], target_dbfs: f64| -> Vec<i16> {
            let sq_sum: f64 = src.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let cur_rms = (sq_sum / src.len().max(1) as f64).sqrt().max(1.0);
            let target_rms = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
            let gain = target_rms / cur_rms;
            src.iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        // 10 s of continuous -45 dBFS dialogue bleed over a quiet -55 dBFS office floor.
        let bleed_unit = scale_to_dbfs(&active_samples, -45.0);
        let wake_burst = scale_to_dbfs(&active_samples, -26.0);

        let mut gate = WakeVadGate::new();
        let mut total_frames = 0u64;
        let mut neural_frames = 0u64;
        let mut offset = 0usize;
        for _ in 0..500 {
            if offset + audio::FRAME_SAMPLES > bleed_unit.len() {
                offset = 0;
            }
            let chunk = &bleed_unit[offset..offset + audio::FRAME_SAMPLES];
            offset += audio::FRAME_SAMPLES;
            let _ = gate.feed_with_media(chunk, true);
            total_frames += 1;
            if gate.neural_speech_active() {
                neural_frames += 1;
            }
        }
        let duty_pct = (neural_frames as f64 / total_frames as f64) * 100.0;
        assert!(
            duty_pct < 25.0,
            "continuous -45 dBFS dialogue bleed must stay well below 25% neural eval duty, got {duty_pct:.2}% ({neural_frames}/{total_frames})"
        );

        // Overlaid -26 dBFS wake speech must STILL open neural_speech_active() cleanly.
        let mut woke_neural = false;
        for chunk in wake_burst
            .chunks_exact(audio::FRAME_SAMPLES)
            .take(40)
        {
            let _ = gate.feed_with_media(chunk, true);
            if gate.neural_speech_active() {
                woke_neural = true;
                break;
            }
        }
        assert!(
            woke_neural,
            "-26 dBFS overlaid wake speech must still open neural_speech_active() cleanly during sustained media bleed"
        );
    }

    #[test]
    fn wake_vad_gate_sustained_bleed_margin_does_not_stack_onto_elevated_vad_floor() {
        let speech = load_speech_fixture();
        let active_samples: Vec<i16> = speech
            .chunks_exact(audio::FRAME_SAMPLES)
            .filter(|w| audio::Level::of(w).rms_dbfs > -26.0)
            .flatten()
            .copied()
            .collect();
        let scale_to_dbfs = |src: &[i16], target_dbfs: f64| -> Vec<i16> {
            let sq_sum: f64 = src.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let cur_rms = (sq_sum / src.len().max(1) as f64).sqrt().max(1.0);
            let target_rms = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
            let gain = target_rms / cur_rms;
            src.iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        // 1. Establish sustained low-level media bleed (`media_voiced_ms >= 600 ms`,
        //    `media_bleed_floor_dbfs` near -45 dBFS).
        let quiet_bleed = scale_to_dbfs(&active_samples, -45.0);
        // 2. Seed an elevated -32.0 dBFS media VAD floor while sustained bleed is active, then
        //    feed -29.8 dBFS wake speech (+2.2 dB above VAD floor; BEFORE the fix, stacking +6 dB
        //    onto `vad.noise_floor_dbfs()` demanded -26.0 dBFS and falsely rejected -29.8 dBFS!).
        let moderate_wake = scale_to_dbfs(&active_samples, -29.8);

        let mut gate = WakeVadGate::new();
        let mut offset = 0usize;
        for _ in 0..80 {
            if offset + audio::FRAME_SAMPLES > quiet_bleed.len() {
                offset = 0;
            }
            let _ = gate.feed_with_media(&quiet_bleed[offset..offset + audio::FRAME_SAMPLES], true);
            offset += audio::FRAME_SAMPLES;
        }
        assert!(
            gate.media_voiced_ms >= WAKE_MEDIA_SUSTAINED_BLEED_MS,
            "expected sustained media bleed before noise step, got {} ms",
            gate.media_voiced_ms
        );
        gate.seed_noise_floor_dbfs(-32.0);
        let vad_floor = gate.vad.noise_floor_dbfs();
        assert!(
            vad_floor >= -32.5,
            "expected seeded vad.noise_floor_dbfs() near -32 dBFS, got {vad_floor:.2}"
        );
        let mut opened = false;
        for chunk in moderate_wake.chunks_exact(audio::FRAME_SAMPLES).take(40) {
            let _ = gate.feed_with_media(chunk, true);
            if gate.neural_speech_active() {
                opened = true;
                break;
            }
        }
        assert!(
            opened,
            "sustained bleed +6 dB margin must stay anchored to media_bleed_floor_dbfs, not stack onto elevated vad.noise_floor_dbfs={vad_floor:.2}"
        );
    }

    #[test]
    fn stop_and_snooze_managers_route_taps_and_enforce_media_snr_gate() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct TapSpyGroup {
            kind: wakeword::WakeEngineKind,
            pre_agc: bool,
            seen_first_samples: Arc<Mutex<Vec<i16>>>,
            saw_media_true: Arc<AtomicBool>,
            canceled_refractories: Arc<AtomicUsize>,
            trigger_markers: Vec<i16>,
        }

        impl wakeword::WakeDetectorGroup for TapSpyGroup {
            fn kind(&self) -> wakeword::WakeEngineKind {
                self.kind
            }

            fn prefers_pre_agc(&self) -> bool {
                self.pre_agc
            }

            fn feed(
                &mut self,
                samples: &[i16],
                at_samples: u64,
            ) -> Result<Option<wakeword::WakeDetection>, wakeword::Error> {
                if let Some(&first) = samples.first() {
                    self.seen_first_samples.lock().unwrap().push(first);
                }
                if self
                    .trigger_markers
                    .iter()
                    .any(|&m| !samples.is_empty() && samples.iter().all(|&s| s == m))
                {
                    let end = at_samples + samples.len() as u64;
                    return Ok(Some(wakeword::WakeDetection {
                        id: "stop".into(),
                        phrase: "Stop".into(),
                        engine: self.kind,
                        language_hint: Some("en".into()),
                        score: 0.94,
                        threshold: 0.92,
                        at_samples: end,
                        at: Duration::from_secs_f64(end as f64 / audio::CAPTURE_RATE as f64),
                    }));
                }
                Ok(None)
            }

            fn set_sensitivity(&mut self, _sensitivity: wakeword::WakeSensitivityLevel) {}

            fn set_media_playing(&mut self, playing: bool) {
                if playing {
                    self.saw_media_true.store(true, Ordering::Release);
                }
            }

            fn cancel_last_refractory(&mut self) {
                self.canceled_refractories.fetch_add(1, Ordering::AcqRel);
            }

            fn reset(&mut self) {}

            fn stats(&self) -> wakeword::Stats {
                wakeword::Stats::default()
            }

            fn slot_count(&self) -> usize {
                1
            }
        }

        let stop_mww_seen = Arc::new(Mutex::new(Vec::new()));
        let stop_post_agc_seen = Arc::new(Mutex::new(Vec::new()));
        let stop_media_flag = Arc::new(AtomicBool::new(false));
        let stop_cancels = Arc::new(AtomicUsize::new(0));
        let stop_mgr = wakeword::WakeManager::from_groups(
            vec![
                Box::new(TapSpyGroup {
                    kind: wakeword::WakeEngineKind::MicroWakeWord,
                    pre_agc: true,
                    seen_first_samples: Arc::clone(&stop_mww_seen),
                    saw_media_true: Arc::clone(&stop_media_flag),
                    canceled_refractories: Arc::clone(&stop_cancels),
                    trigger_markers: vec![99, 2067],
                }),
                Box::new(TapSpyGroup {
                    kind: wakeword::WakeEngineKind::External,
                    pre_agc: false,
                    seen_first_samples: Arc::clone(&stop_post_agc_seen),
                    saw_media_true: Arc::new(AtomicBool::new(false)),
                    canceled_refractories: Arc::new(AtomicUsize::new(0)),
                    trigger_markers: Vec::new(),
                }),
            ],
            Vec::new(),
            Duration::from_secs(2),
        );

        let snooze_mww_seen = Arc::new(Mutex::new(Vec::new()));
        let snooze_post_agc_seen = Arc::new(Mutex::new(Vec::new()));
        let snooze_mgr = wakeword::WakeManager::from_groups(
            vec![
                Box::new(TapSpyGroup {
                    kind: wakeword::WakeEngineKind::MicroWakeWord,
                    pre_agc: true,
                    seen_first_samples: Arc::clone(&snooze_mww_seen),
                    saw_media_true: Arc::new(AtomicBool::new(false)),
                    canceled_refractories: Arc::new(AtomicUsize::new(0)),
                    trigger_markers: Vec::new(),
                }),
                Box::new(TapSpyGroup {
                    kind: wakeword::WakeEngineKind::External,
                    pre_agc: false,
                    seen_first_samples: Arc::clone(&snooze_post_agc_seen),
                    saw_media_true: Arc::new(AtomicBool::new(false)),
                    canceled_refractories: Arc::new(AtomicUsize::new(0)),
                    trigger_markers: Vec::new(),
                }),
            ],
            Vec::new(),
            Duration::from_secs(2),
        );

        let post_sentinel = vec![1111i16; audio::FRAME_SAMPLES];
        let post_arc: Arc<[i16]> = post_sentinel.into();
        let post_level = audio::Level::of(&post_arc);

        let noise = synth_pink_noise_pcm(200, 0xBEEF_1208, -50.1);
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let speech_clip = &speech[active_start..(active_start + 4_800).min(speech.len())];

        let mut frames_to_send: Vec<WakeCaptureFrame> = Vec::new();
        let mut expected_pre_firsts: Vec<i16> = Vec::new();
        let mut idx = 0u64;
        let mut push_frame = |pre: &[i16], level_override: Option<audio::Level>| {
            expected_pre_firsts.push(pre[0]);
            let pre_arc: Arc<[i16]> = pre.to_vec().into();
            let pre_level = level_override.unwrap_or_else(|| audio::Level::of(&pre_arc));
            frames_to_send.push(WakeCaptureFrame {
                frame: CaptureFrame {
                    samples: Arc::clone(&post_arc),
                    index: idx,
                    level: post_level,
                },
                pre_agc_samples: pre_arc,
                pre_agc_level: pre_level,
                coherence: 0.8,
                tdoa_samples: 0.0,
                mvdr_suppression_db: 0.0,
                speech_gate: None,
            });
            idx += 1;
        };

        // Phase 1: Ambient -50.1 dBFS floor + voiced speech opening WakeVadGate (650 ms hangover).
        for chunk in noise.chunks_exact(audio::FRAME_SAMPLES) {
            push_frame(chunk, None);
        }
        for chunk in speech_clip.chunks_exact(audio::FRAME_SAMPLES) {
            push_frame(chunk, None);
        }

        // Phase 2: Low-SNR media-bleed trigger (-50.4 dBFS pre-AGC while WakeVadGate is in hangover)
        //          must be rejected by stop_word_passes_media_snr_gate and cancel refractory.
        let low_snr_bleed = vec![99i16; audio::FRAME_SAMPLES];
        push_frame(
            &low_snr_bleed,
            Some(audio::Level {
                rms_dbfs: -50.4,
                peak: 99.0 / 32768.0,
            }),
        );

        // Phase 3: High-SNR nearby double-talk trigger (-24.0 dBFS pre-AGC) immediately after
        //          the rejected bleed must pass SNR gate and emit CoreEvent::StopWord.
        let high_snr_double_talk = vec![2067i16; audio::FRAME_SAMPLES];
        push_frame(
            &high_snr_double_talk,
            Some(audio::Level {
                rms_dbfs: -24.0,
                peak: 2067.0 / 32768.0,
            }),
        );
        let phase3_end_samples = frames_to_send.len() as u64 * audio::FRAME_SAMPLES as u64;

        let (tx, rx) = mpsc::sync_channel(frames_to_send.len() + 2);
        for wf in frames_to_send {
            tx.send(wf).unwrap();
        }
        drop(tx);

        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        mic.set_stop_listening(true);
        mic.set_snooze_listening(true);
        mic.set_external_media_playing(true);

        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_wake(
            rx,
            None,
            Some(stop_mgr),
            Some(snooze_mgr),
            Duration::from_secs(2),
            mic,
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();

        let events: Vec<CoreEvent> = core_rx.try_iter().collect();
        let stop_hits: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                CoreEvent::StopWord(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(
            stop_hits.len(),
            1,
            "only the high-SNR double-talk stop hit may fire (low-SNR media bleed must be rejected): {stop_hits:?}"
        );
        assert_eq!(
            stop_hits[0].at_samples, phase3_end_samples,
            "emitted StopWord must come from high-SNR Phase 3, not low-SNR Phase 2"
        );
        assert!(
            stop_media_flag.load(Ordering::Acquire),
            "stop_manager must receive set_media_playing(true)"
        );
        assert_eq!(
            stop_cancels.load(Ordering::Acquire),
            1,
            "SNR-rejected Phase 2 stop hit must roll back refractory so Phase 3 is not deafened"
        );

        // Verify tap routing: pre_agc group receives pre_agc_samples; post_agc group receives frame.samples.
        assert_eq!(*stop_mww_seen.lock().unwrap(), expected_pre_firsts);
        assert_eq!(
            *stop_post_agc_seen.lock().unwrap(),
            vec![1111i16; expected_pre_firsts.len()]
        );
        // snooze_manager ran on every frame prior to Phase 3 (when stop_fired suppressed snooze).
        let snooze_frames = expected_pre_firsts.len() - 1;
        assert_eq!(
            *snooze_mww_seen.lock().unwrap(),
            expected_pre_firsts[..snooze_frames]
        );
        assert_eq!(
            *snooze_post_agc_seen.lock().unwrap(),
            vec![1111i16; snooze_frames]
        );
    }

    #[test]
    fn media_barge_in_guard_seeds_kitchen_floor_enforces_650ms_grace_and_freezes_playback_floor() {
        let mut guard = MediaBargeInGuard {
            vad: crate::room_vad::RoomVad::without_runtime(audio::VadConfig::for_media_barge_in()),
            armed_epoch: 0,
            elapsed_ms: 0,
            fired: false,
            seeded_ambient_floor_dbfs: -55.0,
            pre_agc_speech_ms: 0,
            pre_agc_gap_ms: 0,
            preroll: VecDeque::with_capacity(MEDIA_BARGE_IN_PREROLL_FRAMES + 1),
        };
        let silence = CaptureFrame {
            level: audio::Level::of(&[0i16; audio::FRAME_SAMPLES]),
            samples: vec![0i16; audio::FRAME_SAMPLES].into(),
            index: 0,
        };

        // First 32 frames (640 ms <= 650 ms grace) stay blocked; arming immediately seeds -34 dBFS.
        for i in 0..32u64 {
            let mut f = silence.clone();
            f.index = i;
            assert!(guard.feed(1, &f, f.level.rms_dbfs, -34.0).is_none());
            assert!(guard.preroll.is_empty(), "preroll must not accumulate during 650 ms grace");
        }
        assert!(
            (guard.vad.noise_floor_dbfs() - -34.0).abs() < 0.01,
            "MediaBargeInGuard must seed live ambient floor (-34 dBFS) on arming, got {}",
            guard.vad.noise_floor_dbfs()
        );
        assert_eq!(MEDIA_BARGE_IN_GRACE_MS, 650);

        // Post-grace silence frames route through `feed_media_barge_in` (playback mode) so AEC3
        // squelch never pulls the seeded kitchen floor downward.
        for i in 32..60u64 {
            let mut f = silence.clone();
            f.index = i;
            assert!(guard.feed(1, &f, f.level.rms_dbfs, -55.0).is_none());
        }
        assert!(
            (guard.vad.noise_floor_dbfs() - -34.0).abs() < 0.01,
            "post-grace AEC3 silence must not drag seeded -34 dBFS kitchen floor downward, got {}",
            guard.vad.noise_floor_dbfs()
        );

        // A bumped epoch (back-to-back Sound Pack) immediately re-arms with a fresh 650 ms grace
        // and seeds the new live ambient floor without requiring an intermediate disarm frame.
        let mut f = silence.clone();
        f.index = 60;
        assert!(guard.feed(2, &f, f.level.rms_dbfs, -48.0).is_none());
        assert_eq!(guard.armed_epoch, 2);
        assert_eq!(guard.elapsed_ms, 20);
        assert!(guard.preroll.is_empty());
        assert!(
            (guard.vad.noise_floor_dbfs() - -48.0).abs() < 0.01,
            "bumped epoch must re-seed fresh ambient floor (-48 dBFS), got {}",
            guard.vad.noise_floor_dbfs()
        );

        // End-to-end WakeVadGate playback-freeze lifecycle:
        // noisy -34 dBFS idle -> Stream/TTS AEC3 squelch (freeze_floor_down=true) -> Sound Pack #1
        // epoch 1 -> Sound Pack #1 squelch -> Sound Pack #2 epoch 2 preserves >= -36 dBFS,
        // and returning to quiet idle Wake (freeze_floor_down=false) drops back to <= -52 dBFS.
        let mut wake_vad = WakeVadGate::new();
        let mut s: u64 = 0x2026_1219_aabb_ccdd;
        let mut next_kitchen_pcm = || -> Vec<i16> {
            (0..audio::FRAME_SAMPLES)
                .map(|_| {
                    s ^= s >> 12;
                    s ^= s << 25;
                    s ^= s >> 27;
                    let u = ((s.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32
                        / (1u64 << 24) as f32)
                        * 2.0
                        - 1.0;
                    (u * 1135.0).round() as i16
                })
                .collect()
        };
        for _ in 0..80 {
            let pcm = next_kitchen_pcm();
            let _ = wake_vad.feed_with_playback(&pcm, false, false);
        }
        assert!(wake_vad.is_warmed_up());
        let idle_kitchen_floor = wake_vad.noise_floor_dbfs();
        assert!(
            idle_kitchen_floor >= -36.0 && idle_kitchen_floor <= -31.0,
            "expected idle kitchen floor near -34 dBFS, got {idle_kitchen_floor:.2}"
        );
        // Simulate MicMode::Stream TTS intro AEC3 squelch (40 frames = 800 ms of digital silence).
        for _ in 0..40 {
            let _ = wake_vad.feed_with_playback(&silence.samples, false, true);
        }
        assert!(
            (wake_vad.noise_floor_dbfs() - idle_kitchen_floor).abs() < 0.05,
            "freeze_floor_down=true during Stream/TTS must hold kitchen floor ({idle_kitchen_floor:.2}), got {:.2}",
            wake_vad.noise_floor_dbfs()
        );
        // Arm Sound Pack #1 (epoch 3) and Sound Pack #2 (epoch 4) across AEC3 squelch.
        assert!(guard.feed(3, &silence, silence.level.rms_dbfs, wake_vad.noise_floor_dbfs()).is_none());
        assert!((guard.vad.noise_floor_dbfs() - idle_kitchen_floor).abs() < 0.05);
        for _ in 0..40 {
            let _ = wake_vad.feed_with_playback(&silence.samples, false, true);
        }
        assert!(guard.feed(4, &silence, silence.level.rms_dbfs, wake_vad.noise_floor_dbfs()).is_none());
        assert!(
            (guard.vad.noise_floor_dbfs() - idle_kitchen_floor).abs() < 0.05,
            "back-to-back Sound Pack epoch 4 must keep frozen kitchen floor, got {:.2}",
            guard.vad.noise_floor_dbfs()
        );
        // Returning to quiet idle MicMode::Wake (freeze_floor_down=false) adapts back down cleanly.
        for _ in 0..80 {
            let _ = wake_vad.feed_with_playback(&silence.samples, false, false);
        }
        assert!(
            wake_vad.noise_floor_dbfs() <= -52.0,
            "returning to quiet idle Wake must adapt floor back down, got {:.2}",
            wake_vad.noise_floor_dbfs()
        );
    }

    #[test]
    fn media_barge_in_guard_rejects_agc_boosted_low_pre_agc_residual_and_passes_real_near_speech() {
        let speech = load_speech_fixture();
        let active_start = speech
            .windows(audio::FRAME_SAMPLES)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let speech_frames: Vec<CaptureFrame> = speech[active_start..]
            .chunks_exact(audio::FRAME_SAMPLES)
            .take(50) // 1.0 s of active speech
            .enumerate()
            .map(|(i, c)| CaptureFrame {
                samples: c.to_vec().into(),
                index: i as u64,
                level: audio::Level::of(c),
            })
            .collect();
        let silence = CaptureFrame {
            level: audio::Level::of(&[0i16; audio::FRAME_SAMPLES]),
            samples: vec![0i16; audio::FRAME_SAMPLES].into(),
            index: 0,
        };

        // 1. Live field regression: -44.1 dBFS pre-AGC residual in a -34.5 dBFS room
        //    (or -41.1 dBFS in a -43.7 dBFS room), even when AGC2 lifts post-AGC `frame.samples`
        //    into clear -18 dBFS speech, must NEVER cut a Sound Pack mid-play.
        for (epoch, pre_agc, floor) in [
            (10u64, -44.1f32, -34.5f32),
            (11u64, -41.1f32, -43.7f32),
            (12u64, -47.6f32, -60.3f32),
        ] {
            let mut guard = MediaBargeInGuard::new();
            for i in 0..34u64 {
                let mut f = silence.clone();
                f.index = i;
                assert!(guard.feed(epoch, &f, -60.0, floor).is_none());
            }
            for f in &speech_frames {
                assert!(
                    guard.feed(epoch, f, pre_agc, floor).is_none(),
                    "low pre-AGC residual ({pre_agc} dBFS vs floor {floor} dBFS) must never trigger MediaBargeInGuard"
                );
            }
        }

        // 2. Real deliberate near-field speech (-22 dBFS pre-AGC in a -34.5 dBFS room = +12.5 dB
        //    SNR, above both floor+8dB and -38dBFS) MUST still interrupt cleanly past grace.
        let mut guard = MediaBargeInGuard::new();
        for i in 0..34u64 {
            let mut f = silence.clone();
            f.index = i;
            assert!(guard.feed(20, &f, -34.5, -34.5).is_none());
        }
        let mut fired_dur = None;
        for f in &speech_frames {
            if let Some((_, dur_ms, _)) = guard.feed(20, f, -22.0, -34.5) {
                fired_dur = Some(dur_ms);
                break;
            }
        }
        let dur_ms = fired_dur.expect("real near-field speech (-22 dBFS pre-AGC) must trigger MediaBargeInGuard");
        assert!(
            dur_ms >= 224,
            "media barge-in must require >= 7/8 Silero support windows (>= 224 ms) plus sustained pre-AGC speech, got {dur_ms} ms"
        );
    }

    #[test]
    fn wake_vad_gate_admits_foreground_speech_over_36dbfs_music_bleed_with_160ms_dip() {
        let speech = load_speech_fixture();
        // Use the longest contiguous voiced run (`> -26 dBFS`, >= 340 ms) so each syllable has
        // zero splice artifacts, normalizing each 20 ms frame to an exact target RMS.
        let all_frames: Vec<&[i16]> = speech.chunks_exact(audio::FRAME_SAMPLES).collect();
        let (mut best_start, mut best_len) = (0usize, 0usize);
        let (mut cur_start, mut cur_len) = (0usize, 0usize);
        for (idx, w) in all_frames.iter().enumerate() {
            if audio::Level::of(w).rms_dbfs > -26.0 {
                if cur_len == 0 {
                    cur_start = idx;
                }
                cur_len += 1;
                if cur_len > best_len {
                    best_start = cur_start;
                    best_len = cur_len;
                }
            } else {
                cur_len = 0;
            }
        }
        assert!(
            best_len >= 15,
            "expected >= 300 ms contiguous voiced run in speech fixture, got {} ms",
            best_len * 20
        );
        let active_frames = &all_frames[best_start..best_start + best_len];
        let scale_frame = |frame: &[i16], target_dbfs: f64| -> Vec<i16> {
            let sq_sum: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let cur_rms = (sq_sum / frame.len().max(1) as f64).sqrt().max(1.0);
            let target_rms = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
            let gain = target_rms / cur_rms;
            frame
                .iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        let mut gate = WakeVadGate::new();
        // 1. 1.6 s (80 frames) of steady -36.5 dBFS voiced music bleed establishes sustained bleed
        //    (`media_voiced_ms >= 600 ms`, `media_bleed_floor_dbfs` near -36.5 dBFS).
        for i in 0..80 {
            let chunk = scale_frame(active_frames[i % active_frames.len()], -36.5);
            let _ = gate.feed_with_media(&chunk, true);
        }
        assert!(
            gate.media_voiced_ms >= WAKE_MEDIA_SUSTAINED_BLEED_MS,
            "expected sustained media bleed >= {} ms, got {} ms",
            WAKE_MEDIA_SUSTAINED_BLEED_MS,
            gate.media_voiced_ms
        );

        // 2. Next 2.0 s (100 frames) of pure steady -36.5 dBFS music bleed WITHOUT any foreground
        //    speech jump must stay suppressed (0 neural-active frames after warmup/hangover).
        let mut steady_neural_frames = 0usize;
        for i in 0..100 {
            let chunk = scale_frame(active_frames[(80 + i) % active_frames.len()], -36.5);
            let _ = gate.feed_with_media(&chunk, true);
            if gate.neural_speech_active() {
                steady_neural_frames += 1;
            }
        }
        assert_eq!(
            steady_neural_frames, 0,
            "steady -36.5 dBFS music bleed without foreground jump must keep neural dispatch closed"
        );

        // 3. Foreground "Hey" (260 ms = 13 contiguous frames at -32.0 dBFS, +4.5 dB over -36.5 dBFS
        //    bleed — previously choked by the old +6.0 dB threshold) opens neural dispatch!
        let mut hey_neural = 0usize;
        for frame in &active_frames[..13] {
            let chunk = scale_frame(frame, -32.0);
            let _ = gate.feed_with_media(&chunk, true);
            if gate.neural_speech_active() {
                hey_neural += 1;
            }
        }
        assert!(
            hey_neural >= 8,
            "foreground 'Hey' (+4.5 dB over -36.5 dBFS bleed) must open neural dispatch cleanly, got {hey_neural}/13"
        );

        // 4. 160 ms AEC3 inter-syllable dip (8 frames back at -36.5 dBFS bleed) stays open!
        let mut dip_open = 0usize;
        for i in 0..8 {
            let chunk = scale_frame(active_frames[i % active_frames.len()], -36.5);
            let _ = gate.feed_with_media(&chunk, true);
            if gate.neural_speech_active() {
                dip_open += 1;
            }
        }
        assert_eq!(
            dip_open, 8,
            "160 ms AEC3 inter-syllable dip must keep neural_speech_active open across all 8 frames"
        );

        // 5. Softer foreground "Quack" (300 ms = 15 contiguous frames at -34.2 dBFS, +2.3 dB over
        //    bleed) stays admitted via bounded post-onset hangover refresh.
        let mut quack_open = 0usize;
        for frame in &active_frames[..15] {
            let chunk = scale_frame(frame, -34.2);
            let _ = gate.feed_with_media(&chunk, true);
            if gate.neural_speech_active() {
                quack_open += 1;
            }
        }
        assert!(
            quack_open >= 12,
            "foreground 'Quack' (+2.3 dB over bleed after 160 ms dip) must remain admitted via bounded refresh, got {quack_open}/15"
        );

        // 6. Returning to pure -36.5 dBFS bleed expires neural_speech_active cleanly (no self-latch).
        for i in 0..20 {
            let chunk = scale_frame(active_frames[i % active_frames.len()], -36.5);
            let _ = gate.feed_with_media(&chunk, true);
        }
        assert!(
            !gate.neural_speech_active(),
            "returning to pure -36.5 dBFS bleed must close neural_speech_active without self-latching"
        );

        // 7. Low-bleed MWW bypass calibration: when residual bleed is < -38 dBFS, relax (+0.08, -48)
        //    to (+0.06, -50) while keeping loud bleed (>= -38 dBFS) at strict (+0.08, -48).
        assert!(high_confidence_mww_bypass_for_media_bleed(
            0.87, 0.80, -49.0, true, -44.0
        ));
        assert!(!high_confidence_mww_bypass_for_media_bleed(
            0.87, 0.80, -49.0, true, -34.0
        ));
        assert!(!high_confidence_mww_bypass_for_media_bleed(
            0.85, 0.80, -49.0, true, -44.0
        ));
    }

    #[test]
    fn wake_vad_gate_loud_25dbfs_vocal_media_never_relaxes_low_bleed_thresholds() {
        let speech = load_speech_fixture();
        let active_frames: Vec<&[i16]> = speech
            .chunks_exact(audio::FRAME_SAMPLES)
            .filter(|w| audio::Level::of(w).rms_dbfs > -26.0)
            .take(20)
            .collect();
        assert!(active_frames.len() >= 15);
        let scale_frame = |frame: &[i16], target_dbfs: f64| -> Vec<i16> {
            let sq_sum: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let cur_rms = (sq_sum / frame.len().max(1) as f64).sqrt().max(1.0);
            let target_rms = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
            let gain = target_rms / cur_rms;
            frame
                .iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        let mut gate = WakeVadGate::new();
        // Before 1 s of measured playback, low-bleed relaxation stays locked out even on quiet media.
        for i in 0..20 {
            let quiet = scale_frame(active_frames[i % active_frames.len()], -45.0);
            let _ = gate.feed_with_media(&quiet, true);
        }
        assert!(
            gate.effective_media_bleed_dbfs() >= -36.0,
            "initial <1 s of media playback must never relax wake thresholds, got {:.1}",
            gate.effective_media_bleed_dbfs()
        );

        // Loud -25 dBFS vocal music with brief 120 ms quiet gaps must never be classified as
        // low bleed (< -38 dBFS) even though the > -36 dBFS onset tracker cap ignores those frames.
        for cycle in 0..5 {
            for i in 0..15 {
                let loud = scale_frame(active_frames[(cycle * 15 + i) % active_frames.len()], -25.0);
                let _ = gate.feed_with_media(&loud, true);
            }
            for i in 0..6 {
                let pause = scale_frame(active_frames[i % active_frames.len()], -55.0);
                let _ = gate.feed_with_media(&pause, true);
            }
            assert!(
                gate.effective_media_bleed_dbfs() > -36.0,
                "loud -25 dBFS vocal media must keep effective_media_bleed_dbfs > -36 dBFS, got {:.1}",
                gate.effective_media_bleed_dbfs()
            );
        }

        // In contrast, genuinely low -45 dBFS steady residual bleed past 1 s DOES relax (< -38 dBFS).
        let mut quiet_gate = WakeVadGate::new();
        for i in 0..80 {
            let quiet = scale_frame(active_frames[i % active_frames.len()], -45.0);
            let _ = quiet_gate.feed_with_media(&quiet, true);
        }
        assert!(
            quiet_gate.effective_media_bleed_dbfs() < -38.0,
            "steady -45 dBFS residual bleed after 1.6 s should allow low-bleed relaxation, got {:.1}",
            quiet_gate.effective_media_bleed_dbfs()
        );
    }

    #[test]
    fn spawn_manager_wake_reports_pre_agc_rms_not_post_agc_boost() {
        let alfred_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/wakeword/fixtures/okay_alfred/okay_alfred.json");
        let spec = wakeword::WakeSlotSpec {
            meta: wakeword::inspect_mww_manifest(&alfred_manifest, true).unwrap(),
            detector_cfg: wakeword::DetectorConfig::default(),
            sensitivity: wakeword::WakeSensitivityLevel::Normal,
        };
        let mgr = wakeword::WakeManager::from_slots(&[spec], Duration::from_secs(2)).unwrap();
        let speech = load_speech_fixture();
        let mut quiet = synth_pink_noise_pcm(800, 0x0A1F_2026, -54.0);
        quiet.extend_from_slice(&speech);
        // Scale pre-AGC clip down by 14 dB so post-AGC `frame.level` and `pre_agc_level`
        // diverge realistically as they do when WebRTC AGC boosts a distant display.
        let scale_db = |chunk: &[i16], db: f64| -> Vec<i16> {
            let gain = 10.0f64.powf(db / 20.0);
            chunk
                .iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };
        let mut pre_agc_peak = -120.0f32;
        let mut post_agc_peak = -120.0f32;

        let (tx, rx) = mpsc::sync_channel::<WakeCaptureFrame>(quiet.len() / audio::FRAME_SAMPLES + 4);
        for (idx, chunk) in quiet.chunks_exact(audio::FRAME_SAMPLES).enumerate() {
            let post_arc: Arc<[i16]> = chunk.to_vec().into();
            let post_level = audio::Level::of(chunk);
            let pre_samples = scale_db(chunk, -14.0);
            let pre_level = audio::Level::of(&pre_samples);
            let pre_arc: Arc<[i16]> = pre_samples.into();
            pre_agc_peak = pre_agc_peak.max(pre_level.rms_dbfs);
            post_agc_peak = post_agc_peak.max(post_level.rms_dbfs);
            tx.send(WakeCaptureFrame {
                frame: CaptureFrame {
                    samples: post_arc,
                    index: idx as u64,
                    level: post_level,
                },
                pre_agc_samples: pre_arc,
                pre_agc_level: pre_level,
                coherence: 0.75,
                tdoa_samples: 0.0,
                mvdr_suppression_db: 0.0,
                speech_gate: None,
            })
            .unwrap();
        }
        drop(tx);
        let mic = Arc::new(MicControl::default());
        mic.set(MicMode::Wake);
        let (core_tx, core_rx) = mpsc::channel();
        spawn_manager_wake(
            rx,
            Some(mgr),
            None,
            None,
            Duration::from_secs(2),
            Arc::clone(&mic),
            core_tx,
            None,
            Arc::new(Mutex::new(None)),
        )
        .unwrap()
        .join()
        .unwrap();
        assert!(
            core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackWakeDetected(_))),
            "expected wake detection on fixture"
        );
        let reported = mic
            .take_last_wake_utterance_rms_dbfs()
            .expect("wake thread must publish pre-AGC utterance peak RMS");
        assert!(
            post_agc_peak - pre_agc_peak >= 12.0,
            "fixture must separate post-AGC ({post_agc_peak:.1}) and pre-AGC ({pre_agc_peak:.1}) levels"
        );
        assert!(
            reported <= pre_agc_peak + 1.0 && post_agc_peak - reported >= 10.0,
            "election RMS must reflect pre-AGC level (~{pre_agc_peak:.1} dBFS), not post-AGC boost ({post_agc_peak:.1} dBFS); got {reported:.1}"
        );
    }
}
