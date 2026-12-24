// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![allow(dead_code)] // Each integration binary uses a different subset of the harness.

mod character_fixtures;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use quack::config::Config;
use quack::core::{Core, CoreConfig, CoreEvent, Deps, MicControl, UiCommand, UiEvent};
use quack::quack_bridge::{QuackApplianceController, QuackUiDriver};
use quack::quack_qa::{ScriptedVoice, touch};
use quack::settings::FirstStart;
use quack::ui::Screen;
use quack::ui::renderer::{Kind, prepare_fb};
use quack::ui::screen::{ScreenOptions, Ui, UiOptions, save_png};
use quack::ui::sw::CompanionWindow;
use quack::volume::{Curve, Output, Volume};
use quack_agent::policy::CallerPrincipal;
use quack_agent::sounds_pipeline::AudioProvider;
use quack_agent::state::{HomeAdapter, HomeEntity, SoundPackEntry};
use quack_agent::tools::QuackRuntimeConfig;
use serde_json::{Value, json};

pub fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "quack-appliance-{}-{}",
            std::process::id(),
            time.as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FixtureHome(Vec<HomeEntity>);

pub fn focus_fixture(state: &str, name: &str) -> Arc<dyn HomeAdapter> {
    Arc::new(FixtureHome(vec![entity(
        "input_select.example_focus", name, state, "", json!({}),
    )]))
}

impl HomeAdapter for FixtureHome {
    fn list_entities(&self) -> Vec<HomeEntity> {
        self.0.clone()
    }
    fn get_entity(&self, id: &str) -> Option<HomeEntity> {
        self.0.iter().find(|entry| entry.entity_id == id).cloned()
    }
    fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
        Err("read-only fixture".into())
    }
    fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
        Err("read-only fixture".into())
    }
}

fn entity(id: &str, name: &str, state: &str, device_class: &str, attributes: Value) -> HomeEntity {
    HomeEntity {
        entity_id: id.into(),
        domain: id.split_once('.').unwrap().0.into(),
        friendly_name: name.into(),
        device_class: device_class.into(),
        state: state.into(),
        attributes,
    }
}

fn home_fixture() -> FixtureHome {
    let mut rows = vec![
        entity("person.alex", "Alex", "home", "", json!({})),
        entity("person.sam", "Sam", "home", "", json!({})),
        entity("input_boolean.alex_home", "Alex Home", "on", "", json!({})),
        entity("input_boolean.pup_home", "Pup Home", "on", "", json!({})),
    ];
    for i in 0..124 {
        let room = ["Kitchen", "Studio", "Hall", "Porch"][i % 4];
        let area = room.to_ascii_lowercase();
        let (domain, label, state, class, attrs) = match i % 8 {
            0 => ("light", "Lamp", "on", "", json!({"brightness": 128})),
            1 => ("switch", "Outlet", "off", "outlet", json!({})),
            2 => (
                "cover",
                "Shade",
                "open",
                "shade",
                json!({"current_position": 75}),
            ),
            3 => (
                "climate",
                "Thermostat",
                "heat",
                "",
                json!({"current_temperature": 21.5}),
            ),
            4 => (
                "sensor",
                "Temperature",
                "21.5",
                "temperature",
                json!({"unit_of_measurement": "°C"}),
            ),
            5 => (
                "sensor",
                "Battery",
                "88",
                "battery",
                json!({"unit_of_measurement": "%"}),
            ),
            6 => (
                "sensor",
                "Signal",
                "-50",
                "signal_strength",
                json!({"unit_of_measurement": "dBm"}),
            ),
            _ => (
                "sensor",
                "Energy",
                "3.5",
                "energy",
                json!({"unit_of_measurement": "kWh"}),
            ),
        };
        let mut attrs = attrs;
        attrs["area_id"] = json!(area);
        attrs["area_name"] = json!(room);
        rows.push(entity(
            &format!("{domain}.{area}_{i}"),
            &format!("{room} {label} {i}"),
            state,
            class,
            attrs,
        ));
    }
    FixtureHome(rows)
}

pub struct Appliance {
    pub ui: Rc<Ui<CompanionWindow>>,
    pub controller: Arc<QuackApplianceController>,
    pub player: audio::Player,
    pub core_tx: mpsc::Sender<CoreEvent>,
    fb_window: Option<Rc<slint::platform::software_renderer::MinimalSoftwareWindow>>,
    orientation_profile: quack::ui::orientation::BoardOrientationProfile,
    applied_rotation: u16,
    driver: QuackUiDriver,
    core: Core,
    core_rx: mpsc::Receiver<CoreEvent>,
    ui_rx: mpsc::Receiver<UiCommand>,
    pub backlight: PathBuf,
    pub pcm: Vec<i16>,
    _scratch: Scratch,
}

impl Appliance {
    pub fn new(with_home: bool) -> Self {
        Self::new_with_home(with_home.then(|| Arc::new(home_fixture()) as Arc<dyn HomeAdapter>), "")
    }

    pub fn new_with_home(home: Option<Arc<dyn HomeAdapter>>, focus_entity: &str) -> Self {
        Self::with_fixtures(home, focus_entity, None)
    }

    pub fn new_with_sound_audio(audio: Arc<dyn AudioProvider>) -> Self {
        Self::with_fixtures(None, "", Some(audio))
    }

    fn with_fixtures(
        home: Option<Arc<dyn HomeAdapter>>,
        focus_entity: &str,
        audio: Option<Arc<dyn AudioProvider>>,
    ) -> Self {
        let with_home = home.is_some();
        let scratch = Scratch::new();
        let chars = scratch.0.join("characters");
        character_fixtures::install(&chars);
        let mut cfg = Config::default();
        cfg.paths.state_dir = scratch.0.join("state").display().to_string();
        cfg.quack.packs_dir = scratch.0.join("packs").display().to_string();
        cfg.quack.characters_dir = chars.display().to_string();
        let mut runtime = QuackRuntimeConfig::new(scratch.0.join("runtime"));
        runtime.characters_dir = Some(chars);
        runtime.home_adapter = home;
        runtime.audio_provider = audio;
        cfg.quack.focus.ha_entity = focus_entity.into();
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let fb_window = prepared.fb_window();
        let orientation_profile = quack::ui::orientation::BoardOrientationProfile::thinksmart_view();
        controller.runtime().ctx.set_orientation_snapshot(
            quack_agent::state::DisplayOrientationSnapshot {
                active_stance: "landscape".into(),
                rotation_deg: 270,
                viewport: [1280, 800],
                sensor_available: true,
            },
        );
        let (core_tx, core_rx) = mpsc::channel();
        let (ui_tx, ui_rx) = mpsc::channel();
        let backlight = scratch.0.join("brightness");
        std::fs::write(&backlight, "600").unwrap();
        std::fs::write(scratch.0.join("max_brightness"), "4095").unwrap();
        quack::settings::Settings::in_dir(&scratch.0).save_night(false, 23, 7);
        let ui = Ui::new(
            prepared.screen,
            None,
            UiOptions {
                locales: locale::repo_locales(),
                language: "en".into(),
                sample_weather: false,
                demo: None,
                screen: ScreenOptions {
                    backlight: scratch.0.display().to_string(),
                    animations: true,
                    ..Default::default()
                },
                state_dir: Some(scratch.0.clone()),
                ha_linked: with_home,
                ha_host: None,
                setup_at_start: false,
                first_start: FirstStart {
                    language: false,
                    home_assistant: false,
                },
                link: None,
                quack_managed_character: true,
            },
            core_tx.clone(),
        )
        .unwrap();
        ui.show(quack::core::Phase::Home);
        ui.tick_clock();

        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            Curve {
                min_amp: 47,
                max_amp: 85,
                step: 5,
            },
            Output::Memory(61),
            None,
        );
        let core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: quack::timers::Timers::in_memory(),
                alarms: quack::alarms::Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            controller.clone(),
            core_tx.clone(),
        );
        let mut driver = QuackUiDriver::new(controller.clone(), player.clone(), core_tx.clone());
        driver.wire_callbacks(&ui.screen);
        driver.wire_brightness(&ui);
        driver.sync_now(&ui.screen);

        let mut harness = Self {
            ui,
            controller,
            player,
            core_tx,
            fb_window,
            orientation_profile,
            applied_rotation: 270,
            driver,
            core,
            core_rx,
            ui_rx,
            backlight,
            pcm: Vec::new(),
            _scratch: scratch,
        };
        if with_home {
            assert!(
                harness.wait(Duration::from_secs(3), |h| h
                    .controller
                    .runtime()
                    .ctx
                    .has_home_snapshot()),
                "Home fixture never refreshed"
            );
        }
        harness
    }

    pub fn tick(&mut self) -> Duration {
        while let Ok(event) = self.core_rx.try_recv() {
            self.core.handle(event);
        }
        while let Ok(command) = self.ui_rx.try_recv() {
            self.ui.apply(command);
        }
        let desired_rot = self
            .orientation_profile
            .resolve_rotation(self.driver.orientation_mode(), self.applied_rotation);
        if desired_rot != self.applied_rotation {
            let delta_deg = quack::ui::orientation::signed_rotation_delta_deg(
                self.applied_rotation,
                desired_rot,
            );
            self.applied_rotation = desired_rot;
            self.ui.screen.set_orient_delta_deg(delta_deg);
            let (lw, lh) = quack::ui::orientation::logical_size_for(800, 1280, desired_rot);
            if let Some(win) = &self.fb_window {
                win.set_size(slint::PhysicalSize::new(lw, lh));
                // Force one software render pass so resized item geometry & TouchArea bounds
                // are materialized immediately (as the live 60 fps display loop does).
                let _ = self.ui.screen.window().take_snapshot();
            }
            self.driver.set_orientation_snapshot(
                quack_agent::state::DisplayOrientationSnapshot {
                    active_stance: if lw < lh { "portrait" } else { "landscape" }.into(),
                    rotation_deg: desired_rot,
                    viewport: [lw, lh],
                    sensor_available: true,
                },
            );
        }
        slint::platform::update_timers_and_animations();
        let start = Instant::now();
        self.ui.poll();
        self.driver.poll(&self.ui.screen, self.ui.phase());
        let elapsed = start.elapsed();
        self.ui.step();
        let (samples, events) = self.player.render_frames_with_events(480, 1);
        self.pcm.extend(samples);
        for event in events {
            self.core.handle(CoreEvent::Audio(event));
        }
        elapsed
    }

    pub fn wait(&mut self, timeout: Duration, mut ready: impl FnMut(&Self) -> bool) -> bool {
        let end = Instant::now() + timeout;
        loop {
            self.tick();
            if ready(self) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn tick_core(&mut self) {
        self.core.tick_timers();
    }

    pub fn settle(&mut self, duration: Duration) {
        // Materialize lazy repeaters/conditionals (e.g. FamilyMember entrance timers) on frame 0.
        let _ = self.ui.screen.window().take_snapshot();
        self.wait(duration, |_| false);
    }

    pub fn call(&self, name: &str, args: Value) -> Value {
        let result = self
            .controller
            .invoke_sync(CallerPrincipal::MaintainerCli, name, args);
        assert!(result.ok, "{name}: {}", result.output);
        result.output
    }

    pub fn app(&mut self, app: &str) {
        self.call("app.open", json!({"app": app}));
        self.tick();
    }

    pub fn snap(&self) -> Value {
        self.driver.qa_snapshot(&self.ui.screen)
    }

    pub fn gesture(&self, points: &[[f32; 2]]) {
        touch(self.ui.screen.window(), points).unwrap();
    }

    pub fn save(&self, path: &Path) {
        save_png(&self.ui.screen, path).unwrap();
    }

    pub fn start_voice(&self) -> Arc<ScriptedVoice> {
        let session = Arc::new(ScriptedVoice::default());
        self.controller.inject_qa_voice(session.clone());
        self.core_tx.send(CoreEvent::Ui(UiEvent::Talk)).unwrap();
        session
    }

    pub fn sound_fixture(&self, id: &str) {
        let dir = self.controller.packs_dir().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let visual = dir.join("visual.png");
        std::fs::copy(
            repo()
                .join("crates/spike-ui/fixtures/sounds")
                .join(if id == "dump-truck" {
                    "dump-truck.png"
                } else {
                    "mallard-duck.png"
                }),
            &visual,
        )
        .unwrap();
        let first_take = format!("{id}-take-1");
        // Period 96 (5 exact cycles per 480-sample window) is orthogonal to both 240 (intro)
        // and 60 (followup) so randomized first-play selection never leaks into intro detection.
        for (take, period) in [(first_take.as_str(), 71), ("pond", 96)] {
            let mut wave = hound::WavWriter::create(
                dir.join(format!("{take}.wav")),
                hound::WavSpec {
                    channels: 1,
                    sample_rate: 48_000,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )
            .unwrap();
            for i in 0..24_000 {
                let sample = if i % period < period / 2 {
                    20_084i16
                } else {
                    -20_084
                };
                wave.write_sample(sample).unwrap();
            }
            wave.finalize().unwrap();
        }
        self.controller
            .runtime()
            .ctx
            .sounds
            .register_pack(SoundPackEntry::from_pack_dir(&dir).unwrap());
        self.controller.mark_ui_dirty();
    }
}
