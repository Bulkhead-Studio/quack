// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Headless visual QA and layout checks for Project Quack screens.
//!
//! Renders PNGs into `<workspace>/out/ui-qa/` using Slint's software headless renderer
//! (`Kind::Headless`, zero audio playback) and verifies layout invariants across Clock, Voice Mode,
//! Full-Bleed Quack Voices (Sounds), and Apps Launcher modes.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use quack::presence::GatheringSlot;
use quack::ui::bidi::wrap_rtl_isolate;
use quack::ui::renderer::{Kind, prepare_fb};
use quack::ui::screen::save_png;
use quack::ui::sounds_bench::validate_pack_visual;
use quack::ui::{
    CardView, FamilySpriteView, HomeControlSheetView, HomeSceneView,
    HomeTileView, JobCardView, MusicView, QuackSettingsView, Screen, SoundPackTileView,
    WakeEnrollView, WakePresetItemView, WakeWordItemView, WakeWordsPageView, YouTubeVideoView,
};
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn load_fullbleed_png(path: &Path) -> Image {
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("png header");
    let mut data = vec![0u8; reader.output_buffer_size().expect("png buffer size")];
    let info = reader.next_frame(&mut data).expect("png frame");
    validate_pack_visual(info.width, info.height)
        .unwrap_or_else(|e| panic!("{} failed pack visual gate: {e}", path.display()));

    let channels = info.color_type.samples();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(info.width, info.height);
    let out = buf.make_mut_slice();
    for y in 0..info.height {
        let row = &data[y as usize * info.line_size..];
        for x in 0..info.width {
            let p = &row[x as usize * channels..];
            out[(y * info.width + x) as usize] = match channels {
                4 => Rgba8Pixel {
                    r: p[0],
                    g: p[1],
                    b: p[2],
                    a: p[3],
                },
                3 => Rgba8Pixel {
                    r: p[0],
                    g: p[1],
                    b: p[2],
                    a: 255,
                },
                _ => Rgba8Pixel {
                    r: p[0],
                    g: p[0],
                    b: p[0],
                    a: 255,
                },
            };
        }
    }
    Image::from_rgba8(buf)
}

fn tapered_wave(bars: usize, peak: f32) -> Vec<f32> {
    (0..bars)
        .map(|i| {
            let t = i as f32 / (bars.saturating_sub(1).max(1)) as f32;
            let env = (std::f32::consts::PI * t).sin().max(0.0).powf(1.85);
            let ripple = 0.58 + 0.42 * ((i as f32 * 0.72).sin().abs());
            (env * ripple * peak).clamp(0.02, 1.0)
        })
        .collect()
}

fn pixel_at(buf: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize) -> Rgba8Pixel {
    buf.as_slice()[y * buf.width() as usize + x]
}

fn count_bright_pixels(
    buf: &SharedPixelBuffer<Rgba8Pixel>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    threshold: u8,
) -> usize {
    let w = buf.width() as usize;
    let slice = buf.as_slice();
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = slice[y * w + x];
            if p.r >= threshold || p.g >= threshold || p.b >= threshold {
                count += 1;
            }
        }
    }
    count
}

fn assert_bento_dock(image: &SharedPixelBuffer<Rgba8Pixel>) {
    let w = image.width() as usize;
    let y = image.height() as usize - 100;
    let leading = if w == 800 { 48 } else { 124 };
    // The Home and Apps keys share one quiet surface. Only Voice has the orange fill.
    assert_rgb(image, leading, y, [45, 41, 37]);
    assert_rgb(image, w * 35 / 100, y, [255, 129, 0]);
    assert_rgb(image, w - leading, y, [45, 41, 37]);
}

fn assert_timer_ink(image: &SharedPixelBuffer<Rgba8Pixel>, pause: (f32, f32), ink: [u8; 3]) {
    let (x, y) = (pause.0 as usize, pause.1 as usize);
    let count = |x0, x1, y0, y1| {
        (y0..y1).flat_map(|row| (x0..x1).map(move |col| pixel_at(image, col, row)))
            .filter(|p| [p.r, p.g, p.b] == ink).count()
    };
    assert!(count(x - 19, x + 19, y - 19, y + 19) > 60, "pause glyph needs contrast");
    assert!(count(x - 246, x - 60, y - 17, y + 47) > 600, "countdown needs contrast");
}

fn assert_fullscreen_voice(image: &SharedPixelBuffer<Rgba8Pixel>, color: [u8; 3]) {
    // Check both edges below any level HUD, across the clock and down through the dock.
    let height = image.height() as usize;
    for x in [6, image.width() as usize - 6] {
        for y in [72, height / 2, height - 6] {
            assert_rgb(image, x, y, color);
        }
    }
}

fn gold_mark_pixels(image: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    image.as_slice().iter().filter(|p| [p.r, p.g, p.b] == [223, 180, 108]).count()
}

fn accessible_center(w: &impl Screen, label: &str, role: &str) -> (f32, f32) {
    let (tree, _) = w.qa_ui_tree();
    let el = tree["elements"].as_array().unwrap().iter()
        .find(|el| el["label"] == label && el["role"] == role && el["enabled"] != false)
        .unwrap_or_else(|| panic!("missing {role}: {label}"));
    (el["center"][0].as_f64().unwrap() as f32, el["center"][1].as_f64().unwrap() as f32)
}

/// Simulate a live update before the scroll view has classified a short tap.
fn refresh_during_press(w: &impl Screen, label: &str, role: &str, refresh: impl FnOnce()) {
    use slint::platform::{PointerEventButton, WindowEvent};

    slint::platform::update_timers_and_animations();
    let (x, y) = accessible_center(w, label, role);
    let position = slint::LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    refresh();
    slint::platform::update_timers_and_animations();
    w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    slint::platform::update_timers_and_animations();
}

fn expand_home_clock(w: &impl Screen) {
    let (x, y) = accessible_center(w, "Expand clock", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
}

fn set_legacy_cast(w: &impl Screen) {
    let mut pixels = SharedPixelBuffer::new(120, 160);
    pixels.make_mut_slice().fill(Rgba8Pixel {
        r: 248,
        g: 74,
        b: 126,
        a: 255,
    });
    let image = Image::from_rgba8(pixels);
    w.set_pose(image.clone());
    w.set_character_background(Color::from_rgb_u8(3, 5, 13));
    w.set_family_stage(&[FamilySpriteView {
        id: "legacy".into(),
        name: "Legacy".into(),
        image,
        slot: GatheringSlot {
            x: 20,
            y: 140,
            width: 240,
            height: 320,
            z_order: 0,
        },
        leaving: false,
    }]);
    w.set_character_visible(true);
}

fn clear_legacy_cast(w: &impl Screen) {
    w.set_family_stage(&[]);
    w.set_character_visible(false);
}

fn qa_output_dir(root: &Path) -> PathBuf {
    std::env::var_os("QUACK_UI_QA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("out/ui-qa"))
}

fn render_and_save<S: Screen>(
    w: &S,
    out_dir: &Path,
    filename: &str,
) -> SharedPixelBuffer<Rgba8Pixel> {
    render_and_save_at_size(w, out_dir, filename, (1280, 800))
}

fn render_and_save_at_size<S: Screen>(
    w: &S,
    out_dir: &Path,
    filename: &str,
    expected_size: (u32, u32),
) -> SharedPixelBuffer<Rgba8Pixel> {
    let path = out_dir.join(filename);
    let snap = w.window().take_snapshot().expect("snapshot");
    image::save_buffer(&path, snap.as_bytes(), snap.width(), snap.height(), image::ColorType::Rgba8)
        .unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
    let meta = std::fs::metadata(&path).expect("saved PNG metadata");
    assert!(
        meta.len() > 2048,
        "PNG {} is unexpectedly tiny ({} bytes)",
        path.display(),
        meta.len()
    );
    assert_eq!((snap.width(), snap.height()), expected_size, "{filename}");
    snap
}

fn render_all<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    // Load 1280x800 full-bleed Sound Pack fixtures.
    let sounds_dir = root.join("crates/spike-ui/fixtures/sounds");
    let duck_img = load_fullbleed_png(&sounds_dir.join("mallard-duck.png"));
    let alien_img = load_fullbleed_png(&sounds_dir.join("alien-underwater.png"));

    // Base shell setup (still=true so all animations settle immediately for deterministic QA frames).
    w.set_still(true);
    w.set_character_name("Alfred");
    w.set_color_listening(Color::from_rgb_u8(0x28, 0xc8, 0xe6));
    w.set_color_thinking(Color::from_rgb_u8(0x96, 0x6e, 0xf0));
    w.set_color_speaking(Color::from_rgb_u8(0xf5, 0xaa, 0x3c));
    w.set_color_error(Color::from_rgb_u8(0xeb, 0x46, 0x46));
    w.set_phrase_listening("I'm listening…");
    w.set_clock("07:24");
    w.set_date("Tuesday 24 November");
    w.set_weather(Some(("partlycloudy", "Partly cloudy", "21°")));
    w.set_ha_configured(true);
    let pasta_cards = vec![CardView {
        kind: "timer",
        title: "Pasta".into(),
        text: String::new(),
        left: "04:12".into(),
        remaining: 0.68,
        paused: false,
    }];
    w.set_cards(&pasta_cards);

    // Home opens into the palette dashboard. Expand explicitly to check standby.
    w.clear_sounds_fullbleed();
    w.set_night(false, "", false);
    w.set_clock_face("flip");
    w.set_page("home");
    w.set_state("home");
    let idle_flip = render_and_save(w, &out_dir, "01-clock-flip-default.png");
    let bg = pixel_at(&idle_flip, 16, 16);
    assert_eq!((bg.r, bg.g, bg.b), (0x24, 0x21, 0x1e), "Citrus day shell");
    assert_bento_dock(&idle_flip);
    expand_home_clock(w);
    let standby = render_and_save(w, &out_dir, "01b-clock-standby.png");
    assert_rgb(&standby, 60, 168, [27,25,23]);
    assert!(count_bright_pixels(&standby, 60, 140, 1220, 660, 160) > 10_000);
    set_legacy_cast(w);
    let legacy_flip = w.window().take_snapshot().expect("Clock with legacy cast");
    assert!(standby.as_bytes() == legacy_flip.as_bytes(), "legacy cast changed Flip Clock");

    w.reveal_clock_controls();
    let revealed = render_and_save(w, &out_dir, "02-clock-flip-controls.png");
    assert_bento_dock(&revealed);
    assert_rgb(&revealed, 2, 798, [36,33,30]);
    w.set_clock_face("minimal");
    let minimal = render_and_save(w, &out_dir, "03-clock-minimal-controls.png");
    assert!(count_bright_pixels(&minimal, 180, 88, 1100, 430, 160) > 4000);
    assert_bento_dock(&minimal);
    clear_legacy_cast(w);

    // Sleep retains the dim clock and alarm while scheduled Night uses the dark Bento palette.
    w.set_clock("23:48");
    w.set_quack_settings(&QuackSettingsView { clock_face: "night".into(), focus_mode: quack_agent::FocusMode::Sleep, ..Default::default() });
    w.set_night(true, "07:00", true);
    let s4 = render_and_save(w, &out_dir, "04-clock-night.png");
    for (x, y) in [(0, 0), (16, 16), (100, 100)] {
        assert_rgb(&s4, x, y, [0, 0, 0]);
    }
    assert_eq!(
        count_bright_pixels(&s4, 0, 0, 1280, 800, 140),
        0,
        "Sleep clock must have zero bright pixels >= 140"
    );
    assert!(
        count_bright_pixels(&s4, 380, 240, 900, 520, 50) > 2000,
        "Night clock and alarm should be softly visible"
    );

    // Restore daytime clock for subsequent screens.
    w.set_quack_settings(&QuackSettingsView { clock_face: "flip".into(), focus_mode: quack_agent::FocusMode::Off, ..Default::default() });
    w.set_night(false, "", false);
    w.set_clock("07:24");
    w.set_clock_face("flip");

    expand_home_clock(w);
    w.set_character_visible(false);
    w.set_wave(&tapered_wave(55, 0.78));
    w.set_voice_tool_pill("", true, false);
    w.set_state("listening");
    let listening = render_and_save(w, &out_dir, "05-voice-listening.png");
    assert_rgb(&listening, 16, 16, [99, 215, 239]);

    w.set_state("speaking");
    w.set_heard(&wrap_rtl_isolate("כבה את האור במטבח"));
    w.set_answer(&wrap_rtl_isolate("כיביתי את האור במטבח."));
    let speaking = render_and_save(w, &out_dir, "06-voice-hebrew.png");
    assert_rgb(&speaking, 16, 16, [255, 129, 0]);
    w.set_heard("Покажи утку в пещере");
    w.set_answer("Хорошо, создаю утку в пещере…");
    let translated = render_and_save(w, &out_dir, "07-voice-russian.png");
    assert!(speaking.as_bytes() == translated.as_bytes(), "live speech changed visible pixels");

    // Return to home state before Sounds overlay tests.
    w.set_state("home");
    w.set_voice_tool_pill("", true, false);
    w.set_character_visible(false);

    // 8. 08-sounds-duck-clean.png (Full-bleed 1280x800 Mallard Duck, controls OFF, no Recording badge)
    let duck_sub = format!("{} · Утка", wrap_rtl_isolate("ברווז"));
    w.set_sounds_controls_visible(false);
    w.set_sounds_fullbleed("Mallard Duck", &duck_sub, duck_img.clone(), false, "");
    let s8 = render_and_save(w, &out_dir, "08-sounds-duck-clean.png");
    assert!(
        count_bright_pixels(&s8, 40, 640, 500, 770, 180) > 1500,
        "Lower-left Mallard Duck title must be bright and legible"
    );

    // Full-bleed Mallard Duck with floating playback actions and a creation toast.
    w.set_sounds_fullbleed(
        "Mallard Duck",
        &duck_sub,
        duck_img,
        false,
        "Duck in a cave",
    );
    w.set_sounds_controls_visible(true);
    let s9 = render_and_save(w, &out_dir, "09-sounds-duck-controls.png");
    let (x, y) = accessible_center(w, "Replay", "Button");
    assert_rgb(&s9, x as usize, y as usize - 32, [255, 218, 135]);

    // 10. 10-sounds-alien-generated.png (Full-bleed Tiny Alien Underwater, generated=true sparkle badge)
    let alien_sub = format!(
        "{} · Пришелец под водой",
        wrap_rtl_isolate("חייזר קטן מתחת למים")
    );
    w.set_sounds_controls_visible(false);
    w.set_sounds_fullbleed("Tiny Alien Underwater", &alien_sub, alien_img, true, "");
    let s10 = render_and_save(w, &out_dir, "10-sounds-alien-generated.png");
    let (x, y) = accessible_center(w, "Generated", "Text");
    assert!(x > 1030.0 && y < 106.0);
    assert!(count_bright_pixels(&s10, 1010, 32, 1254, 102, 186) > 440);

    w.clear_sounds_fullbleed();
    w.set_ha_configured(true);
    w.set_apps_layout("grid");
    w.set_page("apps");
    let grid = render_and_save(w, &out_dir, "13-apps-grid.png");
    assert_rgb(&grid, 2, 2, [36, 33, 30]);
    assert!(count_bright_pixels(&grid, 160, 140, 1120, 660, 100) > 2000);

    set_legacy_cast(w);
    for layout in ["carousel", "watch"] {
        w.set_apps_layout(layout);
        let legacy_grid = w.window().take_snapshot().expect("Apps with legacy settings");
        assert!(grid.as_bytes() == legacy_grid.as_bytes(), "legacy {layout} changed Apps");
    }
    clear_legacy_cast(w);
}

#[test]
fn night_palette_tracks_inputs_before_rendering() {
    use slint::Global as _;
    let display = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let screen = &display.screen;
    let theme = quack::ui::sw::Theme::get(screen);
    Screen::set_page(screen, "home");
    Screen::set_palette(screen, "alabaster");
    Screen::set_clock_face(screen, "night");
    assert!(theme.get_is_night());
    Screen::set_page(screen, "apps");
    assert!(!theme.get_is_night());
    Screen::set_screensaver_active(screen, true);
    assert!(theme.get_is_night());
    Screen::set_clock_face(screen, "flip");
    assert!(!theme.get_is_night());
    Screen::set_night(screen, true, "", false);
    assert!(theme.get_is_night());
    Screen::set_night(screen, false, "", false);
    Screen::set_screensaver_active(screen, false);
    Screen::set_page(screen, "home");
    Screen::set_quack_settings(screen, &QuackSettingsView {
        clock_face: "flip".into(), focus_mode: quack_agent::FocusMode::Sleep, ..Default::default()
    });
    assert!(theme.get_is_night());
    let first = Screen::window(screen).take_snapshot().unwrap();
    assert_rgb(&first, 16, 16, [0,0,0]);
}

#[test]
fn render_quack_ui_screens() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_all(&prepared.screen);
    render_sounds_library_grid(&prepared.screen);
    render_jobs_progress_and_reactive_sound_tiles(&prepared.screen);
    render_v0_apps_and_calendar_glance(&prepared.screen);
}

#[test]
fn render_wake_words_portrait_800x1280() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_state(w, "home");
    render_wake_words(w, &out_dir, true);
}

#[test]
fn render_refined_minimal_portrait_800x1280() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    render_refined_minimal_portrait(&prepared.screen, &out_dir);
}

fn render_refined_minimal_portrait(w: &impl Screen, out_dir: &Path) {
    w.set_still(true);
    w.clear_sounds_fullbleed();
    w.set_night(false, "", false);
    w.set_clock("07:24");
    w.set_date("Tuesday 24 November");
    w.set_weather(Some(("partlycloudy", "Partly cloudy", "21°")));
    w.set_cards(&[CardView {
        kind: "timer",
        title: "Pasta".into(),
        text: String::new(),
        left: "04:12".into(),
        remaining: 0.68,
        paused: false,
    }]);
    w.set_character_visible(false);
    w.set_clock_face("minimal");
    w.set_page("home");
    w.set_state("home");

    expand_home_clock(w);
    let idle = render_and_save_at_size(w, out_dir, "03c-clock-minimal-portrait.png", (800, 1280));
    let bg = pixel_at(&idle, 16, 16);
    assert_eq!((bg.r, bg.g, bg.b), (36,33,30));
    assert!(count_bright_pixels(&idle, 180, 300, 620, 980, 160) > 4000);
    assert_rgb(&idle, 400, 1268, [36,33,30]);

    set_legacy_cast(w);
    let legacy = w.window().take_snapshot().expect("portrait Clock with legacy cast");
    assert!(idle.as_bytes() == legacy.as_bytes(), "legacy cast changed portrait Clock");
    w.reveal_clock_controls();
    let revealed = render_and_save_at_size(
        w, out_dir, "03d-clock-portrait-controls.png", (800, 1280),
    );
    assert_bento_dock(&revealed);
    clear_legacy_cast(w);
}

#[test]
fn render_sounds_portrait_focal_cover_and_toast_800x1280() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    render_sounds_portrait_focal_cover(&prepared.screen, &out_dir);
}

fn render_sounds_portrait_focal_cover(w: &impl Screen, out_dir: &Path) {
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_character_visible(false);
    w.set_page("home");
    w.set_state("home");

    // Build a 1280x800 landscape image with distinct horizontal regions:
    // left third = warm coral (235, 95, 70), center third = warm gold (220, 190, 95),
    // right third = bright teal (60, 195, 225).
    let mut pix = SharedPixelBuffer::<Rgba8Pixel>::new(1280, 800);
    for y in 0..800usize {
        for x in 0..1280usize {
            let (r, g, b) = if x < 426 {
                (235, 95, 70)
            } else if x < 854 {
                (220, 190, 95)
            } else {
                (60, 195, 225)
            };
            pix.make_mut_slice()[y * 1280 + x] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    let wide_img = Image::from_rgba8(pix);

    // 1. Portrait "cover" with focal_x = 0.15 -> crops the left warm-coral zone.
    w.set_sounds_controls_visible(false);
    w.set_sounds_framing(0.15, 0.5);
    w.set_sounds_fullbleed("Grand Piano", "פסנתר · Пианино", wide_img.clone(), false, "");
    let cover_left = render_and_save_at_size(
        w,
        out_dir,
        "sounds-portrait-cover-left.png",
        (800, 1280),
    );
    let left_px = pixel_at(&cover_left, 400, 560);
    assert!(
        left_px.r > 180 && left_px.b < 110,
        "focal_x=0.15 cover should frame left coral zone, got {:?}",
        left_px
    );

    // 2. Portrait "cover" with focal_x = 0.85 -> pans smoothly to the right teal zone.
    w.set_sounds_framing(0.85, 0.5);
    let cover_right = render_and_save_at_size(
        w,
        out_dir,
        "sounds-portrait-cover-right.png",
        (800, 1280),
    );
    let right_px = pixel_at(&cover_right, 400, 560);
    assert!(
        right_px.b > 170 && right_px.r < 110,
        "focal_x=0.85 cover should frame right teal zone, got {:?}",
        right_px
    );

    // A centered 500px crop leaves only 36px of each outer band in the source.
    // The same crop must fill the space above, inside and below the former fitted strip.
    w.set_sounds_framing(0.5, 0.5);
    w.set_sounds_fullbleed("Grand Piano", "פסנתר · Пианино", wide_img, false, "Creating Tuba…");
    let cover = render_and_save_at_size(w, out_dir, "sounds-portrait-cover-toast.png", (800, 1280));
    for y in [300, 640, 800] {
        assert_rgb(&cover, 8, y, [235, 95, 70]);
        assert_rgb(&cover, 100, y, [220, 190, 95]);
        assert_rgb(&cover, 700, y, [220, 190, 95]);
        assert_rgb(&cover, 792, y, [60, 195, 225]);
    }
    let lower = pixel_at(&cover, 400, 930);
    assert!(lower.r > 130 && lower.r < 220, "photo continues under the caption gradient");
    assert!(gold_mark_pixels(&cover) > 300, "creation mark");
    w.clear_sounds_fullbleed();
}

fn load_thumb_320x200(path: &Path) -> Image {
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("thumb png header");
    let mut data = vec![0u8; reader.output_buffer_size().expect("thumb png size")];
    let info = reader.next_frame(&mut data).expect("thumb png frame");
    assert_eq!(
        (info.width, info.height),
        (320, 200),
        "Sounds Library thumbnail {} must be exact 320x200 (zero full-res decode in grid RAM)",
        path.display()
    );
    let channels = info.color_type.samples();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(info.width, info.height);
    let out = buf.make_mut_slice();
    for y in 0..info.height {
        let row = &data[y as usize * info.line_size..];
        for x in 0..info.width {
            let p = &row[x as usize * channels..];
            out[(y * info.width + x) as usize] = match channels {
                4 => Rgba8Pixel { r: p[0], g: p[1], b: p[2], a: p[3] },
                3 => Rgba8Pixel { r: p[0], g: p[1], b: p[2], a: 255 },
                _ => Rgba8Pixel { r: p[0], g: p[0], b: p[0], a: 255 },
            };
        }
    }
    Image::from_rgba8(buf)
}

fn sounds_library_fixture(root: &Path) -> Vec<SoundPackTileView> {
    let thumbs_dir = root.join("crates/spike-ui/fixtures/sounds/thumbs");
    vec![
        // Row 1: Pinned favorites first (protected from 112 MiB LRU eviction).
        SoundPackTileView {
            id: "mallard-duck".into(),
            title: "Mallard Duck".into(),
            subtitle: format!("{} · Утка", wrap_rtl_isolate("ברווז")),
            thumb: load_fullbleed_png(&root.join("crates/spike-ui/fixtures/sounds/mallard-duck.png")),
            pinned: true,
            generated: false,
            ..Default::default()
        },
        SoundPackTileView {
            id: "dump-truck".into(),
            title: "Dump Truck".into(),
            subtitle: format!("{} · Самосвал", wrap_rtl_isolate("משאית עפר")),
            thumb: load_thumb_320x200(&thumbs_dir.join("dump-truck.png")),
            pinned: true,
            generated: false,
            ..Default::default()
        },
        SoundPackTileView {
            id: "hammer".into(),
            title: "Hammer".into(),
            subtitle: format!("{} · Молоток", wrap_rtl_isolate("פטיש")),
            thumb: load_thumb_320x200(&thumbs_dir.join("hammer.png")),
            pinned: true,
            generated: false,
            ..Default::default()
        },
        // Row 2: Recently explored & AI-generated Packs (tiny sparkle ONLY on generated).
        SoundPackTileView {
            id: "alien-underwater".into(),
            title: "Tiny Alien".into(),
            subtitle: format!("{} · Пришелец", wrap_rtl_isolate("חייזר קטן")),
            thumb: load_thumb_320x200(&thumbs_dir.join("alien-underwater.png")),
            pinned: false,
            generated: true,
            ..Default::default()
        },
        SoundPackTileView {
            id: "fighter-jet".into(),
            title: "Fighter Jet".into(),
            subtitle: format!("{} · Истребитель", wrap_rtl_isolate("מטוס קרב")),
            thumb: load_thumb_320x200(&thumbs_dir.join("jet.png")),
            pinned: false,
            generated: false,
            ..Default::default()
        },
        SoundPackTileView {
            id: "duck-in-cave".into(),
            title: "Duck in a Cave".into(),
            subtitle: format!("{} · Утка в пещере", wrap_rtl_isolate("ברווז במערה")),
            thumb: load_thumb_320x200(&thumbs_dir.join("duck-cave.png")),
            pinned: false,
            generated: true,
            ..Default::default()
        },
    ]
}

fn render_sounds_library_grid<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let packs = sounds_library_fixture(&root);
    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    // Keep character_visible=true to prove Sounds Library NEVER shows the character.
    w.set_character_visible(true);
    w.set_sounds_library_filters("all", "Sort: Latest", "All packs");
    w.set_sounds_library_packs(&packs);
    w.set_state("home");
    w.set_page("sounds-library");

    render_sounds_feature(w, &out_dir, "15a-sounds-feature.png", (1280, 800));
    let s15 = render_and_save(w, &out_dir, "15-sounds-library-grid.png");
    assert_rgb(&s15, 2, 2, [36, 33, 30]);
    assert!(
        count_bright_pixels(&s15, 82, 102, 1198, 590, 120) > 25_000,
        "Sounds Library grid must render rich visual tiles"
    );
    assert_eq!(
        count_bright_pixels(&s15, 300, 772, 980, 798, 40),
        0,
        "Sounds Library bottom safe-area margin (y=772..798) must remain clean dark"
    );
}

fn render_sounds_feature(w: &impl Screen, out_dir: &Path, file: &str, size: (u32, u32)) {
    render_and_save_at_size(w, out_dir, file, size);
    slint::platform::update_timers_and_animations();
    let (all_x, all_y) = accessible_center(w, "All sounds", "Button");
    let (pin_x, pin_y) = accessible_center(w, "Pinned", "Button");
    let (play_x, play_y) = accessible_center(w, "Play Mallard Duck", "Button");
    let (dice_x, dice_y) = accessible_center(w, "Surprise me", "Button");
    assert!(play_x < size.0 as f32 / 2.0 && play_y < all_y);
    assert!(all_x < pin_x && pin_x < dice_x, "All sounds, Pinned and Surprise me");
    assert!((pin_y - all_y).abs() < 2.0 && (dice_y - all_y).abs() < 2.0);
    assert_eq!(w.sounds_visible_count(), 3);
    let (opened, taps) = std::sync::mpsc::channel();
    w.on_sounds_pack_opened(move |id| opened.send(id).unwrap());
    lane_b_dispatch_tap(w.window(), play_x, play_y);
    assert_eq!(taps.try_recv().unwrap(), "mallard-duck");
    lane_b_dispatch_tap(w.window(), dice_x, dice_y);
    let surprise = taps.try_recv().unwrap();
    assert!(matches!(
        surprise.as_str(),
        "dump-truck" | "hammer" | "alien-underwater" | "fighter-jet" | "duck-in-cave"
    ));
    lane_b_dispatch_tap(w.window(), all_x, all_y);
    w.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    assert_eq!(w.sounds_visible_count(), 6);
    assert!(taps.try_recv().is_err(), "opening All sounds must stay silent");

    // Exercise the actual arrow and mirrored Talk key under the shell's edge-gesture area.
    lane_b_dispatch_tap(w.window(), 35.0, 54.0);
    w.window().take_snapshot().unwrap();
    slint::platform::update_timers_and_animations();
    assert_eq!(w.sounds_visible_count(), 3, "Back must return to the Sounds home");
    w.set_ui_language("he");
    w.window().take_snapshot().unwrap();
    let (talk, talks) = std::sync::mpsc::channel();
    w.on_talk_clicked(move || talk.send(()).unwrap());
    lane_b_dispatch_tap(w.window(), 56.0, 54.0);
    assert_eq!(talks.try_iter().count(), 1, "Hebrew Talk must not navigate back");
    w.set_ui_language("en");
    w.window().take_snapshot().unwrap();
    lane_b_dispatch_tap(w.window(), all_x, all_y);
    w.window().take_snapshot().unwrap();

    let tap = |label| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    tap("Dump Truck");
    assert_eq!(taps.try_recv().unwrap(), "dump-truck");
    let (pin, pinned) = std::sync::mpsc::channel();
    w.on_sounds_pin_toggled(move |id| pin.send(id).unwrap());
    tap("Unpin Dump Truck");
    assert_eq!(pinned.try_recv().unwrap(), "dump-truck");
    assert!(taps.try_recv().is_err(), "the pin must not play the card beneath it");

    // Only applying a draft can change the catalog. Keep filters silent.
    let (changes, events) = std::sync::mpsc::channel();
    let source = changes.clone();
    let sort = changes.clone();
    w.on_sounds_category_selected(move |id| changes.send(id).unwrap());
    w.on_sounds_source_cycled(move || source.send("source".to_owned()).unwrap());
    w.on_sounds_sort_cycled(move || sort.send("sort".to_owned()).unwrap());
    tap("Filters");
    tap("Nature");
    tap("Cancel filters");
    tap("Filters");
    tap("Custom");
    tap("Reset");
    tap("Show sounds");
    assert!(events.try_recv().is_err(), "cancelled and reset drafts must not change the catalog");
    tap("Filters");
    let sheet = if size.0 > size.1 {
        "15c-sounds-filters.png"
    } else {
        "15c-sounds-filters-portrait.png"
    };
    render_and_save_at_size(w, out_dir, sheet, size);
    tap("Animals");
    tap("Custom");
    tap("A–Z");
    assert!(events.try_recv().is_err(), "filters apply together");
    tap("Show sounds");
    let mut applied: Vec<_> = events.try_iter().collect();
    applied.sort();
    assert_eq!(applied, ["animals", "sort", "source"]);
    assert!(taps.try_recv().is_err(), "filtering must stay silent");
}

#[test]
fn render_sounds_library_portrait_800x1280() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    render_sounds_library_portrait(&prepared.screen, &root, &out_dir);
}

fn render_sounds_library_portrait<S: Screen>(w: &S, root: &Path, out_dir: &Path) {
    let packs = sounds_library_fixture(root);
    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_character_visible(false);
    w.set_sounds_library_filters("all", "Sort: Latest", "All packs");
    w.set_sounds_library_packs(&packs);
    w.set_state("home");
    w.set_page("sounds-library");

    render_sounds_feature(w, out_dir, "15a-sounds-feature-portrait.png", (800, 1280));
    w.set_sounds_library_filters("animals", "Sort: Most Played", "Custom");
    let img = render_and_save_at_size(w, out_dir, "15b-sounds-library-grid-portrait.png", (800, 1280));
    assert_rgb(&img, 2, 2, [36, 33, 30]);
    assert!(
        count_bright_pixels(&img, 64, 146, 736, 620, 120) > 15_000,
        "Portrait Sounds Library must render two columns of photos below the header"
    );
}

#[test]
fn render_canvas_wpe_mode_a_landscape_and_portrait() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    // Reuse one headless fb window across Landscape (1280x800) and Portrait (800x1280).
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(1280, 800));
    }
    render_canvas_wpe_mode_a(
        &prepared.screen,
        &out_dir,
        "16a-canvas-wpe-mode-a-landscape.png",
        (1280, 800),
    );

    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    render_canvas_wpe_mode_a(
        &prepared.screen,
        &out_dir,
        "16b-canvas-wpe-mode-a-portrait.png",
        (800, 1280),
    );
}

fn render_canvas_wpe_mode_a<S: Screen>(w: &S, out_dir: &Path, filename: &str, size: (u32, u32)) {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size.0, size.1);
    let bytes = buf.make_mut_bytes();
    for y in 0..size.1 as usize {
        for x in 0..size.0 as usize {
            let idx = (y * size.0 as usize + x) * 4;
            // Rich deep teal-to-indigo interactive stage backdrop with central gold accent disc.
            let dx = x as f32 - size.0 as f32 * 0.5;
            let dy = y as f32 - size.1 as f32 * 0.5;
            let r = (dx * dx + dy * dy).sqrt();
            if r < 140.0 {
                bytes[idx] = 245;
                bytes[idx + 1] = 196;
                bytes[idx + 2] = 66;
                bytes[idx + 3] = 255;
            } else {
                bytes[idx] = 16;
                bytes[idx + 1] = (40 + (y * 60) / size.1 as usize).min(255) as u8;
                bytes[idx + 2] = (72 + (x * 80) / size.0 as usize).min(255) as u8;
                bytes[idx + 3] = 255;
            }
        }
    }
    let stage = quack::ui::CanvasStageView {
        active: true,
        title: "Solar System Explorer".into(),
        subtitle: "Tap a planet".into(),
        tier: "creative_html".into(),
        pinned: true,
        has_wpe_frame: true,
        wpe_frame: slint::Image::from_rgba8(buf),
        ..Default::default()
    };
    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_character_visible(false);
    w.set_state("home");
    w.set_page("home");
    w.set_canvas_stage(&stage);

    let img = render_and_save_at_size(w, out_dir, filename, size);
    assert_rgb(&img, (size.0 - 52) as usize, 42, [255, 218, 135]);
    let center = pixel_at(&img, (size.0 / 2) as usize, (size.1 / 2) as usize);
    assert!(
        center.r > 200 && center.g > 150,
        "Mode A WPE canvas frame must render full-bleed center artwork in {filename}, got ({},{},{})",
        center.r,
        center.g,
        center.b
    );
    assert!(
        count_bright_pixels(&img, 18, 18, 86, 86, 150) > 20,
        "Mode A WPE glass Back corner button arrow icon must remain legible in {filename}"
    );
    assert!(
        count_bright_pixels(&img, (size.0 - 86) as usize, 18, (size.0 - 18) as usize, 86, 150) > 200,
        "Mode A WPE active Pin corner button must remain legible in {filename}"
    );
}

fn render_jobs_progress_and_reactive_sound_tiles<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let thumbs_dir = root.join("crates/spike-ui/fixtures/sounds/thumbs");

    let running_whale = JobCardView {
        id: "job-sound-whale".into(),
        kind: "sounds.create".into(),
        label: "Creating whale sound".into(),
        status: "running".into(),
        stage: "Preparing sound".into(),
        progress: 0.50,
        action_label: String::new(),
        error: String::new(),
    };
    let ready_duck_cave = JobCardView {
        id: "job-sound-cave".into(),
        kind: "sounds.create".into(),
        label: "Duck in a cave".into(),
        status: "ready".into(),
        stage: String::new(),
        progress: 1.0,
        action_label: "Play".into(),
        error: String::new(),
    };
    let failed_spaceship = JobCardView {
        id: "job-sound-ship".into(),
        kind: "sounds.create".into(),
        label: "Spaceship".into(),
        status: "failed".into(),
        stage: String::new(),
        progress: 0.0,
        action_label: String::new(),
        error: "Network timeout".into(),
    };

    // 18. 18-clock-jobs-progress.png (Bento Flip Clock with Running and Ready job cards)
    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_character_visible(false);
    w.set_clock("07:24");
    w.set_date("Tuesday 24 November");
    w.set_weather(Some(("partlycloudy", "Partly cloudy", "21°")));
    w.set_clock_face("flip");
    w.set_cards(&[]);
    w.set_jobs_sheet_open(false);
    w.set_jobs(&[running_whale.clone(), ready_duck_cave.clone()]);
    w.set_state("home");
    w.set_page("home");

    w.reveal_clock_controls();
    let s18 = render_and_save(w, &out_dir, "18-clock-jobs-progress.png");
    assert_rgb(&s18, 2, 2, [36,33,30]);
    assert_bento_dock(&s18);
    w.set_control_open(true);
    let (x, y) = accessible_center(w, "Updates", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
    let jobs = render_and_save(w, &out_dir, "18b-tray-jobs.png");
    assert!(count_bright_pixels(&jobs, 40, 100, 1240, 410, 120) > 1000);
    w.set_control_open(false);

    w.set_jobs(&[]);
    w.set_page("play");
    let idle = w.window().take_snapshot().unwrap();
    // Games shows the clock in this space until a task needs the corner.
    accessible_center(w, "07:24", "Text");
    w.set_jobs(&[running_whale.clone(), ready_duck_cave.clone()]);
    let arc = render_and_save(w, &out_dir, "19-jobs-offhome-arc.png");
    assert!((26..76).any(|y| idle.as_slice()[y*1280+1134..y*1280+1184]
        != arc.as_slice()[y*1280+1134..y*1280+1184]));
    assert!(count_bright_pixels(&arc, 1134, 26, 1184, 76, 140) > 50, "Games job arc");

    for (page, filename) in [("airplay", "19a-airplay-jobs.png"), ("sounds-library", "19b-sounds-library-jobs.png")] {
        w.set_jobs(&[]);
        w.set_page(page);
        if page == "sounds-library" {
            // Compare the same library header. Pending packs open the grid automatically.
            let (x, y) = accessible_center(w, "All sounds", "Button");
            lane_b_dispatch_tap(w.window(), x, y);
        }
        let idle = w.window().take_snapshot().unwrap();
        let drawing = JobCardView {
            id: "drawing".into(), kind: "canvas.create".into(), label: "Drawing".into(),
            progress: 0.15, ..running_whale.clone()
        };
        w.set_jobs(&[drawing, running_whale.clone(), ready_duck_cave.clone()]);
        let busy = render_and_save(w, &out_dir, filename);
        if page == "sounds-library" {
            accessible_center(w, "Creating whale sound", "Text");
            accessible_center(w, "Preparing sound", "Text");
            accessible_center(w, "50%", "Text");
            let active = pixel_at(&busy, 108, 396);
            let inactive = pixel_at(&busy, 340, 396);
            assert!(active.b > inactive.b + 80, "the progress bar should be half filled");
        }
        for y in 0..80 {
            assert_eq!(&idle.as_slice()[y*1280+1060..(y+1)*1280], &busy.as_slice()[y*1280+1060..(y+1)*1280],
                "{page} header changed when jobs arrived, row {y}");
        }
    }

    // 20. 20-jobs-sheet-overlay.png (Mint Background tasks overlay sheet: Running, Ready, Failed)
    w.set_jobs(&[running_whale, ready_duck_cave, failed_spaceship]);
    w.set_jobs_sheet_open(true);
    let s20 = render_and_save(w, &out_dir, "20-jobs-sheet-overlay.png");
    assert!(
        count_bright_pixels(&s20, 260, 180, 1020, 620, 120) > 4000,
        "Jobs overlay sheet must render Running, Ready, and Failed rows clearly"
    );
    w.set_jobs_sheet_open(false);
    w.set_jobs(&[]);

    // Verify in-place reactive upserts for queued Sound Packs.
    let initial_sound_count = w.sounds_tile_count();
    let sound_gen_idx = w.upsert_sounds_tile(SoundPackTileView {
        focal: [0.5, 0.25],
        category: "nature".into(),
        id: "cave-echo-duck".into(),
        title: "Duck in a cave".into(),
        subtitle: String::new(),
        thumb: Image::default(),
        pinned: false,
        generated: true,
        generating: true,
        stage: "Generating sound…".into(),
        progress: 0.60,
        ..Default::default()
    });
    assert_eq!(sound_gen_idx, initial_sound_count);
    assert_eq!(w.sounds_tile_count(), initial_sound_count + 1);

    let cave_thumb = load_thumb_320x200(&thumbs_dir.join("duck-cave.png"));
    let sound_settled_idx = w.upsert_sounds_tile(SoundPackTileView {
        focal: [0.5, 0.25],
        category: "nature".into(),
        id: "cave-echo-duck".into(),
        title: "Duck in a cave".into(),
        subtitle: format!("{} · Утка в пещере", wrap_rtl_isolate("ברווז במערה")),
        thumb: cave_thumb,
        pinned: false,
        generated: true,
        generating: false,
        progress: 1.0,
        just_settled: true,
        ..Default::default()
    });
    assert_eq!(sound_settled_idx, sound_gen_idx);
    assert_eq!(w.sounds_tile_count(), initial_sound_count + 1);
}

fn load_rgba_png(path: &Path) -> Image {
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("png header");
    let mut data = vec![0u8; reader.output_buffer_size().expect("png buffer size")];
    let info = reader.next_frame(&mut data).expect("png frame");
    let channels = info.color_type.samples();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(info.width, info.height);
    let out = buf.make_mut_slice();
    for y in 0..info.height {
        let row = &data[y as usize * info.line_size..];
        for x in 0..info.width {
            let p = &row[x as usize * channels..];
            out[(y * info.width + x) as usize] = match channels {
                4 => Rgba8Pixel { r: p[0], g: p[1], b: p[2], a: p[3] },
                3 => Rgba8Pixel { r: p[0], g: p[1], b: p[2], a: 255 },
                _ => Rgba8Pixel { r: p[0], g: p[0], b: p[0], a: 255 },
            };
        }
    }
    Image::from_rgba8(buf)
}

fn render_v0_apps_and_calendar_glance<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let yt_dir = root.join("crates/spike-ui/fixtures/youtube");
    let sounds_dir = root.join("crates/spike-ui/fixtures/sounds");

    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_jobs_sheet_open(false);
    w.set_jobs(&[]);
    w.set_calendar_glance(false, "", "");
    w.set_character_visible(true); // verify drawer apps keep character stage OFF
    w.set_state("home");

    // 22. 22-home-app-tiles.png (Home favorite tiles and scene keys on Citrus)
    let home_scenes = vec![
        HomeSceneView { id: "dinner".into(), name: "Dinner".into(), icon_kind: "sparkle".into(), active: true },
        HomeSceneView { id: "movie".into(), name: "Movie".into(), icon_kind: "tv".into(), active: false },
        HomeSceneView { id: "goodnight".into(), name: "Goodnight".into(), icon_kind: "moon".into(), active: false },
        HomeSceneView { id: "all_off".into(), name: "All off".into(), icon_kind: "plug".into(), active: false },
    ];
    let home_tiles = vec![
        HomeTileView {
            id: "light.kitchen".into(),
            name: "Kitchen Island".into(),
            room: "Kitchen".into(),
            kind: "light".into(),
            tone: String::new(),
            on: true,
            detail: "80%".into(),
            available: true,
            level: 80,
            has_controls: true,
        },
        HomeTileView {
            id: "light.living".into(),
            name: "Sofa Lamp".into(),
            room: "Living Room".into(),
            kind: "light".into(),
            tone: String::new(),
            on: true,
            detail: "Warm".into(),
            available: true,
            level: -1,
            has_controls: true,
        },
        HomeTileView {
            id: "cover.shades".into(),
            name: "Garden Blinds".into(),
            room: "Living Room".into(),
            kind: "blinds".into(),
            tone: String::new(),
            on: false,
            detail: "Closed".into(),
            available: true,
            level: -1,
            has_controls: true,
        },
        HomeTileView {
            id: "climate.living".into(),
            name: "Thermostat".into(),
            room: "Main Floor".into(),
            kind: "climate".into(),
            tone: "heat".into(),
            on: true,
            detail: "22°".into(),
            available: true,
            level: -1,
            has_controls: true,
        },
        HomeTileView {
            id: "switch.espresso".into(),
            name: "Espresso".into(),
            room: "Kitchen".into(),
            kind: "plug".into(),
            tone: String::new(),
            on: false,
            detail: "Off".into(),
            available: true,
            level: -1,
            has_controls: false,
        },
        HomeTileView {
            id: "light.nursery".into(),
            name: "Night Lamp".into(),
            room: "Kids Room".into(),
            kind: "light".into(),
            tone: String::new(),
            on: false,
            detail: "Off".into(),
            available: true,
            level: -1,
            has_controls: true,
        },
    ];
    w.set_ha_configured(true);
    w.set_home_guest_available(true);
    w.set_home_presence(None, "ready");
    w.set_home_scenes(&home_scenes);
    w.set_home_tiles(&home_tiles);
    w.set_page("home-app");
    let s22 = render_and_save(w, &out_dir, "22-home-app-tiles.png");
    assert_rgb(&s22, 2, 2, [36, 33, 30]);
    assert!(count_bright_pixels(&s22, 82, 130, 495, 310, 120) > 30_000, "featured light is visible");
    let (scenes_x, scenes_y) = accessible_center(w, "Scenes", "Button");
    let (devices_x, _) = accessible_center(w, "All devices", "Button");
    let (people_x, _) = accessible_center(w, "Who's home", "Button");
    assert!(scenes_x < devices_x && devices_x < people_x && scenes_y > 665.0);
    lane_b_dispatch_tap(w.window(), scenes_x, scenes_y);
    w.window().take_snapshot().unwrap();
    accessible_center(w, "Dinner", "Button");
    lane_b_dispatch_tap(w.window(), scenes_x, scenes_y);
    assert_eq!(count_bright_pixels(&s22, 300, 772, 980, 798, 40), 0);

    // 28-home-climate-sheet.png (1280x800 Climate/AC Control Sheet modal over Home App)
    w.set_home_control_sheet(&HomeControlSheetView {
        open: true,
        id: "climate.living".into(),
        name: "Living Room AC".into(),
        room: "Living Room".into(),
        kind: "climate".into(),
        on: true,
        available: true,
        hvac_mode: "cool".into(),
        hvac_action: "Cooling".into(),
        current_temp: "24.5°".into(),
        target_temp: 22.0,
        min_temp: 16.0,
        max_temp: 30.0,
        temp_step: 0.5,
        fan_mode: "auto".into(),
        swing_mode: "off".into(),
        level: 0,
        supports_color_temp: false,
        color_temp_kelvin: 0,
        min_kelvin: 0,
        max_kelvin: 0,
        supports_rgb: false,
        active_rgb: None,
        supports_position: false,
        percentage_step: 25,
        hvac_modes: vec![
            "off".into(),
            "cool".into(),
            "heat".into(),
            "auto".into(),
            "dry".into(),
            "fan_only".into(),
        ],
        fan_modes: vec![
            "auto".into(),
            "low".into(),
            "medium".into(),
            "high".into(),
        ],
        swing_modes: vec![
            "off".into(),
            "vertical".into(),
            "horizontal".into(),
            "both".into(),
        ],
    });
    let s28_climate = render_and_save(w, &out_dir, "28-home-climate-sheet.png");
    assert!(
        count_bright_pixels(&s28_climate, 260, 150, 1020, 650, 120) > 2_000,
        "Climate control sheet must render the active temperature panel"
    );
    w.set_home_control_sheet(&HomeControlSheetView::default());

    // 23. 23-youtube-browse.png (two-column YouTube grid with category badges)
    let yt_videos = vec![
        YouTubeVideoView {
            category: "Nature".into(),
            id: "pond-morning".into(),
            title: "Morning Mallards by the Pond".into(),
            channel: "Nature Calm".into(),
            duration: "04:18".into(),
            thumb: load_rgba_png(&yt_dir.join("pond-morning.png")),
        },
        YouTubeVideoView {
            category: "Kids".into(),
            id: "big-trucks".into(),
            title: "Dump Trucks at Work".into(),
            channel: "Little Machines".into(),
            duration: "06:42".into(),
            thumb: load_rgba_png(&yt_dir.join("big-trucks.png")),
        },
        YouTubeVideoView {
            category: "Nature".into(),
            id: "deep-ocean".into(),
            title: "Glowing Reefs · Deep Ocean".into(),
            channel: "Blue Planet".into(),
            duration: "11:05".into(),
            thumb: load_rgba_png(&yt_dir.join("deep-ocean.png")),
        },
        YouTubeVideoView {
            category: "Music".into(),
            id: "rainy-lullaby".into(),
            title: "Soft Rain Piano Lullaby".into(),
            channel: "Evening Notes".into(),
            duration: "24:00".into(),
            thumb: load_rgba_png(&yt_dir.join("rainy-lullaby.png")),
        },
        YouTubeVideoView {
            category: "Travel".into(),
            id: "clouds-flight".into(),
            title: "Above the Golden Clouds".into(),
            channel: "Skyline Films".into(),
            duration: "08:30".into(),
            thumb: load_rgba_png(&yt_dir.join("clouds-flight.png")),
        },
        YouTubeVideoView {
            category: "Craft".into(),
            id: "woodshop-craft".into(),
            title: "Hand-Carving a Wooden Spoon".into(),
            channel: "Quiet Craft".into(),
            duration: "12:14".into(),
            thumb: load_rgba_png(&yt_dir.join("woodshop-craft.png")),
        },
    ];
    w.set_youtube_receiver_available(true, true);
    w.set_youtube_browse(&yt_videos, "All");
    w.set_youtube_playback(false, Image::default(), "", "", "00:00", "00:00", 0.0, false);
    w.set_page("youtube");
    let s23 = render_and_save(w, &out_dir, "23-youtube-browse.png");
    assert_rgb(&s23, 2, 2, [36, 33, 30]);
    assert!(
        count_bright_pixels(&s23, 82, 148, 1198, 620, 100) > 10_000,
        "YouTube browse grid must render video thumbnails"
    );
    // The photo mask must reveal the shell at the first card's rounded corner.
    assert_rgb(&s23, 24, 190, [36, 33, 30]);
    assert_rgb(&s23, 2, 798, [36, 33, 30]);

    // 24. 24-youtube-playing.png (16:9 dark video stage + warm-gold scrubber + glass transport)
    let yt_frame = load_fullbleed_png(&sounds_dir.join("dump-truck.png"));
    w.set_youtube_playback(
        true,
        yt_frame,
        "Dump Trucks at Work",
        "Little Machines · 1080p",
        "02:14",
        "06:42",
        0.33,
        false,
    );
    let s24 = render_and_save(w, &out_dir, "24-youtube-playing.png");
    // Full-bleed footage stays visible behind the cinematic vignette and bottom transport.
    let top = pixel_at(&s24, 640, 12);
    let frame = pixel_at(&s24, 640, 140);
    assert!(frame.r > top.r && frame.g > top.g && top.r > 0);
    assert_rgb(&s24, 624, 728, [255, 218, 135]);
    w.set_youtube_playback(false, Image::default(), "", "", "00:00", "00:00", 0.0, false);

    // 25. 25-airplay-app.png (Large 360x360 centered hero cover art + controls)
    //     & 25b-music-lyrics.png (Smooth 60 fps split 280x280 left cover + synced lyrics right)
    let airplay_cover = load_rgba_png(&yt_dir.join("airplay-cover.png"));
    w.set_airplay_meta("Quack Display", true);
    w.set_music(Some(&MusicView {
        title: "Midnight in the Greenhouse".into(),
        artist: "Nils Frahm".into(),
        album: "Spaces".into(),
        source: "Apple Music".into(),
    }));
    w.set_music_cover(Some(airplay_cover), false);
    w.set_music_lyrics(
        "Soft rain taps the kitchen glass",
        "Golden light across the quiet room",
        "Slowly drifting into midnight blue",
        "Every note hangs warm and still",
    );
    w.set_music_lyrics_open(false);
    w.set_page("airplay");
    let s25 = render_and_save(w, &out_dir, "25-airplay-app.png");
    let tint = pixel_at(&s25, 2, 2);
    assert!(tint.b > tint.r + 20, "the cover supplies a cool tint");
    assert_rgb(&s25, 2, 798, [36, 33, 30]);

    w.set_music_lyrics_open(true);
    let s25b = render_and_save(w, &out_dir, "25b-music-lyrics.png");
    assert_eq!(pixel_at(&s25b, 2, 2), tint, "lyrics preserve the album tint");
    assert!(
        count_bright_pixels(&s25b, 464, 140, 1180, 560, 140) > 1500,
        "Synced lyrics must render crisply on the right half in Lyrics mode"
    );
    assert_rgb(&s25b, 2, 798, [36, 33, 30]);

    w.set_music_lyrics_open(false);
    w.set_music(None);
    w.set_music_cover(None, false);

    // 26. 26-quack-settings.png (Settings groups in Sleep)
    w.set_character_name("Alfred");
    w.set_quack_settings(&QuackSettingsView {
        clock_face: "flip".into(),
        apps_layout: "carousel".into(),
        speech_pace: "normal".into(),
        volume: 65,
        brightness: 80,
        focus_mode: quack_agent::FocusMode::Sleep,
        focus_subtitle: "Synced with Home".into(),
        wake_word_label: format!("Hey Quack · {}", wrap_rtl_isolate("היי קוואק")),
        wake_word_subtitle: "2 of 4 active".into(),
        wake_word_switchable: true,
        orientation_mode: quack_agent::OrientationMode::Auto,
        orientation_sensor_available: true,
        ha_status: "Connected".into(),
        calendar_status: "Linked".into(),
        airplay_status: "HLS ready".into(),
        api_usage_summary: "Est. $2.40 / $10 · $7.60 left".into(),
        api_usage_has_budget: true,
        api_usage_budget_progress: 0.24,
        api_usage_over_budget: false,
        revision: 4,
        can_undo: true,
    });
    w.set_page("quack-settings");
    let s26 = render_and_save(w, &out_dir, "26-quack-settings.png");
    let bg26 = pixel_at(&s26, 16, 200);
    assert_eq!((bg26.r, bg26.g, bg26.b), (0, 0, 0), "Sleep Settings canvas");
    let (x, y) = accessible_center(w, "Focus", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
    let focus = render_and_save(w, &out_dir, "26b-focus.png");
    // The chosen Night row has a check and outline. Unselected options keep the same layout.
    let (sx, sy) = accessible_center(w, "Sleep", "Button");
    let (ox, oy) = accessible_center(w, "Off", "Button");
    assert_eq!(sx, ox);
    let highlight = |y: f32| {
        (y as usize - 90..=y as usize + 90)
            .flat_map(|y| (sx as usize - 200..=sx as usize + 440).map(move |x| (x, y)))
            .map(|(x, y)| pixel_at(&focus, x, y))
            .filter(|p| p.r == 182 && p.g == 209 && p.b == 217)
            .count()
    };
    assert!(highlight(sy) > highlight(oy) + 240, "the Night selection must have a visible mark");
    w.set_quack_settings(&QuackSettingsView { clock_face: "flip".into(), ..Default::default() });

    // 27. 27-clock-calendar-glance.png (Flip Clock + optional Calendar Next-Event glance card)
    w.set_character_visible(false);
    w.set_clock("07:24");
    w.set_date("Tuesday 24 November");
    w.set_weather(Some(("partlycloudy", "Partly cloudy", "21°")));
    w.set_clock_face("flip");
    w.set_cards(&[]);
    w.set_jobs(&[]);
    w.set_calendar_glance(true, "Pediatrician", "Tomorrow 09:30");
    w.set_page("home");
    w.set_state("home");
    w.reveal_clock_controls();
    let s27 = render_and_save(w, &out_dir, "27-clock-calendar-glance.png");
    assert_rgb(&s27, 2, 2, [36,33,30]);
    assert_bento_dock(&s27);
    w.set_control_open(true);
    let (x, y) = accessible_center(w, "Updates", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
    let calendar = render_and_save(w, &out_dir, "27b-tray-calendar.png");
    accessible_center(w, "Pediatrician", "Text");
    assert!(count_bright_pixels(&calendar, 40, 100, 1200, 350, 120) > 500);
    w.set_control_open(false);
    w.set_calendar_glance(false, "", "");

    // 28. 28-cameras-multi-source.png (Multi-source 2-up wall with room-grouped choices & presets)
    #[cfg(target_os = "linux")]
    {
        use quack::cameras::{CameraChoiceView, CameraWallTile, CameraWallView};
        use quack_agent::cameras::{CameraLayout, CameraPreset, CameraStatus};
        use slint::{Rgba8Pixel, SharedPixelBuffer};

        let make_frame = |r: u8, g: u8, b: u8| {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(320, 180);
            for px in buf.make_mut_slice() {
                *px = Rgba8Pixel::new(r, g, b, 255);
            }
            buf
        };
        w.set_cameras_available(true);
        w.set_camera_wall(&CameraWallView {
            tiles: vec![
                CameraWallTile {
                    id: "nursery".into(),
                    name: "Nursery".into(),
                    status: CameraStatus::Live,
                    frame: Some(make_frame(38, 54, 72)),
                    has_audio: true,
                    unmuted: true,
                    retry_seconds: 0,
                },
                CameraWallTile {
                    id: "entrance".into(),
                    name: "Entrance".into(),
                    status: CameraStatus::Live,
                    frame: Some(make_frame(44, 62, 52)),
                    has_audio: true,
                    unmuted: false,
                    retry_seconds: 0,
                },
            ],
            choices: vec![
                CameraChoiceView {
                    id: "entrance".into(),
                    name: "Entrance".into(),
                    room: "Entryway".into(),
                    show_room_header: true,
                    badge: String::new(),
                    status: CameraStatus::Live,
                    thumbnail: Some(make_frame(44, 62, 52)),
                },
                CameraChoiceView {
                    id: "nursery".into(),
                    name: "Nursery".into(),
                    room: "Upstairs".into(),
                    show_room_header: true,
                    badge: String::new(),
                    status: CameraStatus::Live,
                    thumbnail: Some(make_frame(38, 54, 72)),
                },
            ],
            presets: vec![CameraPreset {
                id: "nursery_entrance".into(),
                name: "Nursery + Entrance".into(),
                layout: CameraLayout::TwoUp,
                slots: vec!["nursery".into(), "entrance".into()],
                unmuted: vec!["nursery".into()],
            }],
            layout: 2,
            constant_monitor: true,
        });
        w.set_page("cameras");
        let s28 = render_and_save(w, &out_dir, "28-cameras-multi-source.png");
        // Both halves of the 2-up wall should render non-black live frames + bottom pills.
        assert!(count_bright_pixels(&s28, 40, 120, 600, 680, 40) > 10_000);
        assert!(count_bright_pixels(&s28, 680, 120, 1240, 680, 40) > 10_000);
    }

    render_wake_words(w, &out_dir, false);
}

fn wake_words_fixture() -> WakeWordsPageView {
    // Wake Words manager with three active phrases across three languages.
    WakeWordsPageView {
        items: vec![
            WakeWordItemView {
                id: "quack_he".into(),
                phrase: "היי קוואק".into(),
                subtitle: "Hebrew · Recorded · 2 voices".into(),
                active: true,
                user_recorded: true,
                can_add_voice: true,
                read_only: false,
            },
            WakeWordItemView {
                id: "quack_ru".into(),
                phrase: "Привет Квак".into(),
                subtitle: "Russian · Recorded · 1 voice".into(),
                active: true,
                user_recorded: true,
                can_add_voice: true,
                read_only: false,
            },
            WakeWordItemView {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                subtitle: "English · Recorded · 2 voices".into(),
                active: true,
                user_recorded: true,
                can_add_voice: true,
                read_only: false,
            },
            WakeWordItemView {
                id: "okay_quack".into(),
                phrase: "Okay Quack".into(),
                subtitle: "English · Recorded · 1 voice".into(),
                active: false,
                user_recorded: true,
                can_add_voice: true,
                read_only: false,
            },
        ],
        active_count: 3,
        ..Default::default()
    }
}

#[test]
fn render_voice_feedback() {
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_clock(w, "07:24");
    Screen::set_state(w, "home");
    Screen::set_page(w, "wake-words");
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = |name: &'static str| {
        let events = events.clone();
        move |on| events.borrow_mut().push((name, on))
    };
    w.on_wake_chime_toggled(record("wake"));
    w.on_thinking_chime_toggled(record("thinking"));
    w.on_conversation_end_chime_toggled(record("end"));
    let toggles = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let wake_log = toggles.clone();
    Screen::on_wake_word_toggled(w, move |id, on| wake_log.borrow_mut().push((id, on)));
    let deleted = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let deleted_ids = deleted.clone();
    Screen::on_wake_word_deleted(w, move |id| deleted_ids.borrow_mut().push(id));

    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        fb.set_size(slint::PhysicalSize::new(size.0, size.1));
        let mut page = wake_words_fixture();
        for (lang, settings, labels) in [
            ("en", "Wake settings", ["Wake sound", "Thinking sound", "Conversation ended"]),
            ("he", "הגדרות הפעלה", ["צליל התעוררות", "צליל חשיבה", "סיום שיחה"]),
            ("ru", "Настройки активации", ["Звук пробуждения", "Звук ожидания", "Конец разговора"]),
        ] {
            Screen::set_ui_language(w, lang);
            w.set_wake_words_page(&page);
            slint::platform::update_timers_and_animations();
            w.window().take_snapshot().expect("wake phrase list");
            let tap = |label| {
                w.window().take_snapshot().expect("wake phrase actions");
                let (x, y) = accessible_center(w, label, "Button");
                lane_b_dispatch_tap(w.window(), x, y);
            };
            if lang == "en" {
                tap("Hey Quack …");
                render_and_save_at_size(w, &out, &format!("wake-manage-{orientation}.png"), size);
                accessible_center(w, "Add a voice", "Button");
                tap("Close");
                assert!(toggles.borrow().is_empty());
            }
            let (x, y) = accessible_center(w, "Okay Quack", "Checkbox");
            lane_b_dispatch_tap(w.window(), x, y);
            assert_eq!(toggles.take(), [("okay_quack".to_owned(), true)]);
            let (x, y) = accessible_center(w, settings, "Button");
            lane_b_dispatch_tap(w.window(), x, y);
            let suffix = if lang == "en" { String::new() } else { format!("-{lang}") };
            let filename = format!("voice-feedback-{orientation}{suffix}.png");
            render_and_save_at_size(w, &out, &filename, size);
            for label in labels {
                let (x, y) = accessible_center(w, label, "Checkbox");
                lane_b_dispatch_tap(w.window(), x, y);
            }
            assert_eq!(
                events.take(),
                [
                    ("wake", !page.wake_chime),
                    ("thinking", !page.thinking_chime),
                    ("end", !page.conversation_end_chime),
                ],
                "{orientation} {lang}"
            );
            if lang == "en" {
                tap("Hey Quack …");
                tap("Delete wake word");
                assert!(deleted.borrow().is_empty(), "first tap only asks for confirmation");
                render_and_save_at_size(w, &out, &format!("wake-delete-{orientation}.png"), size);
                tap("Cancel");
                tap("Hey Quack …");
                tap("Delete wake word");
                assert!(deleted.borrow().is_empty(), "closing forgets confirmation");
                // A refresh can reorder the list while the confirmation is open.
                page.items.swap(0, 2);
                w.set_wake_words_page(&page);
                w.window().take_snapshot().unwrap();
                let (tree, _) = w.qa_ui_tree();
                if !tree["elements"].as_array().unwrap().iter().any(|el| el["label"] == "Delete") {
                    tap("Delete wake word");
                }
                tap("Delete");
                assert_eq!(deleted.take(), ["hey_quack"]);
                assert!(toggles.borrow().is_empty(), "opening the menu must not toggle a phrase");
            }
            page.wake_chime = false;
            page.thinking_chime = !page.thinking_chime;
            page.conversation_end_chime = true;
            lane_b_dispatch_tap(w.window(), if lang == "he" { size.0 as f32 - 42.0 } else { 42.0 }, 44.0);
            assert_eq!(Screen::get_page(w), "wake-words");
            accessible_center(w, settings, "Button");
        }
    }
}

fn render_wake_words(w: &impl Screen, out_dir: &Path, portrait: bool) {
    let save = |landscape_name, portrait_name| {
        let (name, size) = if portrait {
            (portrait_name, (800, 1280))
        } else {
            (landscape_name, (1280, 800))
        };
        render_and_save_at_size(w, out_dir, name, size)
    };

    w.set_wake_words_page(&wake_words_fixture());
    w.set_wake_enroll(&WakeEnrollView::default());
    w.set_page("wake-words");
    let page = save("29-wake-words-page.png", "33-portrait-wake-words.png");
    let bg = pixel_at(&page, 16, 200);
    assert_eq!((bg.r, bg.g, bg.b), (36,33,30), "Wake Words page background");
    if portrait {
        assert!(count_bright_pixels(&page, 32, 100, 768, 960, 80) > 4_000);
    } else {
        assert!(count_bright_pixels(&page, 48, 100, 1232, 660, 80) > 4_000);
        assert_eq!(count_bright_pixels(&page, 300, 772, 980, 798, 40), 0);
    }

    // 29a. Empty Wake Words page (no legacy third-party built-in wake words)
    w.set_wake_words_page(&WakeWordsPageView::default());
    w.set_wake_enroll(&WakeEnrollView::default());
    w.set_page("wake-words");
    let empty_page = save("29b-wake-words-empty.png", "33b-portrait-wake-words-empty.png");
    let empty_bg = pixel_at(&empty_page, 16, 200);
    assert_eq!((empty_bg.r, empty_bg.g, empty_bg.b), (36,33,30), "Empty Wake Words page background");
    let (cx, cy) = if portrait { (400, 640) } else { (640, 400) };
    assert!(count_bright_pixels(&empty_page, cx - 180, cy - 220, cx + 180, cy, 90) > 1_200,
        "the empty list explains how to start recording");
    assert!(count_bright_pixels(&empty_page, cx - 160, cy + 90, cx + 160, cy + 210, 70) > 10_000,
        "the record action must remain visible");

    // 30. 30-wake-enroll-step1.png (Localized 3-language Quack preset picker + Custom)
    let presets = vec![
        WakePresetItemView {
            language_code: "en".into(),
            language_label: "English".into(),
            phrase: "Hey Quack".into(),
        },
        WakePresetItemView {
            language_code: "he".into(),
            language_label: "עברית".into(),
            phrase: "היי קוואק".into(),
        },
        WakePresetItemView {
            language_code: "ru".into(),
            language_label: "Русский".into(),
            phrase: "Привет Квак".into(),
        },
    ];
    w.set_wake_enroll(&WakeEnrollView {
        open: true,
        step: 1,
        phase: "choose_preset".into(),
        phrase: "היי קוואק".into(),
        status_title: "Choose a wake phrase".into(),
        feedback: String::new(),
        feedback_error: false,
        takes_done: 0,
        takes_total: 4,
        voice_clusters: 0,
        can_add_voice: false,
        test_hits: 0,
        heard_flash: false,
        can_save: false,
        selected_preset: 1,
        custom_selected: false,
        presets: presets.clone(),
        wave: vec![0.1; 16],
    });
    let s30 = save("30-wake-enroll-step1.png", "34-portrait-wake-enroll-step1.png");
    if portrait {
        assert!(count_bright_pixels(&s30, 60, 360, 740, 920, 100) > 1500);
        // The modal spans x=34..766 with preset content ending at x=734.
        assert_eq!(
            count_bright_pixels(&s30, 740, 505, 760, 705, 60),
            0,
            "preset chips overflow the modal's right padding"
        );
    } else {
        assert!(count_bright_pixels(&s30, 300, 150, 980, 650, 120) > 1500);
    }

    // 31. 31-wake-enroll-step2.png (Hands-free recorder with live input and one mark per take)
    w.set_wake_enroll(&WakeEnrollView {
        open: true,
        step: 2,
        phase: "recording".into(),
        phrase: "היי קוואק".into(),
        status_title: "Take 3 of 4".into(),
        feedback: "Nice — try a little further back".into(),
        feedback_error: false,
        takes_done: 2,
        takes_total: 4,
        voice_clusters: 0,
        can_add_voice: false,
        test_hits: 0,
        heard_flash: false,
        can_save: false,
        selected_preset: 1,
        custom_selected: false,
        presets: presets.clone(),
        wave: tapered_wave(16, 0.85),
    });
    let s31 = save("31-wake-enroll-step2.png", "35-portrait-wake-enroll-step2.png");
    if portrait {
        assert!(count_bright_pixels(&s31, 210, 460, 590, 800, 120) > 1200);
    } else {
        assert!(count_bright_pixels(&s31, 450, 220, 830, 560, 120) > 1200);
    }

    // 32. 32-wake-enroll-step3.png (Live verification "Heard it!" + Add Voice + Save & Turn On)
    w.set_wake_enroll(&WakeEnrollView {
        open: true,
        step: 3,
        phase: "testing".into(),
        phrase: "היי קוואק".into(),
        status_title: "Heard it! (2×)".into(),
        feedback: "Heard it!".into(),
        feedback_error: false,
        takes_done: 4,
        takes_total: 4,
        voice_clusters: 1,
        can_add_voice: true,
        test_hits: 2,
        heard_flash: true,
        can_save: true,
        selected_preset: 1,
        custom_selected: false,
        presets,
        wave: tapered_wave(16, 0.92),
    });
    let s32 = save("32-wake-enroll-step3.png", "36-portrait-wake-enroll-step3.png");
    if portrait {
        assert!(count_bright_pixels(&s32, 60, 360, 740, 920, 100) > 2000);
    } else {
        assert!(count_bright_pixels(&s32, 320, 200, 960, 660, 120) > 2000);
    }
    w.set_wake_enroll(&WakeEnrollView::default());
}

#[test]
fn render_first_live_flip_rollover_in_both_orientations() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared
            .fb_window()
            .expect("software window")
            .set_size(slint::PhysicalSize::new(width, height));
        check_first_live_flip_rollover(&prepared.screen, width, height);
    }
}

fn check_first_live_flip_rollover(w: &impl Screen, width: u32, height: u32) {
    let sample = || {
        slint::platform::update_timers_and_animations();
        w.window().take_snapshot().expect("live Flip frame")
    };
    let sample_after = |start: Instant, elapsed| {
        while start.elapsed() < Duration::from_millis(elapsed) {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(6));
        }
        sample()
    };
    w.set_still(false);
    w.set_page("home");
    w.set_state("home");
    w.set_clock("07:24");
    w.set_clock_face("flip");
    let _ = sample();
    let mut before = sample_after(Instant::now(), 500);
    assert_eq!((before.width(), before.height()), (width, height));

    for minute in ["07:25", "07:26"] {
        w.set_clock(minute);
        let start = Instant::now();
        let mut frames: Vec<_> = [0, 40, 100, 180, 260, 340, 520]
            .into_iter()
            .map(|elapsed| sample_after(start, elapsed))
            .collect();

        let settled = frames.pop().unwrap();
        assert!(
            before.as_bytes() != settled.as_bytes(),
            "{width}×{height} clock did not update to {minute}"
        );
        let intermediates: Vec<_> = frames
            .iter()
            .filter(|frame| {
                frame.as_bytes() != before.as_bytes()
                    && frame.as_bytes() != settled.as_bytes()
            })
            .collect();
        assert!(
            intermediates.windows(2).any(|pair| pair[0].as_bytes() != pair[1].as_bytes()),
            "{width}×{height} rollover to {minute} must produce distinct live flip frames"
        );
        before = settled;
    }
}

#[test]
fn render_flip_card_transition_frames() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_flip_frames(&prepared.screen, &out_dir);
}

fn render_flip_frames(w: &impl Screen, out_dir: &Path) {
    w.clear_sounds_fullbleed();
    w.set_night(false, "", false);
    w.set_cards(&[]);
    w.set_character_visible(false);
    w.set_clock_face("flip");
    w.set_page("home");
    w.set_state("home");
    w.set_still(true);
    w.set_clock("07:25");
    expand_home_clock(w);
    w.set_still(false);

    let key_ts = [0.0_f32, 0.25, 0.50, 0.75, 1.0];
    let mut frames = Vec::with_capacity(key_ts.len());
    for &t in &key_ts {
        w.set_flip_debug(t, "24");
        let snap = w.window().take_snapshot().expect("snapshot flip frame");
        assert_eq!((snap.width(), snap.height()), (1280, 800));
        frames.push(snap);
    }

    // Build a contact strip across the full-size resting Flip Clock.
    let crop_x = 52usize;
    let crop_y = 140usize;
    let crop_w = 1176usize;
    let crop_h = 520usize;
    let gap = 8usize;
    let strip_w = crop_w * key_ts.len() + gap * (key_ts.len() - 1);
    let mut strip = vec![0u8; strip_w * crop_h * 4];
    for (idx, frame) in frames.iter().enumerate() {
        let src = frame.as_slice();
        let src_w = frame.width() as usize;
        let dst_x0 = idx * (crop_w + gap);
        for y in 0..crop_h {
            for x in 0..crop_w {
                let p = src[(crop_y + y) * src_w + (crop_x + x)];
                let di = (y * strip_w + dst_x0 + x) * 4;
                strip[di] = p.r;
                strip[di + 1] = p.g;
                strip[di + 2] = p.b;
                strip[di + 3] = p.a;
            }
        }
    }
    let strip_path = out_dir.join("flip-transition-strip.png");
    let file = std::fs::File::create(&strip_path)
        .unwrap_or_else(|e| panic!("create {}: {e}", strip_path.display()));
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), strip_w as u32, crop_h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(&strip).expect("png data");

    // Resting frame (debug disabled) and still=true guard frame.
    w.set_flip_debug(-1.0, "");
    let resting = w.window().take_snapshot().expect("snapshot resting");

    w.set_still(true);
    w.set_flip_debug(0.25, "24");
    let still_guard = w.window().take_snapshot().expect("snapshot still guard");

    let count_diff_minutes_tile =
        |a: &SharedPixelBuffer<Rgba8Pixel>, b: &SharedPixelBuffer<Rgba8Pixel>, min_delta: u8| -> usize {
            // Minutes tile in the full-size landscape presentation.
            let sa = a.as_slice();
            let sb = b.as_slice();
            let mut changed = 0usize;
            for y in 88..700usize {
                for x in 653..1254usize {
                    let pa = sa[y * 1280 + x];
                    let pb = sb[y * 1280 + x];
                    if pa.r.abs_diff(pb.r) >= min_delta
                        || pa.g.abs_diff(pb.g) >= min_delta
                        || pa.b.abs_diff(pb.b) >= min_delta
                    {
                        changed += 1;
                    }
                }
            }
            changed
        };

    // 1. Frame t=0.25 differs meaningfully from t=0.0 AND t=1.0 (Phase 1 upper flap actively folding).
    assert!(
        count_diff_minutes_tile(&frames[1], &frames[0], 2) > 400,
        "t=0.25 must differ meaningfully from t=0.0"
    );
    assert!(
        count_diff_minutes_tile(&frames[1], &frames[4], 8) > 800,
        "t=0.25 must differ meaningfully from t=1.0"
    );

    // 2. Frame t=0.75 differs meaningfully from t=0.0 AND t=1.0 (Phase 2 lower flap actively unfolding).
    assert!(
        count_diff_minutes_tile(&frames[3], &frames[0], 8) > 800,
        "t=0.75 must differ meaningfully from t=0.0"
    );
    assert!(
        count_diff_minutes_tile(&frames[3], &frames[4], 2) > 400,
        "t=0.75 must differ meaningfully from t=1.0"
    );

    // Also verify midpoint (t=0.50) has upper "25" and lower "24", differing from both 07:24 and 07:25.
    assert!(
        count_diff_minutes_tile(&frames[2], &frames[0], 20) > 600
            && count_diff_minutes_tile(&frames[2], &frames[4], 20) > 600,
        "t=0.50 midpoint must show split 25/24 differing from both 24 and 25"
    );

    // 3. Frame t=1.0 equals resting frame pixel-for-pixel.
    assert_eq!(
        frames[4].as_bytes(),
        resting.as_bytes(),
        "t=1.0 must match resting frame pixel-for-pixel"
    );

    // 4. With still(true), debug t=0.25 stays pixel-identical to resting 07:25.
    assert_eq!(
        still_guard.as_bytes(),
        resting.as_bytes(),
        "still(true) must suppress split-flap animation"
    );
}

#[test]
fn render_startup_welcome_transition_landscape_and_portrait() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_startup_welcome_for_size(
        &prepared.screen,
        &out_dir,
        "startup-transition-landscape.png",
        (1280, 800),
    );

    Screen::set_still(&prepared.screen, true);
    Screen::set_night(&prepared.screen, false, "", false);
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    // Snap layout to portrait while still=true so orient-settle remains 1.0.
    let _ = prepared.screen.window().take_snapshot();
    render_startup_welcome_for_size(
        &prepared.screen,
        &out_dir,
        "startup-transition-portrait.png",
        (800, 1280),
    );
}

fn render_startup_welcome_for_size(
    w: &impl Screen,
    out_dir: &Path,
    strip_filename: &str,
    size: (u32, u32),
) {
    let (fw, fh) = size;
    w.set_still(true);
    w.clear_sounds_fullbleed();
    w.set_night(false, "", false);
    w.set_cards(&[]);
    w.set_character_visible(false);
    w.set_clock_face("minimal");
    w.set_page("home");
    w.set_state("home");
    w.set_clock("09:41");
    w.set_date("Saturday 28 November");
    w.set_weather(Some(("sunny", "Sunny", "21°")));
    let _ = w.window().take_snapshot();
    w.set_still(false);

    let keyframes = [
        (0.22_f32, 0.35_f32),
        (0.70, 0.88),
        (1.12, 0.25),
        (1.28, 0.0),
        (1.46, 0.0),
        (1.64, 0.0),
    ];
    let mut frames = Vec::with_capacity(keyframes.len());
    for &(t, rms) in &keyframes {
        w.set_startup_welcome(t, rms);
        let snap = w.window().take_snapshot().expect("snapshot startup frame");
        assert_eq!((snap.width(), snap.height()), size, "{strip_filename} t={t}");
        frames.push(snap);
    }

    image::save_buffer(
        out_dir.join(format!("startup-{fw}x{fh}.png")), frames[1].as_bytes(),
        fw, fh, image::ColorType::Rgba8,
    ).expect("save full-resolution welcome mark");

    // Build 3x2 contact strip (2x box downsampled per panel, 8px #181a1f separator).
    let pw = (fw / 2) as usize;
    let ph = (fh / 2) as usize;
    let gap = 8usize;
    let cols = 3usize;
    let rows = 2usize;
    let strip_w = pw * cols + gap * (cols - 1);
    let strip_h = ph * rows + gap * (rows - 1);
    let mut strip = vec![0u8; strip_w * strip_h * 4];
    for px in strip.chunks_exact_mut(4) {
        px[0] = 0x18;
        px[1] = 0x1a;
        px[2] = 0x1f;
        px[3] = 0xff;
    }

    let fw_us = fw as usize;
    for (idx, frame) in frames.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let dst_x0 = col * (pw + gap);
        let dst_y0 = row * (ph + gap);
        let src = frame.as_slice();
        for y in 0..ph {
            for x in 0..pw {
                let p00 = src[(2 * y) * fw_us + (2 * x)];
                let p01 = src[(2 * y) * fw_us + (2 * x + 1)];
                let p10 = src[(2 * y + 1) * fw_us + (2 * x)];
                let p11 = src[(2 * y + 1) * fw_us + (2 * x + 1)];
                let di = ((dst_y0 + y) * strip_w + (dst_x0 + x)) * 4;
                strip[di] = ((p00.r as u16 + p01.r as u16 + p10.r as u16 + p11.r as u16) / 4) as u8;
                strip[di + 1] =
                    ((p00.g as u16 + p01.g as u16 + p10.g as u16 + p11.g as u16) / 4) as u8;
                strip[di + 2] =
                    ((p00.b as u16 + p01.b as u16 + p10.b as u16 + p11.b as u16) / 4) as u8;
                strip[di + 3] = 0xff;
            }
        }
    }

    let strip_path = out_dir.join(strip_filename);
    let file = std::fs::File::create(&strip_path)
        .unwrap_or_else(|e| panic!("create {}: {e}", strip_path.display()));
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), strip_w as u32, strip_h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(&strip).expect("png data");

    let count_diff =
        |a: &SharedPixelBuffer<Rgba8Pixel>, b: &SharedPixelBuffer<Rgba8Pixel>, min_delta: u8| -> usize {
            a.as_slice()
                .iter()
                .zip(b.as_slice().iter())
                .filter(|(pa, pb)| {
                    pa.r.abs_diff(pb.r) >= min_delta
                        || pa.g.abs_diff(pb.g) >= min_delta
                        || pa.b.abs_diff(pb.b) >= min_delta
                })
                .count()
        };

    // 1. At t = 0.70 (frames[1]), center has significant bright Warm Ivory pixels (duck + wordmark),
    //    while the bottom dock strip is pure #000000.
    let center_ivory = {
        let mut count = 0usize;
        let slice = frames[1].as_slice();
        for y in (fh as usize / 5)..(fh as usize * 3 / 4) {
            for x in (fw as usize / 4)..(fw as usize * 3 / 4) {
                let p = slice[y * fw_us + x];
                if p.r >= 200 && p.g >= 200 && p.b >= 190 {
                    count += 1;
                }
            }
        }
        count
    };
    assert!(
        center_ivory > 3000,
        "{strip_filename}: expected Warm Ivory duck + wordmark in center at t=0.70, got {center_ivory}"
    );
    let dock_y0 = fh as usize - 160;
    let dock_y1 = fh as usize - 60;
    assert_eq!(
        count_bright_pixels(&frames[1], 0, dock_y0, fw_us, dock_y1, 10),
        0,
        "{strip_filename}: bottom dock strip must remain pure #000000 at t=0.70"
    );

    // 2. t=1.28 (frames[3]) and t=1.46 (frames[4]) each differ meaningfully from t=0.70 and settled t=1.64.
    for (idx, t_label) in [(3usize, "t=1.28"), (4usize, "t=1.46")] {
        let diff_from_peak = count_diff(&frames[idx], &frames[1], 6);
        let diff_from_settled = count_diff(&frames[idx], &frames[5], 6);
        assert!(
            diff_from_peak > 1000,
            "{strip_filename}: {t_label} must differ from t=0.70 (>1000 px), got {diff_from_peak}"
        );
        assert!(
            diff_from_settled > 1000,
            "{strip_filename}: {t_label} must differ from t=1.64 (>1000 px), got {diff_from_settled}"
        );
    }

    // 3. t = 1.64 (frames[5]) is pixel-identical to resting set_startup_welcome(-1.0, 0.0).
    w.set_startup_welcome(-1.0, 0.0);
    let resting = w.window().take_snapshot().expect("snapshot resting");
    assert_eq!(
        count_diff(&frames[5], &resting, 1),
        0,
        "{strip_filename}: t=1.64 must be pixel-identical to resting (-1.0, 0.0)"
    );

    // 4. With set_still(true) and set_startup_welcome(0.70, 0.88), snapshot matches resting with still=true.
    w.set_still(true);
    w.set_startup_welcome(-1.0, 0.0);
    let still_resting = w.window().take_snapshot().expect("snapshot still resting");
    w.set_startup_welcome(0.70, 0.88);
    let still_active = w.window().take_snapshot().expect("snapshot still guard");
    assert_eq!(
        count_diff(&still_active, &still_resting, 1),
        0,
        "{strip_filename}: still(true) must suppress startup welcome"
    );

    // 5. With set_night(true, "", false) and set_startup_welcome(0.70, 0.88), snapshot matches night resting.
    w.set_still(false);
    w.set_night(true, "", false);
    w.set_startup_welcome(-1.0, 0.0);
    let night_resting = w.window().take_snapshot().expect("snapshot night resting");
    w.set_startup_welcome(0.70, 0.88);
    let night_active = w.window().take_snapshot().expect("snapshot night guard");
    assert_eq!(
        count_diff(&night_active, &night_resting, 1),
        0,
        "{strip_filename}: night mode must suppress startup welcome"
    );
}

#[test]
fn render_airplay_apple_music_and_mirror_transport_visuals() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");
    let yt_dir = root.join("crates/spike-ui/fixtures/youtube");
    let cover = load_rgba_png(&yt_dir.join("airplay-cover.png"));

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_airplay_landscape_and_mirror(&prepared.screen, &out_dir, &cover);

    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    render_airplay_portrait(&prepared.screen, &out_dir, &cover);
}

fn assert_music_transport(frame: &SharedPixelBuffer<Rgba8Pixel>) {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let left = (w - 280) / 2;
    for x in [left, left + 216] {
        assert_rgb(frame, x + 8, h - 65, [26, 24, 22]);
        assert!(count_bright_pixels(frame, x + 18, h - 80, x + 46, h - 50, 140) > 25);
        assert_rgb(frame, x + 2, h - 95, [36, 33, 30]);
    }
    assert_rgb(frame, left + 110, h - 65, [255, 218, 135]);
    // Two dark bars in the pause key, separated by the butter fill.
    for x in [left + 132, left + 145] {
        let px = pixel_at(frame, x, h - 65);
        assert!(px.r < 120 && px.g < 120);
    }
    assert_rgb(frame, left + 139, h - 65, [255, 218, 135]);
    // A separate Stop key stays in the trailing corner for every source.
    assert_rgb(frame, w - 88, h - 64, [26, 24, 22]);
    assert!(count_bright_pixels(frame, w - 78, h - 80, w - 46, h - 48, 140) > 25);
    for y in h - 16..h {
        for x in 0..w {
            assert_rgb(frame, x, y, [36, 33, 30]);
        }
    }
}

fn assert_sender_controls(w: &impl Screen, frame: &SharedPixelBuffer<Rgba8Pixel>) {
    let (width, height) = (frame.width() as usize, frame.height() as usize);
    accessible_center(w, "Control playback on the sender", "Text");
    accessible_center(w, "Stop playback", "Button");
    let (tree, _) = w.qa_ui_tree();
    assert!(!tree["elements"].as_array().unwrap().iter().any(|e| {
        matches!(e["label"].as_str(), Some("Previous track" | "Next track" | "Seek track position"))
    }), "sender-only playback cannot expose remote actions");
    assert_rgb(frame, width / 2, height - 65, [36, 33, 30]);
    assert!(
        count_bright_pixels(frame, width - 68, height - 80, width - 36, height - 48, 150) > 20,
        "the local Stop action must remain visible"
    );
}

fn render_airplay_landscape_and_mirror(w: &impl Screen, out_dir: &Path, cover: &Image) {
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_state(w, "home");

    // 1. AirPlay Apple Music fullscreen in Landscape (1280x800): lyrics closed, lyrics open, and remote-controls=false.
    w.set_airplay_meta("Quack Display", true);
    w.set_music_control_target("airplay");
    w.set_music(Some(&MusicView {
        title: "Wings for Marie, Pt. 1".into(),
        artist: "TOOL".into(),
        album: "10,000 Days".into(),
        source: "AirPlay · Living Room iPhone".into(),
    }));
    w.set_music_cover(Some(cover.clone()), false);
    w.set_music_lyrics(
        "You believed in movements none could see",
        "What have I done to be a son to an angel",
        "What have I done to be worthy",
        "Daylight dims leaving cold fluorescence",
    );
    w.set_music_lyrics_open(false);
    w.set_page("airplay");

    let land_closed = render_and_save(w, out_dir, "lane-a-airplay-landscape.png");
    let tint = pixel_at(&land_closed, 2, 2);
    assert!(tint.b > tint.r + 20 && tint.b <= 92, "album tint must be cool and dark");
    assert_music_transport(&land_closed);
    let toggles = std::rc::Rc::new(std::cell::Cell::new(0));
    let events = toggles.clone();
    w.on_volume_hud_toggled(move || events.set(events.get() + 1));
    let (x, y) = accessible_center(w, "Volume", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
    assert_eq!(toggles.get(), 1, "music volume key reaches the shared HUD callback");

    w.set_music_lyrics_open(true);
    let land_lyrics = render_and_save(w, out_dir, "lane-a-airplay-landscape-lyrics.png");
    assert!(
        count_bright_pixels(&land_lyrics, 464, 140, 1180, 560, 140) > 1500,
        "Landscape lyrics stage must render crisply"
    );

    // Legacy "music" route alias must render the centered QuackAirPlayApp, never the old right-offset column.
    w.set_music_control_target("airplay");
    w.set_music_lyrics_open(false);
    w.set_page("music");
    let land_music_alias = render_and_save(w, out_dir, "lane-a-music-alias-landscape.png");
    assert!(land_music_alias.as_bytes() == land_closed.as_bytes(), "Music opens the same AirPlay surface");

    // Stop remains visible in the dock when the remote transport is unavailable.
    w.set_page("airplay");
    w.set_music_lyrics_open(false);
    w.set_music_control_target("");
    let land_no_remote = render_and_save(w, out_dir, "lane-a-airplay-landscape-noremote.png");
    assert_sender_controls(w, &land_no_remote);

    // 2. MirrorTransport HLS controls with redesigned -10 / +10 icons in Landscape (1280x800).
    w.set_music(None);
    w.set_music_cover(None, false);
    w.set_mirror(true, "Living Room iPhone", 1280, 720);
    w.set_mirror_frame(cover.clone());
    w.set_mirror_chrome(true);
    w.set_mirror_transport(Some(quack::airplay::VideoTransport {
        session: 1,
        position: 42.0,
        duration: 180.0,
        seekable: true,
        playing: true,
    }));
    w.set_page("mirror");
    let mirror = render_and_save(w, out_dir, "lane-a-mirror-transport.png");
    assert!(
        count_bright_pixels(&mirror, 480, 640, 800, 760, 110) > 500,
        "MirrorTransport -10 / Play-Pause / +10 controls must render crisply"
    );
    w.set_mirror_transport(None);
    w.set_mirror_chrome(false);
    w.set_mirror(false, "", 0, 0);
}

fn render_airplay_portrait(w: &impl Screen, out_dir: &Path, cover: &Image) {
    // 3. AirPlay Apple Music fullscreen in Portrait (800x1280): lyrics closed and lyrics open.
    w.set_music_control_target("airplay");
    w.set_music(Some(&MusicView {
        title: "Wings for Marie, Pt. 1".into(),
        artist: "TOOL".into(),
        album: "10,000 Days".into(),
        source: "AirPlay · Living Room iPhone".into(),
    }));
    w.set_music_cover(Some(cover.clone()), false);
    w.set_music_lyrics_open(false);
    w.set_page("airplay");

    let port_closed =
        render_and_save_at_size(w, out_dir, "lane-a-airplay-portrait.png", (800, 1280));
    let tint = pixel_at(&port_closed, 2, 2);
    assert!(tint.b > tint.r + 20 && tint.b <= 92, "portrait uses the same album tint");
    assert_music_transport(&port_closed);
    assert!(count_bright_pixels(&port_closed, 732, 1200, 764, 1232, 150) > 20, "Stop remains available");

    w.set_music_lyrics_open(true);
    let port_lyrics = render_and_save_at_size(
        w,
        out_dir,
        "lane-a-airplay-portrait-lyrics.png",
        (800, 1280),
    );
    assert!(
        count_bright_pixels(&port_lyrics, 56, 460, 744, 1060, 140) > 1500,
        "Portrait synced lyrics stage must render crisply"
    );

    w.set_music_lyrics_open(false);
    w.set_music_control_target("");
    let sender = render_and_save_at_size(w, out_dir, "lane-a-airplay-portrait-noremote.png", (800, 1280));
    assert_sender_controls(w, &sender);
}

// ---- Lane B Regression Tests (Bugs #3, #9, #10, #17, #18, #19, #20, #23) --------------------

fn lane_b_dispatch_swipe(window: &slint::Window, x0: f32, y0: f32, x1: f32, y1: f32, steps: usize) {
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let button = PointerEventButton::Left;
    let start = LogicalPosition::new(x0, y0);
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let pos = LogicalPosition::new(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
        window.dispatch_event(WindowEvent::PointerMoved { position: pos });
    }
    let end = LogicalPosition::new(x1, y1);
    window.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button,
    });
    slint::platform::update_timers_and_animations();
}

fn lane_b_dispatch_tap(window: &slint::Window, x: f32, y: f32) {
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let button = PointerEventButton::Left;
    let pos = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position: pos });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button,
    });
    slint::platform::update_timers_and_animations();
}

#[test]
fn lane_b_home_swipe_down_state_machine_both_orientations() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_clock_face(w, "minimal");
    Screen::set_clock(w, "09:41");
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    for (width, height, label) in [(1280u32, 800u32, "landscape"), (800, 1280, "portrait")] {
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(slint::PhysicalSize::new(width, height));
        }
        w.set_control_open(false);
        w.invoke_hide_clock_controls();
        let _ = w.window().take_snapshot();

        let cx = width as f32 * 0.5;

        // 1. Idle Home body swipe down -> opens Control Tray from anywhere on Home.
        assert!(!w.get_clock_controls_shown(), "{label}: starts idle");
        assert!(!w.get_control_open(), "{label}: tray starts closed");
        lane_b_dispatch_swipe(w.window(), cx, 260.0, cx, 460.0, 10);
        assert!(
            w.get_control_open(),
            "{label}: idle Home body swipe-down must open Control Tray"
        );
        w.set_control_open(false);
        let _ = w.window().take_snapshot();

        // Expanded and compact clocks use the same single pull. A reversed drag cancels.
        w.invoke_reveal_clock_controls();
        let _ = w.window().take_snapshot();
        assert!(w.get_clock_controls_shown(), "{label}: controls revealed");
        lane_b_dispatch_swipe(w.window(), cx, 260.0, cx, 460.0, 10);
        assert!(w.get_control_open(), "{label}: the first pull must open Controls");
        w.set_control_open(false);
        let _ = w.window().take_snapshot();
        w.invoke_reveal_clock_controls();
        use slint::LogicalPosition;
        use slint::platform::{PointerEventButton, WindowEvent};
        let position = LogicalPosition::new(cx, 260.0);
        let button = PointerEventButton::Left;
        w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(cx, 424.0),
        });
        assert!(w.get_control_dragging());
        w.window().dispatch_event(WindowEvent::PointerMoved { position });
        w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(!w.get_control_open() && !w.get_control_dragging());
        assert!(w.get_clock_controls_shown(), "{label}: cancel preserves the dock");

        // The bezel pull works even with the dock open.
        w.invoke_reveal_clock_controls();
        let _ = w.window().take_snapshot();
        assert!(w.get_clock_controls_shown(), "{label}: controls revealed again");
        lane_b_dispatch_swipe(w.window(), cx, 24.0, cx, 200.0, 10);
        assert!(
            w.get_control_open(),
            "{label}: top-tip swipe-down on expanded Home must open tray directly"
        );
        w.set_control_open(false);
        w.invoke_hide_clock_controls();
        let _ = w.window().take_snapshot();

        // 5. Stationary tap on idle Home -> reveals controls (tray stays closed).
        lane_b_dispatch_tap(w.window(), cx, 300.0);
        assert!(
            w.get_clock_controls_shown(),
            "{label}: stationary tap on Home must still reveal controls"
        );
        assert!(
            !w.get_control_open(),
            "{label}: stationary tap must not open tray"
        );
    }
}

#[test]
fn lane_b_control_tray_zero_flash_on_airplay_start() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_page(w, "apps");
    Screen::set_state(w, "home");
    Screen::set_music(w, None);
    w.set_control_open(false);
    let _ = w.window().take_snapshot().expect("initial settled apps frame");

    // Re-enable live animations and let any startup/page animations fully settle before baseline.
    Screen::set_still(w, false);
    let settle_start = Instant::now();
    while settle_start.elapsed() < Duration::from_millis(260) {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(8));
    }
    slint::platform::update_timers_and_animations();
    let baseline = w.window().take_snapshot().expect("baseline apps frame");
    assert!(
        !w.get_qa_control_visible(),
        "control tray must start invisible on apps screen"
    );

    // Flip music-playing=true (growing control.height by +116px) while tray is closed.
    Screen::set_music(
        w,
        Some(&MusicView {
            title: "Morning Jazz".into(),
            artist: "Quartet".into(),
            album: "Studio".into(),
            source: "AirPlay".into(),
        }),
    );

    let start = Instant::now();
    for &ms in &[0u64, 50, 100, 190] {
        while start.elapsed() < Duration::from_millis(ms) {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(5));
        }
        slint::platform::update_timers_and_animations();
        let snap = w.window().take_snapshot().expect("step snapshot");
        assert!(
            !w.get_qa_control_visible(),
            "control tray flashed visible at {ms}ms after AirPlay started"
        );
        assert!(
            !w.get_control_open(),
            "control-open must stay false at {ms}ms"
        );
        // Verify zero pixel diff in the top 160px strip where the tray bottom would flash.
        let b_px = baseline.as_slice();
        let s_px = snap.as_slice();
        let stride = snap.width() as usize;
        let mut diff_px = 0usize;
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (stride, 0usize, 160usize, 0usize);
        for y in 0..160usize {
            for x in 0..stride {
                let a = b_px[y * stride + x];
                let b = s_px[y * stride + x];
                if a.r.abs_diff(b.r) > 2 || a.g.abs_diff(b.g) > 2 || a.b.abs_diff(b.b) > 2 {
                    diff_px += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert_eq!(
            diff_px, 0,
            "top 160px strip changed by {diff_px} px (bounds x={min_x}..={max_x}, y={min_y}..={max_y}) at {ms}ms when AirPlay started on apps"
        );
        if ms == 50 {
            save_png(w, &out_dir.join("lane-b-tray-zero-flash.png")).expect("save tray proof png");
        }
    }
}

#[test]
fn lane_b_weather_overview_and_daily_view_both_orientations() {
    use quack::ui::{QuackWeatherDayView, QuackWeatherHourView, QuackWeatherView};

    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_clock(w, "09:41");
    Screen::set_page(w, "weather");
    Screen::set_state(w, "home");

    let weather = QuackWeatherView {
        day_readings: Vec::new(),
        ready: true,
        ambient_moment: false,
        location: "Coastal Town".into(),
        condition_kind: "partlycloudy".into(),
        condition_label: "Partly Cloudy".into(),
        is_day: true,
        temperature: "22°".into(),
        high_low: "H: 26°  L: 14°".into(),
        summary: "Partly cloudy with a mild afternoon breeze.".into(),
        feels_like: "21°".into(),
        humidity: "54%".into(),
        wind: "14 km/h".into(),
        uv_sun: "UV 5 · 17:18".into(),
        ambient_hint: String::new(),
        hourly: vec![
            QuackWeatherHourView {
                time: "Now".into(),
                kind: "partlycloudy".into(),
                temp: "22°".into(),
                precip: String::new(),
                detail: "Partly cloudy · 22°".into(),
            },
            QuackWeatherHourView {
                time: "11:00".into(),
                kind: "sunny".into(),
                temp: "24°".into(),
                precip: String::new(),
                detail: "Sunny · 24°".into(),
            },
            QuackWeatherHourView {
                time: "12:00".into(),
                kind: "sunny".into(),
                temp: "25°".into(),
                precip: String::new(),
                detail: "Sunny · 25°".into(),
            },
            QuackWeatherHourView {
                time: "13:00".into(),
                kind: "partlycloudy".into(),
                temp: "26°".into(),
                precip: "10%".into(),
                detail: "Partly cloudy · 26°".into(),
            },
            QuackWeatherHourView {
                time: "14:00".into(),
                kind: "cloudy".into(),
                temp: "25°".into(),
                precip: "20%".into(),
                detail: "Cloudy · 25°".into(),
            },
            QuackWeatherHourView {
                time: "15:00".into(),
                kind: "rainy".into(),
                temp: "22°".into(),
                precip: "60%".into(),
                detail: "Light rain · 22°".into(),
            },
            QuackWeatherHourView {
                time: "16:00".into(),
                kind: "partlycloudy".into(),
                temp: "21°".into(),
                precip: "15%".into(),
                detail: "Clearing · 21°".into(),
            },
            QuackWeatherHourView {
                time: "17:00".into(),
                kind: "sunny".into(),
                temp: "19°".into(),
                precip: String::new(),
                detail: "Clear · 19°".into(),
            },
        ],
        daily: vec![
            QuackWeatherDayView {
                date: "Monday, 30 November".into(),
                day: "Today".into(),
                kind: "partlycloudy".into(),
                condition: "Partly Cloudy".into(),
                rain: "15% chance of rain".into(),
                sunlight: "Sunrise 06:34 · Sunset 17:18".into(),
                precip: "15%".into(),
                low: "16°".into(),
                high: "26°".into(),
                low_frac: 0.25,
                high_frac: 1.0,
                show_current_dot: true,
                current_frac: 0.65,
            },
            QuackWeatherDayView {
                date: "Tuesday, 1 December".into(),
                day: "Tomorrow".into(),
                kind: "rainy".into(),
                condition: "Showers".into(),
                rain: "70% chance of rain".into(),
                sunlight: "Sunrise 06:35 · Sunset 17:18".into(),
                precip: "70%".into(),
                low: "13°".into(),
                high: "21°".into(),
                low_frac: 0.0,
                high_frac: 0.62,
                show_current_dot: false,
                current_frac: 0.0,
            },
            QuackWeatherDayView {
                date: "Wednesday, 2 December".into(),
                day: "Wed".into(),
                kind: "sunny".into(),
                condition: "Sunny".into(),
                rain: String::new(),
                sunlight: "Sunrise 06:36 · Sunset 17:18".into(),
                precip: String::new(),
                low: "14°".into(),
                high: "23°".into(),
                low_frac: 0.08,
                high_frac: 0.77,
                show_current_dot: false,
                current_frac: 0.0,
            },
            QuackWeatherDayView {
                date: "Thursday, 3 December".into(),
                day: "Thu".into(),
                kind: "cloudy".into(),
                condition: "Cloudy".into(),
                rain: "20% chance of rain".into(),
                sunlight: "Sunrise 06:37 · Sunset 17:18".into(),
                precip: "20%".into(),
                low: "15°".into(),
                high: "22°".into(),
                low_frac: 0.15,
                high_frac: 0.69,
                show_current_dot: false,
                current_frac: 0.0,
            },
            QuackWeatherDayView {
                date: "Friday, 4 December".into(),
                day: "Fri".into(),
                kind: "sunny".into(),
                condition: "Clear".into(),
                rain: String::new(),
                sunlight: "Sunrise 06:38 · Sunset 17:18".into(),
                precip: String::new(),
                low: "16°".into(),
                high: "25°".into(),
                low_frac: 0.25,
                high_frac: 0.92,
                show_current_dot: false,
                current_frac: 0.0,
            },
            QuackWeatherDayView {
                date: "Saturday, 5 December".into(),
                day: "Sat".into(),
                kind: "partlycloudy".into(),
                condition: "Partly Cloudy".into(),
                rain: String::new(),
                sunlight: "Sunrise 06:39 · Sunset 17:18".into(),
                precip: String::new(),
                low: "15°".into(),
                high: "24°".into(),
                low_frac: 0.15,
                high_frac: 0.85,
                show_current_dot: false,
                current_frac: 0.0,
            },
            QuackWeatherDayView {
                date: "Sunday, 6 December".into(),
                day: "Sun".into(),
                kind: "sunny".into(),
                condition: "Sunny".into(),
                rain: String::new(),
                sunlight: "Sunrise 06:40 · Sunset 17:18".into(),
                precip: String::new(),
                low: "17°".into(),
                high: "26°".into(),
                low_frac: 0.31,
                high_frac: 1.0,
                show_current_dot: false,
                current_frac: 0.0,
            },
        ],
    };
    Screen::set_quack_weather(w, &weather);

    let count_diff = |a: &SharedPixelBuffer<Rgba8Pixel>, b: &SharedPixelBuffer<Rgba8Pixel>, tol: u8| -> usize {
        a.as_slice()
            .iter()
            .zip(b.as_slice().iter())
            .filter(|(pa, pb)| {
                pa.r.abs_diff(pb.r) > tol || pa.g.abs_diff(pb.g) > tol || pa.b.abs_diff(pb.b) > tol
            })
            .count()
    };

    for (width, height, orient) in [
        (1280u32, 800u32, "landscape"),
        (800, 1280, "portrait"),
    ] {
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(slint::PhysicalSize::new(width, height));
        }
        Screen::set_page(w, "weather");
        let hourly_snap = w.window().take_snapshot().expect("weather overview snap");
        save_png(
            w,
            &out_dir.join(format!("lane-b-weather-overview-{orient}.png")),
        )
        .expect("save weather overview png");

        for night in [false, true] {
            use slint::LogicalPosition;
            use slint::platform::{PointerEventButton, WindowEvent};

            Screen::set_night(w, night, "", false);
            Screen::set_still(w, !night);
            let idle = w.window().take_snapshot().expect("hourly at rest");
            let (x, y) = accessible_center(w, "Hourly forecast, Now", "Text");
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            w.window().dispatch_event(WindowEvent::PointerMoved { position });
            w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            // Flickable holds PointerPressed briefly (~100 ms) to disambiguate drags from holds.
            std::thread::sleep(Duration::from_millis(120));
            slint::platform::update_timers_and_animations();
            let pressed = w.window().take_snapshot().expect("pressed hour");
            assert!(
                count_diff(&idle, &pressed, 4) > 100,
                "{orient} night={night}: holding an hour must paint pressed feedback"
            );
            assert_eq!((x, y), accessible_center(w, "Hourly forecast, Now", "Text"));
            w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            let released = w.window().take_snapshot().expect("released hour");
            assert_eq!(idle.as_bytes(), released.as_bytes(), "{orient}: an hour opened a popup");
        }
        Screen::set_still(w, true);
        Screen::set_night(w, false, "", false);

        let (x, y) = accessible_center(w, "7 days", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        let overview_snap = w.window().take_snapshot().expect("daily overview");
        assert!(count_diff(&hourly_snap, &overview_snap, 10) > 1_000, "{orient}: forecast did not change");
        accessible_center(w, "Hourly", "Button");
        let (day_tap_x, day_tap_y) = accessible_center(w, "Daily forecast, Today", "Button");
        lane_b_dispatch_tap(w.window(), day_tap_x, day_tap_y);
        let daily_snap = w.window().take_snapshot().expect("weather daily snap");
        assert!(
            count_diff(&daily_snap, &overview_snap, 10) > 100_000,
            "{orient}: tapping daily forecast row must open DailyForecastPage"
        );
        save_png(
            w,
            &out_dir.join(format!("lane-b-weather-daily-{orient}.png")),
        )
        .expect("save weather daily png");

        // Location is a temporary choice. It must not reset the selected date or range.
        let (x, y) = accessible_center(w, "Location", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        accessible_center(w, "Ask Quack", "Button");
        accessible_center(w, "Open companion", "Button");
        save_png(w, &out_dir.join(format!("weather-location-{orient}.png"))).unwrap();
        let (x, y) = accessible_center(w, "Close", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        let restored_detail = w.window().take_snapshot().unwrap();
        assert!(count_diff(&daily_snap, &restored_detail, 4) < 500, "{orient}: Location lost the selected day");

        // Tapping top-left Back to Weather chevron returns to Weather overview (never exits Weather).
        lane_b_dispatch_tap(w.window(), 48.0, 42.0);
        let after_back_snap = w.window().take_snapshot().expect("weather after back snap");
        assert_eq!(
            w.get_page().as_str(),
            "weather",
            "{orient}: tapping Back to Weather must stay on Weather"
        );
        let back_diff_overview = count_diff(&after_back_snap, &overview_snap, 12);
        let back_diff_daily = count_diff(&after_back_snap, &daily_snap, 12);
        assert!(
            back_diff_overview < 500 && back_diff_daily > 100_000,
            "{orient}: tapping Back to Weather must restore Weather overview (diff_overview={back_diff_overview}, diff_daily={back_diff_daily})"
        );

        // Re-open DailyForecastPage and swipe right from left edge -> returns to Weather overview.
        lane_b_dispatch_tap(w.window(), day_tap_x, day_tap_y);
        let reopened_snap = w.window().take_snapshot().expect("weather reopened snap");
        assert!(
            count_diff(&reopened_snap, &daily_snap, 4) < 500,
            "{orient}: re-tapping daily row must re-open DailyForecastPage"
        );
        let mid_y = height as f32 * 0.5;
        lane_b_dispatch_swipe(w.window(), 16.0, mid_y, 240.0, mid_y, 10);
        let after_swipe_snap = w.window().take_snapshot().expect("weather after swipe snap");
        assert_eq!(
            w.get_page().as_str(),
            "weather",
            "{orient}: left-edge swipe on DailyForecastPage must stay on Weather"
        );
        let swipe_diff_overview = count_diff(&after_swipe_snap, &overview_snap, 12);
        let swipe_diff_daily = count_diff(&after_swipe_snap, &daily_snap, 12);
        assert!(
            swipe_diff_overview < 500 && swipe_diff_daily > 100_000,
            "{orient}: left-edge swipe on DailyForecastPage must restore Weather overview (diff_overview={swipe_diff_overview}, diff_daily={swipe_diff_daily})"
        );
        let (x, y) = accessible_center(w, "Hourly", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        accessible_center(w, "Hourly forecast, Now", "Text");
        let restored = w.window().take_snapshot().expect("restored hourly overview");
        assert!(count_diff(&hourly_snap, &restored, 10) < 500);
    }
}

#[test]
fn lane_b_volume_hud_muted_render() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_clock_face(w, "minimal");
    Screen::set_clock(w, "09:41");
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    // 1. Muted explicitly at 0%.
    Screen::set_volume_hud(w, 0, true);
    Screen::set_volume_shown(w, true);
    let snap_muted = w.window().take_snapshot().expect("muted hud snap");
    save_png(w, &out_dir.join("lane-b-volume-hud-muted-landscape.png"))
        .expect("save volume hud muted png");

    // The centered rail is completely empty, with a legible muted label beside it.
    let rail = |frame: &SharedPixelBuffer<Rgba8Pixel>| {
        (30..40).flat_map(|y| (460..900).map(move |x| pixel_at(frame, x, y)))
            .filter(|p| p.b > 160 && p.g > 150 && p.r < 130).count()
    };
    assert_eq!(rail(&snap_muted), 0);
    let readout_bright = count_bright_pixels(&snap_muted, 944, 10, 1050, 60, 120);
    assert!(readout_bright > 120, "Muted must be legible beside the track");
    Screen::set_volume_hud(w, 90, false);
    assert!(rail(&w.window().take_snapshot().unwrap()) > 2400, "live volume must fill the rail");

    // 2. level == 0 even with muted=false must also render identical Muted HUD (never "1").
    Screen::set_volume_hud(w, 0, false);
    let snap_zero = w.window().take_snapshot().expect("zero hud snap");
    assert_eq!(
        snap_zero.as_bytes(),
        snap_muted.as_bytes(),
        "VolumeHud at level=0 must render identically to muted=true"
    );
}

#[test]
fn lane_b_conversations_states_both_orientations() {
    use quack::history::History;

    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_page(w, "chat");
    Screen::set_state(w, "home");

    let saves = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let changes = saves.clone();
    Screen::on_save_chat_toggled(w, move |on| changes.borrow_mut().push(on));
    let cleared = std::rc::Rc::new(std::cell::Cell::new(false));
    let event = cleared.clone();
    Screen::on_chat_clear(w, move || event.set(true));
    let tap = |label: &str| {
        w.window().take_snapshot().unwrap();
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let change_saving = || {
        let (x, y) = accessible_center(w, "Save conversations on this device", "Switch");
        lane_b_dispatch_tap(w.window(), x - 200.0, y);
        assert!(saves.borrow().is_empty(), "tapping privacy copy must not change saving");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let mut history = History::in_memory();
    history.push(
        1_000,
        "Quack",
        "What's the weather like this afternoon?",
        "Partly cloudy with a high of 25 degrees and a gentle breeze.",
    );
    history.push(
        1_090,
        "Quack",
        "Should I bring a light jacket?",
        "Yes, it cools down to 16 degrees after sunset.",
    );
    history.push(
        3_600,
        "Quack",
        "Set a pasta timer for ten minutes",
        "Started a 10 minute timer named Pasta.",
    );
    history.start_over();
    history.push(
        3_720,
        "Quack",
        "Why can we see the moon during the day?",
        "The moon reflects sunlight bright enough to stand out against blue sky.",
    );
    let grouped = history.grouped_rows(|t| match t {
        1_000 => "Today · 08:15".into(),
        3_600 => "Today · 12:40".into(),
        _ => "Today · 14:10".into(),
    });

    for (width, height, orient) in [(1280u32, 800u32, "landscape"), (800, 1280, "portrait")] {
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(slint::PhysicalSize::new(width, height));
        }
        Screen::set_page(w, "chat");

        // 1. History OFF state.
        w.set_save_chat(false);
        w.set_chat_open_session_id("".into());
        Screen::set_chat(w, &[]);
        let off_snap = w.window().take_snapshot().expect("chat off snap");
        assert_rgb(&off_snap, 2, 2, [36, 33, 30]);
        save_png(w, &out_dir.join(format!("lane-b-chat-off-{orient}.png")))
            .expect("save chat off png");
        assert!(
            count_bright_pixels(&off_snap, 48, 140, width as usize - 48, height as usize - 160, 80)
                > 1_000,
            "{orient}: chat off state must render empty prompt and enable-history action"
        );

        change_saving();
        assert_eq!(saves.take(), [true]);
        w.set_save_chat(true);
        save_png(w, &out_dir.join(format!("lane-b-chat-empty-{orient}.png"))).unwrap();

        // 2. History ON — Session list view (3 distinct session cards).
        w.set_save_chat(true);
        w.set_chat_open_session_id("".into());
        Screen::set_chat(w, &grouped);
        let list_snap = w.window().take_snapshot().expect("chat sessions snap");
        save_png(
            w,
            &out_dir.join(format!("lane-b-chat-sessions-{orient}.png")),
        )
        .expect("save chat sessions png");
        assert!(
            count_bright_pixels(
                &list_snap,
                48,
                96,
                width as usize - 48,
                height as usize - 160,
                60
            ) > 3_000,
            "{orient}: session list must render distinct session cards"
        );

        change_saving();
        assert!(saves.borrow().is_empty());
        save_png(w, &out_dir.join(format!("lane-b-chat-disable-{orient}.png"))).unwrap();
        tap("Cancel");
        assert!(saves.borrow().is_empty(), "cancel must leave saving enabled");
        tap("Clear conversations");
        save_png(w, &out_dir.join(format!("lane-b-chat-clear-{orient}.png"))).unwrap();
        assert!(!cleared.get());
        tap("Cancel");
        assert!(!cleared.get());
        tap("Clear conversations");
        tap("Clear all");
        assert!(cleared.replace(false));
        assert!(saves.borrow().is_empty(), "clearing history does not disable saving");
        change_saving();
        assert!(saves.borrow().is_empty());
        tap("Stop & delete");
        assert_eq!(saves.take(), [false]);
        assert!(!cleared.get());

        // 3. History ON — Open single session thread (session "0" with 2 exchanges).
        tap("Open conversation What's the weather like this afternoon?");
        assert_eq!(w.get_chat_open_session_id().as_str(), "0");
        let thread_snap = w.window().take_snapshot().expect("chat thread snap");
        save_png(w, &out_dir.join(format!("lane-b-chat-thread-{orient}.png")))
            .expect("save chat thread png");
        assert_ne!(
            list_snap.as_bytes(),
            thread_snap.as_bytes(),
            "{orient}: opening a session card must switch from session list to thread view"
        );

        // 4. Left-edge swipe right returns from open session back to session list (not out of chat).
        let mid_y = height as f32 * 0.5;
        lane_b_dispatch_swipe(w.window(), 16.0, mid_y, 240.0, mid_y, 10);
        assert_eq!(
            w.get_chat_open_session_id().as_str(),
            "",
            "{orient}: left-edge swipe in open session must return to session list"
        );
        assert_eq!(
            w.get_page().as_str(),
            "chat",
            "{orient}: left-edge swipe in open session must remain on Conversations"
        );

        // Without Talk the header is shorter. A pull from the bezel and a tap
        // on Back must each reach their own control at the same x coordinate.
        Screen::on_shell_history(w, |page, direction, _| {
            if page == "chat" && direction == -1 { "quack-settings".into() }
            else { String::new() }
        });
        Screen::set_quack_voice_configured(w, false);
        w.window().take_snapshot().unwrap();
        let (x, _) = accessible_center(w, "Back", "Button");
        lane_b_dispatch_swipe(w.window(), x, 20.0, x, 220.0, 10);
        assert!(w.get_control_open(), "{orient}: a bezel pull must open the tray");
        w.set_control_open(false);
        tap("Back");
        assert_eq!(w.get_page().as_str(), "quack-settings", "{orient}: Back under the bezel");
        Screen::set_quack_voice_configured(w, true);
    }
}

#[test]
fn sound_player_pin_replay_and_categories_in_both_orientations() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let packs = sounds_library_fixture(&repo_root());
    let photos = repo_root().join("crates/spike-ui/fixtures/sounds");
    let art = load_rgba_png(&photos.join("mallard-duck.png"));
    Screen::set_still(w, true);
    Screen::set_state(w, "home");
    Screen::set_page(w, "sounds-library");
    let tap = |name: &str| {
        let (x, y) = accessible_center(w, name, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let no_confirmation = || {
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter()
            .any(|el| el["label"] == "Saved to Pinned" || el["label"] == "Removed from Pinned"));
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("sounds-{orientation}-{name}.png"), size,
        );
        Screen::set_sounds_library_filters(w, "all", "Sort: Recent", "Pinned");
        Screen::set_sounds_library_packs(w, &packs[..2]);
        capture("pinned");
        let (_, y) = accessible_center(w, "Unpin Dump Truck", "Button");
        assert!(y < 200.0, "save indicators should clear the caption");
        Screen::set_sounds_library_packs(w, &[]);
        capture("empty");
        accessible_center(w, "No pinned sounds", "Text");
        tap("See all sounds");
        Screen::set_sounds_library_filters(w, "all", "Sort: Recent", "All packs");
        Screen::set_sounds_library_packs(w, &packs);
        Screen::set_sounds_pinned(w, true);
        Screen::set_sounds_visual_key(w, "mallard-duck");
        Screen::set_sounds_controls_visible(w, false);
        Screen::set_sounds_fullbleed(w, "Mallard Duck", "Утка-кряква · ברווז בר", art.clone(), false, "");
        capture("far");
        no_confirmation();
        Screen::set_sounds_controls_visible(w, true);
        capture("controls");
        accessible_center(w, "Unpin", "Button");
        tap("Unpin");
        no_confirmation();
        Screen::set_sounds_pinned(w, false);
        slint::platform::update_timers_and_animations();
        accessible_center(w, "Removed from Pinned", "Text");
        tap("Pin");
        Screen::set_sounds_pinned(w, true);
        capture("saved");
        accessible_center(w, "Saved to Pinned", "Text");
        Screen::set_sounds_visual_key(w, "mallard-duck-2");
        slint::platform::update_timers_and_animations();
        no_confirmation();
        tap("Replay");
        capture("replay");
        accessible_center(w, "Replaying", "Text");
        Screen::set_sounds_visual_key(w, "alien-underwater");
        Screen::set_sounds_controls_visible(w, false);
        let alien = load_rgba_png(&photos.join("alien-underwater.png"));
        Screen::set_sounds_fullbleed(w, "Tiny Alien Underwater", "", alien, true, "");
        capture("generated");
        let (x, y) = accessible_center(w, "Generated", "Text");
        assert!(x > size.0 as f32 * 0.7 && y < 110.0);
        Screen::clear_sounds_fullbleed(w);
        slint::platform::update_timers_and_animations();
    }
}

#[test]
fn render_sounds_overlay_presence_reveal_and_control_tray_jobs() {
    let out_dir = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out_dir).expect("create capture directory");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        prepared
            .fb_window()
            .expect("software window")
            .set_size(slint::PhysicalSize::new(width, height));
        check_sounds_overlay_and_tray(&prepared.screen, &out_dir, label, width, height);
    }
}

fn check_sounds_overlay_and_tray(
    w: &impl Screen,
    out_dir: &Path,
    label: &str,
    width: u32,
    height: u32,
) {
    w.set_still(true);
    w.set_clock_face("minimal");
    w.set_clock("14:32");
    w.set_night(false, "", false);

    // Build a clean rich-photo gradient test fixture (dark top corners so any stray button is unmistakable).
    let make_photo = |pw: u32, ph: u32| -> Image {
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(pw, ph);
        let out = buf.make_mut_slice();
        for y in 0..ph {
            let fy = y as f32 / ph as f32;
            for x in 0..pw {
                let fx = x as f32 / pw as f32;
                let r = (24.0 + 70.0 * (1.0 - (fx - 0.5).abs() * 1.4).max(0.0) * fy) as u8;
                let g = (38.0 + 55.0 * fy) as u8;
                let b = (42.0 + 35.0 * (1.0 - fy)) as u8;
                out[(y * pw + x) as usize] = Rgba8Pixel { r, g, b, a: 255 };
            }
        }
        Image::from_rgba8(buf)
    };
    let photo = make_photo(1280, 800);
    let multi_sub = format!("{} · Петух", wrap_rtl_isolate("תרנגול"));

    let mut far_presence = quack::ui::QuackAutoPresenceView::default();
    far_presence.near = false;
    let mut near_presence = quack::ui::QuackAutoPresenceView::default();
    near_presence.near = true;

    // At rest only the photo and caption remain. Proximity reveals all controls.
    w.set_control_open(false);
    w.set_quack_auto_presence(&far_presence);
    w.set_sounds_controls_visible(false);
    w.set_sounds_fullbleed("Rooster", &multi_sub, photo.clone(), false, "");
    let far_snap = render_and_save_at_size(
        w,
        out_dir,
        &format!("sounds-overlay-idle-far-{label}.png"),
        (width, height),
    );
    let tr_x0 = (width - 96) as usize;
    let tr_x1 = (width - 12) as usize;
    assert_eq!(count_bright_pixels(&far_snap, tr_x0, 12, tr_x1, 84, 140), 0, "{label}: stray Pin");
    assert_eq!(count_bright_pixels(&far_snap, 16, 12, 220, 110, 140), 0, "{label}: stray Back");
    accessible_center(w, "Replay Rooster", "Button");
    // No bottom-right action buttons when far:
    let br_x0 = (width - 290) as usize;
    let br_y0 = (height - 120) as usize;
    assert_eq!(
        count_bright_pixels(
            &far_snap,
            br_x0,
            br_y0,
            (width - 24) as usize,
            (height - 24) as usize,
            150
        ),
        0,
        "{label}: bottom-right controls must be hidden when idle/far"
    );
    // Multilingual title & subtitle bright and legible at bottom-left:
    assert!(
        count_bright_pixels(
            &far_snap,
            40,
            (height - 220) as usize,
            480,
            (height - 30) as usize,
            180
        ) > 1000,
        "{label}: multilingual EN/HE/RU title must be bright and legible"
    );

    // 2. Sounds Overlay — NEAR (`presence-near == true`, controls revealed cleanly!)
    w.set_quack_auto_presence(&near_presence);
    let near_snap = render_and_save_at_size(
        w,
        out_dir,
        &format!("sounds-overlay-near-{label}.png"),
        (width, height),
    );
    let (replay_x, replay_y) = accessible_center(w, "Replay", "Button");
    let (take_x, take_y) = accessible_center(w, "Different", "Button");
    let (pin_x, pin_y) = accessible_center(w, "Pin", "Button");
    let (back_x, back_y) = accessible_center(w, "Back", "Button");
    assert!(replay_x < take_x && take_x < pin_x && pin_y > height as f32 - 120.0);
    assert!((take_y - replay_y).abs() < 2.0 && (pin_y - replay_y).abs() < 2.0);
    assert_rgb(&near_snap, replay_x as usize, replay_y as usize - 32, [255, 218, 135]);
    assert!(
        count_bright_pixels(
            &near_snap,
            br_x0,
            br_y0,
            (width - 24) as usize,
            (height - 24) as usize,
            140
        ) > 600,
        "{label}: presence-near must reveal lower-right action controls"
    );
    // Top-left Back button IS revealed on presence-near:
    assert!(
        count_bright_pixels(&near_snap, 16, 12, 220, 110, 140) > 100,
        "{label}: presence-near must reveal top-left Back affordance"
    );

    let (events, actions) = std::sync::mpsc::channel();
    let replay = events.clone();
    let take = events.clone();
    let pin = events.clone();
    w.on_sounds_again(move || replay.send("replay").unwrap());
    w.on_sounds_different(move || take.send("different").unwrap());
    w.on_sounds_active_pin_toggled(move || pin.send("pin").unwrap());
    w.on_sounds_back(move || events.send("back").unwrap());
    for (x, y) in [(replay_x, replay_y), (take_x, take_y), (pin_x, pin_y), (back_x, back_y)] {
        lane_b_dispatch_tap(w.window(), x, y);
    }
    assert_eq!(actions.try_iter().collect::<Vec<_>>(), ["replay", "different", "pin", "back"]);

    // 3. Control Tray with Ready background task card (Play + Dismiss buttons)
    w.clear_sounds_fullbleed();
    w.set_quack_auto_presence(&far_presence);
    w.set_page("home");
    w.set_jobs(&[
        JobCardView {
            id: "job-rooster".into(),
            kind: "sounds.create".into(),
            label: "Creating \"Rooster\"".into(),
            status: "ready".into(),
            stage: "Ready".into(),
            progress: 1.0,
            action_label: "Play".into(),
            error: String::new(),
        },
        JobCardView {
            id: "job-whale".into(),
            kind: "sounds.create".into(),
            label: "Creating \"Whale\"".into(),
            status: "running".into(),
            stage: "Generating sound…".into(),
            progress: 0.62,
            action_label: String::new(),
            error: String::new(),
        },
    ]);
    w.set_control_open(true);
    let tray_snap = render_and_save_at_size(
        w,
        out_dir,
        &format!("control-tray-with-jobs-{label}.png"),
        (width, height),
    );
    // Tray must render bright content in the lower tray job card region:
    assert!(
        count_bright_pixels(&tray_snap, 40, 420, (width - 40) as usize, 620, 120) > 800,
        "{label}: Control Tray must render background job card with Play & Dismiss controls"
    );

    // 4. Apps Grid with active job must NOT show floating corner arc!
    w.set_control_open(false);
    w.set_page("apps");
    let apps_snap = render_and_save_at_size(
        w,
        out_dir,
        &format!("apps-grid-no-job-arc-{label}.png"),
        (width, height),
    );
    w.set_jobs(&[]);
    let no_jobs = w.window().take_snapshot().unwrap();
    assert!(apps_snap.as_bytes() == no_jobs.as_bytes(), "{label}: jobs changed the launcher");

}

#[test]
fn lane_3_home_presence_manual_expand_and_tray_pull_race() {
    use quack::settings::FirstStart;
    use quack::ui::backlight::WakeSource;
    use quack::ui::screen::{ScreenOptions, Ui, UiOptions};
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    let state_dir = std::env::temp_dir().join(format!(
        "quack-lane3-presence-race-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&state_dir);

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let fb_win = prepared.fb_window();
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(state_dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, core_tx).expect("Ui::new");
    let w = &ui.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_clock_face(w, "minimal");
    Screen::set_clock(w, "09:41");
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    let far = quack::ui::QuackAutoPresenceView {
        near: false,
        auto_wake: true,
        ..Default::default()
    };
    let near = quack::ui::QuackAutoPresenceView {
        near: true,
        auto_wake: true,
        ..Default::default()
    };

    for (width, height, label) in [(1280u32, 800u32, "landscape"), (800, 1280, "portrait")] {
        if let Some(ref fb) = fb_win {
            fb.set_size(slint::PhysicalSize::new(width, height));
        }
        w.set_control_open(false);
        w.set_quack_auto_presence(&far);
        slint::platform::update_timers_and_animations();
        w.invoke_hide_clock_controls();
        w.set_clock_controls_hide_cooldown(0);
        slint::platform::update_timers_and_animations();
        let _ = w.window().take_snapshot();
        assert!(!w.get_clock_controls_shown(), "{label}: starts idle");

        let cx = width as f32 * 0.5;

        // 1. Presence approach on clean idle Home reveals controls cleanly.
        w.set_quack_auto_presence(&near);
        slint::platform::update_timers_and_animations();
        assert!(
            w.get_clock_controls_shown(),
            "{label}: initial presence approach on idle Home must reveal controls"
        );

        // The expand key now owns manual hide and the existing presence suppression.
        let _ = w.window().take_snapshot();
        expand_home_clock(w);
        assert!(!w.get_clock_controls_shown(), "{label}: expand must hide the dock");
        assert!(!w.get_control_open());
        assert_eq!(
            w.get_clock_controls_hide_cooldown(),
            8,
            "{label}: manual hide must arm 8s cooldown"
        );
        assert!(
            w.get_clock_controls_suppressed_near(),
            "{label}: manual hide while near must latch presence suppression"
        );

        // 3. Race A: VCNL4200 IR flutter (true -> false -> true), direct presence reveal, AND
        //    WakeSource::Presence wave must NOT snap notifications back open!
        w.set_quack_auto_presence(&far);
        slint::platform::update_timers_and_animations();
        assert!(
            w.get_clock_controls_suppressed_near(),
            "{label}: brief IR drop during cooldown must not clear suppression early"
        );
        w.set_quack_auto_presence(&near);
        slint::platform::update_timers_and_animations();
        w.invoke_reveal_clock_controls_from_presence();
        ui.wake(WakeSource::Presence);
        slint::platform::update_timers_and_animations();
        assert!(
            !w.get_clock_controls_shown(),
            "{label}: IR flutter + WakeSource::Presence after manual hide must NOT re-popup controls"
        );

        // 4. Staying near past cooldown expiry keeps presence suppressed until user leaves.
        w.set_clock_controls_hide_cooldown(1);
        slint::platform::update_timers_and_animations();
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_millis(1150) {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            w.get_clock_controls_hide_cooldown(),
            0,
            "{label}: 1s Slint timer must tick cooldown down to 0"
        );
        assert!(
            w.get_clock_controls_suppressed_near(),
            "{label}: staying near past cooldown must keep suppression latched"
        );
        w.invoke_reveal_clock_controls_from_presence();
        ui.wake(WakeSource::Presence);
        assert!(
            !w.get_clock_controls_shown(),
            "{label}: Wave wake while still near after hide must NOT re-popup controls"
        );

        // 5. Walking away (near = false) after cooldown clears suppression -> returning auto-reveals!
        w.set_quack_auto_presence(&far);
        slint::platform::update_timers_and_animations();
        assert!(
            !w.get_clock_controls_suppressed_near(),
            "{label}: walking away after cooldown must clear suppression"
        );
        w.set_quack_auto_presence(&near);
        slint::platform::update_timers_and_animations();
        assert!(
            w.get_clock_controls_shown(),
            "{label}: returning after walking away + cooldown must auto-reveal controls again"
        );

        // 6. Walking away DURING cooldown clears suppression once the 1s timer expires.
        let _ = w.window().take_snapshot();
        expand_home_clock(w);
        assert!(!w.get_clock_controls_shown());
        w.set_quack_auto_presence(&far);
        slint::platform::update_timers_and_animations();
        assert!(w.get_clock_controls_suppressed_near());
        w.set_clock_controls_hide_cooldown(1);
        slint::platform::update_timers_and_animations();
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_millis(1150) {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(w.get_clock_controls_hide_cooldown(), 0);
        assert!(
            !w.get_clock_controls_suppressed_near(),
            "{label}: cooldown expiry while already far must clear suppression"
        );

        // 7. Race B: Starting Control Tray pull-down on idle Home (with cooldown == 0 & unsuppressed!)
        //    while IR fires on pointer-down AND mid-drag must keep controls hidden & open tray cleanly.
        let button = PointerEventButton::Left;
        let start = LogicalPosition::new(cx, 260.0);
        w.window().dispatch_event(WindowEvent::PointerMoved { position: start });
        w.window().dispatch_event(WindowEvent::PointerPressed { position: start, button });
        assert!(w.get_home_body_dragging(), "{label}: home-body-dragging armed on press");
        // Pulse presence before control-dragging threshold (0..12px) AND mid-drag (> 12px).
        w.set_quack_auto_presence(&near);
        slint::platform::update_timers_and_animations();
        w.invoke_reveal_clock_controls_from_presence();
        ui.wake(WakeSource::Presence);
        assert!(
            !w.get_clock_controls_shown(),
            "{label}: presence pulse on pointer-down must not reveal controls mid-drag"
        );
        for step in 1..=8 {
            let y = 260.0 + 25.0 * step as f32;
            w.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(cx, y),
            });
            if step == 4 {
                w.set_quack_auto_presence(&far);
                slint::platform::update_timers_and_animations();
                w.set_quack_auto_presence(&near);
                slint::platform::update_timers_and_animations();
                w.invoke_reveal_clock_controls_from_presence();
                ui.wake(WakeSource::Presence);
                assert!(
                    !w.get_clock_controls_shown(),
                    "{label}: presence pulse mid Control Tray drag must keep controls hidden"
                );
            }
        }
        w.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(cx, 460.0),
            button,
        });
        slint::platform::update_timers_and_animations();
        assert!(!w.get_home_body_dragging(), "{label}: home-body-dragging cleared on release");
        assert!(w.get_control_open(), "{label}: Control Tray must open cleanly");
        assert!(
            !w.get_clock_controls_shown(),
            "{label}: clock controls must stay hidden behind open Control Tray"
        );

        // 8. Close tray, hide with cooldown active, and verify deliberate tap DOES reveal immediately.
        w.set_control_open(false);
        w.invoke_hide_clock_controls();
        slint::platform::update_timers_and_animations();
        assert!(w.get_clock_controls_hide_cooldown() > 0);
        let _ = w.window().take_snapshot();
        lane_b_dispatch_tap(w.window(), cx, 260.0);
        assert!(
            w.get_clock_controls_shown(),
            "{label}: deliberate tap must immediately clear cooldown and reveal controls"
        );
        assert_eq!(w.get_clock_controls_hide_cooldown(), 0);
        assert!(!w.get_clock_controls_suppressed_near());
    }

    drop(ui);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn lane_3_home_back_and_forward_swipes_never_leave_home() {
    use quack::settings::FirstStart;
    use quack::ui::screen::{ScreenOptions, Ui, UiOptions};

    let state_dir = std::env::temp_dir().join(format!(
        "quack-lane3-home-back-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&state_dir);

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let fb_win = prepared.fb_window();
    let (core_tx, _core_rx) = std::sync::mpsc::channel();
    let opts = UiOptions {
        locales: locale::repo_locales(),
        language: "en".into(),
        sample_weather: false,
        demo: None,
        screen: ScreenOptions {
            animations: false,
            ..Default::default()
        },
        state_dir: Some(state_dir.clone()),
        ha_linked: false,
        ha_host: None,
        setup_at_start: false,
        first_start: FirstStart {
            language: false,
            home_assistant: false,
        },
        link: None,
        quack_managed_character: true,
    };
    let ui = Ui::new(prepared.screen, None, opts, core_tx).expect("Ui::new");
    let w = &ui.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_clock_face(w, "minimal");
    Screen::set_clock(w, "09:41");
    Screen::set_state(w, "home");

    let goto = |page: &str| {
        Screen::set_page(w, page);
        slint::platform::update_timers_and_animations();
    };

    for (width, height, label) in [(1280u32, 800u32, "landscape"), (800, 1280, "portrait")] {
        if let Some(ref fb) = fb_win {
            fb.set_size(slint::PhysicalSize::new(width, height));
        }
        let mid_y = height as f32 * 0.5;

        // Reproduce Bug #5: navigate home -> apps -> quack-settings -> home (flushing each page).
        goto("home");
        goto("apps");
        goto("quack-settings");
        goto("home");
        let _ = w.window().take_snapshot();
        assert_eq!(w.get_page().as_str(), "home", "{label}: starts on home");

        // Left-edge Back swipe (x: 20 -> 260) on Home must stay on "home".
        lane_b_dispatch_swipe(w.window(), 20.0, mid_y, 260.0, mid_y, 10);
        assert_eq!(
            w.get_page().as_str(),
            "home",
            "{label}: left-edge Back swipe on Home must stay on home"
        );

        // Right-edge Forward swipe on Home must stay on "home".
        lane_b_dispatch_swipe(
            w.window(),
            width as f32 - 20.0,
            mid_y,
            width as f32 - 260.0,
            mid_y,
            10,
        );
        assert_eq!(
            w.get_page().as_str(),
            "home",
            "{label}: right-edge Forward swipe on Home must stay on home"
        );

        // Horizontal swipes on Home body (both directions) must stay on "home".
        lane_b_dispatch_swipe(w.window(), 200.0, mid_y, 500.0, mid_y, 10);
        assert_eq!(
            w.get_page().as_str(),
            "home",
            "{label}: rightward body swipe on Home must stay on home"
        );
        lane_b_dispatch_swipe(w.window(), 500.0, mid_y, 200.0, mid_y, 10);
        assert_eq!(
            w.get_page().as_str(),
            "home",
            "{label}: leftward body swipe on Home must stay on home"
        );

        // App-to-app Back/Forward STILL works cleanly (home -> apps -> quack-settings -> back -> forward).
        goto("apps");
        goto("quack-settings");
        let _ = w.window().take_snapshot();
        lane_b_dispatch_swipe(w.window(), 20.0, mid_y, 260.0, mid_y, 10);
        assert_eq!(
            w.get_page().as_str(),
            "apps",
            "{label}: Back from quack-settings must return to apps"
        );
        lane_b_dispatch_swipe(
            w.window(),
            width as f32 - 20.0,
            mid_y,
            width as f32 - 260.0,
            mid_y,
            10,
        );
        assert_eq!(
            w.get_page().as_str(),
            "quack-settings",
            "{label}: Forward from apps must return to quack-settings"
        );
        // Back twice returns to home, and further Back/Forward stays on home.
        lane_b_dispatch_swipe(w.window(), 20.0, mid_y, 260.0, mid_y, 10);
        assert_eq!(w.get_page().as_str(), "apps");
        lane_b_dispatch_swipe(w.window(), 20.0, mid_y, 260.0, mid_y, 10);
        assert_eq!(w.get_page().as_str(), "home");
        lane_b_dispatch_swipe(w.window(), 20.0, mid_y, 260.0, mid_y, 10);
        assert_eq!(w.get_page().as_str(), "home");
        lane_b_dispatch_swipe(
            w.window(),
            width as f32 - 20.0,
            mid_y,
            width as f32 - 260.0,
            mid_y,
            10,
        );
        assert_eq!(w.get_page().as_str(), "home");
    }

    drop(ui);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn voice_unconfigured_home_and_settings_render_clearly() {
    let out_dir = PathBuf::from(
        std::env::var("QUACK_VOICE_SETUP_OUT")
            .or_else(|_| std::env::var("QUACK_UI_QA_DIR"))
            .unwrap_or_else(|_| "/tmp/quack-voice-setup-proof".into()),
    );
    let _ = std::fs::create_dir_all(&out_dir);

    let prepared =
        quack::ui::renderer::prepare_fb(quack::ui::renderer::Kind::Headless, Path::new(""), 0)
            .unwrap();
    let w = prepared.screen;
    let companion_opens = std::rc::Rc::new(std::cell::Cell::new(0usize));
    {
        let opens = std::rc::Rc::clone(&companion_opens);
        w.on_quack_companion_open_requested(move || {
            opens.set(opens.get() + 1);
        });
    }

    w.set_still(true);
    w.set_state("home".into());
    w.set_clock("06:50".into());
    w.set_clock_hours("06".into());
    w.set_clock_minutes("50".into());
    w.set_clock_face("minimal".into());
    w.set_cards(slint::ModelRc::default());
    w.set_page("home".into());

    for (label, size) in [("landscape", (1280u32, 800u32)), ("portrait", (800u32, 1280u32))] {
        w.window().set_size(slint::PhysicalSize::new(size.0, size.1));
        w.set_quack_voice_configured(false);
        w.set_page("home".into());
        w.invoke_reveal_clock_controls();
        let img = render_and_save_at_size(&w, &out_dir, &format!("home-unconfigured-{label}.png"), size);

        assert_bento_dock(&img);

        // Tapping the unconfigured voice tile opens Phone Companion.
        let before = companion_opens.get();
        let tap_x = (size.0 / 2) as f32;
        let tap_y = (size.1 - 100) as f32;
        let pos = slint::LogicalPosition::new(tap_x, tap_y);
        w.window()
            .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                position: pos,
                button: slint::platform::PointerEventButton::Left,
            });
        w.window()
            .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position: pos,
                button: slint::platform::PointerEventButton::Left,
            });
        assert_eq!(
            companion_opens.get(),
            before + 1,
            "{label}: tapping Home Voice setup pill must request Phone Companion"
        );

        // Settings page also shows clear unconfigured Voice hint without clipping.
        w.set_page("quack-settings".into());
        let _settings_img = render_and_save_at_size(
            &w,
            &out_dir,
            &format!("settings-unconfigured-{label}.png"),
            size,
        );
        accessible_center(&w, "Set up Voice in Phone Companion", "Text");
        let (x, y) = accessible_center(&w, "Set up Voice on phone", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(companion_opens.get(), before + 2);

        w.set_state("error".into());
        render_and_save_at_size(&w, &out_dir, &format!("voice-setup-{label}.png"), size);
        let (x, y) = accessible_center(&w, "Pair a phone", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(companion_opens.get(), before + 3);
        w.set_state("home".into());

        // Once configured, the Home setup pill disappears cleanly.
        w.set_quack_voice_configured(true);
        w.set_page("home".into());
        w.invoke_reveal_clock_controls();
        let img_ok = render_and_save_at_size(&w, &out_dir, &format!("home-configured-{label}.png"), size);
        assert_bento_dock(&img_ok);
        assert_ne!(img_ok.as_bytes(), img.as_bytes(), "voice setup label must update");
        lane_b_dispatch_tap(w.window(), tap_x, tap_y);
        assert_eq!(companion_opens.get(), before + 3, "configured voice must not open setup");
    }
}

#[test]
fn render_setup_qr_portrait_800x1280() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    }
    let w = &prepared.screen;
    w.set_still(true);
    w.clear_sounds_fullbleed();
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_state(w, "home");

    let side = 33u32;
    let mut qr_buf = SharedPixelBuffer::<Rgba8Pixel>::new(side, side);
    for (i, px) in qr_buf.make_mut_slice().iter_mut().enumerate() {
        let x = i as u32 % side;
        let y = i as u32 / side;
        let dark = ((x ^ y) % 2 == 0) || (x < 7 && y < 7) || (x >= side - 7 && y < 7) || (x < 7 && y >= side - 7);
        *px = if dark {
            Rgba8Pixel { r: 0, g: 0, b: 0, a: 255 }
        } else {
            Rgba8Pixel { r: 255, g: 255, b: 255, a: 255 }
        };
    }
    w.set_setup("Wi-Fi · KitchenNet", "Home Assistant · http://ha.example:8123");
    w.set_setup_link(Some(Image::from_rgba8(qr_buf)), "", false);
    Screen::set_page(w, "setup");

    let img = render_and_save_at_size(w, &out_dir, "29-setup-qr-portrait.png", (800, 1280));
    // The 340px plate begins at y=122. Keep all four margins white and
    // verify that the modules in the center are still black and white.
    for (x, y) in [(400, 128), (236, 292), (564, 292), (400, 456)] {
        assert_rgb(&img, x, y, [255, 255, 255]);
    }
    assert_rgb(&img, 400, 140, [0, 0, 0]);
    assert_rgb(&img, 400, 150, [255, 255, 255]);
    // Instructions, network, and Later all fit without sharing a text baseline.
    assert!(count_bright_pixels(&img, 40, 575, 760, 1120, 110) > 800);
    assert!(count_bright_pixels(&img, 32, 1154, 500, 1248, 110) > 150);
    assert!(count_bright_pixels(&img, 544, 1154, 768, 1248, 110) > 150);
}

#[test]
fn render_youtube_touch_timers_and_screensaver_backdrop() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    if let Some(fb_win) = prepared.fb_window() {
        fb_win.set_size(slint::PhysicalSize::new(1280, 800));
    }
    let w = &prepared.screen;
    w.set_still(false);
    w.clear_sounds_fullbleed();
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);

    // 1. Single center tap toggles YouTube HUD immediately; double-tap +10s pill auto-clears.
    let seek_deltas = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i32>::new()));
    {
        let log = std::rc::Rc::clone(&seek_deltas);
        w.on_youtube_seek(move |d| log.borrow_mut().push(d));
    }
    let mut yt_buf = SharedPixelBuffer::<Rgba8Pixel>::new(64, 36);
    for px in yt_buf.make_mut_slice().iter_mut() {
        *px = Rgba8Pixel { r: 24, g: 56, b: 92, a: 255 };
    }
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    w.invoke_reveal_clock_controls();
    assert!(w.get_clock_controls_shown());
    Screen::set_page(w, "youtube");
    Screen::set_youtube_playback(
        w,
        true,
        Image::from_rgba8(yt_buf),
        "Timer Regression Test Video",
        "Quack Channel",
        "00:20",
        "03:00",
        0.11,
        false,
    );
    Screen::set_youtube_playback_ext(w, 20, 180, Some(true), 0);
    // Let the U5 subscreen slide-in settle (`subscreen-x == 0`) before tapping the center HUD zone.
    for _ in 0..25 {
        slint::platform::update_timers_and_animations();
        if w.get_qa_subscreen_x().abs() <= 0.5 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        w.get_qa_subscreen_x().abs() <= 0.5,
        "YouTube subscreen did not settle before touch test: x={}",
        w.get_qa_subscreen_x()
    );
    let initial_hud = w.get_qa_youtube_hud_shown();

    let tap = |pos: slint::LogicalPosition| {
        w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position: pos,
            button: slint::platform::PointerEventButton::Left,
        });
        std::thread::sleep(Duration::from_millis(25));
        slint::platform::update_timers_and_animations();
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: pos,
            button: slint::platform::PointerEventButton::Left,
        });
        slint::platform::update_timers_and_animations();
    };

    // Single center tap toggles HUD immediately without waiting for tap-window-timer.
    let center = slint::LogicalPosition::new(640.0, 380.0);
    tap(center);
    assert_eq!(
        w.get_qa_youtube_hud_shown(),
        !initial_hud,
        "center tap on playing video must toggle HUD immediately"
    );
    tap(center);
    assert_eq!(w.get_qa_youtube_hud_shown(), initial_hud);

    // Double-tap right zone triggers +10s seek, flashes seek chip, and seek-flash-timer clears it.
    let right = slint::LogicalPosition::new(1040.0, 380.0);
    for cycle in 1..=2 {
        tap(right);
        std::thread::sleep(Duration::from_millis(50));
        slint::platform::update_timers_and_animations();
        tap(right);
        assert_eq!(*seek_deltas.borrow(), vec![10; cycle]);
        assert_eq!(w.get_qa_youtube_seek_flash(), 10);
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(55));
            slint::platform::update_timers_and_animations();
            if w.get_qa_youtube_seek_flash() == 0 {
                break;
            }
        }
        assert_eq!(w.get_qa_youtube_seek_flash(), 0, "cycle {cycle} did not expire");
    }

    let fb = prepared.fb_window().expect("headless window");
    w.set_still(true);
    fb.set_size(slint::PhysicalSize::new(800, 1280));
    slint::platform::update_timers_and_animations();
    w.window().take_snapshot().expect("portrait controls");
    assert!(w.get_qa_youtube_hud_shown());
    let absolute_seek = std::rc::Rc::new(std::cell::Cell::new(None));
    let observed = absolute_seek.clone();
    w.on_youtube_seek_to(move |secs| observed.set(Some(secs)));
    // Deliberately withhold the player's acknowledgement after releasing at the midpoint.
    lane_b_dispatch_swipe(w.window(), 120.0, 1048.0, 400.0, 1048.0, 8);
    assert_eq!(absolute_seek.get(), Some(90));
    assert_eq!(w.get_qa_youtube_display_position().as_str(), "01:30");
    tap(slint::LogicalPosition::new(496.0, 1138.0));
    assert_eq!(*seek_deltas.borrow(), vec![10, 10, 10]);
    assert_eq!(w.get_qa_youtube_display_position().as_str(), "00:20",
        "a relative seek supersedes the pending absolute seek");

    Screen::set_youtube_receiver_active(w, true);
    Screen::set_cards(w, &[CardView {
        kind: "youtube", title: "YouTube on TV".into(), text: "QA".into(),
        left: String::new(), remaining: 0.0, paused: false,
    }]);
    Screen::set_calendar_glance(w, true, "Appointment", "Tomorrow");
    Screen::set_jobs(w, &[JobCardView {
        id: "media-test".into(), kind: "sounds.create".into(), label: "Creating".into(),
        status: "running".into(), stage: "Generating".into(), progress: 0.5,
        action_label: String::new(), error: String::new(),
    }]);
    // The framebuffer platform uses wall time. Pump each one-second tick during playback.
    for _ in 0..16 {
        std::thread::sleep(Duration::from_millis(1001));
        slint::platform::update_timers_and_animations();
    }
    assert!(w.get_clock_controls_shown(), "playback consumed the hidden Clock countdown");
    w.invoke_hide_clock_controls();
    Screen::set_page(w, "home");
    slint::platform::update_timers_and_animations();
    w.window().take_snapshot().expect("Clock return card");
    assert!(w.get_clock_controls_shown(), "Clock must reveal the return card immediately");
    let (mx, my) = accessible_center(w, "Open media player", "Button");
    tap(slint::LogicalPosition::new(mx, my));
    assert_eq!(Screen::get_page(w), "youtube", "YouTube status must reopen playback");

    Screen::set_youtube_receiver_active(w, false);
    Screen::set_jobs(w, &[]);
    Screen::set_calendar_glance(w, false, "", "");
    fb.set_size(slint::PhysicalSize::new(1280, 800));
    slint::platform::update_timers_and_animations();
    w.window().take_snapshot().expect("landscape size restored");
    w.set_still(false);
    w.invoke_hide_clock_controls();

    // 2. Screensaver transition backdrop hits full #000000 opacity before photo/clock fade in
    //    so bright Home Clock digits never bleed through.
    w.set_youtube_playback(false, Image::default(), "", "", "00:00", "00:00", 0.0, false);
    w.set_state("home".into());
    w.set_clock("88:88".into());
    w.set_clock_hours("88".into());
    w.set_clock_minutes("88".into());
    w.set_clock_face("minimal".into());
    w.set_cards(slint::ModelRc::default());
    w.set_page("home".into());
    slint::platform::update_timers_and_animations();
    let home_img = w.window().take_snapshot().expect("home snapshot");
    assert!(
        count_bright_pixels(&home_img, 320, 220, 960, 560, 120) > 1_000,
        "sanity check: Home Clock digits must be bright before screensaver opens"
    );

    // Activate screensaver with a loaded dark slide (disables centered "No photos" fallback
    // text) and verify bright Home Clock digits never bleed through during open animation.
    let mut dark_slide = SharedPixelBuffer::<Rgba8Pixel>::new(64, 36);
    for px in dark_slide.make_mut_slice().iter_mut() {
        *px = Rgba8Pixel { r: 8, g: 10, b: 14, a: 255 };
    }
    let slot = quack::ui::ScreensaverSlideSlotView {
        image: Image::from_rgba8(dark_slide),
        image_secondary: Image::default(),
        diptych: false,
        caption: String::new(),
        album_label: String::new(),
        memory_badge: String::new(),
        start_scale: 1.0,
        end_scale: 1.0,
        start_x: 0.0,
        end_x: 0.0,
        start_y: 0.0,
        end_y: 0.0,
        ..Default::default()
    };
    Screen::set_screensaver_slot(w, 0, &slot);
    Screen::set_screensaver_slot(w, 1, &slot);
    Screen::set_screensaver_transition_ms(w, 240);
    Screen::set_screensaver_active_slot(w, 0);
    Screen::set_screensaver_active(w, true);
    for delay_ms in [55u64, 55u64, 60u64] {
        std::thread::sleep(Duration::from_millis(delay_ms));
        slint::platform::update_timers_and_animations();
        let mid_img = w.window().take_snapshot().expect("mid-transition screensaver snapshot");
        let clock_bleed = count_bright_pixels(&mid_img, 360, 260, 920, 520, 80);
        assert_eq!(
            clock_bleed, 0,
            "Screensaver backdrop must block bright Home Clock digits across fade-in (bleed={clock_bleed})"
        );
    }
    // Identical photos expose any dip in composite opacity, in either direction.
    for active_slot in [1, 0] {
        Screen::set_screensaver_active_slot(w, active_slot);
        slint::platform::update_timers_and_animations();
        w.window().take_snapshot().expect("start slot transition");
        std::thread::sleep(Duration::from_millis(120));
        slint::platform::update_timers_and_animations();
        let midpoint = w.window().take_snapshot().expect("slot midpoint");
        assert!(pixel_at(&midpoint, 640, 100).b >= 13, "photo dimmed at crossfade midpoint");
        std::thread::sleep(Duration::from_millis(140));
        slint::platform::update_timers_and_animations();
    }

    // A real Apps tile behind the overlay accepts taps independently of shell gestures.
    Screen::set_page(w, "apps");
    Screen::set_ha_configured(w, false);
    Screen::set_cameras_available(w, false);
    w.window().take_snapshot().expect("launcher beneath screensaver");
    Screen::set_screensaver_active(w, false);
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(35));
    slint::platform::update_timers_and_animations();
    assert!(!w.get_qa_transitions_settled(), "exit fade must be in progress");
    let youtube_tile = slint::LogicalPosition::new(480.0, 248.0);
    tap(youtube_tile);
    assert_eq!(Screen::get_page(w), "apps", "exit tap passed through to YouTube tile");
    std::thread::sleep(Duration::from_millis(240));
    slint::platform::update_timers_and_animations();
    tap(youtube_tile);
    assert_eq!(Screen::get_page(w), "youtube", "tile must accept the same tap after the fade");
    w.set_still(true);
}

#[test]
fn screensaver_clock_never_double_renders_with_home_clock_during_fade() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    w.set_still(false);
    w.clear_sounds_fullbleed();
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_youtube_playback(w, false, Image::default(), "", "", "00:00", "00:00", 0.0, false);
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    w.set_clock("88:88".into());
    w.set_clock_hours("88".into());
    w.set_clock_minutes("88".into());
    w.set_clock_face("minimal".into());
    w.set_cards(slint::ModelRc::default());
    w.invoke_hide_clock_controls();
    Screen::set_screensaver_settings(
        w, true, "Enabled", true, true, "memories", 18, 60, "shuffle", false, 18_000,
    );

    let mut dark_slide = SharedPixelBuffer::<Rgba8Pixel>::new(64, 36);
    for px in dark_slide.make_mut_slice().iter_mut() {
        *px = Rgba8Pixel { r: 8, g: 10, b: 14, a: 255 };
    }
    let slot = quack::ui::ScreensaverSlideSlotView {
        image: Image::from_rgba8(dark_slide),
        image_secondary: Image::default(),
        diptych: false,
        caption: String::new(),
        album_label: String::new(),
        memory_badge: String::new(),
        start_scale: 1.0,
        end_scale: 1.0,
        start_x: 0.0,
        end_x: 0.0,
        start_y: 0.0,
        end_y: 0.0,
        ..Default::default()
    };
    Screen::set_screensaver_slot(w, 0, &slot);
    Screen::set_screensaver_slot(w, 1, &slot);
    Screen::set_screensaver_transition_ms(w, 240);
    Screen::set_screensaver_active_slot(w, 0);

    for (label, (width, height), home_rect, ss_rect) in [
        (
            "landscape",
            (1280u32, 800u32),
            (360usize, 260usize, 920usize, 520usize),
            (40usize, 645usize, 254usize, 705usize),
        ),
        (
            "portrait",
            (800u32, 1280u32),
            (180usize, 300usize, 620usize, 980usize),
            (40usize, 1120usize, 244usize, 1164usize),
        ),
    ] {
        w.set_still(false);
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(slint::PhysicalSize::new(width, height));
        }
        Screen::set_screensaver_active(w, false);
        for _ in 0..40 {
            slint::platform::update_timers_and_animations();
            if w.get_qa_transitions_settled() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            w.get_qa_transitions_settled(),
            "{label}: orientation and home state must settle before screensaver fade-in"
        );

        let clock_pixels = |img: &SharedPixelBuffer<Rgba8Pixel>| {
            (
                count_bright_pixels(img, home_rect.0, home_rect.1, home_rect.2, home_rect.3, 140),
                count_bright_pixels(img, ss_rect.0, ss_rect.1, ss_rect.2, ss_rect.3, 140),
            )
        };
        let (init_home, init_ss) = clock_pixels(&w.window().take_snapshot().expect("initial home"));
        assert!(init_home > 1_000 && init_ss == 0, "{label}: home={init_home}, ss={init_ss}");

        // Refresh Slint's animation clock after take_snapshot() so fade-in starts at t=0.
        slint::platform::update_timers_and_animations();
        Screen::set_screensaver_active(w, true);
        let mut saw_mid_fade_in = false;
        for step in 0..45 {
            std::thread::sleep(Duration::from_millis(15));
            slint::platform::update_timers_and_animations();
            let settled = w.get_qa_transitions_settled();
            if !settled {
                saw_mid_fade_in = true;
            }
            let img = w.window().take_snapshot().expect("fade-in screensaver frame");
            let (home_px, ss_px) = clock_pixels(&img);
            assert!(
                !(home_px > 0 && ss_px > 0),
                "{label}: double clock during fade-in step {step}: home={home_px}, ss={ss_px}"
            );
            if settled && step >= 4 {
                break;
            }
        }
        assert!(
            saw_mid_fade_in,
            "{label}: fade-in must observe at least one mid-transition frame (!qa_transitions_settled)"
        );
        assert!(
            w.get_qa_transitions_settled(),
            "{label}: screensaver fade-in must settle within window"
        );
        let (active_home, active_ss) = clock_pixels(&w.window().take_snapshot().expect("settled screensaver"));
        assert!(
            active_home == 0 && active_ss > 200,
            "{label}: settled screensaver must show only bottom-left clock (home={active_home}, ss={active_ss})"
        );

        // Refresh Slint's animation clock after take_snapshot() so fade-out starts at t=0
        // rather than absorbing the screenshot duration into the 220ms fade window.
        slint::platform::update_timers_and_animations();
        Screen::set_screensaver_active(w, false);
        let mut saw_mid_fade_out = false;
        for step in 0..45 {
            std::thread::sleep(Duration::from_millis(15));
            slint::platform::update_timers_and_animations();
            let settled = w.get_qa_transitions_settled();
            if !settled {
                saw_mid_fade_out = true;
            }
            let img = w.window().take_snapshot().expect("fade-out screensaver frame");
            let (home_px, ss_px) = clock_pixels(&img);
            assert!(
                !(home_px > 0 && ss_px > 0),
                "{label}: double clock during fade-out step {step}: home={home_px}, ss={ss_px}"
            );
            if settled && step >= 4 {
                break;
            }
        }
        assert!(
            saw_mid_fade_out,
            "{label}: fade-out must observe at least one mid-transition frame (!qa_transitions_settled)"
        );
        assert!(
            w.get_qa_transitions_settled(),
            "{label}: screensaver fade-out must settle within window"
        );
        let (closed_home, closed_ss) = clock_pixels(&w.window().take_snapshot().expect("settled closed home"));
        assert!(
            closed_home > 1_000 && closed_ss == 0,
            "{label}: settled closed home must restore Home Clock only (home={closed_home}, ss={closed_ss})"
        );
    }
    w.set_still(true);
}

#[test]
fn render_centered_weather_fallback_ha_and_dialogs() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = quack::ui::renderer::prepare_fb(Kind::Headless, Path::new(""), 0)
        .expect("prepare headless software renderer");
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_state(w, "home");

    // 1. Weather without a cached forecast renders a calm recovery shell + Back (never blank black).
    w.set_quack_weather_ready(false);
    Screen::set_page(w, "weather");
    w.window().set_size(slint::PhysicalSize::new(1280, 800));
    let wx_land = render_and_save_at_size(w, &out_dir, "ux-weather-fallback-landscape.png", (1280, 800));
    assert_rgb(&wx_land, 2, 2, [36, 33, 30]);
    assert!(
        count_bright_pixels(&wx_land, 16, 14, 96, 84, 115) > 40,
        "Weather fallback must render top-left Back button in landscape"
    );
    assert!(
        count_bright_pixels(&wx_land, 360, 260, 920, 560, 115) > 1500,
        "Weather fallback must render centered recovery card in landscape"
    );
    w.window().set_size(slint::PhysicalSize::new(800, 1280));
    let wx_port = render_and_save_at_size(w, &out_dir, "ux-weather-fallback-portrait.png", (800, 1280));
    assert_rgb(&wx_port, 2, 2, [36, 33, 30]);
    assert!(
        count_bright_pixels(&wx_port, 16, 14, 96, 84, 115) > 40,
        "Weather fallback must render top-left Back button in portrait"
    );
    assert!(
        count_bright_pixels(&wx_port, 120, 480, 680, 820, 115) > 1500,
        "Weather fallback must render centered recovery card in portrait"
    );

    // 2. A display with no link has a single setup action in both orientations.
    Screen::set_ha_configured(w, false);
    Screen::set_page(w, "ha");
    w.window().set_size(slint::PhysicalSize::new(1280, 800));
    let ha_land = render_and_save_at_size(w, &out_dir, "ux-ha-landscape.png", (1280, 800));
    assert!(
        count_bright_pixels(&ha_land, 40, 8, 260, 88, 115) > 80,
        "Home Assistant title must sit in the standard header"
    );
    w.window().set_size(slint::PhysicalSize::new(800, 1280));
    let ha_port = render_and_save_at_size(w, &out_dir, "ux-ha-portrait.png", (800, 1280));
    assert!(
        count_bright_pixels(&ha_port, 216, 1152, 584, 1242, 90) > 5_000,
        "Set up must stay visible inside the portrait viewport"
    );

    // 3. Landscape New Timer dialog + Undo toast must be centered around x=640 (not x=828).
    w.window().set_size(slint::PhysicalSize::new(1280, 800));
    Screen::set_page(w, "timers");
    Screen::set_undo(w, "Timer removed");
    let undo_land = render_and_save_at_size(w, &out_dir, "ux-timer-undo-landscape.png", (1280, 800));
    let undo_left = count_bright_pixels(&undo_land, 420, 560, 640, 630, 115);
    let undo_right = count_bright_pixels(&undo_land, 640, 560, 860, 630, 115);
    assert!(
        undo_left > 100 && undo_right > 100,
        "Undo toast must straddle landscape center x=640 (left={undo_left}, right={undo_right})"
    );
    Screen::set_undo(w, "");
    Screen::set_dialog(w, "new-timer");
    let dlg_land = render_and_save_at_size(w, &out_dir, "ux-new-timer-dialog-landscape.png", (1280, 800));
    assert!(
        count_bright_pixels(&dlg_land, 304, 180, 480, 620, 115) > 500,
        "New Timer dialog must start near x=304 (centered), not x=492"
    );
    Screen::set_dialog(w, "");

    // 4. DoneCard in Portrait must fit inside 0..800 with Undo visible on-screen.
    w.window().set_size(slint::PhysicalSize::new(800, 1280));
    Screen::set_state(w, "listening");
    Screen::set_page(w, "home");
    Screen::set_done(w, true, "Kitchen lamp on", true);
    Screen::set_done_popup(w, false, -1.0);
    let done_port = render_and_save_at_size(w, &out_dir, "ux-done-card-portrait.png", (800, 1280));
    assert!(
        count_bright_pixels(&done_port, 590, 90, 770, 200, 115) > 150,
        "Portrait DoneCard Undo button must stay inside 0..800 viewport"
    );
    Screen::set_done(w, false, "", false);
    Screen::set_state(w, "home");
}

#[test]
fn wave1_orientation_rotation_asymmetric_corner_marker() {
    use quack::ui::orientation::signed_rotation_delta_deg;

    fn corner_marker_image(w: u32, h: u32, rx: u32, ry: u32, size: u32) -> Image {
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        let px = buf.make_mut_slice();
        px.fill(Rgba8Pixel::new(0, 0, 0, 255));
        for y in ry..(ry + size).min(h) {
            for x in rx..(rx + size).min(w) {
                px[(y * w + x) as usize] = Rgba8Pixel::new(255, 24, 24, 255);
            }
        }
        Image::from_rgba8(buf)
    }

    fn red_marker_centroid(buf: &SharedPixelBuffer<Rgba8Pixel>) -> (f64, f64, usize) {
        let w = buf.width() as usize;
        let h = buf.height() as usize;
        let mut sx = 0.0_f64;
        let mut sy = 0.0_f64;
        let mut n = 0usize;
        for y in 0..h {
            for x in 0..w {
                let p = pixel_at(buf, x, y);
                if p.r >= 24 && p.r > p.g.saturating_add(16) && p.r > p.b.saturating_add(16) {
                    sx += x as f64;
                    sy += y as f64;
                    n += 1;
                }
            }
        }
        assert!(n > 1_000, "expected visible red corner marker pixels, got {n}");
        (sx / n as f64, sy / n as f64, n)
    }

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    let fb_win = prepared.fb_window().expect("fb window");

    Screen::set_still(w, false);
    Screen::set_night(w, false, "", false);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    Screen::set_sounds_controls_visible(w, false);

    // 1. Startup / zero-delta resize must snap with 0deg tilt.
    Screen::set_orient_delta_deg(w, 0);
    fb_win.set_size(slint::PhysicalSize::new(1280, 800));
    let _ = w.window().take_snapshot().expect("startup snap");
    assert_eq!(Screen::get_orient_tilt_deg(w), 0.0);
    assert_eq!(w.get_orient_settle_progress(), 1.0);

    // 2. 270° -> 0° (ThinkSmart View landscape -> portrait): delta = +90 => tilt = -9.9° (CCW).
    // Note: Slint's MinimalSoftwareWindow ignores container `transform-rotation`; live FemtoVG
    // framebuffer pixel rotation is verified directly in `mesa_gles3_parity.rs`. Here we verify
    // the rendered corner marker, exact Slint active rotation angle sign/magnitude, and projected
    // corner-marker displacement under that live angle + scale.
    let delta_l2p = signed_rotation_delta_deg(270, 0);
    assert_eq!(delta_l2p, 90);
    Screen::set_sounds_fullbleed(
        w,
        "Marker",
        "",
        corner_marker_image(800, 1280, 80, 80, 120),
        false,
        "",
    );
    Screen::set_orient_delta_deg(w, delta_l2p);
    fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    let snap_l2p = w.window().take_snapshot().expect("270->0 snap");
    let angle_l2p = Screen::get_orient_active_angle_deg(w) as f64;
    assert!(
        (Screen::get_orient_tilt_deg(w) - (-9.9)).abs() < 0.2,
        "270°->0° must set orient-tilt ≈ -9.9°, got {}",
        Screen::get_orient_tilt_deg(w)
    );
    assert!(
        angle_l2p < -8.0,
        "270°->0° active angle must be negative (CCW), got {angle_l2p}"
    );
    let (mx_l2p, my_l2p, _) = red_marker_centroid(&snap_l2p);
    let rad_l2p = angle_l2p.to_radians();
    let (dx_l2p, dy_l2p) = ((mx_l2p - 400.0) * 0.90, (my_l2p - 640.0) * 0.90);
    let proj_x_l2p = 400.0 + dx_l2p * rad_l2p.cos() - dy_l2p * rad_l2p.sin();
    let proj_y_l2p = 640.0 + dx_l2p * rad_l2p.sin() + dy_l2p * rad_l2p.cos();
    assert!(
        proj_x_l2p < 130.0 && proj_y_l2p > 215.0,
        "270°->0° marker must rotate CCW (left+down of unrotated scaled 166,190), got ({proj_x_l2p:.1}, {proj_y_l2p:.1})"
    );

    // 3. 0° -> 270° (portrait -> landscape): delta = -90 => tilt = +9.9° (CW), including mid-flight reversal.
    let delta_p2l = signed_rotation_delta_deg(0, 270);
    assert_eq!(delta_p2l, -90);
    Screen::set_sounds_fullbleed(
        w,
        "Marker",
        "",
        corner_marker_image(1280, 800, 140, 80, 120),
        false,
        "",
    );
    Screen::set_orient_delta_deg(w, delta_p2l);
    fb_win.set_size(slint::PhysicalSize::new(1280, 800));
    let snap_p2l = w.window().take_snapshot().expect("0->270 snap");
    let angle_p2l = Screen::get_orient_active_angle_deg(w) as f64;
    assert!(
        (Screen::get_orient_tilt_deg(w) - 9.9).abs() < 0.2,
        "0°->270° must set orient-tilt ≈ +9.9°, got {}",
        Screen::get_orient_tilt_deg(w)
    );
    assert!(
        angle_p2l > 8.0,
        "0°->270° active angle must be positive (CW), got {angle_p2l}"
    );
    let (mx_p2l, my_p2l, _) = red_marker_centroid(&snap_p2l);
    let rad_p2l = angle_p2l.to_radians();
    let (dx_p2l, dy_p2l) = ((mx_p2l - 640.0) * 0.90, (my_p2l - 400.0) * 0.90);
    let proj_x_p2l = 640.0 + dx_p2l * rad_p2l.cos() - dy_p2l * rad_p2l.sin();
    let proj_y_p2l = 400.0 + dx_p2l * rad_p2l.sin() + dy_p2l * rad_p2l.cos();
    assert!(
        proj_x_p2l > 268.0 && proj_y_p2l < 135.0,
        "0°->270° marker must rotate CW (right+up of unrotated scaled 244,166), got ({proj_x_p2l:.1}, {proj_y_p2l:.1})"
    );

    // 4. Ambiguous 180° half-turn, Night mode, and still mode must all snap to 0deg.
    let delta_180 = signed_rotation_delta_deg(0, 180);
    assert_eq!(delta_180, -180);
    Screen::set_orient_delta_deg(w, delta_180);
    fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    let _ = w.window().take_snapshot().expect("180 snap");
    assert_eq!(Screen::get_orient_tilt_deg(w), 0.0);
    assert_eq!(w.get_orient_settle_progress(), 1.0);

    Screen::set_night(w, true, "", false);
    Screen::set_orient_delta_deg(w, -90);
    fb_win.set_size(slint::PhysicalSize::new(1280, 800));
    let _ = w.window().take_snapshot().expect("night snap");
    assert_eq!(Screen::get_orient_tilt_deg(w), 0.0);
    assert_eq!(w.get_orient_settle_progress(), 1.0);

    Screen::set_night(w, false, "", false);
    Screen::set_still(w, true);
    Screen::set_orient_delta_deg(w, 90);
    fb_win.set_size(slint::PhysicalSize::new(800, 1280));
    let _ = w.window().take_snapshot().expect("still snap");
    assert_eq!(Screen::get_orient_tilt_deg(w), 0.0);
    assert_eq!(w.get_orient_settle_progress(), 1.0);
    Screen::clear_sounds_fullbleed(w);
}

#[test]
fn wave1_unified_top_push_inset_and_volume_drag_rescue() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_night(w, false, "", false);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    let drag_events: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
    let vol_events: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let drag_cb = drag_events.clone();
    Screen::on_volume_hud_drag_changed(w, move |dragging| drag_cb.borrow_mut().push(dragging));
    let vol_cb = vol_events.clone();
    Screen::on_volume_hud_changed(w, move |pct| vol_cb.borrow_mut().push(pct));

    // 1. Neither bar active -> top-push-inset == 0.
    Screen::set_volume_shown(w, false);
    let _ = w.window().take_snapshot().expect("idle snap");
    assert_eq!(Screen::get_qa_volume_hud_inset(w), 0.0);
    assert_eq!(Screen::get_qa_top_push_inset(w), 0.0);

    // 2. VolumeHud solo -> 70px inset.
    Screen::set_volume_hud(w, 55, false);
    Screen::set_volume_shown(w, true);
    let _ = w.window().take_snapshot().expect("vol solo snap");
    assert!(
        (Screen::get_qa_volume_hud_inset(w) - 70.0).abs() < 0.5,
        "solo VolumeHud inset must be 70px, got {}",
        Screen::get_qa_volume_hud_inset(w)
    );
    assert!(
        (Screen::get_qa_top_push_inset(w) - 70.0).abs() < 0.5,
        "solo top-push-inset must equal VolumeHud inset (70px), got {}",
        Screen::get_qa_top_push_inset(w)
    );

    // Home and Full Screen Clock (standby) take Full Voice Display; Volume takes only its own 70px inset.
    Screen::set_state(w, "listening");
    let _ = w.window().take_snapshot().expect("home full-voice snap");
    assert_eq!(Screen::get_qa_top_push_inset(w), 70.0);

    w.set_standby(true);
    let _ = w.window().take_snapshot().expect("standby full-voice snap");
    assert_eq!(Screen::get_qa_top_push_inset(w), 70.0);

    // Settings reserves the top edge for volume and the bottom edge for voice.
    Screen::set_page(w, "quack-settings");
    let _ = w.window().take_snapshot().expect("stacked snap");
    assert!(
        (Screen::get_qa_volume_hud_inset(w) - 64.0).abs() < 0.5,
        "stacked VolumeHud inset must compact to 64px, got {}",
        Screen::get_qa_volume_hud_inset(w)
    );
    assert_eq!(Screen::get_qa_top_push_inset(w), 64.0);
    assert_eq!(w.get_qa_voice_bar_height(), 112.0);
    assert!(accessible_center(w, "Voice bar", "Button").1 > 700.0);

    Screen::set_page(w, "home");

    // 4. Pointer-drag rescue on VolumeHud: holding slider overrides `volume-shown = false`
    //    and suspends auto-hide until release.
    w.set_standby(false);
    Screen::set_state(w, "home");
    Screen::set_volume_shown(w, true);
    let _ = w.window().take_snapshot().expect("pre-drag snap");

    w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed {
        position: slint::LogicalPosition::new(600.0, 35.0),
        button: slint::platform::PointerEventButton::Left,
    });
    assert!(Screen::get_qa_volume_hud_dragging(w));
    assert_eq!(*drag_events.borrow(), vec![true]);

    // Simulate auto-hide timer firing while finger is still holding the slider: HUD MUST stay open!
    Screen::set_volume_shown(w, false);
    let _ = w.window().take_snapshot().expect("held-drag rescue snap");
    assert!(
        Screen::get_qa_volume_hud_inset(w) >= 69.5,
        "VolumeHud must stay open during active pointer hold even when shown=false, got {}",
        Screen::get_qa_volume_hud_inset(w)
    );

    w.window().dispatch_event(slint::platform::WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(920.0, 35.0),
    });
    assert!(
        vol_events.borrow().last().copied().unwrap_or(0) > 60,
        "dragging right along VolumeHud track must increase volume, got {:?}",
        *vol_events.borrow()
    );

    w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
        position: slint::LogicalPosition::new(920.0, 35.0),
        button: slint::platform::PointerEventButton::Left,
    });
    assert!(!Screen::get_qa_volume_hud_dragging(w));
    assert_eq!(*drag_events.borrow(), vec![true, false]);
    let _ = w.window().take_snapshot().expect("post-release snap");
    assert!(
        Screen::get_qa_volume_hud_inset(w) <= 0.5,
        "VolumeHud must dismiss cleanly after pointer release when shown=false, got {}",
        Screen::get_qa_volume_hud_inset(w)
    );
}

#[test]
fn render_bento_shell_reference_states() {
    use quack::ui::{ScreensaverSlideSlotView, TimerLineView};
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    w.set_still(true);
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    Screen::set_clock(w, "07:24");
    Screen::set_date(w, "Sat, Dec 5");
    Screen::set_clock_face(w, "flip");
    Screen::set_weather(w, Some(("sunny", "Sunny", "22°")));
    Screen::set_home_tiles(
        w,
        &[HomeTileView {
            id: "light.kitchen".into(),
            name: "Kitchen Island".into(),
            room: "Kitchen".into(),
            kind: "light".into(),
            level: 80,
            on: true,
            available: true,
            ..Default::default()
        }],
    );
    let timer = |id: &str, name: &str, left: &str| TimerLineView {
        id: id.into(),
        name: name.into(),
        left: left.into(),
        detail: String::new(),
        remaining: 0.52,
        paused: false,
    };
    let timers = [
        timer("pasta", "Pasta", "04:12"),
        timer("cookies", "Cookies", "11:30"),
    ];
    Screen::set_calendar_glance(w, true, "Pediatrician", "Tomorrow 09:30");
    let jobs = [
        JobCardView {
            id: "whale".into(),
            kind: "sounds.create".into(),
            label: "Creating whale sound".into(),
            status: "running".into(),
            stage: "50%".into(),
            action_label: String::new(),
            error: String::new(),
            progress: 0.5,
        },
        JobCardView {
            id: "cave".into(),
            kind: "sounds.create".into(),
            label: "Duck in a cave".into(),
            status: "ready".into(),
            stage: "Ready".into(),
            action_label: "Play".into(),
            error: String::new(),
            progress: 1.0,
        },
        JobCardView {
            id: "spaceship".into(),
            kind: "canvas.image".into(),
            label: "Spaceship".into(),
            status: "failed".into(),
            stage: String::new(),
            action_label: String::new(),
            error: "Network timeout".into(),
            progress: 0.0,
        },
    ];
    Screen::set_jobs(w, &jobs[..2]);
    let retries = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let retried = retries.clone();
    Screen::on_job_retry_clicked(w, move |id| retried.borrow_mut().push(id));
    Screen::set_music(
        w,
        Some(&MusicView {
            title: "Midnight in the Greenhouse".into(),
            artist: "Nils Frahm".into(),
            ..Default::default()
        }),
    );
    Screen::set_volume_level(w, 55);
    Screen::set_volume_hud(w, 55, false);
    w.set_alarm_volume(70);
    w.set_brightness(65);
    w.set_brightness_auto(true);
    Screen::set_screensaver_settings(
        w, true, "On", true, true, "memories", 18, 60, "shuffle", true, 18000,
    );
    let photos = repo_root().join("crates/spike-ui/fixtures/sounds");
    Screen::set_music_cover(
        w,
        Some(load_fullbleed_png(&photos.join("mallard-duck.png"))),
        false,
    );
    let slot = ScreensaverSlideSlotView {
        image: load_fullbleed_png(&photos.join("mallard-duck.png")),
        image_secondary: load_fullbleed_png(&photos.join("alien-underwater.png")),
        caption: "Morning by the Pond".into(),
        album_label: "Family Favorites".into(),
        memory_badge: "On this day".into(),
        ..Default::default()
    };
    let button_center = |label: &str| accessible_center(w, label, "Button");
    let tap_button = |label: &str| {
        let (x, y) = button_center(label);
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let timer_calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let calls = timer_calls.clone();
    Screen::on_quack_timer_modified(w, move |id, action| calls.borrow_mut().push((id, action)));
    let cancellations = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let cancelled = cancellations.clone();
    Screen::on_quack_timer_cancel(w, move |id| cancelled.borrow_mut().push(id));
    let saver_nav = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
    let nav_next = saver_nav.clone();
    Screen::on_quack_screensaver_next(w, move || nav_next.borrow_mut().push("next"));
    let nav_prev = saver_nav.clone();
    Screen::on_quack_screensaver_prev(w, move || nav_prev.borrow_mut().push("prev"));
    let saver_exits = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let nav_exit = saver_exits.clone();
    Screen::on_quack_screensaver_exit(w, move || nav_exit.set(nav_exit.get() + 1));
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        fb.set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| {
            slint::platform::update_timers_and_animations();
            render_and_save_at_size(w, &out, &format!("bento-{orientation}-{name}.png"), size)
        };
        Screen::set_page(w, "home");
        Screen::set_music(w, None);
        Screen::set_quack_timer_rows(w, &timers);
        w.set_standby(false);
        let _ = w.window().take_snapshot();
        let mut replacement = timers.clone();
        replacement[0].id = "replacement".into();
        refresh_during_press(w, "Pause", "Button", || {
            Screen::set_quack_timer_rows(w, &replacement);
            let _ = w.window().take_snapshot();
        });
        assert!(timer_calls.borrow().is_empty(), "do not pause a replacement timer");
        Screen::set_quack_timer_rows(w, &timers);
        for (palette, background) in [
            ("citrus", [36, 33, 30]),
            ("alabaster", [235, 231, 220]),
            ("lagoon", [21, 30, 41]),
        ] {
            Screen::set_palette(w, palette);
            let home = capture(&format!("home-{palette}"));
            assert_rgb(&home, 2, 2, background);
            let (x, y) = button_center("Open Timers");
            assert!(y < 126.0 && x > size.0 as f32 / 2.0, "timer belongs in the status row");
            let expected = match palette {
                "alabaster" => [43, 36, 16],
                "lagoon" => [141, 228, 196],
                _ => [255, 218, 135],
            };
            assert_timer_ink(&home, button_center("Pause"), expected);
            let h = size.1 as usize;
            let width = size.0 as usize;
            let (left, top) = if orientation == "portrait" { (36, h / 2) } else { (width / 2 + 18, 128) };
            assert!(count_bright_pixels(&home, left + 16, top, width - 52, h - 266, 150) > 6000,
                "minutes must be legible across the room on {palette} {orientation}");
        }
        Screen::set_palette(w, "citrus");
        tap_button("Pause");
        tap_button("Control Tray");
        capture("tray-controls");
        tap_button("Updates");
        capture("tray-updates");
        refresh_during_press(w, "Add one minute to Pasta", "Button", || {
            Screen::set_quack_timer_rows(w, &replacement);
        });
        Screen::set_quack_timer_rows(w, &timers);
        tap_button("Add one minute to Pasta");
        tap_button("Dismiss Cookies");
        tap_button("Close tray");
        assert_eq!(
            timer_calls.take(),
            [
                ("pasta".into(), "pause".into()),
                ("pasta".into(), "extend".into())
            ]
        );
        assert_eq!(cancellations.take(), ["cookies"]);
        Screen::set_quack_timer_rows(w, &[]);
        Screen::set_jobs(w, &jobs);
        Screen::set_calendar_glance(w, false, "", "");
        tap_button("Control Tray");
        tap_button("Updates");
        capture("tray-tasks");
        let check_dismiss_only = || {
            button_center("Dismiss Spaceship");
            assert!(!w.qa_ui_tree().0["elements"].as_array().unwrap().iter().any(|e| {
                e["role"] == "Button" && e["label"] == "Retry Spaceship"
            }), "a failed job without a retry action can only be dismissed");
        };
        button_center("Play Duck in a cave");
        check_dismiss_only();
        tap_button("Spaceship");
        capture("tasks-sheet");
        check_dismiss_only();
        // Supply an explicit retry callback for the replacement and held-press tests.
        let mut retryable = jobs.clone();
        retryable[2].action_label = "Retry".into();
        let mut long_list = retryable.to_vec();
        long_list.extend((0..9).map(|i| JobCardView {
            id: format!("drawing-{i}"),
            label: format!("Drawing {i}"),
            ..retryable[2].clone()
        }));
        Screen::set_jobs(w, &long_list);
        refresh_during_press(w, "Retry Spaceship", "Button", || {
            long_list.remove(2);
            Screen::set_jobs(w, &long_list);
        });
        assert!(retries.borrow().is_empty(), "do not retry a different task");
        Screen::set_jobs(w, &retryable);
        tap_button("Retry Spaceship");
        assert_eq!(retries.take(), ["spaceship"]);
        Screen::set_jobs_sheet_open(w, false);
        Screen::set_jobs(w, &jobs[..2]);
        Screen::set_calendar_glance(w, true, "Pediatrician", "Tomorrow 09:30");
        capture("home-idle");
        Screen::set_clock_face(w, "analog");
        capture("home-analog");
        Screen::set_clock_face(w, "night");
        w.set_quack_focus_mode("sleep".into());
        Screen::set_night(w, true, "07:00", true);
        capture("home-sleep");
        accessible_center(w, "Alarm   07:00", "Text");
        w.set_quack_focus_mode("off".into());
        Screen::set_night(w, false, "", false);
        Screen::set_clock_face(w, "flip");
        Screen::set_music(
            w,
            Some(&MusicView {
                title: "Midnight in the Greenhouse".into(),
                artist: "Nils Frahm".into(),
                ..Default::default()
            }),
        );
        Screen::set_music_cover(
            w,
            Some(load_fullbleed_png(&photos.join("mallard-duck.png"))),
            false,
        );
        capture("home-music");
        Screen::set_quack_timer_rows(w, &timers);
        capture("home-timer-music");
        let timer_position = button_center("Open Timers");
        let pause_position = button_center("Pause");
        let (_, player_y) = button_center("Open media player");
        assert_eq!(player_y > 146.0, size.0 < size.1, "portrait needs its own transport row");
        assert!(button_center("Next media").0 < size.0 as f32);
        Screen::set_night(w, true, "", false);
        let night_timer = capture("home-night");
        assert_rgb(&night_timer, 2, 2, [0, 0, 0]);
        assert_timer_ink(&night_timer, pause_position, [232, 217, 184]);
        Screen::set_night(w, false, "", false);
        Screen::set_voice_tool_pill(w, "Kitchen light · Off", true, true);
        Screen::set_answer(w, "אור המטבח כבוי · Свет на кухне выключен");
        Screen::set_state(w, "speaking");
        capture("home-voice-reply");
        Screen::set_state(w, "home");
        capture("home-receipt");
        let (undo_x, _) = button_center("Undo");
        assert!((undo_x - (size.0 as f32 / 2.0 - 36.0)).abs() < 2.0,
            "Undo must fill the dock space beside Close");
        Screen::set_voice_tool_pill(w, "", true, false);
        w.set_standby(true);
        capture("standby");
        assert_eq!(button_center("Open Timers"), timer_position);
        assert_eq!(button_center("Pause"), pause_position);
        Screen::set_volume_shown(w, true);
        Screen::set_state(w, "listening");
        capture("standby-volume-voice");
        Screen::set_clock_face(w, "night");
        let standby_night = capture("standby-night-volume-voice");
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_rgb(&standby_night, 6, size.1 as usize - 6, [30, 45, 53]);
        Screen::set_clock_face(w, "flip");
        w.set_standby(false);
        let listening = capture("home-volume-voice");
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_fullscreen_voice(&listening, [99, 215, 239]);
        Screen::set_volume_shown(w, false);
        Screen::set_state(w, "home");
        w.set_standby(false);
        for n in [1, 2] {
            Screen::set_quack_timer_rows(w, &timers[..n]);
            Screen::set_control_open(w, true);
            capture(&format!("tray-{n}"));
            Screen::set_control_open(w, false);
        }
        Screen::set_ui_language(w, "he");
        let rtl = capture("home-he");
        let (apps, _) = button_center("יישומים");
        let (home, _) = button_center("בית");
        assert!(apps < size.0 as f32 / 2.0 && home > apps);
        assert_bento_dock(&rtl);
        Screen::set_night(w, true, "", false);
        slint::platform::update_timers_and_animations();
        w.window().take_snapshot().expect("settled Night Home");
        tap_button("Control Tray");
        assert!(w.get_control_open(), "the Night notification key opens the RTL tray");
        capture("tray-he-night");
        Screen::set_control_open(w, false);
        Screen::set_night(w, false, "", false);
        Screen::set_ui_language(w, "en");
        Screen::set_page(w, "quack-settings");
        for (palette, lang) in [("citrus", "en"), ("alabaster", "en"), ("citrus", "ru")] {
            Screen::set_palette(w, palette);
            Screen::set_ui_language(w, lang);
            capture(&format!("settings-{palette}-{lang}"));
        }
        Screen::set_ui_language(w, "en");
        tap_button("Display");
        let display = capture("settings-display");
        let (cx, cy) = accessible_center(w, "Gallery", "Button");
        let (_, faces_y) = accessible_center(w, "Flip", "Button");
        let (_, palette_y) = accessible_center(w, "Alabaster", "Button");
        assert!(cy < faces_y && faces_y < palette_y);
        assert!(
            count_bright_pixels(
                &display,
                cx as usize - 200,
                cy as usize - 68,
                cx as usize + 200,
                cy as usize + 68,
                160
            ) > 300,
            "the selected clock must be visible before its settings"
        );
        tap_button("Alabaster");
        assert_eq!(w.get_palette().as_str(), "alabaster");
        for (face, value) in [("Minimal", "minimal"), ("Analog", "analog"), ("Night", "night")] {
            tap_button(face);
            assert_eq!(w.get_clock_face().as_str(), value);
            let preview = capture(&format!("look-{value}"));
            // The light palette still needs a dark dial or plate behind the pale digits.
            let mut plate = 0;
            let mut hour = 0;
            let mut minute = 0;
            for y in (cy as usize - 54)..(cy as usize + 16) {
                for x in (cx as usize - 160)..(cx as usize + 160) {
                    let p = pixel_at(&preview, x, y);
                    match (p.r, p.g, p.b) {
                        (0..=40, 0..=40, 0..=40) => plate += 1,
                        (255, 212, 71) | (165, 187, 199) => hour += 1,
                        (250, 246, 235) | (206, 209, 216) => minute += 1,
                        _ => {}
                    }
                }
            }
            assert!(
                plate > 1800 && hour > 24 && minute > 24,
                "{orientation} {face} preview needs dark backing and both hands or digits, got {plate}/{hour}/{minute}"
            );
        }
        tap_button("Flip");
        tap_button("Citrus");
        // Move between categories without returning to the index. Sleep delays appear on demand.
        tap_button("Home");
        Screen::set_quack_auto_presence(w, &quack::ui::QuackAutoPresenceView::default());
        tap_button("Presence");
        assert!(Screen::get_quack_presence_setup_open(w));
        capture("settings-presence");
        let (x, y) = accessible_center(w, "Sleep When Dark or Empty", "Checkbox");
        lane_b_dispatch_tap(w.window(), x, y);
        tap_button("Empty sleep 2m");
        assert_eq!(w.get_quack_presence_empty_sleep_secs(), 120);
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el| el["label"] == "Pause Around Pets"));
        let (x, y) = accessible_center(w, "Ultrasonic Approach", "Checkbox");
        lane_b_dispatch_tap(w.window(), x, y);
        capture("settings-delays");
        accessible_center(w, "Pause Around Pets", "Checkbox");
        tap_button("Done");
        assert!(!Screen::get_quack_presence_setup_open(w));
        button_center("Presence");
        tap_button("Voice");
        button_center("Wake Words");
        tap_button("Back");
        for (name, control) in [("Voice", "Wake Words"), ("Home", "Presence"), ("Focus", "Sleep")] {
            tap_button(name);
            capture(&format!("settings-{}", name.to_lowercase()));
            button_center(control);
            tap_button("Back");
            assert_eq!(w.get_page().as_str(), "quack-settings");
        }
        tap_button("Restart Quack");
        capture("settings-restart");
        tap_button("Cancel");
        assert_eq!(w.get_page().as_str(), "quack-settings");
        Screen::set_page(w, "home");
        Screen::set_screensaver_slot(w, 0, &slot);
        Screen::set_screensaver_active(w, true);
        let day = capture("saver-photo");
        Screen::set_volume_shown(w, true);
        Screen::set_state(w, "listening");
        let wake = capture("saver-volume-voice");
        assert_eq!(Screen::get_qa_top_push_inset(w), 64.0);
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_rgb(&wake, 6, size.1 as usize - 6, [99, 215, 239]);
        Screen::set_volume_shown(w, false);
        Screen::set_state(w, "home");
        Screen::set_night(w, true, "", false);
        let night = capture("saver-night");
        // The underlying Home page can expose the same remaining time and action names.
        let photo_center = |label: &str, role: &str| {
            let (tree, _) = w.qa_ui_tree();
            let el = tree["elements"].as_array().unwrap().iter()
                .filter(|el| el["label"] == label && el["role"] == role && el["enabled"] != false)
                .max_by_key(|el| el["z_index"].as_u64())
                .unwrap_or_else(|| panic!("missing {label} in the screensaver"));
            (el["center"][0].as_f64().unwrap() as f32, el["center"][1].as_f64().unwrap() as f32)
        };
        let (timer_x, timer_y) = photo_center("04:12", "Text");
        assert!(timer_x > size.0 as f32 * 0.6 && timer_y < 106.0);
        // The timer remains readable above the dimmed image.
        let bright_samples: Vec<_> = (116..size.1 as usize / 2)
            .step_by(16)
            .flat_map(|y| (40..size.0 as usize - 40).step_by(16).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel_at(&day, x, y).r >= 80)
            .collect();
        assert!(bright_samples.len() > 30);
        for (x, y) in bright_samples {
            let expected = (pixel_at(&day, x, y).r as f32 * 0.42).round() as u8;
            assert!(
                pixel_at(&night, x, y).r.abs_diff(expected) <= 3,
                "Night opacity at {x},{y}"
            );
        }
        Screen::set_night(w, false, "", false);
        let mid_y = size.1 as f32 / 2.0;
        // Swipe browsing works while HUD is hidden and never pauses the screensaver.
        saver_nav.borrow_mut().clear();
        lane_b_dispatch_swipe(
            w.window(),
            size.0 as f32 * 0.75,
            mid_y,
            size.0 as f32 * 0.25,
            mid_y,
            8,
        );
        lane_b_dispatch_swipe(
            w.window(),
            size.0 as f32 * 0.25,
            mid_y,
            size.0 as f32 * 0.75,
            mid_y,
            8,
        );
        assert_eq!(
            saver_nav.take(),
            ["next", "prev"],
            "{orientation}: swipe-left/right must fire next/prev when screensaver HUD is hidden"
        );
        assert!(
            !Screen::get_quack_screensaver_paused(w),
            "{orientation}: swiping with HUD hidden must never pause screensaver"
        );
        // Even if paused state is set externally, no Paused badge renders on the overlay.
        Screen::set_screensaver_paused(w, true);
        slint::platform::update_timers_and_animations();
        let (paused_tree, _) = w.qa_ui_tree();
        assert!(
            !paused_tree["elements"].as_array().unwrap().iter().any(|item| {
                let id = item["id"].as_str().unwrap_or("");
                id.starts_with("QuackScreensaverOverlay::")
                    && (item["label"].as_str() == Some("Paused") || id.contains("pause-badge"))
            }),
            "{orientation}: QuackScreensaverOverlay must not render a Paused badge"
        );
        Screen::set_screensaver_paused(w, false);

        lane_b_dispatch_tap(w.window(), size.0 as f32 / 2.0, mid_y);
        let hud = capture("saver-hud");
        assert!(
            day.as_bytes() != hud.as_bytes(),
            "{orientation}: revealing the HUD changes the frame"
        );
        assert_eq!(photo_center("04:12", "Text"), (timer_x, timer_y));
        // Opening the top HUD must not lift or shift bottom clock/caption whispers or scrim.
        let half_pixels = (size.1 as usize / 2) * size.0 as usize;
        assert_eq!(
            &day.as_slice()[half_pixels..],
            &hud.as_slice()[half_pixels..],
            "{orientation}: bottom half (clock/caption whispers) must stay rock-steady when HUD opens"
        );
        let undo = std::rc::Rc::new(std::cell::Cell::new(false));
        let event = undo.clone();
        Screen::on_quack_screensaver_undo_hide(w, move || event.set(true));
        Screen::set_screensaver_toast(w, "Hidden from screen saver", true);
        capture("saver-undo");
        let (x, y) = photo_center("Undo", "Button");
        assert!(y > timer_y + 52.0 || x < timer_x - 156.0,
            "Undo at {x},{y} should clear the timer at {timer_x},{timer_y}");
        lane_b_dispatch_tap(w.window(), x, y);
        assert!(undo.get());
        Screen::set_screensaver_toast(w, "", false);
        let (tree, _) = w.qa_ui_tree();
        let elements = tree["elements"].as_array().unwrap();
        // The shell also owns full-screen input planes above the photo HUD.
        // Bound this search by the timer drawn on the current slide.
        let timer_z = elements.iter()
            .filter(|el| el["label"] == "04:12" && el["role"] == "Text")
            .filter_map(|el| el["z_index"].as_u64())
            .max()
            .unwrap();
        let saver_scrim_z = elements
            .iter()
            .rev()
            .find(|item| {
                item["z_index"].as_u64().is_some_and(|z| z < timer_z)
                    && item["type"] == "TouchArea"
                    && item["label"].is_null()
                    && item["bounds"][0].as_f64() == Some(0.0)
                    && item["bounds"][1].as_f64() == Some(0.0)
                    && item["bounds"][2].as_f64() == Some(size.0 as f64)
                    && item["bounds"][3].as_f64() == Some(size.1 as f64)
            })
            .and_then(|item| item["z_index"].as_u64())
            .expect("screensaver modal scrim in qa_ui_tree");
        let saver_elements: Vec<_> = elements
            .iter()
            .filter(|item| {
                item["z_index"].as_u64().is_some_and(|z| z >= saver_scrim_z)
                    || item["id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("QuackScreensaverOverlay::"))
            })
            .collect();
        for expected_label in ["Clock", "Hide", "Photos"] {
            assert!(
                saver_elements.iter().any(|item| {
                    item["label"] == expected_label
                        && item["role"] == "Button"
                        && item["interactive"] == true
                        && item["enabled"] != false
                        && item["center"][1].as_f64().is_some_and(|y| y < 100.0)
                }),
                "{orientation}: missing top HUD button {expected_label:?} in screensaver overlay"
            );
        }
        for forbidden_label in ["Diptych", "Single", "Pause", "Play", "Previous", "Next", "Paused"] {
            assert!(
                !saver_elements
                    .iter()
                    .any(|item| item["label"] == forbidden_label),
                "{orientation}: forbidden screensaver HUD chip/transport/badge {forbidden_label:?} found in accessibility tree"
            );
        }
        assert!(
            !saver_elements.iter().any(|item| {
                let id = item["id"].as_str().unwrap_or("");
                id.contains("diptych-touch")
                    || id.contains("pause-touch")
                    || id.contains("prev-touch")
                    || id.contains("next-touch")
                    || id.contains("pause-badge")
            }),
            "{orientation}: forbidden screensaver HUD/transport element id found"
        );
        // Swipe browsing also works cleanly while the top HUD is visible.
        saver_nav.borrow_mut().clear();
        lane_b_dispatch_swipe(
            w.window(),
            size.0 as f32 * 0.75,
            mid_y,
            size.0 as f32 * 0.25,
            mid_y,
            8,
        );
        lane_b_dispatch_swipe(
            w.window(),
            size.0 as f32 * 0.25,
            mid_y,
            size.0 as f32 * 0.75,
            mid_y,
            8,
        );
        assert_eq!(
            saver_nav.take(),
            ["next", "prev"],
            "{orientation}: swipe-left/right must fire next/prev when screensaver HUD is visible"
        );
        assert!(
            !Screen::get_quack_screensaver_paused(w),
            "{orientation}: swiping with HUD visible must never pause screensaver"
        );
        // Edge taps navigate next/prev without opening/closing the HUD.
        lane_b_dispatch_tap(w.window(), size.0 as f32 / 2.0, mid_y);
        saver_nav.borrow_mut().clear();
        lane_b_dispatch_tap(w.window(), size.0 as f32 * 0.88, mid_y);
        lane_b_dispatch_tap(w.window(), size.0 as f32 * 0.12, mid_y);
        assert_eq!(
            saver_nav.take(),
            ["next", "prev"],
            "{orientation}: right/left edge taps must fire next/prev"
        );
        // ThinkSmart release-jump resilience: dragging left then releasing near pressed-x still fires next.
        {
            use slint::LogicalPosition;
            use slint::platform::{PointerEventButton, WindowEvent};
            let button = PointerEventButton::Left;
            let start = LogicalPosition::new(size.0 as f32 * 0.75, mid_y);
            w.window().dispatch_event(WindowEvent::PointerMoved { position: start });
            w.window().dispatch_event(WindowEvent::PointerPressed { position: start, button });
            for i in 1..=6 {
                let x = size.0 as f32 * (0.75 - 0.50 * (i as f32 / 6.0));
                w.window().dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, mid_y),
                });
            }
            w.window().dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(size.0 as f32 * 0.74, mid_y),
                button,
            });
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(
            saver_nav.take(),
            ["next"],
            "{orientation}: ThinkSmart release jump back toward pressed-x must still commit swipe"
        );
        // iOS-style bottom-up swipe dismisses screensaver cleanly.
        saver_exits.set(0);
        lane_b_dispatch_swipe(
            w.window(),
            size.0 as f32 * 0.50,
            size.1 as f32 * 0.85,
            size.0 as f32 * 0.50,
            size.1 as f32 * 0.30,
            8,
        );
        assert_eq!(
            saver_exits.get(),
            1,
            "{orientation}: bottom-up swipe must dismiss screensaver"
        );
        Screen::set_screensaver_slot(
            w,
            0,
            &ScreensaverSlideSlotView {
                diptych: true,
                caption: "Morning by the Pond · Coral Reef Dive".into(),
                ..slot.clone()
            },
        );
        let diptych = capture("saver-diptych");
        assert_rgb(&diptych, size.0 as usize / 2, size.1 as usize / 2, [0, 0, 0]);
        Screen::set_screensaver_active(w, false);
    }
}

#[test]
fn render_companion_app_first_and_split_flap_both_orientations() {
    let out_dir = PathBuf::from(
        std::env::var("QUACK_COMPANION_PROOF_OUT")
            .or_else(|_| std::env::var("QUACK_UI_QA_DIR"))
            .unwrap_or_else(|_| "/tmp/quack-companion-proof".into()),
    );
    let _ = std::fs::create_dir_all(&out_dir);

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    w.set_still(true);
    w.clear_sounds_fullbleed();
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_state(w, "home");
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::{cell::Cell, rc::Rc};
    let count = || Rc::new(Cell::new(0));
    let review = count();
    let approve = count();
    let unpair = count();
    let deny = count();
    let rotate = count();
    let register = |value: &Rc<Cell<i32>>| {
        let value = value.clone();
        move || value.set(value.get() + 1)
    };
    Screen::on_quack_companion_open_requested(w, register(&review));
    Screen::on_quack_companion_approve_pairing(w, register(&approve));
    Screen::on_quack_companion_deny_pairing(w, register(&deny));
    Screen::on_quack_companion_unpair_all(w, register(&unpair));
    Screen::on_quack_companion_rotate_code(w, register(&rotate));
    let tap = |label: &str| {
        w.window().take_snapshot().unwrap();
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    Screen::set_companion_display_name(w, "Kitchen");
    w.set_clock("09:41".into());
    w.set_clock_hours("09".into());
    w.set_clock_minutes("41".into());
    w.set_clock_face("minimal".into());
    Screen::set_page(w, "home");

    for (label, size) in [("landscape", (1280u32, 800u32)), ("portrait", (800u32, 1280u32))] {
        if let Some(fb_win) = prepared.fb_window() {
            fb_win.set_size(slint::PhysicalSize::new(size.0, size.1));
        }
        w.window().set_size(slint::PhysicalSize::new(size.0, size.1));

        let capture = |key: &str| render_and_save_at_size(
            w, &out_dir, &format!("companion-{key}-{label}.png"), size,
        );
        // 1. Show the iPhone route first. A QR is visible by explicit choice only.
        Screen::set_quack_voice_configured(w, true);
        Screen::set_companion_qr(w, Some(Image::from_rgba8(
            quack::companion_ui::encode_qr_rgba("https://quack.example/pairing-demo", 220).unwrap(),
        )));
        w.set_companion_snapshot(
            "http://192.0.2.42:8080",
            "Open Quack on your iPhone on the same Wi-Fi",
            0,
            false,
            "",
            "",
        );
        w.set_companion_open(true);
        let app_first = render_and_save_at_size(
            w,
            &out_dir,
            &format!("companion-app-first-{label}.png"),
            size,
        );
        assert!(count_bright_pixels(&app_first, 100, 100, size.0 as usize - 100, size.1 as usize - 100, 80) > 1500);

        tap("Show Browser QR Code");
        let qr = capture("browser");
        assert_ne!(app_first.as_bytes(), qr.as_bytes());
        tap("New QR Code");
        assert_eq!(rotate.take(), 1);
        tap("Back to iPhone App Pairing");

        // 2. Only the review sheet may approve a pending phone.

        w.set_companion_snapshot(
            "http://192.0.2.42:8080",
            "Match the 6-digit code in the Quack app",
            0,
            true,
            "iPhone",
            "482 917",
        );
        let pending = render_and_save_at_size(
            w,
            &out_dir,
            &format!("companion-pending-{label}.png"),
            size,
        );
        assert_ne!(app_first.as_bytes(), pending.as_bytes(), "{label}: pending split-flap must differ from app-first");

        accessible_center(w, "Kitchen", "Text");
        Screen::set_companion_display_name(w, "Bedroom");
        capture("review");
        accessible_center(w, "Bedroom", "Text");
        Screen::set_companion_display_name(w, "Kitchen");
        let (x, y) = accessible_center(w, "Approve Pairing", "Button");
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        w.window().dispatch_event(WindowEvent::PointerMoved { position });
        w.window().dispatch_event(WindowEvent::PointerPressed { button, position });
        w.set_companion_snapshot("http://192.0.2.42:8080", "", 0, true, "Phone", "010 045");
        w.window().dispatch_event(WindowEvent::PointerReleased { button, position });
        assert_eq!(approve.get(), 0, "a replacement request needs its own review");
        tap("Decline Pairing");
        assert_eq!(deny.take(), 1);
        w.set_companion_snapshot("http://192.0.2.42:8080", "", 0, true, "iPhone", "482 917");

        // 3. On Home, review opens the sheet and never grants phone access.
        w.set_companion_open(false);
        let banner = render_and_save_at_size(
            w,
            &out_dir,
            &format!("companion-banner-{label}.png"),
            size,
        );
        assert!(count_bright_pixels(&banner, 40, 16, size.0 as usize - 40, 120, 80) > 800);

        tap("Review");
        assert_eq!(review.take(), 1);
        assert_eq!(approve.get(), 0);
        w.set_companion_open(true);
        tap("Approve Pairing");
        assert_eq!(approve.take(), 1);
        w.set_companion_snapshot("http://192.0.2.42:8080", "", 0, false, "", "");
        capture("waiting");
        w.set_companion_snapshot("http://192.0.2.42:8080", "", 1, false, "", "");
        capture("linked");
        tap("Unpair All");
        capture("unpair");
        assert_eq!(unpair.get(), 0);
        tap("Cancel");
        assert_eq!(unpair.get(), 0);
        tap("Unpair All");
        tap("Confirm unpair all");
        assert_eq!(unpair.take(), 1);
        w.set_companion_snapshot("", "Phone Companion is turned off", 0, false, "", "");
        capture("off");
        tap("Done");
        assert!(!Screen::get_quack_companion_open(w));

        // 4. Screensaver Add-Photos overlay: App-first (zero QR by default).
        w.set_companion_snapshot("http://192.0.2.42:8080", "", 1, false, "", "");
        w.set_quack_screensaver_setup_open(true);
        w.set_quack_screensaver_qr_open(true);
        w.set_quack_screensaver_qr_status("Ready for iPhone Photos sync".into());
        let add_photos = render_and_save_at_size(
            w,
            &out_dir,
            &format!("screensaver-add-photos-{label}.png"),
            size,
        );
        assert!(count_bright_pixels(&add_photos, 80, 80, size.0 as usize - 80, size.1 as usize - 80, 80) > 1200);
        w.set_quack_screensaver_qr_open(false);
        w.set_quack_screensaver_setup_open(false);
    }
}

fn assert_rgb(image: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize, expected: [u8; 3]) {
    let pixel = pixel_at(image, x, y);
    assert_eq!([pixel.r, pixel.g, pixel.b], expected, "pixel at ({x},{y})");
}

#[test]
fn wave_1d_home_tiles_clock_faces_and_live_voice_in_both_orientations() {
    use quack::ui::TimerLineView;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless framebuffer");
    let w = &prepared.screen;
    Screen::set_still(w, true);
    Screen::set_clock(w, "07:24");
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let switches = ["Counter", "Fan", "Table"].map(|name| HomeTileView {
        id: format!("switch.{}", name.to_lowercase()),
        name: name.into(),
        kind: "switch".into(),
        available: true,
        ..Default::default()
    });
    let timer = TimerLineView {
        id: "tea".into(), name: "Tea".into(), detail: String::new(),
        left: "02:45".into(), remaining: 0.5, paused: false,
    };

    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("wave-1d-{width}x{height}-{name}.png"), (width, height),
        );
        Screen::set_page(w, "home");
        Screen::set_state(w, "home");
        Screen::set_clock_standby(w, false);
        Screen::set_home_tiles(w, &switches);
        for ha in [false, true] {
            Screen::set_ha_configured(w, ha);
            for ticking in [false, true] {
                Screen::set_quack_timer_rows(w, if ticking { std::slice::from_ref(&timer) } else { &[] });
                capture(&format!("ha-{ha}-timer-{ticking}"));
                let (tree, _) = w.qa_ui_tree();
                let has = |name: &str| tree["elements"].as_array().unwrap().iter()
                    .any(|el| el["label"] == name && el["role"] == "Button");
                assert_eq!(has("Open Timers"), ticking);
                assert!(has("Home") && has("Voice") && has("Apps"));
                for device in &switches {
                    assert!(!has(&device.name), "device controls belong inside Home");
                }
            }
            let (x, y) = accessible_center(w, "Home", "Button");
            lane_b_dispatch_tap(w.window(), x, y);
            assert_eq!(w.get_page().as_str(), if ha { "home-app" } else { "ha" });
            Screen::set_page(w, "home");
        }

        for (face, label) in [("flip", "Flip clock · 07:24"), ("minimal", "Minimal clock · 07:24")] {
            Screen::set_clock_face(w, face);
            Screen::set_clock_standby(w, false);
            let tile = capture(&format!("{face}-tile"));
            accessible_center(w, label, "Image");
            expand_home_clock(w);
            let full = capture(&format!("{face}-fullscreen"));
            assert!(w.get_full_screen_clock_active());
            accessible_center(w, label, "Image");
            assert!(tile.as_bytes() != full.as_bytes());
        }

        Screen::set_page(w, "quack-settings");
        Screen::set_page(w, "home");
        Screen::set_clock_standby(w, true);
        slint::platform::update_timers_and_animations();
        assert!(w.get_full_screen_clock_active(), "idle return lost the selected clock mode");

        Screen::set_clock_standby(w, false);
        let idle_home = capture("home-voice-idle");
        assert_bento_dock(&idle_home);
        for (mode, standby) in [("home", false), ("standby", true)] {
            Screen::set_clock_standby(w, standby);
            for (phase, color) in [
                ("listening", [99, 215, 239]),
                ("thinking", [255, 218, 135]),
                ("speaking", [255, 129, 0]),
            ] {
                Screen::set_state(w, phase);
                let stage = capture(&format!("{phase}-{mode}-fullscreen"));
                assert_eq!(w.get_qa_voice_bar_height(), 0.0);
                assert_fullscreen_voice(&stage, color);
            }
        }

        Screen::set_clock_standby(w, false);
        Screen::set_state(w, "listening");
        slint::platform::update_timers_and_animations();
        assert_fullscreen_voice(&capture("listening-after-standby"), [99, 215, 239]);
        let stop = accessible_center(w, "Stop", "Button");
        Screen::set_volume_hud(w, 55, false);
        Screen::set_volume_shown(w, true);
        capture("voice-volume");
        assert_eq!(accessible_center(w, "Stop", "Button"), stop, "the HUD must leave Stop in place");
        Screen::set_volume_shown(w, false);
        Screen::set_still(w, false);
        let wave_ink = |level: f32| {
            Screen::set_wave(w, &[level; 72]);
            let image = w.window().take_snapshot().unwrap();
            image.as_slice().iter().filter(|p| [p.r, p.g, p.b] == [38, 51, 55]).count()
        };
        let quiet = wave_ink(0.0);
        assert!(wave_ink(1.0) > quiet + 500, "waveform did not respond to input energy");
        Screen::set_still(w, true);
        assert_eq!(wave_ink(0.0), wave_ink(1.0), "reduced motion must freeze the waveform");
        w.set_voice_thread_open(false);

        for app in ["apps", "home-app", "youtube", "airplay", "sounds-library", "weather", "quack-settings"] {
            Screen::set_page(w, app);
            let (sample_x, sample_y) = if app == "quack-settings" {
                (22, height as usize - 56)
            } else { (3, 106) };
            for (phase, color) in [
                ("listening", [99, 215, 239]),
                ("thinking", [255, 218, 135]),
                ("speaking", [255, 129, 0]),
            ] {
                Screen::set_state(w, phase);
                let img = w.window().take_snapshot().unwrap();
                assert_eq!(w.get_qa_voice_bar_height(), 112.0);
                assert_rgb(&img, sample_x, sample_y, color);
            }
            Screen::set_state(w, "speaking");
            Screen::set_answer(w, "");
            let first = capture(&format!("{app}-voice"));
            Screen::set_heard(w, "unprocessed speech");
            Screen::set_answer(w, "changing answer fragment");
            let second = w.window().take_snapshot().unwrap();
            assert!(first.as_bytes() == second.as_bytes(), "{app} painted live text");
            assert_eq!(w.get_qa_voice_bar_height(), 112.0);
            assert_rgb(&second, sample_x, sample_y, [255, 129, 0]);
        }

        Screen::set_page(w, "quack-settings");
        Screen::set_state(w, "speaking");
        w.set_volume_hud_percent(55);
        w.set_volume_shown(true);
        slint::platform::update_timers_and_animations();
        assert_eq!(w.get_qa_top_push_inset(), 64.0);
        assert_eq!(w.get_qa_voice_bar_height(), 112.0);
        capture("settings-volume-voice");
        w.set_volume_shown(false);
        let (x, y) = accessible_center(w, "Voice bar", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        lane_b_dispatch_swipe(w.window(), x, y - 32.0, x, y + 32.0, 4);
        assert_eq!(w.get_qa_voice_bar_height(), 112.0);

        Screen::set_page(w, "home");
        Screen::set_state(w, "error");
        slint::platform::update_timers_and_animations();
        assert_eq!(w.get_qa_voice_bar_height(), 0.0, "errors leave the app bar free");
        capture("voice-error");
        let (x, y) = accessible_center(w, "Close", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        assert!(!w.get_qa_voice_error_visible());
        Screen::set_state(w, "home");
    }
}

#[test]
fn wave_1d_loading_duck_and_youtube_controls_in_both_orientations() {
    use quack::cameras::{CameraWallTile, CameraWallView};
    use quack::ui::webview::CasaScreen;
    use quack_agent::cameras::CameraStatus;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless framebuffer");
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_state(w, "home");
    w.set_youtube_dial_name("Fixture display".into());
    let yt_dir = repo_root().join("crates/spike-ui/fixtures/youtube");
    let rows = vec![
        YouTubeVideoView {
            id: "abcdefghijk".into(), title: "Pond birds".into(), channel: "Field notes".into(),
            category: "Video".into(), duration: "02:14".into(),
            thumb: load_rgba_png(&yt_dir.join("pond-morning.png")),
        },
        YouTubeVideoView {
            id: "trucks12345".into(), title: "Dump Trucks at Work".into(), channel: "Little Machines".into(),
            category: "Kids".into(), duration: "06:42".into(),
            thumb: load_rgba_png(&yt_dir.join("big-trucks.png")),
        },
        YouTubeVideoView {
            id: "ocean678901".into(), title: "Glowing Reefs".into(), channel: "Blue Planet".into(),
            category: "Nature".into(), duration: "11:05".into(),
            thumb: load_rgba_png(&yt_dir.join("deep-ocean.png")),
        },
        YouTubeVideoView {
            id: "piano234567".into(), title: "Soft Rain Piano".into(), channel: "Evening Notes".into(),
            category: "Music".into(), duration: "24:00".into(),
            thumb: load_rgba_png(&yt_dir.join("rainy-lullaby.png")),
        },
    ];
    let next = YouTubeVideoView { id: "lmnopqrstuv".into(), title: "Morning chorus".into(), ..rows[0].clone() };
    let selected = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let calls = selected.clone();
    Screen::on_youtube_category_changed(w, move |category| *calls.borrow_mut() = category);
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("wave-1d-{width}x{height}-{name}.png"), (width, height),
        );
        let loading = |surface: &str| {
            let shot = capture(surface);
            let status = match surface {
                "cast-connecting" => "Connecting to Cast…",
                "youtube-buffering" | "youtube-buffering-with-cached-poster" => "Loading video…",
                "airplay-connecting" => "Connecting to AirPlay…",
                "music-connecting" => "Getting track details…",
                "screenshare-connecting" => "Waiting for the screen…",
                "sounds-generating" => "Creating birdsong",
                _ => {
                    assert!(gold_mark_pixels(&shot) > 250, "{surface} lacks the branded mark");
                    return;
                }
            };
            let (x, y) = accessible_center(w, status, "Text");
            let (x, y) = (x as usize, y as usize);
            assert!(count_bright_pixels(&shot, x - 165, y - 35, x + 165, y + 35, 160) > 520,
                "{surface} needs a readable status");
        };
        Screen::set_page(w, "youtube");
        Screen::set_youtube_playback(w, false, Image::default(), "", "", "", "", 0.0, false);
        Screen::set_youtube_receiver_available(w, true, true);
        Screen::set_youtube_browse(w, &rows, "All");
        let browse = capture("youtube-browse");
        let card_right = width as usize / 2 - 8;
        let card_h = if height > width {
            ((card_right - 24) as f32 * 0.82).round() as usize
        } else {
            (height as usize - 230) / 2
        };
        let card_bottom = 190 + card_h;
        let (x, y) = accessible_center(w, "02:14", "Text");
        assert!(x < card_right as f32 && (201.0..250.0).contains(&y));
        let (x, y) = accessible_center(w, "Field notes", "Text");
        assert!(x < card_right as f32 && (card_bottom - 65..card_bottom).contains(&(y as usize)));
        assert!(count_bright_pixels(&browse, 44, card_bottom - 106, card_right - 32, card_bottom - 16, 190) > 400);
        accessible_center(w, "Cast", "Button");
        accessible_center(w, "Pond birds", "Button");
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el|
            el["label"] == "VIDEO" || el["label"] == "Play" || el["label"] == "Cast from YouTube app"
        ));
        let (x, y) = accessible_center(w, "Latest played", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(selected.take(), "Latest played");
        Screen::set_youtube_browse(w, &[], "Latest played");
        capture("youtube-empty");
        let (x, y) = accessible_center(w, "Browse all", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(selected.take(), "All");
        Screen::set_youtube_browse(w, &rows[2..3], "Nature");
        capture("youtube-category");
        accessible_center(w, "Glowing Reefs", "Button");
        Screen::set_youtube_browse(w, &rows, "All");

        Screen::set_youtube_receiver_active(w, true);
        loading("cast-connecting");
        Screen::set_youtube_receiver_active(w, false);
        Screen::set_youtube_playback(w, true, Image::default(), "Pond birds", "", "", "", 0.0, false);
        loading("youtube-buffering");
        Screen::set_youtube_poster(w, rows[0].thumb.clone());
        loading("youtube-buffering-with-cached-poster");
        assert_eq!(w.get_youtube_frame().size().width, 0);
        accessible_center(w, "Stop YouTube", "Button");
        let frame = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(32, 18));
        Screen::set_youtube_up_next(w, std::slice::from_ref(&next));
        Screen::set_youtube_playback(w, true, frame, "Pond birds", "", "", "", 0.0, true);
        let paused = w.window().take_snapshot().expect("first decoded frame");
        assert_eq!(
            gold_mark_pixels(&paused),
            0,
            "the first decoded frame must remove the loading duck"
        );
        Screen::set_youtube_playback(
            w, true, rows[1].thumb.clone(), &rows[1].title, &rows[1].channel, "02:42", "06:42", 0.40, true,
        );
        capture("youtube-paused");
        let actions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let events = actions.clone();
        Screen::on_youtube_toggle_play(w, move || events.borrow_mut().push("resume"));
        let events = actions.clone();
        Screen::on_youtube_toggle_audio_only(w, move || events.borrow_mut().push("listen"));
        accessible_center(w, "Up next", "Button");
        for name in ["Resume", "Listen only", "More controls"] {
            let (x, y) = accessible_center(w, name, "Button");
            lane_b_dispatch_tap(w.window(), x, y);
        }
        assert_eq!(actions.take(), ["resume", "listen"]);
        capture("youtube-playlist-icon");
        accessible_center(w, "Captions off", "Button");
        accessible_center(w, "Previous video", "Button");
        let (x, y) = accessible_center(w, "Cast", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        accessible_center(w, "Fixture display", "Text");
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el| {
            el["label"].as_str().is_some_and(|label| label.contains("Cast from YouTube app"))
        }));
        let (x, y) = accessible_center(w, "Done", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        let (x, y) = accessible_center(w, "Up next", "Button");
        assert!(x < width as f32 / 4.0 && y > height as f32 / 2.0);
        lane_b_dispatch_tap(w.window(), x, y);
        capture("youtube-playlist-open");
        accessible_center(w, "Morning chorus", "Button");
        Screen::set_youtube_playback(w, false, Image::default(), "", "", "", "", 0.0, false);

        Screen::set_page(w, "airplay");
        w.set_quack_airplay_status("Connecting".into());
        loading("airplay-connecting");
        w.set_quack_airplay_status("HLS ready".into());
        Screen::set_music(w, Some(&MusicView::default()));
        Screen::set_music_cover(w, None, false);
        loading("music-connecting");
        Screen::set_music(w, None);
        Screen::set_mirror(w, true, "Tablet", 1280, 800);
        Screen::set_page(w, "mirror");
        loading("screenshare-connecting");
        Screen::set_mirror(w, false, "", 0, 0);

        Screen::set_page(w, "home-app");
        Screen::set_home_presence(w, None, "connecting");
        Screen::set_ha_configured(w, true);
        loading("home-assistant-connecting");
        w.casa_set_visible(true);
        w.casa_set_status("loading", 0.0, "");
        loading("casa-loading");
        w.casa_set_visible(false);
        Screen::set_page(w, "cameras");
        Screen::set_camera_wall(w, &CameraWallView {
            tiles: vec![CameraWallTile {
                id: "entry".into(), name: "Entry".into(), status: CameraStatus::Connecting,
                frame: None, has_audio: false, unmuted: false, retry_seconds: 0,
            }],
            choices: vec![], presets: vec![], layout: 1, constant_monitor: false,
        });
        loading("camera-connecting");
        Screen::set_page(w, "sounds-library");
        Screen::set_jobs(w, &[JobCardView {
            id: "sound".into(), kind: "sounds.create".into(), label: "Creating birdsong".into(),
            status: "running".into(), stage: "Generating audio".into(), progress: 0.5,
            action_label: String::new(), error: String::new(),
        }]);
        loading("sounds-generating");
        Screen::set_jobs(w, &[]);
    }
}

#[test]
fn home_voice_media_tile_and_flip_clock_morph_in_both_orientations() {
    use quack::ui::TimerLineView;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless framebuffer");
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_clock(w, "07:24");
    Screen::set_clock_face(w, "flip");
    Screen::set_date(w, "Monday 7 December");
    Screen::set_weather(w, Some(("partlycloudy", "Partly cloudy", "22°")));
    Screen::set_ha_configured(w, true);
    Screen::set_home_tiles(
        w,
        &["Kitchen", "Office"].map(|name| HomeTileView {
            id: format!("light.{}", name.to_lowercase()),
            name: name.into(),
            kind: "light".into(),
            available: true,
            on: name == "Kitchen",
            ..Default::default()
        }),
    );

    let photos = repo_root().join("crates/spike-ui/fixtures/sounds");
    let yt_dir = repo_root().join("crates/spike-ui/fixtures/youtube");
    let music_toggles = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let music_nexts = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let yt_toggles = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let yt_nexts = std::rc::Rc::new(std::cell::Cell::new(0usize));
    {
        let c = std::rc::Rc::clone(&music_toggles);
        w.on_music_toggle(move || c.set(c.get() + 1));
    }
    {
        let c = std::rc::Rc::clone(&music_nexts);
        w.on_music_next(move || c.set(c.get() + 1));
    }
    {
        let c = std::rc::Rc::clone(&yt_toggles);
        w.on_youtube_toggle_play(move || c.set(c.get() + 1));
    }
    {
        let c = std::rc::Rc::clone(&yt_nexts);
        w.on_youtube_next_video(move || c.set(c.get() + 1));
    }

    let timers = [
        TimerLineView {
            id: "pasta".into(),
            name: "Pasta".into(),
            detail: String::new(),
            left: "08:15".into(),
            remaining: 0.55,
            paused: false,
        },
        TimerLineView {
            id: "cookies".into(),
            name: "Cookies".into(),
            detail: String::new(),
            left: "14:20".into(),
            remaining: 0.80,
            paused: false,
        },
    ];

    let tap_button = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };

    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        prepared
            .fb_window()
            .unwrap()
            .set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| {
            slint::platform::update_timers_and_animations();
            render_and_save_at_size(w, &out, &format!("fx-{label}-{name}.png"), (width, height))
        };

        // 1. Idle Home: clean orange Voice bar with zero static waveform dots.
        Screen::set_page(w, "home");
        Screen::set_state(w, "home");
        Screen::set_clock_standby(w, false);
        Screen::set_standby_debug_t(w, -1.0);
        Screen::set_quack_timer_rows(w, &[]);
        Screen::set_music(w, None);
        Screen::set_youtube_receiver_active(w, false);
        let idle = capture("home-idle-clean");
        assert_bento_dock(&idle);
        assert_eq!(w.get_screen_options(), ["Home", "Voice", "Apps"]);
        // 2. A live turn covers both the bento Home and the expanded clock.
        Screen::set_wave(w, &tapered_wave(55, 0.78));
        for (phase, color) in [
            ("listening", [99, 215, 239]),
            ("thinking", [255, 218, 135]),
            ("speaking", [255, 129, 0]),
        ] {
            Screen::set_state(w, phase);
            let active = capture(&format!("home-voice-{phase}"));
            assert_eq!(w.get_qa_voice_bar_height(), 0.0);
            assert_fullscreen_voice(&active, color);
        }
        Screen::set_clock_standby(w, true);
        Screen::set_state(w, "listening");
        let standby_active = capture("standby-voice-listening");
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_rgb(&standby_active, 6, height as usize - 6, [99, 215, 239]);
        tap_button("Stop");
        Screen::set_clock_standby(w, false);
        Screen::set_state(w, "home");

        // 3. Dedicated Media tile solo (Music), solo (YouTube), and paired cleanly with 2 Timers.
        Screen::set_music(
            w,
            Some(&MusicView {
                title: "Midnight in the Greenhouse".into(),
                artist: "Nils Frahm".into(),
                source: "AirPlay".into(),
                ..Default::default()
            }),
        );
        Screen::set_music_cover(
            w,
            Some(load_fullbleed_png(&photos.join("mallard-duck.png"))),
            false,
        );
        capture("home-media-music");
        let mt_before = music_toggles.get();
        let mn_before = music_nexts.get();
        tap_button("Pause media");
        tap_button("Next media");
        assert_eq!(music_toggles.get(), mt_before + 1);
        assert_eq!(music_nexts.get(), mn_before + 1);

        Screen::set_quack_timer_rows(w, &timers);
        let before_voice = capture("home-timer-and-media");
        accessible_center(w, "Pause", "Button");
        let (pause_x, pause_y) = accessible_center(w, "Pause media", "Button");
        Screen::set_state(w, "listening");
        let listening = capture("home-timer-media-listening");
        assert_fullscreen_voice(&listening, [99, 215, 239]);
        lane_b_dispatch_tap(w.window(), pause_x, pause_y);
        assert_eq!(music_toggles.get(), mt_before + 1, "tap leaked through voice to media");
        tap_button("Stop");
        Screen::set_state(w, "home");
        let restored = capture("home-timer-media-restored");
        assert!(before_voice.as_bytes() == restored.as_bytes(), "Home changed during voice");
        let mut urgent = timers.clone();
        urgent[1].left = "00:10".into();
        Screen::set_quack_timer_rows(w, &urgent);
        let urgent_frame = capture("home-urgent-and-media");
        accessible_center(w, "Cookies  +1", "Text");
        let (x, y) = accessible_center(w, "Open Timers", "Button");
        assert_rgb(&urgent_frame, x as usize - 60, y as usize, [255, 218, 135]);
        tap_button("Open Timers");
        assert_eq!(Screen::get_page(w), "timers");
        Screen::set_page(w, "home");

        Screen::set_quack_timer_rows(w, &[]);
        Screen::set_music(w, None);
        Screen::set_youtube_receiver_active(w, true);
        Screen::set_youtube_playback(
            w,
            true,
            load_rgba_png(&yt_dir.join("pond-morning.png")),
            "Pond birds at dawn",
            "Field notes",
            "01:10",
            "04:20",
            0.27,
            false,
        );
        capture("home-media-youtube");
        let yt_before = yt_toggles.get();
        let yn_before = yt_nexts.get();
        tap_button("Pause media");
        tap_button("Next media");
        assert_eq!(yt_toggles.get(), yt_before + 1);
        assert_eq!(yt_nexts.get(), yn_before + 1);

        Screen::set_youtube_playback(w, false, Image::default(), "", "", "", "", 0.0, false);
        Screen::set_youtube_receiver_active(w, false);

        // 4. Rethought 2-phase Flip Clock morph keyframes from Home tile (0.0) to Standby (1.0).
        Screen::set_quack_timer_rows(w, &timers);
        for (tag, t) in [
            ("t000", 0.0_f32),
            ("t025", 0.25),
            ("t050", 0.50),
            ("t075", 0.75),
            ("t100", 1.0),
        ] {
            Screen::set_standby_debug_t(w, t);
            let morph_img = capture(&format!("flip-morph-{tag}"));
            if (t - 1.0).abs() < 0.01 {
                assert!(
                    count_bright_pixels(
                        &morph_img,
                        40,
                        120,
                        width as usize - 40,
                        height as usize - 140,
                        160
                    ) > 10_000,
                    "full-screen flip digits must stay bright ({label})"
                );
            }
        }
        Screen::set_standby_debug_t(w, -1.0);
    }
}

#[test]
fn youtube_playing_preserves_16_9_aspect_in_portrait_and_landscape() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless framebuffer");
    let w = &prepared.screen;
    let out = std::env::var_os("QUACK_UI_QA_OUT")
        .or_else(|| std::env::var_os("QUACK_UI_QA_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| qa_output_dir(&repo_root()));
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_page(w, "youtube");
    Screen::set_youtube_receiver_available(w, true, true);

    // 16:9 test frame with bright cyan left edge, warm yellow center, and bright magenta right edge
    // so any cover-crop zooming in Portrait immediately loses the outer stripes.
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(1280, 720);
    for (idx, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let x = idx % 1280;
        *px = if x < 100 {
            Rgba8Pixel { r: 40, g: 220, b: 230, a: 255 }
        } else if x >= 1180 {
            Rgba8Pixel { r: 230, g: 60, b: 210, a: 255 }
        } else {
            Rgba8Pixel { r: 230, g: 170, b: 50, a: 255 }
        };
    }
    let frame = Image::from_rgba8(buf);
    w.set_youtube_playback(
        true,
        frame,
        "16:9 Aspect Test Video",
        "Channel · 720p",
        "01:00",
        "03:00",
        0.33,
        false,
    );

    // Portrait (800x1280): 16:9 fits cleanly at 800x450 (y=415..865) with black letterbox bands.
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(800, 1280));
    slint::platform::update_timers_and_animations();
    let port = render_and_save_at_size(w, &out, "youtube-16x9-portrait.png", (800, 1280));
    let top_bar = pixel_at(&port, 400, 220);
    let bot_bar = pixel_at(&port, 400, 960);
    assert!(
        top_bar.r < 12 && top_bar.g < 12 && top_bar.b < 12,
        "Portrait top letterbox must stay black, got {top_bar:?}"
    );
    assert!(
        bot_bar.r < 12 && bot_bar.g < 12 && bot_bar.b < 12,
        "Portrait bottom letterbox must stay black, got {bot_bar:?}"
    );
    let p_left = pixel_at(&port, 20, 640);
    let p_mid = pixel_at(&port, 400, 640);
    let p_right = pixel_at(&port, 780, 640);
    assert!(
        p_left.b > 150 && p_left.g > 150 && p_left.r < 100,
        "Portrait left 16:9 edge must remain uncropped cyan, got {p_left:?}"
    );
    assert!(
        p_mid.r > 150 && p_mid.g > 110 && p_mid.b < 100,
        "Portrait center must stay warm yellow, got {p_mid:?}"
    );
    assert!(
        p_right.r > 150 && p_right.b > 140 && p_right.g < 120,
        "Portrait right 16:9 edge must remain uncropped magenta, got {p_right:?}"
    );

    // Landscape (1280x800): full width preserved with clean 40px letterbox.
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(1280, 800));
    slint::platform::update_timers_and_animations();
    let land = render_and_save_at_size(w, &out, "youtube-16x9-landscape.png", (1280, 800));
    let l_left = pixel_at(&land, 20, 400);
    let l_mid = pixel_at(&land, 640, 400);
    let l_right = pixel_at(&land, 1260, 400);
    assert!(
        l_left.b > 150 && l_left.g > 150 && l_left.r < 100,
        "Landscape left 16:9 edge must remain cyan, got {l_left:?}"
    );
    assert!(
        l_mid.r > 150 && l_mid.g > 110 && l_mid.b < 100,
        "Landscape center must stay warm yellow, got {l_mid:?}"
    );
    assert!(
        l_right.r > 150 && l_right.b > 140 && l_right.g < 120,
        "Landscape right 16:9 edge must remain magenta, got {l_right:?}"
    );
    w.set_youtube_playback(false, Image::default(), "", "", "00:00", "00:00", 0.0, false);
}

#[test]
fn home_fullscreen_voice_exposes_false_wake_and_live_undo_and_gates_media_controls() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless framebuffer");
    let w = &prepared.screen;
    let out = std::env::var_os("QUACK_UI_QA_OUT")
        .or_else(|| std::env::var_os("QUACK_UI_QA_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| qa_output_dir(&repo_root()));
    std::fs::create_dir_all(&out).unwrap();

    Screen::set_still(w, true);
    Screen::set_quack_voice_configured(w, true);
    Screen::set_ha_configured(w, true);
    Screen::set_weather(w, Some(("partlycloudy", "Partly cloudy", "22°")));
    Screen::set_home_tiles(
        w,
        &[HomeTileView {
            id: "light.kitchen".into(),
            name: "Kitchen".into(),
            kind: "light".into(),
            available: true,
            on: true,
            ..Default::default()
        }],
    );

    let false_wakes = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let undos = std::rc::Rc::new(std::cell::Cell::new(0usize));
    {
        let c = std::rc::Rc::clone(&false_wakes);
        Screen::on_false_wake_clicked(w, move || c.set(c.get() + 1));
    }
    {
        let c = std::rc::Rc::clone(&undos);
        Screen::on_voice_tool_undo(w, move || c.set(c.get() + 1));
    }

    let has_button = |label: &str| {
        let (tree, _) = w.qa_ui_tree();
        tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|el| el["label"] == label && el["role"] == "Button" && el["enabled"] != false)
    };
    let tap_button = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };

    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        prepared
            .fb_window()
            .unwrap()
            .set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| {
            slint::platform::update_timers_and_animations();
            render_and_save_at_size(w, &out, &format!("fx-{label}-{name}.png"), (width, height))
        };

        Screen::set_page(w, "home");
        Screen::set_clock_standby(w, false);
        Screen::set_standby_debug_t(w, -1.0);
        Screen::set_quack_timer_rows(w, &[]);
        Screen::set_music(w, None);
        Screen::set_youtube_receiver_active(w, false);

        // 1. False wake remains reachable while listening on Home.
        w.set_voice_tool_pill("", true, false);
        Screen::set_state(w, "listening");
        w.set_false_wake_shown(true);
        let fw_img = capture("home-voice-false-wake");
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_fullscreen_voice(&fw_img, [99, 215, 239]);
        assert!(has_button("False wake"), "False wake missing on Full Voice Display ({label})");
        assert!(has_button("Stop"), "Stop missing alongside False wake ({label})");
        let fw_before = false_wakes.get();
        tap_button("False wake");
        assert_eq!(false_wakes.get(), fw_before + 1);

        let english_words = w.get_t();
        for text in ["Fausse activation", ""] {
            let mut words = english_words.clone();
            words.false_wake = text.into();
            w.set_t(words);
            w.set_ui_lang("ru".into());
            let expected = if text.is_empty() { "Ложное срабатывание" } else { text };
            assert!(has_button(expected), "localized false wake missing on {label}");
            assert!(!has_button("False wake"));
            tap_button(expected);
        }
        assert_eq!(false_wakes.get(), fw_before + 3);
        w.set_ui_lang("en".into());
        w.set_t(english_words.clone());

        // 1b. False wake also renders cleanly on the bottom voice bar in Settings
        // in both landscape and portrait, including the long Russian label without overlapping Stop.
        Screen::set_page(w, "settings");
        Screen::set_state(w, "listening");
        w.set_voice_tool_text("".into());
        w.set_false_wake_shown(true);
        let bar_en_img = capture("bar-voice-false-wake-en");
        assert!(
            (w.get_qa_voice_bar_height() - 112.0).abs() <= 0.5,
            "docked voice bar must be 112px tall ({label})"
        );
        assert_rgb(&bar_en_img, 22, bar_en_img.height() as usize - 56, [99, 215, 239]);
        assert!(has_button("False wake"), "False wake missing on docked voice bar ({label})");
        assert!(has_button("Stop"), "Stop missing alongside False wake on docked voice bar ({label})");
        // The bar reuses its trailing button. A replacement must get a fresh tap.
        let before = undos.get();
        refresh_during_press(w, "False wake", "Button", || {
            w.set_voice_tool_pill("Kitchen light · On", true, true);
        });
        assert_eq!(false_wakes.get(), fw_before + 3);
        assert_eq!(undos.get(), before, "False wake turned into Undo on release");
        refresh_during_press(w, "Undo", "Button", || {
            w.set_voice_tool_pill("Bedroom light · Off", true, true);
        });
        assert_eq!(undos.get(), before, "Undo followed a different action in Settings");
        tap_button("Undo");
        assert_eq!(undos.get(), before + 1);
        w.set_voice_tool_pill("", true, false);
        tap_button("False wake");
        assert_eq!(false_wakes.get(), fw_before + 4);

        let mut empty_fw_words = english_words.clone();
        empty_fw_words.false_wake = "".into();
        w.set_t(empty_fw_words);
        w.set_ui_lang("ru".into());
        let _bar_ru_img = capture("bar-voice-false-wake-ru");
        let (bar_tree, _) = w.qa_ui_tree();
        let bar_els = bar_tree["elements"].as_array().unwrap();
        let fw_el = bar_els
            .iter()
            .find(|el| el["label"] == "Ложное срабатывание" && el["role"] == "Button")
            .expect("docked voice bar must fall back to localized Russian False wake label");
        let stop_el = bar_els
            .iter()
            .find(|el| el["label"] == "Stop" && el["role"] == "Button")
            .expect("Stop button missing on docked voice bar (ru)");
        let fw_b = fw_el["bounds"].as_array().unwrap();
        let stop_b = stop_el["bounds"].as_array().unwrap();
        let fw_right = fw_b[0].as_f64().unwrap() + fw_b[2].as_f64().unwrap();
        let stop_left = stop_b[0].as_f64().unwrap();
        assert!(
            fw_right + 12.0 <= stop_left,
            "Russian False wake key (right={fw_right:.1}) overlaps Stop (left={stop_left:.1}) on {label}"
        );
        tap_button("Ложное срабатывание");
        assert_eq!(false_wakes.get(), fw_before + 5);
        w.set_ui_lang("en".into());
        w.set_t(english_words);
        Screen::set_page(w, "home");

        // 2. Actions and Undo remain available on the full-screen reply.
        w.set_false_wake_shown(false);
        Screen::set_state(w, "speaking");
        w.set_voice_tool_pill("Kitchen light · On", true, true);
        let undo_img = capture("home-voice-live-undo");
        assert_eq!(w.get_qa_voice_bar_height(), 0.0);
        assert_fullscreen_voice(&undo_img, [255, 129, 0]);
        assert!(
            w.get_qa_voice_tool_pill_visible(),
            "qa_voice_tool_pill_visible must be true during Full Voice Undo ({label})"
        );
        assert!(has_button("Undo"), "Undo missing during active Full Voice reply ({label})");
        assert!(has_button("Stop"), "Stop missing alongside Full Voice Undo ({label})");
        // Exercise the same outcome during the reply, on the Home dock and
        // as a floating confirmation after leaving Home.
        for (page, state) in [("home", "speaking"), ("home", "home"), ("settings", "home")] {
            Screen::set_page(w, page);
            Screen::set_state(w, state);
            w.set_voice_tool_pill("Kitchen light · On", true, true);
            let before = undos.get();
            refresh_during_press(w, "Undo", "Button", || {
                w.set_voice_tool_pill("Bedroom light · Off", true, true);
            });
            assert_eq!(undos.get(), before, "{page} {state} undid the replacement action");
            refresh_during_press(w, "Undo", "Button", || {
                w.set_voice_tool_pill("Bedroom light · Off", true, true);
            });
            assert_eq!(undos.get(), before + 1, "{page} {state} dropped a valid tap");
            w.set_voice_tool_pill("", true, false);
        }
        Screen::set_page(w, "home");

        // 3. HomeMediaCard hides Pause/Next when music_control_target == "" and restores them on "airplay".
        Screen::set_music(
            w,
            Some(&MusicView {
                title: "Spotify Jam".into(),
                artist: "Artist".into(),
                source: "Spotify Connect".into(),
                ..Default::default()
            }),
        );
        w.set_music_control_target("".into());
        capture("home-media-nocontrol");
        assert!(!has_button("Pause media"), "Pause media must hide when target is empty ({label})");
        assert!(!has_button("Next media"), "Next media must hide when target is empty ({label})");
        assert!(has_button("Open media player"), "Open button must remain reachable ({label})");

        w.set_music_control_target("airplay".into());
        slint::platform::update_timers_and_animations();
        assert!(has_button("Pause media"), "Pause media must appear for controllable target ({label})");
        assert!(has_button("Next media"), "Next media must appear for controllable target ({label})");
        Screen::set_music(w, None);
    }

    // 4. Clearing YouTube frame resets stale pixels even when the next video shares the same title.
    let mut px = SharedPixelBuffer::<Rgba8Pixel>::new(32, 18);
    px.make_mut_slice().fill(Rgba8Pixel { r: 220, g: 110, b: 40, a: 255 });
    w.set_youtube_playback(true, Image::from_rgba8(px), "Same Title", "Channel A", "00:05", "01:00", 0.08, false);
    assert_eq!(w.get_youtube_frame().size().width, 32);
    Screen::clear_youtube_frame(w);
    w.set_youtube_playback(true, Image::default(), "Same Title", "Channel B", "00:00", "01:00", 0.0, false);
    assert_eq!(w.get_youtube_frame().size().width, 0);
}

#[test]
fn home_receipt_close_leaves_music_and_youtube_playing() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    Screen::set_still(w, true);
    let stops = std::rc::Rc::new(std::cell::Cell::new(0));
    let closed = std::rc::Rc::new(std::cell::Cell::new(0));
    let stop_calls = stops.clone();
    Screen::on_stop_clicked(w, move |_| stop_calls.set(stop_calls.get() + 1));
    let close_calls = closed.clone();
    Screen::on_close_receipt(w, move || close_calls.set(close_calls.get() + 1));

    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        for music in [true, false] {
            Screen::set_page(w, "home");
            Screen::set_clock_standby(w, false);
            Screen::set_music(w, music.then_some(&MusicView::default()));
            Screen::set_youtube_receiver_active(w, !music);
            Screen::set_youtube_playback(
                w, !music, Image::default(), "Fixture video", "", "", "", 0.0, false,
            );
            Screen::set_state(w, "speaking");
            w.set_voice_tool_pill("Light is on", true, true);
            Screen::set_state(w, "home");
            assert!(w.get_qa_voice_tool_pill_visible());
            let (x, y) = accessible_center(w, "Close", "Button");
            let previous_closes = closed.get();
            lane_b_dispatch_tap(w.window(), x, y);
            assert!(!w.get_qa_voice_tool_pill_visible());
            assert_eq!(closed.get(), previous_closes + 1);
            w.set_voice_tool_pill("Light is on", true, true);
            assert!(
                !w.get_qa_voice_tool_pill_visible(),
                "redundant projection tick must not re-show dismissed receipt"
            );
            assert_eq!(stops.get(), 0, "closing a receipt must never dispatch global Stop");
            assert_eq!(w.get_music_playing(), music);
            assert_eq!(w.get_youtube_playing(), !music);
            w.set_voice_tool_pill("", true, false);
        }
    }
}

#[test]
fn brightness_hud_and_screensaver_empty_caption_render_landscape_and_portrait() {
    use quack::ui::ScreensaverSlideSlotView;
    use std::cell::RefCell;
    use std::rc::Rc;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    w.set_still(true);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    Screen::set_clock(w, "07:24");
    Screen::set_date(w, "Tue, Dec 8");
    Screen::set_clock_face(w, "flip");

    let drag_events: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
    let bright_events: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let drag_cb = drag_events.clone();
    Screen::on_brightness_hud_drag_changed(w, move |dragging| drag_cb.borrow_mut().push(dragging));
    let bright_cb = bright_events.clone();
    Screen::on_brightness_hud_changed(w, move |pct| bright_cb.borrow_mut().push(pct));

    // 1. BrightnessHud solo -> 70px inset, qa-transitions-settled == true, mutually exclusive with VolumeHud.
    Screen::set_volume_shown(w, false);
    Screen::set_brightness_hud(w, 75);
    Screen::set_brightness_shown(w, true);
    let _ = w.window().take_snapshot().expect("brightness solo snap");
    assert!(
        (Screen::get_qa_brightness_hud_inset(w) - 70.0).abs() < 0.5,
        "solo BrightnessHud inset must be 70px, got {}",
        Screen::get_qa_brightness_hud_inset(w)
    );
    assert!(
        (Screen::get_qa_top_push_inset(w) - 70.0).abs() < 0.5,
        "solo top-push-inset must equal BrightnessHud inset (70px), got {}",
        Screen::get_qa_top_push_inset(w)
    );
    assert!(w.get_qa_transitions_settled());

    // Save Landscape & Portrait captures for direct visual inspection.
    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        fb.set_size(slint::PhysicalSize::new(width, height));
        let _ = w.window().take_snapshot().expect("brightness hud render");
        save_png(w, &out.join(format!("brightness-hud-{label}.png")))
            .expect("save brightness hud png");
    }
    fb.set_size(slint::PhysicalSize::new(1280, 800));

    // 2. Settings reserves 64px for brightness above and 112px for voice below.
    Screen::set_page(w, "quack-settings");
    Screen::set_state(w, "listening");
    let _ = w.window().take_snapshot().expect("brightness stacked snap");
    assert!(
        (Screen::get_qa_brightness_hud_inset(w) - 64.0).abs() < 0.5,
        "stacked BrightnessHud inset must compact to 64px, got {}",
        Screen::get_qa_brightness_hud_inset(w)
    );
    assert_eq!(Screen::get_qa_top_push_inset(w), 64.0);
    assert_eq!(w.get_qa_voice_bar_height(), 112.0);
    assert!(accessible_center(w, "Voice bar", "Button").1 > 700.0);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");

    // 3. Mutual exclusion in Slint: showing VolumeHud suppresses BrightnessHud cleanly.
    Screen::set_volume_hud(w, 55, false);
    Screen::set_volume_shown(w, true);
    let _ = w.window().take_snapshot().expect("mutual exclusion snap");
    assert!(Screen::get_qa_volume_hud_inset(w) >= 69.5);
    assert!(Screen::get_qa_brightness_hud_inset(w) <= 0.5);
    assert!((Screen::get_qa_top_push_inset(w) - 70.0).abs() < 0.5);
    Screen::set_volume_shown(w, false);

    // 4. Pointer-drag rescue on BrightnessHud: holding slider overrides `brightness-shown = false`.
    Screen::set_brightness_shown(w, true);
    let _ = w.window().take_snapshot().expect("brightness pre-drag snap");
    w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed {
        position: slint::LogicalPosition::new(600.0, 35.0),
        button: slint::platform::PointerEventButton::Left,
    });
    assert!(Screen::get_qa_brightness_hud_dragging(w));
    assert_eq!(*drag_events.borrow(), vec![true]);
    Screen::set_brightness_shown(w, false);
    let _ = w.window().take_snapshot().expect("brightness held-drag snap");
    assert!(Screen::get_qa_brightness_hud_inset(w) >= 69.5);
    w.window().dispatch_event(slint::platform::WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(960.0, 35.0),
    });
    assert!(
        bright_events.borrow().last().copied().unwrap_or(0) > 70,
        "dragging right along BrightnessHud track must increase brightness, got {:?}",
        *bright_events.borrow()
    );
    w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
        position: slint::LogicalPosition::new(960.0, 35.0),
        button: slint::platform::PointerEventButton::Left,
    });
    assert!(!Screen::get_qa_brightness_hud_dragging(w));
    let _ = w.window().take_snapshot().expect("brightness post-release snap");
    assert!(Screen::get_qa_brightness_hud_inset(w) <= 0.5);
    assert!(w.get_qa_transitions_settled());

    // 5. Screensaver with empty caption + coarse location renders cleanly in Landscape & Portrait.
    let mut photo_buf = SharedPixelBuffer::<Rgba8Pixel>::new(64, 48);
    for (i, px) in photo_buf.make_mut_slice().iter_mut().enumerate() {
        let y = (i / 64) as u8;
        *px = Rgba8Pixel {
            r: 40u8.saturating_add(y * 2),
            g: 90u8.saturating_add(y),
            b: 145,
            a: 255,
        };
    }
    let slot = ScreensaverSlideSlotView {
        image: Image::from_rgba8(photo_buf),
        image_secondary: Image::default(),
        diptych: false,
        caption: String::new(),
        album_label: "Tel Aviv · Nov 2024".into(),
        memory_badge: String::new(),
        start_scale: 1.01,
        end_scale: 1.01,
        start_x: 0.0,
        end_x: 0.0,
        start_y: 0.0,
        end_y: 0.0,
        ..Default::default()
    };
    Screen::set_screensaver_settings(
        w, true, "iPhone Photos · 18s", true, true, "memories", 18, 60, "shuffle", false, 18_000,
    );
    Screen::set_screensaver_slot(w, 0, &slot);
    Screen::set_screensaver_active_slot(w, 0);
    Screen::set_screensaver_active(w, true);
    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        fb.set_size(slint::PhysicalSize::new(width, height));
        let _ = w.window().take_snapshot().expect("screensaver empty caption render");
        save_png(w, &out.join(format!("screensaver-empty-caption-{label}.png")))
            .expect("save screensaver empty caption png");
    }
    Screen::set_screensaver_active(w, false);
}

#[test]
fn screensaver_follows_finger_then_hands_off_without_a_second_fade() {
    use quack::ui::{NeighborDir, ScreensaverSlideSlotView};
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    use std::rc::Rc;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    Screen::set_night(w, false, "", false);
    Screen::set_screensaver_settings(
        w, true, "Enabled", false, false, "classic", 18, 60, "shuffle", false, 18_000,
    );
    let solid = |[r, g, b]: [u8; 3]| {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(64, 64);
        pixels.make_mut_slice().fill(Rgba8Pixel { r, g, b, a: 255 });
        ScreensaverSlideSlotView { image: Image::from_rgba8(pixels), ..Default::default() }
    };
    let red = [200, 24, 32];
    let green = [24, 200, 32];
    let blue = [32, 24, 200];
    let nav = Rc::new(Cell::new(0));
    let next = nav.clone();
    Screen::on_quack_screensaver_next(w, move || next.set(next.get() + 1));
    let prev = nav.clone();
    Screen::on_quack_screensaver_prev(w, move || prev.set(prev.get() - 1));
    for (width, height) in [(1280u32, 800u32), (800, 1280)] {
        w.set_still(true);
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
        let button = PointerEventButton::Left;
        let drag = |dx: f32| {
            let position = LogicalPosition::new(x, y);
            w.window().dispatch_event(WindowEvent::PointerMoved { position });
            w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            let position = LogicalPosition::new(x + dx, y);
            w.window().dispatch_event(WindowEvent::PointerMoved { position });
            slint::platform::update_timers_and_animations();
            assert!(w.get_quack_screensaver_browsing());
            assert!(!w.get_qa_transitions_settled());
            w.window().take_snapshot().unwrap()
        };
        let release = |dx: f32| {
            w.window().dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x + dx, y), button,
            });
            slint::platform::update_timers_and_animations();
        };
        // At a boundary, a 64px pull exposes only 16px of backdrop.
        Screen::set_screensaver_neighbor_slot(w, NeighborDir::Prev, &Default::default());
        let boundary = drag(64.0);
        assert_rgb(&boundary, 12, y as usize, [0, 0, 0]);
        assert_rgb(&boundary, 20, y as usize, red);
        release(64.0);
        assert_eq!(nav.get(), 0);
        Screen::set_screensaver_neighbor_slot(w, NeighborDir::Prev, &solid(blue));
        // Under threshold, the exposed strip returns home without issuing navigation.
        let frame = drag(64.0);
        assert_rgb(&frame, 62, y as usize, blue);
        assert_rgb(&frame, 66, y as usize, red);
        release(64.0);
        assert_eq!(nav.get(), 0);
        assert!(!w.get_quack_screensaver_browsing());

        w.set_still(false);
        let distance = width / 4;
        let frame = drag(-(distance as f32));
        let seam = (width - distance) as usize;
        assert_rgb(&frame, seam - 2, y as usize, red);
        assert_rgb(&frame, seam + 2, y as usize, green);
        release(-2.0); // ThinkSmart release jumps back to the press point.
        assert_eq!(nav.get(), 1, "navigation dispatches on lift so N+2 prefetches during glide");
        assert!(w.get_quack_screensaver_gliding() && w.get_quack_screensaver_browsing());
        let _ = w.window().take_snapshot().unwrap();
        std::thread::sleep(Duration::from_millis(180));
        slint::platform::update_timers_and_animations();
        assert!(!w.get_quack_screensaver_gliding() && w.get_quack_screensaver_committing());
        assert_rgb(&w.window().take_snapshot().unwrap(), 20, y as usize, green);
        Screen::set_screensaver_slot(w, 1, &solid(green));
        Screen::set_screensaver_active_slot(w, 1);
        Screen::set_screensaver_slide_gen(w, w.get_quack_screensaver_slide_gen() + 1);
        slint::platform::update_timers_and_animations();
        assert!(!w.get_quack_screensaver_browsing());
        let committed = w.window().take_snapshot().unwrap();
        for sample in [20, width as usize / 2, width as usize - 20] {
            assert_rgb(&committed, sample, y as usize, green);
        }

        w.set_still(true);
        let frame = drag(distance as f32);
        assert_rgb(&frame, distance as usize - 2, y as usize, blue);
        assert_rgb(&frame, distance as usize + 2, y as usize, green);
        release(distance as f32);
        assert_eq!(nav.get(), 0, "reduced motion commits Previous immediately");
        Screen::set_screensaver_active(w, false);
        Screen::clear_screensaver_slots(w);
        slint::platform::update_timers_and_animations();
        assert_eq!(w.get_quack_screensaver_slot_prev().image.size().width, 0);
        assert_eq!(w.get_quack_screensaver_slot_next().image.size().width, 0);
    }
}

#[test]
fn screensaver_albums_preview_and_link_are_private_and_local() {
    use quack::ui::ScreensaverAlbumView;
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let fixture = repo_root().join("crates/spike-ui/fixtures/youtube");
    let albums = [
        ScreensaverAlbumView {
            id: "pond".into(), label: "Pond life".into(), selected: true,
            status: "Ready".into(), photo_count: 4, removable: false,
            cover: load_rgba_png(&fixture.join("pond-morning.png")),
        },
        ScreensaverAlbumView {
            id: "ocean".into(), label: "Coral reefs".into(), selected: true,
            status: "Ready".into(), photo_count: 3, removable: true,
            cover: load_rgba_png(&fixture.join("deep-ocean.png")),
        },
    ];
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let calls = events.clone();
    Screen::on_quack_screensaver_start_qr_link(w, move || calls.borrow_mut().push("link"));
    let calls = events.clone();
    Screen::on_quack_screensaver_stop_qr_link(w, move || calls.borrow_mut().push("close"));
    let calls = events.clone();
    Screen::on_quack_screensaver_restore_hidden(w, move || calls.borrow_mut().push("restore"));
    let calls = events.clone();
    Screen::on_quack_screensaver_open_setup(w, move || calls.borrow_mut().push("setup"));
    let calls = events.clone();
    Screen::on_quack_screensaver_album_removed(w, move |id| {
        assert_eq!(id, "ocean");
        calls.borrow_mut().push("remove");
    });
    let tap = |name: &str| {
        let (tree, _) = w.qa_ui_tree();
        let found = tree["elements"].as_array().unwrap().iter().rev()
            .find(|el| el["role"] == "Button" && el["label"] == name && el["enabled"] != false)
            .unwrap_or_else(|| panic!("missing photo action {name}"));
        lane_b_dispatch_tap(w.window(), found["center"][0].as_f64().unwrap() as f32,
            found["center"][1].as_f64().unwrap() as f32);
    };
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    Screen::set_still(w, true);
    Screen::set_clock(w, "07:24");
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("slideshow-{orientation}-{name}.png"), size,
        );
        Screen::set_screensaver_settings(w, true, "", true, true, "memories", 18, 60, "shuffle", false, 18_000);
        Screen::set_screensaver_hidden_count(w, 0);
        Screen::set_screensaver_albums(w, &[]);
        Screen::set_screensaver_active(w, true);
        capture("none");
        tap("Open settings");
        assert_eq!(events.take(), ["setup"]);
        Screen::set_screensaver_active(w, false);
        Screen::set_screensaver_setup_open(w, true);
        capture("start");
        tap("Add album");
        capture("link");
        assert!(!w.get_quack_screensaver_qr_open());
        assert!(events.borrow().is_empty(), "phone instructions must not start a browser session");
        tap("Show browser QR");
        assert!(w.get_quack_screensaver_qr_open());
        capture("browser-wait");
        tap("Back to iPhone");
        assert!(!w.get_quack_screensaver_qr_open());
        tap("Show browser QR");
        tap("Done");
        assert_eq!(events.take(), ["link", "close", "link", "close"]);
        assert!(!w.get_quack_screensaver_qr_open());
        Screen::set_screensaver_albums(w, &albums);
        capture("albums");
        let (_, add_y) = accessible_center(w, "Add album", "Button");
        let (_, row_y) = accessible_center(w, "Pond life", "Button");
        assert!(add_y + 88.0 < row_y, "album actions must sit above the first cover");
        tap("Add album");
        tap("Done");
        tap("Slideshow");
        capture("auto");
        tap("Split");
        capture("split");
        tap("Back");
        Screen::set_screensaver_hidden_count(w, 3);
        capture("restore");
        tap("Restore all");
        tap("Remove Coral reefs");
        capture("confirm");
        tap("Cancel");
        assert_eq!(events.take(), ["restore"]);
        tap("Remove Coral reefs");
        tap("Remove album");
        assert_eq!(events.take(), ["remove"]);
        w.set_quack_focus_mode("sleep".into());
        capture("sleep");
        accessible_center(w, "Paused in Sleep", "Text");
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el|
            el["role"] == "Button" && el["label"] == "Preview"
        ));
        w.set_quack_focus_mode("off".into());
        Screen::set_screensaver_setup_open(w, false);
        slint::platform::update_timers_and_animations();
    }
}

#[test]
fn screensaver_setup_layout_and_display_options_landscape_and_portrait() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_state(w, "home");
    Screen::set_page(w, "home");
    Screen::set_night(w, false, "", false);
    let events = Rc::new(RefCell::new(Vec::<String>::new()));
    let layouts = events.clone();
    Screen::on_quack_screensaver_style_changed(w, move |style| layouts.borrow_mut().push(style));
    let clocks = events.clone();
    Screen::on_quack_screensaver_show_clock_changed(w, move |en| {
        clocks.borrow_mut().push(format!("clock={en}"));
    });
    let captions = events.clone();
    Screen::on_quack_screensaver_show_caption_changed(w, move |en| {
        captions.borrow_mut().push(format!("caption={en}"));
    });

    for (label, width, height) in [("landscape", 1280u32, 800u32), ("portrait", 800, 1280)] {
        w.set_still(true);
        fb.set_size(slint::PhysicalSize::new(width, height));
        Screen::set_screensaver_settings(
            w, true, "Enabled", true, true, "memories", 18, 60, "shuffle", false, 18_000,
        );
        Screen::set_screensaver_setup_open(w, true);
        slint::platform::update_timers_and_animations();
        let capture = |style: &str| {
            render_and_save_at_size(
                w, &out, &format!("screensaver-setup-{label}-{style}.png"), (width, height),
            );
        };
        capture("initial");
        let tap = |name: &str| {
            let (tree, _) = w.qa_ui_tree();
            let control = tree["elements"].as_array().unwrap().iter().rev()
                .find(|el| el["role"] == "Button" && el["label"] == name)
                .unwrap_or_else(|| panic!("{label} setup missing {name}"));
            let bounds = &control["bounds"];
            let top = bounds[1].as_f64().unwrap();
            assert!(top >= 0.0 && (name == "Back" || top >= 92.0)
                && top + bounds[3].as_f64().unwrap() <= f64::from(height) - 14.0, "offscreen {name}: {bounds}");
            lane_b_dispatch_tap(
                w.window(), control["center"][0].as_f64().unwrap() as f32,
                control["center"][1].as_f64().unwrap() as f32,
            );
        };
        tap("Slideshow");
        for (name, wire) in [("Single", "classic"), ("Split", "diptych"), ("Auto", "memories")] {
            tap(name);
            assert_eq!(w.get_quack_screensaver_style().as_str(), wire);
            capture(wire);
        }
        tap("Alternate");
        assert_eq!(w.get_quack_screensaver_mix_mode().as_str(), "alternate");
        tap("30s");
        assert_eq!(w.get_quack_screensaver_idle_seconds(), 30);
        tap("Manual");
        assert_eq!(w.get_quack_screensaver_idle_seconds(), 0);
        tap("60s");
        assert_eq!(w.get_quack_screensaver_slide_seconds(), 60);
        tap("Back");
        capture("changed");
        tap("Clock overlay");
        assert!(!w.get_quack_screensaver_show_clock());
        assert!(w.get_quack_screensaver_show_caption());
        tap("Caption & place");
        assert!(!w.get_quack_screensaver_show_caption());
        tap("Clock overlay");
        tap("Caption & place");
        assert!(w.get_quack_screensaver_show_clock() && w.get_quack_screensaver_show_caption());
        assert_eq!(events.take(), [
            "classic", "diptych", "memories", "clock=false", "caption=false", "clock=true", "caption=true",
        ]);
        w.set_still(false);
        slint::platform::update_timers_and_animations();
        Screen::set_screensaver_setup_open(w, false);
        let closing = w.window().take_snapshot().unwrap();
        std::thread::sleep(Duration::from_millis(260));
        slint::platform::update_timers_and_animations();
        let closed = w.window().take_snapshot().unwrap();
        assert!(closing.as_bytes() != closed.as_bytes(), "setup must remain mounted for exit");
    }
}

#[test]
fn screensaver_focal_crop_keeps_offcenter_subjects_framed_single_and_diptych() {
    use quack::ui::ScreensaverSlideSlotView;

    /// Build a synthetic photo with a vivid face+hair target centered at normalized `(cx, cy)`
    /// over a deep navy grid so clipping or empty borders are unmistakably detectable in PNG pixels.
    fn make_face_box_photo(
        w: u32,
        h: u32,
        cx: f32,
        cy: f32,
        face_rgb: [u8; 3],
    ) -> SharedPixelBuffer<Rgba8Pixel> {
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        let fx = (cx * w as f32).round() as i32;
        let fy = (cy * h as f32).round() as i32;
        let half_w = (w as f32 * 0.08).round().max(16.0) as i32;
        let half_h = (h as f32 * 0.06).round().max(16.0) as i32;
        let crown_h = (half_h / 2).max(10);
        let pixels = buf.make_mut_slice();
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                let grid = if (x % 48 < 2) || (y % 48 < 2) { 18 } else { 0 };
                let mut rgb = [26u8 + grid, 40u8 + grid, 68u8 + grid];
                // Bright yellow hair/headroom crown immediately above the face box.
                if (x - fx).abs() <= half_w && y >= fy - half_h - crown_h && y < fy - half_h {
                    rgb = [252, 218, 44];
                }
                // Vivid face box centered at (fx, fy).
                if (x - fx).abs() <= half_w && (y - fy).abs() <= half_h {
                    rgb = face_rgb;
                }
                pixels[(y as u32 * w + x as u32) as usize] = Rgba8Pixel {
                    r: rgb[0],
                    g: rgb[1],
                    b: rgb[2],
                    a: 255,
                };
            }
        }
        buf
    }

    fn count_matching_pixels(
        img: &SharedPixelBuffer<Rgba8Pixel>,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        pred: impl Fn(Rgba8Pixel) -> bool,
    ) -> usize {
        let w = img.width();
        let h = img.height();
        let px = img.as_slice();
        let mut count = 0usize;
        for y in y0.min(h)..y1.min(h) {
            let row = (y * w) as usize;
            for x in x0.min(w)..x1.min(w) {
                if pred(px[row + x as usize]) {
                    count += 1;
                }
            }
        }
        count
    }

    fn assert_no_empty_black_borders(img: &SharedPixelBuffer<Rgba8Pixel>, context: &str) {
        let w = img.width();
        let h = img.height();
        let px = img.as_slice();
        let is_black = |p: Rgba8Pixel| p.r < 6 && p.g < 6 && p.b < 6;
        // Sample along top, bottom, left, right borders (skipping bottom whisper scrim area at y > h-120
        // and the center 12px diptych gutter).
        let top_black = (0..w)
            .filter(|&x| (x as i32 - (w as i32 / 2)).abs() > 16)
            .filter(|&x| is_black(px[x as usize]))
            .count();
        let left_black = (0..(h * 3 / 5))
            .filter(|&y| (y as i32 - (h as i32 / 2)).abs() > 16)
            .filter(|&y| is_black(px[(y * w) as usize]))
            .count();
        let right_black = (0..(h * 3 / 5))
            .filter(|&y| (y as i32 - (h as i32 / 2)).abs() > 16)
            .filter(|&y| is_black(px[(y * w + w - 1) as usize]))
            .count();
        assert_eq!(top_black, 0, "{context}: top edge exposed empty black border pixels");
        assert_eq!(left_black, 0, "{context}: left edge exposed empty black border pixels");
        assert_eq!(right_black, 0, "{context}: right edge exposed empty black border pixels");
    }

    let is_magenta = |p: Rgba8Pixel| p.r > 200 && p.g < 95 && p.b > 130;
    let is_cyan = |p: Rgba8Pixel| p.r < 90 && p.g > 180 && p.b > 190;
    let is_gold_crown = |p: Rgba8Pixel| p.r > 200 && p.g > 170 && p.b < 90;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let fb = prepared.fb_window().unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();

    w.set_still(true);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    Screen::set_clock(w, "09:41");
    Screen::set_date(w, "Tue, Dec 8");
    // Hide clock & caption during pure framing pixel assertions so whispers never occlude lower targets.
    Screen::set_screensaver_settings(
        w, true, "Family · 18s", false, false, "memories", 18, 60, "shuffle", false, 18_000,
    );
    Screen::set_screensaver_active_slot(w, 0);
    Screen::set_screensaver_active(w, true);

    // 1. Portrait photo (600x900) with head near TOP (0.50, 0.12) in Landscape 1280x800 & Portrait 800x1280.
    let portrait_top = make_face_box_photo(600, 900, 0.50, 0.12, [252, 42, 178]);
    let slot_top = ScreensaverSlideSlotView {
        image: Image::from_rgba8(portrait_top),
        focal_x: 0.50,
        focal_y: 0.12,
        start_scale: 1.0,
        end_scale: 1.0,
        ..Default::default()
    };
    Screen::set_screensaver_slot(w, 0, &slot_top);
    for (label, vw, vh) in [("landscape", 1280u32, 800u32), ("portrait", 800u32, 1280u32)] {
        fb.set_size(slint::PhysicalSize::new(vw, vh));
        let snap = w.window().take_snapshot().expect("portrait-top snap");
        save_png(w, &out.join(format!("screensaver-focal-single-top-{label}.png"))).unwrap();
        assert_no_empty_black_borders(&snap, &format!("single-top-{label}"));
        let face_px = count_matching_pixels(&snap, 0, 0, vw, vh, is_magenta);
        let crown_px = count_matching_pixels(&snap, 0, 0, vw, vh, is_gold_crown);
        assert!(face_px > 5000, "single-top-{label}: top face was clipped (face_px={face_px})");
        assert!(crown_px > 1200, "single-top-{label}: top hair crown was clipped (crown_px={crown_px})");
    }

    // 2. Portrait photo (600x900) with subject near BOTTOM (0.50, 0.86) in Landscape 1280x800.
    let portrait_bottom = make_face_box_photo(600, 900, 0.50, 0.86, [252, 42, 178]);
    Screen::set_screensaver_slot(
        w,
        0,
        &ScreensaverSlideSlotView {
            image: Image::from_rgba8(portrait_bottom),
            focal_x: 0.50,
            focal_y: 0.86,
            start_scale: 1.0,
            end_scale: 1.0,
            ..Default::default()
        },
    );
    fb.set_size(slint::PhysicalSize::new(1280, 800));
    let snap_bottom = w.window().take_snapshot().expect("portrait-bottom snap");
    save_png(w, &out.join("screensaver-focal-single-bottom-landscape.png")).unwrap();
    assert_no_empty_black_borders(&snap_bottom, "single-bottom-landscape");
    assert!(
        count_matching_pixels(&snap_bottom, 0, 0, 1280, 800, is_magenta) > 5000,
        "single-bottom-landscape: bottom face was clipped"
    );

    // 3. Landscape photo (960x600) with subjects near LEFT (0.12) and RIGHT (0.88) in Portrait 800x1280.
    fb.set_size(slint::PhysicalSize::new(800, 1280));
    for (side, fx) in [("left", 0.12_f32), ("right", 0.88_f32)] {
        let land_side = make_face_box_photo(960, 600, fx, 0.45, [252, 42, 178]);
        Screen::set_screensaver_slot(
            w,
            0,
            &ScreensaverSlideSlotView {
                image: Image::from_rgba8(land_side),
                focal_x: fx,
                focal_y: 0.45,
                start_scale: 1.0,
                end_scale: 1.0,
                ..Default::default()
            },
        );
        let snap = w.window().take_snapshot().expect("land-side portrait snap");
        save_png(w, &out.join(format!("screensaver-focal-single-{side}-portrait.png"))).unwrap();
        assert_no_empty_black_borders(&snap, &format!("single-{side}-portrait"));
        let face_px = count_matching_pixels(&snap, 0, 0, 800, 1280, is_magenta);
        assert!(face_px > 4000, "single-{side}-portrait: off-center face was clipped (face_px={face_px})");
    }

    // 4. Split (Diptych) with off-center LEFT landscape in Pane A + TOP portrait in Pane B across
    //    BOTH Landscape (1280x800 side-by-side) and Portrait (800x1280 stacked).
    let pane_a = make_face_box_photo(960, 600, 0.12, 0.30, [252, 42, 178]);
    let pane_b = make_face_box_photo(600, 900, 0.50, 0.12, [40, 232, 240]);
    Screen::set_screensaver_slot(
        w,
        0,
        &ScreensaverSlideSlotView {
            image: Image::from_rgba8(pane_a),
            image_secondary: Image::from_rgba8(pane_b),
            diptych: true,
            focal_x: 0.12,
            focal_y: 0.30,
            focal_x_secondary: 0.50,
            focal_y_secondary: 0.12,
            start_scale: 1.0,
            end_scale: 1.0,
            ..Default::default()
        },
    );
    // Landscape Diptych (Pane A = x:[0..634], Pane B = x:[646..1280])
    fb.set_size(slint::PhysicalSize::new(1280, 800));
    let dip_land = w.window().take_snapshot().expect("diptych landscape snap");
    save_png(w, &out.join("screensaver-focal-diptych-landscape.png")).unwrap();
    assert_no_empty_black_borders(&dip_land, "diptych-landscape");
    assert_rgb(&dip_land, 640, 400, [0, 0, 0]);
    assert!(
        count_matching_pixels(&dip_land, 0, 0, 634, 800, is_magenta) > 2000,
        "diptych-landscape: Pane A left-edge subject was clipped"
    );
    assert!(
        count_matching_pixels(&dip_land, 646, 0, 1280, 800, is_cyan) > 2000,
        "diptych-landscape: Pane B top-edge subject was clipped"
    );
    assert!(
        count_matching_pixels(&dip_land, 646, 0, 1280, 800, is_gold_crown) > 600,
        "diptych-landscape: Pane B top hair crown was clipped"
    );

    // Portrait Diptych (Pane A = y:[0..634], Pane B = y:[646..1280])
    fb.set_size(slint::PhysicalSize::new(800, 1280));
    let dip_port = w.window().take_snapshot().expect("diptych portrait snap");
    save_png(w, &out.join("screensaver-focal-diptych-portrait.png")).unwrap();
    assert_no_empty_black_borders(&dip_port, "diptych-portrait");
    assert_rgb(&dip_port, 400, 640, [0, 0, 0]);
    assert!(
        count_matching_pixels(&dip_port, 0, 0, 800, 634, is_magenta) > 2000,
        "diptych-portrait: Pane A left-edge subject was clipped"
    );
    assert!(
        count_matching_pixels(&dip_port, 0, 646, 800, 1280, is_cyan) > 2000,
        "diptych-portrait: Pane B top-edge subject was clipped"
    );
    assert!(
        count_matching_pixels(&dip_port, 0, 646, 800, 1280, is_gold_crown) > 600,
        "diptych-portrait: Pane B top hair crown was clipped"
    );

    // 5. Active Ken Burns at max zoom (1.08) + extreme pan (±1.0) must NEVER drift an edge subject
    //    off-screen or expose empty black borders.
    w.set_still(false);
    // Advance past overlay enter fade so open-progress settles to 1.0 while still == false.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    for (label, vw, vh, img_w, img_h, fx, fy, pan_dir) in [
        ("kb-top-landscape", 1280u32, 800u32, 600u32, 900u32, 0.50_f32, 0.10_f32, -1.0_f32),
        ("kb-left-portrait", 800u32, 1280u32, 960u32, 600u32, 0.10_f32, 0.50_f32, -1.0_f32),
        ("kb-right-portrait", 800u32, 1280u32, 960u32, 600u32, 0.90_f32, 0.50_f32, 1.0_f32),
    ] {
        let kb_photo = make_face_box_photo(img_w, img_h, fx, fy, [252, 42, 178]);
        Screen::set_screensaver_slot(
            w,
            0,
            &ScreensaverSlideSlotView {
                image: Image::from_rgba8(kb_photo),
                focal_x: fx,
                focal_y: fy,
                start_scale: 1.08,
                end_scale: 1.08,
                start_x: pan_dir,
                end_x: pan_dir,
                start_y: pan_dir,
                end_y: pan_dir,
                ..Default::default()
            },
        );
        fb.set_size(slint::PhysicalSize::new(vw, vh));
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
        let snap = w.window().take_snapshot().expect("ken burns clamped snap");
        save_png(w, &out.join(format!("screensaver-focal-{label}.png"))).unwrap();
        assert_no_empty_black_borders(&snap, label);
        let face_px = count_matching_pixels(&snap, 0, 0, vw, vh, is_magenta);
        assert!(
            face_px > 4000,
            "{label}: Ken Burns zoom+pan pushed edge subject off-screen (face_px={face_px})"
        );
    }

    w.set_still(true);
    Screen::set_screensaver_active(w, false);
}

#[test]
fn render_quack_settings_api_usage_landscape_and_portrait() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_palette(w, "citrus");
    Screen::set_clock(w, "09:41");
    w.set_quack_voice_configured(true);
    Screen::set_quack_settings(w, &QuackSettingsView {
        clock_face: "flip".into(),
        apps_layout: "grid".into(),
        speech_pace: "normal".into(),
        volume: 65,
        brightness: 80,
        focus_mode: quack_agent::FocusMode::Off,
        focus_subtitle: String::new(),
        wake_word_label: "Hey Quack".into(),
        wake_word_subtitle: "1 of 4 active".into(),
        wake_word_switchable: true,
        orientation_mode: quack_agent::OrientationMode::Auto,
        orientation_sensor_available: true,
        ha_status: "Connected".into(),
        calendar_status: "Linked".into(),
        airplay_status: "HLS ready".into(),
        api_usage_summary: "Est. $2.40 / $10 · $7.60 left".into(),
        api_usage_has_budget: true,
        api_usage_budget_progress: 0.24,
        api_usage_over_budget: false,
        revision: 5,
        can_undo: false,
    });
    Screen::set_page(w, "quack-settings");

    // 1. Landscape 1280x800
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(1280, 800));
    w.window().take_snapshot().expect("settings groups");
    let (x, y) = accessible_center(w, "Voice", "Button");
    lane_b_dispatch_tap(w.window(), x, y);
    let land = render_and_save_at_size(
        w,
        &out_dir,
        "settings-api-usage-landscape-1280x800.png",
        (1280, 800),
    );
    assert_eq!(land.width(), 1280);
    assert_eq!(land.height(), 800);
    accessible_center(w, "Est. $2.40 / $10 · $7.60 left", "Text");

    // 2. Portrait 800x1280
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(800, 1280));
    let port = render_and_save_at_size(
        w,
        &out_dir,
        "settings-api-usage-portrait-800x1280.png",
        (800, 1280),
    );
    assert_eq!(port.width(), 800);
    assert_eq!(port.height(), 1280);
    accessible_center(w, "Est. $2.40 / $10 · $7.60 left", "Text");
}

#[test]
fn youtube_modes_and_autoplay_respect_selected_actions() {
    use slint::platform::{PointerEventButton, WindowEvent};
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let fixtures = repo_root().join("crates/spike-ui/fixtures/youtube");
    let frame = load_rgba_png(&fixtures.join("big-trucks.png"));
    let next = YouTubeVideoView {
        id: "lmnopqrstuv".into(), title: "Morning chorus".into(), category: "Nature".into(),
        channel: "Field notes".into(), duration: "02:14".into(),
        thumb: load_rgba_png(&fixtures.join("pond-morning.png")),
    };
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let calls = events.clone();
    Screen::on_youtube_toggle_audio_only(w, move || calls.borrow_mut().push("return"));
    let calls = events.clone();
    Screen::on_youtube_cancel_autoplay(w, move || calls.borrow_mut().push("cancel"));
    let calls = events.clone();
    Screen::on_youtube_play_up_next(w, move || calls.borrow_mut().push("play"));
    let selection = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let selected = selection.clone();
    Screen::on_youtube_video_clicked(w, move |id| *selected.borrow_mut() = id);
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    Screen::set_still(w, true);
    Screen::set_state(w, "home");
    Screen::set_youtube_receiver_available(w, true, true);
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("video-{orientation}-{name}.png"), size,
        );
        Screen::set_page(w, "youtube");
        Screen::set_youtube_playback(w, true, frame.clone(), "Dump Trucks at Work", "Little Machines",
            "02:14", "06:42", 1.0 / 3.0, false);
        Screen::set_youtube_poster(w, frame.clone());
        Screen::set_youtube_playback_ext(w, 134, 402, Some(true), 0);
        Screen::set_youtube_up_next(w, std::slice::from_ref(&next));
        capture("controls");
        let (mx, my) = (size.0 as f32 / 2.0, size.1 as f32 / 2.0);
        lane_b_dispatch_tap(w.window(), mx, my);
        capture("watch");
        assert!(!w.get_qa_youtube_hud_shown());
        lane_b_dispatch_tap(w.window(), mx, my);
        let (x, y) = accessible_center(w, "Seek video position", "Slider");
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        w.window().dispatch_event(WindowEvent::PointerMoved { position });
        w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        capture("seek");
        assert_eq!(w.get_qa_youtube_display_position().as_str(), "03:21");
        w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        Screen::set_youtube_playback(w, true, frame.clone(), "Dump Trucks at Work", "Little Machines",
            "03:21", "06:42", 0.5, false);
        Screen::set_youtube_playback_ext(w, 201, 402, Some(true), 0);
        Screen::set_youtube_captions(w, true, "The truck carries stone across the quarry.");
        capture("captions");
        accessible_center(w, "Captions on", "Button");
        Screen::set_youtube_captions(w, false, "");
        Screen::set_youtube_audio_only(w, true);
        capture("listen");
        tap("Resume video");
        Screen::set_youtube_audio_only(w, false);
        tap("Up next");
        capture("queue");
        tap("Morning chorus");
        assert_eq!(selection.take(), next.id);
        Screen::set_youtube_playback_ext(w, 402, 402, Some(true), 3);
        capture("autoplay");
        tap("Cancel");
        assert_eq!(events.take(), ["return", "cancel"]);
        Screen::set_youtube_playback_ext(w, 402, 402, Some(true), 0);
        slint::platform::update_timers_and_animations();
        Screen::set_youtube_playback_ext(w, 402, 402, Some(true), 1);
        tap("Play now");
        assert_eq!(events.take(), ["play"]);
        Screen::set_youtube_playback_ext(w, 402, 402, Some(true), 0);
        tap("Cast");
        Screen::set_youtube_kids_blocked(w, true, "limit");
        capture("kids");
        accessible_center(w, "Back to Clock", "Button");
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el| {
            matches!(el["label"].as_str(), Some("Cast" | "Done" | "Up next" | "Play now" | "Resume video" | "Pause"))
        }));
        Screen::set_youtube_playback(w, false, Image::default(), "", "", "", "", 0.0, false);
        Screen::set_youtube_kids_blocked(w, false, "");
        slint::platform::update_timers_and_animations();
    }
}

#[test]
fn render_youtube_tv_code_landscape_and_portrait() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_clock(w, "09:41");
    Screen::set_youtube_receiver_available(w, true, true);
    Screen::set_youtube_tv_code(w, "412 839 017 564");
    Screen::set_youtube_browse(
        w,
        &[
            YouTubeVideoView {
                category: "Music".into(),
                id: "qkDuckSng01".into(),
                title: "Morning Kitchen Jazz".into(),
                channel: "Quack Lounge".into(),
                duration: "14:20".into(),
                thumb: Image::default(),
            },
            YouTubeVideoView {
                category: "Cooking".into(),
                id: "qkPasta0003".into(),
                title: "Quick Weeknight Pasta".into(),
                channel: "Home Kitchen".into(),
                duration: "09:15".into(),
                thumb: Image::default(),
            },
        ],
        "All",
    );
    Screen::set_page(w, "youtube");

    let hidden = || {
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el| {
            matches!(el["label"].as_str(), Some("412" | "839" | "017" | "564" | "412 839 017 564"))
        }), "a private TV code leaked outside the pairing sheet");
    };
    for (width, height, orientation) in [(1280, 800, "landscape"), (800, 1280, "portrait")] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        hidden();
        let (x, y) = accessible_center(w, "Cast", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        let shot = render_and_save_at_size(w, &out_dir,
            &format!("youtube-tv-code-{orientation}-{width}x{height}.png"), (width, height));
        let mut last_x = 0;
        for digits in ["412", "839", "017", "564"] {
            let (x, y) = accessible_center(w, digits, "Text");
            let (x, y) = (x as usize, y as usize);
            assert!(x > last_x + 120, "the four code groups should read left to right");
            assert!(count_bright_pixels(&shot, x - 66, y - 36, x + 66, y + 36, 180) > 500);
            last_x = x;
        }
        let (x, y) = accessible_center(w, "Done", "Button");
        lane_b_dispatch_tap(w.window(), x, y);
        hidden();
    }
}

#[test]
fn render_mirror_loading_stage_landscape_and_portrait() {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_night(w, false, "", false);
    w.set_character_visible(false);
    Screen::set_clock(w, "09:41");
    Screen::set_date(w, "Sun 14 Dec");
    // Simulate real AirPlay video/mirroring session start before frame #1 arrives:
    // `width = 0, height = 0` leaves `mirror-frame-width` at its 368px default and `mirror-frame`
    // empty, while `poke_mirror()` shows top chrome.
    Screen::set_mirror(w, true, "Living Room iPhone", 0, 0);
    Screen::set_mirror_frame(w, Image::default());
    Screen::set_mirror_chrome(w, true);
    Screen::set_mirror_freeze(w, 1.0);
    Screen::set_page(w, "mirror");

    // 1. Landscape 1280x800: full-bleed black loading stage with centered waiting state,
    // zero 368px Theme.bg strip, zero portrait right sidebar, zero bottom transport pill.
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(1280, 800));
    let land = render_and_save_at_size(
        w,
        &out_dir,
        "mirror-loading-landscape-1280x800.png",
        (1280, 800),
    );
    assert_eq!(land.width(), 1280);
    assert_eq!(land.height(), 800);
    assert_rgb(&land, 460, 140, [0, 0, 0]);
    assert_eq!(
        count_bright_pixels(&land, 860, 120, 1260, 740, 40),
        0,
        "Portrait right sidebar must never flash while waiting for first AirPlay frame"
    );
    assert_eq!(
        count_bright_pixels(&land, 380, 660, 900, 795, 25),
        0,
        "Bottom MirrorTransport pill must stay hidden while waiting for first AirPlay frame"
    );
    assert!(
        count_bright_pixels(&land, 420, 260, 860, 540, 100) > 500,
        "Landscape AirPlay loading stage must render centered waiting state"
    );

    // 2. Portrait 800x1280: full-bleed black loading stage with centered waiting state.
    prepared
        .fb_window()
        .unwrap()
        .set_size(slint::PhysicalSize::new(800, 1280));
    let port = render_and_save_at_size(
        w,
        &out_dir,
        "mirror-loading-portrait-800x1280.png",
        (800, 1280),
    );
    assert_eq!(port.width(), 800);
    assert_eq!(port.height(), 1280);
    assert_rgb(&port, 200, 140, [0, 0, 0]);
    assert_eq!(
        count_bright_pixels(&port, 160, 1120, 640, 1275, 25),
        0,
        "Portrait bottom MirrorTransport pill must stay hidden while waiting for first frame"
    );
    assert!(
        count_bright_pixels(&port, 160, 480, 640, 800, 100) > 500,
        "Portrait AirPlay loading stage must render centered waiting state"
    );

    let stops = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = stops.clone();
    Screen::on_mirror_stop(w, move || count.set(count.get() + 1));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        for (kind, width, height) in [("wide", 320, 180), ("phone", 180, 320)] {
            let mut bars = SharedPixelBuffer::new(width, height);
            for (i, px) in bars.make_mut_slice().iter_mut().enumerate() {
                let x = i % width as usize;
                let colors = [[206,191,103], [81,175,180], [73,154,97], [209,82,142], [117,97,167]];
                let [r, g, b] = colors[5 * x / width as usize];
                *px = Rgba8Pixel { r, g, b, a: 255 };
            }
            Screen::set_mirror(w, true, "Tablet", width, height);
            Screen::set_mirror_frame(w, Image::from_rgba8(bars));
            Screen::set_mirror_transport(w, None);
            Screen::set_mirror_chrome(w, true);
            Screen::set_page(w, "mirror");
            let image = render_and_save_at_size(w, &out_dir, &format!("mirror-{orientation}-{kind}.png"), size);
            let row = image.as_slice().chunks_exact(size.0 as usize).nth(size.1 as usize / 2).unwrap();
            let shown = row.iter().filter(|p| p.g == 175 && p.b == 180).count() as f32;
            let expected = (size.0 as f32).min(size.1 as f32 * width as f32 / height as f32) / 5.0;
            assert!((shown - expected).abs() < 4.0, "{orientation} {kind} preserves the source aspect ratio");
            Screen::set_mirror_transport(w, Some(quack::airplay::VideoTransport {
                session: 42, position: 24.0, duration: 120.0, seekable: true, playing: true,
            }));
            render_and_save_at_size(w, &out_dir, &format!("mirror-{orientation}-{kind}-controls.png"), size);
            for key in ["Back 10 seconds", "Pause video", "Forward 10 seconds"] {
                accessible_center(w, key, "Button");
            }
            accessible_center(w, "Video position", "Slider");
            stops.set(0);
            tap("Home");
            assert_eq!(Screen::get_page(w), "home");
            assert_eq!(stops.get(), 0);
            Screen::set_page(w, "mirror");
            Screen::set_mirror_chrome(w, true);
            tap("Stop AirPlay");
            assert_eq!(stops.get(), 1);
        }
    }
    Screen::set_mirror_freeze(w, -1.0);
    Screen::set_mirror_chrome(w, false);
    Screen::set_mirror(w, false, "", 0, 0);
}

// ---- Photo wake, Home tile exits and shell push/pop (both orientations).

#[test]
fn photo_wake_restores_the_same_slide_and_floating_receipt_in_both_orientations() {
    use quack::ui::ScreensaverSlideSlotView;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    w.set_still(true);
    Screen::set_screensaver_slot(w, 0, &ScreensaverSlideSlotView {
        image: load_fullbleed_png(&repo_root().join("crates/spike-ui/fixtures/sounds/mallard-duck.png")),
        start_scale: 1.0,
        end_scale: 1.0,
        ..Default::default()
    });
    Screen::set_wave(w, &tapered_wave(55, 0.78));
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        for page in ["home", "quack-settings"] {
            let capture = |name: &str| {
                slint::platform::update_timers_and_animations();
                render_and_save_at_size(
                    w, &out, &format!("photo-{page}-{width}x{height}-{name}.png"), (width, height),
                )
            };
            Screen::set_page(w, page);
            Screen::set_screensaver_active(w, true);
            let before = capture("before");
            Screen::set_volume_shown(w, true);
            Screen::set_state(w, "listening");
            let wake = capture("wake");
            assert_eq!(w.get_qa_voice_bar_height(), 0.0);
            assert_eq!(w.get_qa_volume_hud_inset(), 64.0);
            assert_eq!(w.get_qa_top_push_inset(), 64.0);
            assert_rgb(&wake, 6, 65, [99, 215, 239]);
            assert_rgb(&wake, 6, height as usize - 6, [99, 215, 239]);
            accessible_center(w, "Stop", "Button");

            Screen::set_volume_shown(w, false);
            Screen::set_state(w, "home");
            let after = capture("restored");
            assert!(w.get_quack_screensaver_active());
            assert_eq!(w.get_qa_top_push_inset(), 0.0);
            assert!(before.as_bytes() == after.as_bytes(), "slide changed over {page}");
            Screen::set_voice_tool_pill(w, "Light is on", true, true);
            capture("receipt");
            assert!(!w.get_home_receipt_surface());
            assert!(w.get_qa_voice_tool_pill_visible());
            Screen::set_voice_tool_pill(w, "", true, false);
            Screen::set_state(w, "error");
            capture("error");
            assert!(w.get_qa_voice_error_visible());
            assert_eq!(w.get_qa_voice_bar_height(), 0.0, "retry is a modal over the same slide");
            accessible_center(w, "Try again", "Button");
            Screen::set_state(w, "home");
            Screen::set_screensaver_active(w, false);
            slint::platform::update_timers_and_animations();
        }
    }
}

#[test]
fn voice_exit_keeps_the_reply_and_only_a_direct_follow_up_says_still_listening() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let tick = |ms| i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
    let phase = |state: &str, label: &str| {
        Screen::set_state(w, state);
        tick(0);
        tick(720);
        accessible_center(w, label, "Text");
    };
    w.set_still(false);
    Screen::set_page(w, "home");
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        phase("speaking", "Speaking");
        let reply = w.window().take_snapshot().unwrap();
        let sample = (width * (height / 2) + 12) as usize;
        Screen::set_state(w, "home");
        tick(0);
        tick(32);
        let outgoing = w.window().take_snapshot().unwrap();
        // The clean left margin is still part of the moving wave at this point.
        assert_eq!(outgoing.as_slice()[sample], reply.as_slice()[sample]);
        accessible_center(w, "Speaking", "Text");
        tick(400);
        phase("listening", "Listening");
        phase("speaking", "Speaking");
        phase("listening", "Still listening");
        let out = qa_output_dir(&repo_root());
        std::fs::create_dir_all(&out).unwrap();
        render_and_save_at_size(w, &out, &format!("voice-follow-{width}x{height}.png"), (width, height));
        Screen::set_state(w, "home");
        tick(0);
        tick(400);
    }
}

#[test]
fn muted_mic_remains_visible_beside_a_timer_even_without_the_date() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    Screen::set_mic_off(w, true, "Microphone off");
    Screen::set_date(w, "Wednesday 30 September");
    Screen::set_quack_timer_rows(w, &[quack::ui::TimerLineView {
        id: "tea".into(), name: "Tea".into(), left: "03:00".into(),
        detail: String::new(), remaining: 0.5, paused: false,
    }]);
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        for show_date in [false, true] {
            w.set_clock_show_date(show_date);
            slint::platform::update_timers_and_animations();
            let (x, y) = accessible_center(w, "Microphone off", "Text");
            assert!(x < accessible_center(w, "Tea", "Text").0 && y < 146.0);
            if show_date {
                assert!(y > accessible_center(w, "Wednesday 30 September", "Text").1 + 30.0);
                let out = qa_output_dir(&repo_root());
                std::fs::create_dir_all(&out).unwrap();
                render_and_save_at_size(w, &out, &format!("mic-off-{width}x{height}.png"), (width, height));
            }
        }
    }
}

#[test]
fn home_activity_exits_hold_content_and_keep_clock_fixed_in_both_orientations() {
    use quack::ui::TimerLineView;

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let mut timer = TimerLineView {
        id: "tea".into(), name: "Tea".into(), left: "03:00".into(),
        detail: String::new(), remaining: 0.5, paused: false,
    };
    let music = MusicView { title: "Morning song".into(), ..Default::default() };
    let tick = |ms| i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
    let has_label = |label: &str| {
        w.qa_ui_tree().0["elements"].as_array().unwrap().iter().any(|el| el["label"] == label)
    };
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("tiles-{width}x{height}-{name}.png"), (width, height),
        );
        // Timer changes never move the clock. Portrait alone reserves a transport row
        // above the dock, released only as the last media metadata fades out.
        let body = |frame: &SharedPixelBuffer<Rgba8Pixel>| {
            // In portrait the equalizer animates independently above the dock.
            let end = if width < height { height - 284 } else { height };
            frame.as_bytes()[(width * 146 * 4) as usize..(width * end * 4) as usize].to_vec()
        };
        let dock = |frame: &SharedPixelBuffer<Rgba8Pixel>| {
            frame.as_bytes()[(width * (height - 176) * 4) as usize..].to_vec()
        };
        w.set_still(true);
        Screen::set_ha_configured(w, true);
        Screen::set_music(w, Some(&music));
        timer.left = "03:00".into();
        Screen::set_quack_timer_rows(w, std::slice::from_ref(&timer));
        tick(0);
        let paired = capture("paired");
        assert!(w.get_qa_transitions_settled());
        w.set_still(false);
        timer.left = "02:59".into();
        Screen::set_quack_timer_rows(w, std::slice::from_ref(&timer));
        tick(0);
        Screen::set_quack_timer_rows(w, &[]);
        assert!(!w.get_qa_transitions_settled());
        tick(28);
        let leaving = capture("timer-exit");
        assert!(has_label("Tea") && has_label("02:59") && !has_label("No timers"));
        assert!(body(&leaving) == body(&paired));
        tick(240);
        assert!(w.get_qa_transitions_settled());
        assert!(!has_label("Open Timers"));

        Screen::set_quack_timer_rows(w, std::slice::from_ref(&timer));
        tick(240);
        assert!(w.get_qa_transitions_settled());
        Screen::set_music(w, None);
        w.set_music_title("".into());
        assert!(!w.get_qa_transitions_settled());
        tick(28);
        let leaving = capture("media-exit");
        assert!(has_label("Morning song"));
        tick(240);
        let solo = capture("timer-solo");
        if width < height {
            assert!(body(&paired) != body(&solo), "portrait should reclaim the player row");
            assert!(dock(&paired) == dock(&leaving) && dock(&leaving) == dock(&solo));
        } else {
            assert!(body(&paired) == body(&leaving) && body(&leaving) == body(&solo));
        }
        assert!(!has_label("Open media player"));
        Screen::set_ha_configured(w, false);
        assert!(w.get_qa_transitions_settled());
        assert!(body(&capture("no-ha")) == body(&solo));
        Screen::set_quack_timer_rows(w, &[]);
        assert!(!w.get_qa_transitions_settled());
        tick(28);
        let last = capture("column-exit");
        assert!(body(&last) == body(&solo));
        tick(240);
        assert!(w.get_qa_transitions_settled());
        assert!(!has_label("Open Timers"));
    }
}

#[test]
fn app_push_and_back_pop_reveal_a_stationary_home_dock_in_both_orientations() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::on_shell_history(w, |_, direction, _| {
        if direction == -1 { "home".into() } else { String::new() }
    });
    let settle = || {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            slint::platform::update_timers_and_animations();
            if w.get_qa_transitions_settled() {
                break;
            }
            assert!(Instant::now() < deadline, "shell failed to settle");
            std::thread::sleep(Duration::from_millis(16));
        }
    };
    for (width, height) in [(1280, 800), (800, 1280)] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(width, height));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("shell-{width}x{height}-{name}.png"), (width, height),
        );
        let apps = || accessible_center(w, "Apps", "Button");
        let back = || accessible_center(w, "Back", "Button");
        let dock_y = height as usize - 100;
        w.set_still(false);
        settle();
        let home = capture("home");
        assert_bento_dock(&home);
        let dock = apps();
        Screen::set_page(w, "timers");
        slint::platform::update_timers_and_animations();
        assert!(!w.get_qa_transitions_settled());
        let start = w.get_qa_subscreen_x();
        assert!((start - (width as f32 * 0.28).min(280.0)).abs() < 0.5);
        let opening = capture("push");
        assert_rgb(&opening, if width == 800 { 48 } else { 124 }, dock_y, [45, 41, 37]);
        assert_eq!(apps(), dock);
        let incoming = back();
        settle();
        capture("open");
        let (x, y) = back();
        assert!((incoming.0 - x - start).abs() < 1.0, "header did not slide in");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(w.get_page().as_str(), "home");
        assert_eq!(w.get_qa_back_dismiss_page().as_str(), "timers");
        assert!(!w.get_qa_transitions_settled());
        std::thread::sleep(Duration::from_millis(60));
        slint::platform::update_timers_and_animations();
        let offset = w.get_qa_subscreen_x();
        assert!(offset > 45.0 && offset < width as f32);
        let closing = capture("pop");
        assert!((back().0 - x - offset).abs() < 1.0, "outgoing header detached");
        assert_eq!(apps(), dock);
        // Sample the exposed Home background. The dock is centered and inset.
        let dimmed = pixel_at(&closing, 8, dock_y);
        let resting = pixel_at(&home, 8, dock_y);
        assert!(dimmed.r > 14 && dimmed.r < resting.r && dimmed.r > dimmed.g);
        settle();
        assert_eq!(w.get_qa_back_dismiss_page().as_str(), "");
        assert_eq!(w.get_qa_subscreen_x(), 0.0);
        assert_bento_dock(&capture("returned"));
        assert_eq!(apps(), dock);

        w.set_still(true);
        for page in ["timers", "home"] {
            Screen::set_page(w, page);
            slint::platform::update_timers_and_animations();
            assert_eq!(w.get_qa_subscreen_x(), 0.0);
            assert_eq!(w.get_qa_back_dismiss_page().as_str(), "");
            assert!(w.get_qa_transitions_settled());
        }
    }
}

#[test]
fn clock_editor_compares_all_faces_and_commits_only_the_selected_settings() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_clock(w, "19:41");
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        w.set_clock_face("flip".into());
        w.set_clock_show_date(true);
        w.set_clock_24h(true);
        w.set_clock_editor_open(true);
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("clock-{orientation}-{name}.png"), size,
        );
        capture("faces");
        let [flip, minimal, analog, night] =
            ["Flip", "Minimal", "Analog", "Night"].map(|name| accessible_center(w, name, "Button"));
        assert!(flip.0 < minimal.0 && analog.0 < night.0);
        assert_eq!(flip.1, minimal.1);
        assert_eq!(analog.1, night.1);
        assert!(flip.1 < analog.1);
        for (label, value) in [("Minimal", "minimal"), ("Analog", "analog"), ("Night", "night"), ("Flip", "flip")] {
            tap(label);
            assert_eq!(w.get_clock_face().as_str(), value);
        }
        tap("24-hour time");
        tap("Date on");
        assert!(!w.get_clock_24h() && !w.get_clock_show_date());
        capture("formats");
        tap("Done");
        assert!(!w.get_clock_editor_open());
    }
}

#[test]
fn timers_alarms_and_reminders_use_the_visible_actions_in_both_orientations() {
    use quack::ui::{AlarmLineView, TimerLineView};
    use std::{cell::Cell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_clock(w, "07:24");
    let duration = Rc::new(Cell::new(0));
    let saved = Rc::new(Cell::new((0, 0, 0)));
    let events = Rc::new(Cell::new(""));
    let minutes = duration.clone();
    Screen::on_timer_start(w, move |m| minutes.set(m));
    let alarm = saved.clone();
    Screen::on_alarm_save(w, move |h, m, d| alarm.set((h, m, d)));
    let action = events.clone();
    Screen::on_snooze(w, move || action.set("extend"));
    let action = events.clone();
    Screen::on_stop_clicked(w, move |_| action.set("stop"));
    let action = events.clone();
    Screen::on_notice_ok(w, move || action.set("done"));
    let action = events.clone();
    Screen::on_notice_snooze(w, move || action.set("later"));
    let action = events.clone();
    Screen::on_undo_clicked(w, move || action.set("undo"));
    let modifications = Rc::new(std::cell::RefCell::new(Vec::new()));
    let calls = modifications.clone();
    Screen::on_quack_timer_modified(w, move |id, action| calls.borrow_mut().push((id, action)));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let active = TimerLineView {
        id: "tea".into(), name: "Tea".into(), left: "05:00".into(), remaining: 0.64,
        detail: "Ends at 07:29".into(), paused: false,
    };
    let alarm = AlarmLineView { id: 1, time: "07:30".into(), days: "Monday – Friday".into(), on: true };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("timer-{orientation}-{name}.png"), size,
        );
        Screen::set_page(w, "timers");
        Screen::set_state(w, "home");
        Screen::set_timer_rows(w, &[]);
        Screen::set_alarm_rows(w, &[]);
        capture("empty");
        for m in [3, 5, 10] {
            tap(&format!("{m} min"));
            assert_eq!(duration.get(), m);
        }
        tap("New timer");
        tap("15 min");
        capture("custom");
        let tree = w.qa_ui_tree().0;
        assert!(tree["elements"].as_array().unwrap().iter().any(|el| el["label"] == "Start 15 min"));
        tap("Start");
        assert_eq!(duration.get(), 15);
        tap("New alarm");
        capture("alarm");
        tap("Tue");
        tap("Thu");
        capture("custom-days");
        tap("Save");
        assert_eq!(saved.get(), (7, 0, 0b10101), "Mon/Wed/Fri must retain their bitmask");
        Screen::set_undo(w, "Timer removed");
        capture("undo");
        let (_, undo) = accessible_center(w, "Undo", "Button");
        let (_, create) = accessible_center(w, "New timer", "Button");
        assert!(undo + 92.0 < create, "Undo must leave New timer reachable");
        events.set("");
        refresh_during_press(w, "Undo", "Button", || Screen::set_undo(w, "Alarm removed"));
        assert_eq!(events.get(), "", "undoing a timer must never undo the next alarm");
        tap("Undo");
        assert_eq!(events.get(), "undo");
        Screen::set_undo(w, "");
        // Put the list in scrolling mode even on the taller display.
        let mut stack = vec![active.clone()];
        stack.extend((1..=10).map(|i| TimerLineView {
            id: format!("bake-{i}"),
            name: format!("Bake {i}"),
            left: "10:00".into(),
            ..active.clone()
        }));
        Screen::set_quack_timer_rows(w, &stack);
        refresh_during_press(w, "Pause · Tea", "Button", || {
            stack[0].left = "04:59".into();
            Screen::set_quack_timer_rows(w, &stack);
        });
        assert_eq!(modifications.take(), [("tea".into(), "pause".into())]);
        refresh_during_press(w, "Pause · Tea", "Button", || {
            stack[1].left = "00:12".into();
            Screen::set_quack_timer_rows(w, &stack);
        });
        assert!(modifications.borrow().is_empty(), "the next timer inherited a tap");
        refresh_during_press(w, "Pause · Bake 1", "Button", || {
            stack[1].id = "replacement".into();
            Screen::set_quack_timer_rows(w, &stack);
        });
        assert!(modifications.borrow().is_empty(), "the replacement timer inherited a tap");
        Screen::set_quack_timer_rows(w, &[]);
        Screen::set_timer_rows(w, std::slice::from_ref(&active));
        capture("active");
        Screen::set_alarm_rows(w, std::slice::from_ref(&alarm));
        capture("alarm-set");
        let second = TimerLineView {
            id: "soup".into(),
            name: "Soup".into(),
            left: "15:00".into(),
            detail: "Ends at 07:39".into(),
            ..active.clone()
        };
        Screen::set_timer_rows(w, &[active.clone(), second]);
        capture("two-and-alarm");
        let (_, alarm_y) = accessible_center(w, "07:30 · On", "Button");
        let (_, new_y) = accessible_center(w, "New timer", "Button");
        assert!(alarm_y + 100.0 < new_y, "the alarm must clear the pinned actions");
        Screen::set_ui_language(w, "he");
        capture("alarm-rtl");
        let mid = size.0 as f32 / 2.0;
        assert!(accessible_center(w, "השהיה · Tea", "Button").0 < mid);
        assert!(accessible_center(w, "07:30 · פעיל", "Button").0 < mid);
        assert!(accessible_center(w, "חזרה", "Button").0 > mid);
        Screen::set_ui_language(w, "en");
        Screen::set_timer_rows(w, std::slice::from_ref(&active));
        Screen::set_ringing(w, "Pasta", "Ready for 0:05", false);
        Screen::set_state(w, "ringing");
        capture("ringing");
        tap("+1 minute");
        assert_eq!(events.get(), "extend");
        tap("Stop");
        assert_eq!(events.get(), "stop");
        Screen::set_ringing(w, "07:30", "Ready for 0:08", true);
        capture("alarm-ringing");
        events.set("");
        lane_b_dispatch_tap(w.window(), 220.0, 235.0);
        assert_eq!(events.get(), "stop");
        Screen::set_state(w, "home");
        Screen::set_notice(w, true, "Reminder", "Water the plants", "Today at 07:30", "Later");
        capture("reminder");
        events.set("");
        lane_b_dispatch_tap(w.window(), 220.0, 235.0);
        assert_eq!(events.get(), "", "an incidental touch must not dismiss a reminder");
        tap("Later");
        assert_eq!(events.get(), "later");
        tap("Done");
        assert_eq!(events.get(), "done");
        Screen::set_notice(w, false, "", "", "", "");
    }
}

#[test]
fn tray_tabs_levels_and_updates_are_consistent_in_both_orientations() {
    use std::{cell::Cell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_page(w, "home");
    Screen::set_state(w, "home");
    let alarm = Rc::new(Cell::new(-1));
    let level = alarm.clone();
    Screen::on_control_alarm_volume(w, move |v| level.set(v));
    let toggles = Rc::new(Cell::new(0));
    let count = toggles.clone();
    Screen::on_music_toggle(w, move || count.set(count.get() + 1));
    let stops = Rc::new(Cell::new(0));
    let count = stops.clone();
    Screen::on_airplay_stop(w, move || count.set(count.get() + 1));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("tray-{orientation}-{name}.png"), size,
        );
        Screen::set_clock(w, "09:41");
        Screen::set_clock_face(w, "minimal");
        Screen::set_date(w, "Tuesday 24 November");
        w.invoke_reveal_clock_controls();
        Screen::set_calendar_glance(w, true, "Pediatrician", "Tomorrow · 09:30");
        capture("glance");
        accessible_center(w, "Next event", "Button");
        Screen::set_calendar_glance(w, false, "", "");
        Screen::set_volume_hud(w, 65, false);
        Screen::set_volume_shown(w, true);
        capture("volume");
        Screen::set_volume_hud(w, 0, true);
        capture("muted");
        Screen::set_volume_shown(w, false);

        // The first drag can start with the dock already revealed.
        let button = slint::platform::PointerEventButton::Left;
        let start = slint::LogicalPosition::new(size.0 as f32 / 2.0, 16.0);
        let end = slint::LogicalPosition::new(start.x, 312.0);
        use slint::platform::WindowEvent;
        w.window().dispatch_event(WindowEvent::PointerMoved { position: start });
        w.window().dispatch_event(WindowEvent::PointerPressed { position: start, button });
        for i in 1..=8 {
            let position = slint::LogicalPosition::new(start.x, start.y + 37.0 * i as f32);
            w.window().dispatch_event(WindowEvent::PointerMoved { position });
        }
        capture("drag");
        assert!(w.get_control_dragging() && !w.get_control_open());
        w.window().dispatch_event(WindowEvent::PointerReleased { position: end, button });
        assert!(w.get_control_open());
        Screen::set_mic_off(w, true, "Microphone off");
        capture("mic");
        accessible_center(w, "Mic off", "Text");
        assert!(w.qa_ui_tree().0["elements"].as_array().unwrap().iter()
            .any(|e| e["role"] == "Button" && e["label"] == "Mic" && e["checked"] == false));
        Screen::set_mic_off(w, false, "");
        w.set_alarm_volume(30);
        capture("levels");
        tap("Decrease alarm volume");
        assert_eq!(alarm.get(), 30, "alarm minimum");
        tap("Increase alarm volume");
        assert_eq!(alarm.get(), 35, "one step must add five");
        let controls = accessible_center(w, "Controls", "Button");
        let updates = accessible_center(w, "Updates", "Button");
        assert!(controls.0 < updates.0);
        tap("Updates");
        capture("empty");
        assert_eq!(accessible_center(w, "Controls", "Button"), controls);
        assert_eq!(accessible_center(w, "Updates", "Button"), updates);
        Screen::set_calendar_glance(w, true, "Pediatrician", "Tomorrow · 09:30");
        capture("calendar");
        let tree = w.qa_ui_tree().0;
        assert!(tree["elements"].as_array().unwrap().iter().any(|e| e["label"] == "Tomorrow · 09:30"));
        Screen::set_calendar_glance(w, false, "", "");
        let track = |title: &str| quack::ui::MusicView {
            title: title.into(),
            artist: "Quack".into(),
            ..Default::default()
        };
        Screen::set_music_control_target(w, "");
        Screen::set_music(w, Some(&track("Morning Walk")));
        capture("sender");
        accessible_center(w, "Open Now Playing", "Button");
        let tree = w.qa_ui_tree().0;
        assert!(!tree["elements"].as_array().unwrap().iter().any(|e|
            e["label"] == "Pause Morning Walk" || e["label"] == "Play Morning Walk"));
        tap("Stop Morning Walk");
        assert_eq!(stops.take(), 1, "the tray can stop local playback without remote control");
        refresh_during_press(w, "Stop Morning Walk", "Button", || {
            Screen::set_music_control_target(w, "airplay");
        });
        assert_eq!(stops.get(), 0, "the same track on another sender needs a new press");
        capture("music");
        tap("Stop Morning Walk");
        assert_eq!(stops.take(), 1, "a fresh Stop reaches the active sender");
        refresh_during_press(w, "Pause Morning Walk", "Button", || {
            Screen::set_music(w, Some(&track("Sunrise")));
        });
        assert_eq!(toggles.get(), 0, "a new track inherited the previous tap");
        tap("Pause Sunrise");
        assert_eq!(toggles.take(), 1);
        Screen::set_music(w, None);
        tap("Controls");
        w.set_ui_lang("he".into());
        capture("rtl");
        assert!(accessible_center(w, "Controls", "Button").0 > accessible_center(w, "Updates", "Button").0);
        let (x, y) = accessible_center(w, "עוצמת שעון מעורר", "Slider");
        lane_b_dispatch_tap(w.window(), x - 100.0, y);
        let higher = alarm.get();
        lane_b_dispatch_tap(w.window(), x + 100.0, y);
        assert!(higher > alarm.get(), "Hebrew increases toward the left");
        w.set_ui_lang("en".into());
        w.set_control_open(false);
        let _ = w.window().take_snapshot();
    }
}

#[test]
fn household_prompt_preserves_the_question_and_the_reported_outcome() {
    use std::{cell::Cell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    w.set_still(true);
    Screen::set_page(w, "home");
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let answered = Rc::new(Cell::new(None));
    let event = answered.clone();
    Screen::on_ask_answered(w, move |answer| event.set(Some(answer)));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("house-{orientation}-{name}.png"), size,
        );
        Screen::set_ask(w, true, "Would you like to close the blinds?", "Living room", 0.9);
        slint::platform::update_timers_and_animations();
        accessible_center(w, "Confirm · Would you like to close the blinds?", "Button");
        tap("Cancel");
        assert_eq!(answered.take(), Some(false));
        Screen::set_ask(w, true, "Close blinds?", "Living room", 0.8);
        capture("confirm");
        tap("Close blinds");
        assert_eq!(answered.take(), Some(true));
        Screen::set_ask_working(w, true, "Living room blinds", false);
        capture("pending");
        assert!(!w.qa_ui_tree().0["elements"].as_array().unwrap().iter()
            .any(|item| item["role"] == "Button" && item["label"] == "Close blinds"));
        Screen::set_ask(w, false, "", "", -1.0);
        Screen::set_ask_working(w, false, "", false);
        Screen::set_done(w, true, "Living room blinds closed", true);
        Screen::set_done_parts(w, "Living room blinds", "Closed");
        Screen::set_done_popup(w, true, 0.82);
        Screen::set_done_from_ask(w, true);
        capture("confirmed");
        accessible_center(w, "Undo", "Button");
        Screen::set_done(w, false, "", false);
        Screen::set_done_popup(w, false, -1.0);
        Screen::set_done_from_ask(w, false);
    }
}

#[test]
fn home_room_scenes_and_presence_use_native_rows() {
    use quack::presence::{PresenceConfig, PresenceRoster};
    use quack::ui::{HomeSceneView, HomeTileView};
    use std::{cell::RefCell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_page(w, "home-app");
    let people = PresenceRoster::from_ha_states(&serde_json::json!([
        {"entity_id":"person.alex","state":"home","attributes":{"friendly_name":"Alex"}},
        {"entity_id":"person.sam","state":"not_home","attributes":{"friendly_name":"Sam"}}
    ]), &[], &PresenceConfig::default());
    let mut scenes = ["Good morning", "Dinner", "Movie night", "All off"].map(|name| HomeSceneView {
        id: name.to_lowercase(), name: name.into(), ..Default::default()
    });
    let devices = [
        ("Kitchen Island", "light", "80%"), ("Sofa Lamp", "light", "Warm"),
        ("Garden Blinds", "cover", "Closed"), ("Fan", "fan", "Breeze"),
        ("Thermostat", "climate", "22°"), ("Front Door", "lock", "Locked"),
    ].map(|(name, kind, detail)| HomeTileView {
        id: name.to_lowercase(), name: name.into(), kind: kind.into(), detail: detail.into(),
        level: if name == "Kitchen Island" { 80 } else { -1 }, on: kind != "cover", available: true,
        ..Default::default()
    });
    Screen::set_home_guest_available(w, true);
    Screen::set_home_rooms(w, &["Kitchen", "Living room", "Garden", "Bedroom"].map(String::from));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let device_levels = Rc::new(RefCell::new(Vec::new()));
    let levels = device_levels.clone();
    Screen::on_home_level_changed(w, move |id, level| levels.borrow_mut().push((id, level)));
    let device_commands = Rc::new(RefCell::new(Vec::new()));
    let calls = device_commands.clone();
    Screen::on_home_device_command(w, move |id, action, _| calls.borrow_mut().push((id, action)));
    let scene = Rc::new(RefCell::new(String::new()));
    let action = scene.clone();
    Screen::on_home_scene_clicked(w, move |name| *action.borrow_mut() = name);
    let action = scene.clone();
    Screen::on_home_scene_undo(w, move |key| *action.borrow_mut() = key);
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("house-{orientation}-{name}.png"), size,
        );
        Screen::set_home_presence(w, Some(&people), "ready");
        w.set_home_room("".into());
        Screen::set_home_tiles(w, &devices);
        Screen::set_home_scenes(w, &scenes);
        slint::platform::update_timers_and_animations();
        capture("devices");
        // Never transfer an in-progress toggle to a different light at the same position.
        refresh_during_press(w, "Kitchen Island", "Button", || {
            let mut replacement = devices.clone();
            replacement.swap(0, 1);
            Screen::set_home_tiles(w, &replacement);
        });
        assert!(device_commands.borrow().is_empty(), "the replacement light received a tap");

        // Updating a level on the original device must preserve an in-progress gesture.
        Screen::set_home_tiles(w, &devices);
        refresh_during_press(w, "Kitchen Island", "Slider", || {
            let mut refreshed = devices.clone();
            refreshed[0].level = 75;
            Screen::set_home_tiles(w, &refreshed);
        });
        assert_eq!(device_levels.take(), [("kitchen island".into(), 50)]);
        tap("Kitchen Island");
        assert_eq!(device_commands.take(), [("kitchen island".into(), "off".into())]);
        let mut failure = devices.clone();
        failure[0].tone = "error".into();
        Screen::set_home_tiles(w, &failure);
        slint::platform::update_timers_and_animations();
        capture("failed");
        accessible_center(w, "Couldn’t update Kitchen Island", "Text");
        accessible_center(w, "Turn off Kitchen Island", "Button");
        tap("Dismiss error");
        Screen::set_home_tiles(w, &devices);
        tap("Rooms");
        capture("rooms");
        tap("Kitchen");
        assert_eq!(Screen::home_room(w), "Kitchen");
        tap("Overview");
        tap("All devices");
        assert_eq!(Screen::home_room(w), "__all__");
        capture("grid");
        accessible_center(w, "Turn off Sofa Lamp", "Button");
        let many: Vec<_> = (1..=18)
            .map(|i| HomeTileView {
                id: format!("light.{i}"),
                name: format!("Lamp {i}"),
                ..devices[0].clone()
            })
            .collect();
        Screen::set_home_tiles(w, &many);
        capture("all-first");
        tap("Next page");
        capture("all-next");
        let next = if orientation == "landscape" { "Lamp 7" } else { "Lamp 9" };
        accessible_center(w, next, "Button");
        tap("Previous page");
        accessible_center(w, "Lamp 1", "Button");
        Screen::set_home_tiles(w, &devices);
        tap("Overview");
        tap("Scenes");
        capture("scenes");
        scene.take();
        refresh_during_press(w, "Dinner", "Button", || {
            let mut reordered = scenes.clone();
            reordered.swap(0, 1);
            Screen::set_home_scenes(w, &reordered);
        });
        assert!(scene.borrow().is_empty(), "the replacement scene was activated");
        Screen::set_home_scenes(w, &scenes);
        tap("Dinner");
        assert_eq!(scene.borrow().as_str(), "dinner");
        scenes[1].active = true;
        Screen::set_home_scenes(w, &scenes);
        Screen::set_home_scene_undo_receipt(w, "test-receipt");
        capture("applied");
        tap("Undo");
        assert_eq!(scene.borrow().as_str(), "test-receipt");
        Screen::set_home_scene_undo_receipt(w, "");
        scenes[1].active = false;
        tap("Who's home");
        capture("people");
        tap("Close");
        Screen::set_home_tiles(w, &[]);
        capture("empty");
        tap("Choose a room");
        tap("All rooms");
        assert_eq!(Screen::home_room(w), "__all__");
        Screen::set_home_presence(w, None, "offline");
        capture("offline");
    }
}

#[test]
fn home_sheets_follow_reported_capabilities() {
    use quack::ui::HomeControlSheetView;
    use std::{cell::RefCell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_home_presence(w, None, "ready");
    Screen::set_page(w, "home-app");
    let commands = Rc::new(RefCell::new(Vec::new()));
    let sent = commands.clone();
    w.on_home_device_command(move |id, command, argument| {
        sent.borrow_mut().push((id.to_string(), command.to_string(), argument.to_string()));
    });
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let device = |id: &str, name: &str| HomeControlSheetView {
        id: id.into(), kind: id.into(), name: name.into(), room: "Living room".into(),
        open: true, available: true, on: true, level: 63, ..Default::default()
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("house-{orientation}-{name}.png"), size,
        );
        Screen::set_home_control_sheet(w, &HomeControlSheetView {
            supports_color_temp: true, color_temp_kelvin: 3200, min_kelvin: 2200, max_kelvin: 6200,
            supports_rgb: true, ..device("light", "Kitchen Island")
        });
        capture("light");
        tap("3200 K");
        tap("Blue");
        let (x, y) = accessible_center(w, "Brightness", "Slider");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(commands.take(), [
            ("light".into(), "on_kelvin".into(), "3200".into()),
            ("light".into(), "on_rgb".into(), "96,176,255".into()),
            ("light".into(), "on_brightness".into(), "50".into()),
        ]);
        Screen::set_home_control_sheet(w, &HomeControlSheetView {
            fan_modes: ["Normal", "Breeze", "Sleep"].map(String::from).into(),
            fan_mode: "Breeze".into(), level: 100, percentage_step: 25, ..device("fan", "Bedroom Fan")
        });
        capture("fan");
        tap("50%");
        tap("Sleep");
        assert_eq!(commands.take(), [
            ("fan".into(), "set_percentage".into(), "50".into()),
            ("fan".into(), "set_fan_mode".into(), "Sleep".into()),
        ]);
        let mut blind = HomeControlSheetView {
            supports_position: true, level: 100, ..device("cover", "Window Blinds")
        };
        Screen::set_home_control_sheet(w, &blind);
        capture("blinds");
        let (x, y) = accessible_center(w, "Position", "Slider");
        lane_b_dispatch_tap(w.window(), x, y);
        tap("Stop");
        assert_eq!(commands.take(), [
            ("cover".into(), "set_position".into(), "50".into()),
            ("cover".into(), "stop".into(), "".into())
        ]);
        blind.supports_position = false;
        blind.available = false;
        Screen::set_home_control_sheet(w, &blind);
        capture("unavailable");
        let tree = w.qa_ui_tree().0;
        accessible_center(w, "Offline", "Text");
        accessible_center(w, "Done", "Button");
        assert!(!tree["elements"].as_array().unwrap().iter().any(|e| {
            e["label"] == "Open" || e["label"] == "Close Window Blinds" || e["label"] == "Position"
        }), "an offline device cannot show a stale position or actions");
        lane_b_dispatch_tap(w.window(), x, y);
        assert!(commands.borrow().is_empty(), "unavailable devices cannot receive changes");
        blind.available = true;
        blind.on = false;
        Screen::set_home_control_sheet(w, &blind);
        capture("reconnected");
        accessible_center(w, "Closed", "Text");
        accessible_center(w, "Open", "Button");
        Screen::set_home_control_sheet(w, &HomeControlSheetView {
            hvac_mode: "cool".into(), target_temp: 22.0, current_temp: "24.5°".into(),
            hvac_modes: ["cool", "heat", "auto", "off"].map(String::from).into(),
            fan_modes: ["auto", "low", "high"].map(String::from).into(),
            ..device("climate", "Living room")
        });
        capture("climate");
        tap("More controls");
        capture("modes");
        tap("Heat");
        assert_eq!(commands.take(), [("climate".into(), "set_hvac_mode".into(), "heat".into())]);
        Screen::set_home_control_sheet(w, &HomeControlSheetView::default());
    }
}

#[test]
fn local_camera_gallery_and_privacy_in_both_orientations() {
    use quack::camera_ui::CameraUiState;
    use std::{cell::Cell, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let fixtures = repo_root().join("crates/spike-ui/fixtures");
    let photos: Vec<_> = ["sounds/mallard-duck", "youtube/big-trucks", "youtube/airplay-cover",
        "sounds/dump-truck", "youtube/woodshop-craft", "youtube/pond-morning"]
        .iter().enumerate()
        .map(|(i, name)| (load_rgba_png(&fixtures.join(format!("{name}.png"))), format!("05/12 · 07:{:02}", 24 - i)))
        .collect();
    let privacy = |live: bool, closed: bool, allowed: bool, message: &str| {
        Screen::set_camera_privacy(w, &CameraUiState {
            hardware_present: true, shutter_closed: closed, streaming_active: live,
            allow_camera: allowed, status_label: String::new(),
            toast_message: (!message.is_empty()).then(|| message.to_owned()),
        });
    };
    let shoots = Rc::new(Cell::new(0));
    let tapped = shoots.clone();
    Screen::on_camera_shoot(w, move || tapped.set(tapped.get() + 1));
    let opened = Rc::new(Cell::new(usize::MAX));
    let tapped = opened.clone();
    Screen::on_photo_open(w, move |i| tapped.set(i));
    let deleted = Rc::new(Cell::new(0));
    let tapped = deleted.clone();
    Screen::on_photo_delete(w, move || tapped.set(tapped.get() + 1));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let no_shutter = || {
        let (tree, _) = w.qa_ui_tree();
        assert!(
            !tree["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|el| el["label"] == "Take photo" && el["role"] == "Button")
        );
    };
    Screen::set_still(w, true);
    Screen::set_state(w, "home");
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("local-{orientation}-{name}.png"), size,
        );
        Screen::set_page(w, "home");
        privacy(true, false, true, "");
        capture("active");
        let (x, _) = accessible_center(w, "Camera in use", "Text");
        assert!((x - size.0 as f32 / 2.0).abs() < 48.0, "{orientation}: camera privacy indicator is off center");
        privacy(false, true, true, "Camera Covered");
        capture("closed");
        privacy(false, false, false, "Camera Ready");
        capture("ready");
        assert!(!Screen::camera_allow(w));

        Screen::set_page(w, "camera");
        Screen::set_camera(w, Some(photos[0].0.clone()), "live", "");
        privacy(false, false, false, "");
        capture("disabled");
        no_shutter();
        privacy(false, true, true, "");
        capture("covered");
        no_shutter();
        privacy(false, false, true, "");
        Screen::set_camera(w, None, "starting", "");
        capture("starting");
        no_shutter();
        Screen::set_camera(w, Some(photos[0].0.clone()), "live", "");
        capture("live");
        shoots.set(0);
        tap("Take photo");
        Screen::set_camera(w, None, "live", "2");
        capture("count");
        tap("Cancel");
        assert_eq!(shoots.get(), 2, "same shutter cancels the countdown");
        Screen::set_camera(w, None, "taking", "");
        capture("taking");
        no_shutter();
        Screen::set_camera_caption(w, "Photo saved · 07:24");
        Screen::set_camera(w, None, "photo", "");
        capture("saved");
        Screen::set_camera(w, None, "failed", "");
        capture("failed");
        no_shutter();
        tap("Photos");
        assert_eq!(Screen::get_page(w), "photos");
        Screen::set_photo_thumbs(w, vec![], true);
        capture("loading");
        Screen::set_photo_thumbs(w, vec![], false);
        capture("empty");
        tap("Open camera");
        assert_eq!(Screen::get_page(w), "camera");
        Screen::set_page(w, "photos");
        Screen::set_photo_thumbs(w, photos.clone(), false);
        capture("gallery");
        opened.set(usize::MAX);
        tap("Photo 1 · 05/12 · 07:24");
        assert_eq!(opened.get(), 0);
        Screen::set_photo(w, photos[0].0.clone(), &photos[0].1);
        Screen::set_page(w, "photo");
        capture("detail");
        deleted.set(0);
        tap("Delete photo");
        capture("delete");
        assert_eq!(Screen::get_dialog(w), "photo-delete");
        tap("Cancel");
        assert!(Screen::get_dialog(w).is_empty());
        assert_eq!(deleted.get(), 0);
        tap("Delete photo");
        // A second tap on the original action is blocked by the modal scrim.
        let (tree, _) = w.qa_ui_tree();
        let action = tree["elements"].as_array().unwrap().iter()
            .filter(|el| el["label"] == "Delete photo" && el["role"] == "Button")
            .find(|el| el["bounds"][3].as_f64() == Some(80.0)).expect("confirm photo removal");
        lane_b_dispatch_tap(w.window(), action["center"][0].as_f64().unwrap() as f32,
            action["center"][1].as_f64().unwrap() as f32);
        assert_eq!(deleted.get(), 1);
    }
}

#[test]
fn music_lyrics_transport_transfer_and_seek_in_both_orientations() {
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::{cell::{Cell, RefCell}, rc::Rc};

    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    let cover = load_rgba_png(&repo_root().join("crates/spike-ui/fixtures/youtube/airplay-cover.png"));
    let tap = |label: &str| {
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let seeks = Rc::new(RefCell::new(Vec::new()));
    let events = seeks.clone();
    Screen::on_airplay_seek(w, move |ms| events.borrow_mut().push(ms));
    let toggles = Rc::new(Cell::new(0));
    let events = toggles.clone();
    Screen::on_music_toggle(w, move || events.set(events.get() + 1));
    let room = Rc::new(RefCell::new(String::new()));
    let events = room.clone();
    Screen::on_airplay_transfer_room_selected(w, move |value| *events.borrow_mut() = value);
    let stops = Rc::new(Cell::new(0));
    let events = stops.clone();
    Screen::on_airplay_stop(w, move || events.set(events.get() + 1));
    Screen::set_still(w, true);
    Screen::set_state(w, "home");
    Screen::set_page(w, "airplay");
    Screen::set_airplay_meta(w, "Quack Display", true);
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |name: &str| render_and_save_at_size(
            w, &out, &format!("player-{orientation}-{name}.png"), size,
        );
        Screen::set_music(w, None);
        Screen::set_music_cover(w, None, false);
        Screen::set_quack_settings(w, &QuackSettingsView { airplay_status: "Ready".into(), ..Default::default() });
        capture("ready");
        Screen::set_quack_settings(w, &QuackSettingsView { airplay_status: "Connecting".into(), ..Default::default() });
        capture("connecting");
        stops.set(0);
        tap("Stop");
        assert_eq!(stops.get(), 1);
        Screen::set_music(
            w,
            Some(&MusicView {
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                source: "Spotify".into(),
            }),
        );
        capture("loading");
        tap("Stop");
        assert_eq!(stops.get(), 2);
        Screen::set_music(w, Some(&MusicView {
            title: "Midnight in the Greenhouse".into(), artist: "Quack Quartet".into(),
            source: "Spotify".into(), album: "After Dark".into(),
        }));
        Screen::set_music_control_target(w, "provider:spotify");
        Screen::set_music_lyrics_open(w, false);
        Screen::set_airplay_extended(w, 32_000, 200_000, "", 0, &["Kitchen".into(), "Office".into()]);
        capture("no-art");
        Screen::set_music_cover(w, Some(cover.clone()), false);
        Screen::set_volume_hud(w, 40, false);
        Screen::set_volume_shown(w, true);
        capture("volume");
        Screen::set_volume_shown(w, false);
        tap("Lyrics");
        capture("empty");
        accessible_center(w, "Lyrics unavailable for this track", "Text");
        Screen::set_music_lyrics_plain(
            w,
            true,
            concat!(
                "The glass reflects a second garden.\n\n",
                "A little rain between the leaves.\n\n",
                "A window opens on the courtyard.\n\n",
                "We count the lights above the trees.\n\n",
                "The gate swings shut behind the gardener.\n\n",
                "And quiet settles on the street.",
            ),
        );
        capture("plain");
        tap("Cover");
        Screen::set_music_lyrics_plain(w, false, "");
        tap("Move music");
        capture("rooms");
        room.borrow_mut().clear();
        let rooms = ["Office".into(), "Kitchen".into()];
        refresh_during_press(w, "Move music to Kitchen", "Button", || {
            Screen::set_airplay_extended(w, 32_250, 200_000, "", 0, &rooms);
        });
        assert!(room.borrow().is_empty(), "room order changed under the finger");
        refresh_during_press(w, "Move music to Kitchen", "Button", || {
            Screen::set_airplay_extended(w, 32_500, 200_000, "", 0, &rooms);
        });
        assert_eq!(*room.borrow(), "Kitchen", "elapsed time cannot cancel a room selection");

        toggles.set(0);
        refresh_during_press(w, "Pause", "Button", || {
            Screen::set_music_cover(w, Some(cover.clone()), true);
        });
        assert_eq!(toggles.get(), 0, "a pending Pause cannot turn into Play");
        tap("Play");
        assert_eq!(toggles.get(), 1);
        Screen::set_music_cover(w, Some(cover.clone()), false);
        refresh_during_press(w, "Stop playback", "Button", || {
            std::thread::sleep(std::time::Duration::from_millis(130));
            slint::platform::update_timers_and_animations();
            Screen::set_music_control_target(w, "provider:apple_music");
        });
        assert_eq!(stops.get(), 2, "a held Stop belongs to the old source");
        Screen::set_music_control_target(w, "provider:spotify");
        let (x, y) = accessible_center(w, "Seek track position", "Slider");
        let button = PointerEventButton::Left;
        let position = LogicalPosition::new(x, y);
        seeks.borrow_mut().clear();
        // The same track can continue on a different source before another frame.
        w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        Screen::set_music_control_target(w, "provider:apple_music");
        w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(seeks.borrow().is_empty(), "a new source cannot inherit a seek");
        Screen::set_music_control_target(w, "provider:spotify");
        slint::platform::update_timers_and_animations();
        w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        let position = LogicalPosition::new(x - (size.0 as f32 - 136.0) * 0.04, y);
        w.window().dispatch_event(WindowEvent::PointerMoved {position});
        capture("seek");
        assert!(seeks.borrow().is_empty());
        w.window().dispatch_event(WindowEvent::PointerReleased {position, button});
        assert_eq!(seeks.borrow().len(), 1);
        assert!((seeks.borrow()[0] - 92_000).abs() < 500);
        Screen::set_music_control_target(w, "");
        capture("sender");
        accessible_center(w, "Control playback on the sender", "Text");
        tap("Stop playback");
        assert_eq!(stops.get(), 3, "Stop remains local without remote transport");
    }
}

#[test]
fn settings_sections_pair_camera_and_schedule_in_both_orientations() {
    use quack::camera_ui::CameraUiState;
    use std::{cell::Cell, rc::Rc};
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        Screen::set_page(w, "home");
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        Screen::set_still(w, true);
        Screen::set_clock(w, "07:24");
        Screen::set_state(w, "home");
        Screen::set_page(w, "quack-settings");
        Screen::set_quack_voice_configured(w, true);
        Screen::set_quack_settings(w, &QuackSettingsView {
            clock_face: "flip".into(), wake_word_label: "No wake word".into(),
            wake_word_subtitle: "Tap to record".into(), wake_word_switchable: true,
            ..Default::default()
        });
        Screen::set_camera_privacy(w, &CameraUiState {
            hardware_present: true, shutter_closed: false, streaming_active: false, allow_camera: false,
            status_label: String::new(), toast_message: None,
        });
        let camera = Rc::new(Cell::new(None));
        let event = camera.clone();
        Screen::on_camera_allow_changed(w, move |b| event.set(Some(b)));
        let pair = Rc::new(Cell::new(false));
        let event = pair.clone();
        Screen::on_quack_companion_open_requested(w, move || event.set(true));
        Screen::on_shell_history(w, |page, direction, commit| {
            if page == "screen" && direction == -1 && commit { "quack-settings".into() }
            else { String::new() }
        });
        let interval = Rc::new(Cell::new(None));
        let event = interval.clone();
        Screen::on_night_changed(w, move |on, a, b| event.set(Some((on, a, b))));
        let record = Rc::new(Cell::new(false));
        let event = record.clone();
        Screen::on_wake_record_new_clicked(w, move || event.set(true));
        let tap = |label: &str| {
            w.window().take_snapshot().unwrap();
            let (x, y) = accessible_center(w, label, "Button");
            lane_b_dispatch_tap(w.window(), x, y);
        };
        let capture = |key: &str| render_and_save_at_size(w, &out, &format!("settings-{orientation}-{key}.png"), size);
        tap("Home");
        capture("camera");
        tap("Pair a phone");
        assert!(pair.get());
        let (x, y) = accessible_center(w, "Allow Camera", "Checkbox");
        lane_b_dispatch_tap(w.window(), x - 180.0, y);
        assert_eq!(camera.get(), None, "tapping camera status cannot grant access");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(camera.get(), Some(true));
        tap("Display");
        tap("Analog");
        capture("analog");
        tap("Night");
        capture("night");
        tap("Flip");
        w.set_night_on(true);
        w.set_night_start(23);
        w.set_night_end(0);
        tap("Night schedule");
        capture("schedule");
        assert_eq!(w.get_page(), "screen");
        tap("From +");
        assert_eq!(interval.take(), Some((true, 0, 0)));
        tap("To −");
        assert_eq!(interval.take(), Some((true, 23, 23)));
        w.set_night_start(22);
        w.set_night_end(7);
        capture("schedule-set");
        let (x, y) = accessible_center(w, "Night mode", "Checkbox");
        lane_b_dispatch_tap(w.window(), x, y);
        assert_eq!(interval.take(), Some((false, 22, 7)));
        tap("Back");
        assert_eq!(w.get_page(), "quack-settings");
        tap("Flip");
        tap("Voice");
        capture("record");
        tap("Record a wake word");
        assert!(record.get());
        assert_eq!(w.get_page(), "wake-words");
    }
}

#[test]
fn home_assistant_setup_check_and_recovery_in_both_orientations() {
    use quack::ui::{HaLine, HaPageView};
    use std::{cell::Cell, rc::Rc};
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
    let w = &prepared.screen;
    let out = qa_output_dir(&repo_root());
    std::fs::create_dir_all(&out).unwrap();
    Screen::set_still(w, true);
    Screen::set_clock(w, "07:24");
    Screen::set_state(w, "home");
    Screen::set_quack_voice_configured(w, true);
    let event = Rc::new(Cell::new(""));
    let record = |name| {
        let event = event.clone();
        move || event.set(name)
    };
    Screen::on_ha_check(w, record("check"));
    Screen::on_ha_ok(w, record("open"));
    Screen::on_setup_later(w, record("later"));
    Screen::on_ha_unlink(w, record("unlink"));
    Screen::on_ha_dismiss(w, record("dismiss"));
    let repair = record("repair");
    Screen::on_ha_repair(w, move |id| {
        assert_eq!(id, "dashboard");
        repair();
    });
    let tap = |label| {
        w.window().take_snapshot().unwrap();
        let (x, y) = accessible_center(w, label, "Button");
        lane_b_dispatch_tap(w.window(), x, y);
    };
    let hidden = |label: &str| {
        let (tree, _) = w.qa_ui_tree();
        assert!(!tree["elements"].as_array().unwrap().iter().any(|el| el["label"] == label),
            "{label} must not be available here");
    };
    for (orientation, size) in [("landscape", (1280, 800)), ("portrait", (800, 1280))] {
        prepared.fb_window().unwrap().set_size(slint::PhysicalSize::new(size.0, size.1));
        let capture = |key: &str| render_and_save_at_size(w, &out, &format!("ha-{key}-{orientation}.png"), size);
        Screen::set_ha_page(w, &HaPageView::default());
        Screen::set_page(w, "ha");
        capture("start");
        hidden("Unlink");
        tap("Set up");
        assert_eq!(event.take(), "check");
        Screen::set_page(w, "setup");
        Screen::set_setup(w, "Home Wi-Fi", "ha.example");
        let qr = quack::companion_ui::encode_qr_rgba("https://ha.example/setup-demo", 320).unwrap();
        Screen::set_setup_link(w, Some(Image::from_rgba8(qr)), "", false);
        capture("qr");
        tap("Later");
        assert_eq!(event.take(), "later");
        assert_eq!(Screen::get_page(w), "home");
        Screen::set_page(w, "ha");
        let mut state = HaPageView {
            configured: true,
            rows: vec![
                HaLine {
                    id: "link".into(),
                    label: "Connection".into(),
                    detail: "Connected".into(),
                    ..Default::default()
                },
                HaLine {
                    id: "settings".into(),
                    label: "Device settings".into(),
                    detail: "Ready".into(),
                    ..Default::default()
                },
                HaLine {
                    id: "dashboard".into(),
                    label: "Dashboard".into(),
                    detail: "Needs repair".into(),
                    level: 2,
                    repair: true,
                },
            ],
            ..Default::default()
        };
        Screen::set_ha_page(w, &state);
        capture("status");
        tap("Repair Dashboard");
        assert_eq!(event.take(), "repair");
        tap("Unlink");
        capture("unlink");
        assert_eq!(event.get(), "");
        tap("Cancel");
        assert_eq!(event.get(), "");
        tap("Check and repair");
        assert_eq!(event.take(), "check");
        state.busy = true;
        state.popup = true;
        Screen::set_ha_page(w, &state);
        capture("working");
        hidden("Unlink");
        hidden("Check and repair");
        state.busy = false;
        state.popup = false;
        state.status = "Can’t reach Home Assistant. Check the network and try again.".into();
        Screen::set_ha_page(w, &state);
        capture("error");
        tap("Check again");
        assert_eq!(event.take(), "check");
        state.status.clear();
        state.done = true;
        state.rows.truncate(1);
        Screen::set_ha_page(w, &state);
        capture("done");
        tap("Open Home");
        assert_eq!(event.take(), "open");
        assert_eq!(Screen::get_page(w), "home-app");
    }
}
