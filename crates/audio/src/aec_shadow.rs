// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Hardware-agnostic linear PBFDAF shadow filter for WebRTC AEC3 double-talk rescue.
//!
//! WebRTC APM 2.1 (`EchoCanceller::Full`) does not expose `EchoCanceller3Config` or
//! `export_linear_aec_output`. Under realistic compact-speaker nonlinear distortion and room
//! reverberation, its internal nonlinear residual-echo suppressor (`SuppressionGain`) clamps
//! echo-only frames to `-52..-58 dBFS` and then takes `60..140 ms` to ramp open on near-end
//! double-talk onsets, slamming shut again by `-20..-35 dB` on brief inter-syllable dips.
//!
//! This pure-Rust, zero-allocation shadow filter runs a delay-aligned 12-partition
//! overlap-save NLMS filter (`NFFT = 256`, `HOP = 128` = `8.0 ms` at 16 kHz, `96 ms` span)
//! alongside WebRTC AEC3:
//! - During echo-only playback (including nonlinear distortion, `RT60 <= 500 ms` tails,
//!   stationary kitchen noise, and sudden `+20 dB` far-end jumps), rescue gain stays `0.0` so
//!   output remains 100% WebRTC AEC3 (`0` self-echo, full ERLE).
//! - The instant uncorrelated near-end double-talk enters while WebRTC AEC3 is suppressing it,
//!   the linear residual `e_lin` (delayed by WebRTC AEC3's exact `128`-sample capture group delay
//!   for sample-exact, zero-added-latency phase coherence) is smoothly crossfaded in.

use crate::spatial::{MicArrayHealth, Radix2Fft};
use crate::stats::AecShadowStats;

/// Shadow PBFDAF FFT length (16 ms @ 16 kHz).
const NFFT: usize = 256;
/// Shadow PBFDAF hop size (8 ms @ 16 kHz), matching WebRTC AEC3's exact 128-sample capture delay.
const HOP: usize = NFFT / 2;
/// Real-input half-spectrum bins (`NFFT / 2 + 1`).
const NBINS: usize = NFFT / 2 + 1;
/// Number of 8 ms frequency-domain partitions (`96 ms` direct + early-reflection span).
const NPART: usize = 12;
/// Maximum supported acoustic + buffer delay (`256 ms` @ 16 kHz).
const MAX_DELAY_SAMPLES: usize = 4096;
/// Far-end coherence FFT length (`2048 >= COH_FAR_LEN + NFFT - 1` for zero-aliasing linear cross-correlation).
const COH_NFFT: usize = 2048;
/// Far-end slice length spanned by the coherence veto (`12 * 128 + 256 = 1792` samples = `112 ms`).
const COH_FAR_LEN: usize = NPART * HOP + NFFT;
/// Far-end sample history ring covering `MAX_DELAY_SAMPLES + COH_FAR_LEN`.
const FAR_RING_LEN: usize = MAX_DELAY_SAMPLES + COH_FAR_LEN;
/// Decimation factor for hardware-agnostic coarse delay tracking (`16 kHz / 8 = 2 kHz`, `0.5 ms` lag step).
const COARSE_DECIM: usize = 8;
/// Coarse 2 kHz history length (`640` samples = `320 ms`, covering up to `240 ms` lag shifts).
const COARSE_RING_LEN: usize = 640;
/// Coarse 2 kHz correlation window (`160` samples = `80 ms`).
const COARSE_CORR_WIN: usize = 160;
/// Maximum coarse lag scanned (`480` samples @ 2 kHz = `240 ms`).
const COARSE_MAX_LAG: usize = COARSE_RING_LEN - COARSE_CORR_WIN;
/// Number of ready aligned 128-sample blocks in the internal ring (max occupancy is 3).
const READY_RING_SLOTS: usize = 4;
/// Rolling minimum-statistics window length (`32 * 8 ms = 256 ms`) for stationary room noise.
const NOISE_MIN_WINDOW: usize = 32;
/// Consecutive silent far-end blocks (`40 * 8 ms = 320 ms`) that force fresh echo-cancellation
/// verification before double-talk rescue may re-arm on playback restart.
const SILENT_REVERIFY_BLOCKS: u32 = 40;
/// Signed high-pass correlation threshold `s_corr_hp = <e', y'> / (||e'|| ||y'||)` flagging
/// delay/phase echo-path mismatch (`+1/+10/+96 ms` delay steps, polarity inversion): independent
/// double-talk is broadband-orthogonal (`E[s_corr_hp] = 0`, std `~0.11`) while delay steps push
/// `s_corr_hp` strongly negative (`~ -0.55..-0.80`) with `e_hp_e > m_hp_e`.
const PATH_DELAY_MISMATCH_CORR_THRESH: f32 = -0.40;
/// Signed high-pass correlation threshold flagging gain-step / speaker-clipping echo-path jumps
/// (`m' = g * y'`, pushing `s_corr_hp` strongly positive `~ +0.65..+0.99`).
const PATH_GAIN_MISMATCH_CORR_THRESH: f32 = 0.52;
/// Consecutive path-mismatch blocks required to revoke convergence and trigger re-acquisition.
const PATH_MISMATCH_REVOKE_STREAK: u32 = 3;
/// Normalized first-differenced cross-correlation veto between the latest 256-sample linear
/// residual `e_lin` and far-end history across the full 12-partition filter span: blocks rescue
/// whenever playback enters an unlearned frequency band (e.g. chime/bass -> TTS) or undergoes
/// a combined delay+gain step where `e_lin` remains coherent with the far end.
const RESCUE_FAR_COH_VETO_THRESH: f32 = 0.35;
/// Strong far-end residual coherence flagging unmistakable unmodeled echo so NLMS unfreezes
/// adaptation into the new band/delay and revokes convergence after `PATH_MISMATCH_REVOKE_STREAK`.
const PATH_FAR_COH_MISMATCH_THRESH: f32 = 0.55;

/// Minimum physical nonlinear-THD / early-mismatch echo ratio floor (`c_echo >= 0.25`) so quiet
/// playback cannot lower the threshold before a sudden `+20 dB` jump into speaker saturation.
const MIN_C_ECHO: f32 = 0.25;
/// Minimum late-reverb tail residual ratio (`c_tail >= 0.18`).
const MIN_C_TAIL: f32 = 0.18;
/// Exponential decay per 8 ms block for late reverb envelope (`0.86^62.5 ~ -41 dB` at 500 ms).
const REVERB_TAIL_DECAY: f32 = 0.86;
/// Minimum converged active echo blocks (`20 * 8 ms = 160 ms` with `lin_erle >= 2.0`) before
/// double-talk rescue arms, ensuring unconverged filters never rescue raw echo on burst starts.
const MIN_CONVERGED_BLOCKS: u32 = 20;
/// Excess linear residual ratio (`e_lin_e / expected_res`) required to engage double-talk rescue.
const RESCUE_DT_RATIO_THRESH: f32 = 3.0;
/// Minimum fraction of raw mic energy remaining after linear echo subtraction (`e_lin_e / mic_e`)
/// to confirm uncorrelated near-end energy rather than linear echo.
const RESCUE_UNCORR_FRAC: f32 = 0.45;
/// Minimum suppression ratio (`e_lin_e / aec_e`) confirming WebRTC AEC3 is actively attenuating
/// the near-end signal (`> +3.4 dB`).
const RESCUE_SUPPRESSION_RATIO: f32 = 2.2;
/// Minimum linear residual power (`~ -44 dBFS`) so quiet room hiss never triggers rescue.
const RESCUE_MIN_E_LIN_POWER: f32 = 4.0e-5;
/// Per-sample smoothing rate on rescue attack (`~4 ms` time constant at 16 kHz).
const RESCUE_ATTACK_ALPHA: f32 = 0.0155;
/// Per-sample smoothing rate on rescue release (`~18 ms` time constant at 16 kHz).
const RESCUE_RELEASE_ALPHA: f32 = 0.0035;

fn to_i16(sample: f32) -> i16 {
    (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

#[derive(Clone, Copy)]
struct ReadyBlock {
    e_lin: [f32; HOP],
    /// `e_lin` with a measured dose of the echo estimate, for the wake model.
    tap: [f32; HOP],
    e_lin_e: f32,
    mic_e: f32,
    y_echo_e: f32,
    far_win_max: f32,
    tail_excess: f32,
    dt_ratio: f32,
    path_mismatch: bool,
    eligible: bool,
    aec_acc_sq: f32,
    pos: usize,
    is_real: bool,
}

impl Default for ReadyBlock {
    fn default() -> Self {
        Self {
            e_lin: [0.0; HOP],
            tap: [0.0; HOP],
            e_lin_e: 0.0,
            mic_e: 0.0,
            y_echo_e: 0.0,
            far_win_max: 0.0,
            tail_excess: 0.0,
            dt_ratio: 0.0,
            path_mismatch: false,
            eligible: false,
            aec_acc_sq: 0.0,
            pos: 0,
            is_real: false,
        }
    }
}

/// Hardware-agnostic linear PBFDAF double-talk shadow filter paired with one [`crate::Aec3`].
pub(crate) struct AecDoubleTalkShadow {
    fft: Radix2Fft<NFFT>,
    fft_buf: [(f32, f32); NFFT],
    // Zero-alloc FFT scratch for far-end residual coherence veto (runs only on rescue candidates).
    coh_fft: Radix2Fft<COH_NFFT>,
    coh_far: Box<[(f32, f32); COH_NFFT]>,
    coh_err: Box<[(f32, f32); COH_NFFT]>,
    coh_prefix: Box<[f64; COH_FAR_LEN]>,
    prev_e_lin: [f32; HOP],
    // Input sample accumulators for 128-sample blocks.
    in_far: [f32; HOP],
    in_mic: [f32; HOP],
    in_pos: usize,
    // Far-end time-domain ring (oldest at 0, newest at len - 1).
    far_ring: Box<[f32; FAR_RING_LEN]>,
    base_delay: usize,
    last_hint_ms: Option<u16>,
    delay_locked: bool,
    low_erle_blocks: u32,
    // Coarse 2 kHz delay-estimator history rings.
    far_2k: Box<[f32; COARSE_RING_LEN]>,
    mic_2k: Box<[f32; COARSE_RING_LEN]>,
    coarse_filled: usize,
    // Partitioned frequency-domain adaptive filter state.
    x_part: Box<[[(f32, f32); NBINS]; NPART]>,
    w_part: Box<[[(f32, f32); NBINS]; NPART]>,
    psd: [f32; NBINS],
    far_e_hist: [f32; NPART],
    // Physical residual bounds (non-latching).
    y_echo_env: f32,
    y_tail_e: f32,
    c_echo: f32,
    c_tail: f32,
    erl_est: f32,
    noise_e: f32,
    noise_min_buf: [f32; NOISE_MIN_WINDOW],
    noise_min_pos: usize,
    noise_blocks_seen: u64,
    running_erle: f32,
    converged_blocks: u32,
    path_mismatch_streak: u32,
    silent_blocks: u32,
    block_idx: u64,
    // Phase-aligned ready queue (initialized with 1 zero block matching WebRTC's 128-sample delay).
    ready: [ReadyBlock; READY_RING_SLOTS],
    ready_head: usize,
    ready_count: usize,
    // Per-sample crossfade state & zero-alloc RT counters (logged off-RT by Stats consumers).
    rescue_gain: f32,
    rescue_blocks: u64,
    path_resets: u64,
    /// Capture with the far end subtracted and nothing suppressed, sample-aligned with
    /// `aec_out_10ms`. Collected since the owner last cleared it, normally one 20 ms frame.
    pub(crate) linear: Vec<i16>,
    /// The far end of the same frames.
    pub(crate) playback: Vec<i16>,
    tap_dose: f32,
}

impl AecDoubleTalkShadow {
    pub(crate) fn new() -> Self {
        let mut this = Self {
            fft: Radix2Fft::new(),
            fft_buf: [(0.0, 0.0); NFFT],
            coh_fft: Radix2Fft::new(),
            coh_far: Box::new([(0.0, 0.0); COH_NFFT]),
            coh_err: Box::new([(0.0, 0.0); COH_NFFT]),
            coh_prefix: Box::new([0.0; COH_FAR_LEN]),
            prev_e_lin: [0.0; HOP],
            in_far: [0.0; HOP],
            in_mic: [0.0; HOP],
            in_pos: 0,
            far_ring: Box::new([0.0; FAR_RING_LEN]),
            base_delay: 0,
            last_hint_ms: None,
            delay_locked: false,
            low_erle_blocks: 0,
            far_2k: Box::new([0.0; COARSE_RING_LEN]),
            mic_2k: Box::new([0.0; COARSE_RING_LEN]),
            coarse_filled: 0,
            x_part: Box::new([[(0.0, 0.0); NBINS]; NPART]),
            w_part: Box::new([[(0.0, 0.0); NBINS]; NPART]),
            psd: [1.0e-4; NBINS],
            far_e_hist: [0.0; NPART],
            y_echo_env: 0.0,
            y_tail_e: 0.0,
            c_echo: 0.30,
            c_tail: 0.22,
            erl_est: 0.12,
            noise_e: 1.0e-6,
            noise_min_buf: [1.0e-4; NOISE_MIN_WINDOW],
            noise_min_pos: 0,
            noise_blocks_seen: 0,
            running_erle: 1.0,
            converged_blocks: 0,
            path_mismatch_streak: 0,
            silent_blocks: 0,
            block_idx: 0,
            ready: [ReadyBlock::default(); READY_RING_SLOTS],
            ready_head: 0,
            ready_count: 0,
            rescue_gain: 0.0,
            rescue_blocks: 0,
            path_resets: 0,
            linear: Vec::with_capacity(crate::FRAME_SAMPLES),
            playback: Vec::with_capacity(crate::FRAME_SAMPLES),
            tap_dose: 0.0,
        };
        this.seed_alignment_block();
        this
    }

    pub(crate) fn reset(&mut self) {
        self.in_far.fill(0.0);
        self.in_mic.fill(0.0);
        self.in_pos = 0;
        self.prev_e_lin.fill(0.0);
        self.far_ring.fill(0.0);
        self.base_delay = 0;
        self.last_hint_ms = None;
        self.delay_locked = false;
        self.low_erle_blocks = 0;
        self.far_2k.fill(0.0);
        self.mic_2k.fill(0.0);
        self.coarse_filled = 0;
        self.reset_filter_weights();
        self.y_echo_env = 0.0;
        self.y_tail_e = 0.0;
        self.c_echo = 0.30;
        self.c_tail = 0.22;
        self.erl_est = 0.12;
        self.noise_e = 1.0e-6;
        self.noise_min_buf.fill(1.0e-4);
        self.noise_min_pos = 0;
        self.noise_blocks_seen = 0;
        self.path_mismatch_streak = 0;
        self.silent_blocks = 0;
        self.block_idx = 0;
        self.rescue_gain = 0.0;
        self.rescue_blocks = 0;
        self.path_resets = 0;
        self.tap_dose = 0.0;
        self.seed_alignment_block();
    }

    /// Invoked whenever playback enters idle bypass after the reverb tail drains. Keeps learned
    /// filter weights warm for unchanged rooms while requiring fresh echo-cancellation confirmation
    /// before double-talk rescue can re-arm on the next playback burst.
    pub(crate) fn on_playback_idle(&mut self) {
        if self.converged_blocks > 0
            || self.rescue_gain > 0.0
            || self.path_mismatch_streak > 0
            || self.low_erle_blocks > 0
        {
            self.converged_blocks = 0;
            self.path_mismatch_streak = 0;
            self.low_erle_blocks = 0;
            self.rescue_gain = 0.0;
            for slot in &mut self.ready {
                slot.eligible = false;
            }
        }
    }

    fn seed_alignment_block(&mut self) {
        // Pre-seed one silent 128-sample block so every subsequent computed `e_lin` block lines
        // up sample-for-sample with WebRTC AEC3's exact 128-sample (8.0 ms) capture delay.
        self.ready = [ReadyBlock::default(); READY_RING_SLOTS];
        self.ready_head = 0;
        self.ready_count = 1;
    }

    fn reset_filter_weights(&mut self) {
        for p in self.x_part.iter_mut() {
            p.fill((0.0, 0.0));
        }
        for p in self.w_part.iter_mut() {
            p.fill((0.0, 0.0));
        }
        self.psd.fill(1.0e-4);
        self.far_e_hist.fill(0.0);
        self.prev_e_lin.fill(0.0);
        self.y_echo_env = 0.0;
        self.y_tail_e = 0.0;
        self.running_erle = 1.0;
        self.converged_blocks = 0;
        self.low_erle_blocks = 0;
    }

    fn apply_delay_hint(&mut self, stream_delay_ms: Option<u16>) {
        let Some(d_ms) = stream_delay_ms else {
            return;
        };
        let shifted = match self.last_hint_ms {
            None => true,
            Some(prev) => prev.abs_diff(d_ms) >= 24,
        };
        if shifted {
            self.last_hint_ms = Some(d_ms);
            // Anchor with 2 * HOP (16 ms) pre-margin so the 12-partition (96 ms) filter spans
            // [d_ms - 16 ms .. d_ms + 80 ms] without needing a coarse scan on tonal/periodic TTS.
            let target = ((d_ms as usize) * 16)
                .saturating_sub(2 * HOP)
                .min(MAX_DELAY_SAMPLES);
            let already_covered = (d_ms as usize) * 16 >= self.base_delay + HOP
                && (d_ms as usize) * 16 <= self.base_delay + 7 * HOP;
            if !already_covered || !self.delay_locked {
                self.base_delay = target;
                self.reset_filter_weights();
            }
            self.delay_locked = true;
        }
    }

    /// Processes one 10 ms (`160`-sample) frame aligned with WebRTC AEC3 output.
    ///
    /// - `far_10ms`: exact 16 kHz far-end render frame passed to WebRTC AEC3.
    /// - `raw_cap_10ms`: exact pre-AEC3 16 kHz capture frame.
    /// - `aec_out_10ms`: post-WebRTC AEC3 (and post-cold-leak-guard) capture frame, rescued in place
    ///   when active near-end double-talk is being crushed by WebRTC's nonlinear suppressor.
    /// - `echo_leak_suppressed`: true when the cold/warm correlation guard already flagged this
    ///   frame as an un-cancelled raw echo leak (rescue is unconditionally inhibited).
    pub(crate) fn process_10ms(
        &mut self,
        far_10ms: &[f32],
        raw_cap_10ms: &[f32],
        aec_out_10ms: &mut [f32],
        stream_delay_ms: Option<u16>,
        echo_leak_suppressed: bool,
    ) {
        debug_assert_eq!(far_10ms.len(), raw_cap_10ms.len());
        debug_assert_eq!(far_10ms.len(), aec_out_10ms.len());
        let len = far_10ms.len();
        if len == 0 {
            return;
        }

        self.apply_delay_hint(stream_delay_ms);
        self.playback.extend(far_10ms.iter().map(|&x| to_i16(x)));

        // 1. Feed all new `(far, raw_cap)` samples into the 128-sample PBFDAF block pipeline.
        let mut pushed = 0usize;
        while pushed < len {
            let take = (HOP - self.in_pos).min(len - pushed);
            self.in_far[self.in_pos..self.in_pos + take]
                .copy_from_slice(&far_10ms[pushed..pushed + take]);
            self.in_mic[self.in_pos..self.in_pos + take]
                .copy_from_slice(&raw_cap_10ms[pushed..pushed + take]);
            self.in_pos += take;
            pushed += take;
            if self.in_pos == HOP {
                self.in_pos = 0;
                let block = self.run_pbfdaf_block();
                self.push_ready_block(block);
            }
        }

        // 2. Compute current 10 ms WebRTC output energy (fallback for short sub-chunk edges).
        let aec_frame_e = aec_out_10ms.iter().map(|&s| s * s).sum::<f32>() / (len as f32);

        // 3. Consume `len` aligned samples from the ready queue and crossfade when rescuing.
        let mut consumed = 0usize;
        while consumed < len {
            debug_assert!(self.ready_count > 0);
            let slot = self.ready_head;
            let rem_in_block = HOP - self.ready[slot].pos;
            let take = rem_in_block.min(len - consumed);
            let start_pos = self.ready[slot].pos;

            let slice = &mut aec_out_10ms[consumed..consumed + take];
            let slice_sq: f32 = slice.iter().map(|&s| s * s).sum();
            self.ready[slot].aec_acc_sq += slice_sq;
            let total_seen = start_pos + take;
            let aec_e_est = if total_seen >= 32 {
                self.ready[slot].aec_acc_sq / (total_seen as f32)
            } else {
                aec_frame_e
            };

            let blk = &self.ready[slot];
            self.linear
                .extend(blk.tap[start_pos..start_pos + take].iter().map(|&e| to_i16(e)));
            if echo_leak_suppressed {
                // Hard bypass: zero crossfade state immediately and leave echo-leak-guarded
                // samples completely untouched while preserving alignment and block stats.
                self.rescue_gain = 0.0;
            } else {
                let want_rescue =
                    blk.eligible && blk.e_lin_e > RESCUE_SUPPRESSION_RATIO * aec_e_est;
                let target = if want_rescue {
                    ((blk.dt_ratio - 2.5) / 2.5).clamp(0.0, 1.0)
                } else {
                    0.0
                };

                let mut g = self.rescue_gain;
                for (dst, &e_samp) in slice
                    .iter_mut()
                    .zip(blk.e_lin[start_pos..start_pos + take].iter())
                {
                    let alpha = if target > g {
                        RESCUE_ATTACK_ALPHA
                    } else {
                        RESCUE_RELEASE_ALPHA
                    };
                    g += alpha * (target - g);
                    if g > 1.0e-4 {
                        *dst = ((1.0 - g) * *dst + g * e_samp).clamp(-1.0, 1.0);
                    }
                }
                self.rescue_gain = g;
                if want_rescue && start_pos == 0 {
                    self.rescue_blocks = self.rescue_blocks.saturating_add(1);
                }
            }

            self.ready[slot].pos = total_seen;
            consumed += take;

            if total_seen == HOP {
                let finished = self.pop_ready_block();
                if finished.is_real {
                    self.update_stats_from_completed_block(&finished);
                }
            }
        }
    }

    /// Starts collecting a new frame of `linear` and `playback`.
    pub(crate) fn begin_frame(&mut self) {
        self.linear.clear();
        self.playback.clear();
    }

    /// Of two microphones, whether to listen to the right one. If the array knows that one is dead, it
    /// is the other. Otherwise it is whichever has the playback subtracted better, and it takes a
    /// clear lead to switch, so that the wake model rarely hears a patchwork.
    pub(crate) fn prefer_right(left: &Self, right: &Self, health: MicArrayHealth, now_right: bool) -> bool {
        const LEAD: f32 = 1.5; // 1.8 dB
        match health {
            MicArrayHealth::LeftFallback => false,
            MicArrayHealth::RightFallback => true,
            MicArrayHealth::DualSteered if now_right => left.running_erle <= LEAD * right.running_erle,
            MicArrayHealth::DualSteered => right.running_erle > LEAD * left.running_erle,
        }
    }

    pub(crate) fn stats(&self) -> AecShadowStats {
        AecShadowStats {
            rescue_blocks: self.rescue_blocks,
            path_resets: self.path_resets,
            base_delay_ms: self.delay_locked.then_some((self.base_delay as f64) / 16.0),
            running_erle_db: (self.running_erle > 1.05)
                .then_some(10.0 * (self.running_erle as f64).log10()),
        }
    }

    #[cfg(test)]
    pub(crate) fn rescue_blocks(&self) -> u64 {
        self.rescue_blocks
    }

    #[cfg(test)]
    pub(crate) fn base_delay_samples(&self) -> usize {
        self.base_delay
    }

    fn push_ready_block(&mut self, block: ReadyBlock) {
        if self.ready_count == READY_RING_SLOTS {
            // Defensive: never panic even under unusual call lengths.
            self.ready_head = (self.ready_head + 1) % READY_RING_SLOTS;
            self.ready_count -= 1;
        }
        let tail = (self.ready_head + self.ready_count) % READY_RING_SLOTS;
        self.ready[tail] = block;
        self.ready_count += 1;
    }

    fn pop_ready_block(&mut self) -> ReadyBlock {
        let blk = self.ready[self.ready_head];
        self.ready_head = (self.ready_head + 1) % READY_RING_SLOTS;
        self.ready_count -= 1;
        blk
    }

    fn push_coarse_2k(&mut self) {
        let step_2k = HOP / COARSE_DECIM; // 16 samples @ 2 kHz
        self.far_2k.copy_within(step_2k.., 0);
        self.mic_2k.copy_within(step_2k.., 0);
        let base = COARSE_RING_LEN - step_2k;
        let inv = 1.0 / (COARSE_DECIM as f32);
        for k in 0..step_2k {
            let off = k * COARSE_DECIM;
            let mut fs = 0.0f32;
            let mut ms = 0.0f32;
            for j in 0..COARSE_DECIM {
                fs += self.in_far[off + j];
                ms += self.in_mic[off + j];
            }
            self.far_2k[base + k] = fs * inv;
            self.mic_2k[base + k] = ms * inv;
        }
        self.coarse_filled = (self.coarse_filled + step_2k).min(COARSE_RING_LEN);
    }

    fn maybe_estimate_coarse_delay(&mut self) {
        if self.coarse_filled < COARSE_CORR_WIN + 320 {
            return;
        }
        // Scan when no delay hint locked us yet, or whenever convergence was lost/revoked and
        // linear cancellation fails across 24+ active echo blocks (enabling post-convergence
        // delay-step re-acquisition up to 240 ms lag).
        let should_scan = (!self.delay_locked && self.block_idx % 16 == 0)
            || (self.converged_blocks < MIN_CONVERGED_BLOCKS
                && self.low_erle_blocks >= 24
                && self.block_idx % 16 == 0);
        if !should_scan {
            return;
        }
        let max_lag = (self.coarse_filled - COARSE_CORR_WIN).min(COARSE_MAX_LAG);
        // First-difference (high-pass) suppresses low-frequency tonal markers (e.g. 200 Hz sine)
        // and glottal fundamentals so coarse lag search locks on broadband transients, not pitch.
        let m_start = COARSE_RING_LEN - COARSE_CORR_WIN;
        let mut mic_hp = [0.0f32; COARSE_CORR_WIN];
        let mut m_sq = 0.0f32;
        for i in 0..COARSE_CORR_WIN {
            let d = self.mic_2k[m_start + i] - self.mic_2k[m_start + i - 1];
            mic_hp[i] = d;
            m_sq += d * d;
        }
        if m_sq < 1.0e-5 {
            return;
        }
        let m_norm = m_sq.sqrt();
        let mut corrs = [0.0f32; COARSE_MAX_LAG + 1];
        let mut best_lag = 0usize;
        let mut best_corr = 0.0f32;
        for lag in 0..=max_lag {
            let f_start = m_start - lag;
            if f_start == 0 {
                continue;
            }
            let mut f_sq = 0.0f32;
            let mut dot = 0.0f32;
            for i in 0..COARSE_CORR_WIN {
                let fv = self.far_2k[f_start + i] - self.far_2k[f_start + i - 1];
                let mv = mic_hp[i];
                f_sq += fv * fv;
                dot += fv * mv;
            }
            if f_sq > 1.0e-5 {
                let c = (dot / (f_sq.sqrt() * m_norm)).abs();
                corrs[lag] = c;
                if c > best_corr {
                    best_corr = c;
                    best_lag = lag;
                }
            }
        }
        if best_corr < 0.45 {
            return;
        }
        // Reject strongly periodic/tonal far-end signals whose autocorrelation repeats at many
        // distant lags (prevents locking onto a bogus pitch alias).
        let mut second_corr = 0.0f32;
        for (lag, &c) in corrs.iter().enumerate() {
            if lag.abs_diff(best_lag) >= 16 && c > second_corr {
                second_corr = c;
            }
        }
        if second_corr > 0.88 * best_corr {
            return;
        }
        // Direct acoustic arrival precedes room reflections: take the earliest lag near peak.
        let earliest_lag = corrs
            .iter()
            .position(|&c| c >= 0.88 * best_corr)
            .unwrap_or(best_lag);
        let est_samples = earliest_lag * COARSE_DECIM;
        let in_window = est_samples >= self.base_delay + HOP
            && est_samples <= self.base_delay + 7 * HOP;
        if !in_window {
            self.base_delay = est_samples
                .saturating_sub(2 * HOP)
                .min(MAX_DELAY_SAMPLES);
            self.reset_filter_weights();
            self.path_resets = self.path_resets.saturating_add(1);
        }
        self.delay_locked = true;
        self.low_erle_blocks = 0;
    }

    fn run_pbfdaf_block(&mut self) -> ReadyBlock {
        // 1. Shift far-end time ring and coarse 2 kHz rings.
        self.far_ring.copy_within(HOP.., 0);
        self.far_ring[FAR_RING_LEN - HOP..].copy_from_slice(&self.in_far);
        self.push_coarse_2k();
        self.maybe_estimate_coarse_delay();

        // 2. Delay-aligned 256-sample overlap-save block from `far_ring`.
        let end = FAR_RING_LEN - self.base_delay;
        let x_blk = &self.far_ring[end - NFFT..end];
        let x_cur_e = x_blk[HOP..].iter().map(|&v| v * v).sum::<f32>() / (HOP as f32);

        for (dst, &s) in self.fft_buf.iter_mut().zip(x_blk.iter()) {
            *dst = (s, 0.0);
        }
        self.fft.process(&mut self.fft_buf, false);

        // Shift frequency-domain partition delay line.
        self.x_part.copy_within(0..NPART - 1, 1);
        self.x_part[0].copy_from_slice(&self.fft_buf[..NBINS]);
        self.far_e_hist.copy_within(0..NPART - 1, 1);
        self.far_e_hist[0] = x_cur_e;

        // 3. Linear echo prediction `Y[k] = sum_p W[p][k] * X[p][k]` + overlap-save IFFT.
        let mut y_spec = [(0.0f32, 0.0f32); NBINS];
        for p in 0..NPART {
            let wp = &self.w_part[p];
            let xp = &self.x_part[p];
            for k in 0..NBINS {
                let (wr, wi) = wp[k];
                let (xr, xi) = xp[k];
                y_spec[k].0 += wr * xr - wi * xi;
                y_spec[k].1 += wr * xi + wi * xr;
            }
        }
        self.unpack_half_spectrum_and_ifft(&y_spec);

        let mut e_lin = [0.0f32; HOP];
        let mut e_lin_sq = 0.0f32;
        let mut mic_sq = 0.0f32;
        let mut y_echo_sq = 0.0f32;
        let mut e_hp_sq = 0.0f32;
        let mut m_hp_sq = 0.0f32;
        let mut y_hp_sq = 0.0f32;
        let mut dot_ey_hp = 0.0f32;
        let mut dot_my = 0.0f32;
        let mut prev_m = 0.0f32;
        let mut prev_y = 0.0f32;
        for i in 0..HOP {
            let yv = self.fft_buf[HOP + i].0;
            let mv = self.in_mic[i];
            let ev = mv - yv;
            e_lin[i] = ev;
            e_lin_sq += ev * ev;
            mic_sq += mv * mv;
            y_echo_sq += yv * yv;
            dot_my += mv * yv;
            if i > 0 {
                let dm = mv - prev_m;
                let dy = yv - prev_y;
                let de = dm - dy;
                m_hp_sq += dm * dm;
                y_hp_sq += dy * dy;
                e_hp_sq += de * de;
                dot_ey_hp += de * dy;
            }
            prev_m = mv;
            prev_y = yv;
        }
        // The wake model gets only as much of the echo estimate taken out as lowers the energy of this
        // block. WHY: playback in short bursts, such as spoken rhymes, drives the filter wild in bands
        // it has hardly heard. A full subtraction was then louder than the microphone in a quarter of
        // all frames, and hid the very call it was meant to uncover.
        let dose = (dot_my / (y_echo_sq + 1.0e-9)).clamp(0.0, 1.0);
        let from = self.tap_dose.min(dose); // Less at once, more only gradually.
        let step = (dose - from) / (HOP as f32);
        let tap = std::array::from_fn(|i| {
            let echo = self.in_mic[i] - e_lin[i];
            self.in_mic[i] - (from + step * (i + 1) as f32) * echo
        });
        self.tap_dose = dose;
        let inv_hop = 1.0 / (HOP as f32);
        let inv_hp = 1.0 / ((HOP - 1) as f32);
        let e_lin_e = e_lin_sq * inv_hop;
        let mic_e = mic_sq * inv_hop;
        let y_echo_e = y_echo_sq * inv_hop;
        let e_hp_e = e_hp_sq * inv_hp;
        let m_hp_e = m_hp_sq * inv_hp;
        let y_hp_e = y_hp_sq * inv_hp;
        let s_corr_hp = if e_hp_e > 1.0e-7 && y_hp_e > 1.0e-7 {
            (dot_ey_hp * inv_hp) / (e_hp_e * y_hp_e + 1.0e-12).sqrt()
        } else {
            0.0
        };

        // 4. Update per-bin far-end power across partitions for NLMS normalization.
        for k in 0..NBINS {
            let mut pow = 0.0f32;
            for p in 0..NPART {
                let (xr, xi) = self.x_part[p][k];
                pow += xr * xr + xi * xi;
            }
            self.psd[k] = 0.80 * self.psd[k] + 0.20 * pow;
        }

        let far_win_max = self
            .far_e_hist
            .iter()
            .copied()
            .fold(0.0f32, f32::max);
        if far_win_max < 1.0e-6 {
            self.silent_blocks = self.silent_blocks.saturating_add(1);
            if self.silent_blocks == SILENT_REVERIFY_BLOCKS {
                self.converged_blocks = 0;
                self.path_mismatch_streak = 0;
                self.low_erle_blocks = 0;
            }
        } else {
            self.silent_blocks = 0;
        }
        self.y_echo_env = (self.y_echo_env * 0.70).max(y_echo_e);
        self.y_tail_e = (self.y_tail_e * REVERB_TAIL_DECAY).max(y_echo_e);
        let tail_excess = (self.y_tail_e - y_echo_e).max(0.0);
        let lin_erle = mic_e / (e_lin_e + 1.0e-9);

        let mut echo_bound = (self.c_echo * y_echo_e.max(0.5 * self.y_echo_env)
            + self.c_tail * tail_excess)
            .max(0.30 * self.erl_est * far_win_max);
        // After an abrupt far-end burst stop, all 12 partitions drain while the physical room's
        // late reverb tail continues decaying; keep a strict tail bound so reverb tails never rescue.
        if far_win_max < 1.0e-6 && y_echo_e < 1.0e-6 {
            echo_bound = echo_bound.max(0.45 * self.y_tail_e);
        }
        let expected_res = echo_bound + 3.0 * self.noise_e + 3.0e-6;
        let dt_ratio = e_lin_e / expected_res;

        // Signed broadband (first-differenced) echo-path change detector:
        // First-differencing crushes <=250 Hz glottal/marker tones by >20 dB so independent
        // double-talk (`m' = y' + s'`) stays broadband-orthogonal (`s_corr_hp ~ N(0, 0.11)`,
        // `e_hp_e < m_hp_e`). By contrast:
        // - Delay shifts (+1/+10/+96 ms) break phase coherence (`<m', y'> ~ 0`), pushing
        //   `s_corr_hp <= -0.40` (typically `-0.60..-0.80`) with `e_hp_e > 0.85 * m_hp_e`.
        // - Gain/clipping jumps (`m' = g*y'`, only checked once converged so initial weight ramp-up
        //   is never impeded) push `s_corr_hp >= +0.52` with `e_hp_e > 0.22 * m_hp_e`.
        let delay_mismatch = e_hp_e > 0.85 * m_hp_e
            && (s_corr_hp <= PATH_DELAY_MISMATCH_CORR_THRESH
                || (e_hp_e > 1.25 * m_hp_e && y_hp_e > 0.15 * m_hp_e && s_corr_hp <= -0.25));
        let gain_step_mismatch = self.converged_blocks >= MIN_CONVERGED_BLOCKS
            && e_hp_e > 0.22 * m_hp_e
            && s_corr_hp >= PATH_GAIN_MISMATCH_CORR_THRESH;
        let mut path_mismatch = far_win_max > 1.0e-5
            && y_echo_e > 1.0e-5
            && y_hp_e > 1.0e-6
            && dt_ratio >= 2.0
            && (delay_mismatch || gain_step_mismatch);

        // Far-end residual coherence veto (runs only on rescue candidates): catches unlearned
        // frequency bands (e.g. narrowband chime/bass -> broadband TTS) and combined delay+gain
        // steps where `e_lin` is orthogonal to `y_echo` yet still correlates with `far_ring`.
        let candidate_rescue = !path_mismatch
            && self.converged_blocks >= MIN_CONVERGED_BLOCKS
            && self.running_erle >= 1.8
            && dt_ratio >= RESCUE_DT_RATIO_THRESH
            && e_lin_e >= RESCUE_UNCORR_FRAC * mic_e
            && e_lin_e > RESCUE_MIN_E_LIN_POWER;
        let far_coh = if candidate_rescue && far_win_max > 1.0e-6 {
            self.max_far_residual_coherence(&e_lin)
        } else {
            0.0
        };
        let far_coh_vetoed = far_coh >= RESCUE_FAR_COH_VETO_THRESH;
        let far_coh_mismatch = far_coh >= PATH_FAR_COH_MISMATCH_THRESH && e_hp_e > 0.22 * m_hp_e;
        if far_coh_mismatch {
            path_mismatch = true;
        }

        if path_mismatch {
            self.path_mismatch_streak = self.path_mismatch_streak.saturating_add(1);
            if self.path_mismatch_streak >= PATH_MISMATCH_REVOKE_STREAK {
                if self.converged_blocks > 0 {
                    self.path_resets = self.path_resets.saturating_add(1);
                }
                self.converged_blocks = 0;
                self.running_erle = self.running_erle.min(lin_erle.max(1.0));
            }
        } else {
            self.path_mismatch_streak = 0;
        }

        // 5. Non-latching Geigel-weighted NLMS update + round-robin gradient constraint (1 part/blk).
        if far_win_max > 1.0e-6 {
            let echo_ref_e = y_echo_e.max(self.erl_est * far_win_max).max(1.0e-6);
            let excess = (e_lin_e - 1.5 * echo_bound).max(0.0);
            let mut weight = echo_ref_e / (echo_ref_e + 1.5 * excess);
            if self.converged_blocks < 25 || far_coh_mismatch {
                weight = weight.max(0.60);
            }
            let mu_eff = 0.55 * weight;

            for slot in self.fft_buf[..HOP].iter_mut() {
                *slot = (0.0, 0.0);
            }
            for (dst, &ev) in self.fft_buf[HOP..].iter_mut().zip(e_lin.iter()) {
                *dst = (ev, 0.0);
            }
            self.fft.process(&mut self.fft_buf, false);

            let mut e_norm = [(0.0f32, 0.0f32); NBINS];
            for k in 0..NBINS {
                let scale = mu_eff / (self.psd[k] + 1.0e-4);
                e_norm[k] = (self.fft_buf[k].0 * scale, self.fft_buf[k].1 * scale);
            }
            for p in 0..NPART {
                let wp = &mut self.w_part[p];
                let xp = &self.x_part[p];
                for k in 0..NBINS {
                    let (er, ei) = e_norm[k];
                    let (xr, xi) = xp[k];
                    // E * conj(X)
                    wp[k].0 += er * xr + ei * xi;
                    wp[k].1 += ei * xr - er * xi;
                }
            }

            // Constrain one partition per block in round-robin to prevent circular wrap-around.
            let p_con = (self.block_idx as usize) % NPART;
            let w_copy = self.w_part[p_con];
            self.unpack_half_spectrum_and_ifft(&w_copy);
            for slot in self.fft_buf[HOP..].iter_mut() {
                *slot = (0.0, 0.0);
            }
            for slot in self.fft_buf[..HOP].iter_mut() {
                slot.1 = 0.0;
            }
            self.fft.process(&mut self.fft_buf, false);
            self.w_part[p_con].copy_from_slice(&self.fft_buf[..NBINS]);

            if y_echo_e > 1.0e-5 && lin_erle > 2.0 && !path_mismatch {
                self.converged_blocks = self.converged_blocks.saturating_add(1);
                self.low_erle_blocks = 0;
            } else if (dt_ratio < 2.5
                || path_mismatch
                || (self.converged_blocks < MIN_CONVERGED_BLOCKS && y_echo_e < 0.05 * mic_e))
                && mic_e > 1.0e-5
            {
                self.low_erle_blocks = self.low_erle_blocks.saturating_add(1);
            }
        }

        let eligible = candidate_rescue && !far_coh_vetoed && !path_mismatch;
        self.prev_e_lin = e_lin;
        self.block_idx = self.block_idx.wrapping_add(1);

        ReadyBlock {
            e_lin,
            tap,
            e_lin_e,
            mic_e,
            y_echo_e,
            far_win_max,
            tail_excess,
            dt_ratio,
            path_mismatch,
            eligible,
            aec_acc_sq: 0.0,
            pos: 0,
            is_real: true,
        }
    }

    fn update_stats_from_completed_block(&mut self, blk: &ReadyBlock) {
        let aec_e = blk.aec_acc_sq / (HOP as f32);
        let lin_erle = blk.mic_e / (blk.e_lin_e + 1.0e-9);
        let echo_only_by_aec = aec_e < 0.15 * blk.e_lin_e;

        if !blk.path_mismatch
            && echo_only_by_aec
            && blk.far_win_max > 1.0e-5
            && blk.y_echo_e > 1.0e-5
            && lin_erle >= 1.5
        {
            self.running_erle = 0.90 * self.running_erle + 0.10 * lin_erle.min(40.0);
            let obs_erl = (blk.y_echo_e / (blk.far_win_max + 1.0e-9)).clamp(0.01, 0.80);
            self.erl_est = 0.95 * self.erl_est + 0.05 * obs_erl;

            let obs_ce = (blk.e_lin_e / (blk.y_echo_e + 1.0e-9)).clamp(MIN_C_ECHO, 0.95);
            let a_e = if obs_ce > self.c_echo { 0.12 } else { 0.03 };
            self.c_echo = (1.0 - a_e) * self.c_echo + a_e * obs_ce;
        }

        if echo_only_by_aec && blk.tail_excess > 1.0e-5 && blk.y_echo_e < 0.30 * blk.tail_excess {
            let obs_ct = (blk.e_lin_e / (blk.tail_excess + 1.0e-9)).clamp(MIN_C_TAIL, 0.90);
            let a_t = if obs_ct > self.c_tail { 0.12 } else { 0.03 };
            self.c_tail = (1.0 - a_t) * self.c_tail + a_t * obs_ct;
        }

        // Rolling 256 ms minimum statistics for stationary room noise (independent per-block cursor
        // so 160-sample frame boundaries never skip or double-write slots).
        self.noise_min_buf[self.noise_min_pos] = blk.e_lin_e;
        self.noise_min_pos = (self.noise_min_pos + 1) % NOISE_MIN_WINDOW;
        self.noise_blocks_seen = self.noise_blocks_seen.saturating_add(1);
        if self.noise_blocks_seen >= 16 {
            let min_e = self
                .noise_min_buf
                .iter()
                .copied()
                .fold(f32::INFINITY, f32::min);
            if min_e < self.noise_e {
                self.noise_e = 0.85 * self.noise_e + 0.15 * min_e;
            } else if echo_only_by_aec && blk.y_echo_e < 2.0 * min_e {
                self.noise_e = 0.94 * self.noise_e + 0.06 * min_e;
            }
        }
    }

    /// Maximum normalized cross-correlation between the first-differenced 256-sample linear
    /// residual `[prev_e_lin, e_lin]` and the first-differenced far-end history across all
    /// `0..=NPART*HOP` lags via zero-allocation `COH_NFFT`-point linear FFT cross-correlation.
    fn max_far_residual_coherence(&mut self, e_lin: &[f32; HOP]) -> f32 {
        const DIFF_WIN: usize = NFFT - 1; // 255 first-differences from 256 samples
        let end = FAR_RING_LEN - self.base_delay;
        let lo = end.saturating_sub(COH_FAR_LEN);
        let far_len = end - lo;
        if far_len < NFFT {
            return 0.0;
        }
        let m = far_len - 1; // <= 1791

        // 1. Build first-differenced residual `de[0..255]` and its L2 energy.
        self.coh_err.fill((0.0, 0.0));
        let mut e_sq = 0.0f64;
        for i in 0..DIFF_WIN {
            let cur = if i + 1 < HOP {
                self.prev_e_lin[i + 1]
            } else {
                e_lin[i + 1 - HOP]
            };
            let prev = if i < HOP {
                self.prev_e_lin[i]
            } else {
                e_lin[i - HOP]
            };
            let d = cur - prev;
            self.coh_err[i] = (d, 0.0);
            e_sq += (d as f64) * (d as f64);
        }
        if e_sq <= 1.0e-10 {
            return 0.0;
        }

        // 2. Build first-differenced far-end `df[0..m]` and exact f64 prefix-sum energies.
        self.coh_far.fill((0.0, 0.0));
        self.coh_prefix[0] = 0.0;
        let mut acc = 0.0f64;
        for i in 0..m {
            let d = self.far_ring[lo + i + 1] - self.far_ring[lo + i];
            self.coh_far[i] = (d, 0.0);
            acc += (d as f64) * (d as f64);
            self.coh_prefix[i + 1] = acc;
        }
        if acc <= 1.0e-10 {
            return 0.0;
        }

        // 3. Linear cross-correlation: IFFT(FFT(df) * conj(FFT(de)))[lag] = sum_j df[lag+j] * de[j].
        //    No wrap-around because `m + DIFF_WIN - 1 <= 1791 + 254 = 2045 < 2048 = COH_NFFT`.
        self.coh_fft.process(&mut self.coh_far, false);
        self.coh_fft.process(&mut self.coh_err, false);
        for k in 0..COH_NFFT {
            let (fr, fi) = self.coh_far[k];
            let (er, ei) = self.coh_err[k];
            // F * conj(E)
            self.coh_far[k] = (fr * er + fi * ei, fi * er - fr * ei);
        }
        self.coh_fft.process(&mut self.coh_far, true);

        let max_lag = m - DIFF_WIN;
        let mut best = 0.0f32;
        for lag in 0..=max_lag {
            let f_sq = (self.coh_prefix[lag + DIFF_WIN] - self.coh_prefix[lag]).max(0.0);
            if f_sq <= 1.0e-10 {
                continue;
            }
            let denom = ((f_sq * e_sq).sqrt() as f32) + 1.0e-9;
            let c = self.coh_far[lag].0.abs() / denom;
            if c > best {
                best = c;
            }
        }
        best
    }

    fn unpack_half_spectrum_and_ifft(&mut self, half: &[(f32, f32); NBINS]) {
        self.fft_buf[0] = (half[0].0, 0.0);
        self.fft_buf[HOP] = (half[HOP].0, 0.0);
        for k in 1..HOP {
            let (re, im) = half[k];
            self.fft_buf[k] = (re, im);
            self.fft_buf[NFFT - k] = (re, -im);
        }
        self.fft.process(&mut self.fft_buf, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let u = ((*state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
        u
    }

    fn rms_db(x: &[f32]) -> f32 {
        let e = x.iter().map(|&v| v * v).sum::<f32>() / (x.len().max(1) as f32);
        10.0 * (e + 1.0e-12).log10()
    }

    #[test]
    fn coarse_delay_locks_without_hint_and_blocks_echo_only_while_rescuing_double_talk() {
        let mut rng = 0xCAFE_BABE_1234_5678u64;
        let total = 16_000 * 3; // 3.0 s
        let delay_samples = 960; // 60 ms unknown to shadow (`stream_delay_ms = None`)

        // Broadband far-end audio (~ -16 dBFS)
        let mut far = vec![0.0f32; total];
        let mut lp = 0.0f32;
        for s in &mut far {
            lp = 0.55 * lp + 0.45 * next_lcg(&mut rng);
            *s = lp * 0.42;
        }
        // Nonlinear speaker (`tanh(1.8*x)/1.8`) + 60 ms delay + -10 dB direct coupling
        let mut raw_mic = vec![0.0f32; total];
        for i in delay_samples..total {
            let x = far[i - delay_samples];
            let nl = (1.8 * x).tanh() / 1.8;
            raw_mic[i] = 0.316 * nl;
            if i >= delay_samples + 40 {
                let x2 = far[i - delay_samples - 40];
                raw_mic[i] += 0.09 * ((1.8 * x2).tanh() / 1.8);
            }
        }
        // Inject uncorrelated near-end double-talk speech burst at 2.0..2.5 s (-18 dBFS)
        let dt_start = 16_000 * 2;
        let dt_end = dt_start + 8_000;
        let mut near = vec![0.0f32; total];
        let mut lp_n = 0.0f32;
        for i in dt_start..dt_end {
            lp_n = 0.65 * lp_n + 0.35 * next_lcg(&mut rng);
            near[i] = lp_n * 0.42;
            raw_mic[i] += near[i];
        }

        // Simulate aggressive WebRTC nonlinear suppressor crushing EVERYTHING to -40 dB (0.01x)
        let mut out = vec![0.0f32; total];
        for i in HOP..total {
            out[i] = raw_mic[i - HOP] * 0.01;
        }

        let mut shadow = AecDoubleTalkShadow::new();
        for start in (0..total).step_by(160) {
            let end = start + 160;
            shadow.process_10ms(
                &far[start..end],
                &raw_mic[start..end],
                &mut out[start..end],
                None,
                false,
            );
        }

        // 1. Coarse delay estimator must lock within +-16 ms of true 60 ms delay (960 samples).
        let locked_center = shadow.base_delay_samples() + 2 * HOP;
        assert!(
            locked_center.abs_diff(delay_samples) <= 256,
            "expected coarse delay lock near {delay_samples}, got center={locked_center}"
        );

        // 2. Echo-only region (0.5..1.9 s) must remain completely suppressed (zero self-echo).
        let echo_db = rms_db(&out[8_000..30_400]);
        assert!(
            echo_db < -50.0,
            "echo-only region must stay suppressed (<-50 dBFS), got {echo_db:.1} dBFS"
        );

        // 3. Double-talk region (2.05..2.5 s, aligned +128) must be rescued cleanly.
        let dt_db = rms_db(&out[dt_start + HOP + 400..dt_end + HOP]);
        let near_db = rms_db(&near[dt_start + 400..dt_end]);
        assert!(
            dt_db > near_db - 4.0,
            "double-talk speech must be rescued close to near-end level (near={near_db:.1}, out={dt_db:.1})"
        );
        assert!(shadow.rescue_blocks() > 0);
    }

    #[test]
    fn sudden_20db_far_jump_echo_only_triggers_zero_rescue() {
        let mut rng = 0x1122_3344_5566_7788u64;
        let total = 16_000 * 4;
        let delay = 1120; // 70 ms
        let mut far = vec![0.0f32; total];
        let mut lp = 0.0f32;
        for (i, s) in far.iter_mut().enumerate() {
            lp = 0.55 * lp + 0.45 * next_lcg(&mut rng);
            let gain = if i < 32_000 { 0.05 } else { 0.50 }; // +20 dB step jump at 2.0 s!
            *s = lp * gain;
        }
        let mut raw_mic = vec![0.0f32; total];
        for i in delay..total {
            let nl = (1.8 * far[i - delay]).tanh() / 1.8;
            raw_mic[i] = 0.316 * nl;
        }
        let mut out = vec![0.0f32; total];
        for i in HOP..total {
            out[i] = raw_mic[i - HOP] * 0.01;
        }
        let mut shadow = AecDoubleTalkShadow::new();
        for start in (0..total).step_by(160) {
            let end = start + 160;
            shadow.process_10ms(
                &far[start..end],
                &raw_mic[start..end],
                &mut out[start..end],
                Some(70),
                false,
            );
        }
        assert_eq!(
            shadow.rescue_blocks(),
            0,
            "sudden +20 dB nonlinear echo-only jump must never trigger double-talk rescue"
        );
    }

    #[test]
    fn bursty_reverb_tail_and_tonal_marker_trigger_zero_false_rescue() {
        let mut rng = 0x5151_2026_ABCD_EF01u64;
        let period = 16_000 * 11 / 10; // 1.1 s (400 ms burst + 700 ms silence)
        let burst = 16_000 * 4 / 10;
        let total = period * 4;
        let delay = 1120; // 70 ms

        let mut far = vec![0.0f32; total];
        let mut lp = 0.0f32;
        for b in 0..4 {
            let s0 = b * period;
            for k in 0..burst {
                lp = 0.60 * lp + 0.40 * next_lcg(&mut rng);
                let tone = 0.20 * (std::f32::consts::TAU * 200.0 * (k as f32) / 16_000.0).sin();
                far[s0 + k] = (lp * 0.35 + tone).clamp(-0.9, 0.9);
            }
        }
        // Nonlinear speaker + 70 ms delay + 250 ms decaying reverb tail.
        let mut raw_mic = vec![0.0f32; total];
        let taps: [(usize, f32); 6] = [
            (0, 0.316),
            (64, 0.11),
            (192, -0.07),
            (480, 0.045),
            (1120, -0.025),
            (2240, 0.012),
        ];
        for i in delay..total {
            let mut acc = 0.0f32;
            for &(off, g) in &taps {
                if i >= delay + off {
                    let x = far[i - delay - off];
                    acc += g * ((1.8 * x).tanh() / 1.8);
                }
            }
            raw_mic[i] = acc;
        }
        let mut out = vec![0.0f32; total];
        for i in HOP..total {
            out[i] = raw_mic[i - HOP] * 0.01;
        }
        let mut shadow = AecDoubleTalkShadow::new();
        for start in (0..total).step_by(160) {
            let end = start + 160;
            shadow.process_10ms(
                &far[start..end],
                &raw_mic[start..end],
                &mut out[start..end],
                Some(40), // hint intentionally 30 ms below true 70 ms acoustic delay
                false,
            );
        }
        assert_eq!(
            shadow.rescue_blocks(),
            0,
            "bursty tonal far-end + late reverb tails must never trigger false rescue"
        );
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn aec3_rescues_fast_two_syllable_wake_over_nonlinear_music_without_leaking_music() {
        use crate::CAPTURE_RATE;
        use crate::apm::{AEC_FRAME_SAMPLES, Aec3};
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k};

        // Reproduces the `wake-over-music-he` failure mode deterministically at 0 dB:
        // 3.0 s of continuous -20 dBFS nonlinear music playback, followed by two crisp 160 ms
        // speech syllables separated by a 160 ms pause (mirroring fast Hebrew "Hey Quack" at
        // -20 dBFS). Without linear-shadow rescue, WebRTC AEC3's nonlinear suppressor crushes
        // the second syllable ("Quack") by -30..-34 dB after the 160 ms inter-syllable gap.
        let sr = CAPTURE_RATE as usize;
        let total = sr * 4;
        let raw_music = synth_speech_band_16k(total, 0x7051_C0DE, 0.75);
        let scale_to_dbfs = |src: &[i16], target_dbfs: f64| -> Vec<i16> {
            let sq: f64 = src.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let rms = (sq / src.len().max(1) as f64).sqrt().max(1.0);
            let target = 10.0f64.powf(target_dbfs / 20.0) * 32768.0;
            let gain = target / rms;
            src.iter()
                .map(|&s| (f64::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };
        let music = scale_to_dbfs(&raw_music, -20.0);

        let syl1_src = scale_to_dbfs(&synth_speech_band_16k(sr * 16 / 100, 0x5111, 0.75), -19.0);
        let syl2_src = scale_to_dbfs(&synth_speech_band_16k(sr * 16 / 100, 0x5222, 0.75), -19.0);
        let mut near = vec![0i16; total];
        let syl1_start = sr * 3; // 3.00..3.16 s ("Hey")
        let syl2_start = syl1_start + (sr * 32) / 100; // 3.32..3.48 s ("Quack", after 160 ms gap)
        near[syl1_start..syl1_start + syl1_src.len()].copy_from_slice(&syl1_src);
        near[syl2_start..syl2_start + syl2_src.len()].copy_from_slice(&syl2_src);

        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        let mut out_all = Vec::with_capacity(total);
        let mut music_only_rescues = 0u64;

        for start in (0..total).step_by(AEC_FRAME_SAMPLES) {
            let end = start + AEC_FRAME_SAMPLES;
            let mut mic = room.process_frame(&music[start..end], &near[start..end]);
            aec.process_frame(&music[start..end], &mut mic, Some(70))
                .expect("process AEC3 frame");
            out_all.extend_from_slice(&mic);
            if end == syl1_start {
                music_only_rescues = aec.shadow_stats().rescue_blocks;
            }
        }

        let rms_db = |xs: &[i16]| -> f64 {
            let sq: f64 = xs.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            10.0 * ((sq / xs.len().max(1) as f64) / (32768.0 * 32768.0) + 1e-12).log10()
        };

        // 1. Negative control: 2.5 s of steady music-only playback must stay deeply cancelled with
        //    zero false rescues (preserving FAPH and 0% self-echo).
        let music_only_db = rms_db(&out_all[sr / 2..syl1_start]);
        assert_eq!(
            music_only_rescues, 0,
            "music-only playback must trigger 0 double-talk rescue blocks"
        );
        assert!(
            music_only_db <= -44.0,
            "music-only post-AEC3 must remain deeply suppressed (<= -44 dBFS), got {music_only_db:.1} dBFS"
        );

        // 2. Positive control: BOTH fast syllables (including the second syllable after a 160 ms
        //    pause) must retain strong post-AEC3 speech level (within 8 dB of -19 dBFS input,
        //    rather than WebRTC AEC3's -30..-34 dB onset crush). Account for 128-sample AEC delay.
        let syl1_out_db = rms_db(&out_all[syl1_start + 128..syl1_start + syl1_src.len() + 128]);
        let syl2_out_db = rms_db(&out_all[syl2_start + 128..syl2_start + syl2_src.len() + 128]);
        assert!(
            aec.shadow_stats().rescue_blocks > 0,
            "expected double-talk rescue to engage on wake syllables over playing music"
        );
        assert!(
            syl1_out_db >= -27.0 && syl2_out_db >= -27.0,
            "both fast wake syllables over playing music must resist AEC3 onset crush (>= -27 dBFS), got syl1={syl1_out_db:.1} dBFS syl2={syl2_out_db:.1} dBFS"
        );
    }

    #[test]
    fn echo_only_delay_steps_gain_clip_and_playback_restart_trigger_zero_rescue_and_reacquire() {
        let make_broadband = |len: usize, seed: u64| -> Vec<f32> {
            let mut rng = seed;
            let mut lp = 0.0f32;
            let mut v: Vec<f32> = (0..len)
                .map(|_| {
                    lp = 0.55 * lp + 0.45 * next_lcg(&mut rng);
                    lp
                })
                .collect();
            let rms = (v.iter().map(|&x| x * x).sum::<f32>() / v.len().max(1) as f32)
                .sqrt()
                .max(1e-6);
            let scale = 0.14 / rms; // ~ -17 dBFS
            for x in &mut v {
                *x = (*x * scale).clamp(-0.95, 0.95);
            }
            v
        };
        let render_echo = |far: &[f32], delay_ms: usize, gain: f32, clip: bool| -> Vec<f32> {
            let d = delay_ms * 16;
            let mut out = vec![0.0f32; far.len()];
            for i in d..far.len() {
                let mut y0 = (1.8 * far[i - d] * gain).tanh() / 1.8;
                if clip {
                    y0 = (y0 * 1.5).clamp(-0.35, 0.35);
                }
                out[i] += 0.32 * y0;
                if i >= d + 64 {
                    let mut y1 = (1.8 * far[i - d - 64] * gain).tanh() / 1.8;
                    if clip {
                        y1 = (y1 * 1.5).clamp(-0.35, 0.35);
                    }
                    out[i] += 0.10 * y1;
                }
            }
            out
        };

        // Test every R1 P1 #1 echo-only counterexample: +1 ms, +10 ms, +96 ms delay steps,
        // 2x gain+clipping step, and 450 ms playback stop/restart + 1 ms shift.
        let cases: &[(&str, usize, f32, bool, usize, bool)] = &[
            ("delay_step_+1ms", 1, 1.0, false, 0, false),
            ("delay_step_+10ms", 10, 1.0, false, 0, false),
            ("delay_step_+96ms", 96, 1.0, false, 0, true),
            ("gain_2x_plus_clip", 0, 2.0, true, 0, false),
            ("restart_450ms_+1ms", 1, 1.0, false, 450, false),
        ];

        for &(label, delay_step_ms, gain_step, clip_step, silence_ms, expect_reacquire) in cases {
            let sr = 16_000usize;
            let n1 = sr * 2;
            let ns = (sr * silence_ms) / 1000;
            let n2 = sr * 2;
            let mut far = make_broadband(n1, 0x1111_2222);
            far.extend(std::iter::repeat_n(0.0f32, ns));
            far.extend(make_broadband(n2, 0x3333_4444));

            let e1 = render_echo(&far[..n1 + ns], 70, 1.0, false);
            let e2 = render_echo(&far, 70 + delay_step_ms, gain_step, clip_step);
            let mut raw_mic = e1;
            raw_mic.extend_from_slice(&e2[n1 + ns..]);

            // Worst-case: AEC3 suppresses echo deeply (-60 dBFS), tempting any latched shadow
            // to override AEC3 if convergence is not revoked.
            let mut out: Vec<f32> = vec![0.0f32; far.len()];
            for i in HOP..far.len() {
                out[i] = raw_mic[i - HOP] * 0.002;
            }

            let mut shadow = AecDoubleTalkShadow::new();
            let mut rescues_before_step = 0u64;
            for start in (0..far.len()).step_by(160) {
                let end = start + 160;
                if silence_ms > 0 && start == n1 + ns - 160 {
                    // Mirror Aec3's 450 ms idle bypass hook on playback stop.
                    shadow.on_playback_idle();
                }
                shadow.process_10ms(
                    &far[start..end],
                    &raw_mic[start..end],
                    &mut out[start..end],
                    Some(70),
                    false,
                );
                if end == n1 + ns {
                    rescues_before_step = shadow.rescue_blocks();
                }
            }
            assert_eq!(
                rescues_before_step, 0,
                "{label}: stable pre-step echo must trigger 0 rescues"
            );
            assert_eq!(
                shadow.rescue_blocks(),
                0,
                "{label}: echo-only path/gain/restart change must trigger 0 false rescues (stats={:?})",
                shadow.stats()
            );
            let post_db = rms_db(&out[n1 + ns..n1 + ns + 25 * HOP]);
            assert!(
                post_db <= -55.0,
                "{label}: post-step echo-only output leaked ({post_db:.1} dBFS > -55 dBFS)"
            );
            if expect_reacquire {
                let target_samples = (70 + delay_step_ms) * 16;
                let base = shadow.base_delay_samples();
                assert!(
                    target_samples >= base && target_samples <= base + 10 * HOP,
                    "{label}: expected coarse delay re-acquisition covering {target_samples} samp, got base={base}..{}",
                    base + 10 * HOP
                );
                assert!(
                    shadow.stats().path_resets > 0,
                    "{label}: expected path_resets > 0 after +96 ms delay jump"
                );
            }
        }
    }

    #[test]
    fn echo_leak_suppressed_hard_bypasses_and_zeros_rescue_gain_immediately() {
        // Drive shadow into active double-talk rescue (`rescue_gain > 0.5`), then assert that
        // `echo_leak_suppressed = true` immediately zeroes `rescue_gain` and leaves guarded
        // samples bit-for-bit untouched (preventing P1 #2 partial crossfade bypass).
        let mut rng = 0x9876_5432_10AB_CDEFu64;
        let total = 16_000 * 3;
        let delay = 70 * 16;
        let mut far = vec![0.0f32; total];
        let mut lp = 0.0f32;
        for s in &mut far {
            lp = 0.55 * lp + 0.45 * next_lcg(&mut rng);
            *s = lp * 0.25;
        }
        let mut raw_mic = vec![0.0f32; total];
        for i in delay..total {
            raw_mic[i] = 0.30 * far[i - delay];
        }
        // Inject strong uncorrelated near-end double-talk at 2.0..2.5 s so rescue engages.
        let dt_start = 16_000 * 2;
        let mut nrng = 0x55AA_33CCu64;
        for s in &mut raw_mic[dt_start..dt_start + 8000] {
            *s = (*s + 0.25 * next_lcg(&mut nrng)).clamp(-0.99, 0.99);
        }

        let mut shadow = AecDoubleTalkShadow::new();
        let mut saw_high_gain = false;
        let mut tested_guard = false;
        for start in (0..total).step_by(160) {
            let end = start + 160;
            let mut aec_out = [0.0005f32; 160];
            if !tested_guard && saw_high_gain {
                let expected = aec_out;
                shadow.process_10ms(
                    &far[start..end],
                    &raw_mic[start..end],
                    &mut aec_out,
                    Some(70),
                    true,
                );
                assert_eq!(
                    aec_out, expected,
                    "echo_leak_suppressed=true must leave guarded samples bit-exact untouched"
                );
                assert_eq!(
                    shadow.rescue_gain, 0.0,
                    "echo_leak_suppressed=true must immediately zero rescue_gain"
                );
                tested_guard = true;
                break;
            }
            shadow.process_10ms(
                &far[start..end],
                &raw_mic[start..end],
                &mut aec_out,
                Some(70),
                false,
            );
            if shadow.rescue_gain > 0.5 {
                saw_high_gain = true;
            }
        }
        assert!(saw_high_gain, "precondition: rescue_gain must exceed 0.5 during double-talk");
        assert!(tested_guard, "must execute guarded-frame hard-bypass check");
    }

    #[test]
    fn noise_min_cursor_advances_once_per_real_block_on_160_sample_cadence() {
        // Feed 40 frames of 160 samples (6400 samples = 50 exact 128-sample blocks, where 160/128
        // produces alternating 1-block and 2-block frames). Verify every slot is written strictly
        // once per completed real block with zero skipped or double-written indices.
        let mut shadow = AecDoubleTalkShadow::new();
        let zeros = [0.0f32; 160];
        let mut out = [0.0f32; 160];
        for _ in 0..40 {
            shadow.process_10ms(&zeros, &zeros, &mut out, Some(40), false);
        }
        // First 128-sample slot is the alignment dummy block (is_real == false), so 40 * 160 =
        // 6400 samples completes 49 real 128-sample blocks.
        assert_eq!(shadow.noise_blocks_seen, 49);
        assert_eq!(shadow.noise_min_pos, 49 % NOISE_MIN_WINDOW);
    }

    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn double_talk_over_tonal_marker_and_kitchen_noise_never_triggers_false_path_resets() {
        use crate::CAPTURE_RATE;
        use crate::apm::{AEC_FRAME_SAMPLES, Aec3};
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k};

        // Regression test: real double-talk containing a 200 Hz vocal fundamental over broadband
        // TTS + 200 Hz marker tone + nonlinear ThinkSmart 75% room + -34 dBFS kitchen noise must
        // keep `path_resets == 0` while rescuing active double-talk (`rescue_blocks > 0`).
        let sr = CAPTURE_RATE as usize;
        let total = sr * 3;
        let broadband = synth_speech_band_16k(total, 0xD00B_0079, 0.55);
        let far: Vec<i16> = broadband
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let marker = 6_500.0 * (std::f32::consts::TAU * 200.0 * (i as f32) / sr as f32).sin();
                (s as f32 + marker).round().clamp(-30_000.0, 30_000.0) as i16
            })
            .collect();

        let mut rng = 0x717C_4E40_0001u64;
        let mut lp_k = 0.0f32;
        let kitchen: Vec<i16> = (0..total)
            .map(|_| {
                lp_k = 0.70 * lp_k + 0.30 * next_lcg(&mut rng);
                (lp_k * 0.032 * 32768.0).round().clamp(-32768.0, 32767.0) as i16
            })
            .collect();

        // Uncorrelated near-end voiced speech (broadband + 200 Hz glottal tone) at 1.0..1.8 s.
        let dt_start = sr;
        let dt_end = sr + (sr * 8) / 10;
        let near_bb = synth_speech_band_16k(dt_end - dt_start, 0x5EE1_CAFE, 0.70);
        let mut near = kitchen;
        for (k, &s) in near_bb.iter().enumerate() {
            let glottal = 3_200.0 * (std::f32::consts::TAU * 200.0 * (k as f32) / sr as f32).sin();
            let speech = (s as f32 * 0.65 + glottal).round() as i32;
            near[dt_start + k] = (near[dt_start + k] as i32 + speech).clamp(-32768, 32767) as i16;
        }

        let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        for start in (0..total).step_by(AEC_FRAME_SAMPLES) {
            let end = start + AEC_FRAME_SAMPLES;
            let mut mic = room.process_frame(&far[start..end], &near[start..end]);
            aec.process_frame(&far[start..end], &mut mic, Some(70))
                .expect("process AEC3 frame");
        }
        let stats = aec.shadow_stats();
        assert_eq!(
            stats.path_resets, 0,
            "static room + tonal double-talk must never trigger false path resets (stats={stats:?})"
        );
        assert!(
            stats.rescue_blocks > 0,
            "expected double-talk rescue to engage over tonal TTS + kitchen noise (stats={stats:?})"
        );
    }

    #[test]
    fn fft_far_coherence_matches_direct_cross_correlation() {
        let mut shadow = AecDoubleTalkShadow::new();
        shadow.base_delay = 512;
        let mut rng = 0xC04E_F101_2026u64;
        for s in shadow.far_ring.iter_mut() {
            *s = next_lcg(&mut rng) * 0.25;
        }
        // Inject a shifted copy of far_ring at lag = 377 samples plus independent noise.
        let end = FAR_RING_LEN - shadow.base_delay;
        let lo = end - COH_FAR_LEN;
        let lag = 377usize;
        let mut e_cur = [0.0f32; HOP];
        for i in 0..HOP {
            shadow.prev_e_lin[i] = 0.6 * shadow.far_ring[lo + lag + i] + 0.05 * next_lcg(&mut rng);
            e_cur[i] = 0.6 * shadow.far_ring[lo + lag + HOP + i] + 0.05 * next_lcg(&mut rng);
        }
        let fft_max = shadow.max_far_residual_coherence(&e_cur);

        // Compute naive direct sliding normalized cross-correlation over all lags.
        let mut w = [0.0f32; NFFT];
        w[..HOP].copy_from_slice(&shadow.prev_e_lin);
        w[HOP..].copy_from_slice(&e_cur);
        let de: Vec<f64> = (0..NFFT - 1).map(|i| (w[i + 1] - w[i]) as f64).collect();
        let e_sq: f64 = de.iter().map(|&v| v * v).sum();
        let df: Vec<f64> = (lo..end - 1)
            .map(|i| (shadow.far_ring[i + 1] - shadow.far_ring[i]) as f64)
            .collect();
        let mut direct_max = 0.0f64;
        for l in 0..=(df.len() - de.len()) {
            let mut dot = 0.0f64;
            let mut f_sq = 0.0f64;
            for j in 0..de.len() {
                dot += df[l + j] * de[j];
                f_sq += df[l + j] * df[l + j];
            }
            let c = dot.abs() / ((f_sq * e_sq).sqrt() + 1.0e-9);
            if c > direct_max {
                direct_max = c;
            }
        }
        assert!(
            direct_max > 0.90,
            "precondition: injected shifted echo must correlate strongly (got {direct_max:.4})"
        );
        assert!(
            (fft_max as f64 - direct_max).abs() < 1.0e-4,
            "FFT coherence {fft_max:.6} diverged from direct correlation {direct_max:.6}"
        );
    }

    #[test]
    fn unlearned_band_and_combined_delay_gain_steps_trigger_zero_rescue() {
        use crate::virtual_room::{VirtualAcousticRoom, VirtualRoomProfile, synth_speech_band_16k};
        let sr = 16_000usize;

        // Case 1 (R2 P1): narrowband chime (bell-like 880/1320 Hz tones) or bass-only <=150 Hz
        // noise immediately followed by broadband speech-band audio through the measured
        // ThinkSmart View HTF (zero near-end speech) must never leak raw echo.
        for kind in ["narrowband_bell", "bass_150hz"] {
            let lead_len = sr * 2;
            let tts_len = sr * 2;
            let mut far = vec![0.0f32; sr / 5]; // 200 ms silence
            if kind == "narrowband_bell" {
                for i in 0..lead_len {
                    let t = i as f32 / sr as f32;
                    let env = (-1.2 * t).exp().max(0.25);
                    let s = 0.14 * env
                        * ((std::f32::consts::TAU * 880.0 * t).sin()
                            + 0.5 * (std::f32::consts::TAU * 1320.0 * t).sin());
                    far.push(s);
                }
            } else {
                let mut rng = 0xBA55_0150_2026u64;
                let mut lp1 = 0.0f32;
                let mut lp2 = 0.0f32;
                let alpha = (std::f32::consts::TAU * 150.0 / sr as f32).min(0.2);
                for _ in 0..lead_len {
                    lp1 += alpha * (next_lcg(&mut rng) - lp1);
                    lp2 += alpha * (lp1 - lp2);
                    far.push((lp2 * 1.4).clamp(-0.9, 0.9));
                }
            }
            let tts_i16 = synth_speech_band_16k(tts_len, 0x7750_0001, 0.45);
            far.extend(tts_i16.iter().map(|&s| s as f32 / 32768.0));

            let far_i16: Vec<i16> = far
                .iter()
                .map(|&x| (x * 32767.0).clamp(-32768.0, 32767.0) as i16)
                .collect();
            let mut room = VirtualAcousticRoom::new(VirtualRoomProfile::thinksmart_75pct());
            let raw_i16 = room.process_frame(&far_i16, &[]);
            let raw_mic: Vec<f32> = raw_i16.iter().map(|&s| s as f32 / 32768.0).collect();

            let mut shadow = AecDoubleTalkShadow::new();
            let mut aec_hist = vec![0.0f32; far.len() + HOP];
            for i in 0..far.len() {
                aec_hist[i + HOP] = raw_mic[i] * 0.01;
            }
            for start in (0..far.len() - 160).step_by(160) {
                let end = start + 160;
                let mut aec_out = [0.0f32; 160];
                aec_out.copy_from_slice(&aec_hist[start..end]);
                shadow.process_10ms(
                    &far[start..end],
                    &raw_mic[start..end],
                    &mut aec_out,
                    Some(70),
                    false,
                );
            }
            assert_eq!(
                shadow.rescue_blocks(),
                0,
                "{kind} -> broadband echo must trigger 0 rescue blocks, got {}",
                shadow.rescue_blocks()
            );
        }

        // Case 2 (R2 P1): combined delay step + gain rise (+10 ms + 8 dB, +30 ms + 10 dB)
        // that evaded single-block s_corr_hp must be blocked by far-end residual coherence.
        for &(delay_step_ms, gain_db) in &[(10usize, 8.0f32), (30, 10.0)] {
            let n = sr * 2;
            let far_i16 = synth_speech_band_16k(n * 2, 0xDE1A_9A1Du64 ^ delay_step_ms as u64, 0.45);
            let far: Vec<f32> = far_i16.iter().map(|&s| s as f32 / 32768.0).collect();
            let gain = 10.0f32.powf(gain_db / 20.0);
            let render = |delay_ms: usize, g: f32| -> Vec<f32> {
                let d = delay_ms * 16;
                let mut out = vec![0.0f32; far.len()];
                for i in d..far.len() {
                    let y = (1.6 * far[i - d]).tanh() / 1.6;
                    out[i] = (0.20 * g * y).clamp(-0.95, 0.95);
                }
                out
            };
            let e1 = render(70, 1.0);
            let e2 = render(70 + delay_step_ms, gain);
            let mut raw_mic = e1[..n].to_vec();
            raw_mic.extend_from_slice(&e2[n..]);

            let mut shadow = AecDoubleTalkShadow::new();
            let mut aec_hist = vec![0.0f32; far.len() + HOP];
            for i in 0..far.len() {
                aec_hist[i + HOP] = raw_mic[i] * 0.01;
            }
            for start in (0..far.len() - 160).step_by(160) {
                let end = start + 160;
                let mut aec_out = [0.0f32; 160];
                aec_out.copy_from_slice(&aec_hist[start..end]);
                shadow.process_10ms(
                    &far[start..end],
                    &raw_mic[start..end],
                    &mut aec_out,
                    Some(70),
                    false,
                );
            }
            assert_eq!(
                shadow.rescue_blocks(),
                0,
                "+{delay_step_ms}ms +{gain_db}dB echo-only step must trigger 0 rescue blocks, got {}",
                shadow.rescue_blocks()
            );
        }
    }

    /// Music on the real display's own acoustics, then a voice from across the room. AEC3 keeps the
    /// music out by erasing parts of the voice; the linear output must keep the voice.
    #[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
    #[test]
    fn linear_output_keeps_a_voice_over_music_that_aec3_suppresses() {
        use crate::apm::Aec3;
        use crate::virtual_room::{
            VirtualAcousticRoom, VirtualRoomProfile, double_talk_correlation_and_retention, synth_speech_band_16k,
        };
        use crate::{CAPTURE_RATE, FRAME_SAMPLES, Level};

        let at_dbfs = |src: Vec<i16>, dbfs: f32| -> Vec<i16> {
            let gain = 10f32.powf((dbfs - Level::of(&src).rms_dbfs) / 20.0);
            src.iter().map(|&s| (f32::from(s) * gain).clamp(-32768.0, 32767.0) as i16).collect()
        };
        let second = CAPTURE_RATE as usize;
        let music = at_dbfs(synth_speech_band_16k(second * 6, 0x7051_C0DE, 0.75), -14.0);
        let voice = at_dbfs(synth_speech_band_16k(second, 0x5111, 0.75), -34.0);
        let mut near = vec![0i16; music.len()];
        near[second * 5..].copy_from_slice(&voice);

        let mut room = VirtualAcousticRoom::new(
            VirtualRoomProfile::from_board("thinksmart-view", Some("measured_sweep")).expect("measured room"),
        );
        let mut aec = Aec3::new(CAPTURE_RATE).expect("init WebRTC AEC3");
        assert!(aec.over_playback().is_none(), "an idle canceller has nothing to subtract");
        let (mut mic_all, mut aec_all, mut lin_all) = (Vec::new(), Vec::new(), Vec::new());
        for (far, near) in music.chunks_exact(FRAME_SAMPLES).zip(near.chunks_exact(FRAME_SAMPLES)) {
            let mut mic = room.process_frame(far, near);
            mic_all.extend_from_slice(&mic);
            aec.process_frame(far, &mut mic, Some(28)).expect("process AEC3 frame");
            aec_all.extend_from_slice(&mic);
            let over = aec.over_playback().expect("the canceller is running");
            assert_eq!(over.linear.len(), mic.len());
            assert_eq!(*over.playback, *far, "the wake model must know what the speaker played");
            lin_all.extend_from_slice(&over.linear);
        }

        let music_only = second * 3..second * 5;
        let removed = Level::of(&mic_all[music_only.clone()]).rms_dbfs - Level::of(&lin_all[music_only]).rms_dbfs;
        let (aec_match, _) = double_talk_correlation_and_retention(&voice, &aec_all[second * 5..]);
        let (lin_match, lin_kept) = double_talk_correlation_and_retention(&voice, &lin_all[second * 5..]);
        println!("music removed {removed:.1} dB; voice match: suppressed {aec_match:.2}, linear {lin_match:.2} (kept {lin_kept:.2})");
        assert!(removed >= 10.0, "the music must still be subtracted, got {removed:.1} dB");
        assert!(
            lin_match >= 0.80 && lin_kept >= 0.80,
            "the voice must come through, got match {lin_match:.2}, kept {lin_kept:.2}"
        );
        assert!(aec_match < lin_match - 0.1, "suppressed {aec_match:.2} against linear {lin_match:.2}");
    }

    /// Half a minute of rhymes: short bursts of playback in a room with some noise of its own. A plain
    /// subtraction then often adds more than it removes. The wake model's signal never may.
    #[test]
    fn bursts_of_playback_never_make_the_wake_signal_louder_than_the_microphone() {
        let mut rng = 0x5EED_0F_D0C5u64;
        let mut shadow = AecDoubleTalkShadow::new();
        shadow.apply_delay_hint(Some(28));
        let (mut far_tail, mut low) = (std::collections::VecDeque::from(vec![0.0f32; 28 * 16]), 0.0f32);
        let (mut blocks, mut plain_louder, mut tap_louder) = (0u32, 0u32, 0u32);
        for n in 0..(30 * 125) {
            // 0.6 s of sound, mostly low with a hiss in it now and then, and 0.4 s of silence.
            let (sounding, hissing) = (n % 125 < 75, n % 125 > 60);
            for i in 0..HOP {
                let white = next_lcg(&mut rng);
                low += 0.06 * (white - low);
                let far = if !sounding { 0.0 } else if hissing { 0.3 * white } else { 0.9 * low };
                far_tail.push_back(far);
                shadow.in_far[i] = far;
                shadow.in_mic[i] = 0.1 * far_tail.pop_front().unwrap() + 0.004 * next_lcg(&mut rng);
            }
            let block = shadow.run_pbfdaf_block();
            let tap_e = block.tap.iter().map(|&s| s * s).sum::<f32>() / HOP as f32;
            blocks += 1;
            plain_louder += u32::from(block.e_lin_e > 2.0 * block.mic_e);
            tap_louder += u32::from(tap_e > 1.3 * block.mic_e + 1.0e-7);
        }
        println!("louder than the microphone: plain subtraction {plain_louder}, wake signal {tap_louder} of {blocks} blocks");
        assert!(plain_louder * 50 > blocks, "this playback must be hard on a plain subtraction");
        assert!(tap_louder * 200 < blocks, "{tap_louder} of {blocks} blocks were louder than the microphone");
    }

    #[test]
    fn the_better_cancelled_microphone_is_heard_and_a_dead_one_never() {
        let with_erle = |erle: f32| AecDoubleTalkShadow { running_erle: erle, ..AecDoubleTalkShadow::new() };
        let prefer = |l: f32, r: f32, health, now: bool| {
            AecDoubleTalkShadow::prefer_right(&with_erle(l), &with_erle(r), health, now)
        };
        let right = |l: f32, r: f32, now: bool| prefer(l, r, MicArrayHealth::DualSteered, now);
        assert!(right(4.0, 12.0, false) && right(4.0, 12.0, true), "the right one leads clearly");
        assert!(!right(12.0, 4.0, false) && !right(12.0, 4.0, true), "the left one leads clearly");
        assert!(!right(8.0, 10.0, false) && right(10.0, 8.0, true), "a small lead does not switch");
        // A dead microphone learns no echo and stays at 1. Before the first loud playback neither has
        // learned anything, and only the array's own verdict can tell which one is dead.
        assert!(right(1.0, 6.0, false) && !right(6.0, 1.0, true));
        assert!(prefer(1.0, 1.0, MicArrayHealth::RightFallback, false), "the left one is dead");
        assert!(!prefer(1.0, 1.0, MicArrayHealth::LeftFallback, true), "the right one is dead");
    }
}
