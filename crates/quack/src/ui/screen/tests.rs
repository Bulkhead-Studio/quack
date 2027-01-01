// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unit tests for `ui::screen`.

use super::*;

#[path = "../../../tests/support/character_fixtures.rs"]
mod character_fixtures;

fn synthetic_alfred(dir: &Path) -> Rc<character::Character> {
    let chars = dir.join("characters");
    character_fixtures::install(&chars);
    Rc::new(character::load(&chars.join("alfred")).unwrap())
}

#[test]
fn canvas_stay_on_holds_ambient_brightness_and_page_but_yields_to_sleep_and_night() {
    use super::super::renderer::{Kind, prepare_fb};
    use quack_agent::state::FocusMode;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let curve = Curve {
        dark: (
            0.2,
            Levels {
                idle: 40,
                active: 400,
            },
        ),
        room: (
            20.0,
            Levels {
                idle: 600,
                active: 2200,
            },
        ),
        bright: (
            100.0,
            Levels {
                idle: 1200,
                active: 4095,
            },
        ),
    };
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            auto: Some(curve),
            awake_seconds: 0.,
            animations: false,
            ..Default::default()
        },
        state_dir: None,
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    ui.apply(UiCommand::QuackFocus(FocusMode::Off));
    ui.show(Phase::Home);
    ui.auto.borrow_mut().as_mut().unwrap().feed(20.);
    Screen::set_page(&ui.screen, "play");
    ui.desk.borrow_mut().touched = Some(Instant::now() - PAGE_IDLE - Duration::from_secs(1));
    ui.screen.set_quack_canvas_active(true);
    ui.screen.set_quack_canvas_stay_on(true);
    ui.tick_clock();
    assert_eq!(
        ui.backlight_level(),
        Some(2200),
        "use ambient active brightness"
    );
    assert_eq!(
        ui.screen.get_page(),
        "play",
        "do not auto-navigate under a held board"
    );

    for page in ["play", "cameras"] {
        Screen::set_page(&ui.screen, page);
        ui.sleep();
        ui.step();
        assert_eq!(
            ui.backlight_level(),
            Some(0),
            "manual sleep must win above {page}"
        );
        ui.wake(WakeSource::Touch);
        assert_eq!(ui.backlight_level(), Some(2200));
    }

    Screen::set_page(&ui.screen, "home");
    ui.apply(UiCommand::QuackFocus(FocusMode::Sleep));
    ui.tick_clock();
    assert!(ui.desk.borrow().night_shown);
    assert_eq!(
        ui.backlight_level(),
        Some(40),
        "night mode overrides Stay On"
    );
    ui.apply(UiCommand::QuackFocus(FocusMode::Off));
    ui.screen.set_quack_canvas_stay_on(false);
    Screen::set_page(&ui.screen, "play");
    ui.desk.borrow_mut().touched = Some(Instant::now() - PAGE_IDLE - Duration::from_secs(1));
    ui.tick_clock();
    assert_eq!(
        ui.backlight_level(),
        Some(600),
        "ordinary canvases keep normal dimming"
    );
    assert_eq!(ui.screen.get_page(), "home");
}

#[test]
fn mirror_edge_swipe_only_handles_input_while_mirroring_is_visible() {
    use super::super::renderer::{Kind, prepare_fb};
    use super::super::webview::CasaScreen as _;
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let w = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap().screen;
    w.set_still(true);
    w.casa_set_edge("right");
    w.set_mirror(true, "Phone", 1280, 800);
    let swipe = || {
        let start = LogicalPosition::new(1270.0, 400.0);
        let end = LogicalPosition::new(1000.0, 400.0);
        let button = PointerEventButton::Left;
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: start });
        w.window().dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button,
        });
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: end });
        w.window().dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button,
        });
    };
    for page in ["more", "settings"] {
        w.set_page(page.into());
        swipe();
        assert_eq!(w.get_page(), page);
    }
    w.set_page("mirror".into());
    // A ringing timer covers the mirror without changing the underlying page.
    w.set_state("ringing".into());
    swipe();
    assert_eq!(w.get_page(), "mirror", "a hidden mirror received the swipe");
    w.set_state("home".into());
    swipe();
    assert_eq!(w.get_page(), "home", "the visible mirror should go home");
}

#[test]
fn quack_control_tray_reports_the_live_bluetooth_proxy_as_read_only() {
    use slint::Model as _;

    let dir = std::env::temp_dir().join(format!("quack-control-bt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    ui.bt_cache
        .finish_refresh(BtStatus::BtProxy { active: true }, Some(false));
    ui.refresh_control();

    let tiles: Vec<_> = ui.screen.get_control_tiles().iter().collect();
    let keys: Vec<_> = tiles.iter().map(|tile| tile.key.as_str()).collect();
    assert_eq!(keys, ["wifi", "bluetooth", "mic", "focus", "presence", "settings"]);
    assert_eq!(tiles[1].label.as_str(), "Bluetooth");
    assert_eq!(tiles[1].status.as_str(), "Active");
    assert!(tiles[1].enabled && tiles[1].on && !tiles[1].tappable);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn music_volume_key_toggles_the_shared_hud_and_preserves_a_drag() {
    let dir = std::env::temp_dir().join(format!("quack-volume-key-{}", std::process::id()));
    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    let screen = &ui.screen;
    Screen::set_page(screen, "airplay");
    screen.invoke_volume_hud_toggled();
    assert!(screen.get_volume_shown() && ui.volume_timer.running());
    screen.invoke_volume_hud_drag_changed(true);
    screen.invoke_volume_hud_toggled();
    assert!(screen.get_volume_shown() && !ui.volume_timer.running());
    screen.invoke_volume_hud_drag_changed(false);
    screen.invoke_volume_hud_toggled();
    assert!(!screen.get_volume_shown() && !ui.volume_timer.running());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn brightness_hud_reveals_auto_hides_suspends_on_drag_excludes_volume_and_ignores_boot_or_lux() {
    let dir = std::env::temp_dir().join(format!(
        "quack-brightness-hud-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bl_path = dir.join("brightness");
    std::fs::write(&bl_path, "2000\n").unwrap();
    std::fs::write(dir.join("max_brightness"), "4095\n").unwrap();

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let curve = Curve {
        dark: (0.2, super::super::backlight::Levels { idle: 40, active: 400 }),
        room: (20.0, super::super::backlight::Levels { idle: 600, active: 2200 }),
        bright: (100.0, super::super::backlight::Levels { idle: 1200, active: 4095 }),
    };
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            backlight: dir.display().to_string(),
            levels: super::super::backlight::Levels {
                active: 4095,
                idle: 1200,
            },
            auto: Some(curve),
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    let screen = &ui.screen;

    // 1. Boot state: BrightnessHud stays hidden (no boot popup).
    assert!(!screen.get_brightness_shown());
    assert!(!ui.brightness_timer.running());

    // 2. Silent ambient lux auto-brightness + sunrise (`reveal: false`) never pop BrightnessHud.
    let _ = ui.auto.borrow_mut().as_mut().unwrap().feed(100.0);
    ui.step();
    assert!(!screen.get_brightness_shown());
    assert!(!ui.brightness_timer.running());
    ui.apply(crate::core::UiCommand::Brightness {
        percent: 45,
        reveal: false,
    });
    assert!(
        !screen.get_brightness_shown() && !ui.brightness_timer.running(),
        "silent brightness update (reveal=false) must not pop BrightnessHud"
    );

    // 3. Explicit brightness command (`reveal: true`) shows BrightnessHud and starts auto-hide timer.
    ui.apply(crate::core::UiCommand::Brightness {
        percent: 72,
        reveal: true,
    });
    assert!(screen.get_brightness_shown());
    assert!(ui.brightness_timer.running());
    assert!(!screen.get_volume_shown());

    // 4. Drag rescue: pointer hold suspends auto-hide timer; release restarts it.
    screen.invoke_brightness_hud_drag_changed(true);
    assert!(screen.get_brightness_shown());
    assert!(
        !ui.brightness_timer.running(),
        "auto-hide timer must suspend while dragging BrightnessHud"
    );
    screen.invoke_brightness_hud_drag_changed(false);
    assert!(screen.get_brightness_shown());
    assert!(
        ui.brightness_timer.running(),
        "auto-hide timer must resume on BrightnessHud pointer release"
    );

    // 5. Mutual exclusivity: showing VolumeHud dismisses BrightnessHud, and vice versa.
    ui.apply(crate::core::UiCommand::Volume {
        percent: 55,
        muted: false,
        reveal: true,
    });
    assert!(screen.get_volume_shown() && ui.volume_timer.running());
    assert!(!screen.get_brightness_shown() && !ui.brightness_timer.running());

    ui.apply(crate::core::UiCommand::Brightness {
        percent: 64,
        reveal: true,
    });
    assert!(screen.get_brightness_shown() && ui.brightness_timer.running());
    assert!(!screen.get_volume_shown() && !ui.volume_timer.running());

    // 6. Opening Control Tray hides top HUD bars and suppresses HUD flashes while Control Tray is open.
    ui.open_control();
    assert!(!screen.get_brightness_shown() && !screen.get_volume_shown());
    ui.apply(crate::core::UiCommand::Brightness {
        percent: 88,
        reveal: true,
    });
    assert!(
        !screen.get_brightness_shown(),
        "BrightnessHud must not flash over an open Control Tray"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// First-start routing and wake-sensitivity controls on a headless window.
#[test]
fn first_start_and_wake_controls_do_something() {
    let dir = std::env::temp_dir().join(format!("home-companion-first-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        Path::new(""),
        0,
    )
    .unwrap();
    let character = synthetic_alfred(&dir);
    let (tx, rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: locale::DEFAULT.into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: true,
        first_start: crate::settings::FirstStart {
            language: true,
            home_assistant: true,
        },
        link: None,
        quack_managed_character: false,
    };
    let ui = Ui::new(prepared.screen, character, opts, tx).unwrap();
    let w = &ui.screen;
    // Without a Home Assistant URL configured, boot cleanly straight to the clock.
    assert_eq!(w.get_page(), "home");
    // "Later" persists in settings.
    let s = Settings::in_dir(&dir);
    w.invoke_setup_later();
    assert!(s.setup_later());
    // Settings → wake sensitivity: normal at first, clamped at [-1, 1], sent to core.
    assert_eq!(w.get_wake_step(), 0);
    let _ = rx.try_iter().count();
    w.invoke_wake_step_changed(1);
    assert_eq!(w.get_wake_step(), 1);
    w.invoke_wake_step_changed(5);
    assert_eq!(w.get_wake_step(), 1, "clamped");
    w.invoke_wake_step_changed(-1);
    assert_eq!(w.get_wake_step(), -1);
    let sent: Vec<WakeSensitivity> = rx
        .try_iter()
        .filter_map(|e| match e {
            CoreEvent::Ui(UiEvent::WakeSensitivity(s)) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        [
            WakeSensitivity::More,
            WakeSensitivity::More,
            WakeSensitivity::Less
        ]
    );
    drop(ui);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The OK on one of Home Assistant's cards fires `home_companion_card_ok` with the card's id:
/// by day, with do not disturb on and with the night layout; never for a card without an id,
/// one that Home Assistant takes away, or a second tap on a card that is gone.
#[test]
fn card_ok_tells_home_assistant() {
    use crate::ha::events::{CardEvent, HaCard};
    let dir =
        std::env::temp_dir().join(format!("home-companion-cardok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        Path::new(""),
        0,
    )
    .unwrap();
    let character = synthetic_alfred(&dir);
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: locale::DEFAULT.into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: false,
    };
    let ui = Ui::new(prepared.screen, character, opts, tx).unwrap();
    let (hub, fired) = std::sync::mpsc::channel();
    ui.set_hub(hub);
    let show = |id: Option<&str>| {
        HubMsg::Card(CardEvent::Show(HaCard {
            id: id.map(String::from),
            title: Some("Task".into()),
            text: "Text".into(),
            icon: None,
            seconds: None,
        }))
    };
    // The OK of the first card of Home Assistant on the home, whatever else is shown.
    let tap = |ui: &Ui<_>| {
        let i = ui
            .card_kinds
            .borrow()
            .iter()
            .position(|k| cards::HA_KINDS.contains(k))
            .expect("a card of Home Assistant on the home");
        ui.ha_card_ok(i)
    };
    let ids = |rx: &std::sync::mpsc::Receiver<HubCmd>| -> Vec<(String, serde_json::Value)> {
        rx.try_iter()
            .filter_map(|c| match c {
                HubCmd::Fire { event_type, data } => Some((event_type, data)),
            })
            .collect()
    };
    let ok = |id: &str| {
        vec![(
            "home_companion_card_ok".to_string(),
            serde_json::json!({"id": id}),
        )]
    };

    // By day: the tap takes the card away and tells Home Assistant its id.
    ui.apply_hub(show(Some("a")));
    assert!(tap(&ui));
    assert_eq!(ids(&fired), ok("a"));
    // Taken away by Home Assistant: nothing fired.
    ui.apply_hub(show(Some("b")));
    ui.apply_hub(HubMsg::Card(CardEvent::Dismiss("b".into())));
    assert!(ids(&fired).is_empty());
    // A card without an id: the tap works, no event.
    ui.apply_hub(show(None));
    assert!(tap(&ui));
    assert!(ids(&fired).is_empty());
    // Do not disturb: the tap is what counts.
    ui.set_dnd(Some(now_unix() as u64 + 3600));
    assert!(ui.dnd_on());
    ui.apply_hub(show(Some("c")));
    assert!(tap(&ui));
    assert_eq!(ids(&fired), ok("c"));
    ui.set_dnd(None);
    // The night layout (dimmed): the same. A toggle: at night (the CI ran at 23:05) it is on
    // already and one toggle would turn it off.
    if !ui.desk.borrow().night_now {
        ui.toggle_night();
    }
    assert!(ui.desk.borrow().night_now);
    ui.apply_hub(show(Some("d")));
    assert!(tap(&ui));
    assert_eq!(ids(&fired), ok("d"));
    drop(ui);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
mod wifi_tests {
    #[test]
    fn wifi_bars_from_iw_link() {
        use super::parse_wifi_level as p;
        assert_eq!(p("Not connected."), 0);
        assert_eq!(
            p("Connected to x (on wlan0)\n\tSSID: Casa\n\tsignal: -26 dBm\n"),
            4
        );
        assert_eq!(p("\tsignal: -61 dBm"), 3);
        assert_eq!(p("\tsignal: -70 dBm"), 2);
        assert_eq!(p("\tsignal: -82 dBm"), 1);
    }

    #[test]
    fn wifi_cache_coalesces_and_updates_without_blocking() {
        let cache = super::WifiCache::new();
        assert_eq!(cache.ssid(), None);
        assert_eq!(cache.level(), -1);
        assert_eq!(cache.revision(), 0);
        assert!(cache.try_start_refresh());
        assert!(!cache.try_start_refresh(), "concurrent probe must coalesce");
        cache.finish_refresh(Some("QuackNet".into()), 4);
        assert_eq!(cache.ssid().as_deref(), Some("QuackNet"));
        assert_eq!(cache.level(), 4);
        assert_eq!(cache.revision(), 1);
        assert!(cache.try_start_refresh(), "refreshable again after finish");
        cache.abort_refresh();
        assert!(cache.try_start_refresh(), "refreshable again after abort");
    }

    #[test]
    fn bt_proxy_cache_coalesces_and_tracks_shutter_without_blocking() {
        let cache = super::BtProxyCache::new();
        assert_eq!(cache.status(), super::BtStatus::Absent);
        assert_eq!(cache.lens_covered(), None);
        assert_eq!(cache.revision(), 0);
        assert!(cache.try_start_refresh());
        assert!(!cache.try_start_refresh(), "concurrent probe must coalesce");
        cache.finish_refresh(super::BtStatus::BtProxy { active: true }, Some(false));
        assert_eq!(cache.status(), super::BtStatus::BtProxy { active: true });
        assert_eq!(cache.lens_covered(), Some(false));
        assert_eq!(cache.revision(), 1);
        assert!(cache.try_start_refresh());
        cache.finish_refresh(super::BtStatus::BlueZ { active: false }, Some(true));
        assert_eq!(cache.status(), super::BtStatus::BlueZ { active: false });
        assert_eq!(cache.lens_covered(), Some(true));
        assert_eq!(cache.revision(), 2);
    }
}

#[test]
fn immediate_brightness_writes_hardware_and_bypasses_night_clamp_and_night_toggles_immediately() {
    let dir = std::env::temp_dir().join(format!(
        "home-companion-bright-night-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bl_path = dir.join("brightness");
    std::fs::write(&bl_path, "600").unwrap();
    std::fs::write(dir.join("max_brightness"), "4095").unwrap();

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            backlight: dir.display().to_string(),
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    ui.show(Phase::Home);
    let seen_night = Rc::new(Cell::new(None));
    let seen_clone = Rc::clone(&seen_night);
    ui.on_night_override_changed(move |on| seen_clone.set(Some(on)));

    // Open control tray, then toggle Night ON: tray closes & Night applies immediately.
    ui.open_control();
    assert!(ui.screen.get_control_open());
    if ui.is_night_active() {
        ui.toggle_night();
        ui.open_control();
    }
    ui.toggle_night();
    assert!(ui.is_night_active());
    assert!(ui.desk.borrow().night_shown);
    assert!(!ui.screen.get_control_open());
    assert_eq!(seen_night.get(), Some(true));

    // Explicit manual brightness drag writes hardware immediately (0 ms fade) and is NOT
    // clamped by night_levels!
    ui.set_brightness_immediate(90);
    let written: u32 = std::fs::read_to_string(&bl_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        written > 3000,
        "manual 90% brightness must write immediately without night clamp, got {written}"
    );
    ui.step();
    let after_step: u32 = std::fs::read_to_string(&bl_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        after_step > 3000,
        "step() must not clamp explicit manual brightness to night_levels, got {after_step}"
    );

    // Each video surface remains open and at its active level after the page idle
    // deadline, including if the display was asleep when the surface appeared.
    for page in ["cameras", "youtube", super::super::mirror::PAGE] {
        if page == super::super::mirror::PAGE {
            ui.set_mirror(Some(MirrorInfo { source: "Test sender".into(), width: 640, height: 480 }));
        }
        Screen::set_page(&ui.screen, page);
        ui.desk.borrow_mut().touched = Some(Instant::now() - PAGE_IDLE - Duration::from_secs(1));
        ui.motion.borrow_mut().awake.sleep(Instant::now());
        ui.tick_clock();
        assert_eq!(ui.screen.get_page(), page);
        ui.sleep();
        ui.screen_off();
        assert!(!ui.motion.borrow().awake.is_asleep(), "{page}");
        assert_eq!(ui.motion.borrow().backlight.current(), Some(after_step), "{page}");
    }

    drop(ui);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_dialogue_only_records_settled_exchanges_and_rejects_stale_sessions() {
    let mut dialogue = LiveDialogue::default();
    assert_eq!(dialogue.update(1, DialogueUpdate::Start), None);
    assert_eq!(dialogue.update(1, DialogueUpdate::Heard("First question".into())), None);
    assert_eq!(dialogue.update(1, DialogueUpdate::Answer("Wrong answer".into())), None);
    assert_eq!(dialogue.rows(), [
        ("user".into(), "First question".into()),
        ("character".into(), "Wrong answer".into()),
    ]);
    assert_eq!(dialogue.update(1, DialogueUpdate::Clear), None);
    assert!(dialogue.rows().is_empty());

    assert_eq!(dialogue.update(1, DialogueUpdate::Heard("New question".into())), None);
    assert_eq!(dialogue.update(1, DialogueUpdate::Answer("Right".into())), None);
    let finalized = ("New question".to_string(), "Right answer".to_string());
    assert_eq!(dialogue.update(1, DialogueUpdate::Complete {
        heard: finalized.0.clone(),
        answer: finalized.1.clone(),
        playback_pending: false,
        save_shared_history: true,
        exchange_id: None,
    }), Some(finalized));
    assert!(dialogue.heard.is_empty() && dialogue.answer.is_empty());
    assert_eq!(dialogue.rows(), [
        ("user".into(), "New question".into()),
        ("character".into(), "Right answer".into()),
    ]);

    dialogue.update(2, DialogueUpdate::Start);
    assert_eq!(dialogue.update(1, DialogueUpdate::Complete {
        heard: "Stale question".into(),
        answer: "Stale answer".into(),
        playback_pending: false,
        save_shared_history: true,
        exchange_id: None,
    }), None);
    assert!(dialogue.rows().is_empty());
}

#[test]
fn live_dialogue_keeps_the_most_recent_exchanges_in_role_order() {
    let mut dialogue = LiveDialogue::default();
    dialogue.update(1, DialogueUpdate::Start);
    for i in 0..=LIVE_DIALOGUE_EXCHANGES {
        dialogue.update(1, DialogueUpdate::Complete {
            heard: format!("Question {i}"),
            answer: format!("Answer {i}"),
            playback_pending: false,
            save_shared_history: true,
            exchange_id: None,
        });
    }
    let rows = dialogue.rows();
    assert_eq!(rows.len(), 2 * LIVE_DIALOGUE_EXCHANGES);
    assert_eq!(rows[0], ("user".into(), "Question 1".into()));
    assert_eq!(rows[1], ("character".into(), "Answer 1".into()));
    assert_eq!(rows.last().unwrap(), &("character".into(), format!("Answer {LIVE_DIALOGUE_EXCHANGES}")));
}


#[test]
fn live_dialogue_playback_settlement_and_hard_stop_respect_active_caption() {
    let mut dialogue = LiveDialogue::default();
    dialogue.update(1, DialogueUpdate::Start);
    dialogue.update(1, DialogueUpdate::Complete {
        heard: "First prompt".into(),
        answer: "First reply".into(),
        playback_pending: true,
        save_shared_history: true,
        exchange_id: None,
    });
    assert_eq!(dialogue.caption(), ("First prompt", "First reply"));
    assert_eq!(dialogue.rows().len(), 2, "playback preview must not duplicate thread rows");

    dialogue.update(1, DialogueUpdate::Heard("Next prompt".into()));
    assert_eq!(dialogue.caption(), ("Next prompt", ""));
    dialogue.update(1, DialogueUpdate::PlaybackSettled);
    assert_eq!(dialogue.caption(), ("Next prompt", ""));
    assert_eq!(dialogue.rows(), [
        ("user".into(), "First prompt".into()),
        ("character".into(), "First reply".into()),
        ("user".into(), "Next prompt".into()),
    ]);

    dialogue.end();
    assert_eq!(dialogue.caption(), ("", ""));
    assert_eq!(dialogue.update(1, DialogueUpdate::Complete {
        heard: "Next prompt".into(),
        answer: "Late reply".into(),
        playback_pending: false,
        save_shared_history: true,
        exchange_id: None,
    }), None);
    assert_eq!(dialogue.rows().len(), 2);
}


#[test]
fn isolated_memory_closure_forgets_finalized_and_partial_text() {
    let mut dialogue = LiveDialogue::default();
    dialogue.update(1, DialogueUpdate::Start);
    dialogue.update(1, DialogueUpdate::Complete {
        heard: "Fixture question".into(),
        answer: "Fixture private reply".into(),
        playback_pending: true,
        save_shared_history: false,
        exchange_id: None,
    });
    assert!(!dialogue.rows().is_empty());
    dialogue.update(1, DialogueUpdate::ForgetThread);
    dialogue.update(1, DialogueUpdate::Answer("Late text".into()));
    assert!(dialogue.rows().is_empty());
    assert_eq!(dialogue.caption(), ("", ""));
}

#[test]
fn home_music_card_requires_audio_session_and_tracks_pause() {
    use slint::Model as _;

    let dir = std::env::temp_dir().join(format!("quack-home-music-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    ui.show(Phase::Home);

    let mut session = crate::airplay::NowPlaying::default();
    session.source = "Sender".into();
    ui.apply(UiCommand::Music(Some(session.clone())));
    assert!(
        ui.screen
            .get_cards()
            .iter()
            .all(|card| card.kind.as_str() != "music"),
        "connection metadata without audio must not flash a Home music card"
    );

    session.title = "Night Drive".into();
    session.artist = "Quack Quartet".into();
    ui.apply(UiCommand::Music(Some(session.clone())));
    let paused_card = ui
        .screen
        .get_cards()
        .iter()
        .find(|card| card.kind.as_str() == "music")
        .expect("paused audio session should keep a Home music card");
    assert!(paused_card.paused);

    session.set_playing(true);
    ui.apply(UiCommand::Music(Some(session)));
    let playing_card = ui
        .screen
        .get_cards()
        .iter()
        .find(|card| card.kind.as_str() == "music")
        .expect("playing audio session should show a Home music card");
    assert!(!playing_card.paused);

    ui.screen.set_youtube_receiver_active(true);
    ui.poll();
    assert!(
        ui.screen
            .get_cards()
            .iter()
            .any(|card| card.kind.as_str() == "youtube"),
        "active YouTube TV receiver should show a Home card"
    );
    ui.screen.set_youtube_receiver_active(false);
    ui.poll();
    assert!(
        ui.screen
            .get_cards()
            .iter()
            .all(|card| card.kind.as_str() != "youtube"),
        "stopped YouTube TV receiver should clear the Home card"
    );

    drop(ui);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shell_history_treats_home_as_root_and_preserves_app_back_forward() {
    let mut history = wire::ShellHistory::new();

    // Navigating home -> apps -> quack-settings -> home must reset root cleanly so Back/Forward
    // on Home never jump into stale apps (Bug #5).
    history.observe("apps".into());
    history.observe("quack-settings".into());
    history.observe("home".into());
    assert_eq!(
        history.visit("home".into(), -1, true),
        "",
        "swiping Back on Home after returning via non-Back navigation must be a no-op"
    );
    assert_eq!(
        history.visit("home".into(), 1, true),
        "",
        "swiping Forward on Home must be a no-op"
    );

    // App-to-app Back and Forward still work across sibling screens.
    history.observe("apps".into());
    history.observe("quack-settings".into());
    assert_eq!(history.visit("quack-settings".into(), -1, false), "apps");
    assert_eq!(history.visit("quack-settings".into(), -1, true), "apps");
    assert_eq!(history.visit("apps".into(), 1, true), "quack-settings");
    assert_eq!(history.visit("quack-settings".into(), -1, true), "apps");
    // Previewing Back from apps to home does not clobber the stack until committed.
    assert_eq!(history.visit("apps".into(), -1, false), "home");
    assert_eq!(history.visit("apps".into(), 1, true), "quack-settings");
    // Committing Back all the way to home resets the stack root.
    assert_eq!(history.visit("quack-settings".into(), -1, true), "apps");
    assert_eq!(history.visit("apps".into(), -1, true), "home");
    assert_eq!(
        history.visit("home".into(), -1, true),
        "",
        "Back on Home after backing out of apps must be a no-op"
    );
    assert_eq!(
        history.visit("home".into(), 1, true),
        "",
        "Forward on Home after backing out of apps must be a no-op"
    );

    // Bottom-edge Home gesture (direction == 0) from deep inside an app resets to root.
    history.observe("apps".into());
    history.observe("quack-settings".into());
    assert_eq!(history.visit("quack-settings".into(), 0, true), "home");
    assert_eq!(history.visit("home".into(), -1, true), "");
    assert_eq!(history.visit("home".into(), 1, true), "");
}

#[test]
fn live_dialogue_sanitizes_heard_transcripts_against_spoken_languages() {
    let mut dialogue = LiveDialogue::default();
    dialogue.set_spoken_languages(vec!["en".into(), "he".into()]);
    dialogue.update(1, DialogueUpdate::Start);

    dialogue.update(1, DialogueUpdate::Heard("   Turn on the lamp   ".into()));
    assert_eq!(dialogue.caption(), ("Turn on the lamp", ""));
    assert_eq!(dialogue.rows(), [("user".into(), "Turn on the lamp".into())]);

    // Whitespace/empty ASR partials are suppressed and clear stale user text.
    dialogue.update(1, DialogueUpdate::Heard("   ".into()));
    assert_eq!(dialogue.caption(), ("", ""));
    assert!(dialogue.rows().is_empty());

    // Any transcript rejected by quack_agent::sanitize_input_transcript must stay out of rows.
    for candidate in ["   ", "こんにちは", "Buenos días"] {
        let expected = quack_agent::sanitize_input_transcript(candidate, &["en".into(), "he".into()])
            .unwrap_or_default();
        dialogue.update(1, DialogueUpdate::Heard(candidate.into()));
        assert_eq!(dialogue.caption().0, expected);
    }

    assert_eq!(
        dialogue.update(
            1,
            DialogueUpdate::Complete {
                heard: "   ".into(),
                answer: String::new(),
                playback_pending: false,
                save_shared_history: true,
                exchange_id: None,
            }
        ),
        None
    );
    assert!(dialogue.rows().is_empty());

    assert_eq!(
        dialogue.update(
            1,
            DialogueUpdate::Complete {
                heard: "   ".into(),
                answer: "Done.".into(),
                playback_pending: false,
                save_shared_history: true,
                exchange_id: None,
            }
        ),
        Some((String::new(), "Done.".into()))
    );
    assert_eq!(dialogue.rows(), [("character".into(), "Done.".into())]);
}

#[test]
fn ui_dialogue_reads_spoken_languages_from_settings_and_filters_thread_and_history() {
    use slint::Model as _;

    let dir = std::env::temp_dir().join(format!("quack-dialogue-asr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        r#"{"current":{"locale":{"ui_language":"en","spoken_languages":["en","he"]}}}"#,
    )
    .unwrap();
    crate::settings::Settings::in_dir(&dir)
        .save_keep_conversations(true)
        .unwrap();

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: crate::settings::FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
    assert_eq!(ui.configured_spoken_languages(), vec!["en", "he"]);

    ui.apply(UiCommand::Dialogue {
        session_id: 7,
        update: DialogueUpdate::Start,
    });
    ui.apply(UiCommand::Dialogue {
        session_id: 7,
        update: DialogueUpdate::Heard("Valid household question".into()),
    });
    let thread_texts: Vec<String> = ui
        .screen
        .get_dialogue_thread()
        .iter()
        .map(|row| row.text.to_string())
        .collect();
    assert_eq!(thread_texts, vec!["Valid household question"]);

    // Suppressed out-of-locale ASR hallucinations (Japanese/Spanish on baby babbling)
    // clear live thread user row and never persist to history.
    ui.apply(UiCommand::Dialogue {
        session_id: 7,
        update: DialogueUpdate::Heard("うん。ヘリコプター。".into()),
    });
    assert_eq!(ui.screen.get_dialogue_thread().row_count(), 0);

    let exchange_id = crate::history::next_exchange_id();
    ui.apply(UiCommand::Dialogue {
        session_id: 7,
        update: DialogueUpdate::Complete {
            heard: "¿Es el perro que quieres?".into(),
            answer: "Calm reply".into(),
            playback_pending: false,
            save_shared_history: true,
            exchange_id: Some(exchange_id),
        },
    });
    let exchanges = ui.history.borrow();
    assert_eq!(exchanges.exchanges().len(), 1);
    assert_eq!(exchanges.exchanges()[0].id, Some(exchange_id));
    assert_eq!(exchanges.exchanges()[0].said, "");
    assert_eq!(exchanges.exchanges()[0].answer, "Calm reply");
    drop(exchanges);

    drop(ui);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "qa")]
#[test]
fn docked_voice_bar_hides_raw_heard_and_keeps_settings_header_fixed() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{LogicalPosition, LogicalSize};

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let w = prepared.screen;
    w.set_still(true);
    w.set_page("quack-settings".into());

    let find_el = |tree: &serde_json::Value, label: &str, role: &str| {
        tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == label && el["role"] == role)
            .cloned()
    };
    let tap = |x: f32, y: f32| {
        let pos = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: pos });
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position: pos, button });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position: pos, button });
    };
    let swipe = |x0: f32, y0: f32, x1: f32, y1: f32| {
        let p0 = LogicalPosition::new(x0, y0);
        let p1 = LogicalPosition::new(x1, y1);
        let button = PointerEventButton::Left;
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: p0 });
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position: p0, button });
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: p1 });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position: p1, button });
    };

    for (width, height) in [(1280.0_f32, 800.0_f32), (800.0_f32, 1280.0_f32)] {
        Screen::window(&w).set_size(LogicalSize::new(width, height));
        Screen::set_state(&w, "listening");
        w.set_heard("Raw ASR babble".into());
        w.set_answer("".into());
        w.set_voice_tool_text("".into());
        w.set_false_wake_shown(false);

        let (tree, _) = w.qa_ui_tree();
        assert!(
            find_el(&tree, "Raw ASR babble", "Text").is_none(),
            "compact top bar must never display raw heard text ({width}x{height})"
        );
        assert!(
            find_el(&tree, "Read thread", "Button").is_none(),
            "docked voice bar must not expose a Read thread button ({width}x{height})"
        );
        assert!(
            find_el(&tree, "Stop", "Button").is_some(),
            "docked 112px voice bar must expose a Stop button ({width}x{height})"
        );
        let voice_bar = find_el(&tree, "Voice bar", "Button").expect("Voice bar gesture surface visible");
        let bar_y = voice_bar["bounds"][1].as_f64().unwrap();
        let bar_bottom = bar_y + voice_bar["bounds"][3].as_f64().unwrap();
        assert!(
            (bar_y - f64::from(height) + 124.0).abs() <= 0.5
                && (bar_bottom - f64::from(height) + 12.0).abs() <= 0.5,
            "Settings voice bar must sit at the bottom ({bar_y}..{bar_bottom})"
        );
        let settings_hdr = find_el(&tree, "Settings", "Text").expect("Settings header visible");
        let hdr_y = settings_hdr["bounds"][1].as_f64().unwrap();
        assert!(
            (0.0..86.0).contains(&hdr_y),
            "Settings header should stay at the top (y={hdr_y})"
        );

        let bar_cx = (voice_bar["bounds"][0].as_f64().unwrap() + voice_bar["bounds"][2].as_f64().unwrap() / 2.0) as f32;
        let bar_cy = (bar_y + voice_bar["bounds"][3].as_f64().unwrap() / 2.0) as f32;
        tap(bar_cx, bar_cy);
        assert_eq!(w.get_qa_voice_bar_height(), 112.0);
        swipe(bar_cx, bar_cy - 32.0, bar_cx, bar_cy + 32.0);
        assert!(!w.get_voice_thread_open());
        assert_eq!(w.get_qa_voice_bar_height(), 112.0);

        for standby in [false, true] {
            Screen::set_page(&w, "home");
            Screen::set_clock_standby(&w, standby);
            slint::platform::update_timers_and_animations();
            assert_eq!(w.get_qa_voice_bar_height(), 0.0, "Home standby={standby}");
            w.set_voice_thread_open(true);
            Screen::set_page(&w, "quack-settings");
            slint::platform::update_timers_and_animations();
            assert!(!w.get_voice_thread_open(), "navigation must discard the old voice surface");
            assert_eq!(w.get_qa_voice_bar_height(), 112.0);
        }

        // Photos take over even when launched from Settings. Dismissing
        // the saver during the same turn restores the docked bar.
        Screen::set_screensaver_active(&w, true);
        slint::platform::update_timers_and_animations();
        assert_eq!(w.get_qa_voice_bar_height(), 0.0, "Photos {width}x{height}");
        assert!(!w.get_home_receipt_surface());
        Screen::set_screensaver_active(&w, false);
        slint::platform::update_timers_and_animations();
        assert_eq!(w.get_qa_voice_bar_height(), 112.0);

        Screen::set_state(&w, "speaking");
        w.set_answer("Quack calm answer".into());
        w.set_voice_tool_text("Kitchen light · On".into());
        let (tree_speaking, _) = w.qa_ui_tree();
        assert!(find_el(&tree_speaking, "Quack calm answer", "Text").is_none());
        assert!(find_el(&tree_speaking, "Raw ASR babble", "Text").is_none());
        assert!(find_el(&tree_speaking, "Read thread", "Button").is_none());
        assert!(find_el(&tree_speaking, "Stop", "Button").is_some());
        let voice_bar_2 = find_el(&tree_speaking, "Voice bar", "Button").expect("Voice bar stays visible while speaking");
        let bar_bottom_2 = voice_bar_2["bounds"][1].as_f64().unwrap() + voice_bar_2["bounds"][3].as_f64().unwrap();
        let settings_pushed = find_el(&tree_speaking, "Settings", "Text").expect("Settings header visible");
        let pushed_y = settings_pushed["bounds"][1].as_f64().unwrap();
        assert!(
            (bar_bottom_2 - bar_bottom).abs() < 0.5 && (pushed_y - hdr_y).abs() < 0.5,
            "Settings and voice controls must remain anchored during phase changes"
        );

        // Swipe up on Voice bar dismisses the docked bar cleanly.
        swipe(bar_cx, bar_cy + 32.0, bar_cx, bar_cy - 40.0);
        let (tree_dismissed, _) = w.qa_ui_tree();
        assert!(
            find_el(&tree_dismissed, "Voice bar", "Button").is_none(),
            "swipe up on Voice bar must dismiss docked bar ({width}x{height})"
        );
        Screen::set_state(&w, "home");
        w.set_voice_tool_text("".into());
    }
}

#[cfg(feature = "qa")]
#[test]
fn home_receipt_stays_visible_for_six_seconds_after_the_turn() {
    use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
    use slint::ComponentHandle as _;

    init_no_event_loop();
    let w = crate::ui::sw::CompanionWindow::new().unwrap();
    w.set_still(true);
    w.show().unwrap();
    Screen::set_state(&w, "speaking");
    w.set_voice_tool_pill("Light is on", true, true);
    mock_elapsed_time(Duration::from_secs(3));
    Screen::set_state(&w, "home");
    mock_elapsed_time(Duration::ZERO);
    assert!(w.get_qa_voice_tool_pill_visible());
    mock_elapsed_time(Duration::from_millis(5_999));
    assert!(w.get_qa_voice_tool_pill_visible());
    mock_elapsed_time(Duration::from_millis(1));
    assert!(!w.get_qa_voice_tool_pill_visible());
}

#[cfg(feature = "qa")]
#[test]
fn muted_mic_status_row_clears_localized_clock_date_and_weather() {
    use slint::LogicalSize;

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let w = prepared.screen;
    w.set_still(true);
    w.set_page("home".into());
    w.set_clock_face("minimal".into());
    w.set_clock_show_date(true);
    w.set_date("Wednesday 30 September".into());
    w.set_weather_shown(true);
    w.set_temperature("22°".into());
    w.set_mic_off_line("Microphone off".into());
    w.set_mic_off(true);

    let find_text = |tree: &serde_json::Value, label: &str| {
        tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == label && el["role"] == "Text")
            .cloned()
    };

    for (width, height) in [(1280.0_f32, 800.0_f32), (800.0_f32, 1280.0_f32)] {
        Screen::window(&w).set_size(LogicalSize::new(width, height));
        w.set_active_timer_glance_text("".into());
        w.invoke_reveal_clock_controls();

        let (tree, _) = w.qa_ui_tree();
        let mic_el = find_text(&tree, "Microphone off").expect("muted mic status label present");
        let date_el = find_text(&tree, "Wednesday 30 September").expect("clock date label present");
        let status_bottom = mic_el["bounds"][1].as_f64().unwrap() + mic_el["bounds"][3].as_f64().unwrap();
        let date_top = date_el["bounds"][1].as_f64().unwrap();
        let date_right = date_el["bounds"][0].as_f64().unwrap() + date_el["bounds"][2].as_f64().unwrap();
        let mic_left = mic_el["bounds"][0].as_f64().unwrap();
        assert!(
            status_bottom + 8.0 <= date_top || date_right + 8.0 <= mic_left,
            "muted mic status ({mic_el:?}) must clear clock date ({date_el:?}) in {width}x{height}"
        );

        // With an active timer glance pill stacked above, status row and date must still stay clear.
        w.set_active_timer_glance_text("4:32".into());
        let (tree_timer, _) = w.qa_ui_tree();
        let mic_timer = find_text(&tree_timer, "Microphone off").expect("muted mic visible with timer pill");
        let date_timer = find_text(&tree_timer, "Wednesday 30 September").expect("clock date visible with timer pill");
        let timer_status_bottom =
            mic_timer["bounds"][1].as_f64().unwrap() + mic_timer["bounds"][3].as_f64().unwrap();
        let timer_date_top = date_timer["bounds"][1].as_f64().unwrap();
        let timer_date_right =
            date_timer["bounds"][0].as_f64().unwrap() + date_timer["bounds"][2].as_f64().unwrap();
        let timer_mic_left = mic_timer["bounds"][0].as_f64().unwrap();
        assert!(
            timer_status_bottom + 8.0 <= timer_date_top || timer_date_right + 8.0 <= timer_mic_left,
            "with timer glance pill, mic status ({mic_timer:?}) must clear date ({date_timer:?}) in {width}x{height}"
        );
    }
}

#[cfg(feature = "qa")]
#[test]
fn coupled_overlay_and_voice_state_guards() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{LogicalPosition, LogicalSize};

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let w = prepared.screen;
    Screen::window(&w).set_size(LogicalSize::new(1280.0, 800.0));
    w.set_still(true);
    w.set_page("home".into());

    let find_el = |tree: &serde_json::Value, label: &str, role: &str| {
        tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == label && el["role"] == role)
            .cloned()
    };

    // 1. Error -> swipe-up dismiss -> direct Listening transition must clear voice_dismissed
    // (full-screen stage on Home, docked Voice bar in apps).
    for (page, expect_bar) in [("home", false), ("quack-settings", true)] {
        w.set_page(page.into());
        Screen::set_state(&w, "error");
        assert!(w.get_qa_voice_error_visible());
        let (tree_err, _) = w.qa_ui_tree();
        assert!(find_el(&tree_err, "Voice bar", "Button").is_none());
        assert!(find_el(&tree_err, "Close", "Button").is_some());
        assert!(find_el(&tree_err, "Try again", "Button").is_some());

        let start = LogicalPosition::new(640.0, 64.0);
        let end = LogicalPosition::new(640.0, 10.0);
        let button = PointerEventButton::Left;
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: start });
        w.window()
            .dispatch_event(WindowEvent::PointerPressed { position: start, button });
        w.window()
            .dispatch_event(WindowEvent::PointerMoved { position: end });
        w.window()
            .dispatch_event(WindowEvent::PointerReleased { position: end, button });

        let (tree_dismissed, _) = w.qa_ui_tree();
        assert!(find_el(&tree_dismissed, "Voice bar", "Button").is_none());
        assert!(!w.get_qa_voice_error_visible());

        Screen::set_state(&w, "listening");
        let (tree_listening, _) = w.qa_ui_tree();
        assert!(!w.get_qa_voice_error_visible());
        assert_eq!(
            w.get_qa_voice_bar_height(),
            if expect_bar { 112.0 } else { 0.0 },
            "transitioning from dismissed Error to Listening on {page} must show active voice surface"
        );
        assert!(
            find_el(&tree_listening, "Stop", "Button").is_some(),
            "Stop button must be exposed on restored voice surface on {page}"
        );
        Screen::set_state(&w, "home");
    }
    w.set_page("home".into());

    // 2. Ringing clears Control Tray, Dialogs, and live Voice thread sheet.
    w.set_control_open(true);
    w.set_dialog("new-timer".into());
    w.set_voice_thread_open(true);
    assert!(w.get_control_open());
    assert_eq!(w.get_dialog(), "new-timer");
    assert!(w.get_voice_thread_open());

    Screen::set_state(&w, "ringing");
    assert!(!w.get_control_open(), "ringing must close control tray");
    assert!(w.get_dialog().is_empty(), "ringing must dismiss open dialog");
    assert!(!w.get_voice_thread_open(), "ringing must close live voice thread");
    assert!(!w.get_qa_control_visible(), "ringing must hide control tray");

    // 3. Night mode unmounts Canvas Stage and Sounds Overlay cleanly.
    Screen::set_state(&w, "home");
    w.set_night(false);
    w.set_clock_face("minimal".into());
    w.set_quack_canvas_title("Canvas Night Test".into());
    w.set_quack_canvas_active(true);
    let (tree_canvas, _) = w.qa_ui_tree();
    assert!(find_el(&tree_canvas, "Canvas Night Test", "Text").is_some());

    w.set_night(true);
    let (tree_canvas_night, _) = w.qa_ui_tree();
    assert!(
        find_el(&tree_canvas_night, "Canvas Night Test", "Text").is_none(),
        "is-night must hide QuackCanvasStage"
    );

    w.set_quack_canvas_active(false);
    w.set_night(false);
    w.set_sounds_title("Ocean Night Test".into());
    w.set_sounds_fullbleed(true);
    let (tree_sounds, _) = w.qa_ui_tree();
    assert!(find_el(&tree_sounds, "Ocean Night Test", "Text").is_some());

    w.set_night(true);
    let (tree_sounds_night, _) = w.qa_ui_tree();
    assert!(
        find_el(&tree_sounds_night, "Ocean Night Test", "Text").is_none(),
        "is-night must hide QuackSoundsOverlay"
    );
}

#[cfg(feature = "qa")]
#[test]
fn sounds_overlay_controls_do_not_flash_when_voice_bar_height_shrinks() {
    use slint::LogicalSize;

    let prepared = super::super::renderer::prepare_fb(
        super::super::renderer::Kind::Headless,
        std::path::Path::new(""),
        0,
    )
    .unwrap();
    let w = prepared.screen;
    Screen::window(&w).set_size(LogicalSize::new(1280.0, 800.0));
    w.set_still(false);
    w.set_night(false);
    w.set_sounds_title("Duck".into());
    w.set_sounds_fullbleed(true);
    w.set_sounds_controls_visible(false);
    w.set_quack_presence_near(false);

    let find_different = |tree: &serde_json::Value| {
        tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == "Different" && el["role"] == "Button")
            .cloned()
    };

    // Start in Speaking with voice bar open, then collapse voice bar back to Home.
    Screen::set_state(&w, "speaking");
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        slint::platform::update_timers_and_animations();
        let (tree, _) = w.qa_ui_tree();
        assert!(
            find_different(&tree).is_none(),
            "controls must stay hidden while voice bar opens"
        );
    }

    Screen::set_state(&w, "home");
    for step in 0..18 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        slint::platform::update_timers_and_animations();
        let (tree, _) = w.qa_ui_tree();
        assert!(
            find_different(&tree).is_none(),
            "bottom-right sound buttons flashed visible during voice-bar shrink step {step}: {tree}"
        );
    }

    // Explicitly revealing controls makes the bottom-right buttons visible.
    w.set_sounds_controls_visible(true);
    std::thread::sleep(std::time::Duration::from_millis(30));
    slint::platform::update_timers_and_animations();
    let (tree_shown, _) = w.qa_ui_tree();
    assert!(
        find_different(&tree_shown).is_some(),
        "revealing sound controls must show Different button"
    );
}
