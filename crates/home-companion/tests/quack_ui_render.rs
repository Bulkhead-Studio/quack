// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Headless 1280×800 visual QA renderer and layout verifier for all 13 Project Quack screens.
//!
//! Renders PNGs into `<workspace>/out/ui-qa/01..13-*.png` using Slint's software headless renderer
//! (`Kind::Headless`, zero audio playback) and verifies layout invariants across Clock, Voice Mode,
//! Full-Bleed Quack Voices (Sounds), and Apps Launcher modes.

#[path = "support/character_fixtures.rs"]
mod character_fixtures;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use character::{Rgb, State};
use home_companion::presence::{
    COMPACT_CLOCK_WIDTH, GATHERING_DESK_CX, GATHERING_STAGE, GatheringMember, GatheringSpriteLoader,
    MAX_UNIT_HEIGHT, MemberMotion, MemberRole, PresenceConfig, PresenceRoster,
    SPRITE_CACHE_BUDGET_BYTES, StageDirector, StageMood, layout_members_with_heights_in,
};
use home_companion::ui::bidi::wrap_rtl_isolate;
use home_companion::ui::character_switch::{
    CharacterSwitcher, discover_character_packs, load_portrait_thumbnail,
};
use home_companion::ui::renderer::{Kind, prepare_fb};
use home_companion::ui::screen::{load_pose, save_png};
use home_companion::ui::sounds_bench::validate_pack_visual;
use home_companion::ui::{
    CardView, CharacterTileView, FamilySpriteView, HomeControlSheetView, HomeSceneView,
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

fn is_warm_ivory_accent(p: Rgba8Pixel) -> bool {
    // Quiet Hardware default accent: Warm Ivory #EFE9DF (239, 233, 223).
    p.r >= 220 && p.g >= 215 && p.b >= 205 && p.r >= p.g && p.g >= p.b
}

fn find_primary_dock_disc_center_x(buf: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    find_primary_dock_disc_center_x_in(buf, 0, buf.width() as usize)
}

fn find_primary_dock_disc_center_x_in(
    buf: &SharedPixelBuffer<Rgba8Pixel>,
    x0: usize,
    x1: usize,
) -> usize {
    let w = buf.width() as usize;
    let slice = buf.as_slice();
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    for y in 668..750usize {
        for x in x0..x1.min(w) {
            let p = slice[y * w + x];
            if is_warm_ivory_accent(p) {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }
    assert!(min_x < max_x, "expected visible Warm Ivory primary dock disc");
    (min_x + max_x) / 2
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
    save_png(w, &path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
    let meta = std::fs::metadata(&path).expect("saved PNG metadata");
    assert!(
        meta.len() > 2048,
        "PNG {} is unexpectedly tiny ({} bytes)",
        path.display(),
        meta.len()
    );
    let snap = w.window().take_snapshot().expect("snapshot");
    assert_eq!((snap.width(), snap.height()), expected_size, "{filename}");
    snap
}

fn render_all<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    std::fs::create_dir_all(&out_dir).expect("create out/ui-qa");

    // Load Alfred character & flattened poses for stage-left screens.
    let alfred_dir = root.join("characters/alfred");
    let alfred = character::load(&alfred_dir).expect("load alfred character");
    let (idle_rel, idle_crop) = alfred.pose(State::Idle);
    let alfred_idle =
        load_pose(&alfred_dir.join(idle_rel), idle_crop, alfred.background).expect("idle pose");
    let (speak_rel, speak_crop) = alfred.pose(State::Speaking);
    let alfred_speaking = load_pose(&alfred_dir.join(speak_rel), speak_crop, alfred.background)
        .expect("speaking pose");

    // Load 1280x800 full-bleed Sound Pack fixtures.
    let sounds_dir = root.join("crates/spike-ui/fixtures/sounds");
    let duck_img = load_fullbleed_png(&sounds_dir.join("mallard-duck.png"));
    let alien_img = load_fullbleed_png(&sounds_dir.join("alien-underwater.png"));

    // Base shell setup (still=true so all animations settle immediately for deterministic QA frames).
    w.set_still(true);
    w.set_character_name("Alfred");
    w.set_character_background(Color::from_rgb_u8(0x03, 0x05, 0x0d));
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

    // 1. 01-clock-flip-default.png (#000000, character OFF, Flip Clock, unified axis x=640)
    w.clear_sounds_fullbleed();
    w.set_night(false, "", false);
    w.set_character_visible(false);
    w.set_clock_face("flip");
    w.set_page("home");
    w.set_state("home");
    let s1 = render_and_save(w, &out_dir, "01-clock-flip-default.png");
    let bg1 = pixel_at(&s1, 16, 16);
    assert_eq!((bg1.r, bg1.g, bg1.b), (0, 0, 0), "default bg must be #000000");
    let ring1_cx = find_primary_dock_disc_center_x(&s1);
    assert!(ring1_cx.abs_diff(640) <= 3, "clock-flip default disc cx={ring1_cx}");
    assert_eq!(
        count_bright_pixels(&s1, 300, 772, 980, 798, 40),
        0,
        "bottom safe-area margin (y=772..798) must remain clean dark"
    );

    // 2. 02-clock-flip-alfred.png (#03050d seamless with Alfred stage-left, axis x=840)
    w.set_pose(alfred_idle.clone());
    w.set_character_visible(true);
    let s2 = render_and_save(w, &out_dir, "02-clock-flip-alfred.png");
    let bg2 = pixel_at(&s2, 4, 4);
    assert_eq!(
        (bg2.r, bg2.g, bg2.b),
        (0x03, 0x05, 0x0d),
        "character-on bg must be exact #03050d"
    );
    let ring2_cx = find_primary_dock_disc_center_x(&s2);
    assert!(ring2_cx.abs_diff(840) <= 3, "clock-flip alfred disc cx={ring2_cx}");
    assert!(
        count_bright_pixels(&s2, 60, 80, 380, 740, 80) > 2500,
        "Alfred sprite should be visibly painted stage-left"
    );

    // 3. 03-clock-minimal.png (#000000, Refined Minimal Light Clock + pill dock)
    w.set_character_visible(false);
    w.set_clock_face("minimal");
    let s3 = render_and_save(w, &out_dir, "03-clock-minimal.png");
    let bg3 = pixel_at(&s3, 16, 16);
    assert_eq!((bg3.r, bg3.g, bg3.b), (0, 0, 0));
    assert!(count_bright_pixels(&s3, 340, 110, 940, 340, 160) > 4000);
    assert!(find_primary_dock_disc_center_x(&s3).abs_diff(640) <= 3, "clock-minimal disc cx");
    assert_eq!(count_bright_pixels(&s3, 300, 772, 980, 798, 40), 0);

    // 3b. 03b-clock-minimal-alfred.png (#03050d seamless with Alfred stage-left, axis x=840)
    w.set_pose(alfred_idle.clone());
    w.set_character_visible(true);
    let s3b = render_and_save(w, &out_dir, "03b-clock-minimal-alfred.png");
    let bg3b = pixel_at(&s3b, 4, 4);
    assert_eq!((bg3b.r, bg3b.g, bg3b.b), (0x03, 0x05, 0x0d));
    let ring3b_cx = find_primary_dock_disc_center_x(&s3b);
    assert!(ring3b_cx.abs_diff(840) <= 3, "clock-minimal alfred disc cx={ring3b_cx}");
    assert!(count_bright_pixels(&s3b, 60, 80, 380, 740, 80) > 2500);
    assert!(count_bright_pixels(&s3b, 560, 110, 1120, 340, 160) > 3000);
    w.set_character_visible(false);

    // 4. 04-clock-night.png (#000000, dim #5c5750 clock + alarm 07:00, zero bright chrome)
    w.set_clock("23:48");
    w.set_clock_face("night");
    w.set_night(true, "07:00", true);
    let s4 = render_and_save(w, &out_dir, "04-clock-night.png");
    let bg4 = pixel_at(&s4, 16, 16);
    assert_eq!((bg4.r, bg4.g, bg4.b), (0, 0, 0));
    assert_eq!(
        count_bright_pixels(&s4, 0, 0, 1280, 800, 140),
        0,
        "Night mode must have ZERO bright pixels >= 140"
    );
    assert!(
        count_bright_pixels(&s4, 380, 240, 900, 520, 50) > 2000,
        "Night clock and alarm should be softly visible"
    );

    // Restore daytime clock for subsequent screens
    w.set_night(false, "", false);
    w.set_clock("07:24");
    w.set_clock_face("flip");

    // 5. 05-voice-listening.png (#000000, cyan wave centered at x=640, thin cyan-ring Stop)
    w.set_character_visible(false);
    w.set_wave(&tapered_wave(55, 0.78));
    w.set_heard("");
    w.set_answer("");
    w.set_voice_tool_pill("", true, false);
    w.set_state("listening");
    let s5 = render_and_save(w, &out_dir, "05-voice-listening.png");
    let bg5 = pixel_at(&s5, 16, 16);
    assert_eq!((bg5.r, bg5.g, bg5.b), (0, 0, 0));
    assert!(
        count_bright_pixels(&s5, 340, 140, 940, 320, 140) > 1500,
        "Listening cyan sound waves must render visibly"
    );

    // 6. 06-voice-hebrew-tool.png (#000000, Hebrew RTL utterance/reply + green-dot Undo pill)
    w.set_character_visible(false);
    w.set_wave(&tapered_wave(55, 0.85));
    w.set_heard(&wrap_rtl_isolate("כבה את האור במטבח"));
    w.set_answer(&wrap_rtl_isolate("כיביתי את האור במטבח."));
    w.set_voice_tool_pill("Kitchen light · Off", true, true);
    w.set_state("speaking");
    let s6 = render_and_save(w, &out_dir, "06-voice-hebrew-tool.png");
    assert!(count_bright_pixels(&s6, 260, 300, 1020, 560, 140) > 2000);

    // 7. 07-voice-russian-creating.png (#03050d + Alfred speaking stage-left, Cyrillic + gold creating pill)
    w.set_pose(alfred_speaking);
    w.set_character_visible(true);
    w.set_wave(&tapered_wave(55, 0.82));
    w.set_heard("Покажи утку в пещере");
    w.set_answer("Хорошо, создаю утку в пещере…");
    w.set_voice_tool_pill("Creating \"Duck in a cave\"", false, false);
    w.set_state("speaking");
    let s7 = render_and_save(w, &out_dir, "07-voice-russian-creating.png");
    let bg7 = pixel_at(&s7, 4, 4);
    assert_eq!((bg7.r, bg7.g, bg7.b), (0x03, 0x05, 0x0d));
    assert!(
        count_bright_pixels(&s7, 60, 80, 380, 740, 80) > 2500,
        "Alfred speaking sprite must remain visible stage-left in Voice Mode"
    );
    assert!(count_bright_pixels(&s7, 480, 300, 1200, 560, 140) > 2000);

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

    // 9. 09-sounds-duck-controls.png (Full-bleed Mallard Duck, controls ON: Back + Dice/Replay/Stop + toast)
    w.set_sounds_fullbleed(
        "Mallard Duck",
        &duck_sub,
        duck_img,
        false,
        "Duck in a cave",
    );
    w.set_sounds_controls_visible(true);
    let s9 = render_and_save(w, &out_dir, "09-sounds-duck-controls.png");
    assert!(
        count_bright_pixels(&s9, 980, 680, 1250, 770, 140) > 600,
        "Lower-right icon-only glass controls must be visible when toggled ON"
    );

    // 10. 10-sounds-alien-generated.png (Full-bleed Tiny Alien Underwater, generated=true sparkle badge)
    let alien_sub = format!(
        "{} · Пришелец под водой",
        wrap_rtl_isolate("חייזר קטן מתחת למים")
    );
    w.set_sounds_controls_visible(false);
    w.set_sounds_fullbleed("Tiny Alien Underwater", &alien_sub, alien_img, true, "");
    let s10 = render_and_save(w, &out_dir, "10-sounds-alien-generated.png");
    assert!(
        count_bright_pixels(&s10, 1136, 28, 1180, 72, 160) > 40,
        "AI-generated sparkle badge must be visible at top-right"
    );

    // Clear Sounds overlay for Apps Launcher tests.
    w.clear_sounds_fullbleed();
    // Explicitly leave character_visible=true to verify Apps NEVER renders Alfred or #03050d!
    w.set_pose(alfred_idle);
    w.set_character_visible(true);
    w.set_ha_configured(true);
    w.set_page("apps");

    // 11. 11-apps-carousel.png
    w.set_apps_layout("carousel");
    let s11 = render_and_save(w, &out_dir, "11-apps-carousel.png");
    let bg11 = pixel_at(&s11, 16, 200);
    assert_eq!(
        (bg11.r, bg11.g, bg11.b),
        (0, 0, 0),
        "Apps must always use pure #000000 and never show character"
    );
    assert!(count_bright_pixels(&s11, 160, 140, 1120, 660, 100) > 2000);

    // 12. 12-apps-watch.png
    w.set_apps_layout("watch");
    let s12 = render_and_save(w, &out_dir, "12-apps-watch.png");
    let bg12 = pixel_at(&s12, 16, 200);
    assert_eq!((bg12.r, bg12.g, bg12.b), (0, 0, 0));
    assert!(count_bright_pixels(&s12, 160, 140, 1120, 660, 100) > 2000);

    // 13. 13-apps-grid.png
    w.set_apps_layout("grid");
    let s13 = render_and_save(w, &out_dir, "13-apps-grid.png");
    let bg13 = pixel_at(&s13, 16, 200);
    assert_eq!((bg13.r, bg13.g, bg13.b), (0, 0, 0));
    assert!(count_bright_pixels(&s13, 160, 140, 1120, 660, 100) > 2000);
}

#[test]
fn render_all_13_quack_ui_screens() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_all(&prepared.screen);
    verify_dynamic_family_character_switching(&prepared.screen);
    render_sounds_library_grid(&prepared.screen);
    render_family_props_and_character_library(&prepared.screen);
    render_jobs_progress_and_reactive_generating_tiles(&prepared.screen);
    render_v0_apps_and_calendar_glance(&prepared.screen);
}

// Optional local visual QA with installed kits in adult, adult, child, pet order.
#[test]
fn render_gathering_screenshot() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_gathering(&prepared.screen);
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
    render_refined_minimal_portrait(&prepared.screen, &root, &out_dir);
}

fn render_refined_minimal_portrait(w: &impl Screen, root: &Path, out_dir: &Path) {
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

    let sp = render_and_save_at_size(w, out_dir, "03c-clock-minimal-portrait.png", (800, 1280));
    let bgp = pixel_at(&sp, 16, 16);
    assert_eq!((bgp.r, bgp.g, bgp.b), (0, 0, 0));
    assert!(count_bright_pixels(&sp, 180, 120, 620, 560, 160) > 4000);
    // Verify centered Warm Ivory primary disc in portrait pill dock (y=1150..1226, x=400).
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    let slice = sp.as_slice();
    for y in 1150..1226usize {
        for x in 320..480usize {
            let p = slice[y * 800 + x];
            if is_warm_ivory_accent(p) {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }
    assert!(min_x < max_x, "portrait dock primary disc missing");
    assert!(((min_x + max_x) / 2).abs_diff(400) <= 3);

    // Portrait calm (no cards) + Alfred stage-lower.
    let alfred_dir = root.join("characters/alfred");
    let alfred = character::load(&alfred_dir).expect("load alfred character");
    let (idle_rel, idle_crop) = alfred.pose(State::Idle);
    let alfred_idle =
        load_pose(&alfred_dir.join(idle_rel), idle_crop, alfred.background).expect("idle pose");
    w.set_character_background(Color::from_rgb_u8(0x03, 0x05, 0x0d));
    w.set_pose(alfred_idle);
    w.set_cards(&[]);
    w.set_character_visible(true);
    let spa = render_and_save_at_size(
        w,
        out_dir,
        "03d-clock-minimal-portrait-alfred.png",
        (800, 1280),
    );
    let bgpa = pixel_at(&spa, 4, 4);
    assert_eq!((bgpa.r, bgpa.g, bgpa.b), (0x03, 0x05, 0x0d));
    assert!(count_bright_pixels(&spa, 200, 100, 600, 270, 160) > 2500);
}

fn render_gathering(w: &impl Screen) {
    let root = repo_root();
    let out = qa_output_dir(&root);
    let (packs, ids) = match std::env::var("QUACK_GATHERING_IDS") {
        Ok(ids) => (
            std::env::var_os("QUACK_GATHERING_CHARACTERS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("characters")),
            ids,
        ),
        Err(_) => {
            let packs = out.join("gathering-fixtures");
            character_fixtures::install(&packs, &root.join("characters"));
            (packs, "alex,sam,kid,pup".to_string())
        }
    };
    let ids: Vec<String> = ids.split(',').map(String::from).collect();
    assert_eq!(ids.len(), 4);
    let cfg = PresenceConfig {
        roles: ids.iter().cloned().zip([
            MemberRole::Adult, MemberRole::Adult, MemberRole::Child, MemberRole::Pet,
        ]).collect(),
        heights: ids.iter().cloned().zip([180.0, 155.0, 105.0, 45.0]).collect(),
        ..PresenceConfig::default()
    };
    let kits = discover_character_packs(&packs);
    let roster = PresenceRoster::from_entities([], &kits, &cfg);
    let members = roster.gathering_with_selection(false, &ids, &Default::default());
    assert_eq!(members.len(), 4);

    let mut loader = GatheringSpriteLoader::new(SPRITE_CACHE_BUDGET_BYTES).unwrap();
    loader.request(&members);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !loader.all_ready(&members) && Instant::now() < deadline {
        loader.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
    let layout = |cast: &[GatheringMember]| {
        layout_members_with_heights_in(
            cast,
            false,
            State::Idle,
            |member| Some(loader.peek(member).expect("decoded idle sprite").aspect()),
            |member| cfg.heights.get(&member.slug).copied(),
            |member| roster.kit_sleep_scale(&member.slug),
        )
    };
    let slots = layout(&members);
    let mut reversed_members = members.clone();
    reversed_members.reverse();
    let reversed_slots = layout(&reversed_members);
    let adult_height = slots[0].height;
    let clock_left = GATHERING_DESK_CX - COMPACT_CLOCK_WIDTH / 2;
    assert!((1..=MAX_UNIT_HEIGHT).contains(&adult_height));
    for ((member, slot), reversed_slot) in members.iter().zip(&slots).zip(reversed_slots.iter().rev()) {
        let proportional_height = (adult_height as f32 * cfg.heights[&member.slug] / 180.0).round() as i32;
        assert!(slot.height.abs_diff(proportional_height) <= 1, "non-proportional slot: {slot:?}");
        assert!(slot.height.abs_diff(reversed_slot.height) <= 1, "depth order resized {slot:?}");
        assert!(slot.x >= GATHERING_STAGE.x && slot.y >= GATHERING_STAGE.y);
        assert!(slot.right() <= GATHERING_STAGE.right() && slot.bottom() <= GATHERING_STAGE.bottom());
        assert!(slot.right() < clock_left, "slot reaches the Flip Clock: {slot:?}");
    }
    for (member, slot) in members.iter().zip(&slots) {
        let sprite = loader.peek(member).expect("decoded idle sprite");
        println!(
            "{} sprite {}×{} px, drawn {}×{} px",
            member.role.as_str(), sprite.width, sprite.height, slot.width, slot.height,
        );
    }
    println!("Total sprite cache: {} bytes", loader.cached_bytes());
    let sprites = members.iter().zip(slots).map(|(member, slot)| FamilySpriteView {
        id: member.slug.clone(),
        name: member.name.clone(),
        image: loader.peek(member).expect("decoded idle sprite").image.clone(),
        slot,
        leaving: false,
    }).collect::<Vec<_>>();

    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_clock_face("flip");
    w.set_clock("07:24");
    w.set_state("home");
    w.set_page("home");
    w.set_cards(&[]);
    w.set_weather(None);
    w.set_music(None);
    w.set_character_background(Color::from_rgb_u8(3, 5, 13));
    w.set_character_visible(true);
    w.set_family_stage(&sprites);
    let daylight = render_and_save(w, &out, "group-4.png");
    assert_eq!(sprites.iter().map(|sprite| sprite.slot.bottom()).max(), Some(GATHERING_STAGE.bottom()));

    w.set_still(false);
    slint::platform::update_timers_and_animations();
    std::thread::sleep(Duration::from_millis(440));
    slint::platform::update_timers_and_animations();
    let previous = w.window().take_snapshot().expect("settled gathering frame");
    let same_stage = |left, right| {
        (GATHERING_STAGE.y as usize..GATHERING_STAGE.bottom() as usize).all(|y| {
            (GATHERING_STAGE.x as usize..GATHERING_STAGE.right() as usize)
                .all(|x| pixel_at(left, x, y) == pixel_at(right, x, y))
        })
    };
    assert!(same_stage(&daylight, &previous), "cast moved without a stage cue");
    let mut director = StageDirector::new(18, 40).unwrap();
    let now = Instant::now();
    director.sync(now, StageMood::Idle, &members, None);
    let (solo, _) = director.trigger_heartbeat_now(now).expect("idle solo");
    let motion = |director: &StageDirector, at| {
        members.iter().enumerate().map(|(index, member)| {
            (member.slug.clone(), director.member_motion(at, member, index), None)
        }).collect::<Vec<_>>()
    };
    let sample_time = now + Duration::from_millis(200);
    let idle_motion = motion(&director, sample_time);
    for (id, sample, _) in &idle_motion {
        assert_eq!(*sample != MemberMotion::default(), id == &solo);
    }
    w.update_family_motion(&idle_motion);
    let animated = w.window().take_snapshot().expect("idle solo gathering frame");
    assert!(!same_stage(&animated, &previous), "the idle solo did not render");

    w.set_still(true);
    director.sync(sample_time, StageMood::Dnd, &members, None);
    assert!(director.active_solo().is_none(), "DND should stop the active solo");
    w.update_family_motion(&motion(&director, sample_time));
    w.set_dnd(true, "Focus · Do Not Disturb");
    let dnd = render_and_save(w, &out, "group-4-dnd.png");
    assert!(count_bright_pixels(&dnd, 714, 20, 1166, 56, 100) > 100);
    assert!((0..800).all(|y| (0..624).all(|x| pixel_at(&dnd, x, y) == pixel_at(&daylight, x, y))));
    w.set_dnd(false, "");

    w.set_music(Some(&MusicView {
        title: "Clair de lune".into(),
        artist: "Debussy".into(),
        album: String::new(),
        source: "AirPlay".into(),
    }));
    let cover = load_rgba_png(&root.join("crates/spike-ui/fixtures/youtube/airplay-cover.png"));
    w.set_music_cover(Some(cover), false);
    w.set_page("airplay");
    render_and_save(w, &out, "group-4-music.png");
    w.set_music(None);
    w.set_music_cover(None, false);
    w.set_page("home");

    w.set_still(false);
    w.set_night(true, "07:00", true);
    w.set_clock_face("night");
    let night = render_and_save(w, &out, "group-4-night.png");
    assert_eq!(count_bright_pixels(&night, 0, 0, 624, 800, 140), 0);
    let bg = pixel_at(&daylight, 0, 0);
    for y in 0..800 {
        for x in 0..624 {
            let day = pixel_at(&daylight, x, y);
            let dim = pixel_at(&night, x, y);
            for (day, dim, bg) in [(day.r, dim.r, bg.r), (day.g, dim.g, bg.g), (day.b, dim.b, bg.b)] {
                let expected = (f32::from(day) * 0.42 + f32::from(bg) * 0.58).round() as u8;
                assert!(dim.abs_diff(expected) <= 3, "Night overlap at ({x}, {y})");
            }
        }
    }
    std::thread::sleep(Duration::from_millis(220));
    slint::platform::update_timers_and_animations();
    let later = w.window().take_snapshot().expect("night frame");
    assert!(night.as_slice() == later.as_slice(), "Night must remain still");

    w.set_still(true);
    w.set_night(false, "", false);
    w.set_clock_face("flip");
    w.set_pose(sprites[0].image.clone());
    w.set_color_listening(Color::from_rgb_u8(0x28, 0xc8, 0xe6));
    w.set_wave(&tapered_wave(55, 0.78));
    w.set_state("listening");
    let voice = render_and_save(w, &out, "group-4-listening.png");
    w.set_family_stage(&[]);
    let single = w.window().take_snapshot().expect("single listening character");
    assert!(voice.as_slice() == single.as_slice(), "Voice must use the selected companion");
}

fn write_family_pose_png(path: &Path, width: u32, height: u32) {
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            // Pure #000000 matte background with a stylized obsidian-and-gold portrait silhouette.
            let cx = width as f32 * 0.5;
            let dx = x as f32 - cx;
            let dy_head = y as f32 - height as f32 * 0.24;
            let in_head = (dx * dx + dy_head * dy_head) <= (width as f32 * 0.13).powi(2);
            let dy_body = y as f32 - height as f32 * 0.65;
            let in_torso = y >= (height as f32 * 0.38) as u32
                && y <= (height as f32 * 0.92) as u32
                && (dx / (width as f32 * 0.24)).powi(2) + (dy_body / (height as f32 * 0.32)).powi(2)
                    <= 1.0;
            let on_collar = y >= (height as f32 * 0.37) as u32
                && y <= (height as f32 * 0.42) as u32
                && dx.abs() < width as f32 * 0.08;
            let (r, g, b) = if on_collar {
                (0xd4, 0xab, 0x63) // warm gold collar accent
            } else if in_head {
                (0xd9, 0xbe, 0xa0) // warm portrait tone
            } else if in_torso {
                (0x1c, 0x20, 0x2a) // quiet obsidian coat
            } else {
                (0x00, 0x00, 0x00) // exact #000000 matte background
            };
            let off = ((y * width + x) * 4) as usize;
            pixels[off] = r;
            pixels[off + 1] = g;
            pixels[off + 2] = b;
            pixels[off + 3] = 255;
        }
    }
    let file = std::fs::File::create(path).expect("create family pose png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("write family png header");
    writer.write_image_data(&pixels).expect("write family png");
}

fn create_temp_family_character_pack(root: &Path) {
    let dir = root.join("family-member");
    let poses = dir.join("poses");
    std::fs::create_dir_all(&poses).expect("create temp family poses dir");
    std::fs::write(
        dir.join("character.toml"),
        r##"format = 1
id = "family-member"
name = "Riley"
license = "CC0-1.0"
authors = ["Project Quack"]
languages = ["en"]
wake_word = "Hey Quack"
crop = [128, 0, 640, 800]
mouth = [330, 170, 440, 230]

[colors]
background = "#000000"
idle = "#d4ab63"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Say \"Hey Quack\""
listening = "I'm listening…"
thinking = "Thinking…"
error = "I didn't catch that"
offline = "Offline"
"##,
    )
    .expect("write family character.toml");

    for state in ["idle", "listening", "thinking", "speaking", "error"] {
        write_family_pose_png(&poses.join(format!("{state}.png")), 768, 800);
    }
}

fn verify_dynamic_family_character_switching<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let tmp_chars = std::env::temp_dir().join(format!("quack-family-switch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_chars);
    create_temp_family_character_pack(&tmp_chars);

    // Discovery sees both the built-in Alfred pack (#03050d) and the family pack (#000000).
    let discovered_tmp = discover_character_packs(&tmp_chars);
    assert_eq!(discovered_tmp.len(), 1);
    assert_eq!(discovered_tmp[0].id, "family-member");
    assert_eq!(discovered_tmp[0].background, Rgb(0, 0, 0));

    let mut switcher =
        CharacterSwitcher::new(vec![root.join("characters"), tmp_chars.clone()]).expect("switcher");
    assert_eq!(
        switcher.active_decoded_bytes(),
        0,
        "characters start off with zero decoded bitmaps in RAM"
    );

    // Prepare daytime Flip Clock home screen.
    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_clock("07:24");
    w.set_clock_face("flip");
    w.set_page("home");
    w.set_state("home");
    w.set_character_visible(false);

    // 1. Live switch to Alfred (#03050d) off the UI thread.
    switcher
        .request_switch(w, "alfred", "en")
        .expect("queue alfred");
    let loaded_id = switcher
        .wait_and_apply(w, State::Idle, Duration::from_secs(10))
        .expect("apply alfred");
    assert_eq!(loaded_id, "alfred");
    assert_eq!(switcher.active_id(), Some("alfred"));
    assert_eq!(switcher.active_background(), Some(Rgb(0x03, 0x05, 0x0d)));
    let alfred_bytes = switcher.active_decoded_bytes();
    assert!(alfred_bytes > 0, "alfred bitmaps decoded");
    assert_eq!(w.get_character_id(), "alfred");

    // While character_visible == false, window stays pure #000000 even with Alfred loaded.
    let snap_off = w.window().take_snapshot().expect("snapshot off");
    let bg_off = pixel_at(&snap_off, 4, 4);
    assert_eq!((bg_off.r, bg_off.g, bg_off.b), (0, 0, 0));

    // Show Alfred: window switches seamlessly to #03050d.
    w.set_character_visible(true);
    let snap_alfred = w.window().take_snapshot().expect("snapshot alfred");
    let bg_alfred = pixel_at(&snap_alfred, 4, 4);
    assert_eq!((bg_alfred.r, bg_alfred.g, bg_alfred.b), (0x03, 0x05, 0x0d));

    // 2. Live switch to family-member (#000000): decode-first keeps Alfred visible with ZERO
    // blank flash while family-member decodes off the UI thread.
    switcher
        .request_switch(w, "family-member", "en")
        .expect("queue family-member");
    assert_eq!(
        switcher.active_id(),
        Some("alfred"),
        "outgoing character must remain visible while incoming pack decodes off-thread"
    );
    assert_eq!(switcher.active_decoded_bytes(), alfred_bytes);

    let loaded_family = switcher
        .wait_and_apply(w, State::Idle, Duration::from_secs(10))
        .expect("apply family-member");
    assert_eq!(loaded_family, "family-member");
    assert_eq!(switcher.active_id(), Some("family-member"));
    assert_eq!(switcher.active_background(), Some(Rgb(0, 0, 0)));
    assert_eq!(w.get_character_id(), "family-member");
    assert!(
        switcher.is_transitioning(),
        "300ms crossfade holds outgoing pose until transition completes"
    );
    assert_eq!(switcher.outgoing_decoded_bytes(), alfred_bytes);

    // Finish the 300ms transition: outgoing Alfred bitmaps are evicted immediately -> flat 1-Pack RAM.
    switcher.finish_transition(w);
    assert!(!switcher.is_transitioning());
    assert_eq!(switcher.outgoing_decoded_bytes(), 0);
    assert_eq!(switcher.last_evicted_id(), Some("alfred"));
    assert_eq!(switcher.evicted_count(), 1);
    let family_bytes = switcher.active_decoded_bytes();
    assert!(family_bytes > 0 && family_bytes < alfred_bytes * 2);

    // Render 1280x800 headless screenshot with family-member on pure #000000 (zero seam!).
    let s14 = render_and_save(w, &out_dir, "14-character-switch-family.png");
    let bg_family = pixel_at(&s14, 4, 4);
    assert_eq!(
        (bg_family.r, bg_family.g, bg_family.b),
        (0, 0, 0),
        "family-member pure-black background must render seamlessly as #000000"
    );
    assert!(
        count_bright_pixels(&s14, 80, 100, 380, 720, 80) > 1500,
        "family-member portrait should be visibly painted stage-left"
    );
    assert!(find_primary_dock_disc_center_x(&s14).abs_diff(840) <= 3);

    // 3. Switch live BACK to Alfred (#03050d): decode-first, crossfade, then post-transition eviction.
    switcher
        .request_switch(w, "alfred", "en")
        .expect("queue alfred again");
    assert_eq!(switcher.active_id(), Some("family-member"));

    switcher
        .wait_and_apply(w, State::Idle, Duration::from_secs(10))
        .expect("re-apply alfred");
    assert_eq!(switcher.active_id(), Some("alfred"));
    assert_eq!(switcher.active_background(), Some(Rgb(0x03, 0x05, 0x0d)));
    assert_eq!(switcher.outgoing_decoded_bytes(), family_bytes);

    switcher.finish_transition(w);
    assert_eq!(switcher.outgoing_decoded_bytes(), 0);
    assert_eq!(switcher.last_evicted_id(), Some("family-member"));
    assert_eq!(switcher.evicted_count(), 2);
    assert_eq!(switcher.active_decoded_bytes(), alfred_bytes);

    let snap_back = w.window().take_snapshot().expect("snapshot back to alfred");
    let bg_back = pixel_at(&snap_back, 4, 4);
    assert_eq!((bg_back.r, bg_back.g, bg_back.b), (0x03, 0x05, 0x0d));

    // Toggling characters OFF evicts the remaining active character too (0 bytes in RAM).
    switcher.evict_active(w);
    assert_eq!(switcher.active_decoded_bytes(), 0);
    assert_eq!(switcher.outgoing_decoded_bytes(), 0);
    assert_eq!(switcher.last_evicted_id(), Some("alfred"));

    let _ = std::fs::remove_dir_all(&tmp_chars);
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

fn render_sounds_library_grid<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let thumbs_dir = root.join("crates/spike-ui/fixtures/sounds/thumbs");

    let packs = vec![
        // Row 1: Pinned favorites first (protected from 112 MiB LRU eviction).
        SoundPackTileView {
            id: "mallard-duck".into(),
            title: "Mallard Duck".into(),
            subtitle: format!("{} · Утка", wrap_rtl_isolate("ברווז")),
            thumb: load_thumb_320x200(&thumbs_dir.join("mallard-duck.png")),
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
    ];

    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    // Keep character_visible=true to prove Sounds Library NEVER shows the character.
    w.set_character_visible(true);
    w.set_sounds_library_packs(&packs);
    w.set_state("home");
    w.set_page("sounds-library");

    let s15 = render_and_save(w, &out_dir, "15-sounds-library-grid.png");
    let bg15 = pixel_at(&s15, 16, 200);
    assert_eq!(
        (bg15.r, bg15.g, bg15.b),
        (0, 0, 0),
        "Sounds Library must use pure #000000 and never show character"
    );
    assert!(
        count_bright_pixels(&s15, 82, 102, 1198, 590, 120) > 25_000,
        "3x2 Sounds Library thumbnail grid must render rich visual tiles"
    );
    assert_eq!(
        count_bright_pixels(&s15, 300, 772, 980, 798, 40),
        0,
        "Sounds Library bottom safe-area margin (y=772..798) must remain clean dark"
    );
}

fn render_family_props_and_character_library<S: Screen>(w: &S) {
    let root = repo_root();
    let chars_root = qa_output_dir(&root).join("character-fixtures");
    character_fixtures::install(&chars_root, &root.join("characters"));
    let out_dir = qa_output_dir(&root);

    // 1. Discover all 5 fixture character kits: alfred, alex, sam, pup, kid.
    let discovered = discover_character_packs(&chars_root);
    for expected in ["alfred", "alex", "sam", "pup", "kid"] {
        assert!(
            discovered.iter().any(|p| p.id == expected),
            "expected installed kit '{expected}' in {}",
            chars_root.display()
        );
    }

    // Verify per-state crop_override is respected (e.g., kid offline/sleeping vs idle).
    let kid = character::load(&chars_root.join("kid")).expect("load kid");
    let (_, kid_idle_crop) = kid.pose(State::Idle);
    let (_, kid_offline_crop) = kid.pose(State::Offline);
    assert_ne!(
        kid_idle_crop, kid_offline_crop,
        "kid crop_override must yield distinct offline crop"
    );

    // 2. Live switch to fixture kit `alex` and render with unified x=840 Flip Clock right column
    // -> 16-character-family-props.png.
    let mut switcher = CharacterSwitcher::new(vec![chars_root.clone()]).expect("switcher");
    switcher
        .request_switch(w, "alex", "en")
        .expect("switch to alex");
    let loaded = switcher
        .wait_and_apply(w, State::Idle, Duration::from_secs(10))
        .expect("apply alex");
    assert_eq!(loaded, "alex");
    assert!(switcher.is_fully_hydrated());
    assert_eq!(switcher.active_accent(), Some(Rgb(0x6b, 0x8e, 0x7b)));
    switcher.finish_transition(w);

    w.clear_sounds_fullbleed();
    w.set_still(true);
    w.set_night(false, "", false);
    w.set_clock("07:24");
    w.set_date("Tuesday 24 November");
    w.set_weather(Some(("partlycloudy", "Partly cloudy", "21°")));
    w.set_clock_face("flip");
    w.set_cards(&[CardView {
        kind: "timer",
        title: "Pasta".into(),
        text: String::new(),
        left: "04:12".into(),
        remaining: 0.68,
        paused: false,
    }]);
    w.set_music(Some(&MusicView {
        title: "Clair de lune".into(),
        artist: "Debussy".into(),
        album: String::new(),
        source: "AirPlay".into(),
    }));
    w.set_music_cover(None, false);
    w.set_dnd(false, "");
    w.set_character_visible(true);
    w.set_state("home");
    w.set_page("home");

    let s16 = render_and_save(w, &out_dir, "16-character-family-props.png");
    let bg16 = pixel_at(&s16, 4, 4);
    assert_eq!((bg16.r, bg16.g, bg16.b), (0x03, 0x05, 0x0d));
    assert!(find_primary_dock_disc_center_x_in(&s16, 520, 1280).abs_diff(840) <= 3);
    assert!(
        count_bright_pixels(&s16, 120, 180, 340, 720, 45) > 10_000,
        "alex pose should render cleanly on stage-left"
    );

    // Switch live to `sam`, finish transition, and verify old `alex` evicted cleanly.
    switcher
        .request_switch(w, "sam", "en")
        .expect("switch to sam");
    switcher
        .wait_and_apply(w, State::Idle, Duration::from_secs(10))
        .expect("apply sam");
    assert!(switcher.is_fully_hydrated());
    assert_eq!(switcher.active_accent(), Some(Rgb(0x8b, 0x7a, 0xa8)));
    switcher.finish_transition(w);
    assert_eq!(switcher.outgoing_decoded_bytes(), 0);
    assert_eq!(switcher.last_evicted_id(), Some("alex"));

    // Clean up music state before rendering Character Library.
    w.set_music(None);

    // 3. Render Character Library (pure #000000, character stage OFF) showing all 5 fixture kits
    // with compact downscaled portrait thumbnails (NOT 1024x1024), active gold ring, and toggles.
    let order = ["alfred", "alex", "sam", "pup", "kid"];
    let mut tiles = Vec::with_capacity(order.len());
    for id in order {
        let pack = discovered
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing pack {id}"));
        let thumb = load_portrait_thumbnail(pack, 204, 280).expect("load portrait thumbnail");
        let sz = thumb.size();
        assert!(
            sz.width <= 204 && sz.height <= 280,
            "character library thumbnail for {id} must be compact (got {}x{})",
            sz.width,
            sz.height
        );
        tiles.push(CharacterTileView {
            id: pack.id.clone(),
            name: pack.name.clone(),
            bg: Color::from_rgb_u8(pack.background.0, pack.background.1, pack.background.2),
            thumb,
            active: pack.id == "alex",
            enabled: pack.id != "kid",
            ..Default::default()
        });
    }

    w.set_character_library_tiles(&tiles);
    w.set_character_ready_text("New kit ready · Kid");
    w.set_character_visible(true); // Prove Character Library NEVER shows stage-left character!
    w.set_state("home");
    w.set_page("character-library");

    let s17 = render_and_save(w, &out_dir, "17-character-library.png");
    let bg17 = pixel_at(&s17, 16, 200);
    assert_eq!(
        (bg17.r, bg17.g, bg17.b),
        (0, 0, 0),
        "Character Library must render on pure #000000 with character stage OFF"
    );
    assert!(
        count_bright_pixels(&s17, 90, 148, 1190, 560, 80) > 15_000,
        "Character Library must visibly render all 5 portrait cards"
    );
    assert_eq!(
        count_bright_pixels(&s17, 300, 772, 980, 798, 40),
        0,
        "Character Library bottom safe-area margin (y=772..798) must remain clean dark"
    );

    switcher.evict_active(w);
    assert_eq!(switcher.active_decoded_bytes(), 0);
}

fn render_jobs_progress_and_reactive_generating_tiles<S: Screen>(w: &S) {
    let root = repo_root();
    let out_dir = qa_output_dir(&root);
    let chars_root = qa_output_dir(&root).join("character-fixtures");
    character_fixtures::install(&chars_root, &root.join("characters"));
    let thumbs_dir = root.join("crates/spike-ui/fixtures/sounds/thumbs");

    let running_grandma = JobCardView {
        id: "job-char-grandma".into(),
        kind: "character.create".into(),
        label: "Creating “Grandma”".into(),
        status: "running".into(),
        stage: "Pose 4/8".into(),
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

    // 18. 18-clock-jobs-progress.png (Pure #000000 Flip Clock with Running + Ready job cards)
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
    w.set_jobs(&[running_grandma.clone(), ready_duck_cave.clone()]);
    w.set_state("home");
    w.set_page("home");

    let s18 = render_and_save(w, &out_dir, "18-clock-jobs-progress.png");
    let bg18 = pixel_at(&s18, 16, 16);
    assert_eq!((bg18.r, bg18.g, bg18.b), (0, 0, 0));
    assert!(find_primary_dock_disc_center_x(&s18).abs_diff(640) <= 3);
    assert!(
        count_bright_pixels(&s18, 320, 412, 960, 595, 110) > 1800,
        "Running and Ready job cards must render crisply in Clock stack"
    );
    assert_eq!(
        count_bright_pixels(&s18, 300, 772, 980, 798, 40),
        0,
        "Clock with 2 job cards must preserve clean bottom safe-area margin (y=772..798)"
    );

    // 19. 19-jobs-offhome-arc.png (Off-home Apps Grid with ONLY quiet warm-gold circular progress arc)
    w.set_apps_layout("grid");
    w.set_ha_configured(true);
    w.set_page("apps");
    let s19 = render_and_save(w, &out_dir, "19-jobs-offhome-arc.png");
    let bg19 = pixel_at(&s19, 16, 200);
    assert_eq!((bg19.r, bg19.g, bg19.b), (0, 0, 0));
    assert!(
        count_bright_pixels(&s19, 1134, 26, 1184, 76, 140) > 50,
        "Quiet warm-gold corner progress arc must appear just left of top-right corner icon"
    );

    // 20. 20-jobs-sheet-overlay.png (Mint Background tasks overlay sheet: Running, Ready, Failed)
    w.set_jobs(&[running_grandma, ready_duck_cave, failed_spaceship]);
    w.set_jobs_sheet_open(true);
    let s20 = render_and_save(w, &out_dir, "20-jobs-sheet-overlay.png");
    assert!(
        count_bright_pixels(&s20, 260, 180, 1020, 620, 120) > 4000,
        "Jobs overlay sheet must render Running, Ready, and Failed rows clearly"
    );
    w.set_jobs_sheet_open(false);
    w.set_jobs(&[]);

    // 21. 21-character-library-generating.png + reactive in-place VecModel upsert verification
    let discovered = discover_character_packs(&chars_root);
    let mut char_tiles = Vec::new();
    for id in ["alfred", "alex", "sam", "pup"] {
        let pack = discovered
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing pack {id}"));
        let thumb = load_portrait_thumbnail(pack, 204, 280).expect("load thumb");
        char_tiles.push(CharacterTileView {
            id: pack.id.clone(),
            name: pack.name.clone(),
            bg: Color::from_rgb_u8(pack.background.0, pack.background.1, pack.background.2),
            thumb,
            active: pack.id == "alex",
            enabled: true,
            ..Default::default()
        });
    }
    w.set_character_library_tiles(&char_tiles);
    w.set_character_ready_text("");
    assert_eq!(w.character_tile_count(), 4);

    // Append an in-place generating card for "Grandma" (Pose 4/8, 50%).
    let gen_idx = w.upsert_character_tile(CharacterTileView {
        id: "grandma".into(),
        name: "Grandma".into(),
        bg: Color::from_rgb_u8(0x03, 0x05, 0x0d),
        thumb: Image::default(),
        active: false,
        enabled: true,
        family_group_included: false,
        generating: true,
        stage: "Pose 4/8".into(),
        progress: 0.50,
        just_settled: false,
        ..Default::default()
    });
    assert_eq!(gen_idx, 4);
    assert_eq!(w.character_tile_count(), 5);

    w.set_page("character-library");
    let s21 = render_and_save(w, &out_dir, "21-character-library-generating.png");
    let bg21 = pixel_at(&s21, 16, 200);
    assert_eq!((bg21.r, bg21.g, bg21.b), (0, 0, 0));
    assert!(
        count_bright_pixels(&s21, 980, 200, 1190, 500, 110) > 400,
        "In-place generating card ('Grandma · Pose 4/8') must be visibly rendered in slot 5"
    );

    // Simulate off-UI-thread thumbnail decode completing -> in-place VecModel::set_row_data morph!
    let kid_pack = discovered.iter().find(|p| p.id == "kid").unwrap();
    let settled_thumb = load_portrait_thumbnail(kid_pack, 204, 280).expect("decode thumb");
    let settled_idx = w.upsert_character_tile(CharacterTileView {
        id: "grandma".into(),
        name: "Grandma".into(),
        bg: Color::from_rgb_u8(0x03, 0x05, 0x0d),
        thumb: settled_thumb,
        active: false,
        enabled: true,
        family_group_included: true,
        generating: false,
        stage: String::new(),
        progress: 1.0,
        just_settled: true,
        ..Default::default()
    });
    assert_eq!(
        settled_idx, gen_idx,
        "in-place upsert must update the exact same grid index without model replacement"
    );
    assert_eq!(
        w.character_tile_count(),
        5,
        "in-place upsert must preserve exact row count with zero duplicates"
    );

    // Also verify identical in-place reactive upsert lifecycle on Sounds Grid Library!
    let initial_sound_count = w.sounds_tile_count();
    let sound_gen_idx = w.upsert_sounds_tile(SoundPackTileView {
        id: "cave-echo-duck".into(),
        title: "Duck in a cave".into(),
        subtitle: String::new(),
        thumb: Image::default(),
        pinned: false,
        generated: true,
        generating: true,
        stage: "Generating sound…".into(),
        progress: 0.60,
        just_settled: false,
    });
    assert_eq!(sound_gen_idx, initial_sound_count);
    assert_eq!(w.sounds_tile_count(), initial_sound_count + 1);

    let cave_thumb = load_thumb_320x200(&thumbs_dir.join("duck-cave.png"));
    let sound_settled_idx = w.upsert_sounds_tile(SoundPackTileView {
        id: "cave-echo-duck".into(),
        title: "Duck in a cave".into(),
        subtitle: format!("{} · Утка в пещере", wrap_rtl_isolate("ברווז במערה")),
        thumb: cave_thumb,
        pinned: false,
        generated: true,
        generating: false,
        stage: String::new(),
        progress: 1.0,
        just_settled: true,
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

    // 22. 22-home-app-tiles.png (Pure #000000 Home App favorite tiles + scenes)
    let home_scenes = vec![
        HomeSceneView { id: "dinner".into(), name: "Dinner".into(), icon_kind: "sparkle".into() },
        HomeSceneView { id: "movie".into(), name: "Movie".into(), icon_kind: "tv".into() },
        HomeSceneView { id: "goodnight".into(), name: "Goodnight".into(), icon_kind: "moon".into() },
        HomeSceneView { id: "all_off".into(), name: "All off".into(), icon_kind: "plug".into() },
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
            level: -1,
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
    let bg22 = pixel_at(&s22, 16, 200);
    assert_eq!((bg22.r, bg22.g, bg22.b), (0, 0, 0), "Home app bg must be #000000");
    assert!(count_bright_pixels(&s22, 82, 104, 1198, 176, 120) > 250, "scene strip is visible");
    assert!(count_bright_pixels(&s22, 82, 664, 1198, 760, 85) > 250, "presence strip is visible");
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
        "Climate control sheet modal must render bright dial and mode pills"
    );
    w.set_home_control_sheet(&HomeControlSheetView::default());

    // 23. 23-youtube-browse.png (3x2 16:9 YouTube browse grid + TV-code link pill + category chips)
    let yt_videos = vec![
        YouTubeVideoView {
            id: "pond-morning".into(),
            title: "Morning Mallards by the Pond".into(),
            channel: "Nature Calm".into(),
            duration: "04:18".into(),
            thumb: load_rgba_png(&yt_dir.join("pond-morning.png")),
        },
        YouTubeVideoView {
            id: "big-trucks".into(),
            title: "Dump Trucks at Work".into(),
            channel: "Little Machines".into(),
            duration: "06:42".into(),
            thumb: load_rgba_png(&yt_dir.join("big-trucks.png")),
        },
        YouTubeVideoView {
            id: "deep-ocean".into(),
            title: "Glowing Reefs · Deep Ocean".into(),
            channel: "Blue Planet".into(),
            duration: "11:05".into(),
            thumb: load_rgba_png(&yt_dir.join("deep-ocean.png")),
        },
        YouTubeVideoView {
            id: "rainy-lullaby".into(),
            title: "Soft Rain Piano Lullaby".into(),
            channel: "Evening Notes".into(),
            duration: "24:00".into(),
            thumb: load_rgba_png(&yt_dir.join("rainy-lullaby.png")),
        },
        YouTubeVideoView {
            id: "clouds-flight".into(),
            title: "Above the Golden Clouds".into(),
            channel: "Skyline Films".into(),
            duration: "08:30".into(),
            thumb: load_rgba_png(&yt_dir.join("clouds-flight.png")),
        },
        YouTubeVideoView {
            id: "woodshop-craft".into(),
            title: "Hand-Carving a Wooden Spoon".into(),
            channel: "Quiet Craft".into(),
            duration: "12:14".into(),
            thumb: load_rgba_png(&yt_dir.join("woodshop-craft.png")),
        },
    ];
    w.set_youtube_browse(&yt_videos, "All", "TV code: 482-910", false);
    w.set_youtube_playback(false, Image::default(), "", "", "00:00", "00:00", 0.0, false);
    w.set_page("youtube");
    let s23 = render_and_save(w, &out_dir, "23-youtube-browse.png");
    let bg23 = pixel_at(&s23, 16, 200);
    assert_eq!((bg23.r, bg23.g, bg23.b), (0, 0, 0), "YouTube browse bg must be #000000");
    assert!(
        count_bright_pixels(&s23, 82, 148, 1198, 620, 100) > 10_000,
        "YouTube browse grid must render video thumbnails"
    );
    // Verify clean anti-aliased rounded corners (no corner bleed at top-left of card 0: x=82, y=148)
    let yt_corner = pixel_at(&s23, 82, 148);
    assert!(
        yt_corner.r < 12 && yt_corner.g < 12 && yt_corner.b < 12,
        "YouTube thumbnail card outer corner must stay pure #000000 (got {yt_corner:?})"
    );
    assert_eq!(count_bright_pixels(&s23, 300, 772, 980, 798, 40), 0);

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
    let top_letterbox = pixel_at(&s24, 640, 12);
    assert!(
        top_letterbox.r < 20 && top_letterbox.g < 20 && top_letterbox.b < 20,
        "16:9 video stage top letterbox must stay dark"
    );
    assert!(
        count_bright_pixels(&s24, 460, 668, 820, 760, 110) > 400,
        "YouTube playback circular glass transport controls must render crisply"
    );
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
    let bg25 = pixel_at(&s25, 16, 200);
    assert_eq!((bg25.r, bg25.g, bg25.b), (0, 0, 0), "AirPlay app bg must be #000000");
    // Anti-aliased hero cover corner at (460, 88) must stay pure #000000 (zero corner bleed).
    let cov_corner = pixel_at(&s25, 460, 88);
    assert!(
        cov_corner.r < 12 && cov_corner.g < 12 && cov_corner.b < 12,
        "Hero album cover outer corner must stay pure #000000 (got {cov_corner:?})"
    );
    assert!(
        count_bright_pixels(&s25, 460, 668, 820, 756, 110) > 400,
        "Music transport controls must render cleanly above safe-area margin"
    );
    assert_eq!(count_bright_pixels(&s25, 300, 772, 980, 798, 40), 0);

    w.set_music_lyrics_open(true);
    let s25b = render_and_save(w, &out_dir, "25b-music-lyrics.png");
    let bg25b = pixel_at(&s25b, 16, 200);
    assert_eq!((bg25b.r, bg25b.g, bg25b.b), (0, 0, 0), "Lyrics mode bg must be #000000");
    assert!(
        count_bright_pixels(&s25b, 464, 140, 1180, 560, 140) > 1500,
        "Synced lyrics must render crisply on the right half in Lyrics mode"
    );
    assert_eq!(count_bright_pixels(&s25b, 300, 772, 980, 798, 40), 0);

    w.set_music_lyrics_open(false);
    w.set_music(None);
    w.set_music_cover(None, false);

    // 26. 26-quack-settings.png (Two-column Mint obsidian Settings + LevelBar + Atomic Undo)
    w.set_character_name("Alfred");
    w.set_quack_settings(&QuackSettingsView {
        presence_auto_sync: true,
        clock_face: "flip".into(),
        apps_layout: "carousel".into(),
        speech_pace: "normal".into(),
        volume: 65,
        brightness: 80,
        focus_mode: quack_agent::FocusMode::Sleep,
        focus_subtitle: "Synced with Home".into(),
        wake_word_label: format!("Okay Nabu · {}", wrap_rtl_isolate("היי קוואק")),
        wake_word_subtitle: "2 of 4 active".into(),
        wake_word_switchable: true,
        orientation_mode: quack_agent::OrientationMode::Auto,
        orientation_sensor_available: true,
        ha_status: "Connected".into(),
        youtube_status: "TV code".into(),
        calendar_status: "Linked".into(),
        airplay_status: "HLS ready".into(),
        revision: 4,
        can_undo: true,
    });
    w.set_page("quack-settings");
    let s26 = render_and_save(w, &out_dir, "26-quack-settings.png");
    let bg26 = pixel_at(&s26, 16, 200);
    assert_eq!((bg26.r, bg26.g, bg26.b), (0, 0, 0), "Quack Settings bg must be #000000");
    assert_eq!(count_bright_pixels(&s26, 300, 772, 980, 798, 40), 0);

    // Focus QuackSegmentedBar sits in left column x=68..606, y=287..331 (segments y=290..328;
    // sample y=294 inside each segment's top fill clear of centered text glyphs).
    let focus_at = |x| {
        let p = pixel_at(&s26, x, 294);
        (p.r, p.g, p.b)
    };
    assert_ne!(focus_at(516), focus_at(158), "Sleep must be highlighted");
    assert_eq!(focus_at(158), focus_at(337), "unselected Focus segments match");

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
    let s27 = render_and_save(w, &out_dir, "27-clock-calendar-glance.png");
    let bg27 = pixel_at(&s27, 16, 16);
    assert_eq!((bg27.r, bg27.g, bg27.b), (0, 0, 0), "Clock calendar glance bg must be #000000");
    assert!(find_primary_dock_disc_center_x(&s27).abs_diff(640) <= 3);
    assert!(
        count_bright_pixels(&s27, 320, 412, 960, 492, 110) > 800,
        "Calendar next-event glance card must render crisply in Clock stack"
    );
    assert_eq!(count_bright_pixels(&s27, 300, 772, 980, 798, 40), 0);

    // Verify Night mode completely hides the Calendar glance card.
    w.set_night(true, "07:00", true);
    let s27_night = w.window().take_snapshot().expect("night calendar glance check");
    assert_eq!(
        count_bright_pixels(&s27_night, 320, 412, 960, 492, 100),
        0,
        "Calendar glance must be completely absent in Night mode"
    );
    w.set_night(false, "", false);
    w.set_calendar_glance(false, "", "");

    // 28. 28-cameras-multi-source.png (Multi-source 2-up wall with room-grouped choices & presets)
    #[cfg(target_os = "linux")]
    {
        use home_companion::cameras::{CameraChoiceView, CameraWallTile, CameraWallView};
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

fn render_wake_words(w: &impl Screen, out_dir: &Path, portrait: bool) {
    let save = |landscape_name, portrait_name| {
        let (name, size) = if portrait {
            (portrait_name, (800, 1280))
        } else {
            (landscape_name, (1280, 800))
        };
        render_and_save_at_size(w, out_dir, name, size)
    };

    // Wake Words manager with three active phrases across three languages.
    w.set_wake_words_page(&WakeWordsPageView {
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
                id: "okay_nabu".into(),
                phrase: "Okay Nabu".into(),
                subtitle: "English · Built-in".into(),
                active: true,
                user_recorded: false,
                can_add_voice: false,
                read_only: true,
            },
            WakeWordItemView {
                id: "hey_jarvis".into(),
                phrase: "Hey Jarvis".into(),
                subtitle: "English · Built-in".into(),
                active: false,
                user_recorded: false,
                can_add_voice: false,
                read_only: true,
            },
        ],
        active_count: 3,
        max_active: 4,
        sensitivity: "normal".into(),
        toast: String::new(),
    });
    w.set_wake_enroll(&WakeEnrollView::default());
    w.set_page("wake-words");
    let page = save("29-wake-words-page.png", "33-portrait-wake-words.png");
    let bg = pixel_at(&page, 16, 200);
    assert_eq!((bg.r, bg.g, bg.b), (0, 0, 0), "Wake Words page background");
    if portrait {
        assert!(count_bright_pixels(&page, 32, 100, 768, 960, 80) > 4_000);
    } else {
        assert!(count_bright_pixels(&page, 48, 100, 1232, 660, 80) > 4_000);
        assert_eq!(count_bright_pixels(&page, 300, 772, 980, 798, 40), 0);
    }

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
        // The modal spans x=24..776 (width=min(760, 800-48)=752), with preset content ending at x=744.
        assert_eq!(
            count_bright_pixels(&s30, 746, 505, 772, 705, 60),
            0,
            "preset chips overflow the modal's right padding"
        );
    } else {
        assert!(count_bright_pixels(&s30, 300, 150, 980, 650, 120) > 1500);
    }

    // 31. 31-wake-enroll-step2.png (Hands-free 4-take recorder with Mint gold wave & dots)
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
    w.set_still(false);

    let key_ts = [0.0_f32, 0.25, 0.50, 0.75, 1.0];
    let mut frames = Vec::with_capacity(key_ts.len());
    for &t in &key_ts {
        w.set_flip_debug(t, "24");
        let snap = w.window().take_snapshot().expect("snapshot flip frame");
        assert_eq!((snap.width(), snap.height()), (1280, 800));
        frames.push(snap);
    }

    // Build a 5-panel horizontal cropped contact strip of the Flip Clock region (x=340..940, y=130..400).
    let crop_x = 340usize;
    let crop_y = 130usize;
    let crop_w = 600usize;
    let crop_h = 270usize;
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
            // Right tile (minutes) in unstacked landscape 1280x800: x=658..906, y=152..380.
            let sa = a.as_slice();
            let sb = b.as_slice();
            let mut changed = 0usize;
            for y in 152..380usize {
                for x in 658..906usize {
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
