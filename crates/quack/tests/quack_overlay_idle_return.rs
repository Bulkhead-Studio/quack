// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use quack::config::Config;
use quack::core::{Core, CoreConfig, CoreEvent, Deps, IdlePolicy, IdleTransition, Phase, UiEvent};
use quack::quack_bridge::{QuackApplianceController, QuackUiDriver};
use quack::settings::FirstStart;
use quack::ui::Screen;
use quack::ui::renderer::{Kind, prepare_fb};
use quack::ui::screen::{Ui, UiOptions};
use quack::ui::sw::CompanionWindow;
use quack_agent::canvas::BUILTIN_GUESS_SOUND_ID;
use quack_agent::jobs::JobStatus;
use quack_agent::policy::CallerPrincipal;
use quack_agent::tools::QuackRuntimeConfig;
use serde_json::{Value, json};

// The appliance's user activity counter is process-wide.
static APPLIANCE: Mutex<()> = Mutex::new(());

struct Fixture {
    controller: Arc<QuackApplianceController>,
    ui: Rc<Ui<CompanionWindow>>,
    driver: QuackUiDriver,
    audio: audio::Audio,
    finished: mpsc::Receiver<audio::SourceId>,
    events: mpsc::Receiver<CoreEvent>,
    start: Instant,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().join("state").display().to_string();
        let packs = dir.path().join("packs");
        cfg.quack.packs_dir = packs.display().to_string();
        let pack = packs.join("airplane");
        std::fs::create_dir_all(&pack).unwrap();
        image::RgbImage::from_pixel(360, 225, image::Rgb([40, 90, 150]))
            .save(pack.join("visual.png"))
            .unwrap();
        for take in ["airplane-take-1.wav", "airplane-take-2.wav"] {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut wav = hound::WavWriter::create(pack.join(take), spec).unwrap();
            for _ in 0..24_000 {
                wav.write_sample(100i16).unwrap();
            }
            wav.finalize().unwrap();
        }
        let runtime = QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        let (tx, events) = mpsc::channel();
        quack::settings::Settings::in_dir(dir.path()).save_night(false, 23, 7);
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let ui = Ui::new(
            prepared.screen,
            None,
            UiOptions {
                locales: locale::repo_locales(),
                language: "en".into(),
                sample_weather: false,
                demo: None,
                screen: Default::default(),
                state_dir: Some(dir.path().into()),
                ha_linked: false,
                ha_host: None,
                setup_at_start: false,
                first_start: FirstStart {
                    language: false,
                    home_assistant: false,
                },
                link: None,
                quack_managed_character: true,
            },
            tx.clone(),
        )
        .unwrap();
        ui.show(Phase::Home);
        let (audio_tx, finished) = mpsc::channel();
        let audio = audio::Audio::start(
            &audio::AudioConfig {
                backend: audio::Backend::Null,
                ..Default::default()
            },
            Box::new(move |event| {
                if let audio::AudioEvent::Finished(id) = event {
                    let _ = audio_tx.send(id);
                }
            }),
        )
        .unwrap();
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), tx);
        driver.sync_now(&ui.screen);
        Self {
            controller,
            ui,
            driver,
            audio,
            finished,
            events,
            start: Instant::now(),
            _dir: dir,
        }
    }

    fn call(&self, name: &str, args: Value) {
        let result = self
            .controller
            .invoke_sync(CallerPrincipal::TouchUi, name, args);
        assert!(result.ok, "{name}: {}", result.output);
    }

    fn poll(&mut self, millis: u64, phase: Phase) {
        self.driver.poll_at(
            &self.ui.screen,
            phase,
            self.start + Duration::from_millis(millis),
        );
    }

    fn assert_route(&self, page: &str, app: &str) {
        assert_eq!(self.ui.screen.get_page(), page);
        assert_eq!(self.controller.runtime().ctx.settings.get().active_app, app);
    }

    fn assert_sound(&self, open: bool) {
        let sounds = &self.controller.runtime().ctx.sounds;
        assert_eq!(sounds.active().is_some(), open);
        assert_eq!(sounds.active_decoded_bytes() > 0, open);
        assert_eq!(self.ui.screen.get_sounds_fullbleed(), open);
        assert_eq!(self.ui.screen.get_sounds_image().size().width > 0, open);
    }

    fn wait_for_clip(&mut self, millis: u64) -> audio::SourceId {
        // Only the background asset decode and playback queue need real scheduler time.
        // Keep the overlay clock frozen until the mixer actually owns the clip.
        let timeout = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll(millis, Phase::Home);
            for event in self.events.try_iter() {
                if let CoreEvent::QuackSoundStarted(source) = event {
                    assert!(self.audio.player().is_active(source));
                    self.assert_sound(true);
                    return source;
                }
            }
            assert!(Instant::now() < timeout, "fixture clip never started");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn finish_clip(&self, source: audio::SourceId) {
        assert_eq!(
            self.finished.recv_timeout(Duration::from_secs(5)).unwrap(),
            source
        );
        assert!(!self.audio.player().is_active(source));
    }

    fn assert_canvas(&self, open: bool) {
        assert_eq!(self.controller.runtime().ctx.canvas.snapshot().active, open);
        assert_eq!(self.ui.screen.get_quack_canvas_active(), open);
    }
}

#[test]
fn stationary_clock_touch_wakes_core_and_clears_standby() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    let (ui, commands) = mpsc::channel();
    let (core_tx, _core_rx) = mpsc::channel();
    let mut core = Core::new(
        CoreConfig::default(),
        Deps {
            player: f.audio.player(),
            ui,
            mic: Arc::new(quack::core::MicControl::default()),
            audio: None,
            timers: quack::timers::Timers::in_memory(),
            alarms: quack::alarms::Alarms::in_memory(),
            settings: None,
            volume: None,
            wake_stats: Arc::new(Mutex::new(None)),
            stop_flag: None,
            music: None,
        },
        Arc::clone(&f.controller),
        core_tx,
    );
    core.set_idle_policy(IdlePolicy {
        return_to_home: Duration::from_secs(10),
        home_to_full_screen_clock: Duration::from_secs(20),
        ..IdlePolicy::default()
    });
    f.controller.runtime().ctx.settings.set_active_app("clock").unwrap();
    let start = Instant::now();
    core.step_idle_state_at(start);
    assert_eq!(
        core.step_idle_state_at(start + Duration::from_secs(20)),
        IdleTransition::EnterFullScreenClock
    );
    for command in commands.try_iter() {
        f.ui.apply(command);
    }
    assert!(core.state_snapshot().full_screen_clock);
    assert!(f.ui.screen.get_full_screen_clock_active());
    f.events.try_iter().for_each(drop);

    f.ui.screen.invoke_character_touched();
    let touch = f
        .events
        .try_iter()
        .find(|event| matches!(event, CoreEvent::Ui(UiEvent::TouchActivity)));
    core.handle(touch.expect("stationary clock touch must reach Core"));
    for command in commands.try_iter() {
        f.ui.apply(command);
    }
    assert!(!core.state_snapshot().full_screen_clock);
    assert!(!f.ui.screen.get_full_screen_clock_active());
}

#[test]
fn sound_holds_for_playback_voice_and_creation_then_expires_at_45_seconds() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.call("sounds.play", json!({"subject":"airplane"}));
    let source = f.wait_for_clip(0);
    f.poll(50_000, Phase::Home);
    f.assert_sound(true);
    f.finish_clip(source);
    f.poll(100_000, Phase::Listening);
    f.assert_sound(true);
    f.poll(150_000, Phase::Speaking);
    f.assert_sound(true);

    let jobs = &f.controller.runtime().ctx.jobs;
    jobs.register("take", "sounds.create", "Another take", "queued", 0.0, 0);
    f.poll(200_000, Phase::Home);
    f.assert_sound(true);
    f.controller
        .runtime()
        .ctx
        .jobs
        .update_stage("take", JobStatus::Running, "working", 0.5);
    f.poll(250_000, Phase::Home);
    f.assert_sound(true);
    f.controller
        .runtime()
        .ctx
        .jobs
        .mark_ready("take", "airplane");

    f.poll(294_999, Phase::Home);
    f.assert_sound(true);
    f.poll(295_000, Phase::Home);
    f.assert_sound(false);
    f.assert_route("home", "clock");
}

#[test]
fn manual_grid_close_restores_sounds_and_unattended_replays_return_home() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.call("app.open", json!({"app":"sounds"}));
    f.poll(0, Phase::Home);
    f.call("sounds.play", json!({"subject":"airplane"}));
    assert_eq!(
        f.controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .parent_surface,
        "sounds"
    );
    f.call("sounds.close", json!({}));
    f.poll(0, Phase::Home);
    f.assert_route("sounds-library", "sounds");

    f.call("sounds.play", json!({"subject":"airplane"}));
    let source = f.wait_for_clip(0);
    f.finish_clip(source);
    for (millis, action) in [(45_000, "sounds.replay"), (90_000, "sounds.different")] {
        f.poll(millis - 1, Phase::Home);
        f.assert_sound(true);
        let previous = f
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .presentation_id;
        f.call(action, json!({}));
        assert_ne!(
            f.controller
                .runtime()
                .ctx
                .sounds
                .active()
                .unwrap()
                .presentation_id,
            previous
        );
        let source = f.wait_for_clip(millis);
        f.finish_clip(source);
    }
    f.ui.screen.invoke_character_touched();
    f.poll(135_000, Phase::Home);
    f.assert_sound(true);
    f.poll(179_999, Phase::Home);
    f.assert_sound(true);
    f.poll(180_000, Phase::Home);
    f.assert_sound(false);
    f.assert_route("home", "clock");
}

#[test]
fn canvas_interaction_and_work_reset_the_90_second_window() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.call("app.open", json!({"app":"play"}));
    f.call("canvas.show", json!({"pack_id": BUILTIN_GUESS_SOUND_ID}));
    f.controller.runtime().ctx.canvas.take_display_frame();
    f.poll(0, Phase::Home);
    f.assert_canvas(true);
    f.poll(89_999, Phase::Home);
    f.assert_canvas(true);
    for (millis, command) in [(90_000, "show_hint"), (180_000, "next_round")] {
        let snap = f.controller.runtime().ctx.canvas.snapshot();
        f.call(
            "canvas.interact",
            json!({
                "command": command,
                "session_id": snap.session_id,
                "round_id": snap.round_id,
            }),
        );
        // Isolate the stage fingerprint from any SFX that could also hold it open.
        f.controller.runtime().ctx.canvas.take_display_frame();
        f.poll(millis, Phase::Home);
        f.assert_canvas(true);
    }
    f.poll(270_000, Phase::Listening);
    f.assert_canvas(true);
    f.controller
        .runtime()
        .ctx
        .jobs
        .register("game", "canvas.generate", "Game", "queued", 0.0, 0);
    f.poll(360_000, Phase::Home);
    f.assert_canvas(true);
    f.controller.runtime().ctx.jobs.mark_ready("game", "game");
    f.ui.screen.invoke_character_touched();
    f.poll(450_000, Phase::Home);
    f.assert_canvas(true);
    f.poll(539_999, Phase::Home);
    f.assert_canvas(true);
    f.poll(540_000, Phase::Home);
    f.assert_canvas(false);
    f.assert_route("home", "clock");
}

#[test]
fn canvas_stay_on_renews_on_touch_then_parks_at_45_minutes() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.controller
        .runtime()
        .ctx
        .canvas
        .set_generator(Arc::new(quack_agent::canvas::FixtureCanvasGenerator));
    f.call("app.open", json!({"app":"play"}));
    f.call(
        "canvas.show",
        json!({"template_kind":"board", "brief":"Morning", "wait":true}),
    );
    let touch_ms = 44 * 60_000;
    let expiry_ms = touch_ms + 45 * 60_000;
    f.poll(0, Phase::Home);
    f.poll(touch_ms - 1, Phase::Home);
    f.assert_canvas(true);
    f.ui.screen.invoke_character_touched();
    f.poll(touch_ms, Phase::Home);
    f.poll(expiry_ms - 1, Phase::Home);
    f.assert_canvas(true);
    f.poll(expiry_ms, Phase::Home);
    f.assert_canvas(false);
    f.poll(expiry_ms + 1, Phase::Home);
    f.assert_route("home", "clock");
    assert!(f.ui.screen.get_quack_board().parked);
    assert!(!f.ui.screen.canvas_stay_on());
}

#[test]
fn canvas_photo_completion_repaints_without_renewing_the_idle_window() {
    use slint::Model as _;

    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    let packs = f.controller.packs_dir();
    for id in ["car", "bus", "train", "boat"] {
        let dir = packs.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(packs.join("airplane/visual.png"), dir.join("visual.png")).unwrap();
        std::fs::copy(
            packs.join("airplane/airplane-take-1.wav"),
            dir.join("audio.wav"),
        )
        .unwrap();
        std::fs::write(dir.join("pack.toml"), "category = \"vehicles\"").unwrap();
    }
    let ctx = &f.controller.runtime().ctx;
    ctx.pack_index.sync_disk_packs(packs, &ctx.sounds).unwrap();
    f.call("app.open", json!({"app":"play"}));
    f.call(
        "canvas.show",
        json!({"pack_id": BUILTIN_GUESS_SOUND_ID, "category":"vehicles"}),
    );
    // Drop the opening sound so the only change is the gallery arriving late.
    ctx.canvas.take_display_frame();
    f.poll(0, Phase::Home);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        f.poll(89_999, Phase::Home);
        let options = f.ui.screen.get_quack_canvas_options();
        if options.row_count() == 4 && options.iter().all(|item| item.art.size().width > 0) {
            break;
        }
        assert!(Instant::now() < deadline, "quiz photos never arrived");
        std::thread::sleep(Duration::from_millis(2));
    }
    f.assert_canvas(true);
    f.poll(90_000, Phase::Home);
    f.assert_canvas(false);
}

#[test]
fn canvas_expiry_returns_to_playing_music() {
    use quack_agent::music::{ClockConfidence, MusicProviderKind};

    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.controller.runtime().ctx.music.ingest_receiver_state(
        "spotify",
        MusicProviderKind::Spotify,
        "Spotify",
        "Fixture track",
        "Fixture artist",
        None,
        None,
        true,
        0,
        Some(300_000),
        0,
        ClockConfidence::Exact,
        None,
    );
    f.call("app.open", json!({"app":"play"}));
    f.call("canvas.show", json!({"pack_id": BUILTIN_GUESS_SOUND_ID}));
    f.controller.runtime().ctx.canvas.take_display_frame();
    // Launching a game stops pre-existing competing media so audio clues stay clear.
    assert!(!f.controller.runtime().ctx.music.now_playing().playing);
    // If external receiver playback starts while the canvas is open, idle expiry returns to it.
    f.controller.runtime().ctx.music.ingest_receiver_state(
        "spotify",
        MusicProviderKind::Spotify,
        "Spotify",
        "Fixture track",
        "Fixture artist",
        None,
        None,
        true,
        0,
        Some(300_000),
        0,
        ClockConfidence::Exact,
        None,
    );

    f.poll(0, Phase::Home);
    f.assert_canvas(true);
    f.poll(89_999, Phase::Home);
    f.assert_canvas(true);
    f.poll(90_000, Phase::Home);

    f.assert_canvas(false);
    f.assert_route("airplay", "music");
    assert!(f.controller.runtime().ctx.music.now_playing().playing);
    assert!(f.ui.screen.get_music_playing());
    f.poll(90_001, Phase::Home);
    f.assert_route("airplay", "music");
}

#[test]
fn cold_sounds_open_projects_six_native_thumbnails_in_first_frame() {
    use quack_agent::state::SoundPackEntry;
    use slint::Model as _;

    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    let art = f.controller.packs_dir().join("airplane/visual.png");
    for pack in f.controller.runtime().ctx.sounds.list_packs() {
        let dir = f.controller.packs_dir().join(&pack.id);
        std::fs::create_dir_all(&dir).unwrap();
        if !dir.join("thumb.png").exists() && !dir.join("visual.png").exists() {
            std::fs::copy(&art, dir.join("thumb.png")).unwrap();
        }
    }
    for n in 0..7 {
        let id = format!("cold-fixture-{n}");
        f.controller.runtime().ctx.sounds.register_pack(SoundPackEntry {
            id: id.clone(),
            title: id,
            visual_path: art.display().to_string(),
            ..Default::default()
        });
    }
    Screen::set_still(&f.ui.screen, true);
    assert_eq!(f.ui.screen.get_sounds_library_packs().row_count(), 0);
    f.call("app.open", json!({"app":"sounds"}));
    f.poll(0, Phase::Home);
    f.assert_route("sounds-library", "sounds");
    let rows = f.ui.screen.get_sounds_library_packs();
    assert!(rows.row_count() >= 6);
    for row in rows.iter().take(6) {
        let size = row.thumb.size();
        assert_eq!((size.width, size.height), (360, 225), "{}", row.title);
    }
    let frame = f.ui.screen.window().take_snapshot().unwrap();
    assert!(frame.as_slice().iter().any(|p| [p.r, p.g, p.b] == [40, 90, 150]));
}

#[test]
fn page_idle_syncs_clock_and_preserves_photo_setup() {
    let _guard = APPLIANCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new();
    f.call("app.open", json!({"app":"settings"}));
    f.poll(0, Phase::Home);
    f.assert_route("quack-settings", "settings");
    Screen::set_page(&f.ui.screen, "home");
    f.poll(60_000, Phase::Home);
    f.assert_route("home", "clock");
    f.call("app.open", json!({"app":"photos"}));
    f.poll(60_001, Phase::Home);
    f.poll(130_000, Phase::Home);
    f.assert_route("home", "photos");
    assert!(f.ui.screen.get_quack_screensaver_setup_open());
}
