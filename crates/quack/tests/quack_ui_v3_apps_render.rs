// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Native landscape and portrait regression captures for the approved app layouts.

use quack::ui::Screen;
use quack::ui::renderer::{Kind, prepare_fb};
use std::path::Path;

#[test]
fn apps_use_the_citrus_shell_and_bento_tiles() {
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    Screen::set_still(screen, true);
    Screen::set_state(screen, "home");
    Screen::set_page(screen, "apps");
    let pixels = Screen::window(screen).take_snapshot().unwrap();
    let corner = pixels.as_slice()[1];
    assert_eq!([corner.r, corner.g, corner.b], [36, 33, 30], "Citrus shell");
    let header_ink = pixels
        .as_slice()
        .chunks_exact(pixels.width() as usize)
        .take(62)
        .flat_map(|row| &row[20..240])
        .filter(|p| p.r > 220 && p.g > 220 && p.b > 220)
        .count();
    assert!(
        header_ink > 120,
        "Apps title and Back must be visible in the status row"
    );
    let butter = pixels
        .as_slice()
        .iter()
        .filter(|p| [p.r, p.g, p.b] == [255, 218, 135])
        .count();
    assert!(
        butter > 90_000,
        "two full-size butter tiles: {butter} pixels"
    );
}

use quack::ui::{
    HomeControlSheetView, HomeSceneView, HomeTileView, MusicView, QuackWeatherDayView,
    QuackWeatherDayReadingsView, QuackWeatherHourView, QuackWeatherView, SoundPackTileView, YouTubeVideoView,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::path::PathBuf;

fn output_dir() -> PathBuf {
    std::env::var_os("QUACK_UI_QA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../out/ui-qa"))
}

fn photo(name: &str, fallback: &str) -> SharedPixelBuffer<Rgba8Pixel> {
    // The visual review can supply the prototype's original photography. CI uses
    // the checked-in images and exercises exactly the same crop and overlay paths.
    let reference = output_dir()
        .join("reference-images")
        .join(format!("{name}.jpg"));
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../spike-ui/fixtures")
        .join(fallback);
    let path = if reference.is_file() {
        reference
    } else {
        fixture
    };
    let pixels = image::open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .into_rgba8();
    SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height())
}

fn capture(screen: &impl Screen, name: &str, size: (u32, u32)) -> SharedPixelBuffer<Rgba8Pixel> {
    let pixels = Screen::window(screen).take_snapshot().unwrap();
    assert_eq!((pixels.width(), pixels.height()), size, "{name}");
    let expected_shell = match name {
        "apps-night" => Some([0, 0, 0]),
        "apps-alabaster" => Some([235, 231, 220]),
        "sound-stage" | "sound-stage-controls" | "sound-stage-shell-he"
        | "video" | "cameras-expanded" | "climate" => None,
        _ => Some([36, 33, 30]),
    };
    if let Some(expected) = expected_shell {
        let corner = pixels.as_slice()[1];
        assert_eq!([corner.r, corner.g, corner.b], expected, "{name} shell");
    }
    let role_coverage = match name {
        "music-lyrics" | "music-cover" => Some(([45, 41, 37], 100_000)),
        "weather" => Some(([99, 215, 239], 150_000)),
        "smart-home" => Some(([255, 218, 135], 100_000)),
        "sounds-home" => Some(([255, 218, 135], 30_000)),
        "sound-stage-controls" => Some(([255, 218, 135], 16_000)),
        "cameras-split" => Some(([255, 218, 135], 9_000)),
        _ => None,
    };
    if let Some((role, minimum)) = role_coverage {
        let count = pixels
            .as_slice()
            .iter()
            .filter(|p| [p.r, p.g, p.b] == role)
            .count();
        assert!(
            count > minimum,
            "{name} {size:?}: {count} pixels of {role:?}"
        );
    }
    let orientation = if size.0 > size.1 {
        "landscape"
    } else {
        "portrait"
    };
    let dir = output_dir();
    std::fs::create_dir_all(&dir).unwrap();
    image::save_buffer(
        dir.join(format!("{orientation}-{name}.png")),
        pixels.as_bytes(),
        size.0,
        size.1,
        image::ColorType::Rgba8,
    )
    .unwrap();
    pixels
}

fn tap(window: &slint::Window, x: f32, y: f32) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let position = slint::LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

fn family_home(w: &impl Screen, size: (u32, u32)) {
    let devices = [
        ("kitchen", "Kitchen Island", "light", "80%", true),
        ("sofa", "Sofa Lamp", "light", "Warm", true),
        ("garden", "Garden Blinds", "blinds", "Closed", false),
        ("thermostat", "Thermostat", "climate", "22°", true),
        ("espresso", "Espresso", "plug", "Off", false),
        ("lamp", "Night Lamp", "light", "Off", false),
    ]
    .map(|(id, name, kind, detail, on)| HomeTileView {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
        detail: detail.into(),
        on,
        level: if id == "kitchen" { 80 } else { -1 },
        available: true,
        has_controls: true,
        ..Default::default()
    });
    let scenes = ["Dinner", "Movie", "Goodnight", "All off"].map(|name| HomeSceneView {
        id: name.to_lowercase(),
        name: name.into(),
        ..Default::default()
    });
    w.set_home_guest_available(true);
    w.set_home_presence(None, "ready");
    w.set_home_tiles(&devices);
    w.set_home_scenes(&scenes);
    w.set_page("home-app");
    capture(w, "smart-home", size);
    w.set_home_control_sheet(&HomeControlSheetView {
        open: true,
        id: "thermostat".into(),
        name: "Climate".into(),
        room: "Living room".into(),
        current_temp: "24.5°".into(),
        kind: "climate".into(),
        on: true,
        available: true,
        hvac_mode: "cool".into(),
        target_temp: 22.0,
        min_temp: 16.0,
        max_temp: 30.0,
        temp_step: 0.5,
        fan_mode: "auto".into(),
        swing_mode: "off".into(),
        hvac_modes: ["off", "cool", "heat", "auto", "dry", "fan_only"]
            .map(String::from)
            .into(),
        fan_modes: ["auto", "low", "medium", "high"].map(String::from).into(),
        swing_modes: ["off", "vertical", "horizontal", "both"]
            .map(String::from)
            .into(),
        ..Default::default()
    });
    capture(w, "climate", size);
    w.set_home_control_sheet(&HomeControlSheetView::default());
}

fn weather(w: &impl Screen, size: (u32, u32)) {
    let hourly: Vec<_> = ["Now", "08:00", "09:00", "10:00", "11:00"]
        .into_iter()
        .zip([22, 22, 23, 24, 25])
        .map(|(time, temp)| QuackWeatherHourView {
            time: time.into(),
            kind: "sunny".into(),
            temp: format!("{temp}°"),
            ..Default::default()
        })
        .collect();
    let daily: Vec<_> = ["Today", "Sun", "Mon", "Tue", "Wed"]
        .into_iter()
        .zip([25, 24, 21, 22, 24])
        .zip([16, 15, 14, 15, 16])
        .enumerate()
        .map(|(i, ((day, high), low))| QuackWeatherDayView {
            day: day.into(),
            date: [
                "Saturday, Dec 5",
                "Sunday, Dec 6",
                "Monday, Dec 7",
                "Tuesday, Dec 8",
                "Wednesday, Dec 9",
            ][i]
                .into(),
            kind: if i == 3 { "partlycloudy" } else { "sunny" }.into(),
            condition: if i == 3 { "Partly cloudy" } else { "Sunny" }.into(),
            low: format!("{low}°"),
            high: format!("{high}°"),
            low_frac: (low - 14) as f32 / 11.0,
            high_frac: (high - 14) as f32 / 11.0,
            precip: "20%".into(),
            rain: "Mostly dry".into(),
            sunlight: "06:32 – 16:41".into(),
            ..Default::default()
        })
        .collect();
    let day_readings = daily.iter().enumerate().map(|(i, day)| {
        let mut readings = QuackWeatherDayReadingsView {
            date: day.date.clone(),
            sunlight: day.sunlight.clone(),
            ..Default::default()
        };
        if i == 3 {
            readings.hours = ["07:00", "10:00", "13:00", "16:00", "20:00"]
                .into_iter().zip([15, 19, 22, 20, 17])
                .map(|(time, temp)| QuackWeatherHourView {
                    time: time.into(),
                    kind: "partlycloudy".into(),
                    temp: format!("{temp}°"),
                    ..Default::default()
                }).collect();
            readings.wind = "14 km/h".into();
            readings.uv = "5".into();
            readings.feels = "21°".into();
            readings.cue = "Breezy and mild".into();
        }
        readings
    }).collect();
    w.set_quack_weather(&QuackWeatherView {
        ready: true,
        temperature: "22°".into(),
        is_day: true,
        condition_label: "Sunny".into(),
        condition_kind: "sunny".into(),
        high_low: "High 25° · Low 16°".into(),
        hourly,
        daily,
        day_readings,
        ..Default::default()
    });
    w.set_page("weather");
    capture(w, "weather", size);
    // The forecast switch precedes the clock and talk key, or just the key in portrait.
    let switch_x = size.0 as f32 - if size.0 > size.1 { 290.0 } else { 164.0 };
    tap(w.window(), switch_x, 44.0);
    capture(w, "weather-daily", size);
    tap(w.window(), size.0 as f32 * 0.12, size.1 as f32 * 0.89);
    let detail = capture(w, "weather-day-limited", size);
    assert!(
        detail
            .as_slice()
            .iter()
            .any(|p| [p.r, p.g, p.b] == [158, 230, 255]),
        "day detail rain card"
    );
    tap(w.window(), 48.0, 36.0);
    tap(w.window(), size.0 as f32 * 0.69, size.1 as f32 * 0.89);
    let populated = capture(w, "weather-day-shell", size);
    let (top, bottom) = if size.0 == 800 { (683, 957) } else { (452, 611) };
    for x in [24, size.0-25] {
        for y in [top, bottom] {
            let p = populated.as_slice()[(y*size.0+x) as usize];
            assert_eq!([p.r,p.g,p.b], [36,33,30], "hourly strip corner ({x},{y})");
        }
    }
    let edge = populated.as_slice()[(top*size.0+50) as usize];
    assert_eq!([edge.r,edge.g,edge.b], [255,249,220]);
    let has_uv_card = |pixels: &SharedPixelBuffer<Rgba8Pixel>| pixels.as_slice().iter()
        .any(|p| [p.r, p.g, p.b] == [250, 255, 219]);
    assert!(has_uv_card(&populated) && !has_uv_card(&detail), "UV belongs to the selected day");
}

#[cfg(target_os = "linux")]
fn cameras(w: &impl Screen, size: (u32, u32)) {
    use quack::cameras::{CameraWallTile, CameraWallView};
    use quack_agent::cameras::CameraStatus;
    let tiles = || {
        [
            ("nursery", "Nursery", "youtube/airplay-cover.png"),
            ("entrance", "Entrance", "youtube/woodshop-craft.png"),
        ]
        .map(|(id, name, fixture)| CameraWallTile {
            id: id.into(),
            name: name.into(),
            status: CameraStatus::Live,
            frame: Some(photo(id, fixture)),
            has_audio: true,
            unmuted: id == "nursery",
            retry_seconds: 0,
        })
    };
    let wall = |tiles, layout| CameraWallView {
        tiles,
        layout,
        choices: vec![],
        presets: vec![],
        constant_monitor: true,
    };
    let actions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = actions.clone();
    w.on_camera_action(move |action, slot, _| observed.borrow_mut().push((action, slot)));
    w.set_camera_wall(&wall(Vec::from(tiles()), 2));
    w.set_page("cameras");
    capture(w, "cameras-split", size);
    let (x, y) = if size.0 > size.1 {
        (0.75, 0.5)
    } else {
        (0.5, 0.76)
    };
    tap(w.window(), size.0 as f32 * x, size.1 as f32 * y);
    assert!(
        actions.borrow().contains(&("focus".into(), 1)),
        "tap focuses Entrance"
    );
    w.set_camera_wall(&wall(tiles().into_iter().skip(1).collect(), 1));
    let expanded = capture(w, "cameras-expanded", size);
    let center = (size.0 as f32 / 2.0, size.1 as f32 / 2.0);
    tap(w.window(), center.0, center.1);
    assert!(actions.borrow().contains(&("back".into(), 0)), "restore the grid");

    // With one camera already selected, Fit is purely visual. It must not
    // replace the stream or leave Cameras when tapped a second time.
    actions.borrow_mut().clear();
    let overview = capture(w, "cameras-single", size);
    tap(w.window(), center.0, center.1);
    let fit = w.window().take_snapshot().unwrap();
    assert!(fit.as_bytes() == expanded.as_bytes(), "both paths should show the same full frame");
    assert!(fit.as_bytes() != overview.as_bytes(), "the camera header must disappear");
    tap(w.window(), center.0, center.1);
    let restored = w.window().take_snapshot().unwrap();
    assert!(restored.as_bytes() == overview.as_bytes(), "restore one-camera overview");
    assert!(actions.borrow().iter().all(|(action, _)| action == "touch"));

    let mut grid = Vec::from(tiles());
    for (id, name) in [("garden", "Garden"), ("living", "Living room")] {
        let mut tile = tiles().into_iter().next().unwrap();
        tile.id = id.into();
        tile.name = name.into();
        tile.unmuted = false;
        grid.push(tile);
    }
    w.set_camera_wall(&wall(grid, 4));
    capture(w, "cameras-four", size);
}

fn sound_packs() -> [SoundPackTileView; 6] {
    let art = |name, fallback| Image::from_rgba8(photo(name, fallback));
    [
        (
            "mallard",
            "Mallard Duck",
            "ברווז ברכיה · Утка-кряква",
            "sounds/mallard-duck.png",
        ),
        (
            "alien",
            "Tiny Alien",
            "חייזר קטן · Пришелец",
            "sounds/alien-underwater.png",
        ),
        (
            "truck",
            "Dump Truck",
            "משאית עפר · Самосвал",
            "sounds/dump-truck.png",
        ),
        (
            "reef",
            "Creating whale sound",
            "50%",
            "youtube/deep-ocean.png",
        ),
        (
            "piano",
            "Rain Piano",
            "פסנתר בגשם · Пианино",
            "youtube/rainy-lullaby.png",
        ),
        (
            "reef",
            "Coral Reef",
            "שונית אלמוגים · Риф",
            "youtube/deep-ocean.png",
        ),
    ]
    .map(|(name, title, subtitle, fixture)| SoundPackTileView {
        id: title.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        thumb: art(name, fixture),
        pinned: name == "truck",
        generated: name == "alien" || title.starts_with("Creating"),
        generating: title.starts_with("Creating"),
        progress: 0.5,
        ..Default::default()
    })
}

fn render_apps(w: &impl Screen, size: (u32, u32)) {
    w.set_still(true);
    w.set_state("home");
    w.set_clock("07:24");
    w.set_night(false, "", false);
    w.set_palette("citrus");
    w.set_ha_configured(true);
    w.set_cameras_available(true);
    w.set_page("apps");
    capture(w, "apps", size);
    let art = |name, fallback| Image::from_rgba8(photo(name, fallback));
    let packs = sound_packs();
    let mut ready = packs.clone();
    ready[3] = SoundPackTileView {
        id: "jet".into(),
        title: "Fighter Jet".into(),
        thumb: art("jet", "sounds/thumbs/jet.png"),
        ..Default::default()
    };
    w.set_sounds_library_packs(&ready);
    w.set_sounds_library_filters("all", "Sort: Latest Heard", "All");
    w.set_page("sounds-library");
    capture(w, "sounds-home", size);
    slint::platform::update_timers_and_animations();
    assert_eq!(w.sounds_visible_count(), 3);
    let (open, opened) = std::sync::mpsc::channel();
    w.on_sounds_pack_opened(move |id| open.send(id).unwrap());
    // All sounds occupies the leading tile in the bottom row in either orientation.
    tap(w.window(), 140.0, size.1 as f32 - 112.0);
    capture(w, "sounds", size);
    slint::platform::update_timers_and_animations();
    assert_eq!(w.sounds_visible_count(), 6);
    assert!(opened.try_recv().is_err(), "browsing should not play a sound");
    w.set_sounds_library_packs(&packs);
    w.set_ui_language("he");
    let library = capture(w, "sounds-shell-he", size);
    let w_px = size.0 as usize;
    let lit = |x: usize, y: usize| library.as_slice()[y * w_px + x].r > 140;
    // Just above the shaft, only the right half contains the arrowhead.
    assert!((w_px - 35..w_px - 26).any(|x| lit(x, 51)));
    assert!((w_px - 45..w_px - 37).all(|x| !lit(x, 51)));

    // The half-complete whale tile at index 3 should fill from the right in Hebrew.
    let (cols, rows) = if size.0 < size.1 { (2, 3) } else { (3, 2) };
    let gap = 18.0;
    let edge = 28.0;
    let top = 108.0;
    let card_w = (size.0 as f32 - 2.0 * edge - (cols - 1) as f32 * gap) / cols as f32;
    let card_h = (size.1 as f32 - top - edge - (rows - 1) as f32 * gap) / rows as f32;
    let first_x = size.0 as f32 - edge - card_w / 2.0;
    let first_y = top + card_h / 2.0;
    let pending_x = first_x - (3 % cols) as f32 * (card_w + gap);
    let pending_y = first_y + (3 / cols) as f32 * (card_h + gap);
    let filled = |fraction: f32| {
        let x = (pending_x + fraction * (card_w - 100.0)).round() as usize;
        let y = (pending_y + 37.0).round() as usize;
        let p = library.as_slice()[y * w_px + x];
        [p.r, p.g, p.b] == [38, 51, 55]
    };
    assert!(filled(0.25) && !filled(-0.25), "RTL progress starts at the right edge {size:?}");
    tap(w.window(), pending_x, pending_y);
    assert!(opened.try_recv().is_err(), "an unfinished sound cannot play");
    tap(w.window(), first_x, first_y);
    assert_eq!(opened.try_recv().unwrap(), packs[0].id, "first photo on the right");
    w.set_ui_language("en");
    w.set_sounds_fullbleed(
        "Mallard Duck",
        "ברווז ברכיה · Утка-кряква",
        packs[0].thumb.clone(),
        false,
        "",
    );
    w.set_sounds_framing(0.52, 0.25, "cover");
    capture(w, "sound-stage", size);
    assert!(!w.get_sounds_controls_visible());
    let (replay, replays) = std::sync::mpsc::channel();
    w.on_sounds_again(move || replay.send(()).unwrap());
    tap(w.window(), size.0 as f32 / 2.0, size.1 as f32 / 2.0);
    assert_eq!(replays.try_iter().count(), 1, "one replay per photo tap");
    assert!(w.get_sounds_controls_visible(), "a photo tap reveals the controls");
    capture(w, "sound-stage-controls", size);
    w.set_sounds_pinned(true);
    w.set_ui_language("he");
    w.set_sounds_fullbleed(
        "ברווז ברכיה", "Mallard Duck · Утка-кряква", packs[0].thumb.clone(), false, "",
    );
    // A new title dismisses controls. Let that change settle before revealing them again.
    w.window().take_snapshot().unwrap();
    tap(w.window(), size.0 as f32 / 2.0, size.1 as f32 / 2.0);
    assert_eq!(replays.try_iter().count(), 1);
    let rtl = capture(w, "sound-stage-shell-he", size);
    let pinned = rtl.as_slice().chunks_exact(w_px)
        .skip(size.1 as usize - 114)
        .take(50)
        .flat_map(|row| &row[66..116])
        .filter(|p| [p.r, p.g, p.b] == [255, 218, 135])
        .count();
    assert!(pinned > 40, "RTL pinned key beside the other actions at bottom left");
    let (pin, pins) = std::sync::mpsc::channel();
    w.on_sounds_active_pin_toggled(move || pin.send(()).unwrap());
    tap(w.window(), 90.0, size.1 as f32 - 90.0);
    assert_eq!(pins.try_iter().count(), 1, "tap the mirrored Unpin key");
    assert!(replays.try_recv().is_err(), "Unpin must not replay the photo");
    w.set_ui_language("en");
    w.set_sounds_pinned(false);
    w.clear_sounds_fullbleed();
    let videos = [
        (
            "pond-morning",
            "Morning Mallards by the Pond",
            "Nature Calm",
            "04:18",
            "Nature",
            0,
        ),
        (
            "big-trucks",
            "Dump Trucks at Work",
            "Little Machines",
            "06:42",
            "Kids",
            2,
        ),
        (
            "deep-ocean",
            "Glowing Reefs · Deep Ocean",
            "Blue Planet",
            "11:05",
            "Nature",
            3,
        ),
        (
            "rainy-lullaby",
            "Soft Rain Piano Lullaby",
            "Evening Notes",
            "24:00",
            "Music",
            4,
        ),
    ]
    .map(|(id, title, channel, duration, category, index)| YouTubeVideoView {
        category: category.into(),
        id: id.into(),
        title: title.into(),
        channel: channel.into(),
        duration: duration.into(),
        thumb: packs[index].thumb.clone(),
    });
    w.set_youtube_receiver_available(true, true);
    w.set_youtube_browse(&videos, "All");
    w.set_page("youtube");
    let browse = capture(w, "youtube", size);
    let grid_top = 144u32;
    let card_h = if size.0 > size.1 {
        (size.1 - grid_top - 24 - 16) / 2
    } else {
        let card_w = (size.0 - 48 - 16) / 2;
        ((card_w * 9 + 8) / 16) + 92
    };
    let row_end = grid_top + card_h;
    let footer = browse.as_slice()[((row_end - 82) * size.0 + 90) as usize];
    assert_eq!(
        [footer.r, footer.g, footer.b],
        [45, 41, 37],
        "YouTube footer begins below its photo"
    );
    w.set_youtube_playback(
        true,
        packs[2].thumb.clone(),
        "Dump Trucks at Work",
        "Little Machines · 1080p",
        "02:14",
        "06:42",
        0.33,
        false,
    );
    capture(w, "video", size);
    w.set_youtube_playback(false, Image::default(), "", "", "", "", 0.0, false);
    w.set_music(Some(&MusicView {
        title: "Midnight in the Greenhouse".into(),
        artist: "Nils Frahm".into(),
        source: "Apple Music".into(),
        album: "Spaces".into(),
    }));
    w.set_music_cover(Some(art("album", "youtube/airplay-cover.png")), false);
    w.set_music_lyrics(
        "Soft rain taps the kitchen glass",
        "Golden light across the quiet room",
        "Slowly drifting into midnight blue",
        "Every note hangs warm and still",
    );
    w.set_page("airplay");
    w.set_music_lyrics_open(true);
    capture(w, "music-lyrics", size);
    w.set_music_lyrics_open(false);
    capture(w, "music-cover", size);
    w.set_music(None);
    family_home(w, size);
    #[cfg(target_os = "linux")]
    cameras(w, size);
    weather(w, size);
    w.set_page("apps");
    w.set_palette("alabaster");
    capture(w, "apps-alabaster", size);
    w.set_night(true, "", false);
    capture(w, "apps-night", size);
}

#[test]
fn native_app_gallery() {
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    for size in [(1280, 800), (800, 1280)] {
        display
            .fb_window()
            .unwrap()
            .set_size(slint::PhysicalSize::new(size.0, size.1));
        render_apps(&display.screen, size);
    }
}

// Exercise the app components in isolation alongside the shell integration gallery.
// The fixture contains data and bindings only. Production Slint draws every pixel.
slint::slint! {
    import { CasaScreen, CasaBridge } from "../../spike-ui/ui/casa.slint";
    import { MirrorHomeButton } from "../../spike-ui/ui/design/companion-types.slint";
    import { Theme } from "../../spike-ui/ui/design/tokens.slint";
    import { TrayNotice } from "../../spike-ui/ui/design/quack-components.slint";
    import { QuackWeatherApp, QuackWeatherDay, QuackWeatherHour, WeatherDayReadings } from "../../spike-ui/ui/design/quack-weather.slint";
    import { QuackAirPlayApp, QuackYouTubeApp, YouTubeVideoRow } from "../../spike-ui/ui/design/quack-media.slint";
    import { QuackMintHomeApp, MintDevice } from "../../spike-ui/ui/design/quack-home-presence.slint";
    import { QuackSoundsOverlay, QuackAppsLauncher, QuackSoundsLibrary, SoundPackTile, SoundPackFraming } from "../../spike-ui/ui/design/quack-libraries.slint";
    import "../../spike-ui/fixtures/fonts/DMSans-Regular-subset.ttf";
    import "../../spike-ui/fixtures/fonts/DMSans-Bold-subset.ttf";
    import "../../spike-ui/fixtures/fonts/DMSans-Regular-tnum-subset.ttf";
    import "../../spike-ui/fixtures/fonts/DMSans-Medium-tnum-subset.ttf";
    import "../../spike-ui/fixtures/fonts/DMSans-Bold-tnum-subset.ttf";
    import "../../spike-ui/fixtures/fonts/Heebo-Regular.ttf";
    export component AppInputFixture inherits Window {
        default-font-family: "DM Sans";
        in property <string> page;
        in property <string> language: "en";
        in property <image> photo;
        in property <[YouTubeVideoRow]> videos;
        in property <[MintDevice]> devices;
        in property <[SoundPackTile]> packs;
        in property <[SoundPackFraming]> framing;
        in property <string> receipt;
        in property <bool> still;
        out property <float> home-scale: mirror.transform-scale;
        callback motion-mode(bool);
        motion-mode(night) => { Theme.is-night = night; CasaBridge.visible = true; }
        callback slide(float);
        slide(y) => { CasaBridge.slide-animated = true; CasaBridge.slide = y * 1px; }
        if root.page == "casa": CasaScreen { still: root.still; }
        mirror := MirrorHomeButton { x: 0px; y: 0px; visible: root.page == "mirror-button"; still: root.still; }
        if root.page == "notice": TrayNotice {
            x: 0px; y: 0px; width: 400px; rtl: true; action: "Play";
            removed => { root.undone = "dismiss"; }
            acted => { root.undone = "play"; }
        }
        in-out property <string> undone;
        if root.page == "sounds-framed": QuackSoundsLibrary { packs: root.packs; pack-framing: root.framing; still: true; }
        if root.page == "launcher": QuackAppsLauncher { clock: "07:24"; ha-configured: true; cameras-available: true; still: true; }
        if root.page == "smart-home-scene": QuackMintHomeApp {
            clock: "07:24"; connection: "ready"; still: true; devices: root.devices;
            scenes: [{id:"dinner",name:"Dinner",active:true},{id:"movie",name:"Movie"},{id:"night",name:"Goodnight"},{id:"off",name:"All off"}];
            scene-undo-receipt: root.receipt;
            undo-scene(receipt) => { root.undone = receipt; }
        }
        in property <[QuackWeatherDay]> days;
        in property <[WeatherDayReadings]> readings;
        if root.page == "weather-day": weather := QuackWeatherApp {
            portrait: root.width < root.height; language: root.language; clock: "07:24";
            daily: root.days; day-readings: root.readings; still: true;
            init => { self.open-detail("daily",3); }
        }
        if root.page == "music-hud": QuackAirPlayApp {
            clock: "07:24"; playing: true; cover: root.photo; title: "Midnight in the Greenhouse";
            artist: "Nils Frahm"; source: "Apple Music"; lyrics-open: true;
            volume-percent: 55; volume-hud-open: true; still: true;
            lyric-prev: "Soft rain taps the kitchen glass"; lyric-current: "Golden light across the quiet room";
            lyric-next: "Slowly drifting into midnight blue"; lyric-next2: "Every note hangs warm and still";
        }
        if root.page == "youtube-categories": QuackYouTubeApp {
            clock: "07:24"; still: true; discoverable: true; videos: root.videos;
            video-categories: [{id:"pond-morning",label:"Nature"},{id:"big-trucks",label:"Kids"},
                {id:"deep-ocean",label:"Nature"},{id:"rainy-lullaby",label:"Music"}];
        }
        if root.page == "sound-stage-he": QuackSoundsOverlay {
            rtl: true; title: "ברווז ברכיה"; subtitle: "Mallard Duck · Утка-кряква";
            pinned: true; controls-visible: true; still: true; image: root.photo; focal-x: 0.52; focal-y: 0.25;
        }
    }
}

#[test]
fn night_and_reduced_motion_freeze_casa_and_mirror() {
    use slint::ComponentHandle;
    use slint::platform::{WindowEvent, PointerEventButton};

    let display = quack::ui::platform_fb::install().unwrap();
    display.set_size(slint::PhysicalSize::new(800, 1280));
    let fixture = AppInputFixture::new().unwrap();
    for night in [false, true] {
        fixture.set_still(!night);
        fixture.invoke_motion_mode(night);
        fixture.set_page("mirror-button".into());
        fixture.window().take_snapshot().unwrap();
        let position = slint::LogicalPosition::new(28.0, 28.0);
        let button = PointerEventButton::Left;
        fixture.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        assert!((fixture.get_home_scale() - 0.94).abs() < 0.001);
        fixture.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(fixture.get_home_scale(), 1.0);

        fixture.set_page("casa".into());
        fixture.invoke_slide(0.0);
        let first = fixture.window().take_snapshot().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(80));
        slint::platform::update_timers_and_animations();
        let later = fixture.window().take_snapshot().unwrap();
        assert!(first.as_bytes() == later.as_bytes(), "Casa loader moved during stillness");
        fixture.invoke_slide(100.0);
        let shifted = fixture.window().take_snapshot().unwrap();
        assert!(shifted.as_bytes() != first.as_bytes(), "Casa must move on frame one (night={night})");
        std::thread::sleep(std::time::Duration::from_millis(420));
        slint::platform::update_timers_and_animations();
        let settled = fixture.window().take_snapshot().unwrap();
        assert!(shifted.as_bytes() == settled.as_bytes(), "Casa must finish on frame one (night={night})");
    }
}

#[test]
fn native_app_bound_inputs() {
    use slint::{ComponentHandle, ModelRc};
    let display = quack::ui::platform_fb::install().unwrap();
    let fixture = AppInputFixture::new().unwrap();
    let days = ["Today", "Sun", "Mon", "Tue", "Wed"]
        .into_iter()
        .zip([25, 24, 21, 22, 24])
        .zip([16, 15, 14, 15, 16])
        .enumerate()
        .map(|(i, ((day, high), low))| QuackWeatherDay {
            day: day.into(),
            date: [
                "Saturday, Dec 5",
                "Sunday, Dec 6",
                "Monday, Dec 7",
                "Tuesday, Dec 8",
                "Wednesday, Dec 9",
            ][i]
                .into(),
            kind: "partlycloudy".into(),
            condition: "Partly cloudy · Mild afternoon".into(),
            low: format!("{low}°").into(),
            high: format!("{high}°").into(),
            low_frac: (low - 14) as f32 / 11.0,
            high_frac: (high - 14) as f32 / 11.0,
            precip: "20%".into(),
            rain: "Mostly dry".into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let devices = [
        ("Kitchen Island", "light", "80%"),
        ("Sofa Lamp", "light", "Warm"),
        ("Garden Blinds", "blinds", "Closed"),
        ("Thermostat", "climate", "22°"),
        ("Espresso", "plug", "Off"),
        ("Night Lamp", "light", "Off"),
    ]
    .map(|(name, kind, detail)| MintDevice {
        id: name.into(),
        name: name.into(),
        kind: kind.into(),
        detail: detail.into(),
        on: detail != "Off" && detail != "Closed",
        available: true,
        level: -1,
        ..Default::default()
    });
    fixture.set_devices(ModelRc::from(&devices[..]));
    let packs = sound_packs();
    let framing = packs
        .iter()
        .zip([
            (0.52, 0.14),
            (0.55, 0.62),
            (0.54, 0.12),
            (0.50, 0.45),
            (0.50, 0.42),
            (0.50, 0.45),
        ])
        .map(|(p, (focal_x, focal_y))| SoundPackFraming {
            id: p.id.as_str().into(),
            focal_x,
            focal_y,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let tiles = packs.map(|p| SoundPackTile {
        id: p.id.as_str().into(),
        title: p.title.as_str().into(),
        subtitle: p.subtitle.as_str().into(),
        thumb: p.thumb,
        pinned: p.pinned,
        generated: p.generated,
        generating: p.generating,
        progress: p.progress,
        ..Default::default()
    });
    fixture.set_packs(ModelRc::from(&tiles[..]));
    fixture.set_framing(ModelRc::from(&framing[..]));
    fixture.set_days(ModelRc::from(&days[..]));
    let hours = ["07:00", "10:00", "13:00", "16:00", "20:00"]
        .into_iter()
        .zip([15, 19, 22, 20, 16])
        .map(|(time, temp)| QuackWeatherHour {
            time: time.into(),
            kind: "partlycloudy".into(),
            temp: format!("{temp}°").into(),
            precip: "10%".into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let readings = days
        .iter()
        .map(|d| WeatherDayReadings {
            date: d.date.clone(),
            hours: ModelRc::from(&hours[..]),
            sunlight: "06:32 – 16:41".into(),
            wind: "14 km/h NW".into(),
            uv: "5".into(),
            feels: "21°".into(),
            cue: "Breezy and mild · Hoodie for the park".into(),
        })
        .collect::<Vec<_>>();
    fixture.set_readings(ModelRc::from(&readings[..]));
    let videos = [
        (
            "mallard",
            "pond-morning",
            "Morning Mallards by the Pond",
            "Nature Calm",
            "04:18",
        ),
        (
            "truck",
            "big-trucks",
            "Dump Trucks at Work",
            "Little Machines",
            "06:42",
        ),
        (
            "reef",
            "deep-ocean",
            "Glowing Reefs · Deep Ocean",
            "Blue Planet",
            "11:05",
        ),
        (
            "piano",
            "rainy-lullaby",
            "Soft Rain Piano Lullaby",
            "Evening Notes",
            "24:00",
        ),
    ]
    .map(|(name, id, title, channel, duration)| YouTubeVideoRow {
        id: id.into(),
        title: title.into(),
        channel: channel.into(),
        duration: duration.into(),
        thumb: Image::from_rgba8(photo(name, &format!("youtube/{id}.png"))),
    });
    fixture.set_videos(ModelRc::from(&videos[..]));
    for (orientation, width, height) in [("landscape", 1280, 800), ("portrait", 800, 1280)] {
        display.set_size(slint::PhysicalSize::new(width, height));
        fixture.set_page("notice".into());
        fixture.window().take_snapshot().unwrap();
        tap(fixture.window(), 36.0, 39.0);
        assert_eq!(fixture.get_undone().as_str(), "dismiss");
        tap(fixture.window(), 100.0, 39.0);
        assert_eq!(fixture.get_undone().as_str(), "play");
        for name in [
            "launcher",
            "sounds-framed",
            "smart-home-scene",
            "weather-day",
            "music-hud",
            "youtube-categories",
            "sound-stage-he",
        ] {
            fixture.set_page(name.into());
            fixture.set_photo(Image::from_rgba8(if name == "music-hud" {
                photo("album", "youtube/airplay-cover.png")
            } else {
                photo("mallard", "sounds/mallard-duck.png")
            }));
            let pixels = fixture.window().take_snapshot().unwrap();
            assert_eq!((pixels.width(), pixels.height()), (width, height));
            let dir = output_dir();
            std::fs::create_dir_all(&dir).unwrap();
            image::save_buffer(
                dir.join(format!("{orientation}-{name}.png")),
                pixels.as_bytes(),
                width,
                height,
                image::ColorType::Rgba8,
            )
            .unwrap();
            if name == "smart-home-scene" {
                let receipt = format!("scene-{orientation}");
                fixture.set_receipt(receipt.as_str().into());
                fixture.set_undone("".into());
                tap(fixture.window(), width as f32 - 75.0, 102.0);
                assert_eq!(fixture.get_undone().as_str(), receipt);
            }
            if name == "weather-day" {
                for rgb in [
                    [158, 230, 255],
                    [255, 218, 135],
                    [255, 249, 220],
                    [250, 255, 219],
                ] {
                    assert!(
                        pixels
                            .as_slice()
                            .iter()
                            .filter(|p| [p.r, p.g, p.b] == rgb)
                            .count()
                            > 7000,
                        "{orientation} metric {rgb:?}"
                    );
                }
            }
        }
    }
}
