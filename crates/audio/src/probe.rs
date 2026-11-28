// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! What an ALSA pcm accepts (rates, channels, formats, period and buffer limits), tested with
//! hw_params only: nothing is changed and no sound is made. Used by `home-companion audio-probe` and
//! `audio-bench probe`, plus ultrasonic loop-SNR calibration sweeps.

use crate::ultrasonic::{
    SubbandProbeResult, ULTRASONIC_RATE, UltrasonicConfig, UltrasonicProbeReport,
    run_simulated_probe,
};
use crate::{Audio, AudioConfig, Error, OUTPUT_RATE};
use std::time::{Duration, Instant};

/// Pretty-printed JSON describing the pcm `device` ("hw:0,0") in one direction.
pub fn alsa_formats(device: &str, playback: bool) -> Result<String, Error> {
    #[cfg(all(target_os = "linux", feature = "alsa"))]
    {
        let v = crate::backend::alsa::probe(device, playback)
            .map_err(|e| Error::Device(e.to_string()))?;
        Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
    }
    #[cfg(not(all(target_os = "linux", feature = "alsa")))]
    {
        let _ = (device, playback);
        Err(Error::Feature("alsa"))
    }
}

/// Offline ultrasonic loop-SNR sweep using [`crate::RoomEchoSimulator`] at `hf_rolloff_db`.
pub fn ultrasonic_simulated_probe(
    cfg: &UltrasonicConfig,
    hf_rolloff_db: f32,
) -> UltrasonicProbeReport {
    run_simulated_probe(cfg, hf_rolloff_db)
}

/// Live ultrasonic speaker-to-mic loop-SNR sweep across `17.5–22.0 kHz` in `500 Hz` steps.
///
/// Opens capture at 48 kHz (automatically falling back to 16 kHz if unsupported by hardware).
/// If 48 kHz capture is refused, returns `supported = false` without failing startup.
pub fn ultrasonic_loop_probe(
    audio_cfg: &AudioConfig,
    ucfg: &UltrasonicConfig,
) -> Result<UltrasonicProbeReport, Error> {
    let audio = Audio::start_with_ultrasonic(
        audio_cfg,
        Some(ucfg.clone()),
        Box::new(|_| {}),
    )?;
    let cap_rate = audio.ultrasonic_capture_rate();
    if cap_rate != OUTPUT_RATE {
        audio.stop();
        return Ok(UltrasonicProbeReport {
            supported: false,
            capture_rate_hz: cap_rate,
            hf_rolloff_db: 0.0,
            best_freq_start_hz: ucfg.freq_start_hz,
            best_freq_end_hz: ucfg.freq_end_hz,
            best_snr_db: -120.0,
            subbands: Vec::new(),
            reason: format!(
                "capture device refused 48 kHz ultrasonic rate (fell back to {cap_rate} Hz)"
            ),
        });
    }

    let mut subbands = Vec::new();
    let step_ms = ucfg.interval_ms.clamp(60, 500) as u64;
    let wait_per_band = Duration::from_millis((step_ms * 3 + 150).min(1_200));

    let mut f = 17_500.0f32;
    while f <= 21_500.0 + 1.0 {
        let mut band = ucfg.clone();
        band.freq_start_hz = f;
        band.freq_end_hz = f + 500.0;
        audio.reconfigure_ultrasonic(band);

        let deadline = Instant::now() + wait_per_band;
        let mut best_obs = audio.ultrasonic_observation().unwrap_or_default();
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            if let Some(obs) = audio.ultrasonic_observation() {
                best_obs = obs;
                if obs.frames_processed >= 2 {
                    break;
                }
            }
        }
        let snr_db = (best_obs.direct_peak_dbfs - best_obs.noise_floor_dbfs).max(-120.0);
        subbands.push(SubbandProbeResult {
            freq_start_hz: f,
            freq_end_hz: f + 500.0,
            direct_snr_db: snr_db,
            direct_peak_dbfs: best_obs.direct_peak_dbfs,
        });
        f += 500.0;
    }

    audio.stop();

    let mut best_start = ucfg.freq_start_hz;
    let mut best_end = ucfg.freq_end_hz;
    let mut best_snr = -120.0f32;
    if subbands.len() >= 6 {
        for win in subbands.windows(6) {
            let mean_snr = win.iter().map(|b| b.direct_snr_db).sum::<f32>() / 6.0;
            let s_hz = win[0].freq_start_hz;
            let e_hz = win[5].freq_end_hz;
            let is_default = (s_hz - 18_500.0).abs() < 1.0;
            if mean_snr > best_snr + if is_default { -0.5 } else { 0.5 } {
                best_snr = mean_snr;
                best_start = s_hz;
                best_end = e_hz;
            }
        }
    }

    let supported = best_snr >= ucfg.snr_threshold_db
        && subbands.iter().any(|b| {
            b.freq_start_hz >= best_start
                && b.freq_end_hz <= best_end
                && b.direct_peak_dbfs > -80.0
        });
    let reason = if supported {
        format!("live 48 kHz loop: best 3 kHz sub-band {best_start:.0}-{best_end:.0} Hz at {best_snr:.1} dB SNR")
    } else {
        format!(
            "live 48 kHz loop SNR {best_snr:.1} dB below {:.1} dB threshold",
            ucfg.snr_threshold_db
        )
    };

    Ok(UltrasonicProbeReport {
        supported,
        capture_rate_hz: ULTRASONIC_RATE,
        hf_rolloff_db: 0.0,
        best_freq_start_hz: best_start,
        best_freq_end_hz: best_end,
        best_snr_db: best_snr,
        subbands,
        reason,
    })
}
