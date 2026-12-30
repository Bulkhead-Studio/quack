// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deterministic `0 dB` silent Wave 2 dual-mic spatial acoustic evaluation scorecard.
//!
//! Runs all 7 kitchen acoustic validation gates (clean/off-axis steering, roaring range hood
//! MVDR + 80 ms rollback + standalone guard, reverberant tiled-kitchen CDR, asymmetric Portrait
//! speaker AEC3-First vs legacy Beamform-First barge-in, full-duplex walking + hood + TTS
//! triple-threat, hardware mic fault failover + polarity guard, and exact 16.0 ms chunk-invariant
//! WOLA latency + steady-state CPU budget) and writes a structured `spatial-scorecard.json` when
//! `QUACK_SPATIAL_SCORECARD_OUT` is set (consumed by `tools/quack-eval.py --scope spatial|voice|all`).

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
use std::path::PathBuf;
use std::time::Instant;

use audio::spatial::{
    DualMicSpatialProcessor, MicArrayHealth, SPATIAL_LATENCY_SAMPLES, SPATIAL_SAMPLE_RATE,
    SpatialConfig, SpatialTurnWindow,
};
use audio::virtual_room::{
    VirtualSpatialKitchen, db_to_linear, double_talk_correlation_and_retention,
    synth_speech_band_16k,
};
use audio::{CAPTURE_RATE, FRAME_SAMPLES};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
struct GateEntry {
    id: String,
    passed: bool,
    details: String,
    metrics: serde_json::Value,
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
#[derive(Debug, Clone, Serialize)]
struct SpatialScorecard {
    schema_version: u32,
    suite: String,
    hw_nonzero_samples: u64,
    webrtc_enabled: bool,
    gates_passed: bool,
    failed_gates: Vec<String>,
    latency_samples: usize,
    latency_ms: f64,
    cpu_ms_per_sec: f64,
    idle_aec_cpu_bypass_ok: bool,
    gates: Vec<GateEntry>,
}

struct DetRng(u64);

impl DetRng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_unit_normal(&mut self) -> f32 {
        let u1 = ((self.next_u64() >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
        let u2 = ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
        ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
    }
}

fn f32_to_i16(x: f32) -> i16 {
    (x * 32768.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn i16_slice_from_f32(xs: &[f32]) -> Vec<i16> {
    xs.iter().map(|&x| f32_to_i16(x)).collect()
}

fn rms_f32(xs: &[f32]) -> f32 {
    (xs.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / xs.len().max(1) as f64).sqrt()
        as f32
}

fn rms_dbfs_i16(xs: &[i16]) -> f32 {
    let e: f64 = xs
        .iter()
        .map(|&s| {
            let v = s as f64 / 32768.0;
            v * v
        })
        .sum::<f64>()
        / xs.len().max(1) as f64;
    if e <= 1e-12 {
        -120.0
    } else {
        (10.0 * e.log10()) as f32
    }
}

fn aligned_snr_db(clean_ref: &[i16], est: &[i16]) -> (f32, f32, f32) {
    let (corr, ret) = double_talk_correlation_and_retention(clean_ref, est);
    let r2 = (corr as f64 * corr as f64).clamp(0.0, 0.999_999);
    let snr = 10.0 * (r2 / (1.0 - r2)).log10();
    (snr as f32, corr, ret)
}

fn r3(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn scorecard_out_path() -> Option<PathBuf> {
    let raw = std::env::var("QUACK_SPATIAL_SCORECARD_OUT").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        Some(path)
    } else {
        Some(path.join("spatial-scorecard.json"))
    }
}

fn unique_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn write_scorecard_atomic(path: &PathBuf, sc: &SpatialScorecard) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
    }
    let payload =
        serde_json::to_string_pretty(sc).map_err(|e| format!("serialize scorecard: {e}"))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("spatial-scorecard.json");
    let tmp = path.with_file_name(format!(
        ".{fname}.{}.{}.tmp",
        std::process::id(),
        unique_nonce()
    ));
    std::fs::write(&tmp, payload.as_bytes())
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))?;
    Ok(())
}

fn measure_silent_playback_nonzero_samples() -> u64 {
    let wav_path = std::env::temp_dir().join(format!(
        "quack-spatial-0db-{}-{}.wav",
        std::process::id(),
        unique_nonce()
    ));
    let _ = std::fs::remove_file(&wav_path);

    let cfg = audio::AudioConfig {
        backend: audio::Backend::File {
            capture: None,
            playback: Some(wav_path.clone()),
            realtime: false,
        },
        capture_channels: 2,
        capture_channel: audio::ChannelPick::Beamform,
        period_ms: 20,
        keep_open: true,
        agc: false,
        aec: cfg!(any(feature = "webrtc", feature = "webrtc-system")),
        realtime: false,
        volume: 0.8,
        recorder: None,
        ..audio::AudioConfig::default()
    };

    let audio = audio::Audio::start(&cfg, Box::new(|_| {}))
        .expect("start Audio with zero-dB File playback backend");
    std::thread::sleep(std::time::Duration::from_millis(120));
    audio.stop();

    let mut reader = hound::WavReader::open(&wav_path).expect("open silent playback WAV");
    let mut total_samples: u64 = 0;
    let mut nonzero_samples: u64 = 0;
    for s in reader.samples::<i16>() {
        let sample = s.expect("read playback WAV sample");
        total_samples += 1;
        if sample != 0 {
            nonzero_samples += 1;
        }
    }
    let _ = std::fs::remove_file(&wav_path);
    assert!(
        total_samples > 0,
        "0 dB playback check must record at least one idle playback frame"
    );
    nonzero_samples
}

fn run_gate1_clean_and_off_axis(kitchen: &VirtualSpatialKitchen) -> GateEntry {
    let total = CAPTURE_RATE as usize * 2;
    let speech_i16 = synth_speech_band_16k(total, 0x1001, 0.55);
    let speech: Vec<f32> = speech_i16.iter().map(|&s| s as f32 / 32768.0).collect();
    let speech_rms = rms_f32(&speech);
    let eval = CAPTURE_RATE as usize / 2;

    let mut clean_corr_min = f32::INFINITY;
    let mut off_axis_gain_min = f32::INFINITY;
    let mut max_tdoa_err = 0.0f32;

    for angle_deg in [-75.0f32, -45.0, 0.0, 25.0, 50.0, 80.0] {
        let (src_l, src_r) = kitchen.place_point_source(&speech, angle_deg);
        let clean_l = i16_slice_from_f32(&src_l);
        let clean_r = i16_slice_from_f32(&src_r);
        let mut proc_clean = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut out_clean = vec![0i16; total];
        for start in (0..total).step_by(FRAME_SAMPLES) {
            proc_clean.process_stereo_16k_into(
                &clean_l[start..start + FRAME_SAMPLES],
                &clean_r[start..start + FRAME_SAMPLES],
                true,
                false,
                &mut out_clean[start..start + FRAME_SAMPLES],
            );
        }
        let (clean_corr, _) =
            double_talk_correlation_and_retention(&speech_i16[eval..], &out_clean[eval..]);
        clean_corr_min = clean_corr_min.min(clean_corr);

        let mut rng = DetRng::new(0x1100 ^ (angle_deg.to_bits() as u64));
        let noise_rms = speech_rms / db_to_linear(3.0);
        let mut noisy_l = Vec::with_capacity(total);
        let mut noisy_r = Vec::with_capacity(total);
        for i in 0..total {
            noisy_l.push(f32_to_i16(src_l[i] + rng.next_unit_normal() * noise_rms));
            noisy_r.push(f32_to_i16(src_r[i] + rng.next_unit_normal() * noise_rms));
        }
        let mut proc_noisy = DualMicSpatialProcessor::with_config(SpatialConfig::default());
        let mut out_noisy = vec![0i16; total];
        for start in (0..total).step_by(FRAME_SAMPLES) {
            proc_noisy.process_stereo_16k_into(
                &noisy_l[start..start + FRAME_SAMPLES],
                &noisy_r[start..start + FRAME_SAMPLES],
                true,
                false,
                &mut out_noisy[start..start + FRAME_SAMPLES],
            );
        }
        let (snr_left, _, _) = aligned_snr_db(&speech_i16[eval..], &noisy_l[eval..]);
        let (snr_out, _, _) = aligned_snr_db(&speech_i16[eval..], &out_noisy[eval..]);
        off_axis_gain_min = off_axis_gain_min.min(snr_out - snr_left);
        let true_tau = kitchen.tdoa_samples_for_deg(angle_deg);
        max_tdoa_err = max_tdoa_err.max((proc_noisy.last_lag_samples() - true_tau).abs());
    }

    let passed = clean_corr_min >= 0.90 && off_axis_gain_min >= 2.2 && max_tdoa_err <= 0.50;
    GateEntry {
        id: "gate1_clean_and_off_axis".to_string(),
        passed,
        details: format!(
            "clean_corr_min={clean_corr_min:.3} (>=0.90), off_axis_gain_min=+{off_axis_gain_min:.2} dB (>=+2.2), max_tdoa_err={max_tdoa_err:.2} samp (<=0.50)"
        ),
        metrics: serde_json::json!({
            "clean_corr_min": r3(clean_corr_min as f64),
            "off_axis_snr_gain_db_min": r3(off_axis_gain_min as f64),
            "max_tdoa_err_samples": r3(max_tdoa_err as f64),
        }),
    }
}

fn eval_hood_snr_gain(
    kitchen: &VirtualSpatialKitchen,
    cfg: SpatialConfig,
    input_snr_db: f32,
    vad_delay_samples: usize,
    use_ext_vad: bool,
) -> (f32, f32, f32, f32, f32, u64) {
    let idle_len = (CAPTURE_RATE as usize * 12) / 10;
    let speech_len = (CAPTURE_RATE as usize * 20) / 10;
    let total = idle_len + speech_len;

    let talker_raw = synth_speech_band_16k(speech_len, 0x2002, 0.45);
    let mut talker_full = vec![0.0f32; total];
    for (dst, &s) in talker_full[idle_len..].iter_mut().zip(talker_raw.iter()) {
        *dst = s as f32 / 32768.0;
    }
    let talker_rms = rms_f32(&talker_full[idle_len..]);
    let (talk_l, talk_r) = kitchen.place_point_source(&talker_full, 25.0);

    let hood_rms = talker_rms / db_to_linear(input_snr_db);
    let hood = kitchen.synth_range_hood(total, 0x2003 ^ input_snr_db.to_bits() as u64, hood_rms);
    let (hood_l, hood_r) = kitchen.place_point_source(&hood, -55.0);
    let mut rng = DetRng::new(0x2004);
    let self_noise = db_to_linear(-58.0);
    let mut mic_l = Vec::with_capacity(total);
    let mut mic_r = Vec::with_capacity(total);
    for i in 0..total {
        mic_l.push(f32_to_i16(
            talk_l[i] + hood_l[i] + rng.next_unit_normal() * self_noise,
        ));
        mic_r.push(f32_to_i16(
            talk_r[i] + hood_r[i] + rng.next_unit_normal() * self_noise,
        ));
    }

    let run = |c: SpatialConfig, delay: usize, ext: bool| {
        let mut proc = DualMicSpatialProcessor::with_config(c);
        let mut out = vec![0i16; total];
        for start in (0..total).step_by(FRAME_SAMPLES) {
            let ext_speech = ext && start >= idle_len + delay;
            proc.process_stereo_16k_into(
                &mic_l[start..start + FRAME_SAMPLES],
                &mic_r[start..start + FRAME_SAMPLES],
                ext_speech,
                false,
                &mut out[start..start + FRAME_SAMPLES],
            );
        }
        (out, proc)
    };

    let (out_das, _) = run(SpatialConfig::das_only(), 0, true);
    let (out_cand, proc_cand) = run(cfg, vad_delay_samples, use_ext_vad);

    let e0 = idle_len + (CAPTURE_RATE as usize * 3) / 10;
    let e1 = total - CAPTURE_RATE as usize / 10;
    let ref_slice = &talker_raw[e0 - idle_len..e1 - idle_len];
    let (snr_das, _, _) = aligned_snr_db(ref_slice, &out_das[e0..e1]);
    let (snr_cand, corr_cand, ret_cand) = aligned_snr_db(ref_slice, &out_cand[e0..e1]);
    (
        snr_cand - snr_das,
        snr_das,
        corr_cand,
        ret_cand,
        proc_cand.last_lag_samples(),
        proc_cand.rollback_count(),
    )
}

fn run_gate2_hood_mvdr_and_rollback(kitchen: &VirtualSpatialKitchen) -> GateEntry {
    run_gate2_hood_mvdr_and_rollback_with_cfg(
        kitchen,
        SpatialConfig::mvdr_only(),
        SpatialConfig::default(),
    )
}

fn run_gate2_hood_mvdr_and_rollback_with_cfg(
    kitchen: &VirtualSpatialKitchen,
    mvdr_cfg: SpatialConfig,
    full_cfg: SpatialConfig,
) -> GateEntry {
    let true_tau = kitchen.tdoa_samples_for_deg(25.0);

    let (mvdr_0db_gain, das_0db_snr, mvdr_0db_corr, mvdr_0db_ret, mvdr_0db_tdoa, _) =
        eval_hood_snr_gain(kitchen, mvdr_cfg, 0.0, 0, true);
    let (full_0db_gain, _, full_0db_corr, full_0db_ret, _, _) =
        eval_hood_snr_gain(kitchen, full_cfg, 0.0, 0, true);
    let (mvdr_n3_gain, _, _, mvdr_n3_ret, mvdr_n3_tdoa, _) =
        eval_hood_snr_gain(kitchen, mvdr_cfg, -3.0, 0, true);
    let (full_n3_gain, _, full_n3_corr, full_n3_ret, _, _) =
        eval_hood_snr_gain(kitchen, full_cfg, -3.0, 0, true);

    let mut cfg_delayed = mvdr_cfg;
    cfg_delayed.internal_onset_guard = false;
    let (rb_gain, _, rb_corr, rb_ret, _, rb_count) =
        eval_hood_snr_gain(kitchen, cfg_delayed, 0.0, FRAME_SAMPLES * 3, true);
    let rb_delta_db = rb_gain - mvdr_0db_gain;

    let (standalone_gain, _, _, standalone_ret, _, _) =
        eval_hood_snr_gain(kitchen, full_cfg, 0.0, 0, false);

    let tdoa_err = (mvdr_0db_tdoa - true_tau).abs();
    let n3_tdoa_err = (mvdr_n3_tdoa - true_tau).abs();
    let passed = mvdr_0db_gain >= 8.0
        && full_0db_gain >= 8.0
        && mvdr_0db_ret >= 0.80
        && full_0db_ret >= 0.72
        && mvdr_n3_gain >= 8.0
        && full_n3_gain >= 8.0
        && mvdr_n3_ret >= 0.80
        && full_n3_ret >= 0.72
        && tdoa_err <= 0.8
        && n3_tdoa_err <= 0.8
        && rb_count >= 1
        && rb_delta_db >= -1.0
        && rb_ret >= 0.80
        && rb_corr >= 0.85
        && standalone_gain >= 8.0
        && standalone_ret >= 0.72;

    GateEntry {
        id: "gate2_directional_hood_mvdr_and_rollback".to_string(),
        passed,
        details: format!(
            "0dB_gain=+{full_0db_gain:.2} dB (>=+8.0, corr={full_0db_corr:.3}, tdoa_err={tdoa_err:.2}), -3dB_gain=+{full_n3_gain:.2} dB (>=+8.0, corr={full_n3_corr:.3}, tdoa_err={n3_tdoa_err:.2}), rollback_delta={rb_delta_db:+.2} dB (n={rb_count}), standalone=+{standalone_gain:.2} dB"
        ),
        metrics: serde_json::json!({
            "das_control_0db_snr_db": r3(das_0db_snr as f64),
            "hood_0db_mvdr_gain_db": r3(mvdr_0db_gain as f64),
            "hood_0db_full_gain_db": r3(full_0db_gain as f64),
            "hood_0db_mvdr_corr": r3(mvdr_0db_corr as f64),
            "hood_0db_full_corr": r3(full_0db_corr as f64),
            "hood_0db_full_ret": r3(full_0db_ret as f64),
            "hood_neg3db_mvdr_gain_db": r3(mvdr_n3_gain as f64),
            "hood_neg3db_full_gain_db": r3(full_n3_gain as f64),
            "hood_neg3db_full_corr": r3(full_n3_corr as f64),
            "rollback_count": rb_count,
            "rollback_vs_oracle_delta_db": r3(rb_delta_db as f64),
            "standalone_internal_guard_gain_db": r3(standalone_gain as f64),
            "tdoa_err_samples": r3(tdoa_err as f64),
            "neg3db_tdoa_err_samples": r3(n3_tdoa_err as f64),
        }),
    }
}

fn run_gate3_reverb_cdr(kitchen: &VirtualSpatialKitchen) -> GateEntry {
    let idle_len = CAPTURE_RATE as usize;
    let speech_len = CAPTURE_RATE as usize * 2;
    let total = idle_len + speech_len;

    let talker_i16 = synth_speech_band_16k(speech_len, 0x3003, 0.55);
    let mut talker_full = vec![0.0f32; total];
    for (dst, &s) in talker_full[idle_len..].iter_mut().zip(talker_i16.iter()) {
        *dst = s as f32 / 32768.0;
    }
    let (rev_l, rev_r, direct_ref_f32) =
        kitchen.render_reverberant_source(&talker_full, 20.0, 500, 0.0, 0x3004);
    let direct_rms = rms_f32(&direct_ref_f32[idle_len..]);
    let (diff_l, diff_r) =
        kitchen.synth_diffuse_noise(total, 0x3005, direct_rms / db_to_linear(2.0));

    let mut mic_l = Vec::with_capacity(total);
    let mut mic_r = Vec::with_capacity(total);
    for i in 0..total {
        mic_l.push(f32_to_i16(rev_l[i] + diff_l[i]));
        mic_r.push(f32_to_i16(rev_r[i] + diff_r[i]));
    }
    let direct_ref_i16 = i16_slice_from_f32(&direct_ref_f32);

    let eval_cfg = |cfg: SpatialConfig| -> (f32, f32, f32, f32, f32) {
        let mut proc = DualMicSpatialProcessor::with_config(cfg);
        let mut out = vec![0i16; total];
        let mut cdr_sum = 0.0f64;
        let mut cdr_n = 0u64;
        for start in (0..total).step_by(FRAME_SAMPLES) {
            let ext_speech = start >= idle_len;
            proc.process_stereo_16k_into(
                &mic_l[start..start + FRAME_SAMPLES],
                &mic_r[start..start + FRAME_SAMPLES],
                ext_speech,
                false,
                &mut out[start..start + FRAME_SAMPLES],
            );
            cdr_sum += proc.telemetry().cdr_avg_gain as f64;
            cdr_n += 1;
        }
        let e0 = idle_len + (CAPTURE_RATE as usize * 2) / 10;
        let e1 = total - CAPTURE_RATE as usize / 10;
        let (snr, corr, ret) = aligned_snr_db(&direct_ref_i16[e0..e1], &out[e0..e1]);
        let idle_e: f64 = out[6400..15200]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / 8800.0;
        let sp_e: f64 = out[e0..e1]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / (e1 - e0) as f64;
        let seg_snr = 10.0 * ((sp_e - idle_e).max(1.0) / idle_e.max(1.0)).log10();
        (snr, corr, ret, seg_snr as f32, (cdr_sum / cdr_n.max(1) as f64) as f32)
    };

    let (_, das_corr, _, das_seg, _) = eval_cfg(SpatialConfig::das_only());
    let (_, prod_corr, prod_ret, prod_seg, prod_cdr_gain) = eval_cfg(SpatialConfig::default());
    let (_, cdr_corr, _, cdr_seg, opt_cdr_gain) = eval_cfg(SpatialConfig {
        cdr_enabled: true,
        ..SpatialConfig::default()
    });
    let cdr_snr_gain = cdr_seg - das_seg;
    // Also verify default MVDR (CDR off) does not inflate diffuse ambient noise into WakeVadGate
    // false opens at -46 dBFS (previously 9.0% with CDR on vs ~0.6% with CDR off).
    let (amb_l_f, amb_r_f) =
        kitchen.synth_diffuse_noise(CAPTURE_RATE as usize * 3, 0x3099, db_to_linear(-46.0));
    let amb_l = i16_slice_from_f32(&amb_l_f);
    let amb_r = i16_slice_from_f32(&amb_r_f);
    let mut amb_proc = DualMicSpatialProcessor::with_config(SpatialConfig::default());
    let mut amb_vad = audio::NeuralVad::new(audio::VadConfig::for_wake_gate());
    let mut amb_out = [0i16; FRAME_SAMPLES];
    let mut amb_voiced = 0usize;
    let mut amb_total = 0usize;
    for (idx, start) in (0..amb_l.len()).step_by(FRAME_SAMPLES).enumerate() {
        amb_proc.process_stereo_16k_into(
            &amb_l[start..start + FRAME_SAMPLES],
            &amb_r[start..start + FRAME_SAMPLES],
            false,
            false,
            &mut amb_out,
        );
        let upd = amb_vad.feed(&amb_out);
        if idx >= 10 {
            amb_total += 1;
            if upd.voice_active {
                amb_voiced += 1;
            }
        }
    }
    let amb_open_pct = (amb_voiced as f64 / amb_total.max(1) as f64) * 100.0;
    let passed = prod_corr >= 0.725
        && prod_corr >= cdr_corr
        && prod_ret >= 0.90
        && (prod_cdr_gain - 1.0).abs() < 1e-3
        && cdr_snr_gain >= 3.0
        && cdr_corr >= 0.72
        && (0.30..=0.98).contains(&opt_cdr_gain)
        && amb_open_pct <= 5.0;

    GateEntry {
        id: "gate3_reverberant_tiled_kitchen_cdr".to_string(),
        passed,
        details: format!(
            "default_mvdr(corr={prod_corr:.3}>=0.725>=cdr:{cdr_corr:.3}, ret={prod_ret:.3}>=0.90, cdr_gain={prod_cdr_gain:.3}, amb46_open={amb_open_pct:.1}%<=5.0%), opt_in_cdr(gain=+{cdr_snr_gain:.2} dB>=+3.0, das={das_corr:.3})"
        ),
        metrics: serde_json::json!({
            "das_control_seg_snr_db": r3(das_seg as f64),
            "default_mvdr_seg_snr_db": r3(prod_seg as f64),
            "cdr_snr_gain_over_das_db": r3(cdr_snr_gain as f64),
            "reverb_corr": r3(prod_corr as f64),
            "reverb_ret": r3(prod_ret as f64),
            "cdr_avg_gain": r3(prod_cdr_gain as f64),
            "opt_in_cdr_avg_gain": r3(opt_cdr_gain as f64),
            "ambient_neg46_wake_vad_open_pct": r3(amb_open_pct),
        }),
    }
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn run_gate4_barge_in_aec3_first_vs_das(kitchen: &VirtualSpatialKitchen) -> (GateEntry, bool) {
    use audio::{Aec3, AecRefBus, Decimator48To16};
    use audio::virtual_room::erle_db;

    let total_16k = (CAPTURE_RATE as usize * 45) / 10;
    let dt_start = (CAPTURE_RATE as usize * 25) / 10;
    let erle_start = (CAPTURE_RATE as usize * 15) / 10;
    let dt_len = total_16k - dt_start;

    let bus = AecRefBus::new(48_000);
    let mut aec_l = Aec3::new(CAPTURE_RATE).expect("init aec_l");
    let mut aec_r = Aec3::new(CAPTURE_RATE).expect("init aec_r");
    let mut idle_l = vec![123i16; FRAME_SAMPLES];
    let mut idle_r = vec![-456i16; FRAME_SAMPLES];
    let ran_idle =
        Aec3::process_stereo_if_active(&mut aec_l, &mut aec_r, &mut idle_l, &mut idle_r, &bus)
            .expect("idle stereo AEC3");
    let idle_bypass_ok = !ran_idle && idle_l[0] == 123 && idle_r[0] == -456;

    let far_seed_16k = synth_speech_band_16k(total_16k, 0xA210, 0.75);
    let mut far_48k_stereo = Vec::with_capacity(total_16k * 3 * 2);
    for i in 0..total_16k {
        let s0 = far_seed_16k[i] as f32;
        let s1 = far_seed_16k.get(i + 1).copied().unwrap_or(far_seed_16k[i]) as f32;
        for k in 0..3 {
            let frac = k as f32 / 3.0;
            let s = (s0 + frac * (s1 - s0)).round().clamp(-32768.0, 32767.0) as i16;
            far_48k_stereo.push(s);
            far_48k_stereo.push(s);
        }
    }
    let mut play_dec = Decimator48To16::new(48_000);
    let mut ref_dec_mirror = Decimator48To16::new(48_000);
    let mut far_16k = Vec::with_capacity(total_16k);
    ref_dec_mirror.push_interleaved_channel_i16(&far_48k_stereo, 2, 0, &mut far_16k);
    far_16k.truncate(total_16k);

    let (echo_l, echo_r) = kitchen.render_asymmetric_speaker_echo(&far_16k, 250, 0x4002);
    let echo_rms = rms_f32(&echo_l[dt_start..]);

    let near_raw = synth_speech_band_16k(dt_len, 0xBEEF_9901, 0.75);
    let near_unit_rms = (near_raw
        .iter()
        .map(|&s| (s as f64 / 32768.0).powi(2))
        .sum::<f64>()
        / dt_len as f64)
        .sqrt() as f32;
    let near_scale = echo_rms / near_unit_rms.max(1e-6);
    let mut near_full = vec![0.0f32; total_16k];
    for (dst, &s) in near_full[dt_start..].iter_mut().zip(near_raw.iter()) {
        *dst = (s as f32 / 32768.0) * near_scale;
    }
    let (near_l, near_r) = kitchen.place_point_source(&near_full, -45.0);
    let near_ref_i16 = i16_slice_from_f32(&near_full);

    let mut rng = DetRng::new(0x4004);
    let floor = db_to_linear(-58.0);
    let mut mic_l_all = Vec::with_capacity(total_16k);
    let mut mic_r_all = Vec::with_capacity(total_16k);
    for i in 0..total_16k {
        mic_l_all.push(f32_to_i16(
            echo_l[i] + near_l[i] + rng.next_unit_normal() * floor,
        ));
        mic_r_all.push(f32_to_i16(
            echo_r[i] + near_r[i] + rng.next_unit_normal() * floor,
        ));
    }
    let mic_echo_avg: Vec<i16> = mic_l_all
        .iter()
        .zip(mic_r_all.iter())
        .map(|(&l, &r)| ((l as i32 + r as i32) >> 1) as i16)
        .collect();

    let mut spatial = DualMicSpatialProcessor::with_config(SpatialConfig::default());
    let mut spatial_win: Option<SpatialTurnWindow> = None;
    let mut out_all = Vec::with_capacity(total_16k);
    let mut dt_tdoas = Vec::new();
    let mut frame_l = [0i16; FRAME_SAMPLES];
    let mut frame_r = [0i16; FRAME_SAMPLES];
    let mut frame_out = [0i16; FRAME_SAMPLES];

    for (period, start) in (0..total_16k).step_by(FRAME_SAMPLES).enumerate() {
        let p48_start = period * (FRAME_SAMPLES * 3 * 2);
        let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
        bus.push_playback(
            &far_48k_stereo[p48_start..p48_end],
            2,
            true,
            Some(1920),
            &mut play_dec,
        );
        frame_l.copy_from_slice(&mic_l_all[start..start + FRAME_SAMPLES]);
        frame_r.copy_from_slice(&mic_r_all[start..start + FRAME_SAMPLES]);
        let aec_active =
            Aec3::process_stereo_if_active(&mut aec_l, &mut aec_r, &mut frame_l, &mut frame_r, &bus)
                .expect("stereo AEC3");
        spatial.process_stereo_16k_into(
            &frame_l,
            &frame_r,
            start >= dt_start,
            aec_active,
            &mut frame_out,
        );
        let telem = spatial.telemetry();
        match &mut spatial_win {
            Some(w) => w.observe(telem),
            None => spatial_win = Some(SpatialTurnWindow::from_telemetry(telem)),
        }
        out_all.extend_from_slice(&frame_out);
        if start >= dt_start + CAPTURE_RATE as usize / 2 {
            dt_tdoas.push(spatial.last_lag_samples());
        }
    }
    let dt_win = spatial_win.expect("gate4 spatial turn window");
    let dt_telemetry_clean_ok = dt_win.aec_active_any
        && dt_win.latest.cap_ch0_rms_dbfs.is_finite()
        && dt_win.latest.cap_ch1_rms_dbfs.is_finite()
        && dt_win.latest.out_rms_dbfs.is_finite()
        && dt_win.max_cap_ch0_peak.is_finite()
        && dt_win.max_cap_ch1_peak.is_finite()
        && dt_win.max_out_peak.is_finite()
        && dt_win.max_cap_imbalance_db.is_finite()
        && dt_win.latest.cap_ch0_clip_samples == 0
        && dt_win.latest.cap_ch1_clip_samples == 0
        && dt_win.latest.post_clip_samples == 0;

    let erle = erle_db(&mic_echo_avg[erle_start..dt_start], &out_all[erle_start..dt_start]);
    let (near_corr, near_ret) =
        double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &out_all[dt_start..]);
    let mean_dt_tdoa = dt_tdoas.iter().sum::<f32>() / dt_tdoas.len().max(1) as f32;
    let true_human_tdoa = kitchen.tdoa_samples_for_deg(-45.0);
    let human_tdoa_err = (mean_dt_tdoa - true_human_tdoa).abs();
    let max_tdoa_jump = dt_tdoas
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);

    // Negative control: legacy Beamform-First (pure DAS before mono AEC3).
    let bus_legacy = AecRefBus::new(48_000);
    let mut play_dec_legacy = Decimator48To16::new(48_000);
    let mut aec_legacy = Aec3::new(CAPTURE_RATE).expect("init legacy aec");
    let mut spatial_legacy = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
    let mut legacy_out = Vec::with_capacity(total_16k);
    let mut legacy_echo_tdoas = Vec::new();
    for (period, start) in (0..total_16k).step_by(FRAME_SAMPLES).enumerate() {
        let p48_start = period * (FRAME_SAMPLES * 3 * 2);
        let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
        bus_legacy.push_playback(
            &far_48k_stereo[p48_start..p48_end],
            2,
            true,
            Some(1920),
            &mut play_dec_legacy,
        );
        frame_l.copy_from_slice(&mic_l_all[start..start + FRAME_SAMPLES]);
        frame_r.copy_from_slice(&mic_r_all[start..start + FRAME_SAMPLES]);
        spatial_legacy.process_stereo_16k_into(
            &frame_l,
            &frame_r,
            start >= dt_start,
            false,
            &mut frame_out,
        );
        if start >= erle_start && start < dt_start {
            legacy_echo_tdoas.push(spatial_legacy.last_lag_samples());
        }
        aec_legacy
            .process_if_active(&mut frame_out, &bus_legacy)
            .expect("legacy aec");
        legacy_out.extend_from_slice(&frame_out);
    }
    let legacy_erle =
        erle_db(&mic_echo_avg[erle_start..dt_start], &legacy_out[erle_start..dt_start]);
    let (legacy_corr, legacy_ret) =
        double_talk_correlation_and_retention(&near_ref_i16[dt_start..], &legacy_out[dt_start..]);
    let legacy_echo_tdoa =
        legacy_echo_tdoas.iter().sum::<f32>() / legacy_echo_tdoas.len().max(1) as f32;

    let speaker_lag = kitchen.speaker_lag_samples();
    let passed = idle_bypass_ok
        && erle >= 20.0
        && near_corr >= 0.70
        && human_tdoa_err <= 1.2
        && max_tdoa_jump < 2.5
        && near_corr > legacy_corr
        && legacy_echo_tdoa >= 2.0
        && (legacy_echo_tdoa - speaker_lag).abs() <= 1.5
        && dt_telemetry_clean_ok;

    (
        GateEntry {
            id: "gate4_barge_in_aec3_first_vs_das".to_string(),
            passed,
            details: format!(
                "ERLE={erle:.2} dB (>=20.0), near_corr={near_corr:.3} (>=0.70 vs legacy={legacy_corr:.3}), human_tdoa={mean_dt_tdoa:.2} (err={human_tdoa_err:.2}<=1.2), max_jump={max_tdoa_jump:.2} (<2.5), legacy_speaker_pull={legacy_echo_tdoa:+.2}, telemetry_clean={dt_telemetry_clean_ok}"
            ),
            metrics: serde_json::json!({
                "idle_aec_cpu_bypass_ok": idle_bypass_ok,
                "aec3_first_erle_db": r3(erle as f64),
                "aec3_first_near_corr": r3(near_corr as f64),
                "aec3_first_near_ret": r3(near_ret as f64),
                "human_tdoa_samples": r3(mean_dt_tdoa as f64),
                "human_tdoa_err_samples": r3(human_tdoa_err as f64),
                "max_tdoa_jump_samples": r3(max_tdoa_jump as f64),
                "legacy_das_erle_db": r3(legacy_erle as f64),
                "legacy_das_near_corr": r3(legacy_corr as f64),
                "legacy_das_near_ret": r3(legacy_ret as f64),
                "legacy_das_playback_tdoa": r3(legacy_echo_tdoa as f64),
                "barge_in_telemetry_clean_ok": dt_telemetry_clean_ok,
                "barge_in_cap_ch0_clips": dt_win.latest.cap_ch0_clip_samples,
                "barge_in_cap_ch1_clips": dt_win.latest.cap_ch1_clip_samples,
                "barge_in_post_clips": dt_win.latest.post_clip_samples,
                "barge_in_max_out_peak": r3(dt_win.max_out_peak as f64),
            }),
        },
        idle_bypass_ok,
    )
}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
fn run_gate4_barge_in_aec3_first_vs_das(_kitchen: &VirtualSpatialKitchen) -> (GateEntry, bool) {
    (
        GateEntry {
            id: "gate4_barge_in_aec3_first_vs_das".to_string(),
            passed: false,
            details: "webrtc feature not enabled; build with --features webrtc-system".to_string(),
            metrics: serde_json::json!({ "webrtc_enabled": false }),
        },
        false,
    )
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn run_gate4b_full_duplex_walking_triple_threat(kitchen: &VirtualSpatialKitchen) -> GateEntry {
    run_gate4b_variant(kitchen, "gate4b_full_duplex_walking_triple_threat", 25.0, 250, 0.65, 0.04)
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn run_gate4b_variant(
    kitchen: &VirtualSpatialKitchen,
    gate_id: &str,
    barge_azimuth_deg: f32,
    echo_rt60_ms: u32,
    min_corr: f32,
    min_corr_margin: f32,
) -> GateEntry {
    use audio::{Aec3, AecRefBus, Decimator48To16};
    use audio::virtual_room::erle_db;

    let sr = CAPTURE_RATE as usize;
    let idle_end = sr * 3 / 2;
    let walk1_end = sr * 4;
    let walk2_end = sr * 13 / 2;
    let tts_only_end = sr * 19 / 2;
    let total = sr * 12;

    let tts_len = total - walk2_end;
    let far_raw = synth_speech_band_16k(tts_len, 0xA210, 0.75);
    let mut far_48k_stereo = vec![0i16; total * 3 * 2];
    for i in 0..tts_len {
        let s0 = far_raw[i] as f32;
        let s1 = far_raw[(i + 1).min(tts_len - 1)] as f32;
        let base = (walk2_end + i) * 3 * 2;
        for k in 0..3 {
            let frac = k as f32 / 3.0;
            let v = ((1.0 - frac) * s0 + frac * s1)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            far_48k_stereo[base + k * 2] = v;
            far_48k_stereo[base + k * 2 + 1] = v;
        }
    }
    let mut ref_dec = Decimator48To16::new(48_000);
    let mut far_16k = Vec::with_capacity(total);
    for chunk in far_48k_stereo.chunks_exact(FRAME_SAMPLES * 3 * 2) {
        ref_dec.push_interleaved_channel_i16(chunk, 2, 0, &mut far_16k);
    }

    let (echo_l, echo_r) = kitchen.render_asymmetric_speaker_echo(&far_16k, echo_rt60_ms, 0x4B_0002);
    let echo_rms = rms_f32(&echo_l[walk2_end..tts_only_end]);

    let speech_a_i16 = synth_speech_band_16k(walk1_end - idle_end, 0x4B_1001, 0.14);
    let speech_b_i16 = synth_speech_band_16k(walk2_end - walk1_end, 0x4B_2002, 0.14);
    let barge_raw = synth_speech_band_16k(total - tts_only_end, 0xBEEF_9901, 0.75);
    let speech_a: Vec<f32> = speech_a_i16.iter().map(|&s| s as f32 / 32768.0).collect();
    let speech_b: Vec<f32> = speech_b_i16.iter().map(|&s| s as f32 / 32768.0).collect();
    let barge_unit: Vec<f32> = barge_raw.iter().map(|&s| s as f32 / 32768.0).collect();
    let barge_scale = echo_rms / rms_f32(&barge_unit).max(1e-6);
    let barge_f32: Vec<f32> = barge_unit.iter().map(|&x| x * barge_scale).collect();
    let barge_speech = i16_slice_from_f32(&barge_f32);

    let speech_rms = rms_f32(&speech_a);
    let hood_mono = kitchen.synth_range_hood(total, 0x4B_9001, speech_rms);
    let (hood_l, hood_r) = kitchen.place_point_source(&hood_mono, -55.0);

    let mut near_l = vec![0.0f32; total];
    let mut near_r = vec![0.0f32; total];
    let mut near_ref = vec![0i16; total];
    let (sa_l, sa_r) = kitchen.place_point_source(&speech_a, -20.0);
    for i in 0..speech_a.len() {
        near_l[idle_end + i] = sa_l[i];
        near_r[idle_end + i] = sa_r[i];
        near_ref[idle_end + i] = speech_a_i16[i];
    }
    let (sb_l, sb_r) = kitchen.place_point_source(&speech_b, 45.0);
    for i in 0..speech_b.len() {
        near_l[walk1_end + i] = sb_l[i];
        near_r[walk1_end + i] = sb_r[i];
        near_ref[walk1_end + i] = speech_b_i16[i];
    }
    let (bi_l, bi_r) = kitchen.place_point_source(&barge_f32, barge_azimuth_deg);
    for i in 0..barge_f32.len() {
        near_l[tts_only_end + i] = bi_l[i];
        near_r[tts_only_end + i] = bi_r[i];
        near_ref[tts_only_end + i] = barge_speech[i];
    }

    let mut rng = DetRng::new(0x4B_F100);
    let floor = db_to_linear(-56.0);
    let mut mic_l = Vec::with_capacity(total);
    let mut mic_r = Vec::with_capacity(total);
    for i in 0..total {
        mic_l.push(f32_to_i16(
            hood_l[i] + near_l[i] + echo_l[i] + rng.next_unit_normal() * floor,
        ));
        mic_r.push(f32_to_i16(
            hood_r[i] + near_r[i] + echo_r[i] + rng.next_unit_normal() * floor,
        ));
    }

    let bus = AecRefBus::new(48_000);
    let mut play_dec = Decimator48To16::new(48_000);
    let mut aec_l = Aec3::new(CAPTURE_RATE).expect("init aec_l");
    let mut aec_r = Aec3::new(CAPTURE_RATE).expect("init aec_r");
    let mut spatial = DualMicSpatialProcessor::with_config(SpatialConfig::default());
    let mut das = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());

    let mut aec_l_all = Vec::with_capacity(total);
    let mut out_all = Vec::with_capacity(total);
    let mut das_all = Vec::with_capacity(total);
    let mut tdoa_turn1 = Vec::new();
    let mut tdoa_turn2 = Vec::new();
    let mut tdoa_barge = Vec::new();
    let mut frame_l = [0i16; FRAME_SAMPLES];
    let mut frame_r = [0i16; FRAME_SAMPLES];
    let mut frame_out = [0i16; FRAME_SAMPLES];
    let mut frame_das = [0i16; FRAME_SAMPLES];

    for (period, start) in (0..total).step_by(FRAME_SAMPLES).enumerate() {
        if start >= walk2_end {
            let p48_start = period * (FRAME_SAMPLES * 3 * 2);
            let p48_end = p48_start + FRAME_SAMPLES * 3 * 2;
            bus.push_playback(
                &far_48k_stereo[p48_start..p48_end],
                2,
                true,
                Some(1920),
                &mut play_dec,
            );
        }
        frame_l.copy_from_slice(&mic_l[start..start + FRAME_SAMPLES]);
        frame_r.copy_from_slice(&mic_r[start..start + FRAME_SAMPLES]);
        let aec_active =
            Aec3::process_stereo_if_active(&mut aec_l, &mut aec_r, &mut frame_l, &mut frame_r, &bus)
                .expect("stereo AEC3");
        aec_l_all.extend_from_slice(&frame_l);

        let ext_speech = (start >= idle_end && start < walk2_end) || start >= tts_only_end;
        spatial.process_stereo_16k_into(&frame_l, &frame_r, ext_speech, aec_active, &mut frame_out);
        das.process_stereo_16k_into(&frame_l, &frame_r, ext_speech, aec_active, &mut frame_das);
        out_all.extend_from_slice(&frame_out);
        das_all.extend_from_slice(&frame_das);

        if start >= idle_end + sr / 2 && start < walk1_end {
            tdoa_turn1.push(spatial.last_lag_samples());
        } else if start >= walk1_end + sr / 2 && start < walk2_end {
            tdoa_turn2.push(spatial.last_lag_samples());
        } else if start >= tts_only_end + sr / 2 {
            tdoa_barge.push(spatial.last_lag_samples());
        }
    }

    let (snr_das_1, _, _) =
        aligned_snr_db(&near_ref[idle_end..walk1_end], &das_all[idle_end..walk1_end]);
    let (snr_sp_1, corr_sp_1, _) =
        aligned_snr_db(&near_ref[idle_end..walk1_end], &out_all[idle_end..walk1_end]);
    let (snr_das_2, _, _) =
        aligned_snr_db(&near_ref[walk1_end..walk2_end], &das_all[walk1_end..walk2_end]);
    let (snr_sp_2, corr_sp_2, _) =
        aligned_snr_db(&near_ref[walk1_end..walk2_end], &out_all[walk1_end..walk2_end]);
    let (aec_l_barge_corr, aec_l_barge_ret) =
        double_talk_correlation_and_retention(&near_ref[tts_only_end..], &aec_l_all[tts_only_end..]);
    let erle_l =
        erle_db(&mic_l[walk2_end + sr..tts_only_end], &aec_l_all[walk2_end + sr..tts_only_end]);
    let (sp_barge_corr, sp_barge_ret) =
        double_talk_correlation_and_retention(&near_ref[tts_only_end..], &out_all[tts_only_end..]);

    let mean = |xs: &[f32]| xs.iter().sum::<f32>() / xs.len().max(1) as f32;
    let t1_err = (mean(&tdoa_turn1) - kitchen.tdoa_samples_for_deg(-20.0)).abs();
    let t2_err = (mean(&tdoa_turn2) - kitchen.tdoa_samples_for_deg(45.0)).abs();
    let tb_err = (mean(&tdoa_barge) - kitchen.tdoa_samples_for_deg(barge_azimuth_deg)).abs();

    let turn1_gain = snr_sp_1 - snr_das_1;
    let walk_gain = snr_sp_2 - snr_das_2;
    let passed = turn1_gain >= 10.0
        && corr_sp_1 >= 0.90
        && t1_err <= 1.0
        && walk_gain >= 10.0
        && corr_sp_2 >= 0.90
        && t2_err <= 1.0
        && erle_l >= 18.0
        && sp_barge_corr >= min_corr
        && sp_barge_corr > aec_l_barge_corr + min_corr_margin
        && sp_barge_ret >= 0.35
        && sp_barge_ret > aec_l_barge_ret
        && tb_err <= 1.0;

    GateEntry {
        id: gate_id.to_string(),
        passed,
        details: format!(
            "turn1=+{turn1_gain:.2} dB (err={t1_err:.2}), walk=+{walk_gain:.2} dB (err={t2_err:.2}), triple_erle={erle_l:.2} dB, corr={sp_barge_corr:.3} (vs single_aec3={aec_l_barge_corr:.3}), ret={sp_barge_ret:.3}"
        ),
        metrics: serde_json::json!({
            "turn1_gain_over_das_db": r3(turn1_gain as f64),
            "turn1_corr": r3(corr_sp_1 as f64),
            "turn1_tdoa_err_samples": r3(t1_err as f64),
            "walk_gain_over_das_db": r3(walk_gain as f64),
            "walk_corr": r3(corr_sp_2 as f64),
            "walk_tdoa_err_samples": r3(t2_err as f64),
            "triple_threat_erle_l_db": r3(erle_l as f64),
            "triple_threat_corr": r3(sp_barge_corr as f64),
            "single_aec3_corr": r3(aec_l_barge_corr as f64),
            "triple_threat_ret": r3(sp_barge_ret as f64),
            "single_aec3_ret": r3(aec_l_barge_ret as f64),
            "triple_threat_tdoa_err_samples": r3(tb_err as f64),
        }),
    }
}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
fn run_gate4b_full_duplex_walking_triple_threat(_kitchen: &VirtualSpatialKitchen) -> GateEntry {
    GateEntry {
        id: "gate4b_full_duplex_walking_triple_threat".to_string(),
        passed: false,
        details: "webrtc feature not enabled; build with --features webrtc-system".to_string(),
        metrics: serde_json::json!({ "webrtc_enabled": false }),
    }
}

fn run_gate5_fault_failover_and_polarity() -> GateEntry {
    use audio::Decimator48To16;

    // 5a. Dead right mic (800 ms sustained fault > 500 ms persistence) -> LeftFallback.
    let tone: Vec<i16> = (0..FRAME_SAMPLES * 45)
        .map(|i| ((2.0 * std::f32::consts::PI * 750.0 * i as f32 / 16_000.0).sin() * 8_000.0) as i16)
        .collect();
    let zeros = vec![0i16; FRAME_SAMPLES];
    let mut proc = DualMicSpatialProcessor::new();
    let mut out = [0i16; FRAME_SAMPLES];
    for frame in tone.chunks_exact(FRAME_SAMPLES) {
        proc.process_stereo_16k_into(frame, &zeros, true, false, &mut out);
    }
    let dead_telem = proc.telemetry();
    let dead_mic_ok = proc.health() == MicArrayHealth::LeftFallback
        && rms_dbfs_i16(&out) > -25.0
        && dead_telem.cap_ch0_rms_dbfs > -25.0
        && dead_telem.cap_ch1_rms_dbfs <= -115.0
        && dead_telem.cap_ch0_clip_samples == 0
        && dead_telem.cap_ch1_clip_samples == 0;

    // 5b. Direct RightFallback -> LeftFallback switch without getting stuck on dead channel.
    let mut proc_sw = DualMicSpatialProcessor::new();
    let railed = vec![32_767i16; FRAME_SAMPLES];
    for frame in tone.chunks_exact(FRAME_SAMPLES) {
        proc_sw.process_stereo_16k_into(&railed, frame, true, false, &mut out);
    }
    let reached_right_fb = proc_sw.health() == MicArrayHealth::RightFallback;
    for frame in tone.chunks_exact(FRAME_SAMPLES) {
        proc_sw.process_stereo_16k_into(frame, &zeros, true, false, &mut out);
    }
    let direct_lr_switch_ok = reached_right_fb
        && proc_sw.health() == MicArrayHealth::LeftFallback
        && rms_dbfs_i16(&out) > -25.0;

    // 5c. Raw 48 kHz Nyquist alternating rail clip (attenuated by 63-tap Kaiser FIR) -> RightFallback.
    let mut dec_l = Decimator48To16::new(48_000);
    let mut dec_r = Decimator48To16::new(48_000);
    let mut proc_nyq = DualMicSpatialProcessor::new();
    let mut acc_l = Vec::new();
    let mut acc_r = Vec::new();
    let mut buf48 = vec![0i16; 960 * 2];
    for period in 0..45 {
        let mut raw_c0 = 0usize;
        let mut raw_c1 = 0usize;
        for i in 0..960 {
            let n = period * 960 + i;
            let s0 = if n % 2 == 0 { 32_767i16 } else { -32_768i16 };
            let s1 =
                ((2.0 * std::f32::consts::PI * 700.0 * n as f32 / 48_000.0).sin() * 8_000.0) as i16;
            if s0.unsigned_abs() >= 32_760 {
                raw_c0 += 1;
            }
            if s1.unsigned_abs() >= 32_760 {
                raw_c1 += 1;
            }
            buf48[i * 2] = s0;
            buf48[i * 2 + 1] = s1;
        }
        dec_l.push_interleaved_channel_i16(&buf48, 2, 0, &mut acc_l);
        dec_r.push_interleaved_channel_i16(&buf48, 2, 1, &mut acc_r);
        while acc_l.len() >= FRAME_SAMPLES && acc_r.len() >= FRAME_SAMPLES {
            proc_nyq.note_raw_clip_counts(raw_c0, raw_c1, 960);
            proc_nyq.process_stereo_16k_into(
                &acc_l[..FRAME_SAMPLES],
                &acc_r[..FRAME_SAMPLES],
                true,
                false,
                &mut out,
            );
            acc_l.drain(..FRAME_SAMPLES);
            acc_r.drain(..FRAME_SAMPLES);
        }
    }
    let nyq_telem = proc_nyq.telemetry();
    let raw_48k_nyquist_clip_ok = proc_nyq.health() == MicArrayHealth::RightFallback
        && rms_dbfs_i16(&out) > -25.0
        && nyq_telem.cap_ch0_clip_samples >= 960 * 35
        && nyq_telem.cap_ch1_clip_samples == 0
        && nyq_telem.cap_ch0_peak >= 0.999;

    // 5d. Narrowband inverted polarity (8-bin tone cluster negated on ch1) -> warning + no sidelobe snap.
    let mut proc_pol = DualMicSpatialProcessor::new();
    let mut l_pol = vec![0i16; FRAME_SAMPLES * 45];
    let mut r_pol = vec![0i16; FRAME_SAMPLES * 45];
    for i in 0..l_pol.len() {
        let mut s = 0.0f32;
        for b in 16..=23 {
            let hz = b as f32 * (SPATIAL_SAMPLE_RATE as f32 / 256.0);
            s += (2.0 * std::f32::consts::PI * hz * i as f32 / SPATIAL_SAMPLE_RATE as f32
                + b as f32 * 0.37)
                .sin();
        }
        let v = (s * 1_800.0).round().clamp(-32768.0, 32767.0) as i16;
        l_pol[i] = v;
        r_pol[i] = v.saturating_neg();
    }
    for (fl, fr) in l_pol
        .chunks_exact(FRAME_SAMPLES)
        .zip(r_pol.chunks_exact(FRAME_SAMPLES))
    {
        proc_pol.process_stereo_16k_into(fl, fr, true, false, &mut out);
    }
    let narrowband_polarity_guard_ok =
        proc_pol.inverted_polarity_suspected() && proc_pol.last_lag_samples().abs() < 1.0;

    // 5e. Acoustic distortion/imbalance telemetry evidence: dual-mic overload clipping (stays
    //     DualSteered so single-mic failover alone would miss it) + 15 dB partial mic occlusion.
    let mut proc_dual_clip = DualMicSpatialProcessor::new();
    let mut clip_l = [0i16; FRAME_SAMPLES];
    let mut clip_r = [0i16; FRAME_SAMPLES];
    for blk in 0..10 {
        for i in 0..FRAME_SAMPLES {
            let n = (blk * FRAME_SAMPLES + i) as f32;
            let v = f32_to_i16(2.0 * (2.0 * std::f32::consts::PI * 620.0 * n / 16_000.0).sin());
            clip_l[i] = v;
            clip_r[i] = v;
        }
        proc_dual_clip.process_stereo_16k_into(&clip_l, &clip_r, true, false, &mut out);
    }
    let dual_clip_telem = proc_dual_clip.telemetry();

    let mut proc_imb = DualMicSpatialProcessor::new();
    let mut imb_win: Option<SpatialTurnWindow> = None;
    let atten_15db = db_to_linear(-15.0);
    for frame in tone.chunks_exact(FRAME_SAMPLES).take(20) {
        let right_att: Vec<i16> = frame
            .iter()
            .map(|&s| ((s as f32) * atten_15db).round() as i16)
            .collect();
        proc_imb.process_stereo_16k_into(frame, &right_att, true, false, &mut out);
        let t = proc_imb.telemetry();
        match &mut imb_win {
            Some(w) => w.observe(t),
            None => imb_win = Some(SpatialTurnWindow::from_telemetry(t)),
        }
    }
    let imb_w = imb_win.expect("imbalance window");
    let acoustic_telemetry_evidence_ok = dual_clip_telem.health == MicArrayHealth::DualSteered
        && dual_clip_telem.cap_ch0_clip_samples > 500
        && dual_clip_telem.cap_ch1_clip_samples > 500
        && dual_clip_telem.cap_ch0_peak >= 0.999
        && dual_clip_telem.cap_ch1_peak >= 0.999
        && imb_w.latest.health == MicArrayHealth::DualSteered
        && (13.0..=17.0).contains(&imb_w.max_cap_imbalance_db)
        && imb_w.latest.cap_ch0_clip_samples == 0
        && imb_w.latest.cap_ch1_clip_samples == 0
        && imb_w.latest.post_clip_samples == 0;

    let passed = dead_mic_ok
        && direct_lr_switch_ok
        && raw_48k_nyquist_clip_ok
        && narrowband_polarity_guard_ok
        && acoustic_telemetry_evidence_ok;
    GateEntry {
        id: "gate5_fault_failover_and_polarity".to_string(),
        passed,
        details: format!(
            "dead_mic={dead_mic_ok}, direct_lr_switch={direct_lr_switch_ok}, raw_48k_nyquist_clip={raw_48k_nyquist_clip_ok}, polarity_guard={narrowband_polarity_guard_ok}, acoustic_telemetry={acoustic_telemetry_evidence_ok}"
        ),
        metrics: serde_json::json!({
            "dead_mic_ok": dead_mic_ok,
            "direct_lr_switch_ok": direct_lr_switch_ok,
            "raw_48k_nyquist_clip_ok": raw_48k_nyquist_clip_ok,
            "narrowband_polarity_guard_ok": narrowband_polarity_guard_ok,
            "acoustic_telemetry_evidence_ok": acoustic_telemetry_evidence_ok,
            "dual_clip_ch0_samples": dual_clip_telem.cap_ch0_clip_samples,
            "dual_clip_ch1_samples": dual_clip_telem.cap_ch1_clip_samples,
            "partial_occlusion_imbalance_db": r3(imb_w.max_cap_imbalance_db as f64),
        }),
    }
}

fn run_gate6_latency_and_cpu() -> (GateEntry, usize, f64, f64) {
    let latency_samples = DualMicSpatialProcessor::new().algorithmic_latency_samples();
    let latency_ms = (latency_samples as f64 / SPATIAL_SAMPLE_RATE as f64) * 1000.0;

    // Empirical WOLA group-delay proof via unit impulse on a silent frame.
    const IMP_IDX: usize = 128;
    let mut imp_proc = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
    let mut imp_in = [0i16; 1024];
    imp_in[IMP_IDX] = 16_000;
    let mut imp_out = [0i16; 1024];
    imp_proc.process_stereo_16k_into(&imp_in, &imp_in, true, false, &mut imp_out);
    let (peak_idx, peak_val) = imp_out
        .iter()
        .enumerate()
        .max_by_key(|&(_, &s)| s.unsigned_abs())
        .map(|(i, &s)| (i, s.abs()))
        .unwrap_or((0, 0));
    let measured_latency_samples = peak_idx.saturating_sub(IMP_IDX);
    let measured_impulse_delay_ok =
        peak_val > 1_000 && measured_latency_samples == SPATIAL_LATENCY_SAMPLES;

    // Chunk-invariance proof across arbitrary non-hop-aligned chunk sizes.
    let total = 2048usize;
    let sig = synth_speech_band_16k(total, 0x6060, 0.50);
    let run_chunks = |chunk_sz: usize| -> Vec<i16> {
        let mut p = DualMicSpatialProcessor::with_config(SpatialConfig::das_only());
        let mut out = vec![0i16; total];
        let mut pos = 0;
        while pos < total {
            let n = chunk_sz.min(total - pos);
            p.process_stereo_16k_into(
                &sig[pos..pos + n],
                &sig[pos..pos + n],
                true,
                false,
                &mut out[pos..pos + n],
            );
            pos += n;
        }
        out
    };
    let baseline = run_chunks(FRAME_SAMPLES);
    let chunk_invariant_ok = [1usize, 17, 64, 160, 320, 513]
        .into_iter()
        .all(|c| run_chunks(c) == baseline);

    // Steady-state throughput for 1.0 s (50 x 20 ms frames).
    let left = synth_speech_band_16k(FRAME_SAMPLES, 0x6001, 0.5);
    let right = synth_speech_band_16k(FRAME_SAMPLES, 0x6002, 0.5);
    let mut out = [0i16; FRAME_SAMPLES];
    let mut proc = DualMicSpatialProcessor::new();
    let t0 = Instant::now();
    for _ in 0..50 {
        proc.process_stereo_16k_into(&left, &right, false, false, &mut out);
    }
    let cpu_ms_per_sec = t0.elapsed().as_secs_f64() * 1000.0;

    let passed = latency_samples == SPATIAL_LATENCY_SAMPLES
        && latency_samples == 256
        && measured_impulse_delay_ok
        && latency_ms <= 16.0
        && chunk_invariant_ok
        && cpu_ms_per_sec < 500.0;

    (
        GateEntry {
            id: "gate6_latency_chunk_invariance_and_cpu".to_string(),
            passed,
            details: format!(
                "latency={latency_samples} samp (measured={measured_latency_samples}, {latency_ms:.1} ms <=16.0), chunk_invariant={chunk_invariant_ok}, cpu={cpu_ms_per_sec:.2} ms/s (<500.0)"
            ),
            metrics: serde_json::json!({
                "latency_samples": latency_samples,
                "measured_impulse_latency_samples": measured_latency_samples,
                "latency_ms": r3(latency_ms),
                "chunk_invariant_ok": chunk_invariant_ok,
                "cpu_ms_per_sec": r3(cpu_ms_per_sec),
            }),
        },
        latency_samples,
        latency_ms,
        cpu_ms_per_sec,
    )
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
#[test]
fn spatial_eval_scorecard_writes_verified_json() {
    let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
    let parametric_kitchen = VirtualSpatialKitchen::thinksmart_parametric_reference();
    let webrtc_enabled = true;
    let hw_nonzero_samples = measure_silent_playback_nonzero_samples();

    let g1 = run_gate1_clean_and_off_axis(&kitchen);
    let g2 = run_gate2_hood_mvdr_and_rollback(&kitchen);
    let g3 = run_gate3_reverb_cdr(&kitchen);
    let (g4, idle_aec_cpu_bypass_ok) = run_gate4_barge_in_aec3_first_vs_das(&kitchen);
    let g4b = run_gate4b_full_duplex_walking_triple_threat(&parametric_kitchen);
    let g4b_measured = run_gate4b_variant(
        &kitchen,
        "gate4b_measured_htf_triple_threat_separated_azimuth",
        -5.0,
        357,
        0.60,
        0.0,
    );
    let g5 = run_gate5_fault_failover_and_polarity();
    let (g6, latency_samples, latency_ms, cpu_ms_per_sec) = run_gate6_latency_and_cpu();

    let gates = vec![g1, g2, g3, g4, g4b, g4b_measured, g5, g6];
    let failed_gates: Vec<String> = gates
        .iter()
        .filter(|g| !g.passed)
        .map(|g| g.id.clone())
        .collect();
    let gates_passed = failed_gates.is_empty() && hw_nonzero_samples == 0;

    let scorecard = SpatialScorecard {
        schema_version: 1,
        suite: "quack-spatial-scorecard".to_string(),
        hw_nonzero_samples,
        webrtc_enabled,
        gates_passed,
        failed_gates: failed_gates.clone(),
        latency_samples,
        latency_ms: r3(latency_ms),
        cpu_ms_per_sec: r3(cpu_ms_per_sec),
        idle_aec_cpu_bypass_ok,
        gates,
    };

    if let Some(out_path) = scorecard_out_path() {
        write_scorecard_atomic(&out_path, &scorecard).expect("write spatial-scorecard.json");
    }

    eprintln!(
        "SPATIAL_SCORECARD_SUMMARY {}",
        serde_json::to_string(&scorecard).expect("serialize spatial scorecard summary")
    );

    assert_eq!(
        hw_nonzero_samples, 0,
        "0 dB spatial QA emitted {hw_nonzero_samples} nonzero playback samples"
    );
    assert!(
        gates_passed,
        "Wave 2 spatial eval scorecard failed gates: {failed_gates:?}"
    );
}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
#[test]
fn spatial_eval_non_webrtc_gates_pass() {
    let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
    let hw_nonzero_samples = measure_silent_playback_nonzero_samples();
    assert_eq!(
        hw_nonzero_samples, 0,
        "0 dB spatial QA emitted {hw_nonzero_samples} nonzero playback samples"
    );

    let g1 = run_gate1_clean_and_off_axis(&kitchen);
    let g2 = run_gate2_hood_mvdr_and_rollback(&kitchen);
    let g3 = run_gate3_reverb_cdr(&kitchen);
    let (g4_stub, g4_idle_ok) = run_gate4_barge_in_aec3_first_vs_das(&kitchen);
    let g4b_stub = run_gate4b_full_duplex_walking_triple_threat(&kitchen);
    let g5 = run_gate5_fault_failover_and_polarity();
    let (g6, latency_samples, latency_ms, _) = run_gate6_latency_and_cpu();

    assert!(g1.passed, "gate1 failed: {:?}", g1);
    assert!(g2.passed, "gate2 failed: {:?}", g2);
    assert!(g3.passed, "gate3 failed: {:?}", g3);
    assert!(g5.passed, "gate5 failed: {:?}", g5);
    assert!(g6.passed, "gate6 failed: {:?}", g6);
    assert_eq!(latency_samples, 256);
    assert!((latency_ms - 16.0).abs() < 1e-3);
    assert!(!g4_stub.passed && !g4_idle_ok);
    assert!(!g4b_stub.passed);
}

#[test]
fn spatial_eval_negative_control_rejects_pure_das_in_roaring_hood() {
    let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
    let das_gate = run_gate2_hood_mvdr_and_rollback_with_cfg(
        &kitchen,
        SpatialConfig::das_only(),
        SpatialConfig::das_only(),
    );
    assert!(
        !das_gate.passed,
        "negative control: pure DAS must FAIL Gate 2 roaring hood evaluation (details={})",
        das_gate.details
    );
}

#[test]
fn spatial_eval_acoustic_telemetry_negative_controls_cover_quiet_noise_clip_and_post_clip() {
    let kitchen = VirtualSpatialKitchen::thinksmart_kitchen();
    let mut out = [0i16; FRAME_SAMPLES];

    // 1. Quiet negative control: zero clips, <= -55 dBFS, zero imbalance.
    let mut quiet_proc = DualMicSpatialProcessor::new();
    let mut quiet_win: Option<SpatialTurnWindow> = None;
    let q_l = kitchen.synth_range_hood(FRAME_SAMPLES * 20, 0x7100_0001, db_to_linear(-62.0));
    let q_r = kitchen.synth_range_hood(FRAME_SAMPLES * 20, 0x7100_0002, db_to_linear(-62.0));
    for blk in 0..20 {
        let base = blk * FRAME_SAMPLES;
        let fl = i16_slice_from_f32(&q_l[base..base + FRAME_SAMPLES]);
        let fr = i16_slice_from_f32(&q_r[base..base + FRAME_SAMPLES]);
        quiet_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
        let t = quiet_proc.telemetry();
        match &mut quiet_win {
            Some(w) => w.observe(t),
            None => quiet_win = Some(SpatialTurnWindow::from_telemetry(t)),
        }
    }
    let qw = quiet_win.unwrap();
    assert_eq!(qw.latest.cap_ch0_clip_samples, 0);
    assert_eq!(qw.latest.cap_ch1_clip_samples, 0);
    assert_eq!(qw.latest.post_clip_samples, 0);
    assert_eq!(qw.max_cap_imbalance_db, 0.0);
    assert!(qw.max_cap_ch0_rms_dbfs <= -52.0 && qw.max_cap_ch1_rms_dbfs <= -52.0);

    // 2. Unclipped noisy directional kitchen negative control: elevated balanced capture, zero
    //    capture/post clips, and MVDR+CDR lowers output RMS below capture RMS.
    let mut noise_proc = DualMicSpatialProcessor::new();
    let hood = kitchen.synth_range_hood(FRAME_SAMPLES * 40, 0x7100_0003, db_to_linear(-24.0));
    let (hl, hr) = kitchen.place_point_source(&hood, -55.0);
    for blk in 0..40 {
        let base = blk * FRAME_SAMPLES;
        let fl = i16_slice_from_f32(&hl[base..base + FRAME_SAMPLES]);
        let fr = i16_slice_from_f32(&hr[base..base + FRAME_SAMPLES]);
        noise_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
    }
    let nt = noise_proc.telemetry();
    assert_eq!(nt.cap_ch0_clip_samples, 0);
    assert_eq!(nt.cap_ch1_clip_samples, 0);
    assert_eq!(nt.post_clip_samples, 0);
    assert!(nt.out_rms_dbfs < nt.cap_ch0_rms_dbfs - 3.0);

    // 3. Post-processing WOLA clipping with strictly unclipped capture: proves attribution
    //    between capture clipping (0) and DSP post-processing clipping (>0).
    let mut post_proc = DualMicSpatialProcessor::with_config(SpatialConfig {
        mvdr_enabled: true,
        cdr_enabled: false,
        wng_min_db: -3.0,
        ..SpatialConfig::default()
    });
    for blk in 0..35 {
        let base = blk * FRAME_SAMPLES;
        let fl = i16_slice_from_f32(&hl[base..base + FRAME_SAMPLES]);
        let fr = i16_slice_from_f32(&hr[base..base + FRAME_SAMPLES]);
        post_proc.process_stereo_16k_into(&fl, &fr, false, false, &mut out);
    }
    let mut hot_l = [0i16; FRAME_SAMPLES];
    let mut hot_r = [0i16; FRAME_SAMPLES];
    let mut post_win = SpatialTurnWindow::from_telemetry(post_proc.telemetry());
    for blk in 0..10 {
        for i in 0..FRAME_SAMPLES {
            let n = (blk * FRAME_SAMPLES + i) as f32;
            let ph = 2.0 * std::f32::consts::PI * 500.0 * n / 16_000.0;
            hot_l[i] = f32_to_i16(0.88 * ph.sin());
            hot_r[i] = f32_to_i16(0.88 * ph.cos());
        }
        post_proc.process_stereo_16k_into(&hot_l, &hot_r, true, false, &mut out);
        post_win.observe(post_proc.telemetry());
    }
    let pt = post_proc.telemetry();
    assert_eq!(pt.cap_ch0_clip_samples, 0);
    assert_eq!(pt.cap_ch1_clip_samples, 0);
    assert!(post_win.max_cap_ch0_peak < 0.92 && post_win.max_cap_ch1_peak < 0.92);
    assert!(post_win.post_clip_delta() > 0 && post_win.max_out_peak >= 0.999);
}
