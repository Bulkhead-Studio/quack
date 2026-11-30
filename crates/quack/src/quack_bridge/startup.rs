// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Startup chime WAV decoding, RMS envelope precomputation, and welcome animation driver.

use super::*;

/// Embedded chime-only startup welcome WAV decoded once on boot (`DESIGN.md`).
pub(super) const STARTUP_CHIME_WAV: &[u8] = include_bytes!("../../../../brand/startup/chime.wav");

/// Total startup welcome + staggered home-screen entrance duration in seconds (`DESIGN.md`).
pub const STARTUP_WELCOME_DURATION_SECS: f32 = 1.64;

/// Sampling rate (Hz) for the precomputed startup chime RMS envelope.
pub(super) const STARTUP_RMS_HZ: usize = 60;

pub(super) struct StartupWelcomeState {
    pub(super) started_at: Instant,
    pub(super) rms_bins: Arc<[f32]>,
    pub(super) source: Option<SourceId>,
}

pub(super) fn compute_chime_rms_envelope(samples: &[i16], sample_rate: u32, fps: usize) -> Vec<f32> {
    if samples.is_empty() || sample_rate == 0 || fps == 0 {
        return Vec::new();
    }
    let hop = (sample_rate as usize / fps).max(1);
    let mut bins: Vec<f32> = samples
        .chunks(hop)
        .map(|chunk| {
            let sum_sq: f64 = chunk
                .iter()
                .map(|&s| {
                    let f = s as f64 / 32768.0;
                    f * f
                })
                .sum();
            (sum_sq / chunk.len() as f64).sqrt() as f32
        })
        .collect();

    let raw_peak = bins.iter().copied().fold(0.0_f32, f32::max);
    if raw_peak > 1e-6 {
        for bin in &mut bins {
            *bin /= raw_peak;
        }
    }

    let mut env = 0.0_f32;
    for bin in &mut bins {
        let coeff = if *bin > env { 0.45 } else { 0.16 };
        env += coeff * (*bin - env);
        *bin = env.clamp(0.0, 1.0);
    }

    let smoothed_peak = bins.iter().copied().fold(0.0_f32, f32::max);
    if smoothed_peak > 1e-6 {
        for bin in &mut bins {
            *bin = (*bin / smoothed_peak).clamp(0.0, 1.0);
        }
    }
    bins
}

pub(super) static STARTUP_CHIME_CACHE: std::sync::OnceLock<Option<(Arc<Clip>, Arc<[f32]>)>> =
    std::sync::OnceLock::new();

pub(super) fn decode_startup_chime() -> Option<(Arc<Clip>, Arc<[f32]>)> {
    STARTUP_CHIME_CACHE
        .get_or_init(|| {
            let clip = Clip::from_wav_bytes(STARTUP_CHIME_WAV).ok()?;
            let rms_bins: Arc<[f32]> =
                compute_chime_rms_envelope(&clip.samples, audio::OUTPUT_RATE, STARTUP_RMS_HZ)
                    .into();
            Some((clip, rms_bins))
        })
        .clone()
}

pub(super) fn startup_audio_silenced() -> bool {
    std::env::var_os("QUACK_SILENT_STARTUP").is_some_and(|v| !v.is_empty() && v != "0")
}

impl QuackUiDriver {
    /// Starts the chime-only Pure Monolith Duck startup welcome + staggered home entrance (`DESIGN.md`).
    pub fn begin_startup_welcome(&mut self, screen: &impl Screen, allow_animation: bool) -> bool {
        let settings = self.controller.runtime.ctx.settings.get();
        if !allow_animation
            || screen.get_still()
            || settings.focus_mode.is_sleep()
            || screen.get_page() != "home"
        {
            self.startup_welcome = None;
            screen.set_startup_welcome(-1.0, 0.0);
            return false;
        }

        let (rms_bins, source) = match decode_startup_chime() {
            Some((clip, rms_bins)) => {
                let source = if settings.focus_mode == FocusMode::Off
                    && settings.volume > 0
                    && !startup_audio_silenced()
                {
                    Some(self.player.play(&clip))
                } else {
                    None
                };
                (rms_bins, source)
            }
            None => (Arc::from([]), None),
        };

        self.startup_dismissed.store(false, Ordering::Release);
        self.startup_welcome = Some(StartupWelcomeState {
            started_at: Instant::now(),
            rms_bins,
            source,
        });
        screen.set_startup_welcome(0.0, 0.0);
        true
    }

    pub(super) fn poll_startup_welcome(
        &mut self,
        screen: &impl Screen,
        night: bool,
        phase: crate::core::Phase,
    ) {
        let Some(state) = self.startup_welcome.as_ref() else {
            return;
        };
        #[cfg(feature = "qa")]
        let qa_lease_active = self.qa.lease.is_some();
        #[cfg(not(feature = "qa"))]
        let qa_lease_active = false;

        let elapsed = state.started_at.elapsed().as_secs_f32();
        if self.startup_dismissed.load(Ordering::Acquire)
            || qa_lease_active
            || night
            || screen.get_still()
            || phase.in_conversation()
            || screen.get_page() != "home"
            || elapsed >= STARTUP_WELCOME_DURATION_SECS
        {
            let state = self.startup_welcome.take();
            if elapsed < STARTUP_WELCOME_DURATION_SECS
                && let Some(src) = state.and_then(|s| s.source)
            {
                self.player.stop(src);
            }
            self.startup_dismissed.store(false, Ordering::Release);
            screen.set_startup_welcome(-1.0, 0.0);
        } else {
            let idx = (elapsed * STARTUP_RMS_HZ as f32) as usize;
            let rms = state.rms_bins.get(idx).copied().unwrap_or(0.0);
            screen.set_startup_welcome(elapsed, rms);
        }
    }
}
