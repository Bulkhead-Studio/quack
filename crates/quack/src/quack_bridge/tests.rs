// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unit and integration tests for `quack_bridge`.

use super::*;

#[cfg(all(test, feature = "fbdev"))]
mod tests {
    use super::*;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::state::HomeEntity;

    struct SlowHome(std::sync::mpsc::SyncSender<()>);

    impl HomeAdapter for SlowHome {
        fn list_entities(&self) -> Vec<HomeEntity> {
            let _ = self.0.try_send(());
            std::thread::sleep(Duration::from_secs(2));
            Vec::new()
        }

        fn get_entity(&self, _: &str) -> Option<HomeEntity> {
            None
        }

        fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
            Err("read-only fixture".into())
        }

        fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
            Err("read-only fixture".into())
        }
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("quack-wave2-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn config(directory: &Path) -> Config {
        let mut config = Config::default();
        config.paths.state_dir = directory.display().to_string();
        config.audio.backend = "null".into();
        config
    }

    #[test]
    fn visible_screen_driver_reports_the_installed_board_and_dismissed_timer() {
        let temp = TestDirectory::new("visible-board");
        let config = config(&temp.0);
        let controller =
            QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver =
            QuackUiDriver::new(controller.clone(), audio::Player::headless(48_000), core_tx);
        let runtime = controller.runtime();
        runtime
            .ctx
            .canvas
            .set_generator(Arc::new(quack_agent::FixtureCanvasGenerator));
        Screen::set_state(screen, "home");
        Screen::set_page(screen, "home");
        driver.sync_now(screen);
        let show = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "canvas.show",
            json!({
                "brief":"Weekend breakfast", "template_kind":"board", "wait":true
            }),
        );
        assert!(show.ok, "{:?}", show.output);
        assert!(!runtime.live_screen_context_delta().contains("120 g"));
        driver.poll(screen, phase);
        let first = runtime.live_screen_context_delta();
        assert!(
            first.contains("foreground=canvas") && first.contains("120 g"),
            "{first}"
        );
        let result = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "canvas.interact",
            json!({
                "command":"check", "args":{"id":"flour"}
            }),
        );
        assert!(result.ok, "{:?}", result.output);
        driver.poll(screen, phase);
        let updated = runtime.live_screen_context_delta();
        assert!(updated.contains("checked=[flour]"), "{updated}");
        Screen::set_state(screen, "ringing");
        driver.poll(screen, phase);
        let alert = runtime.live_screen_context_delta();
        assert!(
            alert.contains("foreground=timer_ringing") && !alert.contains("120 g"),
            "{alert}"
        );
        Screen::set_state(screen, "home");
        driver.poll(screen, phase);
        let restored = runtime.live_screen_context_delta();
        let strip_gen = |s: &str| {
            if let Some(pos) = s.find("affordances(gen=")
                && let Some(end) = s[pos..].find(")=")
            {
                format!("{}affordances(gen=*){}", &s[..pos], &s[pos + end + 1..])
            } else {
                s.to_string()
            }
        };
        assert_ne!(restored, updated, "dismissing an overlay must advance monotonic screen_gen");
        assert_eq!(strip_gen(&restored), strip_gen(&updated));
    }

    #[test]
    fn sounds_library_projects_only_when_visible_and_changed() {
        use quack_agent::state::{LocaleConfig, SoundPackEntry};
        use slint::Model as _;

        let temp = TestDirectory::new("sounds-library-visibility");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        let ctx = &controller.runtime.ctx;
        let artwork = temp.0.join("owl.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([32, 64, 96, 255]))
            .save(&artwork)
            .unwrap();
        let mut pack = SoundPackEntry {
            id: "fixture-owl".into(),
            subject: "owl".into(),
            title: "Owl".into(),
            titles: [("en".into(), "Owl".into()), ("es".into(), "Búho".into())].into(),
            qualifier: None,
            generated: false,
            pinned: false,
            visual_path: artwork.display().to_string(),
            images: vec![quack_agent::state::SoundImage {
                focal_x: 0.29,
                focal_y: 0.52,
                portrait_mode: "matte".into(),
                ..quack_agent::state::SoundImage::new("photo", artwork.display().to_string())
            }],
            takes: Vec::new(),
            ..Default::default()
        };
        ctx.sounds.register_pack(pack.clone());
        let row = || screen.get_sounds_library_packs().iter().find(|r| r.id == "fixture-owl");
        let open = |app: &str| {
            let result = controller.invoke_sync(CallerPrincipal::TouchUi, "app.open", json!({"app": app}));
            assert!(result.ok, "{}", result.output);
        };

        driver.sync_now(screen);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert!(row().is_none(), "Clock refresh projected a hidden Sounds row");

        open("sounds");
        driver.poll(screen, phase);
        assert_eq!(screen.get_page(), "sounds-library");
        assert_eq!(row().unwrap().title, "Owl", "entry must expose the catalog in the same tick");
        let deadline = Instant::now() + Duration::from_secs(3);
        while row().unwrap().thumb.size().width == 0 && Instant::now() < deadline {
            driver.poll(screen, phase);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(row().unwrap().thumb.size().width > 0, "decoded thumbnail was not published");
        let frame = screen.get_sounds_pack_framing().iter().find(|f| f.id == "fixture-owl").unwrap();
        assert_eq!((frame.focal_x, frame.focal_y), (0.29, 0.52));
        assert_eq!(frame.portrait_mode, "matte");

        // A sentinel makes an otherwise invisible rebuild of unchanged rows observable.
        let model = screen.get_sounds_library_packs();
        let index = model.iter().position(|r| r.id == "fixture-owl").unwrap();
        let mut sentinel = row().unwrap();
        sentinel.title = "Model sentinel".into();
        model.set_row_data(index, sentinel);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert_eq!(row().unwrap().title, "Model sentinel");

        ctx.set_locale(LocaleConfig {
            ui_language: "es".into(),
            spoken_languages: vec!["es".into(), "en".into()],
            follow_spoken_language: true,
        });
        pack.pinned = true;
        ctx.sounds.register_pack(pack.clone());
        driver.poll(screen, phase);
        let updated = row().unwrap();
        assert_eq!(updated.title, "Búho");
        assert!(updated.subtitle.contains("Owl"));
        assert!(updated.pinned);
        assert!(updated.thumb.size().width > 0);

        ctx.sounds.remove_pack(&pack.id);
        driver.poll(screen, phase);
        assert!(row().is_none(), "visible removal was not projected");

        open("clock");
        driver.poll(screen, phase);
        ctx.sounds.register_pack(pack);
        driver.last_sync = Instant::now() - Duration::from_secs(1);
        driver.poll(screen, phase);
        assert!(row().is_none(), "a hidden install rebuilt the native catalog");
        open("sounds");
        driver.poll(screen, phase);
        assert_eq!(screen.get_page(), "sounds-library");
        assert_eq!(row().unwrap().title, "Búho");
        let deadline = Instant::now() + Duration::from_secs(3);
        while row().unwrap().thumb.size().width == 0 && Instant::now() < deadline {
            driver.poll(screen, phase);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!driver.sound_thumbs.is_empty());

        // Leaving Sounds Library must stop background decoding and clear Slint's hidden model
        // while keeping the bounded LRU `SoundThumbCache` warm for instant re-entry.
        open("clock");
        driver.poll(screen, phase);
        assert!(
            !driver.sound_thumbs.is_empty(),
            "bounded LRU thumbnails stay warm on leaving Sounds"
        );
        assert!(
            driver.asset_rx.is_none(),
            "background thumbnail worker stops on leaving Sounds"
        );
        assert_eq!(
            screen.get_sounds_library_packs().row_count(),
            0,
            "Slint Sounds model must clear on leaving Sounds"
        );

        open("sounds");
        driver.poll(screen, phase);
        assert!(
            row().unwrap().thumb.size().width > 0,
            "re-entering Sounds must publish retained thumbnail on the same tick"
        );
        assert!(
            driver.asset_rx.is_none(),
            "warm re-entry should not respawn thumbnail decoding"
        );
    }

    #[test]
    fn sounds_feature_stale_tap_never_requests_a_new_pack() {
        let temp = TestDirectory::new("sounds-feature-stale");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        QuackApplianceController::wire_screen_callbacks(screen, controller.clone());

        screen.invoke_sounds_pack_opened("removed-pack".into());
        controller.flush_touch_queue();
        let ctx = &controller.runtime.ctx;
        assert!(ctx.sounds.active().is_none());
        assert!(ctx.jobs.list(None, Some("sounds.create")).jobs.is_empty());
    }

    #[test]
    fn sounds_library_filters_by_category_origin_and_sort_via_sqlite() {
        use quack_agent::pack_index::PackRecord;
        use quack_agent::state::SoundPackEntry;
        use slint::Model as _;

        let temp = TestDirectory::new("sounds-library-filters-v3");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        let ctx = &controller.runtime.ctx;

        let seed = |id: &str, title: &str, cat: &str, generated: bool, pinned: bool, played: u64, plays: u64| {
            ctx.sounds.register_pack(SoundPackEntry {
                id: id.into(),
                subject: title.to_ascii_lowercase(),
                title: title.into(),
                titles: [("en".into(), title.into())].into(),
                category: Some(cat.into()),
                focal: (id == "zebra").then_some([0.5, 0.7]),
                generated,
                pinned,
                ..Default::default()
            });
            ctx.pack_index
                .upsert(&PackRecord {
                    canonical_id: id.into(),
                    subject: title.to_ascii_lowercase(),
                    title: title.into(),
                    category: cat.into(),
                    generated,
                    pinned,
                    last_played_at: played,
                    play_count: plays,
                    local_path: Some(format!("/packs/{id}")),
                    ..Default::default()
                })
                .unwrap();
        };

        seed("zebra", "Zebra", "animals", false, false, 100, 1);
        seed("dump-truck", "Dump Truck", "vehicles", false, true, 200, 9);
        seed("fire-dragon", "Fire Dragon", "fantasy", true, false, 500, 3);

        let open = controller.invoke_sync(CallerPrincipal::TouchUi, "app.open", json!({ "app": "sounds" }));
        assert!(open.ok, "{}", open.output);
        driver.poll(screen, phase);
        assert_eq!(screen.get_page(), "sounds-library");

        let ids = || -> Vec<String> {
            let frames = screen.get_sounds_pack_framing();
            let tiles = screen.get_sounds_library_packs();
            assert_eq!(frames.row_count(), tiles.row_count());
            for (framing, tile) in frames.iter().zip(tiles.iter()) {
                assert_eq!(framing.id, tile.id);
                let (category, y) = match tile.id.as_str() {
                    "zebra" => ("animals", 0.7),
                    "dump-truck" => ("vehicles", 0.25),
                    "fire-dragon" => ("fantasy", 0.25),
                    other => panic!("unexpected pack {other}"),
                };
                assert_eq!(framing.category.as_str(), category);
                assert_eq!([framing.focal_x, framing.focal_y], [0.5, y]);
            }
            screen
                .get_sounds_library_packs()
                .iter()
                .map(|r| r.id.to_string())
                .collect()
        };

        // Default: Latest heard first (fire-dragon@500, dump-truck@200, zebra@100).
        assert_eq!(ids(), vec!["fire-dragon", "dump-truck", "zebra"]);
        assert_eq!(screen.get_sounds_active_category().as_str(), "all");
        assert_eq!(screen.get_sounds_sort_label().as_str(), "Sort: Latest");
        assert_eq!(screen.get_sounds_source_label().as_str(), "All packs");

        // The lead photo and both side cards are visible in the bento.
        screen.set_sounds_visible_count(3);
        driver.poll(screen, phase);
        assert_eq!(ctx.live_surface_state().sounds_library_visible_ids, ids());
        assert_eq!(ctx.live_surface_state().sounds_library_query.unwrap().limit, Some(3));
        screen.set_sounds_visible_count(6);
        driver.poll(screen, phase);
        assert_eq!(ctx.live_surface_state().sounds_library_visible_ids, ids());

        // Cycle sort -> A–Z (Dump Truck, Fire Dragon, Zebra).
        controller.cycle_sounds_sort();
        driver.poll(screen, phase);
        assert_eq!(screen.get_sounds_sort_label().as_str(), "Sort: A–Z");
        assert_eq!(ids(), vec!["dump-truck", "fire-dragon", "zebra"]);

        // Cycle sort -> Most Played (dump-truck@9, fire-dragon@3, zebra@1).
        controller.cycle_sounds_sort();
        driver.poll(screen, phase);
        assert_eq!(screen.get_sounds_sort_label().as_str(), "Sort: Most Played");
        assert_eq!(ids(), vec!["dump-truck", "fire-dragon", "zebra"]);

        // Cycle source -> Custom (fire-dragon only).
        controller.cycle_sounds_source();
        driver.poll(screen, phase);
        assert_eq!(screen.get_sounds_source_label().as_str(), "Custom");
        assert_eq!(ids(), vec!["fire-dragon"]);

        // Cycle source -> Built-in (dump-truck, zebra).
        controller.cycle_sounds_source();
        driver.poll(screen, phase);
        assert_eq!(screen.get_sounds_source_label().as_str(), "Built-in");
        assert_eq!(ids(), vec!["dump-truck", "zebra"]);

        // Filter category -> animals (zebra only).
        controller.set_sounds_category("animals");
        driver.poll(screen, phase);
        assert_eq!(screen.get_sounds_active_category().as_str(), "animals");
        assert_eq!(ids(), vec!["zebra"]);

        // Category -> scenes with Built-in yields empty state cleanly.
        controller.set_sounds_category("scenes");
        driver.poll(screen, phase);
        assert!(ids().is_empty());
    }

    #[test]
    fn inbound_settings_revision_hides_the_stage_on_the_next_tick() {
        let temp = TestDirectory::new("stage-revision");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        prepared.screen.set_character_visible(true);

        // The HTTP endpoint invokes the registry directly, without invoke_sync's dirty flag.
        controller.runtime.ctx.settings.patch(SettingsPatch {
            character_visible: Some(false),
            clock_scale: Some(1.1),
            ..Default::default()
        }).unwrap();
        controller.take_ui_dirty();
        driver.last_sync = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_character_visible());
    }

    #[test]
    fn volume_touch_updates_value_without_reprojecting_unrelated_models() {
        let temp = TestDirectory::new("volume-projection");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        // Hold NATIVE_YT_TEST_LOCK so parallel YouTube tests mutating process-global
        // NATIVE_YT_ACTIVE cannot trigger an unrelated full project() inside poll().
        let _yt_test_guard = controller
            .tokio_rt
            .block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);
        controller.take_ui_dirty();
        let jobs = screen.get_jobs();

        screen.invoke_quack_volume_changed(52);
        let deadline = Instant::now() + Duration::from_secs(1);
        let settings = loop {
            let settings = controller.runtime.ctx.settings.get();
            if settings.volume == 52 {
                break settings;
            }
            assert!(Instant::now() < deadline, "touch update never committed");
            std::thread::sleep(Duration::from_millis(5));
        };
        driver.last_sync = Instant::now();
        driver.poll(screen, crate::core::Phase::Home);
        assert_eq!(screen.get_volume(), 52);
        assert_eq!(screen.get_quack_volume(), 52);
        assert_eq!(screen.get_quack_settings_revision(), settings.revision as i32);
        assert!(screen.get_quack_settings_can_undo());
        assert!(jobs == screen.get_jobs(), "volume drag rebuilt job rows");
        assert_eq!(
            core_rx.try_iter().filter(|event| matches!(event, CoreEvent::QuackVolume)).count(),
            1
        );

        // A simultaneous non-volume update must still run the full projection while keeping
        // unchanged job rows mounted (no spurious ModelRc replacement at idle).
        assert_ne!(screen.get_quack_brightness(), 42);
        controller.runtime.ctx.settings.patch(SettingsPatch {
            volume: Some(53),
            brightness: Some(42),
            ..Default::default()
        }).unwrap();
        driver.poll(screen, crate::core::Phase::Home);
        assert_eq!(screen.get_volume(), 53);
        assert_eq!(screen.get_quack_brightness(), 42, "non-volume settings were skipped");
        assert!(jobs == screen.get_jobs(), "unchanged job rows must stay mounted");
    }

    #[test]
    fn driver_forwards_mute_only_volume_and_explicit_brightness_without_boot_flash() {
        let temp = TestDirectory::new("mute-brightness-forward");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let _yt_test_guard = controller
            .tokio_rt
            .block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);

        // Startup sync_now must NOT emit QuackVolume or QuackBrightness.
        driver.sync_now(screen);
        let boot_events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            !boot_events.iter().any(|e| matches!(e, CoreEvent::QuackVolume | CoreEvent::QuackBrightness(_))),
            "startup boot sync must not emit QuackVolume or QuackBrightness"
        );
        controller.take_ui_dirty();
        let jobs = screen.get_jobs();

        // Mute-only patch (e.g. from iOS Companion Mute button) forwards CoreEvent::QuackVolume
        // via the fast volume-only path without rebuilding unrelated models.
        controller
            .runtime
            .ctx
            .settings
            .patch(SettingsPatch {
                muted: Some(true),
                ..Default::default()
            })
            .unwrap();
        driver.last_sync = Instant::now();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            core_rx.try_iter().any(|e| matches!(e, CoreEvent::QuackVolume)),
            "mute-only settings patch must emit CoreEvent::QuackVolume"
        );
        assert!(jobs == screen.get_jobs(), "mute-only patch should stay on volume-only fast path");

        // Unmute-only patch also forwards CoreEvent::QuackVolume.
        controller
            .runtime
            .ctx
            .settings
            .patch(SettingsPatch {
                muted: Some(false),
                ..Default::default()
            })
            .unwrap();
        driver.last_sync = Instant::now();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            core_rx.try_iter().any(|e| matches!(e, CoreEvent::QuackVolume)),
            "unmute-only settings patch must emit CoreEvent::QuackVolume"
        );

        // Explicit brightness change (e.g. from iOS Companion slider) forwards CoreEvent::QuackBrightness.
        let initial_b = controller.runtime.ctx.settings.get().brightness;
        let next_b = if initial_b == 64 { 42 } else { 64 };
        controller
            .runtime
            .ctx
            .settings
            .patch(SettingsPatch {
                brightness: Some(next_b),
                ..Default::default()
            })
            .unwrap();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackBrightness(p) if p == next_b)),
            "explicit brightness settings patch must emit CoreEvent::QuackBrightness({next_b})"
        );

        // Subsequent unchanged poll must not re-emit either event.
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            !core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackVolume | CoreEvent::QuackBrightness(_))),
            "unchanged poll must not re-emit volume or brightness events"
        );
    }

    #[test]
    fn ui_tick_stays_under_16_ms_while_home_adapter_is_blocked() {
        let temp = TestDirectory::new("home");
        let config = config(&temp.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.home_adapter = Some(Arc::new(SlowHome(started_tx)));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(controller, audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        driver.controller.mark_ui_dirty();
        let start = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(16),
            "UI tick took {elapsed:?}"
        );
    }

    #[test]
    fn duck_visual_precedes_playback_until_voice_drains() {
        let temp = TestDirectory::new("sound");
        let config = config(&temp.0);
        let pack = temp.0.join("packs/duck");
        std::fs::create_dir_all(&pack).unwrap();
        image::RgbaImage::from_pixel(32, 20, image::Rgba([255, 221, 55, 255]))
            .save(pack.join("visual.png"))
            .unwrap();
        audio::wav::write_mono(&pack.join("duck-take-1.wav"), 24_000, &vec![0; 12_000])
            .unwrap();

        let runtime = QuackRuntimeConfig::new(temp.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        controller.voice_speaking.store(true, Ordering::Release);
        driver.sync_now(&prepared.screen);
        let result = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "duck" }),
        );
        assert!(result.ok, "{}", result.output);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (!driver.sound.has_pending_clip() || !prepared.screen.get_sounds_fullbleed())
            && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Speaking);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            prepared.screen.get_sounds_fullbleed(),
            "duck visual is shown during voice"
        );
        assert!(driver.sound.has_pending_clip());
        assert!(driver.sound.active_source().is_none());

        controller.voice_speaking.store(false, Ordering::Release);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(
            driver.sound.active_source().is_none(),
            "breath gap starts after drain"
        );
        if let crate::quack_bridge::media::SoundPlaybackPhase::WaitingForQuiet {
            quiet_since, ..
        } = &mut driver.sound.phase
        {
            *quiet_since = Some(Instant::now() - Duration::from_millis(150));
        } else {
            panic!(
                "expected WaitingForQuiet before quiet gap elapsed, got {:?}",
                driver.sound.phase
            );
        }
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let source = driver
            .sound
            .active_source()
            .expect("WAV started after the gap");
        assert!(driver.player.is_active(source));
    }

    #[test]
    fn spotify_now_playing_projects_and_clears_without_blocking_ui_thread() {
        let temp = TestDirectory::new("spotify-ui");
        let config = config(&temp.0);
        let runtime = QuackRuntimeConfig::new(temp.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);
        assert!(!prepared.screen.get_music_playing());

        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            quack_agent::music::MusicProviderKind::Spotify,
            "Spotify",
            "Instant Crush",
            "Daft Punk",
            Some("Random Access Memories".into()),
            None,
            true,
            10_000,
            Some(337_000),
            100,
            quack_agent::music::ClockConfidence::Exact,
            Some("family_user"),
        );
        controller.mark_ui_dirty();
        let start = Instant::now();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(start.elapsed() < Duration::from_millis(16));
        assert!(prepared.screen.get_music_playing());
        assert_eq!(prepared.screen.get_music_title().as_str(), "Instant Crush");
        assert_eq!(prepared.screen.get_music_artist().as_str(), "Daft Punk");
        assert_eq!(
            prepared.screen.get_music_source().as_str(),
            "Spotify · family_user"
        );

        let mut airplay = crate::airplay::NowPlaying::default();
        airplay.source = "Sender".into();
        controller.set_airplay_music(Some(airplay.clone()));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(prepared.screen.get_music_title().as_str(), "Instant Crush");

        airplay.title = "Sender track".into();
        controller.set_airplay_music(Some(airplay.clone()));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(prepared.screen.get_music_playing());
        assert!(prepared.screen.get_music_paused());
        assert_eq!(prepared.screen.get_music_title().as_str(), "Sender track");

        airplay.title = "Sender next track".into();
        airplay.set_playing(true);
        controller.set_airplay_music(Some(airplay));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(prepared.screen.get_music_playing());
        assert!(!prepared.screen.get_music_paused());
        assert_eq!(prepared.screen.get_music_title().as_str(), "Sender next track");

        // Single-owner arbitration: entering AirPlay audio stops local Spotify playback so it
        // cannot resurface underneath when AirPlay later disconnects.
        controller.set_airplay_music(None);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_music_playing());
        let np = controller.runtime.ctx.music.now_playing();
        assert!(!np.playing && !np.paused);

        controller.runtime.ctx.music.stop_local();
        controller.mark_ui_dirty();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_music_playing());
    }

    #[test]
    fn scene_icon_kind_maps_mdi_and_friendly_keywords() {
        assert_eq!(scene_icon_kind(Some("mdi:weather-night"), "Anything"), "moon");
        assert_eq!(scene_icon_kind(Some("mdi:television"), "Relax"), "tv");
        assert_eq!(scene_icon_kind(None, "Goodnight"), "moon");
        assert_eq!(scene_icon_kind(None, "Morning Coffee"), "sun");
        assert_eq!(scene_icon_kind(None, "Movie Night"), "tv");
        assert_eq!(scene_icon_kind(None, "Workout Lights"), "bulb");
        assert_eq!(scene_icon_kind(None, "Cool Down AC"), "climate");
        assert_eq!(scene_icon_kind(None, "Close Blinds"), "blinds");
        assert_eq!(scene_icon_kind(None, "All Off"), "plug");
        assert_eq!(scene_icon_kind(None, "Dinner"), "bulb");
        assert_eq!(scene_icon_kind(None, "Welcome Home"), "sparkle");
    }

    #[test]
    fn sound_artwork_preserves_aspect_ratio_with_bounded_pixels() {
        let temp = TestDirectory::new("sounds-artwork-bounds");
        let path = temp.0.join("art.png");
        for (width, height, expected_width, expected_height) in [
            (2560, 1600, 1280, 800),
            (1600, 2560, 800, 1280),
            (640, 400, 640, 400),
        ] {
            image::RgbaImage::from_pixel(width, height, image::Rgba([32, 64, 96, 255]))
                .save(&path)
                .unwrap();
            let artwork = decode_pack_image(&path, SOUND_ARTWORK_BOUNDS).unwrap();
            assert_eq!((artwork.width, artwork.height), (expected_width, expected_height));
            assert_eq!(artwork.pixels.len(), (expected_width * expected_height * 4) as usize);
            assert_eq!(&artwork.pixels[..4], &[32, 64, 96, 255]);
        }
    }

    #[test]
    fn sounds_different_keeps_fullbleed_active_without_exit_flash() {
        let temp = TestDirectory::new("sounds-dice-no-flash");
        let config = config(&temp.0);
        let pack = temp.0.join("packs/duck");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(
            pack.join("pack.toml"),
            r#"
schema_version = 2
id = "duck"
subject = "duck"
[titles]
en = "Duck"
he = "ברווז"
ru = "Утка"
[[images]]
id = "img-1"
path = "duck-1.png"
focal_x = 0.2
portrait_mode = "matte"
[[images]]
id = "img-2"
path = "duck-2.png"
focal_x = 0.8
portrait_mode = "matte"
[[takes]]
id = "take-1"
path = "duck-1.wav"
[[takes]]
id = "take-2"
path = "duck-2.wav"
"#,
        )
        .unwrap();
        let samples = vec![0; 12_000];
        audio::wav::write_mono(&pack.join("duck-1.wav"), 24_000, &samples).unwrap();
        audio::wav::write_mono(&pack.join("duck-2.wav"), 24_000, &samples).unwrap();
        // Same landscape pixels, different subjects. A centered crop or fitted view
        // would show both colors instead of filling the screen with the selected half.
        let photo = image::RgbImage::from_fn(128, 80, |x, _| {
            image::Rgb([if x < 64 { 200 } else { 40 }, 80, 160])
        });
        photo.save(pack.join("duck-1.png")).unwrap();
        photo.save(pack.join("duck-2.png")).unwrap();

        let mut rt_cfg = QuackRuntimeConfig::new(temp.0.clone());
        rt_cfg.locale = quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        };
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(800, 1280));
        Screen::set_still(&prepared.screen, true);
        let check_frame = |path: &str| {
            let expected = if path.ends_with("duck-1.png") { 200 } else { 40 };
            let pixels = prepared.screen.window().take_snapshot().unwrap();
            for (x, y) in [(20, 300), (780, 300), (20, 640), (780, 640)] {
                let p = pixels.as_slice()[y * 800 + x];
                assert_eq!([p.r, p.g, p.b], [expected, 80, 160], "wrong crop at {x},{y}");
            }
        };
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        let play = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "sounds.play",
            json!({ "subject": "duck" }),
        );
        assert!(play.ok, "{}", play.output);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_sounds_fullbleed() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_sounds_fullbleed());
        let first_path = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .visual_path;
        check_frame(&first_path);
        assert_eq!(
            prepared.screen.get_sounds_subtitle().as_str(),
            "ברווז · Утка"
        );

        let diff = controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.different", json!({}));
        assert!(diff.ok, "{}", diff.output);
        let next_path = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .unwrap()
            .visual_path;
        assert_ne!(first_path, next_path);

        // Poll immediately on every tick until the alternate image finishes decoding; full-bleed
        // MUST stay true throughout (never flashing back to Sounds Library).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            assert!(
                prepared.screen.get_sounds_fullbleed(),
                "sounds.different cleared full-bleed overlay before alternate image decoded"
            );
            if driver
                .sound
                .image
                .as_ref()
                .is_some_and(|(p, img)| p == &next_path && img.size().width > 0)
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out decoding alternate take");
            std::thread::sleep(Duration::from_millis(5));
        }
        check_frame(&next_path);
        assert_eq!(
            prepared.screen.get_sounds_subtitle().as_str(),
            "ברווז · Утка"
        );
    }

    #[test]
    fn sounds_stop_audio_and_consecutive_animals_hold_previous_visual_until_ready() {
        let temp = TestDirectory::new("sounds-consecutive-hold");
        let config = config(&temp.0);
        let write_pack = |id: &str, subject: &str, title: &str, r: u8| {
            let pack = temp.0.join("packs").join(id);
            std::fs::create_dir_all(&pack).unwrap();
            std::fs::write(
                pack.join("pack.toml"),
                format!(
                    "schema_version = 2\nid = \"{id}\"\nsubject = \"{subject}\"\n\
                     [titles]\nen = \"{title}\"\n\
                     [[images]]\nid = \"img-1\"\npath = \"{id}.png\"\n\
                     [[takes]]\nid = \"take-1\"\npath = \"{id}.wav\"\n"
                ),
            )
            .unwrap();
            audio::wav::write_mono(&pack.join(format!("{id}.wav")), 24_000, &vec![0; 12_000]).unwrap();
            let file = std::fs::File::create(pack.join(format!("{id}.png"))).unwrap();
            let mut enc = png::Encoder::new(file, 4, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut px = vec![0u8; 4 * 4 * 4];
            for chunk in px.chunks_exact_mut(4) {
                chunk[0] = r;
                chunk[1] = 100;
                chunk[2] = 180;
                chunk[3] = 255;
            }
            writer.write_image_data(&px).unwrap();
        };
        write_pack("duck", "duck", "Duck", 220);
        write_pack("lion", "lion", "Lion", 50);

        let controller =
            QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // 1. Play Duck and wait until full-bleed is active.
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "duck" })).ok);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_sounds_fullbleed() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_sounds_fullbleed());
        assert_eq!(prepared.screen.get_sounds_title().as_str(), "Duck");

        // 2. Barge-in calls stop_audio(): sound audio stops while Duck stays on screen.
        assert!(controller.runtime().ctx.sounds.stop_audio());
        driver.poll(&prepared.screen, crate::core::Phase::Listening);
        assert!(prepared.screen.get_sounds_fullbleed());
        assert_eq!(prepared.screen.get_sounds_title().as_str(), "Duck");

        // 3. Consecutive animal ("lion"): Duck's photo & title stay intact while Lion decodes.
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "lion" })).ok);
        let lion_path = controller.runtime().ctx.sounds.active().unwrap().visual_path;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            assert!(
                prepared.screen.get_sounds_fullbleed(),
                "full-bleed overlay must never clear between consecutive animals"
            );
            let decoded_lion = driver
                .sound
                .image
                .as_ref()
                .is_some_and(|(p, img)| p == &lion_path && img.size().width > 0);
            if !decoded_lion {
                assert_eq!(
                    prepared.screen.get_sounds_title().as_str(),
                    "Duck",
                    "must keep previous animal title intact until new photo is ready"
                );
            } else if prepared.screen.get_sounds_title().as_str() == "Lion" {
                break;
            }
            assert!(Instant::now() < deadline, "timed out switching to Lion");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(prepared.screen.get_sounds_title().as_str(), "Lion");

        // 4. Explicit app.open("clock") dismisses the resting sound overlay cleanly.
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "app.open", json!({ "app": "clock" })).ok);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_sounds_fullbleed());
    }

    #[test]
    fn screensaver_decodes_off_ui_thread_sets_frame0_and_suppresses_in_sleep() {
        use slint::Model as _;
        let temp = TestDirectory::new("screensaver-ui");
        let config = config(&temp.0);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(&prepared.screen);
        driver.sync_now(&prepared.screen);

        assert!(!prepared.screen.get_quack_screensaver_active());
        assert_eq!(prepared.screen.get_quack_screensaver_albums().row_count(), 2);

        // Start screensaver via tool; Frame 0 must arrive with decoded pixels under <16ms tick.
        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "screensaver.start",
            json!({}),
        );
        assert!(res.ok, "{}", res.output);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_quack_screensaver_active() && Instant::now() < deadline {
            let tick_start = Instant::now();
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            let elapsed = tick_start.elapsed();
            assert!(
                elapsed < Duration::from_millis(16),
                "UI poll exceeded 16 ms budget ({elapsed:?})"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_active());
        assert!(
            prepared.screen.get_quack_screensaver_slot_a().image.size().width > 0,
            "Frame 0 must already have decoded pixels on slot_a"
        );

        // Sleep Focus immediately suppresses and stops the screensaver.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!prepared.screen.get_quack_screensaver_active());

        // Verify Setup overlay and Settings Screen Saver card are reachable in qa.ui_tree.
        #[cfg(feature = "qa")]
        {
            let off_res = controller.invoke_sync(
                CallerPrincipal::TouchUi,
                "focus.set",
                json!({ "mode": "off" }),
            );
            assert!(off_res.ok, "{}", off_res.output);
            Screen::set_still(&prepared.screen, true);
            Screen::set_page(&prepared.screen, "quack-settings");
            let _ = prepared.screen.window().take_snapshot();
            let (settings_tree, _) = prepared.screen.qa_ui_tree();
            let has_card = settings_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["label"].as_str() == Some("SCREEN SAVER")
                    || el["id"].as_str().is_some_and(|id| id.contains("screensaver-card-touch"))
            });
            assert!(has_card, "Settings Screen Saver card missing from qa.ui_tree: {settings_tree}");

            prepared.screen.set_screensaver_setup_open(true);
            let _ = prepared.screen.window().take_snapshot();
            let (setup_tree, _) = prepared.screen.qa_ui_tree();
            let has_preview = setup_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["id"].as_str().is_some_and(|id| id.contains("preview-touch"))
            });
            let has_add_icloud = setup_tree["elements"].as_array().unwrap().iter().any(|el| {
                el["id"].as_str().is_some_and(|id| id.contains("add-touch"))
            });
            assert!(has_preview && has_add_icloud, "Setup overlay controls missing from qa.ui_tree: {setup_tree}");
        }
    }

    #[test]
    fn photos_app_open_manual_scrub_320ms_and_hide_undo_toast_work() {
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();

        // 1. With 0 photos configured, app.open("photos") opens Setup overlay cleanly.
        {
            let temp = TestDirectory::new("photos-empty");
            let config = config(&temp.0);
            let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
            runtime.screensaver_demo_fixtures = false;
            runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
            let controller =
                QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
            let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
            let (core_tx, _) = std::sync::mpsc::channel();
            let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
            driver.wire_callbacks(&prepared.screen);
            driver.sync_now(&prepared.screen);

            Screen::set_page(&prepared.screen, "apps");
            let res = controller.invoke_sync(
                CallerPrincipal::TouchUi,
                "app.open",
                json!({ "app": "photos" }),
            );
            assert!(res.ok, "{}", res.output);
            assert_eq!(res.output["screensaver_started"], false);
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            assert_eq!(prepared.screen.get_page().as_str(), "apps");
            assert!(prepared.screen.get_quack_screensaver_setup_open());
            assert!(!prepared.screen.get_quack_screensaver_active());
        }

        // Reset shared Slint screen state before part 2.
        prepared.screen.set_screensaver_setup_open(false);
        prepared.screen.set_screensaver_active(false);
        Screen::set_page(&prepared.screen, "home");

        // 2. With demo photos, app.open("photos") starts screensaver, manual scrub uses 320ms,
        //    and hide/undo-hide drives hidden_count + toast state.
        let temp = TestDirectory::new("photos-active");
        let config = config(&temp.0);
        let mut runtime = QuackRuntimeConfig::new(temp.0.clone());
        runtime.screensaver_demo_fixtures = true;
        runtime.screensaver_cache_dir = Some(temp.0.join("photos-cache"));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(&prepared.screen);
        driver.sync_now(&prepared.screen);

        Screen::set_page(&prepared.screen, "apps");
        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "app.open",
            json!({ "app": "photos" }),
        );
        assert!(res.ok, "{}", res.output);
        assert_eq!(res.output["screensaver_started"], true);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !prepared.screen.get_quack_screensaver_active() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_active());
        assert_eq!(prepared.screen.get_page().as_str(), "apps");

        let gen0 = prepared.screen.get_quack_screensaver_slide_gen();
        prepared.screen.invoke_quack_screensaver_next();
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared.screen.get_quack_screensaver_slide_gen() == gen0 && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(prepared.screen.get_quack_screensaver_slide_gen() > gen0);
        assert_eq!(prepared.screen.get_quack_screensaver_transition_ms(), 320);

        let gen1 = prepared.screen.get_quack_screensaver_slide_gen();
        prepared.screen.invoke_quack_screensaver_hide_current();
        let deadline = Instant::now() + Duration::from_secs(10);
        while (prepared.screen.get_quack_screensaver_hidden_count() != 1
            || prepared.screen.get_quack_screensaver_slide_gen() == gen1)
            && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(prepared.screen.get_quack_screensaver_hidden_count(), 1);
        assert_eq!(
            prepared.screen.get_quack_screensaver_toast().as_str(),
            "Photo hidden"
        );
        assert!(prepared.screen.get_quack_screensaver_toast_undoable());
        assert_eq!(prepared.screen.get_quack_screensaver_transition_ms(), 320);

        prepared.screen.invoke_quack_screensaver_undo_hide();
        let deadline = Instant::now() + Duration::from_secs(10);
        while prepared.screen.get_quack_screensaver_hidden_count() != 0 && Instant::now() < deadline
        {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(prepared.screen.get_quack_screensaver_hidden_count(), 0);
        assert_eq!(
            prepared.screen.get_quack_screensaver_toast().as_str(),
            "Photo restored"
        );
        assert!(!prepared.screen.get_quack_screensaver_toast_undoable());
    }

    #[test]
    fn decode_image_bytes_rejects_oversized_png_ihdr_without_allocating() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let crc = crc32fast::hash(&ihdr);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        let idat = [b'I', b'D', b'A', b'T', 0x78, 0x9C];
        let idat_crc = crc32fast::hash(&idat);
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&idat);
        png.extend_from_slice(&idat_crc.to_be_bytes());
        let iend_crc = crc32fast::hash(b"IEND");
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&iend_crc.to_be_bytes());

        assert!(super::decode_image_bytes(&png, None).is_none());
        assert!(super::decode_image_bytes(&png, Some((320, 320))).is_none());

        // Valid small PNG still decodes cleanly.
        let mut valid_png = Vec::new();
        let small = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut valid_png)
                .write_image(small.as_raw(), 2, 2, image::ExtendedColorType::Rgba8)
                .unwrap();
        }
        let decoded = super::decode_image_bytes(&valid_png, None).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
    }

    #[test]
    fn family_link_clock_glance_note_dismiss_linked_count_and_sleep_suppression() {
        use quack_agent::{AcceptInviteRequest, FamilyEventInput, FamilyEventKind, LinkScope};

        assert_eq!(super::utc_rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            super::utc_rfc3339_from_unix(1_709_251_199),
            "2024-02-29T23:59:59Z"
        );

        let temp = TestDirectory::new("family-link-glance");
        let mut cfg = config(&temp.0);
        cfg.quack.companion_name = "Kitchen".into();
        let rt_cfg = super::build_runtime_config(&cfg, Path::new("")).unwrap();
        assert_eq!(rt_cfg.unit_name.as_deref(), Some("Kitchen"));
        assert_eq!(
            rt_cfg.allow_loopback_link_http,
            super::config::qa_fixtures_enabled()
        );

        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.wire_callbacks(screen);

        let fl = &controller.runtime.ctx.family_link;
        assert_eq!(fl.unit_name(), "Kitchen");

        // Link one peer unit and receive a calm note.
        let invite = fl.create_invite(LinkScope::SameHome, Some(300), None).unwrap();
        let accepted = fl
            .accept_invite(AcceptInviteRequest {
                code: invite.code,
                peer_unit_id: "unit-living-room".into(),
                peer_name: "Living Room".into(),
                peer_url: None,
                return_token: None,
                scope: Some(LinkScope::SameHome),
            })
            .unwrap();
        let peer = fl.authenticate_peer_token(&accepted.peer_token).unwrap();
        fl.receive_peer_note(&peer, "Dinner at 7", None, Some(12))
            .unwrap();

        driver.sync_now(screen);
        assert_eq!(screen.get_quack_companion_linked_count(), 1);
        assert!(screen.get_calendar_glance_shown());
        assert_eq!(screen.get_calendar_glance_kind().as_str(), "note");
        assert_eq!(screen.get_calendar_glance_title().as_str(), "Dinner at 7");
        assert_eq!(screen.get_calendar_glance_when().as_str(), "From Living Room");

        #[cfg(feature = "qa")]
        {
            let snap = driver.qa_snapshot(screen);
            assert_eq!(snap["calendar_glance_shown"], true);
            assert_eq!(snap["calendar_glance_kind"], "note");
            assert_eq!(snap["calendar_glance_title"], "Dinner at 7");
            assert_eq!(snap["calendar_glance_when"], "From Living Room");
            assert_eq!(snap["companion_linked_count"], 1);
        }

        // Tap-to-dismiss clears the note and refreshes UI on next poll.
        screen.invoke_calendar_glance_dismissed();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_calendar_glance_shown());

        // A celebration scheduled for today's UTC month/day renders with kind == "celebration",
        // and FocusMode::Sleep suppresses it completely.
        let rfc3339 = super::utc_rfc3339_from_unix(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
        );
        let month: u8 = rfc3339[5..7].parse().unwrap();
        let day: u8 = rfc3339[8..10].parse().unwrap();
        fl.add_or_update_event(FamilyEventInput {
            id: Some("family-anniversary".into()),
            title: "Family Anniversary".into(),
            kind: FamilyEventKind::Anniversary,
            month,
            day,
            year: Some(2020),
            recurring_yearly: Some(true),
            person: None,
            share_with_linked: Some(false),
        })
        .unwrap();

        controller.mark_ui_dirty();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(screen.get_calendar_glance_shown());
        assert_eq!(screen.get_calendar_glance_kind().as_str(), "celebration");
        assert_eq!(screen.get_calendar_glance_when().as_str(), "Today");

        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(res.ok, "{}", res.output);
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_calendar_glance_shown());
    }

    #[test]
    fn canvas_ui_projects_play_library_choice_quiz_audiotap_and_sleep_suppression() {
        use slint::Model as _;

        let temp = TestDirectory::new("canvas-ui-stage");
        let config = config(&temp.0);
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 10);
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), player.clone(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);

        // 1. Navigate to Play Library and verify Tier-0 games are projected.
        Screen::set_page(screen, "play");
        driver.poll(screen, crate::core::Phase::Home);
        assert!(
            screen.get_quack_play_cards().row_count() >= 3,
            "expected built-in Play Library cards, got {}",
            screen.get_quack_play_cards().row_count()
        );

        // 2. Open built-in choice_quiz pack via Slint callback and verify CanvasStage projection.
        screen.invoke_quack_play_open_pack("builtin-guess-sound".into());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !screen.get_quack_canvas_active() && Instant::now() < deadline {
            driver.poll(screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(screen.get_quack_canvas_active());
        assert_eq!(screen.get_quack_canvas_template_kind().as_str(), "choice_quiz");
        assert!(!driver.canvas.wpe_active());

        // 3. Touch-select the correct answer and verify score advance + silent AudioTap SFX.
        player.clear_tap();
        let snap0 = controller.runtime().ctx.canvas.snapshot();
        let round0_id = snap0.round_id;
        let correct_id = match snap0.payload.as_ref().unwrap() {
            quack_agent::canvas_templates::FastPackPayload::ChoiceQuiz(q) => {
                q.rounds[snap0.round_index as usize].correct_choice_id.clone()
            }
            _ => unreachable!(),
        };
        screen.invoke_quack_canvas_interact("select_answer".into(), correct_id.into());
        let deadline = Instant::now() + Duration::from_secs(2);
        while (controller.runtime().ctx.canvas.snapshot().round_id == round0_id
            || player.tap_snapshot().nonzero_frames == 0)
            && Instant::now() < deadline
        {
            driver.poll(screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(10));
        }
        driver.poll(screen, crate::core::Phase::Home);
        assert!(screen.get_quack_canvas_score() >= 1);
        let tap = player.tap_snapshot();
        assert!(tap.silent_gate_active, "AudioTap must remain 0 dB silent");
        assert!(tap.nonzero_frames > 0, "SFX must reach AudioTap: {tap:?}");

        // 4. Engaging FocusMode::Sleep immediately closes Canvas and keeps WPE inactive.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!screen.get_quack_canvas_active());
        assert!(!controller.runtime().ctx.canvas.snapshot().active);
        assert!(!driver.canvas.wpe_active());
    }
}

#[cfg(test)]
mod qa_path_tests {
    use super::*;

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validate_qa_output_path_accepts_trusted_roots_and_rejects_escapes() {
        let base = std::env::temp_dir().join(format!("quack-qa-path-test-{}", std::process::id()));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let _guard = ScratchDir(base.clone());

        let tap_wav = std::env::temp_dir().join("quack-qa-duck-tap.wav");
        assert!(validate_qa_output_path(&tap_wav, &state_dir).is_ok());
        if std::env::temp_dir() == Path::new("/tmp") {
            assert!(validate_qa_output_path(Path::new("/tmp/quack-qa-duck-tap.wav"), &state_dir).is_ok());
        }
        assert!(validate_qa_output_path(&state_dir.join("shot.png"), &state_dir).is_ok());

        assert!(validate_qa_output_path(Path::new("/etc/passwd"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new("/tmp/../etc/passwd"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new("relative.png"), &state_dir).is_err());
        assert!(validate_qa_output_path(Path::new(""), &state_dir).is_err());

        #[cfg(unix)]
        {
            let link_in_tmp = base.join("etc-link");
            std::os::unix::fs::symlink("/etc", &link_in_tmp).unwrap();
            assert!(validate_qa_output_path(&link_in_tmp, &state_dir).is_err());
            assert!(validate_qa_output_path(&link_in_tmp.join("passwd"), &state_dir).is_err());
        }
    }
}

#[cfg(test)]
mod voice_canvas_tests {
    use super::*;
    use quack_agent::state::HomeEntity;
    use tokio::sync::{Mutex as AsyncMutex, mpsc};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "quack-voice-canvas-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_config(dir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        cfg
    }

    struct RecordingMockVoiceSession {
        input: std::sync::Mutex<Option<mpsc::UnboundedSender<VoiceEvent>>>,
        events: AsyncMutex<mpsc::UnboundedReceiver<VoiceEvent>>,
        tool_responses: std::sync::Mutex<Vec<(String, String, Value)>>,
        sent_texts: std::sync::Mutex<Vec<String>>,
        sent_pcm_chunks: std::sync::Mutex<Vec<Vec<u8>>>,
        interrupt_count: std::sync::atomic::AtomicUsize,
        commit_count: std::sync::atomic::AtomicUsize,
        flush_count: std::sync::atomic::AtomicUsize,
        send_pcm_delay_ms: std::sync::atomic::AtomicU64,
        flush_delay_ms: std::sync::atomic::AtomicU64,
        requires_transcribed_input: AtomicBool,
        closed: AtomicBool,
    }

    impl RecordingMockVoiceSession {
        fn new() -> Self {
            let (tx, rx) = mpsc::unbounded_channel();
            Self {
                input: std::sync::Mutex::new(Some(tx)),
                events: AsyncMutex::new(rx),
                tool_responses: std::sync::Mutex::default(),
                sent_texts: std::sync::Mutex::default(),
                sent_pcm_chunks: std::sync::Mutex::default(),
                interrupt_count: std::sync::atomic::AtomicUsize::new(0),
                commit_count: std::sync::atomic::AtomicUsize::new(0),
                flush_count: std::sync::atomic::AtomicUsize::new(0),
                send_pcm_delay_ms: std::sync::atomic::AtomicU64::new(0),
                flush_delay_ms: std::sync::atomic::AtomicU64::new(0),
                requires_transcribed_input: AtomicBool::new(false),
                closed: AtomicBool::new(false),
            }
        }

        fn set_requires_transcribed_input(&self, value: bool) {
            self.requires_transcribed_input.store(value, Ordering::Release);
        }

        fn set_send_pcm_delay_ms(&self, ms: u64) {
            self.send_pcm_delay_ms.store(ms, Ordering::Release);
        }

        fn set_flush_delay_ms(&self, ms: u64) {
            self.flush_delay_ms.store(ms, Ordering::Release);
        }

        fn flush_count(&self) -> usize {
            self.flush_count.load(Ordering::Acquire)
        }

        fn push(&self, evt: VoiceEvent) {
            if let Some(tx) = self.input.lock().unwrap().as_ref() {
                let _ = tx.send(evt);
            }
        }

        fn push_raw_frame(&self, frame_json: &str) {
            for evt in quack_agent::TungsteniteGeminiLiveSession::parse_frame(frame_json)
                .expect("valid Gemini Live test frame JSON")
            {
                self.push(evt);
            }
        }

        fn close_stream(&self) {
            self.input.lock().unwrap().take();
        }

        fn tool_responses(&self) -> Vec<(String, String, Value)> {
            self.tool_responses.lock().unwrap().clone()
        }

        fn sent_texts(&self) -> Vec<String> {
            self.sent_texts.lock().unwrap().clone()
        }

        fn sent_pcm_chunks(&self) -> Vec<Vec<u8>> {
            self.sent_pcm_chunks.lock().unwrap().clone()
        }

        fn interrupt_count(&self) -> usize {
            self.interrupt_count.load(Ordering::Acquire)
        }

        fn commit_count(&self) -> usize {
            self.commit_count.load(Ordering::Acquire)
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Acquire)
        }
    }

    #[async_trait::async_trait]
    impl VoiceSession for RecordingMockVoiceSession {
        fn backend_name(&self) -> &'static str {
            "recording-mock"
        }
        fn requires_transcribed_input(&self) -> bool {
            self.requires_transcribed_input.load(Ordering::Acquire)
        }
        async fn send_pcm16_16k(&self, pcm: &[u8]) -> Result<(), String> {
            let delay_ms = self.send_pcm_delay_ms.load(Ordering::Acquire);
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            self.sent_pcm_chunks.lock().unwrap().push(pcm.to_vec());
            Ok(())
        }
        async fn flush_pcm_uplink(&self) -> Result<(), String> {
            let delay_ms = self.flush_delay_ms.load(Ordering::Acquire);
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            self.flush_count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            self.commit_count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn commit_audio_guarded(
            &self,
            authorize: Arc<quack_agent::voice::VoiceFrameAuthorizer<'static>>,
        ) -> Result<bool, String> {
            authorize(&mut || {
                self.commit_count.fetch_add(1, Ordering::AcqRel);
                Ok(())
            })
        }
        async fn send_text(&self, text: &str) -> Result<(), String> {
            self.sent_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }
        async fn send_tool_response(
            &self,
            call_id: &str,
            name: &str,
            response: Value,
        ) -> Result<(), String> {
            self.tool_responses
                .lock()
                .unwrap()
                .push((call_id.to_string(), name.to_string(), response));
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            self.interrupt_count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            let mut rx = self.events.lock().await;
            Ok(tokio::time::timeout(timeout, rx.recv())
                .await
                .ok()
                .flatten())
        }
        async fn close(&self) -> Result<(), String> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct DelayedHomeAdapter {
        started_tx: std::sync::mpsc::SyncSender<()>,
        delay: Duration,
    }

    impl HomeAdapter for DelayedHomeAdapter {
        fn list_entities(&self) -> Vec<HomeEntity> {
            let _ = self.started_tx.try_send(());
            std::thread::sleep(self.delay);
            vec![HomeEntity {
                entity_id: "light.kitchen".into(),
                domain: "light".into(),
                friendly_name: "Kitchen".into(),
                device_class: String::new(),
                state: "on".into(),
                attributes: json!({}),
            }]
        }
        fn get_entity(&self, _: &str) -> Option<HomeEntity> {
            None
        }
        fn set_entity(&self, _: &str, _: &str, _: &Value) -> Result<HomeEntity, String> {
            Err("unused".into())
        }
        fn activate_scene(&self, _: &str) -> Result<HomeEntity, String> {
            Err("unused".into())
        }
    }

    #[test]
    fn direct_voice_turn_executes_canvas_show_and_home_control_via_facade() {
        let dir = TestDir::new("direct-facade");
        let cfg = test_config(&dir.0);
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(
            quack_agent::state::MockHomeAdapter::sample_household(),
        ));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let session = RecordingMockVoiceSession::new();
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ToolCall {
            call_id: "c-canvas".into(),
            name: "canvas_show".into(),
            arguments: json!({ "pack_id": "builtin-guess-sound" }),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: "c-home".into(),
            name: "home_control".into(),
            arguments: json!({
                "action": "set",
                "entity_id": "light.kitchen",
                "command": "on",
                "confirmed": true
            }),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: "c-canvas".into(),
            name: "canvas_show".into(),
            arguments: json!({ "pack_id": "builtin-guess-sound" }),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: String::new(),
            name: "screen_act".into(),
            arguments: json!({ "id": "close", "action": "close" }),
        });
        session.push(VoiceEvent::GoAway { time_left_ms: Some(1500) });
        session.push(VoiceEvent::ToolCallCancelled(vec!["unused".into()]));
        session.push(VoiceEvent::OutputTranscript("Opening Guess the Sound!".into()));
        session.push(VoiceEvent::TurnComplete);

        let outcome = controller
            .run_direct_voice_turn(&session, "Play guess the sound", None)
            .unwrap();
        assert_eq!(outcome.tool_calls.len(), 2);
        assert!(outcome.tool_calls[0].ok);
        assert_eq!(outcome.tool_calls[0].tool, "canvas.show");
        assert!(outcome.tool_calls[1].ok);
        assert_eq!(outcome.tool_calls[1].tool, "home.set");
        assert!(controller.runtime().ctx.canvas.snapshot().active);
        assert_eq!(session.tool_responses().len(), 2);
    }

    #[cfg(feature = "qa")]
    struct GatedHomeAction {
        home: quack_agent::state::MockHomeAdapter,
        started: std::sync::mpsc::SyncSender<()>,
        proceed: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    #[cfg(feature = "qa")]
    impl HomeAdapter for GatedHomeAction {
        fn list_entities(&self) -> Vec<HomeEntity> {
            self.home.list_entities()
        }

        fn get_entity(&self, entity: &str) -> Option<HomeEntity> {
            self.home.get_entity(entity)
        }

        fn set_entity(&self, entity: &str, action: &str, args: &Value) -> Result<HomeEntity, String> {
            let _ = self.started.try_send(());
            self.proceed.lock().unwrap().recv_timeout(Duration::from_secs(3))
                .map_err(|e| e.to_string())?;
            self.home.set_entity(entity, action, args)
        }

        fn activate_scene(&self, scene: &str) -> Result<HomeEntity, String> {
            self.home.activate_scene(scene)
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_barge_in_fences_stale_tool_completion_before_server_interrupt() {
        let dir = TestDir::new("local-barge-stale-tool");
        let cfg = test_config(&dir.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(GatedHomeAction {
            home: quack_agent::state::MockHomeAdapter::sample_household(),
            started: started_tx,
            proceed: Mutex::new(proceed_rx),
        }));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::ToolCall {
            call_id: "old-home".into(),
            name: "home_control".into(),
            arguments: json!({ "action":"set", "entity_id":"light.kitchen", "command":"off" }),
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.local_barge_in(&controller);
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.current_turn_id() == handle.turn_id() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let replacement = controller.runtime().ctx.sessions.current_turn_id();
        assert_ne!(replacement, handle.turn_id());
        proceed_tx.send(()).unwrap();
        session.push(VoiceEvent::InputTranscript("Set a timer".into()));
        session.push(VoiceEvent::Interrupted);
        session.push(VoiceEvent::ToolCall {
            call_id: "new-clock".into(), name: "clock_now".into(), arguments: json!({}),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_responses().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 1, "{responses:?}");
        assert_eq!(responses[0].0, "new-clock");
        assert_eq!(responses[0].2["reply_lang"], "en");
        assert_eq!(controller.runtime().ctx.sessions.current_turn_id(), replacement);
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn interrupted_completion_cannot_finalize_replacement_input() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("stale-interrupted-complete");
        let controller = QuackApplianceController::from_config(&test_config(&dir.0)).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller.start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
        session.push(VoiceEvent::OutputTranscript("Old answer".into()));
        session.push(VoiceEvent::Interrupted);
        session.push(VoiceEvent::InputTranscript("Set a timer".into()));
        session.push(VoiceEvent::TurnComplete);
        session.push(VoiceEvent::InputTranscript(" for five minutes".into()));
        loop {
            match ui_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                UiCommand::Dialogue { update: DialogueUpdate::Heard(s), .. } if s.contains("five minutes") => {
                    assert_eq!(s, "Set a timer for five minutes");
                    break;
                }
                UiCommand::Dialogue { update: DialogueUpdate::Complete { .. }, .. } => panic!("stale completion finalized replacement speech"),
                _ => {}
            }
        }
        assert_eq!(controller.runtime().ctx.traces.recent(5).len(), 1);
        assert!(!core_rx.try_iter().any(|ev| matches!(ev, CoreEvent::QuackVoiceResumeListening)));
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn provider_caption_boundary_does_not_wait_for_an_old_tool() {
        use crate::core::DialogueUpdate;

        let dir = TestDir::new("live-caption-with-late-tool");
        let cfg = test_config(&dir.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(GatedHomeAction {
            home: quack_agent::state::MockHomeAdapter::sample_household(),
            started: started_tx,
            proceed: Mutex::new(proceed_rx),
        }));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::InputTranscriptComplete(Some("First question".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "late-home".into(),
            name: "home_control".into(),
            arguments: json!({ "action": "set", "entity_id": "light.kitchen", "command": "off" }),
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        session.push(VoiceEvent::OutputTranscript("First reply".into()));
        session.push(VoiceEvent::TurnComplete);
        session.push(VoiceEvent::InputTranscriptComplete(Some("Second question".into())));

        let mut first_complete = false;
        loop {
            match ui_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                UiCommand::Dialogue {
                    update: DialogueUpdate::Complete { heard, answer, .. },
                    ..
                } => {
                    assert_eq!((heard.as_str(), answer.as_str()), ("First question", "First reply"));
                    first_complete = true;
                }
                UiCommand::Dialogue {
                    update: DialogueUpdate::Heard(heard),
                    ..
                } if heard == "Second question" => break,
                _ => {}
            }
        }
        assert!(first_complete, "provider completion must precede the next transcript");
        assert!(session.tool_responses().is_empty());
        proceed_tx.send(()).unwrap();
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_facade_and_tool_call_cancelled_abort_without_stale_response() {
        let dir = TestDir::new("live-cancel");
        let cfg = test_config(&dir.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let mut rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        rt_cfg.home_adapter = Some(Arc::new(DelayedHomeAdapter {
            started_tx,
            delay: Duration::from_millis(350),
        }));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        // Dispatch slow home_control call, wait until it enters DelayedHomeAdapter, then cancel it.
        session.push(VoiceEvent::ToolCall {
            call_id: "cancel-me".into(),
            name: "home_control".into(),
            arguments: json!({ "action": "list" }),
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow home_control call never started");
        session.push(VoiceEvent::ToolCallCancelled(vec!["cancel-me".into()]));

        // Concurrently dispatch canvas_show via facade while the cancelled call finishes sleeping.
        session.push(VoiceEvent::ToolCall {
            call_id: "keep-canvas".into(),
            name: "canvas_show".into(),
            arguments: json!({ "pack_id": "builtin-guess-sound" }),
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !session
            .tool_responses()
            .iter()
            .any(|(id, _, _)| id == "keep-canvas")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Wait past DelayedHomeAdapter's sleep so any stale response bug would have surfaced.
        std::thread::sleep(Duration::from_millis(420));
        session.push(VoiceEvent::TurnComplete);
        session.close_stream();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let responses = session.tool_responses();
        assert!(
            responses.iter().any(|(id, name, _)| id == "keep-canvas" && name == "canvas_show"),
            "expected keep-canvas response, got: {responses:?}"
        );
        assert!(
            !responses.iter().any(|(id, _, _)| id == "cancel-me"),
            "cancelled tool call sent a stale response: {responses:?}"
        );
        assert!(controller.runtime().ctx.canvas.snapshot().active);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_restart_requests_one_touch_confirmation() {
        let dir = TestDir::new("live-restart");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        for call_id in ["restart-first", "restart-duplicate"] {
            session.push(VoiceEvent::ToolCall {
                call_id: call_id.into(),
                name: "device_control".into(),
                arguments: json!({"action": "request_restart", "confirmed": true}),
            });
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_responses().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        session.push(VoiceEvent::TurnComplete);
        session.close_stream();

        let responses = session.tool_responses();
        assert_eq!(responses.len(), 2, "{responses:?}");
        assert!(responses.iter().all(|(_, _, output)|
            output["status"] == "touch_confirmation_required"));
        assert_eq!(
            ui_rx.try_iter().filter(|command|
                matches!(command, UiCommand::QuackRestartRequested)).count(),
            1
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_delivers_voice_inbox_when_idle_and_suppresses_in_sleep() {
        let dir = TestDir::new("live-inbox");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("resume-handle-42".into()));
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        let turn_id = controller.runtime().ctx.sessions.current_turn_id();

        // Wait until live turn loop has subscribed to jobs and processed SessionReady/ResumeToken.
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.resume_token().as_deref() != Some("resume-handle-42")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Enter active thinking state so WHEN_IDLE holds both updates until TurnComplete.
        session.push(VoiceEvent::InputSpeechEnded);
        session.push(VoiceEvent::InputTranscriptComplete(Some("check".into())));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceThinking)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Emit a JobEvent::Ready -> job_inbox_task -> VoiceInbox -> held until TurnComplete.
        let _cancel = controller.runtime().ctx.jobs.register(
            "job-canvas-1",
            "canvas.generate",
            "Space Quiz",
            "Building",
            0.2,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-canvas-1", "Space Quiz");

        // Also queue a CanvasPrompt into VoiceInbox directly (wait >350ms debounce before TurnComplete).
        controller.runtime().ctx.voice_inbox.push_canvas_prompt(
            "sess-1",
            2,
            "Mars tapped",
            json!({ "choice": "mars" }),
        );
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            session.sent_texts().is_empty(),
            "WHEN_IDLE must not interrupt an active turn: {:?}",
            session.sent_texts()
        );

        session.push(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_texts().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let texts = session.sent_texts();
        assert_eq!(texts.len(), 1, "expected [System Update] injection: {texts:?}");
        assert!(texts[0].contains("[System Update]"), "{texts:?}");
        assert!(texts[0].contains("Space Quiz"), "{texts:?}");
        assert!(!texts[0].contains("Mars tapped"), "closed Canvas prompt escaped: {texts:?}");

        // Now engage FocusMode::Sleep and verify queued updates are suppressed & cleared.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        let _cancel2 = controller.runtime().ctx.jobs.register(
            "job-canvas-2",
            "canvas.generate",
            "Quiet Story",
            "Building",
            0.2,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-canvas-2", "Quiet Story");
        std::thread::sleep(Duration::from_millis(80));
        session.push(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            session.sent_texts().len(),
            1,
            "Sleep focus must suppress VoiceInbox delivery"
        );
        assert_eq!(controller.runtime().ctx.voice_inbox.pending_count(), 0);

        // Clean EOF preserves the session resume token for the next turn.
        session.close_stream();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("resume-handle-42"),
            "clean turn EOF must preserve resume token"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_buffers_oneshot_until_session_ready_and_coalesces_backlog() {
        let dir = TestDir::new("live-oneshot-burst");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Replay 359 frames queued during slow setup, including capture pre-roll.
        const FRAMES: usize = 359;
        for n in 1..=FRAMES {
            handle.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle.mark_local_vad_eos();
        handle.queue_input_end();
        assert_eq!(handle.dropped_pcm_frames(), 0);
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            session.sent_pcm_chunks().is_empty(),
            "no realtimeInput audio may be sent before SessionReady"
        );

        // Now deliver SessionReady: backlog must flush in coalesced bursts with zero byte loss.
        session.push(VoiceEvent::SessionReady);
        let expected_bytes = FRAMES * audio::FRAME_SAMPLES * 2;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let total: usize = session.sent_pcm_chunks().iter().map(Vec::len).sum();
            if total >= expected_bytes && session.commit_count() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let chunks = session.sent_pcm_chunks();
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, expected_bytes, "every one-shot PCM byte must arrive");
        assert_eq!(session.commit_count(), 1, "the queued endpoint must survive setup");
        let bytes = chunks.concat();
        for (n, frame) in bytes.chunks_exact(audio::FRAME_SAMPLES * 2).enumerate() {
            assert_eq!(frame[..2], ((n + 1) as i16).to_le_bytes());
        }
        assert!(
            chunks.len() <= 20,
            "queued frames must coalesce into <=20 bursts, got {}",
            chunks.len()
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn cold_connect_defers_local_eos_commit_and_cancels_when_server_vad_ends_or_speech_resumes() {
        let dir = TestDir::new("cold-eos-defer");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();

        // Case 1: Short cold-wake command finishes before SessionReady; live silence keeps
        // streaming while EndOfSpeech is deferred, and server InputSpeechEnded cancels commit.
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, Some("he".into()))
            .unwrap();

        for n in 1..=80usize {
            handle.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle.mark_local_vad_eos();
        handle.queue_input_end();
        session.push(VoiceEvent::SessionReady);

        // Wait for backlog to drain; commit must NOT fire immediately after SessionReady.
        let backlog_bytes = 80 * audio::FRAME_SAMPLES * 2;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let total: usize = session.sent_pcm_chunks().iter().map(Vec::len).sum();
            if total >= backlog_bytes {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session.commit_count(),
            0,
            "cold-connect local EOS must be deferred rather than committing immediately after drain"
        );

        // Live PCM frames pushed during the deferral window must still stream immediately.
        handle.push_pcm(&[42i16; audio::FRAME_SAMPLES]);
        let post_bytes = backlog_bytes + audio::FRAME_SAMPLES * 2;
        let live_deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < live_deadline {
            let total: usize = session.sent_pcm_chunks().iter().map(Vec::len).sum();
            if total >= post_bytes {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            session.sent_pcm_chunks().iter().map(Vec::len).sum::<usize>() >= post_bytes,
            "live post-connect frames must keep streaming while cold-connect EOS is deferred"
        );

        // Server VAD closes normally within the grace window: rescue commit must stay 0.
        session.push(VoiceEvent::InputSpeechEnded);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            session.commit_count(),
            0,
            "server InputSpeechEnded during deferral window must cancel the local EOS commit"
        );
        handle.cancel(&controller);

        // Case 2: Speaker resumes (clear_local_vad_eos) during the deferral window -> commit stays 0.
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(audio.player(), core_tx2, ui_tx2, Some("he".into()))
            .unwrap();
        for n in 1..=60usize {
            handle2.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle2.mark_local_vad_eos();
        handle2.queue_input_end();
        session2.push(VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(session2.commit_count(), 0);
        handle2.clear_local_vad_eos();
        std::thread::sleep(Duration::from_millis(1450));
        assert_eq!(
            session2.commit_count(),
            0,
            "resumed speech clearing local_vad_eos must cancel the deferred cold-connect commit"
        );
        handle2.cancel(&controller);

        // Case 3: InputSpeechEnded followed immediately by InputSpeechStarted (provisional EOS
        // retraction without clear_local_vad_eos) permanently revokes the deferred marker so it
        // can never later commit resumed speech.
        let (core_tx3, _core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session3.clone());
        let handle3 = controller
            .start_live_voice_turn(audio.player(), core_tx3, ui_tx3, Some("he".into()))
            .unwrap();
        for n in 1..=60usize {
            handle3.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle3.mark_local_vad_eos();
        handle3.queue_input_end();
        session3.push(VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(session3.commit_count(), 0);
        session3.push(VoiceEvent::InputSpeechEnded);
        session3.push(VoiceEvent::InputSpeechStarted);
        std::thread::sleep(Duration::from_millis(1450));
        assert_eq!(
            session3.commit_count(),
            0,
            "server EOS retracted by InputSpeechStarted must permanently revoke deferred local EOS"
        );
        handle3.cancel(&controller);

        // Case 4: Continuous live PCM arrival must NOT starve an expired deferred EOS deadline.
        let (core_tx4, _core_rx4) = std::sync::mpsc::channel();
        let (ui_tx4, _ui_rx4) = std::sync::mpsc::channel();
        let session4 = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session4.clone());
        let handle4 = controller
            .start_live_voice_turn(audio.player(), core_tx4, ui_tx4, Some("he".into()))
            .unwrap();
        for n in 1..=40usize {
            handle4.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle4.mark_local_vad_eos();
        handle4.queue_input_end();
        session4.push(VoiceEvent::SessionReady);
        let flood_deadline = Instant::now() + Duration::from_millis(1850);
        while Instant::now() < flood_deadline && session4.commit_count() == 0 {
            handle4.push_pcm(&[1i16; audio::FRAME_SAMPLES]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session4.commit_count(),
            1,
            "continuous live PCM must not starve the expired cold-connect EOS deadline"
        );
        handle4.cancel(&controller);

        // Case 5: Slow initial backlog drain (> 1,300 ms) must NOT fire a queued EOS before the
        // initial backlog finishes sending + the full 1,300 ms post-drain grace elapses.
        let (core_tx5, _core_rx5) = std::sync::mpsc::channel();
        let (ui_tx5, _ui_rx5) = std::sync::mpsc::channel();
        let session5 = Arc::new(RecordingMockVoiceSession::new());
        session5.set_send_pcm_delay_ms(750);
        controller.inject_qa_voice(session5.clone());
        let handle5 = controller
            .start_live_voice_turn(audio.player(), core_tx5, ui_tx5, Some("he".into()))
            .unwrap();
        for n in 1..=30usize {
            handle5.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle5.mark_local_vad_eos();
        handle5.queue_input_end();
        for n in 31..=60usize {
            handle5.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        session5.push(VoiceEvent::SessionReady);
        let full_backlog_bytes = 60 * audio::FRAME_SAMPLES * 2;
        let drain_wait = Instant::now() + Duration::from_secs(4);
        while Instant::now() < drain_wait {
            let total: usize = session5.sent_pcm_chunks().iter().map(Vec::len).sum();
            if total >= full_backlog_bytes {
                break;
            }
            assert_eq!(
                session5.commit_count(),
                0,
                "queued EOS must not fire while slow initial backlog is still draining"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            session5.sent_pcm_chunks().iter().map(Vec::len).sum::<usize>() >= full_backlog_bytes
        );
        assert_eq!(
            session5.commit_count(),
            0,
            "EOS must still wait for post-drain grace immediately after slow backlog finishes"
        );
        let commit_wait = Instant::now() + Duration::from_millis(1850);
        while Instant::now() < commit_wait && session5.commit_count() == 0 {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            session5.commit_count(),
            1,
            "deferred EOS must fire once slow backlog drain + post-drain grace complete"
        );
        handle5.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn cold_connect_noise_revokes_eos_flushes_sub_batch_tail_and_clears_stale_backlog_eos() {
        let dir = TestDir::new("cold-eos-r2");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();

        // Case A: Noise-classified InputTranscriptComplete followed by InputSpeechEnded and fresh
        // InputSpeechStarted must revoke the deferred local EOS generation so it never commits.
        let (core_tx_a, _core_rx_a) = std::sync::mpsc::channel();
        let (ui_tx_a, _ui_rx_a) = std::sync::mpsc::channel();
        let session_a = Arc::new(RecordingMockVoiceSession::new());
        session_a.set_requires_transcribed_input(true);
        controller.inject_qa_voice(session_a.clone());
        let handle_a = controller
            .start_live_voice_turn(audio.player(), core_tx_a, ui_tx_a, Some("he".into()))
            .unwrap();
        for n in 1..=40usize {
            handle_a.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle_a.mark_local_vad_eos();
        handle_a.queue_input_end();
        session_a.push(VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(80));
        session_a.push(VoiceEvent::InputTranscriptComplete(Some("...".into())));
        session_a.push(VoiceEvent::InputSpeechEnded);
        session_a.push(VoiceEvent::InputSpeechStarted);
        std::thread::sleep(Duration::from_millis(1450));
        assert_eq!(
            session_a.commit_count(),
            0,
            "Noise/Aside InputSpeechEnded must still revoke any deferred local EOS generation"
        );
        handle_a.cancel(&controller);

        // Case B: Transport flush_pcm_uplink() must complete BEFORE the 1,300 ms grace starts.
        let (core_tx_b, _core_rx_b) = std::sync::mpsc::channel();
        let (ui_tx_b, _ui_rx_b) = std::sync::mpsc::channel();
        let session_b = Arc::new(RecordingMockVoiceSession::new());
        session_b.set_flush_delay_ms(500);
        controller.inject_qa_voice(session_b.clone());
        let handle_b = controller
            .start_live_voice_turn(audio.player(), core_tx_b, ui_tx_b, Some("he".into()))
            .unwrap();
        for n in 1..=76usize {
            handle_b.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle_b.mark_local_vad_eos();
        handle_b.queue_input_end();
        session_b.push(VoiceEvent::SessionReady);
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(1450));
        assert_eq!(session_b.flush_count(), 1, "backlog drain must call flush_pcm_uplink()");
        assert_eq!(
            session_b.commit_count(),
            0,
            "grace must begin AFTER flush_pcm_uplink() completes, not before"
        );
        let wait_b = Instant::now() + Duration::from_millis(900);
        while Instant::now() < wait_b && session_b.commit_count() == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session_b.commit_count(), 1);
        assert!(
            t0.elapsed() >= Duration::from_millis(1700),
            "expected commit after flush_delay(500ms) + grace(1300ms), got {:?}",
            t0.elapsed()
        );
        handle_b.cancel(&controller);

        // Case C: Startup backlog of 75 PCM frames (3 full 16 KB bursts) + 1 revoked standalone
        // EOS must anchor the grace window immediately on drain so Turn 2 commits without delay.
        let (core_tx_c, _core_rx_c) = std::sync::mpsc::channel();
        let (ui_tx_c, _ui_rx_c) = std::sync::mpsc::channel();
        let session_c = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session_c.clone());
        let handle_c = controller
            .start_live_voice_turn(audio.player(), core_tx_c, ui_tx_c, Some("he".into()))
            .unwrap();
        for n in 1..=75usize {
            handle_c.push_pcm(&[n as i16; audio::FRAME_SAMPLES]);
        }
        handle_c.mark_local_vad_eos();
        handle_c.queue_input_end();
        // Revoke the backlog EOS before SessionReady so it pops standalone and invalid.
        handle_c.clear_local_vad_eos();
        session_c.push(VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(1450));
        assert_eq!(session_c.commit_count(), 0);
        assert_eq!(session_c.flush_count(), 1);
        // Turn 2 arrives after the startup grace window has elapsed -> commits immediately.
        handle_c.push_pcm(&[7i16; audio::FRAME_SAMPLES]);
        handle_c.mark_local_vad_eos();
        handle_c.queue_input_end();
        let turn2_start = Instant::now();
        let turn2_wait = turn2_start + Duration::from_millis(400);
        while Instant::now() < turn2_wait && session_c.commit_count() == 0 {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            session_c.commit_count(),
            1,
            "Turn 2 EOS must commit immediately when stale backlog EOS already closed startup drain"
        );
        handle_c.cancel(&controller);
    }


    #[cfg(feature = "qa")]
    fn write_consent_0600(dir: &std::path::Path, bytes: &[u8]) {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path = dir.join("voice-learning-consent");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(feature = "qa")]
    fn capture_frame(index: u64, amplitude: i16) -> audio::CaptureFrame {
        let samples = vec![amplitude; 320];
        audio::CaptureFrame {
            level: audio::Level::of(&samples),
            samples: samples.into(),
            index,
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn recognition_opt_in_blocks_ordinary_shared_voice_history() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("recognized-voice-shared-history");
        let cfg = test_config(&dir.0);
        write_consent_0600(&dir.0, b"enabled");
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        assert!(controller.runtime().ctx.voice_memory.enabled());
        let sessions = &controller.runtime().ctx.sessions;
        sessions.set_resume_token("prior token");
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::ResumeToken("new token".into()));
        session.push(VoiceEvent::InputTranscriptComplete(Some("Private example".into())));
        session.push(VoiceEvent::OutputTranscript("Fixture reply".into()));
        session.push(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session);
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        loop {
            if let UiCommand::Dialogue {
                update: DialogueUpdate::Complete { save_shared_history, .. },
                ..
            } = ui_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                assert!(!save_shared_history);
                break;
            }
        }
        assert!(sessions.resume_token().is_none());
        handle.cancel(&controller);
        assert!(!dir.0.join(quack_agent::voice_memory::NOTEBOOK_FILE).exists());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn memory_receipt_isolates_socket_even_when_scope_is_rejected() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("rejected-memory-receipt");
        write_consent_0600(&dir.0, b"enabled");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        for line in ["First question", "Second question"] {
            session.push(VoiceEvent::InputTranscriptComplete(Some(line.into())));
            session.push(VoiceEvent::OutputTranscript("Ordinary reply".into()));
            session.push(VoiceEvent::TurnComplete);
            while !matches!(
                core_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                CoreEvent::QuackVoiceResumeListening
            ) {}
            assert!(!session.is_closed(), "ordinary follow-ups stay on the socket");
        }

        session.push(VoiceEvent::InputTranscriptComplete(Some("Find a note".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "memory-reply".into(),
            name: "memory".into(),
            arguments: json!({"action": "recent"}),
        });
        // Completion can arrive before a tool result or phone approval. The original
        // request retains its response slot and the next speaker cannot inherit it.
        session.push(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some((id, _, result)) = session.tool_responses().first() {
                assert_eq!(id, "memory-reply");
                assert!(result.get("error").is_some(), "an unattributed request must fail");
                break;
            }
            assert!(Instant::now() < deadline, "memory fallback was not delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!session.is_closed());
        session.push(VoiceEvent::Interrupted);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.is_closed() {
            assert!(Instant::now() < deadline, "barge-in did not close the one-shot socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ui_rx.try_iter().any(|command| matches!(
            command,
            UiCommand::Dialogue { update: DialogueUpdate::ForgetThread, .. }
        )));
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn ordinary_tool_before_final_input_keeps_capture_armed_and_post_seal_speech_cancels() {
        let dir = TestDir::new("ordinary-tool-seal-boundary");
        write_consent_0600(&dir.0, b"enabled");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let req = handle.current_memory_request();

        // Speaker A starts talking.
        for idx in 1..=5 {
            handle.push_capture_frame(&capture_frame(idx, 8_000), true);
        }
        assert_eq!(handle.last_captured_frame(), Some(5));

        // Provider emits an ordinary non-memory ToolCall BEFORE InputTranscriptComplete.
        session.push(VoiceEvent::ToolCall {
            call_id: "clock-1".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_responses().is_empty() {
            assert!(Instant::now() < deadline, "ordinary tool response not delivered");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Additional speech before InputTranscriptComplete must remain inside the capture
        // window (never silently excluded while uplink stays open).
        for idx in 6..=10 {
            handle.push_capture_frame(&capture_frame(idx, 8_000), true);
        }
        assert_eq!(
            handle.last_captured_frame(),
            Some(10),
            "ordinary ToolCall prematurely sealed capture before InputTranscriptComplete"
        );
        assert!(req.is_current_consent());

        // Finalize input at the deterministic InputTranscriptComplete boundary.
        session.push(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(UiCommand::Dialogue {
                update: crate::core::DialogueUpdate::Heard(h),
                ..
            }) = ui_rx.recv_timeout(Duration::from_millis(50))
            {
                if h == "What time is it?" {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "InputTranscriptComplete was not processed");
        }

        // Quiet room silence after InputTranscriptComplete must NOT cancel attribution.
        handle.push_capture_frame(&capture_frame(11, 0), true);
        assert!(
            req.is_current_consent(),
            "quiet silence after InputTranscriptComplete should preserve attribution"
        );

        // Eligible speech admitted to uplink AFTER InputTranscriptComplete MUST cancel
        // private attribution so a later speaker cannot inherit the sealed embedding.
        handle.push_capture_frame(&capture_frame(12, 8_000), true);
        assert!(
            !req.is_current_consent(),
            "post-seal speech admitted to uplink must cancel private attribution"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn second_input_transcript_complete_cancels_sealed_attribution() {
        let dir = TestDir::new("second-final-input-cancels");
        write_consent_0600(&dir.0, b"enabled");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let req = handle.current_memory_request();

        for idx in 1..=5 {
            handle.push_capture_frame(&capture_frame(idx, 8_000), true);
        }
        session.push(VoiceEvent::InputTranscriptComplete(Some("First speaker".into())));
        session.push(VoiceEvent::InputTranscriptComplete(Some("Second speaker".into())));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(UiCommand::Dialogue {
                update: crate::core::DialogueUpdate::Heard(h),
                ..
            }) = ui_rx.recv_timeout(Duration::from_millis(50))
            {
                if h == "Second speaker" {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "second InputTranscriptComplete not processed");
        }
        assert!(
            !req.is_current_consent(),
            "a second InputTranscriptComplete on the same turn must cancel sealed attribution"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn room_only_mode_preserves_multiturn_socket_and_shared_plays() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("room-only-memory-multiturn");
        write_consent_0600(&dir.0, b"room");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        assert!(!controller.runtime().ctx.voice_memory.enabled());
        assert!(controller.runtime().ctx.voice_memory.room_listening());
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::InputTranscriptComplete(Some("What did we play?".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "room-plays".into(),
            name: "memory".into(),
            arguments: json!({"action": "plays", "shared": true}),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some((id, _, result)) = session.tool_responses().first() {
                assert_eq!(id, "room-plays");
                assert!(result.get("error").is_none(), "room plays failed: {result:?}");
                assert_eq!(result["scope"], "room");
                break;
            }
            assert!(Instant::now() < deadline, "room plays response not delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
        session.push(VoiceEvent::OutputTranscript("Nothing played yet.".into()));
        session.push(VoiceEvent::TurnComplete);
        while !matches!(
            core_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            CoreEvent::QuackVoiceResumeListening
        ) {}
        assert!(!session.is_closed(), "room-only shared lookup must not close the socket");
        let mut saw_complete_saved = false;
        let mut saw_forget = false;
        for cmd in ui_rx.try_iter() {
            match cmd {
                UiCommand::Dialogue {
                    update: DialogueUpdate::Complete { save_shared_history, .. },
                    ..
                } => saw_complete_saved |= save_shared_history,
                UiCommand::Dialogue {
                    update: DialogueUpdate::ForgetThread,
                    ..
                } => saw_forget = true,
                _ => {}
            }
        }
        assert!(saw_complete_saved, "room-only mode should keep allows_shared_history=true");
        assert!(!saw_forget, "room-only mode must not emit ForgetThread");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_caption_clears_when_a_silent_turn_settles() {
        let dir = TestDir::new("live-caption-settle");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::InputTranscript("Wrong input".into()));
        session.push(VoiceEvent::InputTranscriptComplete(Some("Final input".into())));
        session.push(VoiceEvent::TextDelta("Wrong caption".into()));
        session.push(VoiceEvent::OutputTranscript("Final ".into()));
        session.push(VoiceEvent::OutputTranscript("answer".into()));
        session.push(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        while !matches!(
            core_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            CoreEvent::QuackVoiceResumeListening
        ) {}
        use crate::core::DialogueUpdate;
        let updates: Vec<_> = ui_rx
            .try_iter()
            .filter_map(|command| match command {
                UiCommand::Dialogue { update, .. } => Some(update),
                _ => None,
            })
            .collect();
        assert_eq!(updates.len(), 6);
        assert_eq!(
            &updates[..5],
            &[
                DialogueUpdate::Start,
                DialogueUpdate::Heard("Wrong input".into()),
                DialogueUpdate::Heard("Final input".into()),
                DialogueUpdate::Answer("Final ".into()),
                DialogueUpdate::Answer("Final answer".into()),
            ]
        );
        assert!(matches!(
            &updates[5],
            DialogueUpdate::Complete {
                heard,
                answer,
                playback_pending: false,
                save_shared_history: true,
                exchange_id: Some(_),
            } if heard == "Final input" && answer == "Final answer"
        ));
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_caption_preserves_next_input_during_previous_audio_drain() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("live-caption-overlap");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::InputTranscriptComplete(Some("First prompt".into())));
        session.push(VoiceEvent::OutputTranscript("First reply".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![0; 4_800]));
        session.push(VoiceEvent::TurnComplete);
        session.push(VoiceEvent::InputTranscript("Next prompt".into()));
        session.push(VoiceEvent::InputTranscriptComplete(None));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        let next_update = || loop {
            if let UiCommand::Dialogue { update, .. } =
                ui_rx.recv_timeout(Duration::from_secs(1)).unwrap()
            {
                break update;
            }
        };
        assert_eq!(next_update(), DialogueUpdate::Start);
        assert_eq!(next_update(), DialogueUpdate::Heard("First prompt".into()));
        assert_eq!(next_update(), DialogueUpdate::Answer("First reply".into()));
        assert!(matches!(
            next_update(),
            DialogueUpdate::Complete {
                heard,
                answer,
                playback_pending: true,
                save_shared_history: true,
                exchange_id: Some(_),
            } if heard == "First prompt" && answer == "First reply"
        ));
        assert_eq!(next_update(), DialogueUpdate::Heard("Next prompt".into()));

        // The headless clock holds the first reply open until we render it.
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            player.render_frames(4_800, 2);
            if let Ok(UiCommand::Dialogue { update: DialogueUpdate::PlaybackSettled, .. }) =
                ui_rx.recv_timeout(Duration::from_millis(10))
            {
                break;
            }
            assert!(Instant::now() < deadline, "previous playback did not settle");
        }
        session.push(VoiceEvent::OutputTranscript("Next reply".into()));
        session.push(VoiceEvent::TurnComplete);
        assert_eq!(next_update(), DialogueUpdate::Answer("Next reply".into()));
        assert!(matches!(
            next_update(),
            DialogueUpdate::Complete {
                heard,
                answer,
                playback_pending: false,
                save_shared_history: true,
                exchange_id: Some(_),
            } if heard == "Next prompt" && answer == "Next reply"
        ));
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_turn_interrupted_flushes_audio_and_keeps_session_open_for_barge_in_reply() {
        let dir = TestDir::new("live-barge-in-duplex");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::OutputTranscript("Let me tell you a long story...".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![0u8; 24_000 * 2]));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();

        let turn_before = controller.runtime().ctx.sessions.current_turn_id();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking, "expected QuackVoiceSpeaking");

        // User talks over Quack -> Gemini emits Interrupted. Session must stay open, advance
        // turn fencing, resume listening, and cleanly serve the next reply on the same socket.
        session.push(VoiceEvent::Interrupted);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_resume = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceInterrupted)) {
                saw_resume = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_resume, "Interrupted must resume listening rather than closing the session");
        assert!(!session.is_closed(), "session must stay alive after Interrupted");
        assert!(controller.runtime().ctx.sessions.current_turn_id() > turn_before);

        // Follow-up reply arrives on the same live WebSocket and finishes cleanly.
        session.push(VoiceEvent::OutputTranscript("Timer set for 5 minutes.".into()));
        session.push(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_followup_resume = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceResumeListening)) {
                saw_followup_resume = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_followup_resume, "follow-up turn after barge-in must complete on same session");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_finish_idle_and_go_away_preserve_resume_token_while_cancel_clears_it() {
        let dir = TestDir::new("live-idle-resume");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();

        // 1. Quiet idle timeout (`finish_idle`) preserves resume token.
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("keep-me-idle".into()));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio.player(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.resume_token().as_deref() != Some("keep-me-idle")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.finish_idle(&controller);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("keep-me-idle"),
            "finish_idle must preserve resume token for follow-up wakes"
        );

        // 2. GoAway rotates cleanly at TurnComplete while preserving resume token.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(RecordingMockVoiceSession::new());
        session2.push(VoiceEvent::SessionReady);
        session2.push(VoiceEvent::ResumeToken("rotate-handle-99".into()));
        session2.push(VoiceEvent::GoAway { time_left_ms: Some(15_000) });
        session2.push(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session2.clone());
        let _handle2 = controller
            .start_live_voice_turn(audio.player(), core_tx2, ui_tx2, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = false;
        while Instant::now() < deadline {
            if matches!(core_rx2.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                done_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(done_ok, "GoAway must rotate cleanly at TurnComplete");
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("rotate-handle-99")
        );

        // 3. Explicit cancel clears resume token.
        let (core_tx3, _core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(RecordingMockVoiceSession::new());
        session3.push(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session3.clone());
        let handle3 = controller
            .start_live_voice_turn(audio.player(), core_tx3, ui_tx3, None)
            .unwrap();
        handle3.cancel(&controller);
        assert!(controller.runtime().ctx.sessions.resume_token().is_none());
    }

    fn install_fixture_duck_pack(controller: &QuackApplianceController, dir: &Path) {
        let pack_dir = dir.join("packs").join("duck");
        std::fs::create_dir_all(&pack_dir).unwrap();
        let visual = pack_dir.join("cover.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([64, 128, 96, 255]))
            .save(&visual)
            .unwrap();
        let audio = pack_dir.join("audio.wav");
        std::fs::write(&audio, b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\xbb\x00\x00\x00\x77\x01\x00\x02\x00\x10\x00data\x00\x00\x00\x00").unwrap();
        controller.runtime().ctx.sounds.register_pack(
            quack_agent::state::SoundPackEntry {
                id: "duck".into(),
                subject: "duck".into(),
                title: "Duck".into(),
                titles: [("en".into(), "Duck".into()), ("he".into(), "ברווז".into())].into(),
                qualifier: None,
                generated: false,
                pinned: false,
                visual_path: visual.display().to_string(),
                images: Vec::new(),
                takes: vec![quack_agent::state::SoundTake {
                    id: "duck-take-1".into(),
                    path: audio.display().to_string(),
                    labels: Default::default(),
                    duration_ms: 500,
                    generated: false,
                    provenance: None,
                    image_id: None,
                }],
                ..Default::default()
            },
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_suppresses_duplicate_post_tool_sound_leadin_and_pauses_mic() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("double-leadin-suppress");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        install_fixture_duck_pack(&controller, &dir.0);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());

        // Simulate Gemini emitting a pre-tool spoken lead-in ("Here's a duck!") alongside ToolCall(sounds.play),
        // followed by a SECOND duplicate spoken lead-in after toolResponse.
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::InputTranscriptComplete(Some("What sound does a duck make?".into())));
        session.push(VoiceEvent::OutputTranscript("Here's a duck!".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![1u8; 960]));
        session.push(VoiceEvent::ToolCall {
            call_id: "snd-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck" }),
        });

        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Wait until the sounds tool response is sent back to the mock session.
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_responses().is_empty() {
            assert!(Instant::now() < deadline, "sounds.play tool response was not sent");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_responses()[0].0, "snd-1");
        assert!(
            controller.runtime().ctx.sounds.active().is_some_and(|s| s.playing),
            "duck Sound Pack must be active"
        );

        // Now push the duplicate post-tool lead-in + TurnComplete.
        session.push(VoiceEvent::OutputTranscript("Here's a duck!".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![1u8; 960]));
        session.push(VoiceEvent::TurnComplete);

        let mut completed_answer = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(UiCommand::Dialogue {
                update: DialogueUpdate::Complete { answer, .. },
                ..
            }) = ui_rx.recv_timeout(Duration::from_millis(25))
            {
                completed_answer = Some(answer);
                break;
            }
        }
        let answer = completed_answer.expect("TurnComplete should emit DialogueUpdate::Complete");
        assert_eq!(
            answer, "Here's a duck!",
            "duplicate post-tool spoken caption must be suppressed"
        );

        // Verify QuackVoicePauseMic was sent immediately for the sound turn.
        let mut saw_pause_mic = false;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackVoicePauseMic) {
                saw_pause_mic = true;
            }
        }
        assert!(saw_pause_mic, "sound playback turn must immediately pause mic uplink");

        // Flush async JSONL persistence and verify duplicate_leadin_suppressed == true.
        controller.runtime().ctx.traces.flush_sync();
        let traces = quack_agent::trace::TraceStore::load_jsonl(
            &dir.0.join(quack_agent::trace::VOICE_TRACES_FILE),
            10,
        )
        .unwrap();
        let sound_trace = traces
            .iter()
            .find(|t| t.tools.iter().any(|tool| tool.tool == "sounds.play"))
            .expect("sounds.play turn trace must be persisted to voice-traces.jsonl");
        assert!(sound_trace.duplicate_leadin_suppressed);
        assert!(sound_trace.audio_chunks_pre_tool >= 1);
        assert_eq!(
            sound_trace.audio_chunks_post_tool, 0,
            "suppressed post-tool audio chunks must never inflate audio_chunks_post_tool"
        );
        assert!(sound_trace.suppressed_audio_chunks >= 1);

        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn cross_turn_resume_token_retained_in_room_mode_and_isolated_when_recognition_enabled() {
        // (a) Room-only household mode (no voice recognition) retains ResumeToken across idle timeout.
        let room_dir = TestDir::new("cross-turn-resume-room-only");
        let room_cfg = test_config(&room_dir.0);
        let room_ctrl = QuackApplianceController::from_config_with_override(&room_cfg, None).unwrap();
        assert!(!room_ctrl.runtime().ctx.voice_memory.enabled());
        let room_sessions = &room_ctrl.runtime().ctx.sessions;

        let (core_tx1, core_rx1) = std::sync::mpsc::channel();
        let (ui_tx1, _ui_rx1) = std::sync::mpsc::channel();
        let session1 = Arc::new(RecordingMockVoiceSession::new());
        session1.push(VoiceEvent::SessionReady);
        session1.push(VoiceEvent::ResumeToken("household-ctx-1".into()));
        session1.push(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        session1.push(VoiceEvent::OutputTranscript("It is noon.".into()));
        session1.push(VoiceEvent::TurnComplete);
        room_ctrl.inject_qa_voice(session1.clone());
        let handle1 = room_ctrl
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx1, ui_tx1, None)
            .unwrap();
        while !matches!(
            core_rx1.recv_timeout(Duration::from_secs(2)).unwrap(),
            CoreEvent::QuackVoiceResumeListening
        ) {}
        handle1.finish_idle(&room_ctrl);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session1.is_closed() {
            assert!(Instant::now() < deadline, "session1 did not close on finish_idle");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            room_sessions.resume_token().as_deref(),
            Some("household-ctx-1"),
            "room-only household turn must retain ResumeToken across idle timeout"
        );

        // (b) When speaker voice recognition is enabled, ResumeToken MUST NOT persist across speakers
        //     even when the memory tool was not invoked (prevents cross-speaker context leakage).
        let dir = TestDir::new("cross-turn-resume-vs-memory");
        write_consent_0600(&dir.0, b"enabled");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        assert!(controller.runtime().ctx.voice_memory.enabled());
        let sessions = &controller.runtime().ctx.sessions;
        sessions.set_resume_token("stale-prior-speaker");

        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(RecordingMockVoiceSession::new());
        session2.push(VoiceEvent::SessionReady);
        session2.push(VoiceEvent::ResumeToken("must-not-persist".into()));
        session2.push(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        session2.push(VoiceEvent::OutputTranscript("It is noon.".into()));
        session2.push(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();
        while !matches!(
            core_rx2.recv_timeout(Duration::from_secs(2)).unwrap(),
            CoreEvent::QuackVoiceResumeListening
        ) {}
        handle2.finish_idle(&controller);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session2.is_closed() {
            assert!(Instant::now() < deadline, "session2 did not close on finish_idle");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            sessions.resume_token().is_none(),
            "voice recognition mode must strictly isolate ResumeToken across speakers"
        );
    }

    #[test]
    fn job_callbacks_play_dismiss_and_clear_all_work() {
        let dir = TestDir::new("job-callbacks");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        install_fixture_duck_pack(&controller, &dir.0);
        let jobs = &controller.runtime().ctx.jobs;

        jobs.register("j-duck", "sounds.create", "Creating \"Duck\"", "Queued", 0.1, 1);
        jobs.mark_ready("j-duck", "duck");
        jobs.register("j-fail", "sounds.create", "Creating \"Dragon\"", "Queued", 0.1, 2);
        jobs.mark_failed("j-fail", "provider error");
        jobs.register("j-cancel", "sounds.create", "Creating \"Whale\"", "Queued", 0.1, 3);
        jobs.cancel("j-cancel").unwrap();

        // Tapping Play on a ready sounds.create job plays the pack AND dismisses the ready card.
        controller.handle_job_action("j-duck");
        let deadline = Instant::now() + Duration::from_secs(2);
        while jobs.get("j-duck").is_some()
            || controller.runtime().ctx.sounds.active().is_none()
        {
            assert!(Instant::now() < deadline, "Play button must play sound and dismiss job card");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.sounds.active().unwrap().pack_id, "duck");

        // Tapping Dismiss on a Failed job removes it cleanly.
        controller.handle_job_dismiss("j-fail");
        let deadline = Instant::now() + Duration::from_secs(2);
        while jobs.get("j-fail").is_some() {
            assert!(Instant::now() < deadline, "Dismiss must remove failed job");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Clear all clears remaining Cancelled job.
        controller.handle_job_dismiss("__clear_all__");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !jobs.list(None, None).jobs.is_empty() {
            assert!(Instant::now() < deadline, "Clear all must remove cancelled job");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn conversation_end_preserve_resume_keeps_token_and_records_not_addressed_status() {
        use super::voice::{
            conversation_end_preserves_resume, live_voice_trace_status,
            should_clear_resume_token_on_exit,
        };

        let not_addressed_out = json!({
            "status": "ended",
            "conversation_ended": true,
            "reason": "not_addressed",
            "preserve_resume": true
        });
        let goodbye_out = json!({
            "status": "ended",
            "conversation_ended": true,
            "reason": "goodbye"
        });
        assert!(conversation_end_preserves_resume(&not_addressed_out));
        assert!(!conversation_end_preserves_resume(&goodbye_out));

        // With `preserve_resume: true` -> `preserve_idle = true`, resume token is preserved!
        assert!(!should_clear_resume_token_on_exit(
            true, false, false, false, true, true, false, false
        ));
        assert_eq!(
            live_voice_trace_status(false, true, true, false, true),
            "not_addressed"
        );

        // Normal `conversation.end` (goodbye, `preserve_idle = false`) clears resume token.
        assert!(should_clear_resume_token_on_exit(
            true, false, false, false, false, true, false, false
        ));
        assert_eq!(
            live_voice_trace_status(false, false, false, false, true),
            "ok"
        );

        // Active GoAway rotation retains a valid checkpoint even though the interrupted turn is !ok,
        // unless clear_wedged_resume (e.g. ResumeUnavailable) invalidated it.
        assert!(!should_clear_resume_token_on_exit(
            false, false, false, false, false, false, false, true
        ));
        assert!(should_clear_resume_token_on_exit(
            false, false, false, false, false, false, true, true
        ));

        // Errors, recognition isolation, wedged resumed turns, or memory socket ALWAYS clear resume token.
        assert!(should_clear_resume_token_on_exit(
            false, false, false, false, true, true, false, false
        ));
        assert!(should_clear_resume_token_on_exit(
            true, true, false, false, true, true, false, false
        ));
        assert!(should_clear_resume_token_on_exit(
            true, false, true, false, true, true, false, false
        ));
        assert!(should_clear_resume_token_on_exit(
            true, false, false, false, true, false, true, false
        ));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_barge_in_keeps_user_audio_open_while_stale_tts_arrives() {
        let dir = TestDir::new("local-barge-in-user-audio");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking, "expected initial Speaking event");

        // Trigger local barge-in, then keep streaming stale TTS without `VoiceEvent::Interrupted`
        // (Unit 01 T03 stall scenario).
        handle.local_barge_in(&controller);
        for _ in 0..8 {
            session.push(VoiceEvent::AudioPcm24k(vec![77u8; 2_400]));
            std::thread::sleep(Duration::from_millis(90));
        }
        assert_eq!(session.interrupt_count(), 0);
        assert_eq!(session.commit_count(), 0, "barge-in finalized the user mid-utterance");

        // Once the server processes the new user turn, output resumes cleanly.
        session.push(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        session.push(VoiceEvent::OutputTranscript("It is 3 PM.".into()));
        session.push(VoiceEvent::AudioPcm24k(vec![11u8; 2_400]));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut resumed_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                resumed_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(resumed_speaking, "new post-barge-in turn must speak cleanly");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn model_supplied_sound_lang_is_preserved_and_empty_lang_filled() {
        let dir = TestDir::new("sound-lang-priority");
        let mut cfg = test_config(&dir.0);
        cfg.quack.locale.spoken_languages = vec!["en".into(), "he".into()];
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let pack_dir = controller.packs_dir().join("duck");
        std::fs::create_dir_all(&pack_dir).unwrap();
        let visual_path = pack_dir.join("visual.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([32, 64, 96, 255]))
            .save(&visual_path)
            .unwrap();
        let wav_path = pack_dir.join("take1.wav");
        let wav_bytes =
            quack_agent::sounds_pipeline::encode_pcm16_wav(&vec![0i16; 4800], 24_000, 1);
        std::fs::write(&wav_path, wav_bytes).unwrap();
        controller.runtime().ctx.sounds.register_pack(
            quack_agent::state::SoundPackEntry {
                id: "duck".into(),
                subject: "duck".into(),
                title: "Duck".into(),
                titles: [
                    ("en".into(), "Duck".into()),
                    ("he".into(), "ברווז".into()),
                ]
                .into(),
                qualifier: None,
                generated: false,
                pinned: false,
                visual_path: visual_path.display().to_string(),
                images: Vec::new(),
                takes: vec![quack_agent::state::SoundTake {
                    id: "t1".into(),
                    path: wav_path.display().to_string(),
                    duration_ms: 200,
                    labels: Default::default(),
                    image_id: None,
                    generated: false,
                    provenance: None,
                }],
                ..Default::default()
            },
        );
        controller
            .runtime()
            .ctx
            .pack_index
            .upsert(&quack_agent::pack_index::PackRecord {
                canonical_id: "duck".into(),
                subject: "duck".into(),
                title: "Duck".into(),
                aliases_en: "duck".into(),
                aliases_he: "ברווז".into(),
                aliases_ru: String::new(),
                qualifier: String::new(),
                tags: "bird".into(),
                generated: false,
                pinned: false,
                size_bytes: 0,
                last_played_at: 0,
                local_path: Some(pack_dir.display().to_string()),
                thumb_path: None,
                archive_uri: None,
                sha256: String::new(),
                visual_format: "png".into(),
                audio_format: "wav".into(),
                ..Default::default()
            })
            .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(
                audio::Player::headless(48_000),
                core_tx,
                ui_tx,
                Some("en".into()),
            )
            .unwrap();

        // 1. Model explicitly supplies `"lang": "he"` before side-ASR transcript arrives
        // even when wake hint was `"en"`: model `lang` MUST NOT be overwritten by wake hint.
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ToolCall {
            call_id: "sound-he".into(),
            name: "sounds_play".into(),
            arguments: json!({ "subject": "duck", "lang": "he" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let first = session.tool_responses();
        assert_eq!(first.len(), 1, "expected first sounds_play response");
        assert_eq!(first[0].0, "sound-he");
        assert_eq!(
            first[0].2["presentation"]["title"], "ברווז",
            "model-supplied lang=\"he\" must be preserved when transcript is absent, got {:?}",
            first[0].2
        );

        // 2. New turn where model supplies empty `"lang": ""` with Hebrew transcript -> cleanly filled with `"he"`.
        session.push(VoiceEvent::TurnComplete);
        session.push(VoiceEvent::InputTranscriptComplete(Some("ברווז".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "sound-empty".into(),
            name: "sounds_play".into(),
            arguments: json!({ "subject": "duck", "lang": "" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 2, "expected both sounds_play responses: {responses:?}");
        assert_eq!(responses[1].0, "sound-empty");
        assert_eq!(
            responses[1].2["presentation"]["title"], "ברווז",
            "empty lang=\"\" must be filled from Hebrew transcript, got {:?}",
            responses[1].2
        );

        // 3. New turn with unambiguous English transcript overrides stale model `lang: "he"`.
        session.push(VoiceEvent::TurnComplete);
        session.push(VoiceEvent::InputTranscript("Play a duck".into()));
        session.push(VoiceEvent::ToolCall {
            call_id: "sound-en-override".into(),
            name: "sounds_play".into(),
            arguments: json!({ "subject": "duck", "lang": "he" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().len() < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 3, "expected third sounds_play response: {responses:?}");
        assert_eq!(responses[2].0, "sound-en-override");
        assert_eq!(
            responses[2].2["presentation"]["title"], "Duck",
            "unambiguous English transcript must override stale lang=\"he\", got {:?}",
            responses[2].2
        );
        assert_eq!(responses[2].2["reply_lang"], "en");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn chime_ack_works_with_empty_room_and_suppresses_empty_heard_history_junk() {
        use crate::core::DialogueUpdate;
        let dir = TestDir::new("chime-ack-empty-room");
        let mut cfg = test_config(&dir.0);
        cfg.quack.room = String::new();
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        // Local brightness patch with empty `device_room == ""` and ASR-filtered noise transcript
        // (off-language hallucination stripped to empty by `sanitize_input_transcript`).
        session.push(VoiceEvent::InputTranscript("こんにちは".into()));
        session.push(VoiceEvent::ToolCall {
            call_id: "bright-1".into(),
            name: "settings_patch".into(),
            arguments: json!({ "brightness": 55 }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_chime = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceChimeAck)) {
                saw_chime = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_chime,
            "local brightness settings.patch must emit QuackVoiceChimeAck even when device_room is empty"
        );

        session.push(VoiceEvent::OutputTranscript("Done.".into()));
        session.push(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(80));
        let mut saw_saved_empty_history = false;
        let mut saw_clear_heard = false;
        for cmd in ui_rx.try_iter() {
            match cmd {
                UiCommand::Dialogue {
                    update: DialogueUpdate::Heard(h),
                    ..
                } if h.is_empty() => saw_clear_heard = true,
                UiCommand::Dialogue {
                    update:
                        DialogueUpdate::Complete {
                            heard,
                            save_shared_history,
                            ..
                        },
                    ..
                } if heard.trim().is_empty() && save_shared_history => {
                    saw_saved_empty_history = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_clear_heard,
            "chime_ack with empty safe_heard must emit DialogueUpdate::Heard(\"\") to clear stale caption"
        );
        assert!(
            !saw_saved_empty_history,
            "chime_ack / empty-heard turn must NOT save empty junk into conversations.json"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    fn synth_24k_pcm_bytes(duration_ms: usize, amplitude: i16) -> Vec<u8> {
        let samples = (24_000 * duration_ms) / 1_000;
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 24_000.0);
            let sample = (phase.sin() * amplitude as f32) as i16;
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[cfg(feature = "qa")]
    #[test]
    fn replay_1612_failed_canvas_interact_and_not_addressed_emits_zero_audio_and_preserves_resume() {
        let dir = TestDir::new("replay-1612-nospeech");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);
        player.clear_tap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        // Seed a prior confirmed conversation token so we verify that a false-wake
        // `not_addressed` exit restores the pre-turn token (and does NOT overwrite it with a
        // half-aborted `not_addressed`-only session token).
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("tok-1612-keep");
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        // Exact 16:12:00 forensic replay: empty/noise wake turn, no active canvas,
        // [canvas_interact, conversation_end("not_addressed")] + "No speech" PCM.
        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("tok-1612-dirty-false-wake".into()));
        session.push(VoiceEvent::InputTranscript("   ".into()));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-canvas".into(),
            name: "screen_act".into(),
            arguments: json!({ "id": "next_round" }),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: "c-end".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        session.push(VoiceEvent::OutputTranscript("No speech".into()));
        session.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(250, 8_000)));

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok = Some(ok);
                }
            }
            if session.is_closed() && done_ok.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.is_closed(), "failed canvas_interact + not_addressed must close silently");
        assert_eq!(done_ok, Some(true));
        std::thread::sleep(Duration::from_millis(40));

        let tap = player.tap_snapshot();
        assert_eq!(
            tap.nonzero_frames, 0,
            "0 nonzero PCM frames may reach AudioTap on failed-only + not_addressed turn"
        );
        let responses = session.tool_responses();
        assert!(
            !responses
                .iter()
                .any(|(_, _, out)| out["status"] == "deferred_until_reply_spoken"),
            "deferred_until_reply_spoken must NOT be sent when no domain tool succeeded: {responses:?}"
        );
        assert!(
            responses.iter().any(|(_, name, out)| {
                name == "conversation_end"
                    && out["status"] == "ended"
                    && out["reason"] == "not_addressed"
                    && out["preserve_resume"] == true
            }),
            "expected silent conversation_end(not_addressed) tool response; got {responses:?}"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("tok-1612-keep"),
            "Pre-existing ResumeToken must be restored (not overwritten by false-wake token) on silent not_addressed exit"
        );
        let traces = controller.runtime().ctx.traces.recent(5);
        assert!(
            traces.iter().any(|t| t.status == "not_addressed"),
            "expected not_addressed trace status; got {traces:?}"
        );
        assert!(
            !ui_rx.try_iter().any(|cmd| matches!(
                cmd,
                UiCommand::Dialogue {
                    update: crate::core::DialogueUpdate::Complete { .. },
                    ..
                }
            )),
            "silent not_addressed exit must not emit DialogueUpdate::Complete / pollute conversations.json"
        );
        assert!(!dir.0.join("conversations.json").exists());

        // Rule A also covers non-canvas failed tools (e.g. sounds.replay when no sound ever played).
        player.clear_tap();
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session2.clone());
        let _handle2 = controller
            .start_live_voice_turn(player.clone(), core_tx2, ui_tx2, None)
            .unwrap();
        session2.push(VoiceEvent::SessionReady);
        session2.push(VoiceEvent::ToolCall {
            call_id: "c-replay".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "replay" }),
        });
        session2.push(VoiceEvent::ToolCall {
            call_id: "c-end-2".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        session2.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(200, 8_000)));

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok2 = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx2.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok2 = Some(ok);
                }
            }
            if session2.is_closed() && done_ok2.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session2.is_closed());
        assert_eq!(done_ok2, Some(true));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(player.tap_snapshot().nonzero_frames, 0);
        assert!(
            !session2
                .tool_responses()
                .iter()
                .any(|(_, _, out)| out["status"] == "deferred_until_reply_spoken")
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("tok-1612-keep")
        );

        // Fresh false-wake session with NO prior conversation token must clear the dirty
        // `not_addressed`-only token so the next real wake opens cleanly without wedging.
        controller.runtime().ctx.clear_resume_token();
        let (core_tx3, core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session3.clone());
        let _handle3 = controller
            .start_live_voice_turn(player.clone(), core_tx3, ui_tx3, None)
            .unwrap();
        session3.push(VoiceEvent::SessionReady);
        session3.push(VoiceEvent::ResumeToken("tok-fresh-false-wake".into()));
        session3.push(VoiceEvent::ToolCall {
            call_id: "c-end-fresh".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        let deadline3 = Instant::now() + Duration::from_secs(2);
        let mut done_ok3 = None;
        while Instant::now() < deadline3 {
            while let Ok(evt) = core_rx3.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok3 = Some(ok);
                }
            }
            if session3.is_closed() && done_ok3.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session3.is_closed());
        assert_eq!(done_ok3, Some(true));
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token(),
            None,
            "Fresh not_addressed-only session with no prior conversation must not persist a dirty ResumeToken"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn compound_clock_now_and_not_addressed_defers_speaks_answer_and_preserves_resume() {
        let dir = TestDir::new("compound-clock-not-addressed");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);
        player.clear_tap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("tok-clock-keep".into()));
        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        session.push(VoiceEvent::ToolCall {
            call_id: "c-end".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 2, "expected clock_now + deferred conversation_end: {responses:?}");
        assert!(
            responses.iter().any(|(_, name, _)| name == "clock_now"),
            "missing clock_now response: {responses:?}"
        );
        assert!(
            responses.iter().any(|(_, name, out)| {
                name == "conversation_end"
                    && out["status"] == "deferred_until_reply_spoken"
                    && out["speak_answer_now"] == true
            }),
            "expected deferred_until_reply_spoken after clock_now succeeded: {responses:?}"
        );
        assert!(!session.is_closed(), "turn must stay open until spoken clock answer drains");

        session.push(VoiceEvent::OutputTranscript("It is four twelve.".into()));
        session.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(200, 8_000)));
        session.push(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut done_ok = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok = Some(ok);
                }
            }
            if session.is_closed() && done_ok.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.is_closed(), "mic must close cleanly after clock reply drains");
        assert_eq!(done_ok, Some(true));
        let tap = player.tap_snapshot();
        assert!(
            tap.nonzero_frames > 1_000,
            "spoken clock answer must reach AudioTap; got {} nonzero frames",
            tap.nonzero_frames
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("tok-clock-keep"),
            "ResumeToken must be preserved after deferred close"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn deferred_conversation_end_after_spoken_reply_suppresses_duplicate_tts() {
        let dir = TestDir::new("deferred-end-after-reply");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);
        player.clear_tap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("tok-dup-guard".into()));
        session.push(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_responses().len(), 1, "clock_now should settle first");

        // Model speaks the complete post-tool reply before emitting `conversation_end(done)`.
        session.push(VoiceEvent::OutputTranscript("It is four twelve.".into()));
        session.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(200, 8_000)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && player.tap_snapshot().nonzero_frames <= 1_000 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            player.tap_snapshot().nonzero_frames > 1_000,
            "initial post-tool spoken reply must flush before conversation_end arrives"
        );

        session.push(VoiceEvent::ToolCall {
            call_id: "c-end".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "done" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses();
        assert!(
            responses.iter().any(|(id, name, out)| {
                id == "c-end"
                    && name == "conversation_end"
                    && out["status"] == "deferred_until_reply_spoken"
                    && out["conversation_ended"] == false
                    && out["speak_answer_now"] == false
            }),
            "deferred conversation_end after an already-spoken reply must set speak_answer_now=false: {responses:?}"
        );

        // Even if the model ignores speak_answer_now=false and replays the caption/audio,
        // the post-tool guard must drop the duplicate cleanly before TurnComplete closes the turn.
        session.push(VoiceEvent::OutputTranscript("It is four twelve.".into()));
        session.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(200, 8_000)));
        session.push(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut done_ok = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok = Some(ok);
                }
            }
            if session.is_closed() && done_ok.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.is_closed(), "mic must close cleanly after TurnComplete");
        assert_eq!(done_ok, Some(true));

        use crate::core::DialogueUpdate;
        let mut answers = Vec::new();
        while let Ok(cmd) = ui_rx.try_recv() {
            match cmd {
                UiCommand::Dialogue {
                    update: DialogueUpdate::Answer(text),
                    ..
                }
                | UiCommand::Dialogue {
                    update: DialogueUpdate::Complete { answer: text, .. },
                    ..
                } => answers.push(text),
                _ => {}
            }
        }
        assert!(
            !answers.is_empty() && answers.iter().all(|text| text.matches("four twelve").count() <= 1),
            "duplicate post-conversation_end caption must be suppressed: {answers:?}"
        );
        let traces = controller.runtime().ctx.traces.recent(5);
        assert!(
            traces.iter().any(|t| t.duplicate_leadin_suppressed),
            "TurnTrace must record duplicate_leadin_suppressed=true: {traces:?}"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("tok-dup-guard"),
            "ResumeToken must be preserved after deferred close"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn inactive_canvas_misfire_without_conversation_end_closes_silently_without_audio() {
        let dir = TestDir::new("inactive-canvas-misfire");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config_with_override(&cfg, None).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);
        player.clear_tap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("tok-canvas-misfire");
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("tok-canvas-misfire-dirty".into()));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-canvas-alone".into(),
            name: "screen_act".into(),
            arguments: json!({ "id": "next_round" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        session.push(VoiceEvent::OutputTranscript("No speech".into()));
        session.push(VoiceEvent::AudioPcm24k(synth_24k_pcm_bytes(200, 8_000)));
        session.push(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx.try_recv() {
                if let CoreEvent::QuackVoiceDone { ok, .. } = evt {
                    done_ok = Some(ok);
                }
            }
            if session.is_closed() && done_ok.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.is_closed(), "standalone inactive-canvas misfire must close silently");
        assert_eq!(done_ok, Some(true));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(player.tap_snapshot().nonzero_frames, 0);
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("tok-canvas-misfire")
        );
        assert!(
            !ui_rx.try_iter().any(|cmd| matches!(
                cmd,
                UiCommand::Dialogue {
                    update: crate::core::DialogueUpdate::Complete { .. },
                    ..
                }
            ))
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn stop_emits_one_response_then_closes_silently() {
        let dir = TestDir::new("media-stop-voice-done");
        let cfg = test_config(&dir.0);
        let runtime = QuackRuntimeConfig::new(dir.0.clone());
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();
        let initial_turn_id = handle.turn_id();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::ResumeToken("warm-stop".into()));
        session.push(VoiceEvent::InputTranscriptComplete(Some("Stop".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-media-stop".into(),
            name: "media.stop".into(),
            arguments: json!({}),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].0, "c-media-stop");
        assert_eq!(responses[0].2["stopped"], true);
        // Leave the transport open. The silent acknowledgement timer owns closure.

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut emitted = None;
        while Instant::now() < deadline {
            while let Ok(evt) = core_rx.try_recv() {
                assert!(!matches!(evt, CoreEvent::QuackVoiceSpeaking | CoreEvent::QuackVoiceChimeAck | CoreEvent::QuackVoiceResumeListening));
                if let CoreEvent::QuackVoiceDone { turn_id, ok } = evt {
                    emitted = Some((turn_id, ok));
                }
            }
            if emitted.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            emitted,
            Some((initial_turn_id, true)),
            "FamilyVoice stop must settle its originating turn"
        );
        assert!(session.is_closed());
        assert_eq!(session.tool_responses().len(), 1);
        assert_eq!(controller.runtime().ctx.sessions.resume_token().as_deref(), Some("warm-stop"));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn stop_preserves_unrelated_in_flight_home_control_and_settles_both_receipts() {
        let dir = TestDir::new("media-stop-preserves-home");
        let cfg = test_config(&dir.0);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut runtime = QuackRuntimeConfig::new(dir.0.clone());
        runtime.home_adapter = Some(Arc::new(GatedHomeAction {
            home: quack_agent::state::MockHomeAdapter::sample_household(),
            started: started_tx,
            proceed: Mutex::new(release_rx),
        }));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let player = audio.player();
        player.set_silent_tap(true, 48_000 * 4);

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        session.push(VoiceEvent::SessionReady);
        session.push(VoiceEvent::InputTranscriptComplete(Some("Stop the music and turn off the kitchen light".into())));
        session.push(VoiceEvent::ToolCall {
            call_id: "c-home".into(), name: "home_control".into(),
            arguments: json!({ "action":"set", "entity_id":"light.kitchen", "command":"off" }),
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        session.push(VoiceEvent::ToolCall {
            call_id: "c-media-stop".into(),
            name: "media.stop".into(),
            arguments: json!({}),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_responses()[0].0, "c-media-stop");
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses();
        assert_eq!(responses.len(), 2, "unrelated home_control must NOT be dropped by media.stop");
        assert!(responses.iter().any(|(id, _, _)| id == "c-media-stop"));
        assert!(responses.iter().any(|(id, _, p)| id == "c-home" && p["ok"] != json!(false)));
    }

    #[test]
    fn live_voice_usage_metadata_records_on_turn_trace_and_usage_ledger() {
        let dir = TestDir::new("live-voice-usage-metadata");
        let cfg = test_config(&dir.0);
        let rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let runtime = controller.runtime();
        runtime.ctx.api_usage.set_budget(Some(10.0), Some(1)).unwrap();
        let session = RecordingMockVoiceSession::new();
        // Feed real Gemini Live wire JSON directly through `parse_frame()` so the test proves
        // `UsageMetadata` is emitted BEFORE `TurnComplete` rather than hand-ordered.
        session.push_raw_frame(r#"{"setupComplete":{}}"#);
        session.push_raw_frame(
            r#"{"serverContent":{"inputTranscription":{"text":"What time is it?","finished":true}}}"#,
        );
        session.push_raw_frame(
            r#"{
                "serverContent": {
                    "outputTranscription": { "text": "It is 9:41 AM." },
                    "turnComplete": true
                },
                "usageMetadata": {
                    "promptTokenCount": 1200,
                    "responseTokenCount": 450,
                    "cachedContentTokenCount": 200,
                    "promptTokensDetails": [
                        { "modality": "TEXT", "tokenCount": 700 },
                        { "modality": "AUDIO", "tokenCount": 500 }
                    ],
                    "responseTokensDetails": [
                        { "modality": "AUDIO", "tokenCount": 400 },
                        { "modality": "TEXT", "tokenCount": 50 }
                    ]
                }
            }"#,
        );

        let outcome = controller
            .run_direct_voice_turn(&session, "What time is it?", None)
            .expect("direct voice turn should succeed");
        assert!(!outcome.interrupted);

        let traces = runtime.ctx.traces.recent(4);
        let trace = traces.last().expect("recorded TurnTrace");
        assert_eq!(trace.input_tokens, Some(1_200));
        assert_eq!(trace.output_tokens, Some(450));
        assert_eq!(trace.cached_tokens, Some(200));
        assert_eq!(trace.audio_input_tokens, Some(500));
        assert_eq!(trace.audio_output_tokens, Some(400));
        assert!(trace.estimated_cost_usd.unwrap_or(0.0) > 0.0);

        let summary = runtime.ctx.api_usage.summary();
        assert!(summary.estimated);
        assert_eq!(summary.month.turns, 1);
        assert_eq!(summary.month.input_tokens, 1_200);
        assert_eq!(summary.month.output_tokens, 450);
        assert_eq!(summary.monthly_budget_usd, Some(10.0));
        assert!(summary.format_on_device_line("en").contains("/ $10"));
    }

    #[test]
    fn live_voice_usage_absorbs_cumulative_streaming_updates_and_sums_tool_steps() {
        let dir = TestDir::new("live-voice-usage-cumulative-and-tool-steps");
        let cfg = test_config(&dir.0);
        let rt_cfg = QuackRuntimeConfig::new(dir.0.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let runtime = controller.runtime();

        // (a) 3 cumulative streaming `usageMetadata` updates in one generation must produce
        // exact final totals (1000 input / 200 output), NOT 3x prompt (3000) or triangular (370).
        let single_step = RecordingMockVoiceSession::new();
        single_step.push_raw_frame(r#"{"setupComplete":{}}"#);
        single_step.push_raw_frame(
            r#"{
                "serverContent": { "outputTranscription": { "text": "Hello " } },
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 50,
                    "cachedContentTokenCount": 100,
                    "promptTokensDetails": [
                        { "modality": "TEXT", "tokenCount": 600 },
                        { "modality": "AUDIO", "tokenCount": 400 }
                    ],
                    "responseTokensDetails": [
                        { "modality": "AUDIO", "tokenCount": 50 }
                    ]
                }
            }"#,
        );
        single_step.push_raw_frame(
            r#"{
                "serverContent": { "outputTranscription": { "text": "there, " } },
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 120,
                    "cachedContentTokenCount": 100,
                    "promptTokensDetails": [
                        { "modality": "TEXT", "tokenCount": 600 },
                        { "modality": "AUDIO", "tokenCount": 400 }
                    ],
                    "responseTokensDetails": [
                        { "modality": "AUDIO", "tokenCount": 120 }
                    ]
                }
            }"#,
        );
        single_step.push_raw_frame(
            r#"{
                "serverContent": {
                    "outputTranscription": { "text": "friend!" },
                    "turnComplete": true
                },
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 200,
                    "cachedContentTokenCount": 100,
                    "promptTokensDetails": [
                        { "modality": "TEXT", "tokenCount": 600 },
                        { "modality": "AUDIO", "tokenCount": 400 }
                    ],
                    "responseTokensDetails": [
                        { "modality": "AUDIO", "tokenCount": 180 },
                        { "modality": "TEXT", "tokenCount": 20 }
                    ]
                }
            }"#,
        );

        let outcome_a = controller
            .run_direct_voice_turn(&single_step, "Say hi", None)
            .expect("single-step streaming turn should succeed");
        assert!(!outcome_a.interrupted);
        let trace_a = runtime
            .ctx
            .traces
            .recent(1)
            .into_iter()
            .next()
            .expect("trace_a");
        assert_eq!(trace_a.input_tokens, Some(1_000));
        assert_eq!(trace_a.output_tokens, Some(200));
        assert_eq!(trace_a.cached_tokens, Some(100));
        assert_eq!(trace_a.audio_input_tokens, Some(400));
        assert_eq!(trace_a.audio_output_tokens, Some(180));

        // (b) 2-step tool-call + post-tool-response turn must absorb cumulative updates within
        // each step and sum both distinct forward passes cleanly (1000+1300=2300, 80+150=230).
        let two_step = RecordingMockVoiceSession::new();
        two_step.push_raw_frame(r#"{"setupComplete":{}}"#);
        two_step.push_raw_frame(
            r#"{
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 40
                }
            }"#,
        );
        two_step.push_raw_frame(
            r#"{
                "toolCall": {
                    "functionCalls": [
                        {
                            "id": "tc-usage-1",
                            "name": "canvas_show",
                            "args": { "pack_id": "builtin-guess-sound" }
                        }
                    ]
                },
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 80
                }
            }"#,
        );
        two_step.push_raw_frame(
            r#"{
                "serverContent": { "outputTranscription": { "text": "Opening " } },
                "usageMetadata": {
                    "promptTokenCount": 1300,
                    "responseTokenCount": 60
                }
            }"#,
        );
        two_step.push_raw_frame(
            r#"{
                "serverContent": {
                    "outputTranscription": { "text": "Guess the Sound!" },
                    "turnComplete": true
                },
                "usageMetadata": {
                    "promptTokenCount": 1300,
                    "responseTokenCount": 150
                }
            }"#,
        );

        let outcome_b = controller
            .run_direct_voice_turn(&two_step, "Play guess the sound", None)
            .expect("two-step tool turn should succeed");
        assert!(!outcome_b.interrupted);
        assert_eq!(outcome_b.tool_calls.len(), 1);
        assert!(outcome_b.tool_calls[0].ok);
        assert_eq!(two_step.tool_responses().len(), 1);

        let trace_b = runtime
            .ctx
            .traces
            .recent(1)
            .into_iter()
            .next()
            .expect("trace_b");
        assert_eq!(trace_b.input_tokens, Some(2_300));
        assert_eq!(trace_b.output_tokens, Some(230));

        let summary = runtime.ctx.api_usage.summary();
        assert_eq!(summary.month.turns, 2);
        assert_eq!(summary.month.input_tokens, 3_300);
        assert_eq!(summary.month.output_tokens, 430);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn live_voice_session_usage_handles_cumulative_tool_step_and_barge_in_via_parse_frame() {
        let dir = TestDir::new("live-voice-session-usage-parse-frame");
        let cfg = test_config(&dir.0);
        let controller = QuackApplianceController::from_config(&cfg).unwrap();
        let runtime = controller.runtime();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(RecordingMockVoiceSession::new());
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        // Turn 1: cumulative step 1 + tool call (`clock_now`), then cumulative step 2 + turnComplete.
        session.push_raw_frame(r#"{"setupComplete":{}}"#);
        session.push_raw_frame(
            r#"{"serverContent":{"inputTranscription":{"text":"What time is it?","finished":true}}}"#,
        );
        session.push_raw_frame(
            r#"{"usageMetadata":{"promptTokenCount":1000,"responseTokenCount":30}}"#,
        );
        session.push_raw_frame(
            r#"{
                "toolCall": {
                    "functionCalls": [
                        { "id": "live-clock-1", "name": "clock_now", "args": {} }
                    ]
                },
                "usageMetadata": {
                    "promptTokenCount": 1000,
                    "responseTokenCount": 60
                }
            }"#,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_responses().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_responses().len(), 1);

        session.push_raw_frame(
            r#"{
                "serverContent": { "outputTranscription": { "text": "It is " } },
                "usageMetadata": { "promptTokenCount": 1300, "responseTokenCount": 50 }
            }"#,
        );
        // Simulate 7 dropped PCM frames during Turn 1; Turn 2 must record delta 0 (not cumulative 7).
        handle
            .dropped_pcm_frames
            .fetch_add(7, std::sync::atomic::Ordering::Relaxed);
        session.push_raw_frame(
            r#"{
                "serverContent": {
                    "outputTranscription": { "text": "9:41 AM." },
                    "turnComplete": true
                },
                "usageMetadata": { "promptTokenCount": 1300, "responseTokenCount": 140 }
            }"#,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while runtime.ctx.traces.recent(4).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let traces_after_t1 = runtime.ctx.traces.recent(4);
        assert_eq!(traces_after_t1.len(), 1);
        assert_eq!(traces_after_t1[0].input_tokens, Some(2_300));
        assert_eq!(traces_after_t1[0].output_tokens, Some(200));
        assert_eq!(traces_after_t1[0].dropped_pcm_frames, 7);

        // Turn 2: interrupted turn with same-frame `usageMetadata` + `interrupted: true`.
        session.push_raw_frame(
            r#"{"serverContent":{"outputTranscription":{"text":"Starting a long story"}}}"#,
        );
        session.push_raw_frame(
            r#"{
                "serverContent": { "interrupted": true },
                "usageMetadata": { "promptTokenCount": 500, "responseTokenCount": 90 }
            }"#,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while runtime.ctx.traces.recent(4).len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let traces_after_t2 = runtime.ctx.traces.recent(4);
        assert_eq!(traces_after_t2.len(), 2);
        // `TraceStore::recent()` returns newest-first: `[Turn 2, Turn 1]`.
        assert_eq!(traces_after_t2[0].status, "interrupted");
        assert_eq!(traces_after_t2[0].input_tokens, Some(500));
        assert_eq!(traces_after_t2[0].output_tokens, Some(90));
        assert_eq!(
            traces_after_t2[0].dropped_pcm_frames, 0,
            "Turn 2 must record per-turn delta (0), not Turn 1's cumulative 7"
        );
        assert_eq!(traces_after_t2[1].status, "ok");
        assert_eq!(traces_after_t2[1].input_tokens, Some(2_300));
        assert_eq!(traces_after_t2[1].output_tokens, Some(200));
        assert_eq!(traces_after_t2[1].dropped_pcm_frames, 7);

        let summary = runtime.ctx.api_usage.summary();
        assert_eq!(summary.month.turns, 2);
        assert_eq!(summary.month.input_tokens, 2_800);
        assert_eq!(summary.month.output_tokens, 290);

        handle.cancel(&controller);
    }
}

#[cfg(test)]
mod startup_welcome_tests {
    use super::*;

    #[test]
    fn startup_chime_decodes_and_builds_normalized_60hz_rms_envelope() {
        let (clip, rms_bins) =
            decode_startup_chime().expect("embedded startup chime WAV must decode");
        let duration_secs = clip.samples.len() as f32 / audio::OUTPUT_RATE as f32;
        assert!(
            (1.0..=2.5).contains(&duration_secs),
            "unexpected chime duration: {duration_secs:.3} s"
        );
        assert!(
            rms_bins.len() >= 60,
            "expected >= 60 RMS bins at 60 Hz, got {}",
            rms_bins.len()
        );
        let peak = rms_bins.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            peak > 0.7 && peak <= 1.0,
            "expected normalized RMS peak in (0.7, 1.0], got {peak:.3}"
        );
        let tail = *rms_bins.last().expect("non-empty RMS bins");
        assert!(
            tail < 0.35,
            "expected chime tail to decay below 0.35, got {tail:.3}"
        );
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn startup_welcome_honors_allow_flag_sleep_focus_and_tap_dismiss() {
        use crate::ui::renderer::{Kind, prepare_fb};

        let base = std::env::temp_dir().join(format!(
            "quack-startup-welcome-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        config.audio.backend = "null".into();

        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let phase = crate::core::Phase::Home;
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx);
        driver.wire_callbacks(screen);
        driver.sync_now(screen);

        // 1. Disallowed animation returns false and leaves state empty.
        assert!(!driver.begin_startup_welcome(screen, false));
        assert!(driver.startup_welcome.is_none());

        // 2. Allowed with FocusMode::Off starts welcome and plays chime (unless QUACK_SILENT_STARTUP is set).
        let focus_off = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "off" }),
        );
        assert!(focus_off.ok, "{}", focus_off.output);
        let vol_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "volume": 60 }),
        );
        assert!(vol_res.ok, "{}", vol_res.output);
        assert!(driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_some());
        if !startup_audio_silenced() {
            assert!(
                driver
                    .startup_welcome
                    .as_ref()
                    .and_then(|s| s.source)
                    .is_some(),
                "FocusMode::Off with volume > 0 must start chime playback"
            );
        }

        driver.poll(screen, phase);
        assert!(driver.startup_welcome.is_some());

        // Simulating tap-dismiss clears startup_welcome on next poll.
        driver.startup_dismissed.store(true, Ordering::Release);
        driver.poll(screen, phase);
        assert!(driver.startup_welcome.is_none());

        // 3. FocusMode::Sleep suppresses startup welcome entirely.
        let sleep_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "sleep" }),
        );
        assert!(sleep_res.ok, "{}", sleep_res.output);
        assert!(!driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_none());

        // 4. FocusMode::DoNotDisturb runs visual welcome silently (source is None).
        let dnd_res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": "dnd" }),
        );
        assert!(dnd_res.ok, "{}", dnd_res.output);
        assert!(driver.begin_startup_welcome(screen, true));
        assert!(driver.startup_welcome.is_some());
        assert!(
            driver
                .startup_welcome
                .as_ref()
                .and_then(|s| s.source)
                .is_none(),
            "FocusMode::DoNotDisturb must keep startup chime silent"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn touch_slider_patches_coalesce_and_fence_before_restore() {
        let base = std::env::temp_dir().join(format!(
            "quack-touch-slider-coalesce-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        config.audio.backend = "null".into();
        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();

        let rev_before = controller.runtime.ctx.settings.get().revision;
        for vol in 10u8..=70 {
            controller.invoke_touch("settings.patch", json!({ "volume": vol }));
        }
        controller.invoke_touch("settings.patch", json!({ "brightness": 84 }));
        controller.flush_touch_queue();

        let after_drag = controller.runtime.ctx.settings.get();
        assert_eq!(after_drag.volume, 70);
        assert_eq!(after_drag.brightness, 84);
        assert!(
            after_drag.revision - rev_before < 61,
            "expected consecutive volume drags to coalesce (rev delta = {})",
            after_drag.revision - rev_before
        );

        // Restoring after flush_touch_queue must never be overwritten by stale drag entries.
        let restore = controller.invoke_sync(
            CallerPrincipal::MaintainerCli,
            "settings.patch",
            json!({ "volume": 55 }),
        );
        assert!(restore.ok, "{}", restore.output);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(controller.runtime.ctx.settings.get().volume, 55);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod wave2_bridge_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn crafted_png_header(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffffu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
            !crc
        }
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        out
    }

    #[test]
    fn ui_dirty_wake_coalesces_until_drained() {
        let base = std::env::temp_dir().join(format!(
            "quack-ui-dirty-wake-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        let runtime = QuackRuntimeConfig::new(base.clone());
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();

        assert!(controller.take_ui_dirty());
        assert!(!controller.take_ui_dirty());

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        controller.set_ui_wake_callback(Box::new(move || {
            wakes_cb.fetch_add(1, Ordering::AcqRel);
        }));
        assert_eq!(wakes.load(Ordering::Acquire), 0);

        for _ in 0..10 {
            controller.mark_ui_dirty();
        }
        assert_eq!(
            wakes.load(Ordering::Acquire),
            1,
            "rapid mark_ui_dirty calls must coalesce into a single wake until drained"
        );

        assert!(controller.take_ui_dirty());
        assert!(!controller.take_ui_dirty());

        controller.mark_ui_dirty();
        controller.mark_ui_dirty();
        assert_eq!(
            wakes.load(Ordering::Acquire),
            2,
            "take_ui_dirty must re-arm the wake coalescer"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn decode_pack_image_reads_once_and_enforces_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "quack-decode-pack-image-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Valid image larger than target bounds is downscaled cleanly.
        let valid_path = dir.join("valid.png");
        image::RgbaImage::from_pixel(600, 400, image::Rgba([20, 40, 80, 255]))
            .save(&valid_path)
            .unwrap();
        let decoded = decode_pack_image(&valid_path, (300, 188)).expect("valid image decodes");
        assert!(decoded.width <= 300 && decoded.height <= 188);
        assert_eq!(
            decoded.pixels.len(),
            decoded.width as usize * decoded.height as usize * 4
        );

        // 2. Single-dimension decompression bomb (> 12,000 px) is rejected before pixel decode.
        let wide_path = dir.join("too-wide.png");
        std::fs::write(&wide_path, crafted_png_header(MAX_DECODE_IMAGE_DIM + 1, 100)).unwrap();
        assert!(decode_pack_image(&wide_path, (300, 188)).is_none());

        // 3. Total pixel decompression bomb (> 64 MP) is rejected before pixel decode.
        let mp_path = dir.join("too-many-pixels.png");
        std::fs::write(&mp_path, crafted_png_header(9_000, 9_000)).unwrap();
        assert!(decode_pack_image(&mp_path, (300, 188)).is_none());

        // 4. File exceeding the 32 MiB byte cap is rejected without reading unbounded bytes.
        let huge_path = dir.join("too-large.png");
        {
            let file = std::fs::File::create(&huge_path).unwrap();
            file.set_len(MAX_PACK_IMAGE_FILE_BYTES + 1).unwrap();
        }
        assert!(decode_pack_image(&huge_path, (300, 188)).is_none());

        // 5. Missing file returns None.
        assert!(decode_pack_image(&dir.join("missing.png"), (300, 188)).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_chime_cache_reuses_shared_clip_and_envelope() {
        let (clip_a, rms_a) = decode_startup_chime().expect("first decode succeeds");
        let (clip_b, rms_b) = decode_startup_chime().expect("cached decode succeeds");
        assert!(Arc::ptr_eq(&clip_a, &clip_b));
        assert!(Arc::ptr_eq(&rms_a, &rms_b));
    }

    #[test]
    fn home_cards_preserve_active_media_across_sync_ticks() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use crate::ui::{MusicView, Screen};
        use slint::Model;

        let dir = std::env::temp_dir().join(format!(
            "quack-home-media-cards-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let controller = QuackApplianceController::from_config(&cfg).unwrap();
        let prepared = prepare_fb(Kind::Headless, std::path::Path::new(""), 0).unwrap();
        let screen = prepared.screen;

        Screen::set_page(&screen, "home");
        Screen::set_music(
            &screen,
            Some(&MusicView {
                title: "Golden Hour".into(),
                artist: "Quack Quartet".into(),
                album: "Midnight".into(),
                source: "AirPlay · iPhone".into(),
            }),
        );
        Screen::set_music_cover(&screen, None, true);
        Screen::set_youtube_receiver_active(&screen, true);
        Screen::set_mirror(&screen, true, "QA iPhone", 1280, 720);

        controller.project_runtime_to_screen(&screen, None, true);
        let kinds: Vec<String> = screen
            .get_cards()
            .iter()
            .map(|c| c.kind.to_string())
            .collect();
        assert_eq!(kinds, vec!["mirror", "youtube"]);

        Screen::set_mirror(&screen, false, "", 0, 0);
        controller.project_runtime_to_screen(&screen, None, true);
        let cards_before = screen.get_cards();
        let cards: Vec<(String, String, bool)> = cards_before
            .iter()
            .map(|c| (c.kind.to_string(), c.title.to_string(), c.paused))
            .collect();
        assert_eq!(
            cards,
            vec![
                ("youtube".to_string(), "YouTube on TV".to_string(), false),
                ("music".to_string(), "Golden Hour".to_string(), true),
            ]
        );
        // Unchanged sync tick must keep the existing ModelRc so Slint does not recreate
        // Home card TouchAreas mid-tap (ModelRc::eq compares underlying Rc pointers).
        controller.project_runtime_to_screen(&screen, None, true);
        let cards_after = screen.get_cards();
        assert_eq!(cards_before, cards_after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sound_presentation_state_prevents_a_b_a_stale_image_overwrite_and_resets_phase() {
        use crate::quack_bridge::media::{SoundPlaybackPhase, SoundPresentationState};
        use crate::ui::renderer::{Kind, prepare_fb};

        let dir = std::env::temp_dir().join(format!(
            "quack-sound-pres-state-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packs/alpha")).unwrap();
        std::fs::create_dir_all(dir.join("packs/beta")).unwrap();
        let img_a_path = dir.join("packs/alpha/visual.png");
        let img_b_path = dir.join("packs/beta/visual.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 221, 55, 255]))
            .save(&img_a_path)
            .unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([40, 120, 220, 255]))
            .save(&img_b_path)
            .unwrap();
        let wav_a = dir.join("packs/alpha/alpha-take-1.wav");
        let wav_b = dir.join("packs/beta/beta-take-1.wav");
        audio::wav::write_mono(&wav_a, 24_000, &vec![0; 4_800]).unwrap();
        audio::wav::write_mono(&wav_b, 24_000, &vec![0; 4_800]).unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let controller = QuackApplianceController::from_config(&cfg).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // 1. A -> B -> A while B decode is stale / mismatched ID must never overwrite A's image.
        let path_a = img_a_path.display().to_string();
        let path_b = img_b_path.display().to_string();
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "alpha" })).ok);
        let deadline = Instant::now() + Duration::from_secs(5);
        while driver.sound.image.is_none() && Instant::now() < deadline {
            driver.poll(&prepared.screen, crate::core::Phase::Home);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(driver.sound.image_ref().map(|(p, _)| p), Some(path_a.as_str()));

        // Switch to B, then back to A before completing B's decode channel.
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "beta" })).ok);
        driver.prepare_sound();
        assert!(driver.sound.image_rx.is_some());
        let id_b = driver.sound.presentation_id.unwrap();

        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "alpha" })).ok);
        driver.prepare_sound();
        assert!(
            driver.sound.image_rx.is_none(),
            "returning to A with decoded image must cancel B's in-flight decode"
        );

        // Even if a stale image result for id_b resolves later on image_rx, it must be rejected.
        let id_a2 = driver.sound.presentation_id.unwrap();
        let (stale_tx, stale_rx) = tokio::sync::oneshot::channel();
        driver.sound.image_rx = Some((id_b, path_b.clone(), stale_rx));
        let _ = stale_tx.send(Some(DecodedRgba {
            width: 4,
            height: 4,
            pixels: vec![0xff; 64],
        }));
        driver.sound.poll_pending_assets();
        assert_eq!(driver.sound.presentation_id, Some(id_a2));
        assert_eq!(
            driver.sound.image_ref().map(|(p, _)| p),
            Some(path_a.as_str()),
            "stale B decode with old presentation_id must never overwrite A's artwork"
        );

        // A naturally finished mixer source keeps the current presentation visible.
        driver.sound.phase = SoundPlaybackPhase::Playing {
            source: audio::SourceId(u64::MAX),
            in_voice: false,
        };
        driver.poll_sound(&prepared.screen, crate::core::Phase::Home, Instant::now());
        let held = controller.runtime.ctx.sounds.active().unwrap();
        assert!(matches!(driver.sound.phase, SoundPlaybackPhase::Settled));
        assert_eq!(held.presentation_id, id_a2);
        assert!(held.playing && held.audio_stopped);

        // 2. clear() resets phase back to Idle cleanly.
        let _ = SoundPresentationState::clear(&mut driver.sound, &driver.player);
        assert!(matches!(driver.sound.phase, SoundPlaybackPhase::Idle));
        assert!(driver.sound.image.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_owner_media_arbitration_and_youtube_music_projection() {
        use crate::core::UiEvent;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{ClockConfidence, MusicProviderKind, MusicTransportAction};
        use quack_agent::youtube::YouTubeStatus;

        let dir = std::env::temp_dir().join(format!(
            "quack-media-arb-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packs/rain")).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 40, 80, 255]))
            .save(dir.join("packs/rain/visual.png"))
            .unwrap();
        audio::wav::write_mono(&dir.join("packs/rain/rain-take-1.wav"), 24_000, &vec![0; 4_800])
            .unwrap();

        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let controller = QuackApplianceController::from_config(&cfg).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // 1. AirPlay audio starting stops Sound Pack, YouTube, and local Music.
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "rain" })).ok);
        controller.runtime.ctx.youtube.open(Some("lo-fi"));
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Around the World",
            "Daft Punk",
            None,
            None,
            true,
            0,
            Some(200_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(prepared.screen.get_music_playing());

        controller.runtime.ctx.ambient.start("rain", None, false, 0).unwrap();
        let mut airplay = crate::airplay::NowPlaying::default();
        airplay.source = "Phone".into();
        airplay.title = "AirPlay Track".into();
        airplay.set_playing(true);
        controller.set_airplay_music(Some(airplay));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!controller.runtime.ctx.ambient.state().active);
        assert_eq!(prepared.screen.get_music_title().as_str(), "AirPlay Track");
        assert!(controller.runtime.ctx.sounds.active().is_none());
        assert_eq!(controller.runtime.ctx.youtube.playback_state().status, YouTubeStatus::Idle);

        // 2. Entering AirPlay Mirror prevents Spotify/Plugin fallback and emits QuackMediaPlaying(true).
        let _ = core_rx.try_iter().count();
        Screen::set_mirror(&prepared.screen, true, "Phone", 1280, 720);
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Should Not Show Under Mirror",
            "Artist",
            None,
            None,
            true,
            0,
            Some(120_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(
            !Screen::get_music_active(&prepared.screen),
            "mirror_active must suppress music card/projection without falling through"
        );
        assert!(
            core_rx
                .try_iter()
                .any(|e| matches!(e, CoreEvent::QuackMediaPlaying(true))),
            "mirror_active must set QuackMediaPlaying(true)"
        );
        controller.set_airplay_music(None);
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({})).ok);
        driver.project_music(&prepared.screen);
        assert!(core_rx.try_iter().any(|e| matches!(e, CoreEvent::Ui(UiEvent::MirrorStop))));
        driver.project_music(&prepared.screen);
        assert!(!core_rx.try_iter().any(|e| matches!(e, CoreEvent::Ui(UiEvent::MirrorStop))));
        Screen::set_mirror(&prepared.screen, false, "", 0, 0);
        driver.poll(&prepared.screen, crate::core::Phase::Home);

        // 3. YouTubeMusic and AppleMusic project cleanly into Now Playing UI.
        controller.runtime.ctx.music.ingest_receiver_state(
            "ytmusic",
            MusicProviderKind::YouTubeMusic,
            "YouTube Music",
            "YT Song",
            "YT Artist",
            None,
            None,
            true,
            0,
            Some(180_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(prepared.screen.get_music_playing());
        assert_eq!(prepared.screen.get_music_title().as_str(), "YT Song");
        assert_eq!(
            prepared.screen.get_music_control_target().as_str(),
            "provider:ytmusic"
        );

        controller.runtime.ctx.music.ingest_receiver_state(
            "apple_plugin",
            MusicProviderKind::AppleMusic,
            "Apple Music",
            "Apple Song",
            "Apple Artist",
            None,
            None,
            true,
            0,
            Some(190_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(prepared.screen.get_music_playing());
        assert_eq!(prepared.screen.get_music_title().as_str(), "Apple Song");
        assert_eq!(
            prepared.screen.get_music_control_target().as_str(),
            "provider:apple_plugin"
        );

        // Linked Spotify Web API account exposes controllable provider target (enabling seek);
        // unlinked Spotify Connect receiver stays read-only (control_target == "").
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Linked Spotify Song",
            "Daft Punk",
            None,
            None,
            true,
            0,
            Some(210_000),
            0,
            ClockConfidence::Exact,
            Some("Alex"),
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(
            prepared.screen.get_music_control_target().as_str(),
            "provider:spotify"
        );

        // 4. Local Spotify Connect starting stops Sounds, YouTube, and sends AirPlay Stop.
        let mut ap2 = crate::airplay::NowPlaying::default();
        ap2.source = "Tablet".into();
        ap2.title = "AirPlay Active".into();
        ap2.set_playing(true);
        controller.set_airplay_music(Some(ap2));
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let _ = core_rx.try_iter().count();

        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "rain" })).ok);
        controller.runtime.ctx.youtube.open(Some("ambient"));
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Spotify Takeover",
            "Daft Punk",
            None,
            None,
            true,
            0,
            Some(200_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(prepared.screen.get_music_title().as_str(), "Spotify Takeover");
        assert!(controller.runtime.ctx.sounds.active().is_none());
        assert_eq!(controller.runtime.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
        assert!(core_rx.try_iter().any(|e| matches!(
            e,
            CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(seq)) if seq > 0
        )));

        // 5. Closing WPE webview reconciles stale YouTube Playing/Browsing state back to Idle.
        controller.runtime.ctx.youtube.open(Some("reconcile-test"));
        driver.last_youtube_launch_revision = controller.runtime.ctx.youtube.launch_revision();
        driver.last_youtube_webview_active = true;
        driver.project_youtube(&prepared.screen);
        assert_eq!(
            controller.runtime.ctx.youtube.playback_state().status,
            YouTubeStatus::Idle
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn youtube_stop_cancels_pending_touch_play_and_fence_drains() {
        use quack_agent::youtube::{YouTubeCatalogProvider, YouTubeVideo};

        struct PendingVideo(std::sync::mpsc::Sender<()>);
        #[async_trait::async_trait]
        impl YouTubeCatalogProvider for PendingVideo {
            async fn search(&self, _: &str, _: usize) -> Result<Vec<YouTubeVideo>, String> {
                Ok(Vec::new())
            }

            async fn get_video(&self, _: &str) -> Result<Option<YouTubeVideo>, String> {
                self.0.send(()).unwrap();
                std::future::pending().await
            }
        }

        let dir = std::env::temp_dir().join(format!("quack-yt-touch-cancel-{}", std::process::id()));
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let (started, waiting) = std::sync::mpsc::channel();
        let youtube = Arc::new(YouTubeService::new(Arc::new(PendingVideo(started)), None).unwrap());
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.join("runtime"));
        runtime.youtube_service = Some(Arc::clone(&youtube));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        youtube.set_viewer_ready(true);
        controller.invoke_touch("youtube.play", json!({"video_id": "qkDuckSng01"}));
        waiting.recv_timeout(Duration::from_secs(2)).expect("catalog lookup started");
        let previous_stop = youtube.stop_revision();
        controller.invoke_touch("youtube.control", json!({"action": "stop"}));
        let (fence, drained) = tokio::sync::oneshot::channel();
        controller.touch_tx.send(TouchCommand::Fence(fence)).ok().unwrap();
        controller.tokio_rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), drained).await.unwrap().unwrap();
        });
        assert!(youtube.stop_revision() > previous_stop);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);

        // Same blocked in-flight catalog lookup cancelled by synchronous `stop_media_offline()`:
        // combined with `flush_touch_queue()`'s strict timeout assertion in `#[cfg(test)]`,
        // removing offline watch notification deadlocks on `PendingVideo` and panics the test.
        controller.invoke_touch("youtube.play", json!({"video_id": "qkLullaby02"}));
        waiting.recv_timeout(Duration::from_secs(2)).expect("second catalog lookup started");
        let prev_stop_offline = youtube.stop_revision();
        controller.stop_media_offline();
        controller.flush_touch_queue();
        assert_eq!(youtube.stop_revision(), prev_stop_offline + 1);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_media_offline_blocks_in_flight_play_lookup_under_lock() {
        use quack_agent::youtube::{YouTubeCatalogProvider, YouTubeVideo};

        struct GatedVideo {
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: Arc<tokio::sync::Semaphore>,
        }
        #[async_trait::async_trait]
        impl YouTubeCatalogProvider for GatedVideo {
            async fn search(&self, _: &str, _: usize) -> Result<Vec<YouTubeVideo>, String> {
                Ok(Vec::new())
            }

            async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let permit = self.release.acquire().await.unwrap();
                permit.forget();
                Ok(Some(YouTubeVideo {
                    category: String::new(),
                    video_id: video_id.to_string(),
                    title: "Gated Duck".into(),
                    channel: "Quack".into(),
                    channel_id: None,
                    duration_secs: 60,
                    thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-yt-offline-underlock-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let youtube = Arc::new(
            YouTubeService::new(
                Arc::new(GatedVideo {
                    started: std::sync::Mutex::new(Some(started_tx)),
                    release: Arc::clone(&release),
                }),
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.join("runtime"));
        runtime.youtube_service = Some(Arc::clone(&youtube));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();

        let rev_before_stop = youtube.stop_revision();
        let yt_play = Arc::clone(&youtube);
        let in_flight = controller.tokio_rt.spawn(async move {
            yt_play
                .play_if_stop_unmodified(Some("qkDuckSng01"), None, rev_before_stop)
                .await
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("get_video started before stop_media_offline");
        controller.stop_media_offline();
        assert_eq!(youtube.stop_revision(), rev_before_stop + 1);
        release.add_permits(1);
        let commit_res = controller
            .tokio_rt
            .block_on(in_flight)
            .unwrap()
            .unwrap();
        assert!(
            commit_res.is_none(),
            "in-flight lookup started before stop_media_offline must be rejected under playback lock once it resolves after stop"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn youtube_thumbnail_updates_preserve_models_and_title_switch_clears_frame() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use slint::Model;

        let screen = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap().screen;
        let mut first = YouTubeVideoView { category: "Kids".into(), id: "qkDuckSng01".into(), ..Default::default() };
        Screen::set_youtube_browse(&screen, std::slice::from_ref(&first), "All");
        Screen::set_youtube_up_next(&screen, std::slice::from_ref(&first));
        let browse = screen.get_youtube_videos();
        let upcoming = screen.get_youtube_up_next();
        first.thumb = Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2));
        let rows = [first.clone(), YouTubeVideoView { id: "qkLullaby02".into(), ..Default::default() }];
        Screen::set_youtube_browse(&screen, &rows, "All");
        Screen::set_youtube_up_next(&screen, &rows);
        assert_eq!(browse, screen.get_youtube_videos());
        assert_eq!(upcoming, screen.get_youtube_up_next());
        assert_eq!(browse.row_count(), 2);
        let categories: Vec<_> = screen.get_youtube_video_categories().iter()
            .map(|c| (c.id.to_string(), c.label.to_string())).collect();
        assert_eq!(categories, [("qkDuckSng01".into(), "Kids".into()), ("qkLullaby02".into(), String::new())]);
        assert_eq!(upcoming.row_data(0).unwrap().thumb.size().width, 2);
        Screen::set_youtube_up_next(&screen, &rows[..1]);
        assert_eq!(upcoming.row_count(), 1);

        for (title, image, width) in [
            ("A", first.thumb.clone(), 2), ("A", Image::default(), 2), ("B", Image::default(), 0),
        ] {
            Screen::set_youtube_playback(&screen, true, image, title, "", "", "", 0.0, false);
            assert_eq!(screen.get_youtube_frame().size().width, width);
        }
    }

    #[test]
    fn youtube_dispatches_pause_and_seek_in_the_same_tick() {
        use crate::quack_bridge::media::NativeYouTubeControls;
        use quack_agent::youtube::YouTubeStatus;
        let mut controls = NativeYouTubeControls::default();
        controls.take_changes(YouTubeStatus::Playing, 0, 0);
        assert_eq!(controls.take_changes(YouTubeStatus::Paused, 2, 1), (Some(YouTubeStatus::Paused), true));
        assert_eq!(controls.take_changes(YouTubeStatus::Paused, 2, 1), (None, false));
        assert_eq!(controls.take_changes(YouTubeStatus::Paused, 3, 2), (None, true));
        assert_eq!(controls.take_changes(YouTubeStatus::Browsing, 5, 3), (Some(YouTubeStatus::Browsing), false));
    }

    #[test]
    fn youtube_viewer_clicked_opens_youtube_without_pausing_and_back_to_browse_preserves_results() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeStatus};

        let dir = std::env::temp_dir().join(format!(
            "quack-yt-callbacks-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let driver = QuackUiDriver::new(
            Arc::clone(&controller),
            audio::Player::headless(48_000),
            core_tx,
        );
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        driver.wire_callbacks(&prepared.screen);

        // Seed active playing YouTube + 12 browse results.
        let videos = FixtureYouTubeProvider::default_videos();
        let active = videos[1].clone();
        let up_next = videos[2..].to_vec();
        controller
            .runtime
            .ctx
            .youtube
            .seed_qa_state(videos, Some((active, 25)), up_next);

        // Simulate clicking Clock Now Playing / Control Tray YouTube viewer: must switch active_app
        // to "youtube" WITHOUT pausing active playback!
        let _ = controller.runtime.ctx.settings.set_active_app("clock");
        prepared.screen.invoke_youtube_viewer_clicked();
        controller.flush_touch_queue();
        assert_eq!(
            controller.runtime.ctx.youtube.playback_state().status,
            YouTubeStatus::Playing,
            "tapping YouTube Now Playing card / control tray must NOT pause playback"
        );
        assert_eq!(
            controller.runtime.ctx.settings.get().active_app,
            "youtube"
        );

        // Simulate Back to Browse from playback: status -> Browsing, video_id -> None,
        // and cached 12 browse results remain intact.
        prepared.screen.invoke_youtube_back_to_browse();
        controller.flush_touch_queue();
        let pb = controller.runtime.ctx.youtube.playback_state();
        assert_eq!(pb.status, YouTubeStatus::Browsing);
        assert!(pb.video_id.is_none());
        assert_eq!(controller.runtime.ctx.youtube.last_results().len(), 12);

        let launch = controller.runtime.ctx.youtube.launch_revision();
        prepared.screen.invoke_youtube_category_changed("Nature".into());
        controller.flush_touch_queue();
        assert_eq!(controller.runtime.ctx.youtube.browse_category(), "Nature");
        assert_eq!(controller.runtime.ctx.youtube.launch_revision(), launch);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_fifo_stop_and_browse_do_not_cancel_later_queued_youtube_commands() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeStatus};

        let dir = std::env::temp_dir().join(format!(
            "quack-yt-fifo-followup-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let driver = QuackUiDriver::new(
            Arc::clone(&controller),
            audio::Player::headless(48_000),
            core_tx,
        );
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        driver.wire_callbacks(&prepared.screen);

        // Part 1: `youtube_back_to_browse` with empty results cache queues `browse` followed
        // immediately by `youtube.search`. The earlier `browse` must NOT cancel its follow-up search.
        let active = FixtureYouTubeProvider::default_videos()[0].clone();
        controller
            .runtime
            .ctx
            .youtube
            .seed_qa_state(Vec::new(), Some((active, 15)), Vec::new());
        assert!(controller.runtime.ctx.youtube.needs_default_browse());
        let release_browse = controller.pause_touch_worker_for_test();
        prepared.screen.invoke_youtube_back_to_browse();
        release_browse.notify_one();
        controller.flush_touch_queue();
        let pb_browse = controller.runtime.ctx.youtube.playback_state();
        assert_eq!(pb_browse.status, YouTubeStatus::Browsing);
        assert!(pb_browse.video_id.is_none());
        assert_eq!(controller.runtime.ctx.youtube.browse_category(), "All");
        assert!(
            !controller.runtime.ctx.youtube.last_results().is_empty(),
            "Back to Browse with empty cache must execute follow-up youtube.search rather than self-cancelling it"
        );

        // Part 2: Queue `youtube.play(A) -> youtube.control(stop) -> youtube.play(B)` before
        // the worker runs. `stop` must cancel only `play(A)` while `play(B)` commits cleanly.
        let release_play = controller.pause_touch_worker_for_test();
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkDuckSng01" }));
        controller.invoke_touch("youtube.control", json!({ "action": "stop" }));
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkLullaby02" }));
        release_play.notify_one();
        controller.flush_touch_queue();
        let pb_play = controller.runtime.ctx.youtube.playback_state();
        assert_eq!(
            pb_play.status,
            YouTubeStatus::Playing,
            "later queued youtube.play(B) behind stop must commit"
        );
        assert_eq!(pb_play.video_id.as_deref(), Some("qkLullaby02"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_queued_youtube_play_cancelled_by_external_voice_stop_and_sounds_play() {
        use quack_agent::state::{SoundPackEntry, SoundTake};
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};

        let dir = std::env::temp_dir().join(format!(
            "quack-yt-ext-stop-fifo-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let youtube = Arc::new(YouTubeService::with_fixture());
        youtube.set_viewer_ready(true);
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.join("runtime"));
        rt_cfg.youtube_service = Some(Arc::clone(&youtube));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        controller.runtime.ctx.sounds.register_pack(SoundPackEntry {
            id: "bell".into(),
            subject: "bell".into(),
            title: "Bell".into(),
            titles: std::collections::BTreeMap::new(),
            qualifier: None,
            visual_path: "packs/bell/cover.jpg".into(),
            images: vec![],
            takes: vec![SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: std::collections::BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            generated: false,
            pinned: false,
            ..Default::default()
        });

        // Part 1: Queued `youtube.play` must NOT adopt the stop revision produced by a completed
        // voice `media.stop` while the touch worker was paused.
        let release_1 = controller.pause_touch_worker_for_test();
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkDuckSng01" }));
        let stop_res = controller.invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}));
        assert!(stop_res.ok, "{:?}", stop_res.output);
        let ext_rev_after_stop = youtube.external_stop_revision();
        assert!(ext_rev_after_stop > 0);
        release_1.notify_one();
        controller.flush_touch_queue();
        assert_eq!(
            youtube.playback_state().status,
            YouTubeStatus::Idle,
            "queued youtube.play before external voice media.stop must not restart YouTube after resume"
        );

        // Part 2: Queued `youtube.play` must NOT adopt the stop revision produced by a completed
        // voice `sounds.play` or stop the newly started replacement Sound Pack.
        let release_2 = controller.pause_touch_worker_for_test();
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkLullaby02" }));
        let sound_res = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "bell" }),
        );
        assert!(sound_res.ok, "{:?}", sound_res.output);
        assert!(controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing));
        release_2.notify_one();
        controller.flush_touch_queue();
        assert_eq!(
            youtube.playback_state().status,
            YouTubeStatus::Idle,
            "queued youtube.play before voice sounds.play must stay superseded"
        );
        assert!(
            controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing),
            "superseded queued youtube.play must not stop replacement Sound Pack"
        );
        assert_eq!(
            controller.runtime.ctx.settings.get().active_app,
            "sounds"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn silent_qa_lease_downgrades_existing_audible_lease_and_enables_silent_tap() {
        use crate::alarms::Alarms;
        use crate::core::{Core, CoreConfig, Deps, MicControl};
        use crate::timers::Timers;
        use crate::ui::renderer::{Kind, prepare_fb};

        let base = std::env::temp_dir().join(format!(
            "quack-qa-lease-downgrade-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut config = Config::default();
        config.paths.state_dir = base.display().to_string();
        config.audio.backend = "null".into();

        let controller = QuackApplianceController::from_config_with_override(&config, None).unwrap();
        let audio = audio::Audio::start(&config.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(controller.clone(), audio.player(), core_tx.clone());

        // Seed an active audible lease (silent_tap off) and queue an earlier audible QaSilence
        // event ahead of the downgrade so Core receives them in causal order.
        let stale_seq = controller.bump_qa_silence_seq();
        let stale_ev = CoreEvent::QaSilence {
            mute: false,
            tap_frames: 48_000 * 30,
            seq: stale_seq,
        };
        driver.qa.lease = Some(super::QaLeaseState {
            audible: true,
            expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
            saved_settings: controller.runtime.ctx.settings.get(),
        });
        assert!(!driver.player.tap_snapshot().silent_gate_active);

        let (tx, rx) = tokio::sync::oneshot::channel();
        driver.handle_qa_request(
            &prepared.screen,
            crate::quack_qa::Request {
                name: "qa.lease".into(),
                args: json!({ "action": "acquire", "audible": false, "ttl_secs": 120 }),
                reply: tx,
            },
        );
        let reply = rx.blocking_recv().unwrap().unwrap();
        assert_eq!(reply["active"], json!(true));
        assert_eq!(reply["silent_0db"], json!(true));
        assert!(driver.player.tap_snapshot().silent_gate_active);
        assert!(driver.qa.lease.as_ref().is_some_and(|l| !l.audible));

        // Drive a real Core with the older audible event followed by the queued downgrade event:
        // Core must ignore the stale mute=false event and keep silent_gate_active true.
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio.player(),
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&controller),
            core_tx,
        );
        core.handle(stale_ev);
        assert!(
            audio.player().tap_snapshot().silent_gate_active,
            "stale earlier QaSilence(mute: false) must never undo silent_0db"
        );
        let mut saw_qa_mute = false;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QaSilence { mute: true, seq, .. } if seq > stale_seq) {
                saw_qa_mute = true;
            }
            core.handle(ev);
        }
        assert!(saw_qa_mute, "downgrading audible lease must notify Core QaSilence(mute: true)");
        assert!(
            audio.player().tap_snapshot().silent_gate_active,
            "silent_gate_active must remain true after processing all queued CoreEvents"
        );

        driver.release_qa_lease(&prepared.screen, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn project_youtube_after_dial_or_voice_stop_preserves_newer_dial_launch_and_callback_avoids_controller_drop() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::youtube::YouTubeStatus;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        async fn send_dial_http(addr: std::net::SocketAddrV4, req: String) -> String {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-dial-project-youtube-race-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packs/rain")).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 40, 80, 255]))
            .save(dir.join("packs/rain/visual.png"))
            .unwrap();
        audio::wav::write_mono(&dir.join("packs/rain/rain-take-1.wav"), 24_000, &vec![0; 4_800])
            .unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();
        let (innertube_port, player_gate, pair_gate_armed, pair_entered, pair_release) = {
            let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = std_listener.local_addr().unwrap().port();
            drop(std_listener);
            (
                port,
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tokio::sync::Notify::new()),
            )
        };
        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{innertube_port}"))
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let mut runtime_cfg = QuackRuntimeConfig::new(dir.join("runtime"));
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let innertube_task = {
            let listener = controller
                .tokio_rt
                .block_on(tokio::net::TcpListener::bind(("127.0.0.1", innertube_port)))
                .unwrap();
            let gate = Arc::clone(&player_gate);
            let pair_armed = Arc::clone(&pair_gate_armed);
            let pair_entered_srv = Arc::clone(&pair_entered);
            let pair_release_srv = Arc::clone(&pair_release);
            controller.tokio_rt.spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let gate = Arc::clone(&gate);
                    let pair_armed = Arc::clone(&pair_armed);
                    let pair_entered_srv = Arc::clone(&pair_entered_srv);
                    let pair_release_srv = Arc::clone(&pair_release_srv);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 512];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if !req.contains("/api/lounge/") {
                            gate.notified().await;
                        } else if pair_armed.load(Ordering::Acquire) {
                            pair_entered_srv.notify_one();
                            pair_release_srv.notified().await;
                        }
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    });
                }
            })
        };

        let _yt_test_guard = controller
            .tokio_rt
            .block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let _ = crate::youtube_player::take_stop_requested();
        let yt_player = controller.ensure_youtube_player(None);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        let rev_src: crate::dial::DialRevisionSource = Arc::new({
            let yt = Arc::clone(&youtube);
            move || (yt.launch_revision(), yt.stop_revision())
        });
        let (dial_srv, mut events) = controller.tokio_rt.block_on(async {
            crate::dial::DialServer::start_with_revisions(
                crate::dial::DialConfig {
                    friendly_name: "Quack".into(),
                    uuid: "22222222-2222-4222-8222-222222222222".into(),
                    lan_ip: Ipv4Addr::LOCALHOST,
                    port: 0,
                },
                tokio::sync::watch::channel(true).1,
                Some(rev_src),
            )
            .await
            .unwrap()
        });
        let dial_addr = dial_srv.local_addr();
        *controller.dial.lock().unwrap() = Some(dial_srv);

        // 1A. DIAL DELETE -> atomic StopYouTube -> newer POST -> project_youtube must keep new POST alive.
        let post1 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post1.starts_with("HTTP/1.1 201"));
        let _ev1 = events.try_recv().unwrap();
        controller.tokio_rt.block_on(youtube.play(Some("qkDuckSng01"), None)).unwrap();
        driver.sync_now(&prepared.screen);

        let del1 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(del1.starts_with("HTTP/1.1 200"));
        let stop_ev = events.try_recv().unwrap();
        assert!(matches!(stop_ev, crate::dial::DialEvent::StopYouTube { .. }));
        let dial_ref = Arc::clone(&controller.dial);
        let handled = yt_player.stop_if_current(|commit_stop| {
            let guard = dial_ref.lock().unwrap();
            if let Some(srv) = guard.as_ref() {
                let _ = srv.consume_if_event_current(&stop_ev, || {
                    commit_stop();
                    controller
                        .handled_youtube_stop_revision
                        .fetch_max(youtube.stop_revision(), Ordering::AcqRel);
                });
            }
        });
        assert!(handled);

        // Newer POST lands after atomic StopYouTube but before next UI project_youtube() tick.
        let post2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkLullaby02"
            ),
        ));
        assert!(post2.starts_with("HTTP/1.1 201"));
        let ev_v2 = events.try_recv().unwrap();

        driver.project_youtube(&prepared.screen);
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "stop_youtube_receiver_for_idle_revision must not arm STOP_REQUESTED after DIAL stop"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_v2),
            "UI project_youtube after handled DIAL StopYouTube must preserve newer POST"
        );
        let url_v2 = match ev_v2 {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => url.clone(),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let params_v2 = crate::dial::parse_launch_params(&url_v2);
        let revs_v2 = (youtube.launch_revision(), youtube.stop_revision());
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_v2.clone(),
            params_v2,
            revs_v2,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        for _ in 0..50 {
            if youtube.playback_state().video_id.as_deref() == Some("qkLullaby02") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));

        // 1B. Non-DIAL voice stop followed by newer POST before project_youtube() must also keep new POST alive.
        let _ = youtube.control("stop", None).unwrap();
        let post3 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post3.starts_with("HTTP/1.1 200"));
        let ev_v3 = events.try_recv().unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "stop_youtube_receiver_for_idle_revision must not arm STOP_REQUESTED after voice stop + POST"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_v3),
            "UI project_youtube after non-DIAL stop must preserve newer pending POST"
        );

        // Once the pending POST consumes/commits and a later non-DIAL stop occurs with no pending POST,
        // project_youtube clears DIAL state cleanly back to <state>stopped</state>.
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_v3, || ())
                .is_some()
        );
        controller.tokio_rt.block_on(youtube.play(Some("qkDuckSng01"), None)).unwrap();
        driver.project_youtube(&prepared.screen);
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "non-DIAL stop reconciliation must not arm global STOP_REQUESTED"
        );
        let get_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_stopped.contains("<state>stopped</state>"),
            "non-DIAL stop with no pending POST must reconcile DIAL to stopped: {get_stopped}"
        );

        // 1C. Earlier voice stop + completed pairingCode= DIAL launch must keep <state>running</state>
        // across project_youtube, while a subsequent voice stop clears DIAL to <state>stopped</state>.
        let _ = youtube.control("stop", None).unwrap();
        let post_pair = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 23\r\nConnection: close\r\n\r\npairingCode=pair-abc123"
            ),
        ));
        assert!(post_pair.starts_with("HTTP/1.1 201"));
        let ev_pair = events.try_recv().unwrap();
        let url_pair = match ev_pair {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => url.clone(),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let params_pair = crate::dial::parse_launch_params(&url_pair);
        assert_eq!(params_pair.pairing_code.as_deref(), Some("pair-abc123"));
        let revs_pair = (youtube.launch_revision(), youtube.stop_revision());
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_pair.clone(),
            params_pair,
            revs_pair,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        for _ in 0..50 {
            if !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch(),
            "pairingCode DIAL launch should finish offline via closed mock port"
        );
        driver.project_youtube(&prepared.screen);
        assert!(!crate::youtube_player::take_stop_requested());
        let get_pair_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_pair_running.contains("<state>running</state>"),
            "completed pairingCode DIAL launch after earlier stop must keep DIAL running: {get_pair_running}"
        );
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(!crate::youtube_player::take_stop_requested());
        let get_pair_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_pair_stopped.contains("<state>stopped</state>"),
            "subsequent voice stop must clear completed pairingCode DIAL launch: {get_pair_stopped}"
        );

        // Earlier voice stop + completed empty-body POST /apps/YouTube launch follows the same rule.
        let _ = youtube.control("stop", None).unwrap();
        let post_empty = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        ));
        assert!(post_empty.starts_with("HTTP/1.1 201"));
        let ev_empty = events.try_recv().unwrap();
        let url_empty = match ev_empty {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => url.clone(),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let params_empty = crate::dial::parse_launch_params(&url_empty);
        assert!(params_empty.video_id.is_none() && params_empty.pairing_code.is_none());
        let revs_empty = (youtube.launch_revision(), youtube.stop_revision());
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_empty.clone(),
            params_empty,
            revs_empty,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        for _ in 0..50 {
            if !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
        );
        driver.project_youtube(&prepared.screen);
        assert!(!crate::youtube_player::take_stop_requested());
        let get_empty_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_empty_running.contains("<state>running</state>"),
            "completed empty-body DIAL launch after earlier stop must keep DIAL running: {get_empty_running}"
        );
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(!crate::youtube_player::take_stop_requested());
        let get_empty_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_empty_stopped.contains("<state>stopped</state>"),
            "subsequent voice stop must clear completed empty-body DIAL launch: {get_empty_stopped}"
        );

        // Superseded-by-mid-dispatch voice stop: POST pairingCode -> voice stop + project_youtube
        // (skipped while pending_launch_seq is set) -> dispatch_dial_launch runs against stale revs
        // -> atomic cancel clears DIAL back to <state>stopped</state>.
        let post_stale = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 22\r\nConnection: close\r\n\r\npairingCode=pair-stale"
            ),
        ));
        assert!(post_stale.starts_with("HTTP/1.1 201"));
        let ev_stale = events.try_recv().unwrap();
        let url_stale = match ev_stale {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => url.clone(),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let params_stale = crate::dial::parse_launch_params(&url_stale);
        assert_eq!(params_stale.pairing_code.as_deref(), Some("pair-stale"));
        let revs_stale = (youtube.launch_revision(), youtube.stop_revision());
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_stale.clone(),
            params_stale,
            revs_stale,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        for _ in 0..50 {
            if !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
        );
        assert!(!crate::youtube_player::take_stop_requested());
        let get_stale_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_stale_stopped.contains("<state>stopped</state>"),
            "pairingCode DIAL launch superseded mid-dispatch by voice stop must resolve to stopped: {get_stale_stopped}"
        );

        // 1D. Delayed stop_youtube_receiver_for_idle_revision once qkLullaby02 is active/playing
        // must never arm STOP_REQUESTED or stop qkLullaby02 across UI projection, and all idle
        // reconciliation branches (handled >= stop_rev, yt_player == None, yt_player == Some) must
        // never arm global STOP_REQUESTED while clearing active state when truly idle.
        let (idle_l, idle_s) = (youtube.launch_revision(), youtube.stop_revision());
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (play_l, play_s) = (youtube.launch_revision(), youtube.stop_revision());
        driver.project_youtube(&prepared.screen);
        assert!(yt_player.activate_for_test("qkLullaby02", play_l, play_s));
        assert!(crate::youtube_player::is_active());
        controller.stop_youtube_receiver_for_idle_revision(idle_l, idle_s);
        driver.project_youtube(&prepared.screen);
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "stale idle reconciliation must not arm STOP_REQUESTED while qkLullaby02 is active"
        );
        assert!(crate::youtube_player::is_active());
        let active_pb = youtube.playback_state();
        assert_eq!(active_pb.video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(active_pb.status, YouTubeStatus::Playing);

        let _ = youtube.control("stop", None).unwrap();
        let (idle_l2, idle_s2) = (youtube.launch_revision(), youtube.stop_revision());
        let prev_handled = controller.handled_youtube_stop_revision.load(Ordering::Acquire);
        assert!(prev_handled < idle_s2);

        // Branch 1: handled_youtube_stop_revision >= stop_rev
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(true);
        controller
            .handled_youtube_stop_revision
            .store(idle_s2, Ordering::Release);
        controller.stop_youtube_receiver_for_idle_revision(idle_l2, idle_s2);
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "Branch 1 (handled >= stop_rev) must never arm global STOP_REQUESTED"
        );
        #[cfg(feature = "qa")]
        assert!(
            !crate::ui::webview::qa_youtube_active(),
            "Branch 1 must independently clear QA overlay state"
        );

        // Branch 2 with yt_player == None
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(true);
        controller
            .handled_youtube_stop_revision
            .store(idle_s2.saturating_sub(1), Ordering::Release);
        let saved_player = controller.youtube_player.lock().unwrap().take();
        controller.stop_youtube_receiver_for_idle_revision(idle_l2, idle_s2);
        *controller.youtube_player.lock().unwrap() = saved_player;
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "Branch 2 (yt_player == None) must never arm global STOP_REQUESTED"
        );
        #[cfg(feature = "qa")]
        assert!(
            !crate::ui::webview::qa_youtube_active(),
            "Branch 2 (yt_player == None) must independently clear QA overlay state"
        );

        // Branch 2 with yt_player == Some(...)
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(true);
        controller
            .handled_youtube_stop_revision
            .store(prev_handled, Ordering::Release);
        controller.stop_youtube_receiver_for_idle_revision(idle_l2, idle_s2);
        assert!(!crate::youtube_player::is_active());
        assert!(
            !crate::youtube_player::take_stop_requested(),
            "Branch 2 (yt_player == Some) must stop via stop_player_if_service_idle without STOP_REQUESTED"
        );
        #[cfg(feature = "qa")]
        {
            assert!(
                !crate::ui::webview::qa_youtube_active(),
                "Branch 2 (yt_player == Some) must independently clear QA overlay state"
            );
            assert!(!crate::ui::webview::youtube_active());
        }
        driver.project_youtube(&prepared.screen);

        // 1E. Queued DIAL POST captures stop_rev at HTTP acceptance (closing the queue window):
        // Subcase A: voice stop + project_youtube BEFORE dequeue clears queued POST immediately.
        let post_q1 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkLullaby02"
            ),
        ));
        assert!(post_q1.starts_with("HTTP/1.1 201"));
        let ev_q1 = events.try_recv().unwrap();
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_q1),
            "voice stop + project_youtube must clear a queued POST captured at an earlier stop_rev"
        );
        let get_q1_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_q1_stopped.contains("<state>stopped</state>"));

        // Subcase B: voice stop WITHOUT project_youtube before dispatch using ev_q2's POST-time expected_revs
        // still cancels the stale POST and keeps YouTubeService Idle and DIAL stopped.
        let post_q2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkLullaby02"
            ),
        ));
        assert!(post_q2.starts_with("HTTP/1.1 201"));
        let ev_q2 = events.try_recv().unwrap();
        let (url_q2, ev_revs2) = match ev_q2 {
            crate::dial::DialEvent::LaunchYouTube {
                ref url,
                expected_revs: Some(revs),
                ..
            } => (url.clone(), revs),
            _ => panic!("expected LaunchYouTube with POST-captured expected_revs"),
        };
        let params_q2 = crate::dial::parse_launch_params(&url_q2);
        let _ = youtube.control("stop", None).unwrap();
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_q2.clone(),
            params_q2,
            ev_revs2,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        for _ in 0..50 {
            if !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        let get_q2_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_q2_stopped.contains("<state>stopped</state>"),
            "dispatch using POST-time expected_revs after stop must cancel DIAL: {get_q2_stopped}"
        );
        driver.project_youtube(&prepared.screen);

        // Gated post-lookup pairing check: stop arriving during lounge_get_screen_by_pairing_code must
        // fail the post-lookup revision check and clear DIAL to <state>stopped</state>.
        pair_gate_armed.store(true, Ordering::Release);
        let post_gated = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 22\r\nConnection: close\r\n\r\npairingCode=pair-gated"
            ),
        ));
        assert!(post_gated.starts_with("HTTP/1.1 201"));
        let ev_gated = events.try_recv().unwrap();
        let (url_gated, ev_gated_revs) = match ev_gated {
            crate::dial::DialEvent::LaunchYouTube {
                ref url,
                expected_revs: Some(revs),
                ..
            } => (url.clone(), revs),
            _ => panic!("expected LaunchYouTube with POST-captured expected_revs"),
        };
        let params_gated = crate::dial::parse_launch_params(&url_gated);
        crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_gated.clone(),
            params_gated,
            ev_gated_revs,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        controller.tokio_rt.block_on(pair_entered.notified());
        let _ = youtube.control("stop", None).unwrap();
        pair_gate_armed.store(false, Ordering::Release);
        pair_release.notify_one();
        for _ in 0..50 {
            if !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
        );
        let get_gated_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_gated_stopped.contains("<state>stopped</state>"),
            "voice stop mid-lounge_get_screen_by_pairing_code must clear DIAL via post-lookup check: {get_gated_stopped}"
        );
        driver.project_youtube(&prepared.screen);

        // Same-URL post-stop relaunch before UI project_youtube: if DIAL is still marked running
        // for v=qkDuckSng01 at stop_rev S, and a voice stop bumps S -> S+1 before project_youtube
        // runs, an identical-URL POST v=qkDuckSng01 must still emit a fresh LaunchYouTube event at
        // S+1 so project_youtube does not wipe it as stale.
        let post_same_1 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_same_1.starts_with("HTTP/1.1 201"));
        let ev_same_1 = events.try_recv().unwrap();
        let same_1_stop_rev = youtube.stop_revision();
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_launch_at_stop_rev(&ev_same_1, same_1_stop_rev, || ())
                .is_some()
        );
        let _ = youtube.control("stop", None).unwrap();
        let after_same_stop_rev = youtube.stop_revision();
        assert!(after_same_stop_rev > same_1_stop_rev);
        let post_same_2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_same_2.starts_with("HTTP/1.1 200"));
        let ev_same_2 = events
            .try_recv()
            .expect("identical-URL POST after voice stop must emit a fresh LaunchYouTube event");
        assert!(matches!(
            ev_same_2,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((_, r)), .. } if r == after_same_stop_rev
        ));
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_same_2),
            "identical-URL POST relaunch after voice stop must survive project_youtube"
        );
        let get_same_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_same_running.contains("<state>running</state>"));
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_same_2, || ())
                .is_some()
        );
        let _ = youtube.control("stop", None).unwrap();
        driver.project_youtube(&prepared.screen);

        // 2A & 2B. UI sync/projection revision fencing:
        // Stale Idle/Pause revisions must never stop/pause newer qkLullaby02; inactive receiver stop
        // must respect revisions and preserve pending DIAL POSTs before stopping truly idle state.
        let (old_l, old_s) = (youtube.launch_revision(), youtube.stop_revision());
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let (l1, s1) = (youtube.launch_revision(), youtube.stop_revision());
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l2, s2) = (youtube.launch_revision(), youtube.stop_revision());
        driver.project_youtube(&prepared.screen);
        assert!(yt_player.activate_for_test("qkLullaby02", l2, s2));
        assert!(!yt_player.stop_player_if_service_idle(old_l, old_s, || ()));
        assert!(!yt_player.pause_for_revisions(old_l, old_s, youtube.control_revision()));
        assert!(crate::youtube_player::is_active());
        assert!(controller.stop_youtube_receiver_if_inactive_for_revisions(l1, s1).is_none());
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);

        assert!(yt_player.stop_if_current(|c| c()));
        driver.project_youtube(&prepared.screen);
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_inact, s_inact) = (youtube.launch_revision(), youtube.stop_revision());
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        assert!(!crate::ui::webview::youtube_active());
        let post_pend = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_pend.starts_with("HTTP/1.1 201"));
        let ev_pend = events.try_recv().unwrap();
        assert!(
            controller
                .stop_youtube_receiver_if_inactive_for_revisions(l_inact, s_inact)
                .is_none(),
            "inactive receiver stop must preserve pending DIAL launch"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_pend, || ())
                .is_some()
        );
        let after_stop_rev = controller
            .stop_youtube_receiver_if_inactive_for_revisions(l_inact, s_inact)
            .expect("inactive receiver stop must succeed once no pending launch remains");
        assert!(after_stop_rev > s_inact);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        let get_inact_stopped = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_inact_stopped.contains("<state>stopped</state>"));
        driver.project_youtube(&prepared.screen);

        // 2. Shutdown lock-order safety: stop_competing_media_callback holds Weak/leaf handles only,
        // runs cleanly under YouTubeService::playback while alive, and becomes a no-op once controller drops.
        let stop_cb = controller.stop_competing_media_callback();
        let weak_ctrl = Arc::downgrade(&controller);
        assert!(controller.invoke_sync(CallerPrincipal::TouchUi, "sounds.play", json!({ "subject": "rain" })).ok);
        youtube.with_playback_locked(|_, _, _| {
            stop_cb();
        });
        assert!(controller.runtime.ctx.sounds.active().is_none());

        drop(driver);
        drop(yt_player);
        pair_gate_armed.store(false, Ordering::Release);
        pair_release.notify_waiters();
        innertube_task.abort();
        player_gate.notify_waiters();
        drop(_yt_test_guard);
        drop(controller);
        assert!(
            weak_ctrl.upgrade().is_none(),
            "stop_competing_media_callback must not retain strong references to controller"
        );
        youtube.with_playback_locked(|_, _, _| {
            stop_cb();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn youtube_dial_ui_ordering_regressions_v14() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::youtube::YouTubeStatus;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        async fn send_dial_http(addr: std::net::SocketAddrV4, req: String) -> String {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-yt-dial-v14-regressions-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let innertube_port = {
            let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = std_listener.local_addr().unwrap().port();
            drop(std_listener);
            port
        };
        let player_gate = Arc::new(tokio::sync::Notify::new());
        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{innertube_port}"))
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let mut runtime_cfg = QuackRuntimeConfig::new(dir.join("runtime"));
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_config.allow_fixture_fallback = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let innertube_task = {
            let listener = controller
                .tokio_rt
                .block_on(tokio::net::TcpListener::bind(("127.0.0.1", innertube_port)))
                .unwrap();
            let gate = Arc::clone(&player_gate);
            controller.tokio_rt.spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let gate = Arc::clone(&gate);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 512];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if !req.contains("/api/lounge/") {
                            gate.notified().await;
                        }
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    });
                }
            })
        };

        let _yt_test_guard = controller
            .tokio_rt
            .block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let _ = crate::youtube_player::take_stop_requested();
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        crate::quack_bridge::media::reset_native_youtube_ui_sync_for_test();

        let yt_player = controller.ensure_youtube_player(None);
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        let rev_src: crate::dial::DialRevisionSource = Arc::new({
            let yt = Arc::clone(&youtube);
            move || (yt.launch_revision(), yt.stop_revision())
        });
        let (dial_srv, mut events) = controller.tokio_rt.block_on(async {
            crate::dial::DialServer::start_with_revisions(
                crate::dial::DialConfig {
                    friendly_name: "Quack".into(),
                    uuid: "44444444-4444-4444-8444-444444444444".into(),
                    lan_ip: Ipv4Addr::LOCALHOST,
                    port: 0,
                },
                tokio::sync::watch::channel(true).1,
                Some(rev_src),
            )
            .await
            .unwrap()
        });
        let dial_addr = dial_srv.local_addr();
        let dial_probe = dial_srv.state_lock_probe();
        *controller.dial.lock().unwrap() = Some(dial_srv);

        // 1. Finding #1: stop_youtube_receiver_if_inactive_for_revisions must hold DialServer::state
        // across checking pending_launch_seq AND bumping stop_revision so a concurrent POST cannot
        // sample S before S+1 and get wiped as stale.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l1, s1) = (youtube.launch_revision(), youtube.stop_revision());
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        assert!(!crate::ui::webview::youtube_active());
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let probe_1 = Arc::clone(&dial_probe);
        yt_player.set_stop_before_bump_hook_for_test(move || {
            assert!(
                probe_1(),
                "DialServer::state must stay locked across inactive stop_revision increment"
            );
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let ctrl_worker = Arc::clone(&controller);
        let worker_1 = std::thread::spawn(move || {
            ctrl_worker.stop_youtube_receiver_if_inactive_for_revisions(l1, s1)
        });
        entered_rx.recv().unwrap();
        let post_task = controller.tokio_rt.spawn(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        // The DIAL handler can block the Tokio timer driver on the very lock
        // this test holds. Keep the observation window on the test thread.
        std::thread::sleep(Duration::from_millis(40));
        let blocked = !post_task.is_finished();
        release_tx.send(()).unwrap();
        assert!(
            blocked,
            "concurrent POST /apps/YouTube must block on DialServer::state until stop_revision bumps"
        );
        let stop_res_1 = worker_1.join().unwrap();
        assert_eq!(stop_res_1, Some(s1 + 1));
        let post_resp_1 = controller.tokio_rt.block_on(post_task).unwrap();
        assert!(post_resp_1.starts_with("HTTP/1.1 201"));
        let ev_1 = events.try_recv().unwrap();
        assert!(matches!(
            ev_1,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((l, s)), .. }
                if l == l1 && s == s1 + 1
        ));
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_1),
            "concurrent POST captured after atomic stop_revision bump must survive project_youtube"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_1, || ())
                .is_some()
        );
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // 2. Finding #2: deferred UI close captured for gen A followed by voice stop + newer DIAL
        // POST must NOT bump stop_revision again while Idle or clear the POST on sync_native_youtube_fast.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l2, s2) = (youtube.launch_revision(), youtube.stop_revision());
        assert!(yt_player.activate_for_test("qkLullaby02", l2, s2));
        crate::ui::webview::request_close_youtube();
        assert!(youtube.stop());
        let s_after_voice = youtube.stop_revision();
        assert_eq!(s_after_voice, s2 + 1);
        let post_after_close = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_after_close.starts_with("HTTP/1.1 201"));
        let ev_after_close = events.try_recv().unwrap();
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(
            youtube.stop_revision(),
            s_after_voice,
            "stale deferred close must not advance stop_revision while already Idle"
        );
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_after_close),
            "POST accepted after first stop must survive stale deferred close"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_after_close, || ())
                .is_some()
        );

        // 3. Finding #3: stop_youtube_receiver() and competing-media AirPlay handoffs execute
        // one atomic stop holding DialServer::state across stop_revision bump without setting
        // the deferred global stop flag.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l3, s3) = (youtube.launch_revision(), youtube.stop_revision());
        assert!(yt_player.activate_for_test("qkLullaby02", l3, s3));
        let (entered3_tx, entered3_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release3_tx, release3_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let probe_3 = Arc::clone(&dial_probe);
        yt_player.set_stop_before_bump_hook_for_test(move || {
            assert!(
                probe_3(),
                "stop_youtube_receiver must hold DialServer::state across stop_revision bump"
            );
            entered3_tx.send(()).unwrap();
            release3_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let ctrl_worker_3 = Arc::clone(&controller);
        let worker_3 = std::thread::spawn(move || ctrl_worker_3.stop_youtube_receiver());
        entered3_rx.recv().unwrap();
        let post_task_3 = controller.tokio_rt.spawn(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkPasta0003"
            ),
        ));
        std::thread::sleep(Duration::from_millis(40));
        let blocked = !post_task_3.is_finished();
        release3_tx.send(()).unwrap();
        assert!(
            blocked,
            "concurrent POST must block on DialServer::state during stop_youtube_receiver"
        );
        let rev_after_recv_stop = worker_3.join().unwrap();
        assert_eq!(rev_after_recv_stop, s3 + 1);
        assert!(!crate::youtube_player::take_stop_requested());
        let post_resp_3 = controller.tokio_rt.block_on(post_task_3).unwrap();
        assert!(post_resp_3.starts_with("HTTP/1.1 201"));
        let ev_3 = events.try_recv().unwrap();
        assert!(matches!(
            ev_3,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((l, s)), .. }
                if l == l3 && s == rev_after_recv_stop
        ));
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_3, || ())
                .is_some()
        );

        // 3B. AirPlay competing-media handoff: pre-stop POST is cleared on set_airplay_music, AND
        // a POST arriving AFTER set_airplay_music stops YouTube (S -> S+1) and BEFORE project_music
        // observes the AirPlay session must NOT be wiped.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let post_pre_ap = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_pre_ap.starts_with("HTTP/1.1 200"));
        let ev_pre_ap = events.try_recv().unwrap();
        let mut ap = crate::airplay::NowPlaying::default();
        ap.source = "Phone".into();
        ap.title = "Track".into();
        ap.set_playing(true);
        controller.set_airplay_music(Some(ap));
        let rev_after_ap_ingest = youtube.stop_revision();
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_pre_ap),
            "AirPlay ingest must atomically invalidate earlier pending DIAL launch"
        );
        let post_mid_ap = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_mid_ap.starts_with("HTTP/1.1 201"));
        let ev_mid_ap = events.try_recv().unwrap();
        driver.project_music(&prepared.screen);
        assert_eq!(
            youtube.stop_revision(),
            rev_after_ap_ingest,
            "project_music must not stop YouTube a second time after set_airplay_music"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_mid_ap),
            "POST accepted between set_airplay_music and project_music must survive"
        );
        let get_mid_ap = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_mid_ap.contains("<state>running</state>"));
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_mid_ap, || ())
                .is_some()
        );
        controller.set_airplay_music(None);
        driver.project_music(&prepared.screen);
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // 3D. AirPlay Mirror handoff: request_close_youtube -> sync_native_youtube_fast stops (S -> S+1)
        // -> POST accepted between fast sync and project_music must survive project_music without a double stop.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_mir, s_mir) = (youtube.launch_revision(), youtube.stop_revision());
        assert!(yt_player.activate_for_test("qkLullaby02", l_mir, s_mir));
        crate::ui::webview::request_close_youtube();
        Screen::set_mirror(&prepared.screen, true, "Phone", 1280, 720);
        driver.sync_native_youtube_fast(&prepared.screen);
        let rev_after_mir_close = youtube.stop_revision();
        assert_eq!(rev_after_mir_close, s_mir + 1);
        let post_mid_mir = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_mid_mir.starts_with("HTTP/1.1 201"));
        let ev_mid_mir = events.try_recv().unwrap();
        driver.project_music(&prepared.screen);
        assert_eq!(
            youtube.stop_revision(),
            rev_after_mir_close,
            "project_music entering Mirror must not stop YouTube a second time after sync_native_youtube_fast"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_mid_mir)
        );
        Screen::set_mirror(&prepared.screen, false, "", 0, 0);
        driver.project_music(&prepared.screen);
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // 3C. Offline stop-word (`stop_media_offline`) cancels already-queued AND in-flight
        // `youtube.play` commands, performs one synchronous stop without queueing delayed
        // `media.stop` (`c.youtube.stop()`) onto touch_tx, and preserves later DIAL POSTs.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let rev_before_offline_stop = youtube.stop_revision();
        let release_touch = controller.pause_touch_worker_for_test();
        controller.invoke_touch("youtube.play", json!({"video_id": "qkDuckSng01"}));
        controller.stop_media_offline();
        let rev_after_offline_stop = youtube.stop_revision();
        assert_eq!(rev_after_offline_stop, rev_before_offline_stop + 1);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        let post_after_offline = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_after_offline.starts_with("HTTP/1.1 201"));
        let ev_after_offline = events.try_recv().unwrap();
        release_touch.notify_one();
        controller.flush_touch_queue();
        assert_eq!(
            youtube.stop_revision(),
            rev_after_offline_stop,
            "flush_touch_queue after stop_media_offline must not run delayed youtube.stop()"
        );
        assert_eq!(
            youtube.playback_state().status,
            YouTubeStatus::Idle,
            "queued youtube.play before stop_media_offline must be cancelled"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_after_offline),
            "POST accepted after stop_media_offline must survive touch queue flush"
        );
        assert!(
            controller
                .tokio_rt
                .block_on(youtube.play_if_stop_unmodified(
                    Some("qkDuckSng01"),
                    None,
                    rev_before_offline_stop,
                ))
                .unwrap()
                .is_none(),
            "in-flight play_if_stop_unmodified with pre-stop revision must not commit"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(youtube.stop_revision(), rev_after_offline_stop);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_after_offline, || ())
                .is_some()
        );
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // 3E. Local `music.play` vs UI `project_music` symmetric single-stop rendezvous:
        // whether `music.play` stops YouTube first OR `project_music` runs first, YouTube stops
        // at most once and a DIAL POST arriving between them is preserved.
        {
            use quack_agent::music::{ClockConfidence, MusicProviderKind};

            // Part 3E-1: pre-music POST cleared without a second stop_revision bump when tool stops first.
            let post_pre_music = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkLullaby02"
                ),
            ));
            assert!(post_pre_music.starts_with("HTTP/1.1 201"));
            let ev_pre_music = events.try_recv().unwrap();
            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song Pre",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let music_epoch_1 = controller.runtime.ctx.music.playback_session_epoch();
            let stop_fence_1 = controller.runtime.ctx.music.stop_fence_epoch();
            let yt_stop_rev_1 = controller
                .runtime
                .ctx
                .stop_youtube_once_for_music_epoch(music_epoch_1, stop_fence_1)
                .expect("tool-first music handoff must perform the single stop");
            driver.project_music(&prepared.screen);
            assert_eq!(youtube.stop_revision(), yt_stop_rev_1);
            assert!(
                !controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .event_is_current(&ev_pre_music),
                "pre-music DIAL launch must be cleared once project_music reconciles music.play stop"
            );
            controller.stop_local_music();
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            // Part 3E-2: active YouTube + tool-first stop (`S -> S+1`) + mid-handoff DIAL POST ->
            // `project_music` stops old native player without bumping `stop_revision` again or wiping POST.
            controller
                .tokio_rt
                .block_on(youtube.play(Some("qkLullaby02"), None))
                .unwrap();
            driver.project_youtube(&prepared.screen);
            let (l_mus, s_mus) = (youtube.launch_revision(), youtube.stop_revision());
            assert!(yt_player.activate_for_test("qkLullaby02", l_mus, s_mus));
            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song Mid",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let music_epoch_2 = controller.runtime.ctx.music.playback_session_epoch();
            let stop_fence_2 = controller.runtime.ctx.music.stop_fence_epoch();
            let yt_stop_rev_2 = controller
                .runtime
                .ctx
                .stop_youtube_once_for_music_epoch(music_epoch_2, stop_fence_2)
                .unwrap();
            assert_eq!(yt_stop_rev_2, s_mus + 1);
            let post_mid_music = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
                ),
            ));
            assert!(post_mid_music.starts_with("HTTP/1.1 200"));
            let ev_mid_music = events.try_recv().unwrap();
            driver.project_music(&prepared.screen);
            assert_eq!(
                youtube.stop_revision(),
                yt_stop_rev_2,
                "project_music must not stop YouTube a second time after music.play recorded stop"
            );
            assert!(
                !crate::youtube_player::is_active(),
                "project_music reconciling music.play stop must still stop previous native player"
            );
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .event_is_current(&ev_mid_music),
                "POST accepted between music.play and project_music must survive"
            );
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .consume_if_event_current(&ev_mid_music, || ())
                    .is_some()
            );
            controller.stop_local_music();
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            // Part 3E-3 (Delegate 21 Finding #1 exact race): `music.play` publishes `playing=true`,
            // UI `project_music` runs FIRST (`S -> S+1`), a DIAL POST arrives at `S+1`, and then
            // `music.play`'s trailing `stop_youtube_once_for_music_epoch` runs: must NOT stop again.
            controller
                .tokio_rt
                .block_on(youtube.play(Some("qkLullaby02"), None))
                .unwrap();
            driver.project_youtube(&prepared.screen);
            let (l_mus3, s_mus3) = (youtube.launch_revision(), youtube.stop_revision());
            assert!(yt_player.activate_for_test("qkLullaby02", l_mus3, s_mus3));
            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song UI First",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let music_epoch_3 = controller.runtime.ctx.music.playback_session_epoch();
            let stop_fence_3 = controller.runtime.ctx.music.stop_fence_epoch();
            driver.project_music(&prepared.screen);
            assert_eq!(youtube.stop_revision(), s_mus3 + 1);
            assert!(!crate::youtube_player::is_active());
            let post_mid_music_3 = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
                ),
            ));
            assert!(post_mid_music_3.starts_with("HTTP/1.1 201"));
            let ev_mid_music_3 = events.try_recv().unwrap();
            assert!(
                controller
                    .runtime
                    .ctx
                    .stop_youtube_once_for_music_epoch(music_epoch_3, stop_fence_3)
                    .is_none(),
                "music.play trailing stop after UI project_music already stopped must be skipped"
            );
            assert_eq!(youtube.stop_revision(), s_mus3 + 1);
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .event_is_current(&ev_mid_music_3),
                "POST accepted after UI-first music stop must survive music.play trailing step"
            );
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .consume_if_event_current(&ev_mid_music_3, || ())
                    .is_some()
            );
            controller.stop_local_music();
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            // Part 3E-4: Full registered `music.play` tool call site -> UI `project_music` single-stop
            // rendezvous, preserving mid-handoff DIAL POSTs and clearing pre-music DIAL POSTs.
            controller
                .tokio_rt
                .block_on(youtube.play(Some("qkLullaby02"), None))
                .unwrap();
            driver.project_youtube(&prepared.screen);
            let (l_tool, s_tool) = (youtube.launch_revision(), youtube.stop_revision());
            assert!(yt_player.activate_for_test("qkLullaby02", l_tool, s_tool));
            let post_pre_tool = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
                ),
            ));
            assert!(post_pre_tool.starts_with("HTTP/1.1 200"));
            let ev_pre_tool = events.try_recv().unwrap();
            let tool_res = controller.tokio_rt.block_on(controller.runtime.invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "chill beats" }),
            ));
            assert!(tool_res.ok, "{:?}", tool_res.output);
            assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
            assert_eq!(youtube.stop_revision(), s_tool + 1);
            assert_eq!(controller.runtime.ctx.settings.get().active_app, "airplay");
            let post_mid_tool = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
                ),
            ));
            assert!(post_mid_tool.starts_with("HTTP/1.1 200"));
            let ev_mid_tool = events.try_recv().unwrap();
            driver.project_music(&prepared.screen);
            assert_eq!(
                youtube.stop_revision(),
                s_tool + 1,
                "project_music must not bump stop_revision again after music.play tool stopped YouTube"
            );
            assert!(
                !crate::youtube_player::is_active(),
                "project_music reconciling music.play tool stop must stop active native player"
            );
            assert!(
                !controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .event_is_current(&ev_pre_tool),
                "pre-music DIAL POST must be cleared after music.play tool + project_music"
            );
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .event_is_current(&ev_mid_tool),
                "DIAL POST accepted between music.play tool and project_music must survive"
            );
            assert!(
                controller
                    .dial
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .consume_if_event_current(&ev_mid_tool, || ())
                    .is_some()
            );
            controller.stop_local_music();
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            // Part 3E-5 (Delegate 23 Finding #2 + Delegate 24 hardening): Real HTTP DIAL POST +
            // `DialServer::state` lock path via `consume_launch_at_revisions` while UI
            // `project_music` snapshots active local music (with NO recorded stop in
            // `music_youtube_stop`) and waits at `StopNow`: DIAL must commit `qkDuckSng01`,
            // stop music under lock, remain `<state>running</state>`, and keep YouTube Playing.
            controller.runtime.ctx.sounds.register_pack(
                quack_agent::state::SoundPackEntry {
                    id: "bell".into(),
                    subject: "bell".into(),
                    title: "Bell".into(),
                    titles: std::collections::BTreeMap::new(),
                    qualifier: None,
                    visual_path: "packs/bell/cover.jpg".into(),
                    images: vec![],
                    takes: vec![quack_agent::state::SoundTake {
                        id: "bell-take-1".into(),
                        path: "packs/bell/take1.ogg".into(),
                        labels: std::collections::BTreeMap::new(),
                        duration_ms: 800,
                        generated: false,
                        provenance: None,
                        image_id: None,
                    }],
                    generated: false,
                    pinned: false,
                    ..Default::default()
                },
            );
            let stop_cb_3e5 = controller.stop_competing_media_callback();
            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song UI Race",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let (exp_l_3e5, exp_s_3e5) = (youtube.launch_revision(), youtube.stop_revision());
            let post_3e5 = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
                ),
            ));
            assert!(
                post_3e5.starts_with("HTTP/1.1 200") || post_3e5.starts_with("HTTP/1.1 201"),
                "{post_3e5}"
            );
            let ev_3e5 = events.try_recv().unwrap();
            let dial_arc_3e5 = Arc::clone(&controller.dial);
            let (in_lock_tx_3e5, in_lock_rx_3e5) = std::sync::mpsc::sync_channel::<()>(1);
            let (proceed_tx_3e5, proceed_rx_3e5) = std::sync::mpsc::sync_channel::<()>(1);
            let yt_dial_3e5 = Arc::clone(&youtube);
            let stop_cb_thread = Arc::clone(&stop_cb_3e5);
            let dial_thread_3e5 = std::thread::spawn(move || {
                let local_rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                local_rt.block_on(yt_dial_3e5.play_cast_video_if_unmodified_with_revisions(
                    "qkDuckSng01",
                    0,
                    exp_l_3e5,
                    exp_s_3e5,
                    |commit| {
                        in_lock_tx_3e5.send(()).unwrap();
                        proceed_rx_3e5
                            .recv_timeout(Duration::from_secs(5))
                            .expect("project_music did not reach StopNow hook");
                        std::thread::sleep(Duration::from_millis(20));
                        let guard = dial_arc_3e5.lock().unwrap();
                        let srv = guard.as_ref().expect("dial server present");
                        let consumed = srv.consume_launch_at_revisions(&ev_3e5, || {
                            commit();
                            stop_cb_thread();
                            ((), (yt_dial_3e5.launch_revision(), exp_s_3e5))
                        });
                        assert!(consumed.is_some(), "expected DIAL launch to commit cleanly");
                    },
                ))
            });
            in_lock_rx_3e5.recv_timeout(Duration::from_secs(2)).unwrap();
            driver.set_before_music_reconcile_stop_hook_for_test(move || {
                let _ = proceed_tx_3e5.send(());
            });
            driver.project_music(&prepared.screen);
            let dial_res_3e5 = dial_thread_3e5.join().unwrap().unwrap();
            assert!(dial_res_3e5.is_some());
            assert_eq!(
                youtube.playback_state().status,
                YouTubeStatus::Playing,
                "stale UI StopNow must not stop DIAL launch that committed and stopped music under playback lock"
            );
            assert_eq!(
                youtube.playback_state().video_id.as_deref(),
                Some("qkDuckSng01")
            );
            assert_eq!(youtube.stop_revision(), exp_s_3e5);
            assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
            let get_3e5 = controller.tokio_rt.block_on(send_dial_http(
                dial_addr,
                format!(
                    "GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
                ),
            ));
            assert!(
                get_3e5.contains("<state>running</state>"),
                "committed DIAL launch must remain running after stale UI StopNow: {get_3e5}"
            );
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            // Part 3E-6: Sound Pack and Ambient preservation when each commits during
            // `before_music_reconcile_stop_hook` right before stale UI `project_music` `StopNow`
            // resumes (also clears `DialServer` + exercises `sounds.close()` / `ambient.stop()`
            // gating under L2).
            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song Sound Race",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let ctrl_3e6_sound = Arc::clone(&controller);
            driver.set_before_music_reconcile_stop_hook_for_test(move || {
                let res = ctrl_3e6_sound.invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "sounds.play",
                    json!({ "subject": "bell" }),
                );
                assert!(res.ok, "{:?}", res.output);
            });
            driver.project_music(&prepared.screen);
            assert!(
                controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing),
                "stale UI StopNow must preserve newer Sound Pack committed before L2 stop lock"
            );
            assert_eq!(controller.runtime.ctx.settings.get().active_app, "sounds");
            assert!(
                controller
                    .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                    .ok
            );
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);

            controller.runtime.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Song Ambient Race",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
            let ctrl_3e6_ambient = Arc::clone(&controller);
            driver.set_before_music_reconcile_stop_hook_for_test(move || {
                let res = ctrl_3e6_ambient.invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "sounds.ambient",
                    json!({ "sound": "rain" }),
                );
                assert!(res.ok, "{:?}", res.output);
            });
            driver.project_music(&prepared.screen);
            assert!(
                controller.runtime.ctx.ambient.state().active,
                "stale UI StopNow must preserve newer Ambient committed before L2 stop lock"
            );
            assert!(
                controller
                    .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                    .ok
            );
            driver.project_music(&prepared.screen);
            let _ = controller.stop_youtube_receiver();
            driver.project_youtube(&prepared.screen);
        }

        // 4. Finding #4: exact interleaving: queue DIAL A -> voice stop -> start + project local
        // video B -> dispatch stale A (awaited via JoinHandle) -> DIAL must stay <state>running</state> and DELETE 200 OK.
        let post_a = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_a.starts_with("HTTP/1.1 201"));
        let ev_a = events.try_recv().unwrap();
        let (url_a, revs_a) = match ev_a {
            crate::dial::DialEvent::LaunchYouTube {
                ref url,
                expected_revs: Some(revs),
                ..
            } => (url.clone(), revs),
            _ => panic!("expected LaunchYouTube for DIAL A"),
        };
        assert!(yt_player.stop_if_current(|c| c()));
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);

        let handle_a = crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_a.clone(),
            crate::dial::parse_launch_params(&url_a),
            revs_a,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        controller.tokio_rt.block_on(handle_a).unwrap();

        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        let get_b_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_b_running.contains("<state>running</state>"),
            "stale DIAL A cancellation must never wipe projected local video B: {get_b_running}"
        );
        let del_b = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            del_b.starts_with("HTTP/1.1 200"),
            "DELETE /apps/YouTube/run must succeed while local video B is running: {del_b}"
        );
        let ev_stop_b = events.try_recv().unwrap();
        assert!(controller.handle_dial_stop_event_for_test(&ev_stop_b));
        driver.project_youtube(&prepared.screen);

        // Same-stop_rev variant: queue DIAL A at (L, S) -> local play B (L+1, S) WITHOUT voice
        // stop -> project_youtube -> dispatch stale A (awaited) -> DIAL stays running.
        let post_a2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_a2.starts_with("HTTP/1.1 201"));
        let ev_a2 = events.try_recv().unwrap();
        let (url_a2, revs_a2) = match ev_a2 {
            crate::dial::DialEvent::LaunchYouTube {
                ref url,
                expected_revs: Some(revs),
                ..
            } => (url.clone(), revs),
            _ => panic!("expected LaunchYouTube for DIAL A2"),
        };
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let handle_a2 = crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_a2.clone(),
            crate::dial::parse_launch_params(&url_a2),
            revs_a2,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        controller.tokio_rt.block_on(handle_a2).unwrap();
        let get_a2_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(
            get_a2_running.contains("<state>running</state>"),
            "same-stop_rev superseded DIAL A2 cancellation must never wipe projected local B: {get_a2_running}"
        );
        assert!(yt_player.stop_if_current(|c| c()));
        driver.project_youtube(&prepared.screen);

        // Negative control for Finding #4: a NEWER POST C arriving after local video B commits on
        // service (capturing B's (l_b2, s_b2)) must NOT be overwritten when project_youtube runs B.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_b2, s_b2) = (youtube.launch_revision(), youtube.stop_revision());
        let post_c = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkPasta0003"
            ),
        ));
        assert!(post_c.starts_with("HTTP/1.1 201"));
        let ev_c = events.try_recv().unwrap();
        assert!(matches!(
            ev_c,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((l, s)), .. }
                if l == l_b2 && s == s_b2
        ));
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_c),
            "project_youtube for B must not overwrite newer POST C captured at B's revisions"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_c, || ())
                .is_some()
        );
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // 4C. Delegate 20 Blocker #2: queued DIAL DELETE for A must never stop replacement local B
        // (both after intervening stop_youtube_receiver AND when B starts before DELETE dispatches).
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let del_a = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(del_a.starts_with("HTTP/1.1 200"));
        let ev_del_a = events.try_recv().unwrap();
        let _ = controller.stop_youtube_receiver();
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            !controller.handle_dial_stop_event_for_test(&ev_del_a),
            "stale DIAL DELETE for A must not stop replacement B"
        );
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        let get_b_still_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_b_still_running.contains("<state>running</state>"));

        // Variant B: DELETE -> B commits on service BEFORE project_youtube -> stale DELETE runs
        // before project_youtube: must NOT stop B, and clears pending_stop_seq BEFORE project_youtube.
        let del_b2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(del_b2.starts_with("HTTP/1.1 200"));
        let ev_del_b2 = events.try_recv().unwrap();
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkPasta0003"), None))
            .unwrap();
        assert!(!controller.handle_dial_stop_event_for_test(&ev_del_b2));
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_stop(),
            "stale DELETE must clear pending_stop_seq immediately before project_youtube"
        );
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkPasta0003"));
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        driver.project_youtube(&prepared.screen);
        let get_c_running = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_c_running.contains("<state>running</state>"));
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);

        // Variant C (Delegate 21 Finding #2 exact race): A projected -> local B commits BEFORE
        // project_youtube -> DELETE while DIAL still advertises A binds to A's advertised revisions,
        // NOT live B's revisions -> must NOT stop B, and clears pending_stop_seq immediately.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let (l_a_adv, s_a_adv) = (youtube.launch_revision(), youtube.stop_revision());
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_b_unproj, s_b_unproj) = (youtube.launch_revision(), youtube.stop_revision());
        assert!(l_b_unproj > l_a_adv && s_b_unproj == s_a_adv);
        let del_stale_adv = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(del_stale_adv.starts_with("HTTP/1.1 200"));
        let ev_del_stale_adv = events.try_recv().unwrap();
        assert!(matches!(
            ev_del_stale_adv,
            crate::dial::DialEvent::StopYouTube { expected_revs: Some((l, s)), .. }
                if (l, s) == (l_a_adv, s_a_adv)
        ));
        assert!(!controller.handle_dial_stop_event_for_test(&ev_del_stale_adv));
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_stop()
        );
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        driver.project_youtube(&prepared.screen);
        let get_b_running_2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(get_b_running_2.contains("<state>running</state>"));
        let del_b_proj = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!("DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
        ));
        assert!(del_b_proj.starts_with("HTTP/1.1 200"));
        let ev_del_b_proj = events.try_recv().unwrap();
        assert!(matches!(
            ev_del_b_proj,
            crate::dial::DialEvent::StopYouTube { expected_revs: Some((l, s)), .. }
                if (l, s) == (l_b_unproj, s_b_unproj)
        ));
        assert!(controller.handle_dial_stop_event_for_test(&ev_del_b_proj));
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        driver.project_youtube(&prepared.screen);

        // 4D. Delegate 20 Blocker #3: identical DIAL POST A retry after local B commits at (L+1, S)
        // must queue a fresh event at (L+1, S) and survive project_youtube for B (for BOTH pending
        // A and already-completed A via launched_at_revs), while immediate duplicate at (L+1, S) dedupes.
        let post_retry_1 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_retry_1.starts_with("HTTP/1.1 201"));
        let _ev_retry_stale = events.try_recv().unwrap();
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_retry_b, s_retry_b) = (youtube.launch_revision(), youtube.stop_revision());
        let post_retry_2 = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_retry_2.starts_with("HTTP/1.1 200"));
        let ev_retry_fresh = events
            .try_recv()
            .expect("identical DIAL POST retry after same-stop local launch must emit a fresh LaunchYouTube event");
        assert!(matches!(
            ev_retry_fresh,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((l, s)), .. }
                if l == l_retry_b && s == s_retry_b
        ));
        let post_retry_dup = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_retry_dup.starts_with("HTTP/1.1 200"));
        assert!(events.try_recv().is_err());
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_retry_fresh),
            "identical DIAL retry accepted at B's (L+1, S) must survive project_youtube for B"
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_retry_fresh, || ())
                .is_some()
        );

        // Part 4D-2: COMPLETED A (`launched_at_revs`) -> local B at (L+1, S) -> identical POST A retry
        // must re-queue against B's (L+1, S) and survive project_youtube for B.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        let post_done_a = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_done_a.starts_with("HTTP/1.1 201"));
        let ev_done_a = events.try_recv().unwrap();
        let (url_done_a, revs_done_a) = match ev_done_a {
            crate::dial::DialEvent::LaunchYouTube {
                ref url,
                expected_revs: Some(revs),
                ..
            } => (url.clone(), revs),
            _ => panic!("expected LaunchYouTube for completed A"),
        };
        let handle_done_a = crate::youtube_lounge::YouTubeLounge::dispatch_dial_launch(
            ev_done_a.clone(),
            crate::dial::parse_launch_params(&url_done_a),
            revs_done_a,
            controller.tokio_rt.handle(),
            &youtube,
            &yt_player,
            &controller.dial,
            controller.stop_competing_media_callback(),
            Arc::new(|| {}),
        );
        controller.tokio_rt.block_on(handle_done_a).unwrap();
        assert!(
            !controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .has_pending_launch()
        );
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let (l_b_done, s_b_done) = (youtube.launch_revision(), youtube.stop_revision());
        assert!(l_b_done > revs_done_a.0 && s_b_done == revs_done_a.1);
        let post_done_retry = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_done_retry.starts_with("HTTP/1.1 200"));
        let ev_done_retry = events
            .try_recv()
            .expect("identical POST retry after completed A + same-stop local B must queue fresh LaunchYouTube");
        assert!(matches!(
            ev_done_retry,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((l, s)), .. }
                if (l, s) == (l_b_done, s_b_done)
        ));
        let post_done_dup = controller.tokio_rt.block_on(send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        ));
        assert!(post_done_dup.starts_with("HTTP/1.1 200"));
        assert!(events.try_recv().is_err());
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .event_is_current(&ev_done_retry)
        );
        assert!(
            controller
                .dial
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_done_retry, || ())
                .is_some()
        );

        // 5. Finding #5 + Blocker #4:
        // (5a) sync_native_youtube_fast must not mark B's Paused control consumed before
        // project_youtube commits B on YouTubePlayer, and B must start paused upon commit.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        crate::quack_bridge::media::reset_native_youtube_ui_sync_for_test();

        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let (l_a_sync, s_a_sync) = (youtube.launch_revision(), youtube.stop_revision());
        let c_a_sync = youtube.control_revision();
        let k_a_sync = youtube.seek_revision();
        driver.project_youtube(&prepared.screen);
        driver.sync_native_youtube_fast(&prepared.screen);
        assert!(!yt_player.is_paused_for_test());
        assert_eq!(
            crate::quack_bridge::media::native_youtube_controls_snapshot_for_test(),
            (
                Some(YouTubeStatus::Playing),
                c_a_sync,
                k_a_sync,
                Some((l_a_sync, s_a_sync)),
            )
        );

        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let _ = youtube.control("pause", None).unwrap();
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Paused);

        // Fast sync runs BEFORE project_youtube: must not pause A AND must not consume B's pause in st.controls.
        driver.sync_native_youtube_fast(&prepared.screen);
        assert!(
            !yt_player.is_paused_for_test(),
            "fast sync before B commits on YouTubePlayer must not pause previous helper A"
        );
        assert_eq!(
            crate::quack_bridge::media::native_youtube_controls_snapshot_for_test(),
            (
                Some(YouTubeStatus::Playing),
                c_a_sync,
                k_a_sync,
                Some((l_a_sync, s_a_sync)),
            ),
            "fast sync must not advance st.controls past A before B commits on YouTubePlayer"
        );

        // Now project_youtube commits B: YouTubePlayer must immediately inherit st.paused = true.
        driver.project_youtube(&prepared.screen);
        assert!(
            yt_player.is_paused_for_test(),
            "committing B after deferred Paused control must start B with st.paused = true"
        );
        driver.sync_native_youtube_fast(&prepared.screen);
        assert!(yt_player.is_paused_for_test());

        // (5b) End-to-end fast sync vs stale helper paused event and Lounge pause -> Touch resume.
        let cmd_rx = yt_player.install_mock_child_for_test();
        let _ = cmd_rx.try_iter().count();
        let _ = youtube.control("resume", None).unwrap();
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!yt_player.is_paused_for_test());

        let _ = youtube.control("pause", None).unwrap();
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        let _ = youtube.control("resume", None).unwrap();
        // Earlier helper `paused` arrives right before next fast sync: must not overwrite Playing!
        yt_player.inject_helper_state_for_test("paused");
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!yt_player.is_paused_for_test());

        // Lounge pauses directly (`pause_for_revisions`) then Touch resumes BEFORE fast sync runs:
        // st.controls cached status was `Playing`, yet control_rev changed so fast sync must still send `resume\n`.
        let (_pb, l_cur, s_cur, c_lounge_p, _) =
            youtube.control_with_all_revisions("pause", None).unwrap();
        assert!(yt_player.pause_for_revisions(l_cur, s_cur, c_lounge_p));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        assert!(yt_player.is_paused_for_test());
        let _ = youtube.control("resume", None).unwrap();
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!yt_player.is_paused_for_test());

        // Actual Lounge SeekTo clamping (Delegate 21 Finding #4) + Pause -> Touch Resume end-to-end:
        assert_eq!(youtube.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(youtube.playback_state().duration_secs, 1800);
        let stop_cb_5b = controller.stop_competing_media_callback();
        let seek_res = controller.tokio_rt.block_on(
            crate::youtube_lounge::apply_lounge_command(
                quack_agent::youtube::YouTubeLoungeCommand::SeekTo {
                    position_secs: 2400,
                },
                &youtube,
                Some(&yt_player),
                Some(&controller.dial),
                &*stop_cb_5b,
                &|| {},
            ),
        );
        assert_eq!(seek_res, Some(true));
        assert_eq!(youtube.playback_state().position_secs, 1800);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("seek 1800\n"));
        driver.sync_native_youtube_fast(&prepared.screen);
        assert!(
            cmd_rx.try_recv().is_err(),
            "fast sync must not send duplicate seek after clamped Lounge seek"
        );

        let pause_res = controller.tokio_rt.block_on(
            crate::youtube_lounge::apply_lounge_command(
                quack_agent::youtube::YouTubeLoungeCommand::Pause,
                &youtube,
                Some(&yt_player),
                Some(&controller.dial),
                &*stop_cb_5b,
                &|| {},
            ),
        );
        assert_eq!(pause_res, Some(true));
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("pause\n"));
        assert!(yt_player.is_paused_for_test());
        controller.invoke_touch("youtube.control", json!({ "action": "resume" }));
        controller.flush_touch_queue();
        driver.sync_native_youtube_fast(&prepared.screen);
        assert_eq!(cmd_rx.try_recv().as_deref(), Ok("resume\n"));
        assert!(!yt_player.is_paused_for_test());

        crate::quack_bridge::media::reset_native_youtube_ui_sync_for_test();
        yt_player.shutdown();
        drop(driver);
        drop(yt_player);
        innertube_task.abort();
        player_gate.notify_waiters();
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        drop(_yt_test_guard);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_project_youtube_never_silences_newer_sound_ambient_or_music() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
            MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
            MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::state::{SoundPackEntry, SoundTake};
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};

        struct NativeMockMusicProvider;

        #[async_trait::async_trait]
        impl MusicProvider for NativeMockMusicProvider {
            fn id(&self) -> &str {
                "mock_native"
            }

            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }

            fn display_name(&self) -> &str {
                "Mock Native"
            }

            fn priority(&self) -> u8 {
                1
            }

            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }

            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }

            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }

            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: "track-native-stale".into(),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(120_000),
                    cover_url: None,
                    play_uri: "mock://track".into(),
                }])
            }

            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some("http://192.0.2.10/song.ogg".into()),
                })
            }

            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }

            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }

            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-stale-project-yt-teardown-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rt_dir = dir.join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(NativeMockMusicProvider)],
            accounts,
            Some("mock_native".into()),
            None,
        ));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(music);
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();
        controller.runtime.ctx.sounds.register_pack(SoundPackEntry {
            id: "bell".into(),
            subject: "bell".into(),
            title: "Bell".into(),
            titles: std::collections::BTreeMap::new(),
            qualifier: None,
            visual_path: "packs/bell/cover.jpg".into(),
            images: vec![],
            takes: vec![SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: std::collections::BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            generated: false,
            pinned: false,
            ..Default::default()
        });

        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // Sub-case A: Newer `sounds.play` commits after `project_youtube` sampled revisions.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let ctrl_a = Arc::clone(&controller);
        driver.set_before_youtube_launch_teardown_hook_for_test(move || {
            let res = ctrl_a.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "sounds.play",
                json!({ "subject": "bell" }),
            );
            assert!(res.ok, "{:?}", res.output);
        });
        driver.project_youtube(&prepared.screen);
        assert!(
            controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing),
            "stale project_youtube must not close newer Sound Pack"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "sounds");
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                .ok
        );
        driver.project_youtube(&prepared.screen);

        // Sub-case B: Newer `sounds.ambient` commits after `project_youtube` sampled revisions.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let ctrl_b = Arc::clone(&controller);
        driver.set_before_youtube_launch_teardown_hook_for_test(move || {
            let res = ctrl_b.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "sounds.ambient",
                json!({ "sound": "rain" }),
            );
            assert!(res.ok, "{:?}", res.output);
        });
        driver.project_youtube(&prepared.screen);
        assert!(
            controller.runtime.ctx.ambient.state().active,
            "stale project_youtube must not stop newer Ambient loop"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                .ok
        );
        driver.project_youtube(&prepared.screen);

        // Sub-case C1 (Delegate 25 Finding #2): Mid-tool `music.play` paused inside `local_play_hook`
        // while `before_youtube_launch_teardown_hook` lets `project_youtube` resume and re-check L2;
        // because `music.play` committed `now_playing` + `youtube.stop` atomically, `project_youtube`
        // sees the new YouTube stop revision and skips teardown even mid-call.
        let (c1_visible_tx, c1_visible_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (c1_release_tx, c1_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let c1_visible_slot = std::sync::Mutex::new(Some(c1_visible_tx));
        let c1_release_slot = std::sync::Mutex::new(Some(c1_release_rx));
        controller.runtime.ctx.music.attach_local_play_hook(Arc::new(move |_| {
            if let Some(tx) = c1_visible_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = c1_release_slot.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("c1 release timed out");
            }
            Ok(())
        }));
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let ctrl_c1 = Arc::clone(&controller);
        let (c1_handle_tx, c1_handle_rx) = std::sync::mpsc::sync_channel(1);
        driver.set_before_youtube_launch_teardown_hook_for_test(move || {
            let h = std::thread::spawn(move || {
                ctrl_c1.invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "music.play",
                    json!({ "query": "chill beats" }),
                )
            });
            c1_visible_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("mid-call music.play did not reach local_play_hook");
            c1_handle_tx.send(h).unwrap();
        });
        driver.project_youtube(&prepared.screen);
        let music_c1_thread = c1_handle_rx.recv().unwrap();
        // Before `local_play_hook` finishes, YouTube must STILL be Playing and ticking
        // `project_music` must not preempt YouTube prematurely (Finding #4).
        driver.project_music(&prepared.screen);
        assert_eq!(
            youtube.playback_state().status,
            YouTubeStatus::Playing,
            "YouTube must remain Playing before music.play local_play_hook finishes"
        );
        assert!(
            controller.runtime.ctx.music.now_playing().playing,
            "mid-call music.play must remain playing across project_youtube"
        );
        c1_release_tx.send(()).unwrap();
        let res_c1 = music_c1_thread.join().unwrap();
        assert!(res_c1.ok, "{:?}", res_c1.output);
        assert!(
            controller.runtime.ctx.music.now_playing().playing,
            "mid-call music.play must remain playing after handoff commits"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "airplay");
        driver.project_music(&prepared.screen);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);

        // Sub-case C1b: Direct `project_youtube` starting while `music.play` is mid-hook
        // (`ready_playback_session_epoch() == None`) must NOT kill the in-flight `music.play`.
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                .ok
        );
        driver.project_music(&prepared.screen);
        driver.project_youtube(&prepared.screen);
        let (c1b_visible_tx, c1b_visible_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (c1b_release_tx, c1b_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let c1b_visible_slot = std::sync::Mutex::new(Some(c1b_visible_tx));
        let c1b_release_slot = std::sync::Mutex::new(Some(c1b_release_rx));
        controller.runtime.ctx.music.attach_local_play_hook(Arc::new(move |_| {
            if let Some(tx) = c1b_visible_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = c1b_release_slot.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("c1b release timed out");
            }
            Ok(())
        }));
        let ctrl_c1b = Arc::clone(&controller);
        let music_c1b_thread = std::thread::spawn(move || {
            ctrl_c1b.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "chill beats" }),
            )
        });
        c1b_visible_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("music.play did not reach local_play_hook");
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        c1b_release_tx.send(()).unwrap();
        let res_c1b = music_c1b_thread.join().unwrap();
        assert!(res_c1b.ok, "{:?}", res_c1b.output);
        assert!(controller.runtime.ctx.music.now_playing().playing);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Idle);

        // Sub-case C2 (Delegate 25 Finding #2): Direct receiver `ingest_receiver_state` commits
        // AFTER `project_youtube` sampled `playback_session_epoch` + YouTube revisions, leaving
        // YouTube `(launch_rev, stop_rev)` strictly constant. `stop_local_if_epoch` must preserve it.
        controller.runtime.ctx.music.attach_local_play_hook(Arc::new(|_| Ok(())));
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                .ok
        );
        driver.project_music(&prepared.screen);
        driver.project_youtube(&prepared.screen);
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkLullaby02"), None))
            .unwrap();
        let stop_rev_c2 = youtube.stop_revision();
        let ctrl_c2 = Arc::clone(&controller);
        driver.set_before_youtube_launch_teardown_hook_for_test(move || {
            ctrl_c2.runtime.ctx.music.ingest_receiver_state(
                "spotify_connect",
                MusicProviderKind::Spotify,
                "Spotify",
                "Receiver Direct",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
        });
        driver.project_youtube(&prepared.screen);
        assert_eq!(youtube.stop_revision(), stop_rev_c2);
        assert!(
            controller.runtime.ctx.music.now_playing().playing,
            "stale project_youtube holding matching YouTube revisions must not stop newer receiver epoch"
        );

        drop(driver);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_music_play_ui_stop_now_preserves_queued_touch_youtube_followup() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
            MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
            MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};

        struct NativeMockMusicProvider;

        #[async_trait::async_trait]
        impl MusicProvider for NativeMockMusicProvider {
            fn id(&self) -> &str {
                "mock_native"
            }

            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }

            fn display_name(&self) -> &str {
                "Mock Native"
            }

            fn priority(&self) -> u8 {
                1
            }

            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }

            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }

            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }

            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: "track-native-1".into(),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(120_000),
                    cover_url: None,
                    play_uri: "mock://track".into(),
                }])
            }

            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some("http://192.0.2.10/lullaby.ogg".into()),
                })
            }

            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }

            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }

            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-touch-music-ui-stop-fifo-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rt_dir = dir.join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(NativeMockMusicProvider)],
            accounts,
            Some("mock_native".into()),
            None,
        ));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(music);
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // Part 1: Full touch `music.play` + queued touch `youtube.play`, with same-provider update
        // arriving mid-session + UI `project_music` reconciliation while `local_play_hook` pauses.
        let (music_visible_tx, music_visible_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (ui_reconciled_tx, ui_reconciled_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let music_visible_slot = std::sync::Mutex::new(Some(music_visible_tx));
        let ui_reconciled_slot = std::sync::Mutex::new(Some(ui_reconciled_rx));
        controller.runtime.ctx.music.attach_local_play_hook(Arc::new(move |_| {
            if let Some(tx) = music_visible_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = ui_reconciled_slot.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("ui reconcile release timed out");
            }
            Ok(())
        }));

        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let (stop_rev_before, ext_rev_before) = youtube.stop_revisions();

        let release_worker = controller.pause_touch_worker_for_test();
        controller.invoke_touch("music.play", json!({ "query": "lullaby" }));
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkLullaby02" }));
        release_worker.notify_one();

        music_visible_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("touch music.play did not reach local_play_hook");
        let ep1 = controller.runtime.ctx.music.playback_session_epoch();
        assert!(
            controller
                .runtime
                .ctx
                .music
                .is_touch_fifo_session_epoch(ep1),
            "touch music.play must record touch FIFO provenance"
        );
        driver.project_music(&prepared.screen);
        // Before `local_play_hook` finishes, `music.play` must not preempt YouTube prematurely.
        assert_eq!(youtube.stop_revision(), stop_rev_before);
        assert_eq!(youtube.external_stop_revision(), ext_rev_before);

        ui_reconciled_tx.send(()).unwrap();
        controller.flush_touch_queue();

        assert_eq!(
            youtube.external_stop_revision(),
            ext_rev_before,
            "touch music.play + queued youtube.play handoff must NOT bump external_stop_revision"
        );
        assert_eq!(
            youtube.stop_revision(),
            stop_rev_before + 1,
            "touch music.play + queued youtube.play handoff must advance stop_revision by 1"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(
            youtube.playback_state().video_id.as_deref(),
            Some("qkLullaby02")
        );
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
        assert!(!controller.runtime.ctx.music.now_playing().playing);

        // Part 2 (Delegate 25 Finding #3): Direct UI `StopNow` path (no `music_youtube_stop`
        // record yet) after a same-provider Spotify `playing` / `position_correction` update
        // preserves `touch_fifo_session_epoch`, keeps `external_stop_revision` unchanged, and lets
        // the queued touch `youtube.play` commit cleanly.
        controller.runtime.ctx.music.attach_local_play_hook(Arc::new(|_| Ok(())));
        driver.project_music(&prepared.screen);
        driver.project_youtube(&prepared.screen);
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);

        let (_tr, disp2, _np2, own2) = controller
            .tokio_rt
            .block_on(quack_agent::youtube::scope_touch_fifo_stop(
                controller
                    .runtime
                    .ctx
                    .music
                    .play_with_history_for_speaker_with_ownership(
                        "part2 song",
                        None,
                        None,
                        None,
                        None,
                    ),
            ))
            .unwrap();
        assert!(disp2.started);
        let ep2 = match own2 {
            quack_agent::music::MusicPlayOwnership::Owned { session_epoch, .. } => session_epoch,
            other => panic!("expected Owned, got {other:?}"),
        };
        assert!(controller.runtime.ctx.music.is_touch_fifo_session_epoch(ep2));
        // Same-provider Spotify playing & position_correction updates (epoch stays ep2).
        controller.runtime.ctx.music.ingest_receiver_state(
            "mock_native",
            MusicProviderKind::Spotify,
            "Mock Native",
            "part2 song",
            "Quack",
            None,
            None,
            true,
            1_000,
            Some(120_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        controller.runtime.ctx.music.ingest_receiver_state(
            "mock_native",
            MusicProviderKind::Spotify,
            "Mock Native",
            "part2 song",
            "Quack",
            None,
            None,
            true,
            12_000,
            Some(120_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        assert_eq!(controller.runtime.ctx.music.playback_session_epoch(), ep2);
        assert!(
            controller
                .runtime
                .ctx
                .music
                .is_touch_fifo_session_epoch(ep2),
            "same-provider updates without epoch bump must keep touch FIFO provenance"
        );

        let (s_before_2, ext_before_2) = youtube.stop_revisions();
        let release_worker_2 = controller.pause_touch_worker_for_test();
        controller.invoke_touch("youtube.play", json!({ "video_id": "qkLullaby02" }));

        driver.project_music(&prepared.screen);
        assert_eq!(
            youtube.stop_revision(),
            s_before_2 + 1,
            "UI StopNow must stop prior YouTube once"
        );
        assert_eq!(
            youtube.external_stop_revision(),
            ext_before_2,
            "UI StopNow after same-provider update must preserve external_stop_revision"
        );

        release_worker_2.notify_one();
        controller.flush_touch_queue();
        assert_eq!(
            youtube.playback_state().status,
            YouTubeStatus::Playing,
            "queued touch youtube.play must commit after touch-provenance UI StopNow"
        );
        assert_eq!(
            youtube.playback_state().video_id.as_deref(),
            Some("qkLullaby02")
        );
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");

        drop(driver);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn airplay_versioned_stop_queue_and_stale_music_projection_preserve_replacement_airplay() {
        use crate::alarms::Alarms;
        use crate::core::{Core, CoreConfig, Deps, UiEvent};
        use crate::timers::Timers;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
            MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
            MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};

        struct LocalMockProvider;

        #[async_trait::async_trait]
        impl MusicProvider for LocalMockProvider {
            fn id(&self) -> &str {
                "mock_spotify"
            }
            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }
            fn display_name(&self) -> &str {
                "Spotify"
            }
            fn priority(&self) -> u8 {
                1
            }
            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }
            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }
            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }
            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: format!("t-{query}"),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(180_000),
                    cover_url: None,
                    play_uri: "mock://track".into(),
                }])
            }
            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some("http://192.0.2.10/song.ogg".into()),
                })
            }
            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }
            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }
            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-airplay-versioned-stop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rt_dir = dir.join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(LocalMockProvider)],
            accounts,
            Some("mock_spotify".into()),
            None,
        ));
        music.attach_local_play_hook(Arc::new(|_| Ok(())));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(Arc::clone(&music));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver =
            QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx.clone());
        driver.sync_now(&prepared.screen);

        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio.player(),
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&controller),
            core_tx,
        );

        // Part A (Finding #1): Real bridge queue drain -> Core handles AirPlay B replacing AirPlay A.
        let mut ap1 = crate::airplay::NowPlaying::default();
        ap1.source = "Phone A".into();
        ap1.title = "Song A".into();
        ap1.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap1.clone())));
        let seq1 = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq1 > 0);
        driver.project_music(&prepared.screen);

        // YouTube launches; `project_youtube` tears down AirPlay A and pushes `Stop` to
        // `pending_external_controls`.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);

        // Replacement AirPlay B arrives BEFORE `project_music` drains `pending_external_controls`
        // and BEFORE Core handles the queued events.
        let mut ap2 = crate::airplay::NowPlaying::default();
        ap2.source = "Phone B".into();
        ap2.title = "Song B".into();
        ap2.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap2)));
        let seq2 = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq2 > seq1);

        driver.project_music(&prepared.screen);
        let drained_events: Vec<_> = core_rx.try_iter().collect();
        let drained_count = drained_events.len();
        assert!(
            !drained_events.iter().any(|ev| matches!(
                ev,
                CoreEvent::Ui(UiEvent::MusicTransport {
                    target,
                    action: MusicTransportAction::Stop,
                }) if target == "airplay"
            )),
            "bridge must never emit bare MusicTransport(airplay, Stop) when session_seq is known (count={drained_count})"
        );
        assert!(
            drained_events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(s)) if *s == seq1)),
            "expected versioned AirPlayStopIfSeq({seq1}) in {drained_count} drained events"
        );
        for ev in drained_events {
            core.handle(ev);
        }
        assert_eq!(
            controller
                .airplay_music
                .lock()
                .unwrap()
                .as_ref()
                .map(|n| n.title.as_str()),
            Some("Song B"),
            "replacement AirPlay B must stay active in Core and controller after versioned stops drain"
        );
        assert_eq!(music.now_playing().title, "Song B");

        // Part B1 (Finding #2): Stale `project_music` paused at `before_music_reconcile_stop_hook`
        // while AirPlay A was snapshotted, then AirPlay B replaces A via `set_airplay_music_with_seq`.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        controller.set_airplay_music(Some(ap1.clone()));
        let seq_a = controller.airplay_session_seq.load(Ordering::Acquire);
        driver.project_music(&prepared.screen);

        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Local Race",
            "Artist",
            None,
            None,
            true,
            0,
            Some(180_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        let ctrl_hook = Arc::clone(&controller);
        let mut ap_b = crate::airplay::NowPlaying::default();
        ap_b.source = "Phone C".into();
        ap_b.title = "Song C".into();
        ap_b.set_playing(true);
        let seq_c = seq_a + 1;
        driver.set_before_music_reconcile_stop_hook_for_test(move || {
            ctrl_hook.set_airplay_music_with_seq(Some(ap_b), seq_c);
        });
        let _ = core_rx.try_iter().count();
        driver.project_music(&prepared.screen);
        let events_b1: Vec<_> = core_rx.try_iter().collect();
        let events_b1_count = events_b1.len();
        assert!(
            !events_b1
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(s)) if *s == seq_c)),
            "stale project_music must never emit AirPlayStopIfSeq({seq_c}) for replacement AirPlay C (count={events_b1_count})"
        );
        assert_eq!(
            controller
                .airplay_music
                .lock()
                .unwrap()
                .as_ref()
                .map(|n| n.title.as_str()),
            Some("Song C")
        );
        assert_eq!(music.now_playing().title, "Song C");

        // Part B2 (Finding #2): Lagging `set_airplay_music_with_seq(Some(ap1), seq_c)` after
        // seq_c is cleared by YouTube launch cannot republish the cleared session into `MusicService`.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(controller.airplay_music.lock().unwrap().is_none());
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);

        controller.set_airplay_music_with_seq(Some(ap1.clone()), seq_c);
        assert!(
            controller.airplay_music.lock().unwrap().is_none(),
            "lagging publication at cleared seq {seq_c} must not restore airplay_music"
        );
        assert!(
            !music.now_playing().playing && !music.now_playing().paused,
            "lagging publication at cleared seq {seq_c} must not republish MusicService::external_session"
        );

        drop(driver);
        drop(core);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn airplay_retry_ui_gate_and_versioned_transport_and_mirror_controls() {
        use crate::alarms::Alarms;
        use crate::core::{Core, CoreConfig, Deps, UiEvent};
        use crate::timers::Timers;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
            MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
            MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::youtube::{YouTubeService, YouTubeStatus, YouTubeViewerBackend};

        struct LocalRetryMockProvider;
        #[async_trait::async_trait]
        impl MusicProvider for LocalRetryMockProvider {
            fn id(&self) -> &str {
                "mock_spotify"
            }
            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }
            fn display_name(&self) -> &str {
                "Spotify"
            }
            fn priority(&self) -> u8 {
                1
            }
            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }
            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }
            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }
            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: format!("id-{query}"),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(120_000),
                    cover_url: None,
                    play_uri: "mock://track".into(),
                }])
            }
            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some("http://192.0.2.10/song.ogg".into()),
                })
            }
            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }
            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }
            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-airplay-retry-controls-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rt_dir = dir.join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(LocalRetryMockProvider)],
            accounts,
            Some("mock_spotify".into()),
            None,
        ));
        music.attach_local_play_hook(Arc::new(|_| Ok(())));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(Arc::clone(&music));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver =
            QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx.clone());
        driver.sync_now(&prepared.screen);

        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio.player(),
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&controller),
            core_tx,
        );

        // Part D first (Core & controller seq in 1:1 lockstep): Versioned `AirPlayTransportIfSeq`
        // (Pause/Next) and `MirrorStopIfSeq` across `driver -> core` drop stale events after
        // replacement AirPlay / Mirror arrives.
        let mut ap_d1 = crate::airplay::NowPlaying::default();
        ap_d1.source = "Phone D1".into();
        ap_d1.title = "Song D1".into();
        ap_d1.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap_d1)));
        let seq_d1 = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq_d1 > 0);
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Pause, None))
            .unwrap();
        controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Next, None))
            .unwrap();
        driver.project_music(&prepared.screen);
        let transport_events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            !transport_events.iter().any(|ev| matches!(
                ev,
                CoreEvent::Ui(UiEvent::MusicTransport { target, .. }) if target == "airplay"
            )),
            "bridge must never emit bare MusicTransport(airplay, ...) when session_seq is known"
        );
        assert!(transport_events.iter().any(|ev| matches!(
            ev,
            CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
                expected_seq,
                action: MusicTransportAction::Pause,
            }) if *expected_seq == seq_d1
        )));
        assert!(transport_events.iter().any(|ev| matches!(
            ev,
            CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
                expected_seq,
                action: MusicTransportAction::Next,
            }) if *expected_seq == seq_d1
        )));

        let mut ap_d2 = crate::airplay::NowPlaying::default();
        ap_d2.source = "Phone D2".into();
        ap_d2.title = "Song D2".into();
        ap_d2.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap_d2)));
        let seq_d2 = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq_d2 > seq_d1);

        core.airplay_transport_log.clear();
        for ev in transport_events {
            core.handle(ev);
        }
        assert!(
            core.airplay_transport_log.is_empty(),
            "stale versioned Pause/Next from seq {seq_d1} must not hit replacement AirPlay {seq_d2}"
        );
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Gone));
        driver.project_music(&prepared.screen);

        // Mirror versioning: Mirror A -> YouTube queues MirrorStopIfSeq(m_seq1) -> Mirror B replaces A.
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad D1".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            1,
        )));
        let m_seq_d1 = controller.airplay_mirror_seq();
        assert!(m_seq_d1 > 0);
        Screen::set_mirror(&prepared.screen, true, "iPad D1", 1280, 720);
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        let mirror_events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            !mirror_events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::MirrorStop))),
            "bridge must emit MirrorStopIfSeq instead of bare MirrorStop when mirror seq is known"
        );
        assert!(
            mirror_events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::MirrorStopIfSeq(s)) if *s == m_seq_d1)),
            "bridge must emit MirrorStopIfSeq({m_seq_d1})"
        );

        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad D2".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            2,
        )));
        let m_seq_d2 = controller.airplay_mirror_seq();
        assert!(m_seq_d2 > m_seq_d1);
        for ev in mirror_events {
            core.handle(ev);
        }
        assert_eq!(
            controller.airplay_mirror_seq(),
            m_seq_d2,
            "stale MirrorStopIfSeq({m_seq_d1}) must not tear down replacement Mirror({m_seq_d2})"
        );
        assert_eq!(
            core.airplay_mirror_session.as_ref().map(|(s, _)| s.as_str()),
            Some("iPad D2")
        );
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(None, 0)));
        Screen::set_mirror(&prepared.screen, false, "", 0, 0);
        driver.project_music(&prepared.screen);

        // Part C (Finding #2): Music sampled BEFORE AirPlay, `!local_music_active` gates AirPlay UI
        // entry, and skipped/missed AirPlay teardown on Tick 1 retries on Tick 2 while starting with
        // `last_airplay_audio_active == false` without ever closing Ambient or switching to `"airplay"`.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        let mut ap_retry = crate::airplay::NowPlaying::default();
        ap_retry.source = "Phone Retry".into();
        ap_retry.title = "Retry Song".into();
        ap_retry.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap_retry.clone())));
        let seq_retry_base = controller.airplay_session_seq.load(Ordering::Acquire);
        Screen::set_page(&prepared.screen, "music");
        let _ = core_rx.try_iter().count();

        // Start local Spotify while hooking Tick 1 `before_music_reconcile_stop_hook` to inject
        // a higher `airplay_session_seq` WITHOUT calling `stop_local_music`, forcing Tick 1's
        // `cur_seq == sampled_airplay_seq` check to skip clearing AirPlay cleanly while
        // `last_airplay_audio_active` starts `false`.
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Local Music Retry",
            "Artist",
            None,
            None,
            true,
            0,
            Some(120_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        let ctrl_skew = Arc::clone(&controller);
        let ap_skew = ap_retry.clone();
        let seq_skew = seq_retry_base + 1;
        driver.before_music_reconcile_stop_hook = Some(Box::new(move || {
            *ctrl_skew.airplay_music.lock().unwrap() = Some(ap_skew);
            ctrl_skew
                .airplay_session_seq
                .store(seq_skew, Ordering::Release);
        }));
        assert!(
            !driver.last_airplay_audio_active,
            "Part C Tick 1 must enter with last_airplay_audio_active == false"
        );
        driver.project_music(&prepared.screen);
        assert!(
            controller.airplay_music.lock().unwrap().is_some(),
            "Tick 1 should observe skipped clear due to injected seq skew"
        );
        assert_eq!(
            prepared.screen.get_page(),
            "music",
            "Tick 1 must NOT switch to airplay while local music is active"
        );
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);
        let _ = core_rx.try_iter().count();

        // Tick 2 (`local_just_started == false`, `local_music_active == true`,
        // `last_airplay_audio_active == false`) MUST retry AirPlay teardown, emit
        // `AirPlayStopIfSeq(seq_skew)`, keep `screen.get_page() == "music"`, and keep Ambient intact.
        assert!(
            !driver.last_airplay_audio_active,
            "Part C Tick 2 must enter with last_airplay_audio_active == false"
        );
        driver.project_music(&prepared.screen);
        assert!(
            controller.airplay_music.lock().unwrap().is_none(),
            "Tick 2 must retry and clear lingering airplay_music while local music is current"
        );
        assert_eq!(prepared.screen.get_page(), "music");
        assert!(
            controller.runtime.ctx.ambient.state().active,
            "AirPlay UI entry must not fire over active local music"
        );
        assert!(
            core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(s)) if s == seq_skew)),
            "Tick 2 retry must emit AirPlayStopIfSeq(seq_skew)"
        );
        let _ = controller.runtime.ctx.ambient.stop();
        controller.stop_local_music();
        driver.project_music(&prepared.screen);

        drop(driver);
        drop(core);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_stop_now_holds_music_lock_and_failed_native_music_start_preserves_media() {
        use crate::core::UiEvent;
        use crate::dial::{DialConfig, DialRevisionSource, DialServer};
        use crate::music::NativeAudioPlayer;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
            MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
            MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::state::{SoundPackEntry, SoundTake};
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};
        use std::collections::BTreeMap;
        use std::net::Ipv4Addr;

        struct BadUrlMockProvider;

        #[async_trait::async_trait]
        impl MusicProvider for BadUrlMockProvider {
            fn id(&self) -> &str {
                "mock_native"
            }
            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }
            fn display_name(&self) -> &str {
                "Spotify"
            }
            fn priority(&self) -> u8 {
                1
            }
            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }
            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }
            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }
            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: format!("id-{query}"),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(120_000),
                    cover_url: None,
                    play_uri: "mock://track".into(),
                }])
            }
            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some("http://127.0.0.1/blocked.ogg".into()),
                })
            }
            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }
            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }
            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "quack-stopnow-lock-and-native-fail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rt_dir = dir.join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(BadUrlMockProvider)],
            accounts,
            Some("mock_native".into()),
            None,
        ));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(Arc::clone(&music));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();
        controller.runtime.ctx.sounds.register_pack(SoundPackEntry {
            id: "bell".into(),
            subject: "bell".into(),
            title: "Bell".into(),
            titles: BTreeMap::new(),
            qualifier: None,
            visual_path: "packs/bell/cover.jpg".into(),
            images: vec![],
            takes: vec![SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            generated: false,
            pinned: false,
            ..Default::default()
        });

        let rev_src: DialRevisionSource = Arc::new({
            let yt = Arc::clone(&youtube);
            move || (yt.launch_revision(), yt.stop_revision())
        });
        let (dial, _dial_rx) = controller
            .tokio_rt
            .block_on(DialServer::start_with_revisions(
                DialConfig {
                    friendly_name: "Quack".into(),
                    uuid: "33333333-3333-4333-8333-333333333333".into(),
                    lan_ip: Ipv4Addr::LOCALHOST,
                    port: 0,
                },
                tokio::sync::watch::channel(true).1,
                Some(rev_src),
            ))
            .unwrap();
        dial.mark_youtube_running("qkDuckSng01");
        let dial_addr = dial.local_addr();
        *controller.dial.lock().unwrap() = Some(dial);

        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
        driver.sync_now(&prepared.screen);

        // Part A (Finding #3 Part 2): `stop_youtube_receiver_if_music_current` checks music epoch/fence
        // INSIDE `DialServer::state -> music.now_playing`, so a concurrent `music.control(stop)` that
        // advances `stop_fence_epoch` while `DialServer` waits at `before_commit_if_hook` prevents
        // YouTube stop, DIAL state clear, and Sounds/Ambient teardown cleanly; and when still current,
        // commit runs with BOTH `DialServer::state` and `music.now_playing` held.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
                .ok
        );
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);
        let _ = controller.runtime.ctx.settings.set_active_app("youtube");
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Track A",
            "Artist",
            None,
            None,
            true,
            0,
            Some(120_000),
            0,
            quack_agent::music::ClockConfidence::Exact,
            None,
        );
        let ep_a = music.playback_session_epoch();
        let fence_a = music.stop_fence_epoch();
        let yt_stop_before = youtube.stop_revision();

        let (before_dial_tx, before_dial_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_dial_tx, release_dial_rx) = std::sync::mpsc::sync_channel::<()>(1);
        controller
            .dial
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set_before_commit_if_hook(move || {
                before_dial_tx.send(()).unwrap();
                release_dial_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("before_commit_if release timed out");
            });
        let ctrl_stopnow = Arc::clone(&controller);
        let stopnow_thread = std::thread::spawn(move || {
            ctrl_stopnow.stop_youtube_receiver_if_music_current(ep_a, fence_a)
        });
        before_dial_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        // Concurrent `music.control(stop)` bumps `stop_fence_epoch` BEFORE `DialServer::state -> music.now_playing`.
        let _ = controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Stop, None))
            .unwrap();
        release_dial_tx.send(()).unwrap();
        assert_eq!(
            stopnow_thread.join().unwrap(),
            None,
            "stale StopNow must abort under DialServer::state -> music.now_playing after control(stop)"
        );
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(youtube.stop_revision(), yt_stop_before);
        assert!(controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing));
        assert!(controller.runtime.ctx.ambient.state().active);
        let get_after_stale_stopnow = controller.tokio_rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut client = tokio::net::TcpStream::connect(dial_addr).await.unwrap();
            client
                .write_all(
                    format!(
                        "GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        });
        assert!(
            get_after_stale_stopnow.contains("<state>running</state>"),
            "DIAL /apps/YouTube must remain <state>running</state> after stale StopNow aborts: {get_after_stale_stopnow}"
        );

        // Part A2 (Finding #5): Successful `stop_youtube_receiver_if_music_current` runs DIAL's
        // `on_clear_if_hook` while BOTH `DialServer::state` (`L3`) AND `music.now_playing` are
        // held continuously, and GET `/apps/YouTube` afterward reports `<state>stopped</state>`.
        let (cleared_tx, cleared_rx) = std::sync::mpsc::sync_channel::<(bool, bool)>(1);
        let ctrl_clear_hook = Arc::clone(&controller);
        controller
            .dial
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set_on_clear_if_hook(move |dial_locked| {
                let music_locked = ctrl_clear_hook.runtime.ctx.music.is_now_playing_locked();
                cleared_tx.send((dial_locked, music_locked)).unwrap();
            });
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Track A2",
            "Artist",
            None,
            None,
            true,
            0,
            Some(120_000),
            0,
            quack_agent::music::ClockConfidence::Exact,
            None,
        );
        let ep_a2 = music.playback_session_epoch();
        let fence_a2 = music.stop_fence_epoch();
        let stop_res_a2 = controller.stop_youtube_receiver_if_music_current(ep_a2, fence_a2);
        assert!(stop_res_a2.is_some(), "matching music epoch must stop YouTube and clear DIAL");
        let (dial_locked_on_clear, music_locked_on_clear) =
            cleared_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            dial_locked_on_clear && music_locked_on_clear,
            "DIAL clear must execute while BOTH DialServer::state ({dial_locked_on_clear}) and music.now_playing ({music_locked_on_clear}) stay locked"
        );
        let get_after_good_stopnow = controller.tokio_rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut client = tokio::net::TcpStream::connect(dial_addr).await.unwrap();
            client
                .write_all(
                    format!(
                        "GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        });
        assert!(
            get_after_good_stopnow.contains("<state>stopped</state>"),
            "DIAL /apps/YouTube must report <state>stopped</state> after committed StopNow: {get_after_good_stopnow}"
        );
        let _ = controller.stop_local_music();
        // Re-seed YouTube (with projection synced), then Sounds + YouTube + Ambient + active_app.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
                .ok
        );
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);
        let _ = controller.runtime.ctx.settings.set_active_app("youtube");
        let yt_stop_before = youtube.stop_revision();

        // Part B1 (Finding #4 end-to-end with real `NativeAudioPlayer::play_url`): bad URL fails
        // synchronously inside `local_play_hook` while `driver.project_music` also ticks mid-hook:
        // YouTube, Sounds, Ambient, and `active_app` all stay intact.
        let native = Arc::new(NativeAudioPlayer::new(audio.player()));
        let (hook_entered_tx, hook_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (hook_release_tx, hook_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let entered_slot = std::sync::Mutex::new(Some(hook_entered_tx));
        let release_slot = std::sync::Mutex::new(Some(hook_release_rx));
        let native_hook = Arc::clone(&native);
        music.attach_local_play_hook(Arc::new(move |url: &str| {
            if let Some(tx) = entered_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_slot.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("native hook release timed out");
            }
            native_hook.play_url(url)
        }));
        let ctrl_bad = Arc::clone(&controller);
        let bad_play = std::thread::spawn(move || {
            ctrl_bad.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "blocked" }),
            )
        });
        hook_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        driver.project_music(&prepared.screen);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        hook_release_tx.send(()).unwrap();
        let bad_res = bad_play.join().unwrap();
        assert!(!bad_res.ok, "NativeAudioPlayer bad URL must error: {:?}", bad_res.output);
        driver.project_music(&prepared.screen);
        assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(youtube.stop_revision(), yt_stop_before);
        assert!(controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing));
        assert!(controller.runtime.ctx.ambient.state().active);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
        assert!(!native.is_active());

        // Part B2 (Finding #4 vs AirPlay): Active AirPlay session stays active and zero
        // `AirPlayStopIfSeq` is emitted when failing `music.play` fails on `NativeAudioPlayer::play_url`.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        let mut ap = crate::airplay::NowPlaying::default();
        ap.source = "iPhone".into();
        ap.title = "AirPlay Safe".into();
        ap.set_playing(true);
        controller.set_airplay_music(Some(ap));
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();
        let (entered2_tx, entered2_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release2_tx, release2_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let entered2_slot = std::sync::Mutex::new(Some(entered2_tx));
        let release2_slot = std::sync::Mutex::new(Some(release2_rx));
        let native_hook2 = Arc::clone(&native);
        music.attach_local_play_hook(Arc::new(move |url: &str| {
            if let Some(tx) = entered2_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release2_slot.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("native2 release timed out");
            }
            native_hook2.play_url(url)
        }));
        let ctrl_bad2 = Arc::clone(&controller);
        let bad_play2 = std::thread::spawn(move || {
            ctrl_bad2.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "blocked-airplay" }),
            )
        });
        entered2_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        driver.project_music(&prepared.screen);
        release2_tx.send(()).unwrap();
        let bad_res2 = bad_play2.join().unwrap();
        assert!(!bad_res2.ok);
        driver.project_music(&prepared.screen);
        let ap_events: Vec<_> = core_rx.try_iter().collect();
        let ap_events_count = ap_events.len();
        assert!(
            !ap_events.iter().any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(_)))
                || matches!(
                    ev,
                    CoreEvent::Ui(UiEvent::MusicTransport {
                        target,
                        action: MusicTransportAction::Stop
                    }) if target == "airplay"
                )),
            "failed music.play must not emit AirPlay stop events (count={ap_events_count})"
        );
        assert_eq!(
            controller
                .airplay_music
                .lock()
                .unwrap()
                .as_ref()
                .map(|n| n.title.as_str()),
            Some("AirPlay Safe")
        );

        // Part B3 (Finding #1 bridge end-to-end): Real loopback HTTP 404 `/missing.wav` and 0-sample
        // `/empty.wav` through `NativeAudioPlayer::with_allow_loopback` fail inside `local_play_hook`
        // without silencing active YouTube, Sounds, Ambient (B3a) or AirPlay (B3b), or changing `active_app`.
        let mut empty_wav = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let w = hound::WavWriter::new(std::io::Cursor::new(&mut empty_wav), spec).unwrap();
            w.finalize().unwrap();
        }
        let srv_done = Arc::new(AtomicBool::new(false));
        let srv_done_t = Arc::clone(&srv_done);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            use std::io::{BufRead, Write};
            while !srv_done_t.load(Ordering::Acquire) {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if srv_done_t.load(Ordering::Acquire) {
                    break;
                }
                let mut reader = std::io::BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut hdr_line = String::new();
                while reader.read_line(&mut hdr_line).unwrap_or(0) > 0 {
                    if hdr_line.trim().is_empty() {
                        break;
                    }
                    hdr_line.clear();
                }
                if req_line.contains("/empty.wav") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        empty_wav.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&empty_wav);
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let native_loopback =
            Arc::new(NativeAudioPlayer::with_allow_loopback(audio.player(), true));
        let attempt = std::sync::atomic::AtomicUsize::new(0);
        let native_lb_hook = Arc::clone(&native_loopback);
        music.attach_local_play_hook(Arc::new(move |_| {
            let idx = attempt.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let target_url = if idx.is_multiple_of(2) {
                format!("http://{http_addr}/missing.wav")
            } else {
                format!("http://{http_addr}/empty.wav")
            };
            native_lb_hook.play_url(&target_url)
        }));

        // B3a: Preserve active Sounds + YouTube + Ambient + active_app.
        controller.set_airplay_music(None);
        driver.project_music(&prepared.screen);
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
                .ok
        );
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);
        let _ = controller.runtime.ctx.settings.set_active_app("youtube");
        let yt_stop_b3 = youtube.stop_revision();

        for query in ["b3a-missing-wav", "b3a-empty-wav"] {
            let res = controller.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": query }),
            );
            assert!(!res.ok, "{query}: failed loopback WAV must return error");
            driver.project_music(&prepared.screen);
            assert_eq!(youtube.playback_state().status, YouTubeStatus::Playing);
            assert_eq!(youtube.stop_revision(), yt_stop_b3);
            assert!(controller.runtime.ctx.sounds.active().is_some_and(|s| s.playing));
            assert!(controller.runtime.ctx.ambient.state().active);
            assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
            assert!(!native_loopback.is_active());
        }

        // B3b: Preserve active AirPlay + zero AirPlay stop events.
        let _ = controller.stop_youtube_receiver();
        driver.project_youtube(&prepared.screen);
        let mut ap_b3 = crate::airplay::NowPlaying::default();
        ap_b3.source = "iPhone B3".into();
        ap_b3.title = "AirPlay B3".into();
        ap_b3.set_playing(true);
        controller.set_airplay_music(Some(ap_b3));
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        for query in ["b3b-missing-wav", "b3b-empty-wav"] {
            let res = controller.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": query }),
            );
            assert!(!res.ok, "{query}: failed loopback WAV must return error");
            driver.project_music(&prepared.screen);
            assert_eq!(
                controller
                    .airplay_music
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|n| n.title.as_str()),
                Some("AirPlay B3")
            );
            assert!(!native_loopback.is_active());
        }
        let b3_events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            !b3_events.iter().any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(_)))
                || matches!(
                    ev,
                    CoreEvent::Ui(UiEvent::MusicTransport {
                        target,
                        action: MusicTransportAction::Stop
                    }) if target == "airplay"
                )),
            "failed HTTP 404/empty NativeAudioPlayer starts must not emit AirPlay stop events"
        );
        srv_done.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(http_addr);
        let _ = srv.join();

        drop(driver);
        drop(controller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_native_music_replacement_preserves_prior_track_metadata_and_pcm_via_production_hooks() {
        use crate::music::NativeAudioPlayer;
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, DiscoveryAdvertisement, MusicAccount,
            MusicAccountStore, MusicCapabilities, MusicError, MusicProvider, MusicProviderKind,
            MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::youtube::YouTubeService;
        use std::io::{BufRead, Write};

        let mut wav_tone = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_tone), spec).unwrap();
            for i in 0..240_000 {
                let s = ((i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 8_000.0)
                    as i16;
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let mut wav_empty = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let w = hound::WavWriter::new(std::io::Cursor::new(&mut wav_empty), spec).unwrap();
            w.finalize().unwrap();
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = listener.local_addr().unwrap();
        let srv_done = Arc::new(AtomicBool::new(false));
        let srv_done_t = Arc::clone(&srv_done);
        let (hung_release_tx, hung_release_rx) = std::sync::mpsc::sync_channel::<()>(2);
        let hung_release_rx = Arc::new(Mutex::new(hung_release_rx));
        let slow_entered_tx: Arc<Mutex<Option<std::sync::mpsc::SyncSender<()>>>> =
            Arc::new(Mutex::new(None));
        let slow_entered_tx_srv = Arc::clone(&slow_entered_tx);
        let (slow_release_tx, slow_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let slow_release_rx = Arc::new(Mutex::new(slow_release_rx));
        let srv = std::thread::spawn(move || {
            while !srv_done_t.load(Ordering::Acquire) {
                let Ok((s, _)) = listener.accept() else {
                    break;
                };
                if srv_done_t.load(Ordering::Acquire) {
                    break;
                }
                let wav_tone = wav_tone.clone();
                let wav_empty = wav_empty.clone();
                let hung_release_rx = Arc::clone(&hung_release_rx);
                let slow_entered_tx_srv = Arc::clone(&slow_entered_tx_srv);
                let slow_release_rx = Arc::clone(&slow_release_rx);
                std::thread::spawn(move || {
                    let mut s = s;
                    let mut reader = std::io::BufReader::new(s.try_clone().unwrap());
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line.trim().is_empty() {
                            break;
                        }
                        line.clear();
                    }
                    if req_line.contains("/track1.wav") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            wav_tone.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(&wav_tone);
                    } else if req_line.contains("/empty.wav") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            wav_empty.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(&wav_empty);
                    } else if req_line.contains("/hung.wav") {
                        let _ = hung_release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(2));
                        let _ = s.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else if req_line.contains("/slow_404.wav") {
                        if let Some(tx) = slow_entered_tx_srv.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = slow_release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(2));
                        let _ = s.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else {
                        let _ = s.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                });
            }
        });

        struct LoopbackWavProvider {
            http_addr: std::net::SocketAddr,
        }

        #[async_trait::async_trait]
        impl MusicProvider for LoopbackWavProvider {
            fn id(&self) -> &str {
                "mock_native"
            }
            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::Spotify
            }
            fn display_name(&self) -> &str {
                "Spotify"
            }
            fn priority(&self) -> u8 {
                1
            }
            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }
            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }
            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }
            async fn search(
                &self,
                query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: format!("id-{query}"),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: query.to_string(),
                    artist: "Quack".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(120_000),
                    cover_url: None,
                    play_uri: format!("mock://{query}"),
                }])
            }
            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                let path = if track.track_id.contains("track1") {
                    "/track1.wav"
                } else if track.track_id.contains("empty") {
                    "/empty.wav"
                } else if track.track_id.contains("hung") {
                    "/hung.wav"
                } else if track.track_id.contains("slow_404") {
                    "/slow_404.wav"
                } else {
                    "/missing.wav"
                };
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "native_audio".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: Some(format!("http://{}{}", self.http_addr, path)),
                })
            }
            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }
            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }
            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = dir.path().join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(LoopbackWavProvider { http_addr })],
            accounts,
            Some("mock_native".into()),
            None,
        ));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(youtube);
        runtime_cfg.music_service = Some(Arc::clone(&music));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let player = audio::Player::headless(48_000);
        player.set_silent_tap(true, 48_000 * 4);
        let native = Arc::new(NativeAudioPlayer::with_startup_timeout(
            player.clone(),
            true,
            Duration::from_millis(600),
        ));
        // Wire BOTH production hooks identically to production boot (`quack_bridge/mod.rs`).
        music.attach_local_control_hook(native.control_hook());
        let native_play = Arc::clone(&native);
        music.attach_local_play_hook(Arc::new(move |url| native_play.play_url(url)));

        // Start valid Track 1 through `music.play`.
        let ok_res = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "track1" }),
        );
        assert!(ok_res.ok, "{:?}", ok_res.output);
        assert!(native.is_active());
        assert_eq!(music.now_playing().title, "track1");
        assert!(music.now_playing().playing);
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "Track 1 must emit nonzero PCM"
        );

        // Failing Track 2 replacements (404, 0-sample WAV, timeout) via `music.play` must
        // preserve Track 1 metadata, active native slot, and live PCM output.
        for bad_query in ["missing", "empty", "hung"] {
            let bad_res = controller.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": bad_query }),
            );
            assert!(!bad_res.ok, "{bad_query} must fail music.play");
            assert!(
                native.is_active(),
                "{bad_query}: prior native Track 1 must remain active"
            );
            let np = music.now_playing();
            assert!(np.playing && !np.paused, "{bad_query}: metadata playing lost");
            assert_eq!(np.title, "track1");
            player.clear_tap();
            let _ = player.render_frames(960, 1);
            assert!(
                player.tap_snapshot().nonzero_frames > 0,
                "{bad_query}: Track 1 PCM must continue uninterrupted"
            );
        }
        let _ = hung_release_tx.send(());

        // Overlapping failed replacements `Track 1 -> B(slow_404) -> C(missing)` via production
        // `music.play` hooks must ALSO preserve Track 1 metadata, active native slot, and PCM.
        let (slow_ent_tx, slow_ent_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *slow_entered_tx.lock().unwrap() = Some(slow_ent_tx);
        let ctrl_b = Arc::clone(&controller);
        let t_b = std::thread::spawn(move || {
            ctrl_b.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "slow_404" }),
            )
        });
        slow_ent_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("B(slow_404) must enter HTTP startup inside NativeAudioPlayer::play_url");

        let ctrl_c = Arc::clone(&controller);
        let t_c = std::thread::spawn(move || {
            ctrl_c.invoke_sync(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "missing" }),
            )
        });
        let c_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while music.now_playing().title != "missing" {
            assert!(
                std::time::Instant::now() < c_deadline,
                "timed out waiting for C(missing) to commit provisional state"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        slow_release_tx.send(()).unwrap();
        assert!(!t_b.join().unwrap().ok, "B(slow_404) must fail music.play");
        assert!(!t_c.join().unwrap().ok, "C(missing) must fail music.play");

        assert!(
            native.is_active(),
            "A -> B(fail) -> C(fail): Track 1 must remain active"
        );
        let np_abc = music.now_playing();
        assert!(
            np_abc.playing && !np_abc.paused,
            "A -> B(fail) -> C(fail): Track 1 metadata playing lost: {np_abc:?}"
        );
        assert_eq!(np_abc.title, "track1");
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "A -> B(fail) -> C(fail): Track 1 PCM must continue uninterrupted"
        );

        // Subsequent Pause, Play, and Stop controls still govern preserved Track 1.
        let np_pause = controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Pause, None))
            .unwrap();
        assert!(np_pause.paused && !np_pause.playing);
        let _ = player.render_frames(960, 1);
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert_eq!(
            player.tap_snapshot().nonzero_frames,
            0,
            "Pause after failed replacement must mute preserved Track 1 PCM"
        );

        let np_play = controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Play, None))
            .unwrap();
        assert!(np_play.playing && !np_play.paused);
        let _ = player.render_frames(960, 1);
        player.clear_tap();
        let _ = player.render_frames(960, 1);
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "Play after Pause must resume preserved Track 1 PCM"
        );

        let np_stop = controller
            .tokio_rt
            .block_on(music.control(MusicTransportAction::Stop, None))
            .unwrap();
        assert!(!np_stop.playing && !np_stop.paused);
        assert!(!native.is_active());

        srv_done.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(http_addr);
        let _ = srv.join();
    }

    #[test]
    fn airplay_preempted_by_sounds_before_first_ui_tick_never_closes_sound_or_switches_page() {
        use crate::alarms::Alarms;
        use crate::core::{Core, CoreConfig, Deps, UiEvent};
        use crate::timers::Timers;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::state::{SoundPackEntry, SoundTake};
        use quack_agent::youtube::YouTubeService;
        use std::collections::BTreeMap;

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = dir.path().join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(youtube);
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();
        controller.runtime.ctx.sounds.register_pack(SoundPackEntry {
            id: "bell".into(),
            subject: "bell".into(),
            title: "Bell".into(),
            titles: BTreeMap::new(),
            qualifier: None,
            visual_path: "packs/bell/cover.jpg".into(),
            images: vec![],
            takes: vec![SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            generated: false,
            pinned: false,
            ..Default::default()
        });

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), player.clone(), core_tx.clone());
        driver.sync_now(&prepared.screen);
        Screen::set_page(&prepared.screen, "home");

        let ap_dir = tempfile::tempdir().unwrap();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let (music_rx, transport_key) = crate::airplay::Music::new_headless_qa(
            "Quack",
            ap_dir.path(),
            player.clone(),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        )
        .unwrap();

        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player,
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: Some(music_rx.clone()),
            },
            Arc::clone(&controller),
            core_tx,
        );

        // Case A: AirPlay arrives PAUSED on live receiver before `project_music` sees it, then
        // `sounds.play` preempts it, and same-gen resume arrives BEFORE `AirPlayStopIfSeq`.
        music_rx.qa_push_line("@hc client iPhone Early", &transport_key);
        music_rx.qa_push_line("@hc meta minm AirPlay Early", &transport_key);
        music_rx.qa_push_line("@hc meta-end", &transport_key);
        let mut ap_gen1 = None;
        for ev in ev_rx.try_iter() {
            if let crate::airplay::MusicEvent::Now(ref np) = ev
                && np.is_audio_session()
            {
                ap_gen1 = Some(np.clone());
            }
            core.handle(CoreEvent::Music(ev));
        }
        let ap = ap_gen1.expect("live receiver must emit Now for AirPlay Early");
        let gen1 = ap.session_gen;
        assert!(gen1 > 0);
        let seq = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq > 0);
        assert_eq!(core.airplay_session_seq, seq);
        assert!(!driver.last_airplay_audio_active);
        let _ = core_rx.try_iter().count();

        // `sounds.play` + `ambient.start` preempt paused AirPlay BEFORE the first UI tick runs.
        assert!(
            controller
                .invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "sounds.play",
                    json!({ "subject": "bell" }),
                )
                .ok
        );
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);

        // Same-generation playing resume arrives BEFORE the first UI tick: Core must keep `seq`
        // unchanged and the bridge cleared-seq fence must reject it without closing sound/ambient.
        let mut ap_resume = ap;
        ap_resume.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(ap_resume)));
        assert_eq!(
            core.airplay_session_seq, seq,
            "same-generation AirPlay resume must not allocate a fresh airplay_session_seq"
        );
        assert!(
            controller.runtime.ctx.music.is_external_seq_cleared(seq),
            "sounds.play preemption must mark AirPlay seq {seq} cleared immediately"
        );
        assert!(
            controller
                .airplay_music
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| !s.playing),
            "cleared-seq fence must reject same-gen resume update without flipping playing=true before first UI tick"
        );
        assert!(
            controller
                .runtime
                .ctx
                .sounds
                .active()
                .is_some_and(|s| s.playing),
            "same-generation resume after sounds.play preemption must not close Sound Pack"
        );
        assert!(
            controller.runtime.ctx.ambient.state().active,
            "same-generation resume after sounds.play preemption must not stop ambient"
        );

        driver.project_music(&prepared.screen);
        assert!(
            controller
                .runtime
                .ctx
                .sounds
                .active()
                .is_some_and(|s| s.playing),
            "AirPlay preemption before first UI tick must not close newer sounds.play"
        );
        assert!(
            controller.runtime.ctx.ambient.state().active,
            "AirPlay preemption before first UI tick must not stop newer ambient"
        );
        assert_ne!(
            prepared.screen.get_page(),
            "airplay",
            "stale AirPlay UI entry must not switch screen to airplay over active Sound Pack"
        );
        assert!(controller.airplay_music.lock().unwrap().is_none());
        let events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(s)) if *s == seq)),
            "sounds.play preemption must emit AirPlayStopIfSeq({seq})"
        );
        for ev in events {
            core.handle(ev);
        }
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        assert!(
            core.now_playing.is_none(),
            "delivering AirPlayStopIfSeq({seq}) must clear preempted Core now_playing"
        );

        // Case B: Stop reaches Core FIRST (clearing `airplay_dacp_gen` to 0) BEFORE a queued
        // same-gen `Now(playing=true)` and BEFORE `Gone`: `airplay_stopped_gen` must still
        // block resurrection of `gen2` AND buffered PCM / trailing stdout updates after Stop must
        // never reopen the stream or resurrect AirPlay under a fresh `session_gen` — including
        // pre-session epoch-0 PCM, bare `@hc session` before `@hc client`, and in-flight pre-Stop
        // PCM delivered after `@hc client` — while allowing fresh `gen3` PCM afterward.
        music_rx.qa_push_pcm(&[5u8; 64]);
        assert!(!music_rx.session() && !music_rx.playing());
        for ev in ev_rx.try_iter() {
            assert!(
                !matches!(ev, crate::airplay::MusicEvent::Now(_)),
                "pre-session PCM before stdout session/client must not emit MusicEvent::Now: {ev:?}"
            );
            core.handle(CoreEvent::Music(ev));
        }
        music_rx.qa_push_line(&format!("@hc session {transport_key} 2"), &transport_key);
        music_rx.qa_push_line("@hc client iPhone Early 2", &transport_key);
        music_rx.qa_push_line("@hc meta minm Track 2", &transport_key);
        music_rx.qa_push_line("@hc meta-end", &transport_key);
        music_rx.qa_push_pcm(&[1u8; 64]);
        let seq_before_stop = music_rx.qa_pcm_drop_seq();
        let mut ap_gen2 = None;
        for ev in ev_rx.try_iter() {
            if let crate::airplay::MusicEvent::Now(ref np) = ev
                && np.is_audio_session()
            {
                ap_gen2 = Some(np.clone());
            }
            core.handle(CoreEvent::Music(ev));
        }
        let mut queued_resume = ap_gen2.expect("live receiver must emit Now for Track 2");
        let gen2 = queued_resume.session_gen;
        assert!(gen2 > gen1);
        queued_resume.set_playing(true);
        let seq2 = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(seq2 > seq);
        let _ = core_rx.try_iter().count();

        assert!(
            controller
                .invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "sounds.play",
                    json!({ "subject": "bell" }),
                )
                .ok
        );
        let _ = controller.runtime.ctx.ambient.start("rain", None, false, 0);
        driver.project_music(&prepared.screen);
        let stop_events2: Vec<_> = core_rx.try_iter().collect();
        for ev in stop_events2 {
            core.handle(ev);
        }
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        let page_before_buffered = prepared.screen.get_page();
        assert_eq!(page_before_buffered, "sounds-library");
        let seq_after_stop = core.airplay_session_seq;
        // Intentionally do NOT drain `Gone` from `ev_rx` yet: deliver stale queued resume first!
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(
            queued_resume,
        )));
        // Now inject buffered PCM, trailing progress/meta-end, stale same-epoch `@hc client`,
        // `@hc end`, and another buffered PCM chunk onto the live receiver: NONE may emit
        // `MusicEvent::Now`, reopen `st.session`, or preempt Sound Pack / Ambient.
        music_rx.qa_push_pcm(&[42u8; 64]);
        music_rx.qa_push_line("@hc progress 0 44100 88200", &transport_key);
        music_rx.qa_push_line("@hc meta-end", &transport_key);
        music_rx.qa_push_line("@hc client iPhone Early 2", &transport_key);
        music_rx.qa_push_line("@hc end", &transport_key);
        music_rx.qa_push_pcm(&[99u8; 64]);
        for ev in ev_rx.try_iter() {
            assert!(
                !matches!(ev, crate::airplay::MusicEvent::Now(_)),
                "buffered PCM / trailing events from dropped AirPlay session must not emit MusicEvent::Now: {ev:?}"
            );
            core.handle(CoreEvent::Music(ev));
        }
        assert!(!music_rx.session());
        assert!(
            core.now_playing.is_none(),
            "queued same-gen resume and buffered PCM after Stop must not resurrect AirPlay ({gen2})"
        );
        assert!(controller.airplay_music.lock().unwrap().is_none());
        assert_eq!(core.airplay_session_seq, seq_after_stop);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(prepared.screen.get_page(), "sounds-library");
        assert_eq!(prepared.screen.get_page(), page_before_buffered);
        assert!(
            controller
                .runtime
                .ctx
                .sounds
                .active()
                .is_some_and(|s| s.playing),
            "queued same-gen resume and buffered PCM after Stop must not close active Sound Pack"
        );
        assert!(
            controller.runtime.ctx.ambient.state().active,
            "queued same-gen resume and buffered PCM after Stop must not stop active ambient"
        );

        // Bare `@hc session 3` (without `@hc client` yet) plus delayed PCM (direct or from pre-Stop
        // `seq_before_stop`) MUST NOT release the drop fence or reopen AirPlay.
        music_rx.qa_push_line(&format!("@hc session {transport_key} 3"), &transport_key);
        music_rx.qa_push_pcm(&[55u8; 64]);
        music_rx.qa_push_pcm_from_seq(&[66u8; 64], seq_before_stop);
        for ev in ev_rx.try_iter() {
            assert!(
                !matches!(ev, crate::airplay::MusicEvent::Now(_)),
                "bare @hc session 3 + delayed PCM must not emit MusicEvent::Now before @hc client: {ev:?}"
            );
            core.handle(CoreEvent::Music(ev));
        }
        assert!(!music_rx.session());
        assert!(core.now_playing.is_none());
        assert_eq!(prepared.screen.get_page(), "sounds-library");
        assert!(
            controller
                .runtime
                .ctx
                .sounds
                .active()
                .is_some_and(|s| s.playing)
        );
        assert!(controller.runtime.ctx.ambient.state().active);

        // Now connect a genuinely new AirPlay sender `gen3 > gen2` on epoch 3 (`@hc client`),
        // verify a stale pre-Stop chunk (`seq_before_stop`) is still dropped without setting
        // `playing = true`, and then push fresh post-Stop PCM to start `Track 3` playback.
        music_rx.qa_push_line("@hc client iPhone Fresh 3", &transport_key);
        music_rx.qa_push_line("@hc meta minm Track 3", &transport_key);
        music_rx.qa_push_line("@hc meta-end", &transport_key);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        music_rx.qa_push_pcm_from_seq(&[77u8; 64], seq_before_stop);
        assert!(!music_rx.playing());
        for ev in ev_rx.try_iter() {
            assert!(
                !matches!(ev, crate::airplay::MusicEvent::Now(ref np) if np.playing),
                "stale pre-Stop PCM chunk delivered after @hc client must not set playing=true: {ev:?}"
            );
            core.handle(CoreEvent::Music(ev));
        }
        assert!(
            core.now_playing
                .as_ref()
                .is_some_and(|n| n.title == "Track 3" && !n.playing && n.session_gen > gen2)
        );

        music_rx.qa_push_pcm(&[7u8; 64]);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        assert!(
            core.now_playing
                .as_ref()
                .is_some_and(|n| n.title == "Track 3" && n.playing && n.session_gen > gen2),
            "fresh AirPlay gen3 after stopped gen2 must connect cleanly"
        );
        assert!(core.airplay_session_seq > seq_after_stop);
    }

    #[test]
    fn lagging_screen_after_core_mirror_stop_emits_zero_bare_mirror_stop() {
        use crate::alarms::Alarms;
        use crate::core::{Core, CoreConfig, Deps, UiEvent};
        use crate::timers::Timers;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::music::{ClockConfidence, MusicProviderKind};
        use quack_agent::youtube::YouTubeService;

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = dir.path().join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), player.clone(), core_tx.clone());
        driver.sync_now(&prepared.screen);

        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player,
                ui: ui_tx,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&controller),
            core_tx,
        );

        // Start Mirror A via Core, sync Screen to mirror active, then clear Mirror A via Core
        // WITHOUT updating the lagging Screen (`prepared.screen.get_mirror_active()` stays `true`).
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad Lag".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            1,
        )));
        assert!(controller.airplay_mirror_seq() > 0);
        assert!(controller.airplay_mirror_managed_by_core());
        Screen::set_mirror(&prepared.screen, true, "iPad Lag", 1280, 720);
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(None, 0)));
        assert_eq!(controller.airplay_mirror_seq(), 0);
        assert!(controller.airplay_mirror_managed_by_core());
        assert!(prepared.screen.get_mirror_active());
        let _ = core_rx.try_iter().count();

        // While Screen lags behind Core's Mirror(None), exercise YouTube launch, media.stop,
        // and local Spotify transition across driver projections.
        controller
            .tokio_rt
            .block_on(youtube.play(Some("qkDuckSng01"), None))
            .unwrap();
        driver.project_youtube(&prepared.screen);
        assert!(
            controller
                .invoke_sync(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
                .ok
        );
        driver.project_music(&prepared.screen);
        controller.runtime.ctx.music.ingest_receiver_state(
            "spotify",
            MusicProviderKind::Spotify,
            "Spotify",
            "Spotify After Mirror",
            "Artist",
            None,
            None,
            true,
            0,
            Some(120_000),
            0,
            ClockConfidence::Exact,
            None,
        );
        driver.project_music(&prepared.screen);

        let emitted: Vec<_> = core_rx.try_iter().collect();
        assert!(
            !emitted
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::MirrorStop))),
            "lagging Screen after Core Mirror(None) must emit ZERO bare MirrorStop events (emitted={})",
            emitted.len()
        );

        // Start replacement Mirror B and replay emitted events into Core: Mirror B survives.
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad B".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            2,
        )));
        for ev in emitted {
            core.handle(ev);
        }
        assert_eq!(
            core.airplay_mirror_session.as_ref().map(|(s, _)| s.as_str()),
            Some("iPad B")
        );
        assert!(controller.airplay_mirror_seq() > 0);
    }

    #[test]
    fn delayed_airplay_teardown_never_stops_newer_youtube_wpe_music_launch() {
        use quack_agent::music::{
            AccountLinkChallenge, AccountLinkPoll, DiscoveryAdvertisement, MusicAccount,
            MusicAccountStore, MusicCapabilities, MusicError, MusicProvider, MusicProviderKind,
            MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
        };
        use quack_agent::youtube::{YouTubeService, YouTubeStatus};

        struct YouTubeWpeMusicProvider;

        #[async_trait::async_trait]
        impl MusicProvider for YouTubeWpeMusicProvider {
            fn id(&self) -> &str {
                "yt_music"
            }
            fn kind(&self) -> MusicProviderKind {
                MusicProviderKind::YouTube
            }
            fn display_name(&self) -> &str {
                "YouTube Music"
            }
            fn priority(&self) -> u8 {
                1
            }
            fn capabilities(&self) -> MusicCapabilities {
                MusicCapabilities {
                    native_lan_discovery: false,
                    same_wifi_zero_login: false,
                    multi_account_qr: false,
                    catalog_search: true,
                    direct_playback: true,
                    remote_transport: true,
                    exact_lyrics_clock: false,
                }
            }
            fn discovery_info(&self) -> DiscoveryAdvertisement {
                DiscoveryAdvertisement {
                    protocol: "mock".into(),
                    service_type: "_mock._tcp".into(),
                    port: None,
                    active: false,
                    same_wifi_hint: String::new(),
                }
            }
            fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
                true
            }
            async fn search(
                &self,
                _query: &str,
                _limit: usize,
                _account: Option<&MusicAccount>,
            ) -> Result<Vec<MusicTrack>, MusicError> {
                Ok(vec![MusicTrack {
                    track_id: "dQw4w9WgXcQ".into(),
                    provider_id: self.id().into(),
                    provider_kind: self.kind(),
                    title: "YT Music Track".into(),
                    artist: "Artist".into(),
                    channel_id: None,
                    album: None,
                    duration_ms: Some(180_000),
                    cover_url: None,
                    play_uri: "youtube://dQw4w9WgXcQ".into(),
                }])
            }
            async fn play(
                &self,
                track: &MusicTrack,
                _account: Option<&MusicAccount>,
            ) -> Result<PlaybackDispatch, MusicError> {
                Ok(PlaybackDispatch {
                    started: true,
                    mode: "youtube_wpe".into(),
                    message: format!("playing {}", track.title),
                    handoff_url: None,
                })
            }
            async fn control(
                &self,
                _action: MusicTransportAction,
                _account: Option<&MusicAccount>,
            ) -> Result<(), MusicError> {
                Ok(())
            }
            async fn start_account_link(
                &self,
                _label: Option<&str>,
                _lan_callback_url: Option<&str>,
            ) -> Result<AccountLinkChallenge, MusicError> {
                Err(MusicError::Backend("unused".into()))
            }
            async fn poll_account_link(
                &self,
                _challenge_id: &str,
            ) -> Result<AccountLinkPoll, MusicError> {
                Ok(AccountLinkPoll::Expired)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let rt_dir = dir.path().join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();

        let youtube = Arc::new(
            YouTubeService::with_backend(
                Arc::new(quack_agent::youtube::FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::CatTube,
                None,
            )
            .unwrap(),
        );
        youtube.set_viewer_ready(true);
        let accounts = Arc::new(MusicAccountStore::open(&rt_dir).unwrap());
        let music = Arc::new(MusicService::with_providers(
            vec![Arc::new(YouTubeWpeMusicProvider)],
            accounts,
            Some("yt_music".into()),
            None,
        ));
        let mut runtime_cfg = QuackRuntimeConfig::new(&rt_dir);
        runtime_cfg.youtube_service = Some(Arc::clone(&youtube));
        runtime_cfg.music_service = Some(Arc::clone(&music));
        runtime_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime_cfg)).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        *controller.before_airplay_teardown_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }));

        let ctrl_ap = Arc::clone(&controller);
        let ap_thread = std::thread::spawn(move || {
            let mut ap = crate::airplay::NowPlaying::default();
            ap.source = "iPhone Delayed".into();
            ap.title = "AirPlay Track".into();
            ap.session_gen = 1;
            ap.set_playing(true);
            ctrl_ap.set_airplay_music(Some(ap));
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("AirPlay commit must pause at before_airplay_teardown_hook");
        let ap_seq = controller.airplay_session_seq.load(Ordering::Acquire);
        assert!(ap_seq > 0);

        // Newer `music.play` YouTube WPE handoff commits while external shadow is still active!
        let res = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "YT Music Track" }),
        );
        assert!(res.ok, "{:?}", res.output);
        let yt_state = youtube.playback_state();
        assert_eq!(yt_state.status, YouTubeStatus::Playing);
        assert_eq!(yt_state.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert!(
            music.is_external_session_active_for_seq(ap_seq),
            "reproducing exact interleaving: external shadow remains active after youtube_wpe launch"
        );

        // Release delayed AirPlay teardown: ownership fence must prevent stopping YouTube WPE!
        release_tx.send(()).unwrap();
        ap_thread.join().unwrap();

        let yt_after = youtube.playback_state();
        assert_eq!(
            yt_after.status,
            YouTubeStatus::Playing,
            "delayed AirPlay teardown must NOT stop newer YouTube WPE launch"
        );
        assert_eq!(yt_after.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        let np = music.now_playing();
        assert!(np.playing && !np.paused);
        assert_eq!(np.title, "YT Music Track");
    }

    #[test]
    fn youtube_voice_audio_only_exits_youtube_page_to_home_and_canvas_return_stays_on_clock() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::youtube::YouTubeStatus;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        rt_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let mut driver = QuackUiDriver::new(
            Arc::clone(&controller),
            audio::Player::headless(48_000),
            core_tx,
        );
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        prepared.screen.set_still(true);
        driver.wire_callbacks(&prepared.screen);
        driver.sync_now(&prepared.screen);

        // Start a YouTube video: active_app and Slint page move to "youtube".
        let play = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "pasta" }),
        );
        assert!(play.ok, "{:?}", play.output);
        // The catalog fixture has no media streams. Treat the launch as handled so a
        // failed network lookup cannot reset playback during the navigation checks.
        driver.last_youtube_launch_revision = controller.runtime.ctx.youtube.launch_revision();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
        assert_eq!(Screen::get_page(&prepared.screen), "youtube");
        assert!(prepared.screen.get_youtube_playing());
        assert!(!prepared.screen.get_youtube_audio_only());

        // Voice switches to audio-only: must immediately leave the YouTube Listen-Only screen for Home.
        let a_on = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only" }),
        );
        assert!(a_on.ok, "{:?}", a_on.output);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert_eq!(controller.runtime.ctx.youtube.playback_state().status, YouTubeStatus::Playing);
        assert!(controller.runtime.ctx.youtube.playback_state().audio_only);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "clock");
        assert_eq!(Screen::get_page(&prepared.screen), "home");
        assert!(prepared.screen.get_youtube_audio_only());

        // Expired canvas while YouTube is playing audio-only must return to clock/home, not youtube.
        controller.return_from_expired_canvas(&prepared.screen);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "clock");
        assert_eq!(Screen::get_page(&prepared.screen), "home");

        // Voice restoring video brings YouTube back to foreground immediately.
        let a_off = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only", "query": "video" }),
        );
        assert!(a_off.ok, "{:?}", a_off.output);
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(!controller.runtime.ctx.youtube.playback_state().audio_only);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "youtube");
        assert_eq!(Screen::get_page(&prepared.screen), "youtube");
        assert!(!prepared.screen.get_youtube_audio_only());

        // Touch Listen-Only toggle uses the exact same single source of truth and returns to home.
        prepared.screen.invoke_youtube_toggle_audio_only();
        controller.flush_touch_queue();
        driver.poll(&prepared.screen, crate::core::Phase::Home);
        assert!(controller.runtime.ctx.youtube.playback_state().audio_only);
        assert_eq!(controller.runtime.ctx.settings.get().active_app, "clock");
        assert_eq!(Screen::get_page(&prepared.screen), "home");
        assert!(prepared.screen.get_youtube_audio_only());
    }

    #[test]
    fn wake_chime_touch_toggle_updates_settings_and_projects_back_to_screen() {
        use crate::ui::renderer::{Kind, prepare_fb};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let mut driver =
            QuackUiDriver::new(controller.clone(), audio::Player::headless(48_000), core_tx);
        driver.wire_callbacks(screen);

        // Default ON projects wake_chime=true onto the Wake Words page.
        driver.sync_now(screen);
        assert!(controller.wake_chime());
        assert!(screen.get_wake_words_chime());
        assert!(screen.get_thinking_chime());
        assert!(!screen.get_conversation_end_chime());

        screen.invoke_thinking_chime_toggled(false);
        screen.invoke_conversation_end_chime_toggled(true);
        controller.flush_touch_queue();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(screen.get_wake_words_chime());
        assert!(!screen.get_thinking_chime());
        assert!(screen.get_conversation_end_chime());

        // Toggling OFF via device touchscreen callback persists and projects wake_chime=false.
        screen.invoke_wake_chime_toggled(false);
        controller.flush_touch_queue();
        driver.poll(screen, crate::core::Phase::Home);
        assert!(!controller.wake_chime());
        assert!(!controller.runtime.ctx.settings.get().wake_chime);
        assert!(controller.runtime.ctx.settings.get().wake_chime_explicit);
        assert!(!screen.get_wake_words_chime());

        // Companion settings project all three preferences immediately.
        let patched = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "settings.patch",
            json!({ "wake_chime": true, "thinking_chime": true, "conversation_end_chime": true }),
        );
        assert!(patched.ok, "{:?}", patched.output);
        driver.poll(screen, crate::core::Phase::Home);
        assert!(controller.wake_chime());
        assert!(screen.get_wake_words_chime());
        assert!(screen.get_thinking_chime());
        assert!(screen.get_conversation_end_chime());
    }
}
