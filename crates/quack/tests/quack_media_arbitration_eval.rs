// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Strictly `0 dB` silent media arbitration, AirPlay log-hygiene, and YouTube Lounge eval suite.

#![cfg(all(target_os = "linux", feature = "qa"))]

use std::io::{BufReader, Cursor, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::{AudioEvent, AudioRail, Clip, Error as AudioError, Player, StreamFormat};
use quack::airplay::{
    MAX_UXPLAY_LINE_BYTES, Music as AirPlayMusic, for_each_lossy_line, is_benign_uxplay_warning,
    is_problem,
};
use quack::cameras::qa_run_camera_audio_pipe;
use quack::music::qa_pump_spotify_pcm;
use quack::quack_bridge::apply_lounge_volume_patch;
use quack::youtube_lounge::YouTubeLounge;
use quack::youtube_player::{YouTubePlayer, YouTubePlayerEvent};
use quack_agent::music::{MusicConfig, MusicService};
use quack_agent::state::SettingsStore;
use quack_agent::youtube::{
    FixtureYouTubeProvider, LoungePostError, YouTubeLoungeBindSession, YouTubeLoungeCommand,
    YouTubePlaybackState, YouTubeService, YouTubeViewerBackend, drain_lounge_frames,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const STEREO_48K: StreamFormat = StreamFormat {
    rate: 48_000,
    width: 2,
    channels: 2,
};

fn has_stopped(events: &[AudioEvent], target: audio::SourceId) -> bool {
    events
        .iter()
        .any(|e| matches!(e, AudioEvent::Stopped(id) if *id == target))
}

fn sine_pcm_s16le(rate: u32, channels: u16, freq_hz: f32, amp: f32, ms: u32) -> Vec<u8> {
    let frames = (rate as usize * ms as usize) / 1000;
    let mut out = Vec::with_capacity(frames * channels as usize * 2);
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let sample = ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp * 32767.0)
            .round()
            .clamp(-32768.0, 32767.0) as i16;
        for _ in 0..channels {
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    out
}

fn const_pcm_s16le(rate: u32, channels: u16, sample: i16, ms: u32) -> Vec<u8> {
    let frames = (rate as usize * ms as usize) / 1000;
    let mut out = Vec::with_capacity(frames * channels as usize * 2);
    for _ in 0..frames {
        for _ in 0..channels {
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    out
}

fn make_os_pipe() -> (std::fs::File, std::fs::File) {
    let mut fds = [0; 2];
    // SAFETY: valid 2-int array for POSIX pipe2.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(rc, 0, "pipe2 failed");
    // SAFETY: newly created file descriptors owned exclusively here.
    unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) }
}

#[test]
fn pairwise_media_preemption_zero_ping_pong_and_zero_db_hardware_gate() {
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 5);

    let pcm_a = sine_pcm_s16le(48_000, 2, 440.0, 0.35, 120);
    let pcm_b = sine_pcm_s16le(48_000, 2, 880.0, 0.35, 120);

    // 1. Direct pairwise MixBus Media stream preemption: Stream A receives StreamPreempted.
    let stream_a = player.open_stream(STEREO_48K);
    let id_a = stream_a.id();
    stream_a.push(&pcm_a).unwrap();
    let (hw1, _) = player.render_frames_with_events(480, 2);
    assert_eq!(
        hw1.iter().filter(|&&s| s != 0).count(),
        0,
        "0 dB gate must hold hw_nonzero_samples == 0"
    );

    let stream_b = player.open_stream(STEREO_48K);
    let id_b = stream_b.id();
    stream_b.push(&pcm_b).unwrap();
    let err_a = stream_a.push(&pcm_a).expect_err("preempted stream must error");
    assert!(
        matches!(err_a, AudioError::StreamPreempted),
        "expected AudioError::StreamPreempted, got {err_a:?}"
    );

    let (hw2, events2) = player.render_frames_with_events(960, 2);
    assert_eq!(hw2.iter().filter(|&&s| s != 0).count(), 0);
    assert!(
        has_stopped(&events2, id_a),
        "preempted Stream A must emit Stopped within 20 ms: {events2:?}"
    );
    assert!(player.is_active(id_b), "Stream B must remain active");
    assert!(!player.is_active(id_a), "Stream A must be retired");
    stream_b.abort();
    let _ = player.render_frames_with_events(960, 2);

    // 2. Real YouTubePlayer <-> AirPlay pairwise preemption with zero ping-pong!
    let dir = TempDir::new().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let yt_service = Arc::new(YouTubeService::with_fixture());
    let yt_player = YouTubePlayer::new(
        dir.path().to_path_buf(),
        Arc::clone(&yt_service),
        Some(player.clone()),
        rt.handle().clone(),
        0.3,
        Arc::new(|| {}),
    );
    let (airplay, transport_key) =
        AirPlayMusic::new_headless_qa("QuackEval", dir.path(), player.clone(), |_| {}).unwrap();

    // YouTube starts playing PCM -> opens Media stream.
    let yt_gen = yt_player.qa_activate_video("qkEvalVid01", false);
    yt_player.qa_inject_pcm(yt_gen, &pcm_a);
    assert!(yt_player.qa_has_audio_stream());
    let (hw3, _) = player.render_frames_with_events(480, 2);
    assert_eq!(hw3.iter().filter(|&&s| s != 0).count(), 0);

    // AirPlay starts session + pushes PCM -> preempts YouTube!
    airplay.qa_push_line(&format!("@hc session {transport_key} 1"), &transport_key);
    airplay.qa_push_line("@hc client EvalPhone", &transport_key);
    let ap_pcm = sine_pcm_s16le(44_100, 2, 660.0, 0.3, 80);
    airplay.qa_push_pcm(&ap_pcm);
    assert!(airplay.playing());

    // Subsequent YouTube PCM chunks MUST NOT re-open YouTube stream or ping-pong AirPlay!
    yt_player.qa_inject_pcm(yt_gen, &pcm_a);
    yt_player.qa_inject_pcm(yt_gen, &pcm_a);
    assert!(
        !yt_player.qa_has_audio_stream(),
        "preempted YouTubePlayer must stop/fence cleanly instead of re-opening audio_stream"
    );
    let (hw4, _) = player.render_frames_with_events(960, 2);
    assert_eq!(hw4.iter().filter(|&&s| s != 0).count(), 0);
    assert!(airplay.playing(), "AirPlay must stay active after YouTube preemption");

    // Now reverse direction: a fresh YouTube session preempts AirPlay!
    let yt_gen2 = yt_player.qa_activate_video("qkEvalVid02", false);
    yt_player.qa_inject_pcm(yt_gen2, &pcm_b);
    assert!(yt_player.qa_has_audio_stream());

    // Next AirPlay PCM chunk sees StreamPreempted -> drops zombie stream & stops cleanly.
    airplay.qa_push_pcm(&ap_pcm);
    airplay.qa_push_pcm(&ap_pcm);
    assert!(
        !airplay.playing(),
        "preempted AirPlay must release playback cleanly without keeping a zombie stream or ping-ponging"
    );
    // YouTube stream MUST still accept pushes without being preempted back!
    yt_player.qa_inject_pcm(yt_gen2, &pcm_b);
    assert!(yt_player.qa_has_audio_stream());
    let (hw5, _) = player.render_frames_with_events(960, 2);
    assert_eq!(hw5.iter().filter(|&&s| s != 0).count(), 0);

    let tap = player.tap_snapshot();
    assert!(
        tap.silent_gate_active && tap.tap_enabled && tap.nonzero_frames > 0,
        "0 dB silent tap must have captured real mixed audio while hw output stayed silent: {tap:?}"
    );
    yt_player.shutdown();
}

#[test]
fn sleep_timer_30s_fade_preempted_smoothly_in_10ms_without_click() {
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 6);

    // Start a constant-amplitude Media stream so gain jumps are trivially observable.
    let stream_a = player.open_stream(STEREO_48K);
    let id_a = stream_a.id();
    let steady = const_pcm_s16le(48_000, 2, 16_000, 1200);
    stream_a.push(&steady).unwrap();

    // Render 100 ms to settle past Media fade-in, then start a 30 s sleep-timer fade.
    let (hw_init, _) = player.render_frames_with_events(4_800, 2);
    assert_eq!(hw_init.iter().filter(|&&s| s != 0).count(), 0);
    player.fade_out(id_a, Duration::from_secs(30));

    // Advance 500 ms into the 30 s logarithmic fade and sample the pre-preemption tail level.
    for _ in 0..25 {
        let (hw, _) = player.render_frames_with_events(960, 2);
        assert_eq!(hw.iter().filter(|&&s| s != 0).count(), 0);
    }
    assert!(
        player.is_active(id_a),
        "30 s sleep-timer fade should still be active at t=0.5 s"
    );
    let pre_tap = player.tap_samples(64);
    let pre_last_abs = pre_tap
        .last()
        .copied()
        .expect("silent tap must contain steady pre-preemption samples")
        .abs();
    assert!(
        pre_last_abs > 1_000 && pre_last_abs < 15_500,
        "at t=0.5 s into a 30 s -60 dB fade, sample amplitude should be decayed below full scale: {pre_last_abs}"
    );

    // Preempt with a new silent Media stream B -> id_a must finish fading from its current
    // gain to 0 in ~10 ms (480 frames), NOT linger for 29.5 s and NOT jump back up to 1.0!
    let stream_b = player.open_stream(STEREO_48K);
    let id_b = stream_b.id();
    let err = stream_a.push(&const_pcm_s16le(48_000, 2, 16_000, 20));
    assert!(matches!(err, Err(AudioError::StreamPreempted)));

    let (hw_preempt, events) = player.render_frames_with_events(960, 2);
    assert_eq!(hw_preempt.iter().filter(|&&s| s != 0).count(), 0);
    assert!(
        has_stopped(&events, id_a),
        "30 s sleep-timer fade must be cut to 10 ms and stop on Media preemption: {events:?}"
    );
    assert!(!player.is_active(id_a));
    assert!(player.is_active(id_b));

    let post_tap = player.tap_samples(960);
    assert_eq!(post_tap.len(), 960);
    let peak_post_abs = post_tap.iter().map(|s| s.abs()).max().unwrap_or(0);
    assert!(
        peak_post_abs <= pre_last_abs.saturating_add(16),
        "preempting a 30 s fade must continue monotonically downward from {pre_last_abs}, not jump up to {peak_post_abs}"
    );
    let tail_peak_abs = post_tap[500..].iter().map(|s| s.abs()).max().unwrap_or(0);
    assert_eq!(
        tail_peak_abs, 0,
        "10 ms (480 frame) preemption fade must reach exact silence by frame 500; tail_peak={tail_peak_abs}"
    );
    stream_b.abort();
}

#[test]
fn muted_camera_and_muted_spotify_never_preempt_active_media_and_preempted_camera_automutes() {
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 4);

    // Active Media owner A.
    let active_media = player.open_stream(STEREO_48K);
    let id_active = active_media.id();
    let tone = sine_pcm_s16le(48_000, 2, 520.0, 0.3, 100);
    active_media.push(&tone).unwrap();
    let (hw0, _) = player.render_frames_with_events(480, 2);
    assert_eq!(hw0.iter().filter(|&&s| s != 0).count(), 0);

    // 1. Muted camera tile (`gain == 0.0`) pumping PCM must NEVER open a stream or preempt A.
    let (rd_cam, mut wr_cam) = make_os_pipe();
    let cam_pcm = sine_pcm_s16le(48_000, 1, 300.0, 0.3, 60);
    wr_cam.write_all(&cam_pcm).unwrap();
    drop(wr_cam);
    let (final_gain, had_stream) = qa_run_camera_audio_pipe(rd_cam, 0.0, &player);
    assert_eq!(final_gain, 0.0);
    assert!(!had_stream);
    active_media
        .push(&tone)
        .expect("muted camera must never preempt active Media stream");
    assert!(player.is_active(id_active));

    // 2. Muted/inactive Spotify pumping PCM must NEVER open a stream or preempt A.
    let dir_music = TempDir::new().unwrap();
    let music_service = MusicService::from_config(&MusicConfig::default(), dir_music.path()).unwrap();
    let spotify_pcm = sine_pcm_s16le(44_100, 2, 330.0, 0.3, 60);
    qa_pump_spotify_pcm(
        Cursor::new(&spotify_pcm),
        &music_service,
        "spotify",
        &player,
    );
    active_media
        .push(&tone)
        .expect("inactive/muted Spotify must never preempt active Media stream");
    assert!(player.is_active(id_active));

    // 3. Unmuted camera tile (`gain == 1.0`) preempted mid-stream by Media B auto-mutes to 0.0.
    let (rd_cam2, mut wr_cam2) = make_os_pipe();
    let player_for_cam = player.clone();
    let cam_handle =
        std::thread::spawn(move || qa_run_camera_audio_pipe(rd_cam2, 1.0, &player_for_cam));
    wr_cam2.write_all(&cam_pcm).unwrap();
    wr_cam2.flush().unwrap();
    // Wait until camera opened its Media stream (preempting `active_media`).
    let deadline = Instant::now() + Duration::from_secs(2);
    while active_media.push(&tone).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        matches!(active_media.push(&tone), Err(AudioError::StreamPreempted)),
        "unmuted camera tile should have preempted prior Media stream"
    );

    // Now Media B preempts the camera tile!
    let media_b = player.open_stream(STEREO_48K);
    let id_b = media_b.id();
    media_b.push(&tone).unwrap();
    let (hw1, _) = player.render_frames_with_events(960, 2);
    assert_eq!(hw1.iter().filter(|&&s| s != 0).count(), 0);

    // Feed more camera PCM chunks -> camera sees StreamPreempted, auto-mutes to 0.0, zero ping-pong!
    wr_cam2.write_all(&cam_pcm).unwrap();
    wr_cam2.write_all(&cam_pcm).unwrap();
    drop(wr_cam2);
    let (cam_final_gain, cam_still_open) = cam_handle.join().unwrap();
    assert_eq!(
        cam_final_gain, 0.0,
        "preempted camera tile must auto-mute to gain=0.0"
    );
    assert!(!cam_still_open);
    media_b
        .push(&tone)
        .expect("auto-muted camera must never ping-pong preempt Media B");
    assert!(player.is_active(id_b));
    media_b.abort();
}

#[test]
fn voice_alarm_and_earcon_rails_survive_media_preemption() {
    let player = Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 4);

    let tone = sine_pcm_s16le(48_000, 2, 440.0, 0.25, 100);
    let clip = Clip::tones(&[(660.0, 300)], 0, 0.25);

    let voice = player.open_voice_stream(STEREO_48K);
    let voice_id = voice.id();
    voice.push(&tone).unwrap();

    let alarm_id = player.play_on_rail(&clip, AudioRail::Alarm);
    let earcon_id = player.play_on_rail(&clip, AudioRail::Earcon);

    let media_a = player.open_stream(STEREO_48K);
    let media_a_id = media_a.id();
    media_a.push(&tone).unwrap();

    let (hw1, _) = player.render_frames_with_events(480, 2);
    assert_eq!(hw1.iter().filter(|&&s| s != 0).count(), 0);

    // Opening Media B preempts ONLY Media A — Voice, Alarm, and Earcon MUST survive untouched!
    let media_b = player.open_stream(STEREO_48K);
    let media_b_id = media_b.id();
    media_b.push(&tone).unwrap();

    assert!(matches!(
        media_a.push(&tone),
        Err(AudioError::StreamPreempted)
    ));
    voice
        .push(&tone)
        .expect("Voice rail stream must survive Media preemption");

    let (hw2, events2) = player.render_frames_with_events(960, 2);
    assert_eq!(hw2.iter().filter(|&&s| s != 0).count(), 0);
    assert!(has_stopped(&events2, media_a_id));
    assert!(!player.is_active(media_a_id));
    assert!(player.is_active(media_b_id));
    assert!(player.is_active(voice_id), "Voice rail must remain active");
    assert!(player.is_active(alarm_id), "Alarm rail must remain active");
    assert!(player.is_active(earcon_id), "Earcon rail must remain active");

    let tap = player.tap_snapshot();
    assert!(tap.nonzero_frames > 0);
}

#[test]
fn airplay_benign_hls_warning_filter_and_bounded_line_reader() {
    let benign_lines = [
        "0:00:12.345 WARN adaptivedemux gstadaptivedemux.c:2100: Bitrate for fragment not available",
        "0:00:13.001 WARN mpegtspacketizer mpegtspacketizer.c:912: section discontinuity detected",
        "0:00:13.200 WARN hlsdemux mpegtspacketizer.c:940: mpegts_packetizer_push_section failed check",
    ];
    for line in benign_lines {
        assert!(
            is_benign_uxplay_warning(line),
            "expected benign warning: {line}"
        );
        assert!(
            !is_problem(line),
            "benign GStreamer HLS WARN must not trip journal problem warnings: {line}"
        );
    }

    let real_problems = [
        "0:00:14.000 ERROR hlsdemux gsthlsdemux.c:1200: Bitrate for fragment not available fatal",
        "0:00:14.100 CRITICAL mpegtspacketizer: section discontinuity crash",
        "0:00:14.200 WARN basesrc: not-negotiated (-4) on mpegts_packetizer_push_section",
        "*** ERROR: RAOP session aborted unexpectedly",
    ];
    for line in real_problems {
        assert!(
            !is_benign_uxplay_warning(line),
            "real ERROR/CRITICAL/not-negotiated must never be suppressed: {line}"
        );
        assert!(
            is_problem(line),
            "real problem line must still be flagged: {line}"
        );
    }

    // Bounded line reader: 128 KiB line + invalid UTF-8 + following normal line.
    let mut payload = vec![b'A'; 128 * 1024];
    payload[0] = 0xFF;
    payload.push(b'\n');
    payload.extend_from_slice(b"after-oversized\r\n");
    payload.extend_from_slice(b"trailing-no-newline");

    let mut seen = Vec::new();
    for_each_lossy_line(BufReader::new(Cursor::new(payload)), |line| {
        seen.push(line);
    });
    assert_eq!(seen.len(), 3);
    assert!(
        seen[0].starts_with('\u{FFFD}'),
        "invalid UTF-8 must be replaced lossily"
    );
    // Original raw cap is MAX_UXPLAY_LINE_BYTES (1 byte 0xFF becomes 3-byte U+FFFD + 16383 'A's).
    assert_eq!(seen[0].chars().count(), MAX_UXPLAY_LINE_BYTES);
    assert_eq!(seen[1], "after-oversized");
    assert_eq!(seen[2], "trailing-no-newline");
}

#[test]
fn lounge_set_volume_mute_and_zero_preserve_saved_boot_volume() {
    // 1. Parser handles boolean and string "muted" fields alongside volume/delta.
    let mut buf = String::from(
        "[[1,[\"setVolume\",{\"volume\":\"0\",\"muted\":\"true\"}]],\
         [2,[\"setVolume\",{\"muted\":false}]],\
         [3,[\"setVolume\",{\"delta\":-10,\"muted\":\"false\"}]]]",
    );
    let (aid, cmds) = drain_lounge_frames(&mut buf);
    assert_eq!(aid, 3);
    assert_eq!(
        cmds,
        vec![
            YouTubeLoungeCommand::SetVolume {
                volume: Some(0),
                delta: None,
                muted: Some(true),
            },
            YouTubeLoungeCommand::SetVolume {
                volume: None,
                delta: None,
                muted: Some(false),
            },
            YouTubeLoungeCommand::SetVolume {
                volume: None,
                delta: Some(-10),
                muted: Some(false),
            },
        ]
    );

    // 2. Settings patch NEVER persists volume = 0 as boot volume.
    let dir = TempDir::new().unwrap();
    let settings = SettingsStore::open(dir.path()).unwrap();
    settings
        .patch(quack_agent::state::SettingsPatch {
            volume: Some(45),
            muted: Some(false),
            ..Default::default()
        })
        .unwrap();

    // Volume 0 -> mutes while preserving 45!
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, Some(0), None, None);
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert_eq!(settings.get().volume, 45);
    assert!(settings.get().muted);

    // Explicit unmute -> restores 45!
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, None, None, Some(false));
    assert!(changed);
    assert_eq!((vol, muted), (45, false));

    // Explicit muted=true -> mutes while preserving 45!
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, Some(45), None, Some(true));
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert_eq!(settings.get().volume, 45);

    // Volume Down or zero delta while ALREADY muted -> must remain muted (never unmute!) and
    // preserve the saved 45% boot volume.
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, None, Some(-5), None);
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert_eq!(settings.get().volume, 45);
    assert!(settings.get().muted);
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, None, Some(0), None);
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert!(settings.get().muted);
    // Even if a Lounge client attaches a non-zero volume alongside a negative delta while muted,
    // Volume Down must keep the speaker muted and preserve the saved 45% boot volume.
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, Some(40), Some(-5), None);
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert_eq!(settings.get().volume, 45);
    assert!(settings.get().muted);

    // Negative delta clamping to 0 -> mutes while preserving 45!
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, None, Some(-80), None);
    assert!(changed);
    assert_eq!((vol, muted), (45, true));
    assert_eq!(settings.get().volume, 45);

    // Non-zero volume -> persists 60 and unmutes!
    let (vol, muted, changed) = apply_lounge_volume_patch(&settings, Some(60), None, None);
    assert!(changed);
    assert_eq!((vol, muted), (60, false));
    assert_eq!(settings.get().volume, 60);
    assert!(!settings.get().muted);
}

#[test]
fn youtube_has_first_frame_requires_matching_video_id_and_ignores_position_ticks() {
    let dir = TempDir::new().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let yt_service = Arc::new(YouTubeService::with_fixture());
    let pb = rt
        .block_on(yt_service.play(None, Some("lofi")))
        .expect("fixture play");
    let vid_a = pb.video_id.expect("fixture video_id");
    let player = YouTubePlayer::new(
        dir.path().to_path_buf(),
        yt_service,
        None,
        rt.handle().clone(),
        0.0,
        Arc::new(|| {}),
    );

    assert!(!player.has_first_frame(None));
    assert!(!player.has_first_frame(Some(&vid_a)));

    let generation = player.qa_activate_video(&vid_a, false);
    // Position ticks alone MUST NOT flip `had_first_frame` before an actual frame renders!
    player.qa_inject_event(
        generation,
        YouTubePlayerEvent::Position {
            position_secs: 18,
            duration_secs: 120,
        },
    );
    assert!(
        !player.has_first_frame(Some(&vid_a)),
        "Position > 0 before FirstFrame must not falsely report has_first_frame"
    );

    // Actual FirstFrame opens has_first_frame ONLY for the matching video_id!
    player.qa_inject_event(
        generation,
        YouTubePlayerEvent::FirstFrame {
            width: 1280,
            height: 720,
            latency_ms: 95,
        },
    );
    assert!(player.has_first_frame(Some(&vid_a)));
    assert!(
        !player.has_first_frame(Some("otherVideo99")),
        "stale FirstFrame from vidA must never satisfy has_first_frame(Some(\"otherVideo99\"))"
    );
    assert!(!player.has_first_frame(None));
    player.shutdown();
}

#[tokio::test]
async fn lounge_post_preserves_rid_ofs_on_http_500_and_reopens_sid_on_noop_rapid_eof_and_http_410() {
    // Part A: HTTP 500 preserves session.rid and session.ofs; HTTP 200 commits them.
    let server_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = server_a.local_addr().unwrap();
    let base_a = format!("http://{addr_a}");
    let attempts_a = Arc::new(AtomicUsize::new(0));
    let seen_posts = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_srv = Arc::clone(&attempts_a);
    let seen_srv = Arc::clone(&seen_posts);

    let srv_a_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = server_a.accept().await {
            let attempts = Arc::clone(&attempts_srv);
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = sock.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&raw[..hdr_end]);
                        let content_len = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(hdr_end + 4 + content_len);
                    }
                    if expected_total.is_some_and(|need| raw.len() >= need) {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                seen.lock().unwrap().push(req);
                let idx = attempts.fetch_add(1, Ordering::SeqCst);
                let resp = if idx == 0 || idx == 2 {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let yt_a = YouTubeService::with_backend(
        Arc::new(FixtureYouTubeProvider::default()),
        YouTubeViewerBackend::NativeGStreamer,
        None,
    )
    .unwrap()
    .with_innertube_base_url(&base_a)
    .unwrap();
    let mut session = YouTubeLoungeBindSession {
        sid: "sid-a".into(),
        gsessionid: "gs-a".into(),
        next_aid: 1,
        rid: 7,
        ofs: 10,
    };
    let pb = YouTubePlaybackState::default();

    let err_500 = yt_a
        .lounge_post_now_playing_state(&mut session, "tok-a", "dev-a", "Quack", &pb, None, false)
        .await
        .expect_err("HTTP 500 must fail");
    assert_eq!(err_500, LoungePostError::HttpStatus(500));
    assert_eq!(session.rid, 7, "rid must not advance on HTTP 500");
    assert_eq!(session.ofs, 10, "ofs must not advance on HTTP 500");

    yt_a.lounge_post_now_playing_state(&mut session, "tok-a", "dev-a", "Quack", &pb, None, false)
        .await
        .expect("retry HTTP 200 must succeed");
    assert_eq!(session.rid, 8);
    assert_eq!(session.ofs, 12);

    let err_vol_500 = yt_a
        .lounge_post_volume(&mut session, "tok-a", "dev-a", "Quack", 50, false)
        .await
        .expect_err("volume HTTP 500 must fail");
    assert_eq!(err_vol_500, LoungePostError::HttpStatus(500));
    assert_eq!(session.rid, 8, "rid must not advance on volume HTTP 500");
    assert_eq!(session.ofs, 12, "ofs must not advance on volume HTTP 500");

    yt_a.lounge_post_volume(&mut session, "tok-a", "dev-a", "Quack", 50, false)
        .await
        .expect("retry volume HTTP 200 must succeed");
    assert_eq!(session.rid, 9);
    assert_eq!(session.ofs, 13);

    {
        let posts = seen_posts.lock().unwrap();
        assert_eq!(posts.len(), 4);
        assert!(posts[0].contains("RID=7") && posts[0].contains("ofs=10"));
        assert!(posts[1].contains("RID=7") && posts[1].contains("ofs=10"));
        assert!(posts[2].contains("RID=8") && posts[2].contains("ofs=12"));
        assert!(posts[3].contains("RID=8") && posts[3].contains("ofs=12"));
    }
    srv_a_task.abort();

    // Part B: End-to-end YouTubeLounge rapid `noop`-only EOF pacing + SID re-open on HTTP 410!
    let server_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = server_b.local_addr().unwrap();
    let base_b = format!("http://{addr_b}");

    let bind_opens = Arc::new(AtomicUsize::new(0));
    let noop_eofs = Arc::new(AtomicUsize::new(0));
    let noop_eof_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let got_410_reopen = Arc::new(tokio::sync::Notify::new());

    let bind_opens_srv = Arc::clone(&bind_opens);
    let noop_eofs_srv = Arc::clone(&noop_eofs);
    let noop_times_srv = Arc::clone(&noop_eof_times);
    let reopen_notify_srv = Arc::clone(&got_410_reopen);

    let srv_b_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = server_b.accept().await {
            let bind_opens = Arc::clone(&bind_opens_srv);
            let noop_eofs = Arc::clone(&noop_eofs_srv);
            let noop_times = Arc::clone(&noop_times_srv);
            let reopen_notify = Arc::clone(&reopen_notify_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/api/lounge/pairing/generate_screen_id") {
                    let body = "screen-eval-01";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("/api/lounge/pairing/get_lounge_token_batch") {
                    let body = r#"{"screens":[{"screenId":"screen-eval-01","loungeToken":"tok-eval-01","expiration":9999999999999}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("/api/lounge/pairing/get_pairing_code") {
                    let body = "111222333444";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("POST /api/lounge/bc/bind")
                    && !first_line.contains("SID=")
                {
                    let seq = bind_opens.fetch_add(1, Ordering::SeqCst) + 1;
                    let sid = format!("sid-eval-{seq}");
                    if seq >= 3 {
                        reopen_notify.notify_one();
                    }
                    let body = format!(
                        "[[0,[\"c\",\"{sid}\",\"\",8]],[1,[\"S\",\"gsess-{seq}\"]]]"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /api/lounge/bc/bind") {
                    if first_line.contains("SID=sid-eval-1") {
                        // Emit ONLY a `noop` frame and immediately EOF (< 1 s).
                        noop_eofs.fetch_add(1, Ordering::SeqCst);
                        noop_times.lock().unwrap().push(Instant::now());
                        let frame = "[[2,[\"noop\"]]]";
                        let body = format!("{}\n{frame}", frame.len());
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.contains("SID=sid-eval-2") {
                        // Send `getVolume` on open stream so YouTubeLounge sends POST volume ack,
                        // which we answer with HTTP 410 to force SID #3 re-open!
                        let frame = "[[2,[\"getVolume\"]]]";
                        let body = format!("{}\n{frame}", frame.len());
                        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
                        let _ = sock.write_all(head.as_bytes()).await;
                        let chunk = format!("{:x}\r\n{body}\r\n", body.len());
                        let _ = sock.write_all(chunk.as_bytes()).await;
                        let _ = sock.flush().await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else {
                        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
                        let _ = sock.write_all(head.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                } else if first_line.starts_with("POST /api/lounge/bc/bind")
                    && first_line.contains("SID=sid-eval-2")
                {
                    let resp = "HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let yt_b = Arc::new(
        YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::NativeGStreamer,
            None,
        )
        .unwrap()
        .with_innertube_base_url(&base_b)
        .unwrap(),
    );
    let dir_b = TempDir::new().unwrap();
    let player_b = YouTubePlayer::new(
        dir_b.path().to_path_buf(),
        Arc::clone(&yt_b),
        None,
        tokio::runtime::Handle::current(),
        0.0,
        Arc::new(|| {}),
    );
    let dial = Arc::new(Mutex::new(None));
    let lounge = YouTubeLounge::start_with_volume(
        dir_b.path().to_path_buf(),
        "dev-eval-01".into(),
        "QuackEval".into(),
        &tokio::runtime::Handle::current(),
        Arc::clone(&yt_b),
        player_b.clone(),
        dial,
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        Some(Arc::new(|_, _, _| (55, false))),
    );

    // Wait for SID #1 (3 paced noop-EOF cycles -> ~2.5 s) -> SID #2 (HTTP 410 POST) -> SID #3!
    tokio::time::timeout(Duration::from_secs(10), got_410_reopen.notified())
        .await
        .expect("YouTubeLounge must re-open SID after 3 noop rapid EOFs and again on HTTP 410 POST");

    assert_eq!(
        noop_eofs.load(Ordering::SeqCst),
        3,
        "SID #1 must break after exactly 3 rapid noop-only EOFs"
    );
    {
        let times = noop_eof_times.lock().unwrap();
        assert_eq!(times.len(), 3);
        let span = times[2].duration_since(times[0]);
        assert!(
            span >= Duration::from_millis(400),
            "rapid noop-only EOF reconnects must be paced (>= 2x 250 ms), got {span:?}"
        );
    }
    assert!(
        bind_opens.load(Ordering::SeqCst) >= 3,
        "expected >= 3 SID opens (initial + post-noop-EOF + post-HTTP-410)"
    );

    lounge.shutdown();
    player_b.shutdown();
    srv_b_task.abort();
}
