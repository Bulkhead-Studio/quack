// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! audio-bench: drives the `audio` crate for the device runbook and CI.
//!
//! Every run ends with one `RESULT {...}` JSON line (counters, CPU, memory). The default
//! backend is `null`, so a mistyped command never makes a sound. Volume is never changed on
//! the card (there is no mixer-control code in the crate).

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
use audio::virtual_room::db_to_linear;
#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
use audio::{
    BoardAcousticProfile, CAPTURE_RATE, FRAME_SAMPLES, VirtualAcousticRoom, erle_db,
    synth_broadband_jet_16k, synth_speech_band_16k, wav,
};
use audio::{
    Audio, AudioConfig, AudioEvent, Backend, ChannelPick, Clip, RecorderConfig, SourceId,
    StreamFormat, cues,
};
use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: audio-bench <command> [options]

commands:
  probe     [--device hw:0,0] [--capture-device hw:0,1]
            what the pcms accept (hw_params tests only, no sound)
  play      --seconds N [--keep-open | --close] [--cues] [--answer FILE.wav] [--volume V]
            mix for N seconds; --cues: an answer stream (22050 Hz, pushed in 2048-byte chunks as
            Home Assistant does) with an 880 Hz beep on top at 1.0 s and 2.5 s, then the wake,
            done and bell cues at 3.5, 4.2 and 4.9 s
  duplex    [--seconds N] [--agc] [--aec] [--record DIR] [--cues]
            capture (and play silence, or the cues) for N seconds of audio; prints the capture
            thread's CPU per second of audio (with --agc: WebRTC AGC2; --aec: WebRTC AEC3)
  levels    --seconds N [--every S]
            microphone RMS/peak per channel (left, right, average) every S seconds (default 1)
  virtual-room-aec3 --in-dir DIR --out-dir DIR [--board NAME | --board-profile FILE]
            [--preset NAME] [--music-dbfs DB] [--speech-dbfs DB]
            0 dB offline batch processor: mixes deterministic broadband music through
            BoardAcousticProfile + VirtualAcousticRoom + WebRTC AEC3 over every WAV in --in-dir

backend options (all commands but probe):
  --backend null|file|alsa|cpal       (default null)
  --playback-device D --capture-device D    (alsa: hw:0,0 / hw:0,1)
  --capture-channels N                (default 2) --channel left|right|average|beamform (default left)
  --period-ms N                       (default 20)
  --playback-file F --capture-file F  (file backend)
  --no-realtime                       file backend: as fast as possible (deterministic)
  --rt                                ask SCHED_FIFO 10 for the playback thread
  -v                                  debug log
";

struct Args {
    cmd: String,
    backend: String,
    playback_device: String,
    capture_device: String,
    capture_channels: u16,
    channel: ChannelPick,
    period_ms: u32,
    playback_file: Option<PathBuf>,
    capture_file: Option<PathBuf>,
    no_realtime: bool,
    rt: bool,
    seconds: Option<f64>,
    keep_open: bool,
    cues: bool,
    answer: Option<PathBuf>,
    volume: f32,
    agc: bool,
    aec: bool,
    record: Option<PathBuf>,
    every: f64,
    device: String,
    verbose: bool,
    board: Option<String>,
    board_profile: Option<PathBuf>,
    preset: Option<String>,
    in_dir: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    music_dbfs: f32,
    speech_dbfs: f32,
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let cmd = it.next().ok_or("missing command")?;
    if cmd == "-h" || cmd == "--help" {
        print!("{USAGE}");
        std::process::exit(0);
    }
    let mut a = Args {
        cmd,
        backend: "null".into(),
        playback_device: "hw:0,0".into(),
        capture_device: "hw:0,1".into(),
        capture_channels: 2,
        channel: ChannelPick::Left,
        period_ms: 20,
        playback_file: None,
        capture_file: None,
        no_realtime: false,
        rt: false,
        seconds: None,
        keep_open: true,
        cues: false,
        answer: None,
        volume: 1.0,
        agc: false,
        aec: false,
        record: None,
        every: 1.0,
        device: "hw:0,0".into(),
        verbose: false,
        board: None,
        board_profile: None,
        preset: None,
        in_dir: None,
        out_dir: None,
        music_dbfs: -20.0,
        speech_dbfs: -22.0,
    };
    let mut capture_device_set = false;
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or(format!("{k} needs a value"));
        let num = |s: String| {
            s.parse::<f64>()
                .map_err(|_| format!("{k}: not a number: {s}"))
        };
        match k.as_str() {
            "--backend" => a.backend = val()?,
            "--playback-device" => a.playback_device = val()?,
            "--capture-device" => {
                a.capture_device = val()?;
                capture_device_set = true;
            }
            "--device" => a.device = val()?,
            "--capture-channels" => a.capture_channels = num(val()?)? as u16,
            "--channel" => {
                a.channel = match val()?.as_str() {
                    "left" => ChannelPick::Left,
                    "right" => ChannelPick::Right,
                    "average" => ChannelPick::Average,
                    "beamform" => ChannelPick::Beamform,
                    o => return Err(format!("--channel: {o}?")),
                }
            }
            "--period-ms" => a.period_ms = num(val()?)? as u32,
            "--playback-file" => a.playback_file = Some(val()?.into()),
            "--capture-file" => a.capture_file = Some(val()?.into()),
            "--no-realtime" => a.no_realtime = true,
            "--rt" => a.rt = true,
            "--seconds" => a.seconds = Some(num(val()?)?),
            "--keep-open" => a.keep_open = true,
            "--close" => a.keep_open = false,
            "--cues" => a.cues = true,
            "--answer" => a.answer = Some(val()?.into()),
            "--volume" => a.volume = num(val()?)? as f32,
            "--agc" => a.agc = true,
            "--aec" => a.aec = true,
            "--record" => a.record = Some(val()?.into()),
            "--every" => a.every = num(val()?)?,
            "--board" => a.board = Some(val()?),
            "--board-profile" => a.board_profile = Some(val()?.into()),
            "--preset" => a.preset = Some(val()?),
            "--in-dir" => a.in_dir = Some(val()?.into()),
            "--out-dir" => a.out_dir = Some(val()?.into()),
            "--music-dbfs" => a.music_dbfs = num(val()?)? as f32,
            "--speech-dbfs" => a.speech_dbfs = num(val()?)? as f32,
            "-v" | "--verbose" => a.verbose = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            o => return Err(format!("unknown option {o}")),
        }
    }
    if a.cmd == "probe" && !capture_device_set {
        a.capture_device = "hw:0,1".into();
    }
    Ok(a)
}

/// Minimal stderr logger (the crate logs through `log`).
struct Logger(log::LevelFilter);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= self.0
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{} {}: {}", r.level(), r.target(), r.args());
        }
    }
    fn flush(&self) {}
}

fn config(a: &Args) -> Result<AudioConfig, String> {
    let backend = match a.backend.as_str() {
        "null" => Backend::Null,
        "alsa" => Backend::Alsa,
        "cpal" => Backend::Cpal,
        "file" => Backend::File {
            capture: a.capture_file.clone(),
            playback: a.playback_file.clone(),
            realtime: !a.no_realtime,
        },
        o => return Err(format!("--backend {o}?")),
    };
    Ok(AudioConfig {
        backend,
        playback_device: a.playback_device.clone(),
        capture_device: a.capture_device.clone(),
        capture_channels: a.capture_channels,
        capture_channel: a.channel,
        period_ms: a.period_ms,
        keep_open: a.keep_open,
        idle_close: Duration::from_secs(1),
        agc: a.agc,
        aec: a.aec,
        realtime: a.rt,
        volume: a.volume,
        recorder: a.record.clone().map(|dir| RecorderConfig {
            dir,
            keep: 20,
            pre_roll_ms: 0,
            wake_context_ms: 0,
            false_wake_only: false,
            max_total_bytes: 0,
            ..RecorderConfig::default()
        }),
    })
}

fn rss_max_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<f64>().ok())
        })
        .map_or(0.0, |kb| kb / 1024.0)
}

fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

#[derive(Default)]
struct Seen {
    finished: Vec<SourceId>,
    stopped: Vec<SourceId>,
    errors: Vec<String>,
}

type Started = (Audio, Arc<Mutex<Seen>>, std::sync::mpsc::Receiver<SourceId>);

fn start(cfg: &AudioConfig) -> Result<Started, String> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (tx, rx) = channel();
    let s2 = seen.clone();
    let tx = Mutex::new(tx);
    let audio = Audio::start(
        cfg,
        Box::new(move |e| {
            let mut s = s2.lock().unwrap_or_else(|e| e.into_inner());
            match e {
                AudioEvent::Finished(id) => {
                    s.finished.push(id);
                    let _ = tx.lock().map(|t| t.send(id));
                }
                AudioEvent::Stopped(id) => s.stopped.push(id),
                AudioEvent::Error(m) => s.errors.push(m),
                _ => {}
            }
        }),
    )
    .map_err(|e| e.to_string())?;
    Ok((audio, seen, rx))
}

/// The answer to play: a WAV or, when there is none, 1.5 s of tones at 22050 Hz.
fn answer_pcm(a: &Args) -> Result<(Vec<u8>, StreamFormat), String> {
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/answer-22050.wav");
    let path = a
        .answer
        .clone()
        .or_else(|| default.exists().then_some(default));
    if let Some(p) = path {
        let mut r = hound::WavReader::open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let spec = r.spec();
        if spec.bits_per_sample != 16 {
            return Err(format!("{}: 16-bit WAV expected", p.display()));
        }
        let bytes: Vec<u8> = r
            .samples::<i16>()
            .filter_map(Result::ok)
            .flat_map(|s| s.to_le_bytes())
            .collect();
        return Ok((
            bytes,
            StreamFormat {
                rate: spec.sample_rate,
                width: 2,
                channels: spec.channels,
            },
        ));
    }
    let rate = 22050u32;
    let bytes = (0..rate as usize * 3 / 2)
        .flat_map(|i| {
            let t = i as f32 / rate as f32;
            let f = if t < 0.75 { 440.0 } else { 554.0 };
            (((2.0 * std::f32::consts::PI * f * t).sin() * 6000.0) as i16).to_le_bytes()
        })
        .collect();
    Ok((
        bytes,
        StreamFormat {
            rate,
            width: 2,
            channels: 1,
        },
    ))
}

fn result(mut v: serde_json::Value, audio: &Audio, t0: Instant, cpu0: f64) {
    let st = audio.stats();
    let wall = t0.elapsed().as_secs_f64();
    let cpu = audio::process_cpu_seconds() - cpu0;
    let per = |c: f64, s: f64| if s > 0.0 { r3(c / s) } else { 0.0 };
    v["wall_s"] = r3(wall).into();
    v["process_cpu_s"] = r3(cpu).into();
    v["process_cpu_pct_of_core"] = per(100.0 * cpu, wall).into();
    v["capture_cpu_s_per_audio_s"] =
        (per(st.capture_cpu_s * 1000.0, st.capture_audio_s) / 1000.0).into();
    v["playback_cpu_s_per_audio_s"] =
        (per(st.playback_cpu_s * 1000.0, st.playback_audio_s) / 1000.0).into();
    v["output_rate"] = audio.output_rate().into();
    v["rss_max_mb"] = r3(rss_max_mb()).into();
    v["stats"] = serde_json::to_value(&st).unwrap_or_default();
    println!("RESULT {v}");
}

fn wait_for(rx: &std::sync::mpsc::Receiver<SourceId>, id: SourceId, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(x) if x == id => return true,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn cmd_probe(a: &Args) -> Result<(), String> {
    let mut v = serde_json::json!({"cmd": "probe"});
    for (dev, playback) in [(&a.device, true), (&a.capture_device, false)] {
        let key = if playback { "playback" } else { "capture" };
        match audio::probe::alsa_formats(dev, playback) {
            Ok(s) => {
                println!("{s}");
                v[key] = serde_json::from_str(&s).unwrap_or_default();
            }
            Err(e) => {
                eprintln!("{dev}: {e}");
                v[key] = serde_json::json!({"error": e.to_string()});
            }
        }
    }
    println!("RESULT {v}");
    Ok(())
}

fn cmd_play(a: &Args) -> Result<(), String> {
    let seconds = a.seconds.unwrap_or(6.0);
    let cfg = config(a)?;
    let (t0, cpu0) = (Instant::now(), audio::process_cpu_seconds());
    let (audio, seen, rx) = start(&cfg)?;
    let player = audio.player();
    let mut placed = Vec::new();
    // Everything is placed on the timeline before the answer starts: with --no-realtime the
    // mix races ahead as soon as there is something to play.
    if a.cues {
        let beep = cues::beep();
        for at in [1.0, 2.5] {
            player.play_at(&beep, Duration::from_secs_f64(at));
            placed.push(("beep", at));
        }
        for (name, clip, at) in [
            ("wake", cues::wake(), 3.5),
            ("done", cues::done(), 4.2),
            ("bell", cues::bell(), 4.9),
        ] {
            player.play_at(&clip, Duration::from_secs_f64(at));
            placed.push((name, at));
        }
    }
    // A silent marker at the end of the timeline: its `Finished` ends the run.
    let end = player.play_at(&Clip::silence(0), Duration::from_secs_f64(seconds));
    if a.cues {
        let (pcm, fmt) = answer_pcm(a)?;
        let s = player.open_stream(fmt);
        for chunk in pcm.chunks(2048) {
            s.push(chunk).map_err(|e| e.to_string())?;
        }
        s.finish();
        placed.push(("answer", 0.0));
    }
    let ok = wait_for(&rx, end, Duration::from_secs_f64(seconds * 2.0 + 5.0));
    let s = seen.lock().unwrap_or_else(|e| e.into_inner());
    let v = serde_json::json!({
        "cmd": "play", "backend": a.backend, "seconds": seconds, "keep_open": a.keep_open,
        "placed": placed.iter().map(|(n, t)| serde_json::json!({"sound": n, "at_s": t})).collect::<Vec<_>>(),
        "finished_events": s.finished.len(), "errors": s.errors, "timeline_complete": ok,
    });
    drop(s);
    result(v, &audio, t0, cpu0);
    audio.stop();
    if ok {
        Ok(())
    } else {
        Err("the run did not reach its end".into())
    }
}

fn cmd_duplex(a: &Args) -> Result<(), String> {
    let cfg = config(a)?;
    let seconds = match (a.seconds, &a.capture_file) {
        (Some(s), _) => s,
        (None, Some(f)) => {
            let r = hound::WavReader::open(f).map_err(|e| format!("{}: {e}", f.display()))?;
            r.duration() as f64 / r.spec().sample_rate as f64
        }
        (None, None) => 10.0,
    };
    let (t0, cpu0) = (Instant::now(), audio::process_cpu_seconds());
    let (audio, seen, _rx) = start(&cfg)?;
    let frames_rx = audio.subscribe_wake(50);
    if let Some(r) = audio.recorder() {
        r.start("bench");
    }
    if a.cues {
        let p = audio.player();
        p.play(&cues::wake());
        p.play_repeated(&cues::bell(), 2, Duration::from_millis(500));
    }
    let want = (seconds * 1000.0 / audio::FRAME_MS as f64).round() as u64;
    let (mut got, mut sum_db, mut peak, mut sum_coh, mut sum_mvdr) =
        (0u64, 0f64, 0f32, 0f64, 0f64);
    let mut prev_health: Option<audio::MicArrayHealth> = None;
    let mut health_transitions = 0u64;
    let deadline = Instant::now() + Duration::from_secs_f64(seconds * 2.0 + 5.0);
    while got < want && Instant::now() < deadline {
        match frames_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(wf) => {
                got += 1;
                sum_db += wf.frame.level.rms_dbfs as f64;
                peak = peak.max(wf.frame.level.peak);
                sum_coh += wf.coherence as f64;
                sum_mvdr += wf.mvdr_suppression_db as f64;
                if let Some(st) = audio.spatial_telemetry() {
                    if prev_health.is_some_and(|h| h != st.health) {
                        health_transitions += 1;
                    }
                    prev_health = Some(st.health);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let recorded = audio.recorder().and_then(|r| r.stop());
    let last_spatial = audio.spatial_telemetry();
    let spatial_win = audio.take_spatial_turn_window();
    let channel_str = match a.channel {
        ChannelPick::Left => "left",
        ChannelPick::Right => "right",
        ChannelPick::Average => "average",
        ChannelPick::Beamform => "beamform",
    };
    let spatial_json = last_spatial.map(|st| {
        let win = spatial_win.unwrap_or_else(|| audio::SpatialTurnWindow::from_telemetry(st));
        serde_json::json!({
            "health": st.health.as_str(),
            "tdoa_samples": r3(st.tdoa_samples as f64),
            "coherence": r3(st.coherence as f64),
            "mean_coherence": if got > 0 { r3(sum_coh / got as f64) } else { 0.0 },
            "peak_coherence": r3(win.peak_coherence as f64),
            "tdoa_at_peak_coherence": r3(win.tdoa_at_peak_coherence as f64),
            "mvdr_suppression_db": r3(st.mvdr_suppression_db as f64),
            "mean_mvdr_suppression_db": if got > 0 { r3(sum_mvdr / got as f64) } else { 0.0 },
            "peak_mvdr_suppression_db": r3(win.peak_mvdr_suppression_db as f64),
            "cdr_avg_gain": r3(st.cdr_avg_gain as f64),
            "min_cdr_gain": r3(win.min_cdr_gain as f64),
            "noise_frozen": st.noise_frozen,
            "aec_active": st.aec_active,
            "aec_active_any": win.aec_active_any,
            "failover_any": win.failover_any,
            "noise_hops": st.noise_hops,
            "rollbacks": st.rollbacks,
            "rollbacks_delta": win.rollbacks_delta(),
            "health_transitions": health_transitions,
            "cap_ch0_rms_dbfs": r3(st.cap_ch0_rms_dbfs as f64),
            "cap_ch1_rms_dbfs": r3(st.cap_ch1_rms_dbfs as f64),
            "cap_ch0_peak": r3(st.cap_ch0_peak as f64),
            "cap_ch1_peak": r3(st.cap_ch1_peak as f64),
            "out_rms_dbfs": r3(st.out_rms_dbfs as f64),
            "out_peak": r3(st.out_peak as f64),
            "max_cap_ch0_peak": r3(win.max_cap_ch0_peak as f64),
            "max_cap_ch1_peak": r3(win.max_cap_ch1_peak as f64),
            "max_out_peak": r3(win.max_out_peak as f64),
            "max_cap_ch0_rms_dbfs": r3(win.max_cap_ch0_rms_dbfs as f64),
            "max_cap_ch1_rms_dbfs": r3(win.max_cap_ch1_rms_dbfs as f64),
            "max_out_rms_dbfs": r3(win.max_out_rms_dbfs as f64),
            "max_cap_imbalance_db": r3(win.max_cap_imbalance_db as f64),
            "cap_ch0_clip_samples": st.cap_ch0_clip_samples,
            "cap_ch1_clip_samples": st.cap_ch1_clip_samples,
            "post_clip_samples": st.post_clip_samples,
            "cap_ch0_clip_delta": win.cap_ch0_clip_delta(),
            "cap_ch1_clip_delta": win.cap_ch1_clip_delta(),
            "post_clip_delta": win.post_clip_delta(),
        })
    });
    let s = seen.lock().unwrap_or_else(|e| e.into_inner());
    let v = serde_json::json!({
        "cmd": "duplex", "backend": a.backend, "seconds": seconds, "agc": a.agc, "aec": a.aec,
        "channel": channel_str,
        "frames": got, "mean_frame_rms_dbfs": if got > 0 { r3(sum_db / got as f64) } else { -120.0 },
        "peak": r3(peak as f64), "spatial": spatial_json, "recorded": recorded, "errors": s.errors,
    });
    drop(s);
    result(v, &audio, t0, cpu0);
    audio.stop();
    if got < want {
        return Err(format!("only {got} of {want} frames captured"));
    }
    Ok(())
}

fn cmd_levels(a: &Args) -> Result<(), String> {
    let cfg = config(a)?;
    let seconds = a.seconds.unwrap_or(10.0);
    let (t0, cpu0) = (Instant::now(), audio::process_cpu_seconds());
    let mut all = Vec::new();
    println!("     t   left dBFS (peak)   right dBFS (peak)   average dBFS (peak)");
    audio::meter::capture_levels(
        &cfg,
        Duration::from_secs_f64(seconds),
        Duration::from_secs_f64(a.every.max(0.02)),
        |l| {
            println!(
                "{:6.1}   {:7.1} ({:.3})    {:7.1} ({:.3})     {:7.1} ({:.3})",
                l.at_s,
                l.left_rms_dbfs,
                l.left_peak,
                l.right_rms_dbfs,
                l.right_peak,
                l.average_rms_dbfs,
                l.average_peak
            );
            all.push(*l);
        },
    )
    .map_err(|e| e.to_string())?;
    let mean = |f: fn(&audio::meter::ChannelLevels) -> f32| {
        if all.is_empty() {
            -120.0
        } else {
            r3(all.iter().map(|l| f(l) as f64).sum::<f64>() / all.len() as f64)
        }
    };
    let wall = t0.elapsed().as_secs_f64();
    let v = serde_json::json!({
        "cmd": "levels", "backend": a.backend, "seconds": seconds,
        "mean_rms_dbfs": {"left": mean(|l| l.left_rms_dbfs), "right": mean(|l| l.right_rms_dbfs), "average": mean(|l| l.average_rms_dbfs)},
        "intervals": all,
        "wall_s": r3(wall), "process_cpu_s": r3(audio::process_cpu_seconds() - cpu0), "rss_max_mb": r3(rss_max_mb()),
    });
    println!("RESULT {v}");
    Ok(())
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn synth_music_bed_16k(num_samples: usize, target_dbfs: f32, seed: u64) -> Vec<i16> {
    let broad = synth_broadband_jet_16k(num_samples, seed, 0.42);
    let speech_band = synth_speech_band_16k(num_samples, seed ^ 0x55AA_1234, 0.38);
    let sr = CAPTURE_RATE as f32;
    let mut raw = Vec::with_capacity(num_samples);
    for i in 0..num_samples {
        let t = i as f32 / sr;
        let beat = ((t * 2.0) % 1.0) < 0.18;
        let kick = if beat {
            0.22 * (2.0 * std::f32::consts::PI * 92.0 * t).sin()
        } else {
            0.0
        };
        let chord = 0.14 * (2.0 * std::f32::consts::PI * 261.6 * t).sin()
            + 0.10 * (2.0 * std::f32::consts::PI * 329.6 * t).sin()
            + 0.08 * (2.0 * std::f32::consts::PI * 392.0 * t).sin();
        raw.push((broad[i] as f32 * 0.45 + speech_band[i] as f32 * 0.45) / 32768.0 + kick + chord);
    }
    let rms = (raw.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
        / raw.len().max(1) as f64)
        .sqrt()
        .max(1e-6) as f32;
    let gain = db_to_linear(target_dbfs) / rms;
    raw.into_iter()
        .map(|x| (x * gain * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect()
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn level_speech_16k(samples: &[i16], target_dbfs: f32) -> Vec<i16> {
    let thresh = db_to_linear(-45.0) * 32768.0;
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for &s in samples {
        if (s as f32).abs() >= thresh {
            sum_sq += (s as f64) * (s as f64);
            count += 1;
        }
    }
    let rms = if count > 0 {
        (sum_sq / count as f64).sqrt() as f32
    } else {
        (samples.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>()
            / samples.len().max(1) as f64)
            .sqrt() as f32
    };
    let peak = samples
        .iter()
        .map(|&s| (s as i32).abs())
        .max()
        .unwrap_or(1) as f32;
    if rms <= 1e-3 {
        return samples.to_vec();
    }
    let gain = ((db_to_linear(target_dbfs) * 32768.0) / rms).min(31_500.0 / peak);
    samples
        .iter()
        .map(|&s| (s as f32 * gain).round().clamp(-32768.0, 32767.0) as i16)
        .collect()
}

#[cfg(any(feature = "webrtc", feature = "webrtc-system"))]
fn cmd_virtual_room_aec3(a: &Args) -> Result<(), String> {
    let in_dir = a.in_dir.as_deref().ok_or("--in-dir is required")?;
    let out_dir = a.out_dir.as_deref().ok_or("--out-dir is required")?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let board = if let Some(p) = a.board_profile.as_deref() {
        BoardAcousticProfile::load_from_file(p).map_err(|e| e.to_string())?
    } else if let Some(name) = a.board.as_deref() {
        BoardAcousticProfile::load_board(name).map_err(|e| e.to_string())?
    } else {
        BoardAcousticProfile::from_env_or_default().map_err(|e| e.to_string())?
    };
    let room_profile = board
        .to_room_profile(a.preset.as_deref())
        .map_err(|e| e.to_string())?;
    let delay_hint_ms = u16::try_from(room_profile.delay_ms.min(500)).unwrap_or(70);

    let mut wavs: Vec<PathBuf> = std::fs::read_dir(in_dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("wav"))
        .collect();
    wavs.sort();

    let sr = CAPTURE_RATE as usize;
    let warmup_samples = sr * 2; // 2.0 s music warmup so AEC3 converges before wake utterance
    let tail_samples = sr / 2;
    let mut processed = Vec::new();
    let mut erle_vals = Vec::new();

    for (idx, path) in wavs.iter().enumerate() {
        let speech_raw = wav::read_mono_16k(path, ChannelPick::Left).map_err(|e| e.to_string())?;
        let speech = level_speech_16k(&speech_raw, a.speech_dbfs);
        let pad_after = speech.len() + tail_samples;
        let total_raw = warmup_samples + pad_after;
        let total = total_raw.div_ceil(FRAME_SAMPLES) * FRAME_SAMPLES;

        let music = synth_music_bed_16k(total, a.music_dbfs, 0xA3C3_0001u64 ^ (idx as u64));
        let mut near = vec![0i16; total];
        near[warmup_samples..warmup_samples + speech.len()].copy_from_slice(&speech);

        let mut room = VirtualAcousticRoom::new(room_profile.clone());
        let mut aec = audio::Aec3::new(CAPTURE_RATE).map_err(|e| e.to_string())?;
        let mut mic_raw_all = Vec::with_capacity(total);
        let mut aec_out_all = Vec::with_capacity(total);
        let mut wake_tap_all = Vec::with_capacity(total);

        for off in (0..total).step_by(FRAME_SAMPLES) {
            let far_f = &music[off..off + FRAME_SAMPLES];
            let near_f = &near[off..off + FRAME_SAMPLES];
            let mut mic = room.process_frame(far_f, near_f);
            mic_raw_all.extend_from_slice(&mic);
            aec.process_frame(far_f, &mut mic, Some(delay_hint_ms))
                .map_err(|e| e.to_string())?;
            aec_out_all.extend_from_slice(&mic);
            wake_tap_all.extend_from_slice(aec.over_playback().as_ref().map_or(mic.as_slice(), |o| &o.linear[..]));
        }

        // Measure converged music-only ERLE in [1.0 s .. 2.0 s].
        let erle = erle_db(&mic_raw_all[sr..warmup_samples], &aec_out_all[sr..warmup_samples]);
        erle_vals.push(erle);

        // Save what the wake model hears: [warmup - 0.15 s .. warmup + speech + 0.35 s].
        let win_lo = warmup_samples.saturating_sub(sr * 15 / 100);
        let win_hi = (warmup_samples + speech.len() + sr * 35 / 100).min(total);
        let fname = path.file_name().ok_or("missing file name")?;
        let out_wav = out_dir.join(fname);
        wav::write_mono(&out_wav, CAPTURE_RATE, &wake_tap_all[win_lo..win_hi])
            .map_err(|e| e.to_string())?;
        processed.push(serde_json::json!({
            "file": fname.to_string_lossy(),
            "erle_db": r3(erle as f64),
            "samples": win_hi - win_lo,
        }));
    }

    let mean_erle = if erle_vals.is_empty() {
        0.0
    } else {
        erle_vals.iter().map(|&v| v as f64).sum::<f64>() / erle_vals.len() as f64
    };
    let summary = serde_json::json!({
        "cmd": "virtual-room-aec3",
        "aec3_backend": "webrtc-aec3",
        "wake_tap": "linear",
        "board": board.board,
        "calibration_status": board.calibration_status,
        "uses_measured_htf": room_profile.measured_htf.is_some(),
        "delay_ms": room_profile.delay_ms,
        "nonlinear_drive": r3(room_profile.nonlinear_drive as f64),
        "music_dbfs": r3(a.music_dbfs as f64),
        "speech_dbfs": r3(a.speech_dbfs as f64),
        "mean_erle_db": r3(mean_erle),
        "files": processed,
    });
    println!("RESULT {summary}");
    Ok(())
}

#[cfg(not(any(feature = "webrtc", feature = "webrtc-system")))]
fn cmd_virtual_room_aec3(_a: &Args) -> Result<(), String> {
    Err("virtual-room-aec3 requires compiling audio-bench with --features webrtc or webrtc-system".into())
}

fn main() {
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("audio-bench: {e}\n\n{USAGE}");
            std::process::exit(1);
        }
    };
    let level = if a.verbose {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    };
    static LOGGER: std::sync::OnceLock<Logger> = std::sync::OnceLock::new();
    let _ =
        log::set_logger(LOGGER.get_or_init(|| Logger(level))).map(|()| log::set_max_level(level));
    let r = match a.cmd.as_str() {
        "probe" => cmd_probe(&a),
        "play" => cmd_play(&a),
        "duplex" => cmd_duplex(&a),
        "levels" => cmd_levels(&a),
        "virtual-room-aec3" => cmd_virtual_room_aec3(&a),
        o => Err(format!("unknown command {o}\n\n{USAGE}")),
    };
    if let Err(e) = r {
        eprintln!("audio-bench: {e}");
        std::process::exit(1);
    }
}
