// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Startup chime WAV decoding, RMS envelope precomputation, and welcome animation driver.

use super::*;

/// Embedded chime-only startup welcome WAV decoded once on boot (`brand/tokens.json`).
pub(super) const STARTUP_CHIME_WAV: &[u8] = include_bytes!("../../../../brand/startup/chime.wav");

/// Total startup welcome + staggered home-screen entrance duration in seconds (`brand/tokens.json`).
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

pub(super) fn startup_audio_silenced_from(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_some_and(|v| !v.is_empty() && v != "0")
}

pub(super) fn startup_audio_silenced() -> bool {
    startup_audio_silenced_from(std::env::var_os("QUACK_SILENT_STARTUP").as_deref())
}

pub(super) fn should_play_startup_chime(
    focus_mode: FocusMode,
    volume: u8,
    muted: bool,
    silenced: bool,
) -> bool {
    focus_mode == FocusMode::Off && volume > 0 && !muted && !silenced
}

pub(super) fn schedule_startup_chime(
    player: &audio::Player,
    focus_mode: FocusMode,
    volume: u8,
    muted: bool,
    silenced: bool,
) -> (Arc<[f32]>, Option<SourceId>) {
    match decode_startup_chime() {
        Some((clip, rms_bins)) => {
            let source = if should_play_startup_chime(focus_mode, volume, muted, silenced) {
                Some(player.play(&clip))
            } else {
                log::info!(
                    event = "startup_chime_silent",
                    focus_mode = focus_mode.as_str(),
                    volume = volume,
                    muted = muted,
                    env_silenced = silenced;
                    "startup welcome running silently (focus={}, volume={}, muted={}, QUACK_SILENT_STARTUP={})",
                    focus_mode.as_str(),
                    volume,
                    muted,
                    silenced
                );
                None
            };
            (rms_bins, source)
        }
        None => (Arc::from([]), None),
    }
}

impl QuackUiDriver {
    /// Starts the chime-only Pure Monolith Duck startup welcome + staggered home entrance (`brand/tokens.json`).
    pub fn begin_startup_welcome(&mut self, screen: &impl Screen, allow_animation: bool) -> bool {
        self.begin_startup_welcome_with_silence(screen, allow_animation, startup_audio_silenced())
    }

    pub(super) fn begin_startup_welcome_with_silence(
        &mut self,
        screen: &impl Screen,
        allow_animation: bool,
        silenced: bool,
    ) -> bool {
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

        let (rms_bins, source) = schedule_startup_chime(
            &self.player,
            settings.focus_mode,
            settings.volume,
            settings.muted,
            silenced,
        );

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn startup_chime_policy_gates_silence_focus_volume_and_mute() {
        assert!(!startup_audio_silenced_from(None));
        assert!(!startup_audio_silenced_from(Some(OsStr::new(""))));
        assert!(!startup_audio_silenced_from(Some(OsStr::new("0"))));
        assert!(startup_audio_silenced_from(Some(OsStr::new("1"))));
        assert!(startup_audio_silenced_from(Some(OsStr::new("true"))));

        assert!(should_play_startup_chime(FocusMode::Off, 60, false, false));
        assert!(!should_play_startup_chime(FocusMode::Off, 60, false, true));
        assert!(!should_play_startup_chime(FocusMode::Off, 0, false, false));
        assert!(!should_play_startup_chime(FocusMode::Off, 60, true, false));
        assert!(!should_play_startup_chime(
            FocusMode::DoNotDisturb,
            60,
            false,
            false
        ));
        assert!(!should_play_startup_chime(
            FocusMode::Sleep,
            60,
            false,
            false
        ));
    }

    #[test]
    fn startup_welcome_chime_reaches_0db_audio_tap_and_stays_silent_when_gated() {
        let mut config = crate::config::Config::default();
        config.audio.backend = "null".into();

        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        // Enforce 0 dB silent verification gate throughout.
        player.set_silent_tap(true, audio::OUTPUT_RATE as usize * 5);
        player.set_volume(0.6);

        // 1. FocusMode::Off + volume > 0 + !QUACK_SILENT_STARTUP submits non-zero chime PCM frames to Player.
        player.clear_tap();
        let (rms_bins, source) = schedule_startup_chime(&player, FocusMode::Off, 60, false, false);
        assert!(rms_bins.len() >= 60, "expected >= 60 RMS envelope bins");
        let src = source
            .expect("FocusMode::Off + volume>0 + unsilenced must schedule chime playback");

        let deadline = Instant::now() + Duration::from_secs(2);
        while player.tap_snapshot().nonzero_frames == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let tap = player.tap_snapshot();
        assert!(tap.silent_gate_active, "AudioTap must remain 0 dB silent");
        assert!(
            tap.nonzero_frames > 0,
            "decoded startup chime WAV must produce non-zero PCM frames in AudioTap: {tap:?}"
        );
        player.stop(src);
        std::thread::sleep(Duration::from_millis(40));

        // 2. QUACK_SILENT_STARTUP=1 keeps chime silent (source is None, zero AudioTap frames).
        player.clear_tap();
        let (_, source_silenced) = schedule_startup_chime(&player, FocusMode::Off, 60, false, true);
        assert!(source_silenced.is_none());
        std::thread::sleep(Duration::from_millis(60));
        let tap_silenced = player.tap_snapshot();
        assert!(tap_silenced.silent_gate_active);
        assert_eq!(
            tap_silenced.nonzero_frames, 0,
            "QUACK_SILENT_STARTUP=1 must emit zero chime frames"
        );

        // 3. FocusMode::Sleep emits zero chime frames.
        player.clear_tap();
        let (_, source_sleep) = schedule_startup_chime(&player, FocusMode::Sleep, 60, false, false);
        assert!(source_sleep.is_none());
        std::thread::sleep(Duration::from_millis(60));
        let tap_sleep = player.tap_snapshot();
        assert!(tap_sleep.silent_gate_active);
        assert_eq!(
            tap_sleep.nonzero_frames, 0,
            "FocusMode::Sleep must emit zero chime frames"
        );

        // 4. FocusMode::DoNotDisturb runs visual welcome silently (zero chime frames).
        player.clear_tap();
        let (_, source_dnd) =
            schedule_startup_chime(&player, FocusMode::DoNotDisturb, 60, false, false);
        assert!(source_dnd.is_none());
        std::thread::sleep(Duration::from_millis(60));
        let tap_dnd = player.tap_snapshot();
        assert!(tap_dnd.silent_gate_active);
        assert_eq!(
            tap_dnd.nonzero_frames, 0,
            "FocusMode::DoNotDisturb must emit zero chime frames"
        );
    }
}
