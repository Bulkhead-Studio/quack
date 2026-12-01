// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unit tests for `ui::screen`.

use super::*;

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
    let character = std::rc::Rc::new(
        character::load(&character::repo_characters().join("alfred")).unwrap(),
    );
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
    let ui = Ui::new(prepared.screen, character, opts, tx).unwrap();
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
    let character =
        Rc::new(character::load(&character::repo_characters().join("alfred")).unwrap());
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
    let character =
        Rc::new(character::load(&character::repo_characters().join("alfred")).unwrap());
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
    let character =
        Rc::new(character::load(&character::repo_characters().join("alfred")).unwrap());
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
    let ui = Ui::new(prepared.screen, character, opts, tx).unwrap();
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
    let character = std::rc::Rc::new(
        character::load(&character::repo_characters().join("alfred")).unwrap(),
    );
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
    let ui = Ui::new(prepared.screen, character, opts, tx).unwrap();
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
