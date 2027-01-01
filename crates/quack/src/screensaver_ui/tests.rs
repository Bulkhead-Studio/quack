// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::path::Path;

use super::decode::{
    DIPTYCH_MAX_EDGE, SINGLE_MAX_EDGE, dynamic_image_to_rgba_buffer, fit_within_max_edge,
};
use super::*;

#[cfg(feature = "fbdev")]
#[test]
fn night_discards_pending_day_slide_but_accepts_a_manual_scrub() {
    use crate::config::Config;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller = QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;
    let presentation = svc.start(None, None, false, "memories", "shuffle").unwrap().unwrap();
    Screen::set_screensaver_active(screen, true);
    Screen::set_night(screen, true, "", false);
    saver.active = true;
    saver.last_requested_slide_key = Some(SlideKey::from_presentation(&presentation));
    // In-flight automatic Day decode must be dropped in Night WITHOUT clearing manual_scrub_flag.
    saver.decode_in_flight = true;
    saver.manual_scrub_flag.store(true, Ordering::Release);
    saver.tx.send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
        key: SlideKey::from_presentation(&presentation), manual: false,
        presentation: presentation.clone(), primary: None, secondary: None, cache_hit: false,
    })).unwrap();
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(!saver.decode_in_flight);
    assert!(saver.manual_scrub_flag.load(Ordering::Acquire), "auto SlideReady must preserve pending Night swipe flag");
    assert_eq!(screen.get_quack_screensaver_active_slot(), 0);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 0);

    // Explicit manual decode then publishes cleanly in Night.
    saver.manual_scrub_flag.store(false, Ordering::Release);
    saver.decode_in_flight = true;
    saver.tx.send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
        key: SlideKey::from_presentation(&presentation), manual: true,
        presentation: presentation.clone(), primary: None, secondary: None, cache_hit: false,
    })).unwrap();
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(!saver.decode_in_flight);
    assert_eq!(screen.get_quack_screensaver_active_slot(), 1);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 1);
}

#[test]
fn qr_bitmap_is_220x220_white_bordered_and_contains_black_modules() {
    let qr = encode_qr_rgba("http://192.0.2.50:43210/screensaver/link?s=0123456789abcdef", 220)
        .expect("qr bitmap");
    assert_eq!(qr.width(), 220);
    assert_eq!(qr.height(), 220);
    // Top-left corner must be pure white border.
    assert_eq!(
        qr.as_slice()[0],
        Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: 255
        }
    );
    // Must contain dark modules.
    assert!(qr.as_slice().iter().any(|&px| {
        px == Rgba8Pixel {
            r: 0,
            g: 0,
            b: 0,
            a: 255
        }
    }));
}

#[test]
fn summary_formatting_is_concise_and_secret_free() {
    assert_eq!(
        format_screensaver_summary(false, 18, "alternate", &[], &[]),
        "Off"
    );
    let one = vec![AlbumSummary {
        id: "fam".into(),
        label: "Family Favorites".into(),
        kind: "icloud_shared_album".into(),
        enabled: true,
        priority: 10,
        photo_count: 12,
        cached_count: 12,
        last_sync_epoch: Some(1),
        last_error: None,
    }];
    assert_eq!(
        format_screensaver_summary(false, 18, "alternate", &one, &[]),
        "Off · 1 album"
    );
    assert_eq!(
        format_screensaver_summary(true, 18, "alternate", &one, &[]),
        "Family Favorites · 18s"
    );
    assert_eq!(
        format_screensaver_summary(true, 18, "alternate", &[], &[]),
        "Add a photo album"
    );
    let two = vec![
        one[0].clone(),
        AlbumSummary {
            id: "trips".into(),
            label: "Trips".into(),
            kind: "local_folder".into(),
            enabled: true,
            priority: 20,
            photo_count: 8,
            cached_count: 8,
            last_sync_epoch: Some(1),
            last_error: None,
        },
    ];
    assert_eq!(
        format_screensaver_summary(true, 30, "shuffle", &two, &[]),
        "2 albums · 30s · Shuffle"
    );
}

#[test]
fn slide_slot_handles_empty_caption_with_and_without_location_cleanly() {
    use quack_agent::screensaver::{KenBurnsMotion, SlidePhoto};
    use std::path::PathBuf;

    let mk_photo = |caption: &str, location: &str, taken_at: i64, album: &str| SlidePhoto {
        album_id: "companion-iphone".into(),
        album_label: album.into(),
        guid: "g1".into(),
        caption: caption.into(),
        taken_at_epoch: taken_at,
        width: 1280,
        height: 800,
        focal_x: 0.5,
        focal_y: 0.5,
        focal_source: "default".into(),
        asset_path: PathBuf::new(),
        motion: KenBurnsMotion {
            start_scale: 1.01,
            end_scale: 1.08,
            start_x: 0.5,
            end_x: 0.5,
            start_y: 0.5,
            end_y: 0.5,
            preset_index: 0,
        },
        memory_badge: String::new(),
        location_label: location.into(),
        people: Vec::new(),
    };

    // Empty caption + location present (no date/album) -> clean location with zero stray `·`.
    let with_loc = slide_slot_from_decoded(
        SlidePresentation {
            layout: "single".into(),
            primary: mk_photo("", "Haifa, Israel", 0, ""),
            secondary: None,
        },
        None,
        None,
    );
    assert_eq!(with_loc.caption, "");
    assert_eq!(with_loc.album_label, "Haifa, Israel");
    assert!(!with_loc.album_label.contains('·'));

    // Empty caption + no location/date/album -> both caption and subtitle empty.
    let empty = slide_slot_from_decoded(
        SlidePresentation {
            layout: "single".into(),
            primary: mk_photo("", "", 0, ""),
            secondary: None,
        },
        None,
        None,
    );
    assert_eq!(empty.caption, "");
    assert_eq!(empty.album_label, "");

    // Diptych where both captions are empty -> empty caption (no stray `·`).
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
    buf.make_mut_slice().fill(Rgba8Pixel { r: 10, g: 20, b: 30, a: 255 });
    let diptych_empty = slide_slot_from_decoded(
        SlidePresentation {
            layout: "diptych".into(),
            primary: mk_photo("", "Tel Aviv", 0, ""),
            secondary: Some(mk_photo("", "", 0, "")),
        },
        Some(buf.clone()),
        Some(buf.clone()),
    );
    assert_eq!(diptych_empty.caption, "");
    assert_eq!(diptych_empty.album_label, "Tel Aviv");

    // Diptych where only secondary has a caption -> no leading `·`.
    let diptych_one = slide_slot_from_decoded(
        SlidePresentation {
            layout: "diptych".into(),
            primary: mk_photo("", "Tel Aviv", 0, ""),
            secondary: Some(mk_photo("Gordon Beach", "", 0, "")),
        },
        Some(buf.clone()),
        Some(buf),
    );
    assert_eq!(diptych_one.caption, "Gordon Beach");
}

#[cfg(feature = "fbdev")]
#[test]
fn control_tray_defers_photo_inventory_until_dismissal() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = crate::config::Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = quack_agent::QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = crate::ui::renderer::prepare_fb(
        crate::ui::renderer::Kind::Headless, Path::new(""), 0,
    ).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    screen.set_control_open(true);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(saver.last_projected_albums.is_none());
    assert!(!screen.get_quack_screensaver_active());
    screen.set_control_open(false);
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(saver.has_playable_photos());
    assert!(!screen.get_quack_screensaver_active());
}

#[cfg(feature = "fbdev")]
#[test]
fn app_open_photos_keeps_active_screensaver_and_prev_hits_decoded_lru_synchronously() {
    use crate::config::Config;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;

    let first = svc
        .start(None, None, false, "classic", "alternate")
        .unwrap()
        .expect("first slide");
    let mut px1 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    px1.make_mut_slice()
        .fill(Rgba8Pixel { r: 20, g: 40, b: 80, a: 255 });
    let settings_clock = controller.runtime().ctx.settings.get();
    saver.publish_decoded_slide(
        screen,
        &settings_clock,
        DecodedSlide {
            key: SlideKey::from_presentation(&first),
            manual: false,
            presentation: first.clone(),
            primary: Some(px1),
            secondary: None,
            cache_hit: false,
        },
        false,
    );
    assert!(saver.active);
    assert_eq!(saver.started_active_app.as_deref(), Some("clock"));
    assert_eq!(lock_cache(&saver.decoded_cache).len(), 1);

    // Switching `active_app` to `"photos"` while screensaver is already active must NOT stop it.
    controller
        .runtime()
        .ctx
        .settings
        .set_active_app("photos")
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(
        saver.active && screen.get_quack_screensaver_active(),
        "app.open(photos) must keep already-active screensaver running"
    );

    // Advance to second slide, cache it, then step back to first -> synchronous 0 ms LRU hit.
    let second = svc.next_slide(false, "classic").expect("second slide");
    assert_ne!(first.primary.guid, second.primary.guid);
    let mut px2 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    px2.make_mut_slice()
        .fill(Rgba8Pixel { r: 90, g: 30, b: 50, a: 255 });
    let settings_now = controller.runtime().ctx.settings.get();
    saver.publish_decoded_slide(
        screen,
        &settings_now,
        DecodedSlide {
            key: SlideKey::from_presentation(&second),
            manual: true,
            presentation: second.clone(),
            primary: Some(px2),
            secondary: None,
            cache_hit: false,
        },
        false,
    );
    let gen_before_prev = screen.get_quack_screensaver_slide_gen();
    let back = svc.prev_slide().expect("prev returns first slide");
    assert_eq!(back.primary.guid, first.primary.guid);
    saver.manual_scrub_flag.store(true, Ordering::Release);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(
        !saver.decode_in_flight,
        "returning to a cached slide must publish synchronously without spawning decode"
    );
    assert_eq!(
        screen.get_quack_screensaver_slide_gen(),
        gen_before_prev + 1,
        "LRU hit must advance slide_gen immediately"
    );

    saver.deactivate(screen);
    assert!(!saver.active);
    assert!(saver.lookup_cached_slide(&back).is_some());
}

#[cfg(feature = "fbdev")]
#[test]
fn prefetch_warms_both_neighbors_and_manual_next_cuts_without_waiting_for_workers() {
    use crate::config::Config;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;
    Screen::set_state(screen, "home");
    Screen::set_page(screen, "home");
    Screen::set_still(screen, true);
    Screen::set_night(screen, false, "", false);
    let first = svc.start(None, Some("classic"), false, "classic", "alternate")
        .unwrap().unwrap();
    let active = svc.next_slide(false, "classic").unwrap();
    let next = svc.peek_neighbors(false, "classic").1.unwrap();
    let settings = controller.runtime().ctx.settings.get();
    let decoded = decode_slide(&saver.decoded_cache, active.clone(), false);
    saver.publish_decoded_slide(screen, &settings, decoded, false);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(saver.prefetch_in_flight && !saver.decode_in_flight);
    let deadline = Instant::now() + Duration::from_secs(10);
    while saver.prefetch_in_flight && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, false);
    }
    assert!(!saver.prefetch_in_flight);
    assert_eq!(svc.current_presentation(), Some(active.clone()));
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 1);
    assert!(screen.get_quack_screensaver_slot_prev().image.size().width > 0);
    assert!(screen.get_quack_screensaver_slot_next().image.size().width > 0);
    let stale = saver.lookup_cached_slide(&first).expect("previous preloaded");
    assert!(saver.lookup_cached_slide(&next).unwrap().cache_hit);
    {
        let cache = lock_cache(&saver.decoded_cache);
        assert!(cache.bytes() <= DECODED_PHOTO_CACHE_MAX_BYTES);
        assert!(cache.len() <= DECODED_PHOTO_CACHE_CAPACITY);
    }

    // A second speculative job and its stale completion cannot gate or publish over Next.
    saver.prefetch_in_flight = true;
    let navigation = Arc::clone(svc);
    let scrub = saver.manual_scrub_flag();
    Screen::on_quack_screensaver_next(screen, move || {
        scrub.store(true, Ordering::Release);
        navigation.next_slide(false, "classic").unwrap();
    });
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};
    slint::platform::update_timers_and_animations();
    let window = screen.window();
    let _ = window.take_snapshot().unwrap();
    let button = PointerEventButton::Left;
    let position = LogicalPosition::new(960.0, 400.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(320.0, 400.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    assert!(screen.screensaver_browsing());
    assert_eq!(svc.current_presentation().as_ref(), Some(&next));
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(!saver.decode_in_flight);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
    assert_eq!(screen.get_quack_screensaver_transition_ms(), 0);
    assert_eq!(saver.last_requested_slide_key, Some(SlideKey::from_presentation(&next)));
    let previous_image = screen.get_quack_screensaver_slot_prev().image;
    saver.tx.send(ScreensaverWorkerMsg::NeighborReady {
        dir: NeighborDir::Prev, slide: stale,
    }).unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert_eq!(screen.get_quack_screensaver_slot_prev().image, previous_image);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
    assert_eq!(svc.current_presentation(), Some(next));
    Screen::set_night(screen, true, "", false);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert_eq!(screen.get_quack_screensaver_slot_prev().image.size().width, 0);
    assert_eq!(screen.get_quack_screensaver_slot_next().image.size().width, 0);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), 2);
}

fn fixture_photo(dir: &Path, guid: &str, preset: usize, focal_y: f32) -> SlidePhoto {
    SlidePhoto {
        album_id: "fixture".into(),
        album_label: "Fixture".into(),
        guid: guid.into(),
        caption: String::new(),
        taken_at_epoch: 0,
        width: 16,
        height: 10,
        focal_x: 0.5,
        focal_y,
        focal_source: "default".into(),
        asset_path: dir.join(format!("{guid}.png")),
        motion: quack_agent::screensaver::KenBurnsMotion {
            start_scale: 1.01,
            end_scale: 1.08,
            start_x: 0.5,
            end_x: 0.5,
            start_y: 0.5,
            end_y: 0.5,
            preset_index: preset,
        },
        memory_badge: String::new(),
        location_label: String::new(),
        people: Vec::new(),
    }
}

fn diptych(primary: &SlidePhoto, secondary: &SlidePhoto) -> SlidePresentation {
    SlidePresentation {
        layout: "diptych".into(),
        primary: primary.clone(),
        secondary: Some(secondary.clone()),
    }
}

fn colored_photo(dir: &Path, id: u8) -> SlidePhoto {
    let photo = fixture_photo(dir, &id.to_string(), 0, 0.38);
    image::RgbImage::from_pixel(16, 10, image::Rgb([id, 80, 120]))
        .save(&photo.asset_path)
        .unwrap();
    photo
}

#[test]
fn revisited_slide_hits_decoded_lru_despite_new_preset_and_hydrated_focal() {
    let temp = tempfile::tempdir().unwrap();
    let mk = |guid: &str, preset, focal_y| fixture_photo(temp.path(), guid, preset, focal_y);
    let single = |photo: SlidePhoto| SlidePresentation {
        layout: "single".into(),
        primary: photo,
        secondary: None,
    };
    image::RgbImage::from_pixel(16, 10, image::Rgb([40, 80, 120]))
        .save(temp.path().join("g1.png"))
        .unwrap();

    let saver = ScreensaverUiState::new();
    let first = single(mk("g1", 0, 0.38));
    let (primary, secondary, hit) = decode_or_reuse(&saver.decoded_cache, &first);
    assert!(!hit, "first visit decodes");
    let primary = primary.expect("fixture decodes");
    saver.cache_decoded_slide(&DecodedSlide {
        key: SlideKey::from_presentation(&first),
        manual: false,
        presentation: first.clone(),
        primary: Some(primary.clone()),
        secondary,
        cache_hit: false,
    });

    // Same photo again: rotated Ken Burns preset + focal refined by hydration/vision.
    let revisit = single(mk("g1", 3, 0.81));
    assert_ne!(SlideKey::from_presentation(&first), SlideKey::from_presentation(&revisit));
    std::fs::remove_file(temp.path().join("g1.png")).unwrap(); // a decode now would fail
    for _ in 0..3 {
        let (p, _, hit) = decode_or_reuse(&saver.decoded_cache, &revisit);
        assert!(hit, "repeated lookups of a published photo must hit the LRU");
        assert_eq!(p.unwrap().as_slice(), primary.as_slice());
    }
    let sync = saver
        .lookup_cached_slide(&revisit)
        .expect("UI-thread scrub path hits the same LRU");
    assert!(sync.cache_hit);
    assert_eq!(sync.key, SlideKey::from_presentation(&revisit));
    assert_eq!(sync.presentation.primary.motion.preset_index, 3);

    // A different layout decodes at another max edge: never reuse those pixels.
    let mut diptych = revisit.clone();
    diptych.layout = "diptych".into();
    assert!(!decode_or_reuse(&saver.decoded_cache, &diptych).2);

    // Insert enough distinct photo keys to exercise the entry cap even for tiny images.
    for i in 0..DECODED_PHOTO_CACHE_CAPACITY {
        let photo = mk(&format!("new-{i}"), 0, 0.38);
        lock_cache(&saver.decoded_cache)
            .put(PhotoAssetKey::new(&photo, SINGLE_MAX_EDGE), primary.clone());
    }
    assert_eq!(
        lock_cache(&saver.decoded_cache).len(),
        DECODED_PHOTO_CACHE_CAPACITY
    );
    assert!(
        saver.lookup_cached_slide(&revisit).is_none(),
        "LRU evicts beyond capacity"
    );
}

#[test]
fn diptychs_reuse_photos_with_new_partners_and_in_reverse_order() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b, c] = [1, 2, 3].map(|id| colored_photo(dir.path(), id));
    let saver = ScreensaverUiState::new();
    let first = decode_slide(&saver.decoded_cache, diptych(&a, &b), false);
    assert!(!first.cache_hit);
    saver.cache_decoded_slide(&first);
    std::fs::remove_file(&a.asset_path).unwrap();
    std::fs::remove_file(&b.asset_path).unwrap();

    let partial = decode_slide(&saver.decoded_cache, diptych(&a, &c), false);
    assert!(!partial.cache_hit);
    assert_eq!(partial.primary.as_ref().unwrap().as_slice()[0].r, 1);
    assert_eq!(partial.secondary.as_ref().unwrap().as_slice()[0].r, 3);
    saver.cache_decoded_slide(&partial);

    let reversed = decode_slide(&saver.decoded_cache, diptych(&b, &a), false);
    assert!(reversed.cache_hit);
    assert_eq!(reversed.primary.unwrap().as_slice()[0].r, 2);
    assert_eq!(reversed.secondary.unwrap().as_slice()[0].r, 1);

    // A new asset path for the same GUID must decode the replacement. Its partner still hits.
    let mut changed = a.clone();
    changed.asset_path = c.asset_path;
    let replacement = decode_slide(&saver.decoded_cache, diptych(&changed, &b), false);
    assert!(!replacement.cache_hit);
    assert_eq!(replacement.primary.unwrap().as_slice()[0].r, 3);
    assert_eq!(replacement.secondary.unwrap().as_slice()[0].r, 2);
}

#[test]
fn decoded_photo_lru_evicts_by_rgba_bytes_and_recency() {
    let mut cache = DecodedPixelCache::default();
    let key = |id: u8| PhotoAssetKey {
        guid: id.to_string(),
        asset_path: PathBuf::from(id.to_string()),
        max_edge: SINGLE_MAX_EDGE,
    };
    let tile_bytes = 1024 * 1024 * 4;
    let full_slots = (DECODED_PHOTO_CACHE_MAX_BYTES / tile_bytes) as u8;
    let pixels = PhotoPixels::new(1024, 1024);
    for id in 0..full_slots {
        cache.put(key(id), pixels.clone());
    }
    assert_eq!(cache.bytes(), DECODED_PHOTO_CACHE_MAX_BYTES);
    assert!(cache.get(&key(0)).is_some());
    cache.put(key(full_slots), pixels.clone());
    assert_eq!(cache.bytes(), DECODED_PHOTO_CACHE_MAX_BYTES);
    assert!(cache.get(&key(1)).is_none());
    assert!(cache.get(&key(0)).is_some());
    cache.put(key(full_slots), PhotoPixels::new(1, 1));
    assert_eq!(cache.bytes(), (full_slots as usize - 1) * tile_bytes + 4);
    cache.put(key(full_slots + 1), PhotoPixels::new(4096, 4097));
    assert!(cache.get(&key(full_slots + 1)).is_none());
    assert!(cache.bytes() <= DECODED_PHOTO_CACHE_MAX_BYTES);
    cache.trim_inactive();
    assert!(cache.len() <= INACTIVE_PHOTO_CACHE_CAPACITY);
    assert!(cache.bytes() <= INACTIVE_PHOTO_CACHE_MAX_BYTES);
}

#[cfg(feature = "fbdev")]
#[test]
fn shuffled_diptychs_reuse_photos_across_deactivation_in_requested_order() {
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::state::DeviceSettings;

    let dir = tempfile::tempdir().unwrap();
    let photos: Vec<_> = (0..8).map(|id| colored_photo(dir.path(), id)).collect();
    let pairs = [
        (0, 1),
        (2, 3),
        (4, 5),
        (6, 7),
        (3, 0),
        (7, 2),
        (1, 4),
        (5, 6),
        (6, 4),
        (1, 5),
        (0, 3),
        (2, 7),
        (5, 2),
        (4, 0),
        (3, 6),
        (7, 1),
    ];
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let settings = DeviceSettings::default();
    let mut saver = ScreensaverUiState::new();
    let mut hits = 0;
    for (index, (a, b)) in pairs.into_iter().enumerate() {
        if index == 8 {
            saver.deactivate(screen);
            assert!(!saver.active);
            assert_eq!(
                lock_cache(&saver.decoded_cache).len(),
                INACTIVE_PHOTO_CACHE_CAPACITY
            );
        }
        let pres = diptych(&photos[a], &photos[b]);
        let expected_key = SlideKey::from_presentation(&pres);
        let decoded = decode_slide(&saver.decoded_cache, pres, false);
        assert_eq!(decoded.primary.as_ref().unwrap().as_slice()[0].r, a as u8);
        assert_eq!(decoded.secondary.as_ref().unwrap().as_slice()[0].r, b as u8);
        if index == 8 {
            assert!(decoded.cache_hit, "recent photos survive the exit");
        }
        hits += usize::from(decoded.cache_hit);
        saver.publish_decoded_slide(screen, &settings, decoded, false);
        assert!(saver.active);
        assert_eq!(saver.last_requested_slide_key.as_ref(), Some(&expected_key));
        assert_eq!(screen.get_quack_screensaver_slide_gen(), index as i32 + 1);
    }
    assert!(
        hits * 2 >= pairs.len(),
        "only {hits} full hits in {} slides",
        pairs.len()
    );
}

// A cool square on a warm background that the old skin-tone prior favored.
fn focal_target(w: u32, h: u32, cx: u32, cy: u32) -> PhotoPixels {
    let mut pixels = PhotoPixels::new(w, h);
    let data = pixels.make_mut_slice();
    data.fill(Rgba8Pixel { r: 200, g: 150, b: 90, a: 255 });
    for y in cy - 64..cy + 64 {
        let start = (y * w + cx - 64) as usize;
        data[start..start + 128].fill(Rgba8Pixel { r: 10, g: 228, b: 250, a: 255 });
    }
    pixels
}

#[test]
fn automatic_focal_ignores_a_bright_horizon_and_keeps_the_offcenter_subject() {
    let mut photo = fixture_photo(Path::new(""), "horizon", 0, 0.38);
    (photo.width, photo.height) = (640, 400);
    let sky = Rgba8Pixel { r: 248, g: 252, b: 255, a: 255 };
    for cx in [144, 496] {
        let mut pixels = focal_target(640, 400, cx, 240);
        pixels.make_mut_slice()[..640 * 100].fill(sky);
        let (x, y) = display_focal(&photo, Some(&pixels));
        assert!((x - cx as f32 / 640.0).abs() < 0.03, "subject at {cx}, got {x}");
        assert!((y - 0.60).abs() < 0.04, "expected subject below horizon, got {y}");
    }
    // The same problem occurs along the other axis in a tall photo.
    (photo.width, photo.height) = (400, 640);
    let mut pixels = focal_target(400, 640, 240, 496);
    for row in pixels.make_mut_slice().chunks_exact_mut(400) {
        row[..100].fill(sky);
    }
    let (x, y) = display_focal(&photo, Some(&pixels));
    assert!((x - 0.60).abs() < 0.04 && (y - 0.775).abs() < 0.03, "got {x}, {y}");
}

#[test]
fn automatic_focal_keeps_the_truck_cab_visible_in_a_portrait_crop() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../spike-ui/fixtures/sounds/dump-truck.png");
    let pixels = decode_photo_path(&path, SINGLE_MAX_EDGE).unwrap();
    let mut photo = fixture_photo(Path::new(""), "truck", 0, 0.38);
    (photo.width, photo.height) = (pixels.width(), pixels.height());
    let (x, _) = display_focal(&photo, Some(&pixels));
    // The front bumper and rear edge of the cab span x=646..920 in this 1280×800 photo.
    let center = x * photo.width as f32;
    let half_width = photo.height as f32 * (800.0 / 1280.0) / 2.0;
    assert!(center - half_width <= 646.0 && center + half_width >= 920.0, "cab clipped at {x}");
}

#[test]
fn automatic_focal_refines_cached_panes_and_yields_to_same_coordinate_backfill() {
    let mut a = fixture_photo(Path::new(""), "a", 0, 0.38);
    (a.width, a.height) = (640, 400);
    a.focal_source = FOCAL_SOURCE_SALIENCY.into();
    let mut b = fixture_photo(Path::new(""), "b", 0, 0.30);
    (b.width, b.height) = (400, 640);
    b.focal_source = FOCAL_SOURCE_VISION_DEFAULT.into();
    let pres = diptych(&a, &b);
    let saver = ScreensaverUiState::new();
    let mut cache = lock_cache(&saver.decoded_cache);
    cache.put(PhotoAssetKey::new(&a, DIPTYCH_MAX_EDGE), focal_target(640, 400, 496, 200));
    cache.put(PhotoAssetKey::new(&b, DIPTYCH_MAX_EDGE), focal_target(400, 640, 200, 496));
    drop(cache);

    let cached_slot = |presentation: &SlidePresentation| {
        let hit = saver.lookup_cached_slide(presentation).unwrap();
        slide_slot_from_decoded(hit.presentation, hit.primary, hit.secondary)
    };
    let slot = cached_slot(&pres);
    assert!((slot.focal_x - 0.775).abs() < 0.03);
    assert!((slot.focal_y_secondary - 0.775).abs() < 0.03);
    for source in ["manual", "vision_face", "vision_attention"] {
        a.focal_source = source.into();
        let explicit = diptych(&a, &b);
        assert_ne!(SlideKey::from_presentation(&pres), SlideKey::from_presentation(&explicit));
        let updated = cached_slot(&explicit);
        assert_eq!((updated.focal_x, updated.focal_y), (0.5, 0.38));
        assert_eq!(updated.focal_y_secondary, slot.focal_y_secondary);
    }
    let flat = PhotoPixels::new(64, 64);
    assert_eq!(display_focal(&b, Some(&flat)), (0.5, 0.30));
    // Two distant subjects provide no unambiguous reason to move the vertical crop.
    let mut pair = focal_target(400, 640, 200, 496);
    let top = focal_target(400, 640, 200, 144);
    pair.make_mut_slice()[..400 * 320].copy_from_slice(&top.as_slice()[..400 * 320]);
    assert_eq!(display_focal(&b, Some(&pair)).1, 0.30);
}

#[cfg(feature = "fbdev")]
#[test]
fn automatic_focal_centers_whole_subject_in_both_orientations_and_honors_manual_origin() {
    use crate::ui::renderer::{Kind, prepare_fb};

    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = display.fb_window().unwrap();
    let screen = &display.screen;
    Screen::set_page(screen, "home");
    Screen::set_state(screen, "home");
    Screen::set_still(screen, true);
    Screen::set_screensaver_settings(
        screen, true, "Enabled", false, false, "classic", 18, 60, "shuffle", false, 18_000,
    );
    Screen::set_screensaver_active_slot(screen, 0);
    Screen::set_screensaver_active(screen, true);
    for (vw, vh, pixels, manual) in [
        (800, 1280, focal_target(640, 400, 496, 200), false),
        (1280, 800, focal_target(400, 640, 200, 496), false),
        // The first 250 source pixels fill the portrait viewport at the explicit origin.
        (800, 1280, focal_target(640, 400, 125, 200), true),
    ] {
        fb.set_size(slint::PhysicalSize::new(vw, vh));
        let mut primary = fixture_photo(Path::new(""), "target", 0, 0.38);
        primary.width = pixels.width();
        primary.height = pixels.height();
        if manual {
            primary.focal_source = "manual".into();
            primary.focal_x = 0.0;
            primary.focal_y = 0.0;
        }
        let pres = SlidePresentation { layout: "single".into(), primary, secondary: None };
        let slot = slide_slot_from_decoded(pres, Some(pixels), None);
        Screen::set_screensaver_slot(screen, 0, &slot);
        let snap = screen.window().take_snapshot().unwrap();
        // 128px at 3.2x scale should be a centered 410px square, without stretching.
        for (radius, inside) in [(170, true), (240, false)] {
            for (dx, dy) in [(radius, 0), (-radius, 0), (0, radius), (0, -radius)] {
                let x = (vw as i32 / 2 + dx) as usize;
                let y = (vh as i32 / 2 + dy) as usize;
                let p = snap.as_slice()[y * vw as usize + x];
                assert_eq!(p.r < 60 && p.b > 180, inside, "{vw}x{vh} manual={manual} at {x},{y}");
            }
        }
    }
}

#[test]
fn slide_slot_forwards_clamped_primary_and_secondary_focal_points_and_invalidates_key() {
    use quack_agent::screensaver::{KenBurnsMotion, SlidePhoto};
    use std::path::PathBuf;

    let mk_photo = |guid: &str, fx: f32, fy: f32, w: u32, h: u32| SlidePhoto {
        album_id: "companion_family".into(),
        album_label: "Family".into(),
        guid: guid.into(),
        caption: String::new(),
        taken_at_epoch: 0,
        width: w,
        height: h,
        focal_x: fx,
        focal_y: fy,
        focal_source: "vision_face".into(),
        asset_path: PathBuf::new(),
        motion: KenBurnsMotion {
            start_scale: 1.01,
            end_scale: 1.08,
            start_x: 0.5,
            end_x: 0.5,
            start_y: 0.5,
            end_y: 0.5,
            preset_index: 0,
        },
        memory_badge: String::new(),
        location_label: String::new(),
        people: Vec::new(),
    };

    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    buf.make_mut_slice()
        .fill(Rgba8Pixel { r: 20, g: 30, b: 40, a: 255 });

    let pres_a = SlidePresentation {
        layout: "diptych".into(),
        primary: mk_photo("p1", 0.14, 0.18, 900, 1200),
        secondary: Some(mk_photo("p2", 1.4, f32::NAN, 900, 1200)),
    };
    let key_a = SlideKey::from_presentation(&pres_a);
    let slot = slide_slot_from_decoded(pres_a.clone(), Some(buf.clone()), Some(buf));
    assert!(slot.diptych);
    assert!((slot.focal_x - 0.14).abs() < 1e-4);
    assert!((slot.focal_y - 0.18).abs() < 1e-4);
    assert!((slot.focal_x_secondary - 1.0).abs() < 1e-4, "out-of-range focal_x must clamp to 1.0");
    assert!((slot.focal_y_secondary - 0.30).abs() < 1e-4, "NaN portrait focal_y must fall back to 0.30");

    let mut pres_b = pres_a;
    pres_b.primary.focal_y = 0.82;
    assert_ne!(
        key_a,
        SlideKey::from_presentation(&pres_b),
        "SlideKey must invalidate cached slide when focal coordinates update"
    );
}

#[test]
fn quack_screensaver_slint_uses_100ms_slide_ms_cadence_and_motion_paused() {
    let slint_src = include_str!("../../../spike-ui/ui/design/quack-screensaver.slint");
    let start = slint_src
        .find("ken-burns-timer := Timer")
        .expect("ken-burns-timer block must exist in quack-screensaver.slint");
    let rest = &slint_src[start..];
    let end = rest
        .find("hud-timer := Timer")
        .expect("hud-timer must follow ken-burns-timer");
    let timer_block = &rest[..end];

    assert!(
        timer_block.contains("interval: 100ms;"),
        "ken-burns-timer must step at calm 100ms cadence, got:\n{timer_block}"
    );
    assert!(
        !timer_block.contains("16ms"),
        "ken-burns-timer must not use 16ms 60fps polling, got:\n{timer_block}"
    );
    assert!(
        timer_block.contains("!root.motion-paused"),
        "ken-burns-timer must stop when motion-paused is true, got:\n{timer_block}"
    );
    assert!(
        timer_block.contains("root.slide-ms"),
        "ken-burns-timer step must use root.slide-ms, got:\n{timer_block}"
    );
    assert!(
        !timer_block.contains("18000.0"),
        "ken-burns-timer step must not hardcode 18000.0, got:\n{timer_block}"
    );
}

#[cfg(feature = "fbdev")]
#[test]
fn unattended_screensaver_pauses_ken_burns_while_advancing_slides_and_resumes_on_activity_or_presence() {
    use crate::config::Config;
    use crate::ui::QuackAutoPresenceView;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;

    let first = svc
        .start(None, None, false, "memories", "alternate")
        .unwrap()
        .expect("first slide");
    let mut px1 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    px1.make_mut_slice()
        .fill(Rgba8Pixel { r: 30, g: 60, b: 90, a: 255 });
    let settings = controller.runtime().ctx.settings.get();
    saver.publish_decoded_slide(
        screen,
        &settings,
        DecodedSlide {
            key: SlideKey::from_presentation(&first),
            manual: false,
            presentation: first.clone(),
            primary: Some(px1),
            secondary: None,
            cache_hit: false,
        },
        false,
    );

    // (a) Recently active / attended screensaver keeps Ken Burns motion running.
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(saver.active && screen.get_quack_screensaver_active());
    assert!(!saver.motion_paused);
    assert!(!screen.get_quack_screensaver_motion_paused());
    assert!(!screen.get_quack_screensaver_paused());

    // (b) After the unattended hold window with no presence, Ken Burns pauses while the
    // slideshow remains active/unpaused and continues scheduling slide advances.
    let stale_at = Instant::now() - UNATTENDED_KEN_BURNS_HOLD - Duration::from_secs(5);
    saver.motion_activity_at = stale_at;
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(saver.active && screen.get_quack_screensaver_active());
    assert!(
        saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
        "unattended screensaver must pause Ken Burns motion"
    );
    assert!(
        !screen.get_quack_screensaver_paused(),
        "unattended motion pause must NOT pause the slideshow itself"
    );

    // Slide cadence still advances on schedule while motion_paused is true.
    let slide_secs = u64::from(settings.screensaver_slide_seconds.max(5));
    saver.slide_started_at = Instant::now() - Duration::from_secs(slide_secs + 1);
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        saver.decode_in_flight,
        "automatic slide advance must still dispatch while motion_paused is true"
    );
    assert!(
        saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
        "automatic slide dispatch must keep unattended motion paused"
    );

    // Publishing an automatic slide advances slide_gen without unpausing unattended motion.
    let second = svc.next_slide(false, "memories").expect("second slide");
    let gen_before = screen.get_quack_screensaver_slide_gen();
    let mut px2 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    px2.make_mut_slice()
        .fill(Rgba8Pixel { r: 80, g: 40, b: 20, a: 255 });
    saver
        .tx
        .send(ScreensaverWorkerMsg::SlideReady(DecodedSlide {
            key: SlideKey::from_presentation(&second),
            manual: false,
            presentation: second,
            primary: Some(px2),
            secondary: None,
            cache_hit: false,
        }))
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert_eq!(screen.get_quack_screensaver_slide_gen(), gen_before + 1);
    assert!(
        saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
        "automatic slide transition must preserve unattended motion pause"
    );

    // (c) Presence approach resumes Ken Burns immediately; departing pauses it again.
    Screen::set_quack_auto_presence(
        screen,
        &QuackAutoPresenceView {
            near: true,
            zone: "Near".into(),
            ..Default::default()
        },
    );
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
        "presence approach must immediately resume Ken Burns motion"
    );
    Screen::set_quack_auto_presence(
        screen,
        &QuackAutoPresenceView {
            near: false,
            zone: "Empty".into(),
            ..Default::default()
        },
    );
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        saver.motion_paused && screen.get_quack_screensaver_motion_paused(),
        "leaving presence range while still unattended must pause Ken Burns again"
    );

    // (d) User touch activity resumes Ken Burns immediately.
    crate::ui::screen::record_user_activity();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
        "touch activity must immediately resume Ken Burns motion"
    );

    // (e) Manual slide navigation resumes Ken Burns immediately.
    saver.motion_activity_at = stale_at;
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
    saver.manual_scrub_flag.store(true, Ordering::Release);
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
        "manual slide nav must immediately resume Ken Burns motion"
    );
    saver.manual_scrub_flag.store(false, Ordering::Release);

    // (f) Voice activity (non-Home phase) resumes Ken Burns immediately.
    saver.motion_activity_at = stale_at;
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
    saver.poll(&controller, screen, Phase::Listening, false, false);
    assert!(
        !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
        "voice activity must immediately resume Ken Burns motion"
    );

    // (g) Deactivating clears motion_paused and any sticky manual_scrub_flag cleanly.
    saver.motion_activity_at = stale_at;
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(saver.motion_paused && screen.get_quack_screensaver_motion_paused());
    saver.manual_scrub_flag.store(true, Ordering::Release);
    saver.deactivate(screen);
    assert!(!saver.motion_paused && !screen.get_quack_screensaver_motion_paused());
    assert!(
        !saver.manual_scrub_flag.load(Ordering::Acquire),
        "deactivate must clear manual_scrub_flag so future idle auto-entry is never blocked"
    );

    // (h) Boundary scrub (Previous on the first photo returns the same SlideKey) must clear
    // manual_scrub_flag and must NOT disable automatic screensaver entry after exit.
    let _ = controller.runtime().ctx.settings.patch(
        quack_agent::state::SettingsPatch {
            screensaver_enabled: Some(true),
            screensaver_idle_seconds: Some(60),
            ..Default::default()
        },
    );
    let first_again = svc
        .start(None, None, false, "memories", "alternate")
        .unwrap()
        .expect("first slide");
    let mut px3 = SharedPixelBuffer::<Rgba8Pixel>::new(4, 4);
    px3.make_mut_slice()
        .fill(Rgba8Pixel { r: 20, g: 30, b: 40, a: 255 });
    let settings_after = controller.runtime().ctx.settings.get();
    // Pre-activation inactivity > 120s must NOT enter already motion-paused.
    saver.last_activity_at = Instant::now() - Duration::from_secs(300);
    saver.motion_activity_at = Instant::now() - Duration::from_secs(300);
    saver.publish_decoded_slide(
        screen,
        &settings_after,
        DecodedSlide {
            key: SlideKey::from_presentation(&first_again),
            manual: false,
            presentation: first_again,
            primary: Some(px3),
            secondary: None,
            cache_hit: false,
        },
        false,
    );
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(
        !saver.motion_paused && !screen.get_quack_screensaver_motion_paused(),
        "screensaver activation after long idle must start with Ken Burns moving"
    );

    // Tap Previous on the first photo (same slide returned) then exit.
    let _ = svc.prev_slide();
    saver.manual_scrub_flag.store(true, Ordering::Release);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(
        !saver.manual_scrub_flag.load(Ordering::Acquire),
        "unchanged-slide manual scrub (Prev on first photo) must clear manual_scrub_flag"
    );
    svc.stop();
    saver.deactivate(screen);
    saver.last_activity_at = Instant::now() - Duration::from_secs(65);
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        saver.decode_in_flight || saver.active,
        "automatic idle screensaver entry must still fire after Prev on first photo + exit"
    );
}

#[test]
fn fast_downscale_preserves_1600px_without_resize_and_accurately_scales_large_photos() {
    // 1600x1200 cached JPEG matches SINGLE_MAX_EDGE and converts with zero resize.
    let rgb_1600 = image::RgbImage::from_pixel(1600, 1200, image::Rgb([42, 117, 203]));
    let single_buf =
        dynamic_image_to_rgba_buffer(image::DynamicImage::ImageRgb8(rgb_1600), SINGLE_MAX_EDGE);
    assert_eq!((single_buf.width(), single_buf.height()), (1600, 1200));
    let first = single_buf.as_slice()[0];
    assert_eq!(first, Rgba8Pixel { r: 42, g: 117, b: 203, a: 255 });

    // 1600x1200 -> 960x720 diptych fast bilinear preserves smooth gradients and bounds.
    let mut grad = image::RgbImage::new(1600, 1200);
    for y in 0..1200u32 {
        for x in 0..1600u32 {
            let r = ((x * 255) / 1599) as u8;
            let g = ((y * 255) / 1199) as u8;
            grad.put_pixel(x, y, image::Rgb([r, g, 128]));
        }
    }
    let diptych_buf =
        dynamic_image_to_rgba_buffer(image::DynamicImage::ImageRgb8(grad), DIPTYCH_MAX_EDGE);
    assert_eq!((diptych_buf.width(), diptych_buf.height()), (960, 720));
    let mid_row = &diptych_buf.as_slice()[360 * 960..361 * 960];
    assert!(mid_row[0].r <= 2 && mid_row[959].r >= 253);
    assert!(mid_row.windows(2).all(|w| w[0].r <= w[1].r && w[0].a == 255));

    // Oversized 4032x3024 local-folder photo exercises 2x2 box pre-halve + bilinear.
    let big = image::RgbaImage::from_pixel(4032, 3024, image::Rgba([90, 140, 210, 180]));
    let big_single =
        dynamic_image_to_rgba_buffer(image::DynamicImage::ImageRgba8(big.clone()), SINGLE_MAX_EDGE);
    assert_eq!((big_single.width(), big_single.height()), (1600, 1200));
    assert_eq!(
        big_single.as_slice()[big_single.as_slice().len() / 2],
        Rgba8Pixel { r: 90, g: 140, b: 210, a: 180 }
    );
    let big_diptych =
        dynamic_image_to_rgba_buffer(image::DynamicImage::ImageRgba8(big), DIPTYCH_MAX_EDGE);
    assert_eq!((big_diptych.width(), big_diptych.height()), (960, 720));

    // Extreme aspect ratios stay non-zero and clamped within max_edge.
    assert_eq!(fit_within_max_edge(4000, 1, DIPTYCH_MAX_EDGE), (960, 1));
    assert_eq!(fit_within_max_edge(1, 4000, DIPTYCH_MAX_EDGE), (1, 960));
}

#[cfg(feature = "fbdev")]
#[test]
fn rapid_chained_swipes_overlap_prefetch_with_glide_and_never_fall_back_to_fade() {
    use crate::config::Config;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;
    Screen::set_state(screen, "home");
    Screen::set_page(screen, "home");
    Screen::set_still(screen, false);
    Screen::set_night(screen, false, "", false);

    let nav_svc = Arc::clone(svc);
    let scrub = saver.manual_scrub_flag();
    let nav_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let nav_count_cb = Arc::clone(&nav_count);
    Screen::on_quack_screensaver_next(screen, move || {
        nav_count_cb.fetch_add(1, Ordering::AcqRel);
        scrub.store(true, Ordering::Release);
        let before = nav_svc.current_presentation();
        let mut next = nav_svc.next_slide(false, "classic");
        if next.as_ref().map(SlideKey::from_presentation)
            == before.as_ref().map(SlideKey::from_presentation)
        {
            next = nav_svc.next_slide(false, "classic");
        }
        let _ = next;
    });
    let settled_ctrl = Arc::clone(&controller);
    Screen::on_quack_screensaver_commit_settled(screen, move || {
        settled_ctrl.mark_ui_dirty();
    });

    let first = svc
        .start(None, Some("classic"), false, "classic", "alternate")
        .unwrap()
        .expect("first slide");
    let settings = controller.runtime().ctx.settings.get();
    let decoded = decode_slide(&saver.decoded_cache, first, false);
    saver.publish_decoded_slide(screen, &settings, decoded, false);
    saver.poll(&controller, screen, Phase::Home, false, true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while screen.get_quack_screensaver_slot_next().image.size().width == 0
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, false);
    }
    assert!(
        screen.get_quack_screensaver_slot_next().image.size().width > 0,
        "initial slot-next must be warm"
    );

    let window = screen.window();
    let button = PointerEventButton::Left;
    let swipe_left = || {
        let _ = window.take_snapshot().unwrap();
        let start = LogicalPosition::new(960.0, 400.0);
        let end = LogicalPosition::new(420.0, 400.0);
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed { position: start, button });
        window.dispatch_event(WindowEvent::PointerMoved { position: end });
        window.dispatch_event(WindowEvent::PointerReleased { position: end, button });
        slint::platform::update_timers_and_animations();
    };

    // Five consecutive swipes: each starts lookahead prefetch during its glide and cuts at 0 ms.
    for step in 0..5 {
        let gen_before = screen.get_quack_screensaver_slide_gen();
        let prev_key = SlideKey::from_presentation(&svc.current_presentation().unwrap());
        swipe_left();
        let after_key = SlideKey::from_presentation(&svc.current_presentation().unwrap());
        assert_eq!(
            nav_count.load(Ordering::Acquire),
            step + 1,
            "step {step}: next-clicked must fire immediately on lift"
        );
        assert_ne!(
            prev_key, after_key,
            "step {step}: next slide must advance immediately on lift"
        );
        assert!(
            screen.screensaver_gliding(),
            "step {step}: warm swipe must glide smoothly"
        );
        // Poll while gliding: must stage instead of interrupting the glide, and prefetch N+2.
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert_eq!(
            screen.get_quack_screensaver_slide_gen(),
            gen_before,
            "step {step}: slide_gen must wait until glide settles"
        );
        assert!(
            saver.staged_commit.is_some(),
            "step {step}: cached manual slide must stage during glide"
        );

        // Wait for the proportional glide to finish (~100 ms for 42% drag, capped at 165 ms).
        std::thread::sleep(Duration::from_millis(190));
        slint::platform::update_timers_and_animations();
        assert!(!screen.screensaver_gliding(), "step {step}: glide must settle");
        saver.poll(&controller, screen, Phase::Home, false, true);
        assert_eq!(
            screen.get_quack_screensaver_slide_gen(),
            gen_before + 1,
            "step {step}: staged slide must publish on settle"
        );
        assert_eq!(
            screen.get_quack_screensaver_transition_ms(),
            0,
            "step {step}: swipe commit must cut at 0 ms (never 320 ms fade)"
        );

        // Ensure slot-next is ready before the next swipe in the chain.
        let wait_next = Instant::now() + Duration::from_secs(15);
        while screen.get_quack_screensaver_slot_next().image.size().width == 0
            && Instant::now() < wait_next
        {
            std::thread::sleep(Duration::from_millis(10));
            saver.poll(&controller, screen, Phase::Home, false, false);
        }
        assert!(
            screen.get_quack_screensaver_slot_next().image.size().width > 0,
            "step {step}: slot-next must be warm for chained swipe"
        );
    }

    // Cold swipe (empty slot-next): sets swipe-pending and STILL cuts at 0 ms (never 320 ms fade).
    Screen::set_screensaver_neighbor_slot(
        screen,
        NeighborDir::Next,
        &ScreensaverSlideSlotView::default(),
    );
    let gen_cold = screen.get_quack_screensaver_slide_gen();
    swipe_left();
    assert!(
        screen.screensaver_swipe_pending(),
        "cold swipe must mark swipe-pending so Rust skips 320 ms fade"
    );
    let wait_cold = Instant::now() + Duration::from_secs(15);
    while screen.get_quack_screensaver_slide_gen() == gen_cold && Instant::now() < wait_cold {
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, true);
    }
    assert_eq!(screen.get_quack_screensaver_slide_gen(), gen_cold + 1);
    assert_eq!(
        screen.get_quack_screensaver_transition_ms(),
        0,
        "cold swipe must cut at 0 ms instead of regressing to 320 ms fade"
    );

    // Working neighbor: programmatic manual advance (no swipe gesture) retains the 320 ms fade.
    let gen_prog = screen.get_quack_screensaver_slide_gen();
    let _ = svc.next_slide(false, "classic");
    saver.manual_scrub_flag.store(true, Ordering::Release);
    let wait_prog = Instant::now() + Duration::from_secs(15);
    while screen.get_quack_screensaver_slide_gen() == gen_prog && Instant::now() < wait_prog {
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, true);
    }
    assert_eq!(screen.get_quack_screensaver_slide_gen(), gen_prog + 1);
    assert_eq!(
        screen.get_quack_screensaver_transition_ms(),
        320,
        "programmatic manual advance without gesture must retain 320 ms fade"
    );
}

#[cfg(feature = "fbdev")]
#[test]
fn rapid_glide_interruption_works_in_landscape_and_portrait_without_flicker() {
    use crate::ui::renderer::{Kind, prepare_fb};
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    use std::rc::Rc;

    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = display.fb_window().unwrap();
    let w = &display.screen;
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    Screen::set_night(w, false, "", false);
    Screen::set_screensaver_settings(
        w, true, "Enabled", false, false, "classic", 18, 60, "shuffle", false, 18_000,
    );
    let solid = |[r, g, b]: [u8; 3]| {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(64, 64);
        pixels.make_mut_slice().fill(Rgba8Pixel { r, g, b, a: 255 });
        ScreensaverSlideSlotView {
            image: Image::from_rgba8(pixels),
            ..Default::default()
        }
    };
    let assert_rgb = |img: &slint::SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize, want: [u8; 3]| {
        let px = img.as_slice()[y * img.width() as usize + x];
        assert!(
            px.r.abs_diff(want[0]) <= 3 && px.g.abs_diff(want[1]) <= 3 && px.b.abs_diff(want[2]) <= 3,
            "pixel ({x},{y}) = [{},{},{}], want {want:?}",
            px.r,
            px.g,
            px.b
        );
    };
    let red = [200, 24, 32];
    let green = [24, 200, 32];
    let blue = [32, 24, 200];
    let nav = Rc::new(Cell::new(0));
    let nav_next = nav.clone();
    Screen::on_quack_screensaver_next(w, move || nav_next.set(nav_next.get() + 1));
    let settled = Rc::new(Cell::new(0));
    let on_settled = settled.clone();
    Screen::on_quack_screensaver_commit_settled(w, move || on_settled.set(on_settled.get() + 1));

    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800, 1280)] {
        nav.set(0);
        settled.set(0);
        w.set_still(false);
        fb.set_size(slint::PhysicalSize::new(width, height));
        Screen::set_screensaver_slot(w, 0, &solid(red));
        Screen::set_screensaver_neighbor_slot(w, NeighborDir::Next, &solid(green));
        Screen::set_screensaver_active_slot(w, 0);
        Screen::set_screensaver_transition_ms(w, 0);
        Screen::set_screensaver_active(w, true);
        slint::platform::update_timers_and_animations();
        let _ = w.window().take_snapshot().unwrap();

        let x = width as f32 / 2.0;
        let y = height as f32 / 2.0;
        let distance = width / 4;
        let seam = (width - distance) as usize;
        let button = PointerEventButton::Left;

        // Swipe 1: release starts glide AND immediately invokes next-clicked.
        w.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
        w.window().dispatch_event(WindowEvent::PointerPressed { position: LogicalPosition::new(x, y), button });
        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x - distance as f32, y),
        });
        w.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x - distance as f32, y),
            button,
        });
        slint::platform::update_timers_and_animations();
        assert_eq!(nav.get(), 1, "{label}: swipe 1 must dispatch next immediately");
        assert!(w.get_quack_screensaver_gliding(), "{label}: swipe 1 must be gliding");
        assert_eq!(settled.get(), 0, "{label}: commit-settled must not fire before settle/interrupt");

        // Touch down mid-glide: interrupts glide immediately and snaps green full-screen (zero flicker).
        w.window().dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
        w.window().dispatch_event(WindowEvent::PointerPressed { position: LogicalPosition::new(x, y), button });
        slint::platform::update_timers_and_animations();
        assert!(!w.get_quack_screensaver_gliding(), "{label}: touch-down must interrupt active glide");
        assert_eq!(settled.get(), 1, "{label}: touch-down interruption must invoke commit-settled");
        assert_rgb(&w.window().take_snapshot().unwrap(), 20, y as usize, green);

        // Rust publishes green and populates slot-next with blue while the finger stays down.
        Screen::set_screensaver_slot(w, 1, &solid(green));
        Screen::set_screensaver_active_slot(w, 1);
        Screen::set_screensaver_slide_gen(w, w.get_quack_screensaver_slide_gen() + 1);
        Screen::set_screensaver_neighbor_slot(w, NeighborDir::Next, &solid(blue));
        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x - distance as f32, y),
        });
        slint::platform::update_timers_and_animations();
        let chained = w.window().take_snapshot().unwrap();
        assert_rgb(&chained, seam - 2, y as usize, green);
        assert_rgb(&chained, seam + 2, y as usize, blue);
        w.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x - distance as f32, y),
            button,
        });
        slint::platform::update_timers_and_animations();
        assert_eq!(nav.get(), 2, "{label}: chained swipe after interrupted glide must commit cleanly");

        Screen::set_screensaver_active(w, false);
        Screen::clear_screensaver_slots(w);
        slint::platform::update_timers_and_animations();
    }
}

#[cfg(feature = "fbdev")]
#[test]
fn cancelled_prefetch_retries_missing_neighbor_and_stale_cold_slide_does_not_overwrite_newer_nav() {
    use crate::config::Config;
    use crate::ui::renderer::{Kind, prepare_fb};
    use quack_agent::QuackRuntimeConfig;
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.paths.state_dir = temp.path().display().to_string();
    config.audio.backend = "null".into();
    let mut runtime = QuackRuntimeConfig::new(temp.path());
    runtime.screensaver_demo_fixtures = true;
    runtime.screensaver_cache_dir = Some(temp.path().join("photos"));
    let controller =
        QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let mut saver = ScreensaverUiState::new();
    let svc = &controller.runtime().ctx.screensaver;
    Screen::set_state(screen, "home");
    Screen::set_page(screen, "home");
    Screen::set_still(screen, false);
    Screen::set_night(screen, false, "", false);

    let slide_a = svc
        .start(None, Some("classic"), false, "classic", "alternate")
        .unwrap()
        .expect("slide A");
    let slide_b = svc.next_slide(false, "classic").expect("slide B");
    let settings = controller.runtime().ctx.settings.get();
    let decoded_b = decode_slide(&saver.decoded_cache, slide_b.clone(), false);
    saver.publish_decoded_slide(screen, &settings, decoded_b, false);

    // 1. Cancelled Night->Day prefetch must NOT strand Prev when the obsolete worker finishes.
    let (prev_pres, next_pres) = svc.peek_neighbors(false, "classic");
    let prev_pres = prev_pres.expect("prev");
    let next_pres = next_pres.expect("next");
    // Drop slide A from cache so both prev and next are cold.
    lock_cache(&saver.decoded_cache).entries.clear();
    let stale_gen = saver.prefetch_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let prev_key = SlideKey::from_presentation(&prev_pres);
    let next_key = SlideKey::from_presentation(&next_pres);
    saver.prefetch_in_flight_keys.insert(next_key.clone(), stale_gen);
    saver.prefetch_in_flight_keys.insert(prev_key.clone(), stale_gen);
    saver.prefetch_workers_active = 1;
    saver.prefetch_in_flight = true;

    // Night bumps prefetch_gen, then Day returns while stale_gen worker is still running.
    Screen::set_night(screen, true, "", false);
    saver.poll(&controller, screen, Phase::Home, false, true);
    Screen::set_night(screen, false, "", false);
    saver.poll(&controller, screen, Phase::Home, false, true);
    assert!(
        saver.prefetch_pending,
        "reserved keys from a cancelled generation must keep prefetch_pending armed"
    );

    // Obsolete worker finishes only Next and skips Prev; PrefetchFinished must trigger retry for Prev.
    let decoded_next = decode_slide(&saver.decoded_cache, next_pres.clone(), false);
    saver
        .tx
        .send(ScreensaverWorkerMsg::NeighborReady {
            dir: NeighborDir::Next,
            slide: decoded_next,
        })
        .unwrap();
    saver
        .tx
        .send(ScreensaverWorkerMsg::PrefetchFinished {
            batch_gen: stale_gen,
            keys: vec![next_key, prev_key],
            cancelled: true,
        })
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    let deadline = Instant::now() + Duration::from_secs(15);
    while screen.get_quack_screensaver_slot_prev().image.size().width == 0
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, false);
    }
    assert!(
        screen.get_quack_screensaver_slot_prev().image.size().width > 0,
        "skipped Prev from cancelled worker must be retried and populated (prefetch_in_flight={}, pending={}, workers={})",
        saver.prefetch_in_flight,
        saver.prefetch_pending,
        saver.prefetch_workers_active
    );

    // 1b. Non-cancelled PrefetchFinished for the current generation with an uncached/corrupt
    //     neighbor must NOT re-arm prefetch_pending (no unbounded retry loop).
    let cur_gen = saver.prefetch_gen.load(Ordering::Acquire);
    lock_cache(&saver.decoded_cache).entries.clear();
    saver.prefetch_pending = false;
    saver.prefetch_workers_active = 1;
    saver.prefetch_in_flight = true;
    saver
        .tx
        .send(ScreensaverWorkerMsg::PrefetchFinished {
            batch_gen: cur_gen,
            keys: vec![SlideKey::from_presentation(&prev_pres)],
            cancelled: false,
        })
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        !saver.prefetch_pending && !saver.prefetch_in_flight,
        "non-cancelled decode failure must not trigger unbounded prefetch retries"
    );

    // 2. Rapid cold navigation A->B->C: stale SlideReady(B) must NOT publish over C or clear
    //    Slint's swipe-pending flag, and C must cut at 0 ms.
    let _ = slide_a;
    Screen::set_screensaver_neighbor_slot(
        screen,
        NeighborDir::Next,
        &ScreensaverSlideSlotView::default(),
    );
    let slide_c_expected = {
        let nav_svc = Arc::clone(svc);
        let scrub = saver.manual_scrub_flag();
        Screen::on_quack_screensaver_next(screen, move || {
            scrub.store(true, Ordering::Release);
            let _ = nav_svc.next_slide(false, "classic");
        });
        let window = screen.window();
        let _ = window.take_snapshot().unwrap();
        let btn = PointerEventButton::Left;
        let p0 = LogicalPosition::new(960.0, 400.0);
        let p1 = LogicalPosition::new(420.0, 400.0);
        // Cold swipe 1 -> moves service to B1, sets swipe-pending.
        window.dispatch_event(WindowEvent::PointerMoved { position: p0 });
        window.dispatch_event(WindowEvent::PointerPressed { position: p0, button: btn });
        window.dispatch_event(WindowEvent::PointerMoved { position: p1 });
        window.dispatch_event(WindowEvent::PointerReleased { position: p1, button: btn });
        slint::platform::update_timers_and_animations();
        let b1 = svc.current_presentation().unwrap();
        // Cold swipe 2 before B1 publishes -> moves service to C1.
        window.dispatch_event(WindowEvent::PointerMoved { position: p0 });
        window.dispatch_event(WindowEvent::PointerPressed { position: p0, button: btn });
        window.dispatch_event(WindowEvent::PointerMoved { position: p1 });
        window.dispatch_event(WindowEvent::PointerReleased { position: p1, button: btn });
        slint::platform::update_timers_and_animations();
        let c1 = svc.current_presentation().unwrap();
        assert_ne!(b1.primary.guid, c1.primary.guid);
        (b1, c1)
    };
    let (stale_b, current_c) = slide_c_expected;
    let gen_before = screen.get_quack_screensaver_slide_gen();
    let decoded_stale_b = decode_slide(&saver.decoded_cache, stale_b.clone(), true);
    saver.decode_in_flight = true;
    saver
        .tx
        .send(ScreensaverWorkerMsg::SlideReady(decoded_stale_b))
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert!(
        saver.lookup_cached_slide(&stale_b).is_some(),
        "stale B pixels must still be cached in LRU"
    );
    let wait_c = Instant::now() + Duration::from_secs(15);
    while saver.last_requested_slide_key.as_ref() != Some(&SlideKey::from_presentation(&current_c))
        || screen.get_quack_screensaver_slide_gen() == gen_before
    {
        assert!(Instant::now() < wait_c, "timed out waiting for slide C");
        std::thread::sleep(Duration::from_millis(10));
        saver.poll(&controller, screen, Phase::Home, false, false);
    }
    assert_eq!(
        screen.get_quack_screensaver_slide_gen(),
        gen_before + 1,
        "stale B must be skipped so slide_gen increments once directly to C"
    );
    assert_eq!(
        screen.get_quack_screensaver_transition_ms(),
        0,
        "skipping stale B must preserve swipe-pending so C cuts at 0 ms"
    );

    // 3. Late NeighborReady after deactivate must NOT violate inactive cache limits.
    saver.deactivate(screen);
    let inactive_len = lock_cache(&saver.decoded_cache).len();
    let extra_px = PhotoPixels::new(1024, 1024);
    let mut extra_pres = current_c;
    extra_pres.primary.guid = "late-inactive-guid".into();
    saver
        .tx
        .send(ScreensaverWorkerMsg::NeighborReady {
            dir: NeighborDir::Next,
            slide: DecodedSlide {
                key: SlideKey::from_presentation(&extra_pres),
                manual: false,
                presentation: extra_pres.clone(),
                primary: Some(extra_px),
                secondary: None,
                cache_hit: false,
            },
        })
        .unwrap();
    saver.poll(&controller, screen, Phase::Home, false, false);
    assert_eq!(lock_cache(&saver.decoded_cache).len(), inactive_len);
    assert!(saver.lookup_cached_slide(&extra_pres).is_none());
}
