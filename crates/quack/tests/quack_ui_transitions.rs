// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

#![cfg(feature = "qa")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use quack::config::Config;
use quack::core::{CoreEvent, Phase};
use quack::quack_bridge::{QuackApplianceController, QuackUiDriver};
use quack::ui::renderer::{Kind, prepare_fb};
use quack::ui::{
    CanvasOptionItemView, CanvasStageView, HomeControlSheetView, HomeTileView, Screen,
    ScreensaverSlideSlotView, SoundPackTileView,
};
use quack_agent::policy::CallerPrincipal;
use quack_agent::tools::QuackRuntimeConfig;
use serde_json::json;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{Image, LogicalPosition, Model as _, PhysicalSize, Rgba8Pixel, SharedPixelBuffer};

fn solid_buffer(w: u32, h: u32, rgb: [u8; 3]) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    for px in buf.make_mut_slice().iter_mut() {
        *px = Rgba8Pixel {
            r: rgb[0],
            g: rgb[1],
            b: rgb[2],
            a: 255,
        };
    }
    buf
}

fn save_filmstrip_if_enabled(name: &str, snap: &SharedPixelBuffer<Rgba8Pixel>) {
    let Ok(dir) = std::env::var("QUACK_TRANSITION_FILMSTRIP_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&dir);
    if let Some(img) =
        image::RgbaImage::from_raw(snap.width(), snap.height(), snap.as_bytes().to_vec())
    {
        let _ = img.save(dir.join(format!("{name}.png")));
    }
}

fn count_magenta_sentinel(img: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    img.as_slice()
        .iter()
        .filter(|p| p.r >= 180 && p.g <= 80 && p.b >= 160)
        .count()
}

fn count_green_sound(img: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    img.as_slice()
        .iter()
        .filter(|p| p.g >= 150 && p.r <= 90 && p.b <= 110)
        .count()
}

fn count_blue_sound(img: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    img.as_slice()
        .iter()
        .filter(|p| p.b >= 170 && p.r <= 90 && p.g <= 150)
        .count()
}

fn count_citrus_table(img: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    // Citrus Theme.screen-bg = #24211e (36, 33, 30)
    img.as_slice()
        .iter()
        .filter(|p| {
            p.r.abs_diff(36) <= 4 && p.g.abs_diff(33) <= 4 && p.b.abs_diff(30) <= 4
        })
        .count()
}

fn wait_until_settled(w: &impl Screen, max_wait: Duration) -> bool {
    let deadline = Instant::now() + max_wait;
    loop {
        slint::platform::update_timers_and_animations();
        if w.is_transitions_settled() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn make_sound_fixture(dir: &Path, name: &str, rgb: [u8; 3]) {
    make_sound_fixture_with_takes(dir, name, &[("take-1", rgb)]);
}

fn make_sound_fixture_with_takes(dir: &Path, name: &str, takes: &[(&str, [u8; 3])]) {
    let pack = dir.join(name);
    std::fs::create_dir_all(&pack).unwrap();
    if let Some((_, first_rgb)) = takes.first() {
        image::RgbImage::from_pixel(640, 400, image::Rgb(*first_rgb))
            .save(pack.join("visual.png"))
            .unwrap();
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    for (idx, (take, rgb)) in takes.iter().enumerate() {
        if idx > 0 {
            image::RgbImage::from_pixel(640, 400, image::Rgb(*rgb))
                .save(pack.join(format!("{name}-{take}.png")))
                .unwrap();
        }
        let mut wav =
            hound::WavWriter::create(pack.join(format!("{name}-{take}.wav")), spec).unwrap();
        for _ in 0..12_000 {
            wav.write_sample(120i16).unwrap();
        }
        wav.finalize().unwrap();
    }
}

fn build_harness(
    packs_dir: &Path,
    state_dir: &Path,
    runtime_dir: &Path,
    size: (u32, u32),
) -> (
    Arc<QuackApplianceController>,
    audio::Audio,
    mpsc::Receiver<CoreEvent>,
    quack::ui::renderer::Prepared<quack::ui::sw::CompanionWindow>,
    QuackUiDriver,
) {
    let mut cfg = Config::default();
    cfg.paths.state_dir = state_dir.display().to_string();
    cfg.quack.packs_dir = packs_dir.display().to_string();

    let mut runtime = QuackRuntimeConfig::new(runtime_dir.to_path_buf());
    runtime.screensaver_demo_fixtures = true;
    let controller =
        QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
    let audio = audio::Audio::start(
        &audio::AudioConfig {
            backend: audio::Backend::Null,
            ..Default::default()
        },
        Box::new(|_| {}),
    )
    .unwrap();
    let (core_tx, core_rx) = mpsc::channel();
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(PhysicalSize::new(size.0, size.1));
    }
    prepared
        .screen
        .window()
        .set_size(PhysicalSize::new(size.0, size.1));
    let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);
    prepared.screen.set_still(false);
    Screen::set_night(&prepared.screen, false, "", false);
    prepared.screen.set_character_visible(false);
    Screen::set_page(&prepared.screen, "home");
    Screen::set_state(&prepared.screen, "home");
    driver.sync_now(&prepared.screen);
    (controller, audio, core_rx, prepared, driver)
}

#[test]
fn voice_to_sound_over_screensaver_never_flashes_screensaver_sentinel() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb");
    let w = &prepared.screen;
    for (orient, size, phase_during_decode) in [
        ("landscape", (1280u32, 800u32), Phase::Speaking),
        ("portrait", (800u32, 1280u32), Phase::Speaking),
        // Race regression: even if voice drops to Phase::Home before artwork decode completes,
        // `sounds-pending-handoff` must hold the voice surface until the card turn begins.
        ("landscape-early-home", (1280u32, 800u32), Phase::Home),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let packs = dir.path().join("packs");
        make_sound_fixture(&packs, "cow", [30, 200, 60]);
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().join("state").display().to_string();
        cfg.quack.packs_dir = packs.display().to_string();
        let mut runtime = QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.screensaver_demo_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        let audio = audio::Audio::start(
            &audio::AudioConfig {
                backend: audio::Backend::Null,
                ..Default::default()
            },
            Box::new(|_| {}),
        )
        .unwrap();
        let (core_tx, _core_rx) = mpsc::channel();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);

        w.set_still(true);
        Screen::clear_sounds_fullbleed(w);
        Screen::set_screensaver_active(w, false);
        Screen::set_night(w, false, "", false);
        w.set_character_visible(false);
        Screen::set_page(w, "home");
        Screen::set_state(w, "home");
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(PhysicalSize::new(size.0, size.1));
        }
        w.window().set_size(PhysicalSize::new(size.0, size.1));
        driver.sync_now(w);
        slint::platform::update_timers_and_animations();
        w.set_still(false);

        // 1. Start real Photo Screensaver via screensaver.start and stamp magenta sentinel.
        let ss_res =
            controller.invoke_sync(CallerPrincipal::TouchUi, "screensaver.start", json!({}));
        assert!(ss_res.ok, "{orient}: screensaver.start failed: {}", ss_res.output);
        let ss_wait = Instant::now();
        while !w.get_quack_screensaver_active() && ss_wait.elapsed() < Duration::from_secs(3) {
            driver.poll(w, Phase::Home);
            std::thread::sleep(Duration::from_millis(12));
            slint::platform::update_timers_and_animations();
        }
        assert!(w.get_quack_screensaver_active(), "{orient}: real screensaver must activate");
        let sentinel = ScreensaverSlideSlotView {
            image: Image::from_rgba8(solid_buffer(64, 40, [230, 30, 210])),
            start_scale: 1.0,
            end_scale: 1.0,
            ..Default::default()
        };
        Screen::set_screensaver_slot(w, 0, &sentinel);
        Screen::set_screensaver_slot(w, 1, &sentinel);
        Screen::set_screensaver_active_slot(w, 0);
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: screensaver settle");
        let saver_snap = w.window().take_snapshot().expect("settled screensaver");
        assert!(
            count_magenta_sentinel(&saver_snap) > 200_000,
            "{orient}: screensaver sentinel must be clearly visible before wake"
        );
        save_filmstrip_if_enabled(&format!("01-saver-{orient}"), &saver_snap);

        // 2. Wake Quack into full-screen voice listening -> thinking over the screensaver.
        Screen::set_state(w, "listening");
        driver.poll(w, Phase::Listening);
        Screen::set_state(w, "thinking");
        let voice_settle = Instant::now();
        while !w.get_qa_transitions_settled() && voice_settle.elapsed() < Duration::from_secs(2) {
            driver.poll(w, Phase::Thinking);
            std::thread::sleep(Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
        }
        let voice_snap = w.window().take_snapshot().expect("settled full-voice");
        assert_eq!(
            count_magenta_sentinel(&voice_snap),
            0,
            "{orient}: full-screen voice wave must cover screensaver completely"
        );
        save_filmstrip_if_enabled(&format!("02-voice-{orient}"), &voice_snap);

        // 3. Dispatch sounds.play while voice is active (just like real voice turns), so the
        //    driver latches `sounds-pending-handoff` before any early Phase::Home arrives during decode.
        slint::platform::update_timers_and_animations();
        Screen::set_state(w, "speaking");
        let res = controller.invoke_sync(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({ "subject": "cow" }),
        );
        assert!(res.ok, "{orient}: sounds.play failed: {}", res.output);
        driver.poll(w, Phase::Speaking);
        slint::platform::update_timers_and_animations();
        if matches!(phase_during_decode, Phase::Home) {
            Screen::set_state(w, "home");
            driver.poll(w, Phase::Home);
            slint::platform::update_timers_and_animations();
        }

        // 4. Step through decode + 360ms card turn, asserting ZERO magenta sentinel pixels
        //    and capturing outgoing-half fold (~115ms), incoming-half unfold (~250ms), and settled.
        let mut max_sentinel_flash = 0usize;
        let mut flash_frame = None;
        let mut saw_sound_fullbleed = false;
        let mut saw_mid_flip_unsettled = false;
        let mut saw_table_margin_mid_flip = false;
        let mut flip_sampled = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut frame = 0usize;
        while Instant::now() < deadline {
            slint::platform::update_timers_and_animations();
            driver.poll(w, phase_during_decode);
            slint::platform::update_timers_and_animations();
            let fullbleed = w.get_sounds_fullbleed();
            if !fullbleed {
                let snap = w.window().take_snapshot().expect("decode frame");
                let leaked = count_magenta_sentinel(&snap);
                if leaked > max_sentinel_flash {
                    max_sentinel_flash = leaked;
                    flash_frame = Some(frame);
                }
                if frame == 0 {
                    save_filmstrip_if_enabled(&format!("03-flip-{orient}-f0"), &snap);
                }
                frame += 1;
                std::thread::sleep(Duration::from_millis(8));
                continue;
            }
            if !flip_sampled {
                flip_sampled = true;
                // Advance past 4ms sounds-flip-kick into outgoing-half fold (~105ms).
                let flip_t0 = Instant::now();
                std::thread::sleep(Duration::from_millis(16));
                slint::platform::update_timers_and_animations();
                std::thread::sleep(Duration::from_millis(85));
                slint::platform::update_timers_and_animations();
                let fold_snap = w.window().take_snapshot().expect("fold frame");
                save_filmstrip_if_enabled(&format!("03-flip-{orient}-f1-fold"), &fold_snap);
                let fold_leaked = count_magenta_sentinel(&fold_snap);
                let fold_table = count_citrus_table(&fold_snap);
                if fold_leaked > max_sentinel_flash {
                    max_sentinel_flash = fold_leaked;
                    flash_frame = Some(frame);
                }
                if !w.get_qa_transitions_settled() {
                    saw_mid_flip_unsettled = true;
                }
                if fold_table > 15_000 {
                    saw_table_margin_mid_flip = true;
                }

                // Sample incoming-half unfold (~240ms total); on slow SW VMs take_snapshot() above
                // already advances wall-clock time toward ~240ms, so only sleep the remaining gap.
                let elapsed_ms = flip_t0.elapsed().as_millis() as u64;
                if elapsed_ms < 235 {
                    std::thread::sleep(Duration::from_millis(235 - elapsed_ms));
                }
                slint::platform::update_timers_and_animations();
                let unfold_snap = w.window().take_snapshot().expect("unfold frame");
                save_filmstrip_if_enabled(&format!("03-flip-{orient}-f2-unfold"), &unfold_snap);
                let unfold_leaked = count_magenta_sentinel(&unfold_snap);
                if unfold_leaked > max_sentinel_flash {
                    max_sentinel_flash = unfold_leaked;
                    flash_frame = Some(frame + 1);
                }
                if count_citrus_table(&unfold_snap) > 15_000 {
                    saw_table_margin_mid_flip = true;
                }
            }
            let settled = w.get_qa_transitions_settled();
            if settled {
                let snap = w.window().take_snapshot().expect("settled frame");
                let leaked = count_magenta_sentinel(&snap);
                if leaked > max_sentinel_flash {
                    max_sentinel_flash = leaked;
                    flash_frame = Some(frame);
                }
                if count_green_sound(&snap) > 200_000 {
                    save_filmstrip_if_enabled(&format!("04-settled-{orient}"), &snap);
                    saw_sound_fullbleed = true;
                    break;
                }
            }
            frame += 1;
            std::thread::sleep(Duration::from_millis(16));
        }

        assert!(saw_sound_fullbleed, "{orient}: cow sound overlay never settled full-bleed");
        assert_eq!(
            max_sentinel_flash, 0,
            "{orient}: screensaver sentinel flashed back between voice and sound! leaked={max_sentinel_flash} px on frame {:?}",
            flash_frame
        );
        assert!(
            saw_mid_flip_unsettled,
            "{orient}: sound overlay popped in with 0ms instead of animating from voice to sound"
        );
        assert!(
            saw_table_margin_mid_flip,
            "{orient}: expected opaque Theme.screen-bg table margins during horizontal card flip"
        );
    }
}

#[test]
fn voice_to_sound_from_home_never_delays_audio_and_never_flashes_library() {
    let dir = tempfile::tempdir().unwrap();
    let packs = dir.path().join("packs");
    make_sound_fixture(&packs, "cow", [30, 200, 60]);
    let (controller, _audio, core_rx, prepared, mut driver) = build_harness(
        &packs,
        &dir.path().join("state"),
        &dir.path().join("runtime"),
        (1280, 800),
    );
    let w = &prepared.screen;

    // Settle full-screen voice over Home.
    Screen::set_state(w, "thinking");
    let voice_wait = Instant::now();
    while !w.get_qa_transitions_settled() && voice_wait.elapsed() < Duration::from_secs(2) {
        driver.poll(w, Phase::Thinking);
        std::thread::sleep(Duration::from_millis(12));
        slint::platform::update_timers_and_animations();
    }

    let t0 = Instant::now();
    let res = controller.invoke_sync(
        CallerPrincipal::FamilyVoice,
        "sounds.play",
        json!({ "subject": "cow" }),
    );
    assert!(res.ok, "sounds.play failed: {}", res.output);

    let mut audio_started_at: Option<Duration> = None;
    let mut flip_settled_at: Option<Duration> = None;
    let mut saw_library_before_fullbleed = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        slint::platform::update_timers_and_animations();
        driver.poll(w, Phase::Home);
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackSoundStarted(_)) && audio_started_at.is_none() {
                audio_started_at = Some(t0.elapsed());
            }
        }
        if w.get_page().as_str() == "sounds-library" && !w.get_sounds_fullbleed() {
            saw_library_before_fullbleed = true;
        }
        if w.get_sounds_fullbleed() && w.get_qa_transitions_settled() && flip_settled_at.is_none() {
            flip_settled_at = Some(t0.elapsed());
        }
        if audio_started_at.is_some() && flip_settled_at.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    assert!(
        !saw_library_before_fullbleed,
        "sounds-library page must never appear before full-bleed sound handoff"
    );
    let audio_ms = audio_started_at
        .expect("CoreEvent::QuackSoundStarted must fire")
        .as_millis();
    let ui_settle_ms = flip_settled_at
        .expect("sound flip animation must settle")
        .as_millis();
    assert!(
        audio_ms < ui_settle_ms,
        "sound audio ({audio_ms}ms) must start immediately without waiting for the 360ms UI flip ({ui_settle_ms}ms)"
    );
}

#[test]
fn sound_swap_different_flips_even_with_same_title_and_exit_frees_idle_state() {
    let dir = tempfile::tempdir().unwrap();
    let packs = dir.path().join("packs");
    make_sound_fixture_with_takes(&packs, "cow", &[("take-1", [30, 200, 60]), ("take-2", [40, 120, 230])]);
    make_sound_fixture(&packs, "duck", [40, 120, 230]);
    let (_controller, _audio, _core_rx, prepared, _driver) = build_harness(
        &packs,
        &dir.path().join("state"),
        &dir.path().join("runtime"),
        (1280, 800),
    );
    let w = &prepared.screen;

    let green_img = Image::from_rgba8(solid_buffer(640, 400, [30, 200, 60]));
    let blue_img = Image::from_rgba8(solid_buffer(640, 400, [40, 120, 230]));

    // 1. Enter Sound A ("Cow", take-1) and settle.
    Screen::set_sounds_visual_key(w, "cow|take-1|v1");
    Screen::set_sounds_fullbleed(w, "Cow", "", green_img.clone(), false, "");
    assert!(wait_until_settled(w, Duration::from_secs(2)), "sound A must settle");

    // 2. Replay ("Again"): identical visual_key must NOT start a flip (keeps replay bloom).
    Screen::set_sounds_fullbleed(w, "Cow", "", green_img.clone(), false, "");
    Screen::set_sounds_visual_key(w, "cow|take-1|v1");
    slint::platform::update_timers_and_animations();
    assert!(
        w.get_qa_transitions_settled(),
        "replaying identical visual_key must stay settled (bloom, not swap flip)"
    );

    // 3. Same-title "Different" (same title "Cow", new take-2 visual_key) MUST trigger 300ms swap flip!
    slint::platform::update_timers_and_animations();
    Screen::set_sounds_fullbleed(w, "Cow", "", blue_img.clone(), false, "");
    Screen::set_sounds_visual_key(w, "cow|take-2|v2");
    slint::platform::update_timers_and_animations();
    assert!(
        !w.get_qa_transitions_settled(),
        "same-title Different (changed visual_key) must trigger Sound A -> Sound B card flip"
    );
    // Advance past 4ms sounds-flip-kick into mid-flip (~110ms) before taking a single snapshot
    // so software snapshot CPU time doesn't jump straight past the 300ms flip window.
    std::thread::sleep(Duration::from_millis(16));
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(95));
    slint::platform::update_timers_and_animations();
    let swap_mid = w.window().take_snapshot().unwrap();
    save_filmstrip_if_enabled("05-swap-mid-landscape", &swap_mid);
    let swap_table_px = count_citrus_table(&swap_mid);
    assert!(
        swap_table_px > 15_000,
        "expected visible Theme.screen-bg table margins during A->B flip (table_px={swap_table_px})"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)), "A->B swap must settle cleanly");
    let settled_b = w.window().take_snapshot().unwrap();
    assert!(count_blue_sound(&settled_b) > 200_000, "Sound B must be full-bleed after flip");

    // 4. Dismissal: Rust properties clear immediately while Slint glides out cleanly over 240ms
    //    and leaves ZERO animating timers or drift once settled!
    slint::platform::update_timers_and_animations();
    Screen::clear_sounds_fullbleed(w);
    assert!(
        !w.get_sounds_fullbleed(),
        "sounds_fullbleed must clear immediately for idle-return contract"
    );
    assert_eq!(
        w.get_sounds_image().size().width,
        0,
        "Rust sounds_image property must clear immediately on dismissal"
    );
    slint::platform::update_timers_and_animations();
    assert!(
        !w.get_qa_transitions_settled(),
        "dismissal must animate smoothly out instead of popping away in 0ms"
    );
    std::thread::sleep(Duration::from_millis(90));
    slint::platform::update_timers_and_animations();
    let exit_mid = w.window().take_snapshot().unwrap();
    save_filmstrip_if_enabled("06-exit-mid-landscape", &exit_mid);
    let band_blue = |img: &SharedPixelBuffer<Rgba8Pixel>, y0: usize, y1: usize| -> usize {
        let w = img.width() as usize;
        let px = img.as_slice();
        (y0..y1)
            .flat_map(|y| (0..640).map(move |x| px[y * w + x]))
            .filter(|p| p.b >= 170 && p.r <= 90 && p.g <= 150)
            .count()
    };
    let settled_top_blue = band_blue(&settled_b, 20, 200);
    let mid_top_blue = band_blue(&exit_mid, 20, 200);
    let mid_bottom_blue = band_blue(&exit_mid, 520, 760);
    assert!(
        settled_top_blue > 80_000 && mid_top_blue == 0 && mid_bottom_blue > 80_000,
        "mid-exit frame should show sound card gliding downward off top (settled_top={settled_top_blue}, mid_top={mid_top_blue}, mid_bottom={mid_bottom_blue})"
    );

    assert!(wait_until_settled(w, Duration::from_secs(2)), "sound exit must settle cleanly");
    let idle_a = w.window().take_snapshot().unwrap();
    assert_eq!(count_blue_sound(&idle_a), 0, "no sound pixels may linger after exit settles");
    // Confirm zero idle animation/timer drift across subsequent ticks.
    std::thread::sleep(Duration::from_millis(120));
    slint::platform::update_timers_and_animations();
    assert!(w.get_qa_transitions_settled(), "must remain strictly settled at idle");
    let idle_b = w.window().take_snapshot().unwrap();
    assert_eq!(
        idle_a.as_bytes(),
        idle_b.as_bytes(),
        "zero pixels may animate or drift when display is idle"
    );
}

#[test]
fn quiet_motion_night_sleep_and_orient_snap_zero_ms() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb");
    let w = &prepared.screen;
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(PhysicalSize::new(1280, 800));
    }
    w.window().set_size(PhysicalSize::new(1280, 800));
    w.set_character_visible(false);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    let img = Image::from_rgba8(solid_buffer(640, 400, [30, 200, 60]));

    // 1. still = true snaps every transition in 0ms.
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    Screen::set_dialog(w, "new-timer");
    slint::platform::update_timers_and_animations();
    assert!(w.get_qa_transitions_settled(), "still mode dialog must snap 0ms");
    Screen::set_dialog(w, "");
    Screen::set_sounds_fullbleed(w, "Cow", "", img.clone(), false, "");
    slint::platform::update_timers_and_animations();
    assert!(w.get_qa_transitions_settled(), "still mode sound must snap 0ms");
    Screen::clear_sounds_fullbleed(w);
    slint::platform::update_timers_and_animations();
    assert!(w.get_qa_transitions_settled(), "still mode sound exit must snap 0ms");

    // 2. Night mode & Sleep focus snap in 0ms even when still = false.
    w.set_still(false);
    Screen::set_night(w, true, "", false);
    Screen::set_page(w, "apps");
    Screen::set_page(w, "weather");
    slint::platform::update_timers_and_animations();
    assert!(w.get_qa_transitions_settled(), "night mode transitions must snap 0ms");

    Screen::set_night(w, false, "", false);
    w.set_quack_focus_mode("sleep".into());
    Screen::set_page(w, "apps");
    Screen::set_page(w, "weather");
    slint::platform::update_timers_and_animations();
    assert!(
        w.get_qa_transitions_settled() || !w.get_quack_canvas_active(),
        "sleep focus stays calm and non-blocking"
    );
    w.set_quack_focus_mode("off".into());

    // 3. Orientation rotation mid-flip snaps sound flip cleanly (no orphaned mid-flip state)
    //    AND cancels any active subpage push cleanly.
    Screen::set_page(w, "home");
    Screen::set_state(w, "speaking");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    slint::platform::update_timers_and_animations();
    Screen::set_sounds_fullbleed(w, "Cow", "", img, false, "");
    slint::platform::update_timers_and_animations();
    assert!(!w.get_qa_transitions_settled(), "flip should be active before rotation");
    Screen::set_orient_delta_deg(w, 90);
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(PhysicalSize::new(800, 1280));
    }
    // Flush Resized -> changed portrait -> changed motion-snap on headless software window.
    let _ = w.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    let rotated = w.window().take_snapshot().unwrap();
    save_filmstrip_if_enabled("09-rotated-midflip", &rotated);
    // During rotation, companion.slint overlays Theme.screen-bg at 75% opacity (orientation veil),
    // compositing green (30,200,60) to ~(35,75,38) rather than raw green>=150 or orange voice wave.
    let veiled_green = rotated
        .as_slice()
        .iter()
        .filter(|p| p.g >= p.r.saturating_add(20) && p.g >= p.b.saturating_add(18))
        .count();
    assert!(
        veiled_green > 200_000,
        "orientation rotation mid-flip must immediately commit incoming green face under rotation veil (veiled_green={veiled_green})"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)), "orientation must settle cleanly");
    let settled_rot = w.window().take_snapshot().unwrap();
    assert!(
        count_green_sound(&settled_rot) > 200_000,
        "settled rotated frame must render full-bleed green face"
    );

    // 4. Rotation during an active subpage push (apps -> weather) cancels subpage-switching cleanly.
    Screen::clear_sounds_fullbleed(w);
    Screen::set_state(w, "home");
    Screen::set_page(w, "apps");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    slint::platform::update_timers_and_animations();
    Screen::set_page(w, "weather");
    slint::platform::update_timers_and_animations();
    assert!(!w.get_qa_transitions_settled(), "subpage push should be active before rotation");
    Screen::set_orient_delta_deg(w, -90);
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(PhysicalSize::new(1280, 800));
    }
    let _ = w.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    assert!(wait_until_settled(w, Duration::from_secs(2)), "rotated subpage must settle cleanly");
}

#[test]
fn canvas_modals_overlays_pills_and_subpage_push_animate_and_settle_both_orientations() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb");
    let w = &prepared.screen;
    w.set_character_visible(false);
    Screen::set_night(w, false, "", false);
    w.set_still(false);

    for (orient, size) in [("landscape", (1280u32, 800u32)), ("portrait", (800u32, 1280u32))] {
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(PhysicalSize::new(size.0, size.1));
        }
        w.window().set_size(PhysicalSize::new(size.0, size.1));
        Screen::set_page(w, "home");
        Screen::set_state(w, "home");
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: initial settle");

        // 1. Subpage -> Subpage push (apps -> weather -> apps) must animate and settle cleanly
        //    without triggering Home back-dismiss-page.
        Screen::set_page(w, "apps");
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: apps settle");
        slint::platform::update_timers_and_animations();
        Screen::set_page(w, "weather");
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: apps -> weather must animate");
        assert_eq!(
            w.get_qa_back_dismiss_page().as_str(),
            "",
            "{orient}: subpage push must not mutate back-dismiss-page"
        );
        std::thread::sleep(Duration::from_millis(24));
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(75));
        slint::platform::update_timers_and_animations();
        save_filmstrip_if_enabled(
            &format!("07-subpage-push-{orient}"),
            &w.window().take_snapshot().unwrap(),
        );
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: weather settle");

        // 2. Dialog enter -> exit, closing-dialog destructive guard, and ask -> working -> done persistent modal.
        slint::platform::update_timers_and_animations();
        Screen::set_dialog(w, "new-timer");
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: dialog enter must animate");
        std::thread::sleep(Duration::from_millis(80));
        slint::platform::update_timers_and_animations();
        save_filmstrip_if_enabled(
            &format!("08-dialog-enter-{orient}"),
            &w.window().take_snapshot().unwrap(),
        );
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: dialog enter settle");
        Screen::set_dialog(w, "");
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: dialog exit must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: dialog exit settle");

        // Single persistent ask -> working -> done dialog transitions cleanly without re-entering.
        Screen::set_ask(w, true, "Close blinds?", "Living room", 8.0);
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: ask dialog settle");
        Screen::set_ask_working(w, true, "Closing blinds...", false);
        slint::platform::update_timers_and_animations();
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: ask->working phase settle");
        Screen::set_ask(w, false, "", "", -1.0);
        Screen::set_ask_working(w, false, "", false);
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: ask dialog exit settle");

        // 3. Clock Editor overlay: animated enter/exit + strictly opaque resting backdrop.
        Screen::set_page(w, "home");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        slint::platform::update_timers_and_animations();
        w.set_clock_editor_open(true);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: clock editor enter must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: clock editor settle");
        let ce_snap = w.window().take_snapshot().unwrap();
        // Top-left corner pixel must be opaque Citrus Theme.screen-bg (#24211e), zero clock bleed.
        let corner = ce_snap.as_slice()[2 * ce_snap.width() as usize + 2];
        assert!(
            corner.r.abs_diff(36) <= 2 && corner.g.abs_diff(33) <= 2 && corner.b.abs_diff(30) <= 2,
            "{orient}: clock editor resting backdrop must be opaque #24211e, got {:?}",
            corner
        );
        w.set_clock_editor_open(false);
        assert!(wait_until_settled(w, Duration::from_secs(2)), "{orient}: clock editor exit settle");

        // 4. Utility overlays (Jobs, Companion, Presence, Canvas) + Floating Pill enter/exit.
        w.set_jobs_sheet_open(true);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: jobs sheet must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_jobs_sheet_open(false);
        assert!(wait_until_settled(w, Duration::from_secs(2)));

        w.set_companion_open(true);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: companion overlay must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_companion_open(false);
        assert!(wait_until_settled(w, Duration::from_secs(2)));

        w.set_quack_presence_setup_open(true);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: presence setup must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_quack_presence_setup_open(false);
        assert!(wait_until_settled(w, Duration::from_secs(2)));

        w.set_quack_canvas_active(true);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: canvas enter must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_quack_canvas_active(false);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: canvas exit must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));

        Screen::set_page(w, "apps");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_active_timer_glance_text("02:30".into());
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: timer glance pill enter must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
        w.set_active_timer_glance_text("".into());
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled(), "{orient}: timer glance pill exit must animate");
        assert!(wait_until_settled(w, Duration::from_secs(2)));
    }
}

fn dispatch_tap(window: &slint::Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    slint::platform::update_timers_and_animations();
}

fn find_tree_element<'a>(tree: &'a serde_json::Value, label: &str) -> Option<&'a serde_json::Value> {
    tree["elements"]
        .as_array()?
        .iter()
        .find(|el| el["label"] == label || el["text"] == label)
}

#[test]
fn exiting_surfaces_block_actions_preserve_canvas_and_snap_drawers_on_rotation() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    Screen::window(w).set_size(PhysicalSize::new(1280, 800));
    Screen::set_still(w, false);
    Screen::set_night(w, false, "", false);
    Screen::set_starting(w, false);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    assert!(wait_until_settled(w, Duration::from_secs(2)));

    // 1a. Unrelated timer ringing (>236ms) must preserve an active native ChoiceQuiz payload.
    w.set_canvas_stage(&CanvasStageView {
        active: true,
        title: "Animal Quiz".into(),
        tier: "template".into(),
        template_kind: "choice_quiz".into(),
        prompt: "Which animal says moo?".into(),
        options: vec![
            CanvasOptionItemView {
                id: "cow".into(),
                label: "Cow".into(),
                ..Default::default()
            },
            CanvasOptionItemView {
                id: "duck".into(),
                label: "Duck".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    Screen::set_state(w, "ringing");
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(20));
        slint::platform::update_timers_and_animations();
    }
    Screen::set_state(w, "home");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    let (post_ring_tree, _) = w.qa_ui_tree();
    assert!(
        find_tree_element(&post_ring_tree, "Animal Quiz").is_some()
            && find_tree_element(&post_ring_tree, "Cow").is_some(),
        "ringing >236ms must preserve active native ChoiceQuiz payload once dismissed"
    );

    // 1b. Real Canvas clear_stage (`set_canvas_stage(&CanvasStageView::default())`) keeps populated
    //     native ChoiceQuiz intact during the 220ms exit (never blank fallback), then frees payload.
    w.set_canvas_stage(&CanvasStageView::default());
    slint::platform::update_timers_and_animations();
    assert!(!w.get_quack_canvas_active(), "logical active flag must drop immediately");
    assert!(!w.get_qa_transitions_settled(), "native canvas exit must animate");
    std::thread::sleep(Duration::from_millis(75));
    slint::platform::update_timers_and_animations();
    let (mid_canvas_tree, _) = w.qa_ui_tree();
    assert!(
        find_tree_element(&mid_canvas_tree, "Animal Quiz").is_some()
            && find_tree_element(&mid_canvas_tree, "Cow").is_some(),
        "real Canvas dismissal must keep populated quiz visible mid-exit (no blank fallback)"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    assert_eq!(w.get_quack_canvas_template_kind().as_str(), "");
    assert_eq!(w.get_quack_canvas_options().row_count(), 0);

    // 2a. Closing Phone Companion overlay blocks `Unpair All` during its 200ms exit.
    let unpair_calls = Arc::new(AtomicUsize::new(0));
    let unpair_counter = Arc::clone(&unpair_calls);
    w.on_quack_companion_unpair_all(move || {
        unpair_counter.fetch_add(1, Ordering::SeqCst);
    });
    w.set_quack_companion_paired_count(1);
    w.set_companion_open(true);
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    let (comp_tree, _) = w.qa_ui_tree();
    let unpair_el = find_tree_element(&comp_tree, "Unpair All")
        .expect("Unpair All button must be visible while Companion is open");
    let ux = unpair_el["center"][0].as_f64().unwrap() as f32;
    let uy = unpair_el["center"][1].as_f64().unwrap() as f32;
    w.set_companion_open(false);
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(40));
    slint::platform::update_timers_and_animations();
    dispatch_tap(Screen::window(w), ux, uy);
    assert_eq!(
        unpair_calls.load(Ordering::SeqCst),
        0,
        "tapping Unpair All on a closing Companion overlay must not revoke paired devices"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)));

    // 2b. Closing Home MintDeviceSheet blocks Cover `Open` during its 180ms exit.
    let home_cmd_calls = Arc::new(AtomicUsize::new(0));
    let home_cmd_counter = Arc::clone(&home_cmd_calls);
    w.on_home_device_command(move |_, _, _| {
        home_cmd_counter.fetch_add(1, Ordering::SeqCst);
    });
    Screen::set_page(w, "home-app");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    let cover_sheet = HomeControlSheetView {
        open: true,
        id: "cover.living_room_blinds".into(),
        name: "Living Room Blinds".into(),
        room: "Living Room".into(),
        kind: "cover".into(),
        on: false,
        available: true,
        supports_position: true,
        ..Default::default()
    };
    Screen::set_home_control_sheet(w, &cover_sheet);
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(18));
        slint::platform::update_timers_and_animations();
    }
    let (sheet_tree, _) = w.qa_ui_tree();
    let open_el = find_tree_element(&sheet_tree, "Open")
        .expect("Cover Open button must be visible while MintDeviceSheet is open");
    let ox = open_el["center"][0].as_f64().unwrap() as f32;
    let oy = open_el["center"][1].as_f64().unwrap() as f32;
    Screen::set_home_control_sheet(w, &HomeControlSheetView::default());
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(35));
    slint::platform::update_timers_and_animations();
    dispatch_tap(Screen::window(w), ox, oy);
    assert_eq!(
        home_cmd_calls.load(Ordering::SeqCst),
        0,
        "tapping Open on a closing cover sheet must not dispatch home.set"
    );
    for _ in 0..14 {
        std::thread::sleep(Duration::from_millis(18));
        slint::platform::update_timers_and_animations();
    }

    // 2c. Departing Home subpage during 220ms Home -> Apps push blocks physical device toggles.
    let tile_toggles = Arc::new(AtomicUsize::new(0));
    let tile_toggle_counter = Arc::clone(&tile_toggles);
    w.on_home_tile_toggled(move |_| {
        tile_toggle_counter.fetch_add(1, Ordering::SeqCst);
    });
    w.set_home_connection("ready".into());
    Screen::set_home_tiles(
        w,
        &[HomeTileView {
            id: "switch.coffee".into(),
            name: "Coffee Maker".into(),
            room: "Kitchen".into(),
            kind: "switch".into(),
            tone: "amber".into(),
            on: false,
            detail: "Off".into(),
            level: 0,
            available: true,
            has_controls: false,
        }],
    );
    Screen::set_page(w, "home-app");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    let (home_tree, _) = w.qa_ui_tree();
    let tile_el = find_tree_element(&home_tree, "Coffee Maker")
        .expect("Home switch tile must be visible when home-connection == ready");
    let tx = tile_el["center"][0].as_f64().unwrap() as f32;
    let ty = tile_el["center"][1].as_f64().unwrap() as f32;
    // Positive control: tapping the active switch tile dispatches a live device command.
    let active_before = home_cmd_calls.load(Ordering::SeqCst) + tile_toggles.load(Ordering::SeqCst);
    dispatch_tap(Screen::window(w), tx, ty);
    let active_after = home_cmd_calls.load(Ordering::SeqCst) + tile_toggles.load(Ordering::SeqCst);
    assert!(
        active_after > active_before,
        "positive control: tapping active Home switch tile must dispatch device command (before={active_before}, after={active_after})"
    );
    // Departing subpage push: tapping the same tile during 220ms Home -> Apps push must fire nothing.
    Screen::set_page(w, "apps");
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(35));
    slint::platform::update_timers_and_animations();
    dispatch_tap(Screen::window(w), tx, ty);
    assert_eq!(
        home_cmd_calls.load(Ordering::SeqCst) + tile_toggles.load(Ordering::SeqCst),
        active_after,
        "tapping a departing Home tile during subpage push must not dispatch home.set"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)));

    // 3. Sound exit midpoint (departing card below y≈400) keeps stationary shield over library card.
    let pack_clicks = Arc::new(AtomicUsize::new(0));
    let pack_counter = Arc::clone(&pack_clicks);
    w.on_sounds_pack_opened(move |_| {
        pack_counter.fetch_add(1, Ordering::SeqCst);
    });
    Screen::set_sounds_library_packs(w, &[SoundPackTileView {
        focal: [0.5, 0.25],
        category: "animals".into(),
        id: "cow".into(),
        title: "Cow".into(),
        subtitle: "Farm".into(),
        thumb: Image::from_rgba8(solid_buffer(320, 200, [30, 180, 60])),
        pinned: false,
        generated: false,
        generating: false,
        stage: String::new(),
        progress: 0.0,
        just_settled: false,
    }]);
    Screen::set_page(w, "sounds-library");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    Screen::set_sounds_fullbleed(
        w,
        "Cow",
        "",
        Image::from_rgba8(solid_buffer(640, 400, [30, 200, 60])),
        false,
        "",
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    w.clear_sounds_fullbleed();
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(115));
    slint::platform::update_timers_and_animations();
    // (260, 300) sits directly over the first library card while departing card is near y=400.
    dispatch_tap(Screen::window(w), 260.0, 300.0);
    assert_eq!(
        pack_clicks.load(Ordering::SeqCst),
        0,
        "tapping exposed library area during Sound exit glide must not activate underlying pack"
    );
    assert!(wait_until_settled(w, Duration::from_secs(2)));

    // 4. Mid-flight Camera picker animation snaps immediately to resting geometry on rotation.
    Screen::set_page(w, "cameras");
    assert!(wait_until_settled(w, Duration::from_secs(2)));
    let (cam_tree, _) = w.qa_ui_tree();
    let ctrl_btn = find_tree_element(&cam_tree, "Camera controls")
        .expect("Camera controls trigger must be visible");
    dispatch_tap(
        Screen::window(w),
        ctrl_btn["center"][0].as_f64().unwrap() as f32,
        ctrl_btn["center"][1].as_f64().unwrap() as f32,
    );
    for _ in 0..14 {
        std::thread::sleep(Duration::from_millis(18));
        slint::platform::update_timers_and_animations();
    }
    let (hud_tree, _) = w.qa_ui_tree();
    let pick_btn = find_tree_element(&hud_tree, "Cameras")
        .expect("Cameras picker button must be visible in camera HUD");
    dispatch_tap(
        Screen::window(w),
        pick_btn["center"][0].as_f64().unwrap() as f32,
        pick_btn["center"][1].as_f64().unwrap() as f32,
    );
    // Rotate midway through the 220ms right-drawer open animation.
    std::thread::sleep(Duration::from_millis(55));
    slint::platform::update_timers_and_animations();
    w.set_orient_delta_deg(90);
    Screen::window(w).set_size(PhysicalSize::new(800, 1280));
    slint::platform::update_timers_and_animations();
    let (rot_tree, _) = w.qa_ui_tree();
    let done_btn = find_tree_element(&rot_tree, "Done")
        .expect("Camera picker Done button must be visible immediately after mid-flight rotation");
    let done_x = done_btn["bounds"][0].as_f64().unwrap();
    let done_w = done_btn["bounds"][2].as_f64().unwrap();
    // Resting portrait drawer is x=360..800; Done (w=92, right pad=20) sits inside x<=790, never slid offscreen.
    assert!(
        done_x + done_w <= 795.0 && done_x >= 360.0,
        "mid-flight Camera picker must snap immediately on rotation (got Done x={done_x}..{})",
        done_x + done_w
    );
}
