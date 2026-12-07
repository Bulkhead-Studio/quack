// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The runbook's helpers: `audio-probe`, `mic-levels`, `wake-test`, `check-config`. None of
//! them plays a sound.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{Config, Source};

/// What the pcm devices accept (hw_params only: nothing changes, nothing sounds).
pub fn audio_probe(cfg: &Config) -> Result<(), String> {
    for (dev, playback) in [
        (&cfg.audio.playback_device, true),
        (&cfg.audio.capture_device, false),
    ] {
        let dir = if playback { "playback" } else { "capture" };
        match audio::probe::alsa_formats(dev, playback) {
            Ok(json) => println!("{dir} {dev}:\n{json}"),
            Err(e) => println!("{dir} {dev}: {e}"),
        }
    }
    Ok(())
}

/// Levels of the left, right and average channel every second (to choose
/// `audio.capture_channel`): one JSON line per second, then a summary.
pub fn mic_levels(cfg: &Config, seconds: f64) -> Result<(), String> {
    let acfg = cfg.audio_config();
    let mut rows = Vec::new();
    audio::meter::capture_levels(
        &acfg,
        Duration::from_secs_f64(seconds),
        Duration::from_secs(1),
        |l| {
            println!(
                "{}",
                serde_json::json!({
                    "at_s": l.at_s,
                    "left_rms_dbfs": l.left_rms_dbfs, "left_peak": l.left_peak,
                    "right_rms_dbfs": l.right_rms_dbfs, "right_peak": l.right_peak,
                    "average_rms_dbfs": l.average_rms_dbfs, "average_peak": l.average_peak,
                })
            );
            rows.push((l.left_rms_dbfs, l.right_rms_dbfs, l.average_rms_dbfs));
        },
    )
    .map_err(|e| format!("mic-levels: {e}"))?;
    if !rows.is_empty() {
        let n = rows.len() as f32;
        let mean = |f: fn(&(f32, f32, f32)) -> f32| rows.iter().map(f).sum::<f32>() / n;
        println!(
            "mean rms dBFS over {} s: left {:.1}, right {:.1}, average {:.1} (now: capture_channel = {:?})",
            rows.len(),
            mean(|r| r.0),
            mean(|r| r.1),
            mean(|r| r.2),
            cfg.audio.capture_channel
        );
    }
    Ok(())
}

/// Runs the wake word detector over WAV files (16 kHz; channel = `audio.capture_channel`
/// for stereo files) and prints every detection, then the totals.
pub fn wake_test(cfg: &Config, files: &[PathBuf]) -> Result<u32, String> {
    let model = crate::wake_model(cfg)?;
    let channel = match cfg.audio.capture_channel.as_str() {
        "right" => Some(1),
        _ => Some(0),
    };
    let mut total = 0;
    for f in files {
        let samples =
            wakeword::wav::read_16k(f, channel).map_err(|e| format!("{}: {e}", f.display()))?;
        let mut d =
            wakeword::Detector::new(&model, &cfg.detector_config()).map_err(|e| e.to_string())?;
        let mut n = 0;
        let mut max_p = 0f32;
        for chunk in samples.chunks(audio::FRAME_SAMPLES) {
            if let Some(det) = d.feed(chunk).map_err(|e| e.to_string())? {
                println!(
                    "{}: {} at {:.2} s (p {:.3})",
                    f.display(),
                    det.name,
                    det.at.as_secs_f64(),
                    det.probability
                );
                n += 1;
            }
            max_p = max_p.max(d.last_probability());
        }
        let s = d.stats();
        let audio_s = s.samples as f64 / wakeword::SAMPLE_RATE as f64;
        println!(
            "{}: {n} detection(s) in {audio_s:.1} s, max probability {max_p:.3}, cpu {:.4} s per audio second, arena {} of {} bytes",
            f.display(),
            if audio_s > 0.0 {
                s.cpu_s / audio_s
            } else {
                0.0
            },
            d.arena_used(),
            d.arena_size()
        );
        total += n;
    }
    println!("total detections: {total}");
    Ok(total)
}

/// Loads everything a run needs and says what it found.
pub fn check_config(cfg: &Config, source: &Source) -> Result<(), String> {
    match source {
        Source::File(p) => println!("config: {}", p.display()),
        Source::Missing(p) => println!("config: {} not found, defaults used", p.display()),
    }
    let l = locale::load_or_english(Path::new(&cfg.paths.locales_dir), &cfg.character.language)
        .map_err(|e| format!("locale: {}", e.join("; ")))?;
    println!("locale: {} ({})", l.code, cfg.paths.locales_dir);
    let (manager, models, sensitivity) = crate::build_quack_wake_manager(cfg)?;
    println!(
        "wake words: {} active ({}, sensitivity {})",
        manager.active_count(),
        crate::wake_models::format_active_wake_summary(&models),
        sensitivity.as_str(),
    );
    println!(
        "audio: {} (playback {}, capture {} x{} {})",
        cfg.audio.backend,
        cfg.audio.playback_device,
        cfg.audio.capture_device,
        cfg.audio.capture_channels,
        cfg.audio.capture_channel
    );
    println!(
        "ui: renderer {}, rotation {}, touch {:?}",
        cfg.ui.renderer, cfg.ui.rotation, cfg.ui.touch
    );
    println!("state: {}", cfg.paths.state_dir);
    println!("ok");
    Ok(())
}

/// Computes secret-free deployment preflight metadata (config + locale + wake validation,
/// web-helper availability, and effective DIAL port) in a single pass.
pub fn preflight_summary(cfg: &Config) -> Result<serde_json::Value, String> {
    let _ = locale::load_or_english(Path::new(&cfg.paths.locales_dir), &cfg.character.language)
        .map_err(|e| format!("locale: {}", e.join("; ")))?;
    let _ = crate::build_quack_wake_manager(cfg)?;
    let web_configured = crate::ui::webview::configured_page(cfg).is_ok();
    let dial_port = if matches!(
        cfg.quack.youtube_viewer.trim().to_ascii_lowercase().as_str(),
        "cattube" | "mpv_ytdlp"
    ) {
        0
    } else {
        cfg.quack.dial_port
    };
    Ok(serde_json::json!({
        "ok": true,
        "web_configured": web_configured,
        "dial_port": dial_port,
    }))
}

/// Validates config, locale, and wake models in one boot and prints a single secret-free JSON line
/// for the transactional deployment preflight (`web_configured` + effective `dial_port`).
pub fn preflight_json(cfg: &Config, _source: &Source) -> Result<(), String> {
    let summary = preflight_summary(cfg)?;
    println!("{summary}");
    Ok(())
}

/// Probes VCNL4200 Active Force IR proximity and/or 48 kHz ultrasonic sonar loop SNR,
/// printing pretty JSON to stdout and guaranteeing `PS_SD = 1` (IR LED off) after probing.
pub fn presence_probe(
    cfg: &Config,
    vcnl4200: bool,
    ultrasound: bool,
    simulate: bool,
    hf_rolloff_db: f32,
    samples: usize,
) -> Result<(), String> {
    let run_vcnl = vcnl4200 || !ultrasound;
    let run_ultra = ultrasound || !vcnl4200;
    let samples = samples.clamp(1, 256);
    let mut report = serde_json::Map::new();
    report.insert("simulate".into(), serde_json::json!(simulate));

    if run_vcnl {
        let vcnl_json = if simulate {
            let mock = crate::ui::light::MockVcnl4200::new();
            let seeded: Vec<u16> = (0..samples)
                .map(|i| 180u16.saturating_add((i as u16) % 5))
                .collect();
            mock.push_ps_data(&seeded);
            let dev = crate::ui::light::Vcnl4200Device::open_with_bus(mock)?;
            let res = dev.probe_vcnl4200_with_delay(samples, Duration::ZERO);
            serde_json::json!({
                "bus": "simulated",
                "chip_id": res.chip_id,
                "lux": res.lux,
                "samples_16bit": res.samples_16bit,
                "min_counts": res.min_counts,
                "median_counts": res.median_counts,
                "max_counts": res.max_counts,
                "ir_led_off_after_probe": res.ir_led_off_after_probe,
            })
        } else {
            let bus = crate::ui::light::find_bus()
                .ok_or_else(|| "VCNL4200 I2C bus not found (no vcnl4000 IIO device)".to_string())?;
            let als = crate::ui::light::Als::open(&bus)?;
            let res = als.probe_vcnl4200(samples);
            let _ = als.set_proximity_shutdown();
            serde_json::json!({
                "bus": bus.display().to_string(),
                "chip_id": res.chip_id,
                "lux": res.lux,
                "samples_16bit": res.samples_16bit,
                "min_counts": res.min_counts,
                "median_counts": res.median_counts,
                "max_counts": res.max_counts,
                "ir_led_off_after_probe": res.ir_led_off_after_probe,
            })
        };
        report.insert("vcnl4200".into(), vcnl_json);
    }

    if run_ultra {
        let ucfg = audio::UltrasonicConfig::default();
        let ultra_report = if simulate {
            audio::probe::ultrasonic_simulated_probe(&ucfg, hf_rolloff_db)
        } else {
            audio::probe::ultrasonic_loop_probe(&cfg.audio_config(), &ucfg)
                .map_err(|e| format!("ultrasonic probe: {e}"))?
        };
        report.insert(
            "ultrasound".into(),
            serde_json::to_value(ultra_report).map_err(|e| e.to_string())?,
        );
    }

    let out = serde_json::to_string_pretty(&serde_json::Value::Object(report))
        .map_err(|e| e.to_string())?;
    println!("{out}");
    Ok(())
}

/// `home-companion ha-setup check|repair|unlink`: Settings → Home Assistant from the shell (the
/// link's row printed in the configured language). Never writes Assist settings to Home Assistant.
pub fn ha_setup(cfg: &Config, action: &str) -> Result<(), String> {
    use crate::ha::setup::{self, Level, Row};
    if cfg.home_assistant.url.is_empty() {
        return Err("no [home_assistant] url".into());
    }
    let locale =
        locale::load_or_english(Path::new(&cfg.paths.locales_dir), &cfg.character.language)
            .map_err(|e| e.join("; "))?;
    let name = cfg.satellite.name.clone();
    let show = |rows: &[Row]| {
        for r in rows {
            let mark = match r.level {
                Level::Ok => "ok  ",
                Level::Warn => "WARN",
                Level::Bad => "BAD ",
                Level::Skipped => "--  ",
                Level::Unknown => "?   ",
            };
            let label = locale
                .text(&format!("ha_row_{}", r.id))
                .replace("{name}", &name);
            let detail = r.detail(|k| locale.text(k).replace("{name}", &name));
            let repair = if r.repair { "  [repair]" } else { "" };
            println!("{mark} {label}: {detail}{repair}");
        }
        println!();
    };
    let auth = std::sync::Arc::new(cfg.ha_auth());
    let sc = cfg.setup_config(auth.clone());
    let url = &cfg.home_assistant.url;
    let token = auth.access_token_for_origin(url).map_err(|e| e.to_string())?;
    let mut api = setup::HaApi::connect(url, &token)?;
    let st = setup::State::load(&sc.state_file);
    match action {
        "check" | "repair" => show(&[setup::check_link(&mut api)?]),
        "unlink" => {
            let errors = setup::unlink(&mut api, &st, &sc.name);
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            let _ = std::fs::remove_file(&sc.state_file);
            drop(api);
            auth.unlink()?;
            println!("unlinked");
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_summary_computes_dial_port_and_web_without_secrets() {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = manifest.join("../..");
        let state_dir = std::env::temp_dir().join(format!(
            "quack-preflight-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&state_dir).expect("create temp state dir");
        let mut cfg = Config::default();
        cfg.paths.locales_dir = root.join("locales").to_string_lossy().into_owned();
        cfg.paths.state_dir = state_dir.to_string_lossy().into_owned();
        cfg.wake_word.model = "off".into();
        cfg.wake_word.stop_model = "off".into();
        cfg.web.enabled = false;
        cfg.quack.dial_port = 8008;
        cfg.quack.youtube_viewer = "wpe".into();

        let out = preflight_summary(&cfg).expect("valid minimal config");
        assert_eq!(out["ok"], serde_json::json!(true));
        assert_eq!(out["web_configured"], serde_json::json!(false));
        assert_eq!(out["dial_port"], serde_json::json!(8008));

        cfg.quack.youtube_viewer = "cattube".into();
        let out_cat = preflight_summary(&cfg).expect("cattube viewer");
        assert_eq!(out_cat["dial_port"], serde_json::json!(0));
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
