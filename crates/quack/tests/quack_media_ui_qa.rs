// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! 0 dB headless visual & deterministic layout audit suite for Project Quack Media UI
//! across Landscape (`1280×800`) and Portrait (`800×1280`).
//!
//! Renders and audits all 7 media UI states in both orientations (14 captures + 14 `audit_layout`
//! passes, zero audio output):
//! 1. `music-ytm-active` — seekable YouTube Music playback, account badge, sleep timer, transfer rooms
//! 2. `music-plain-lyrics-eof` — static plain-text lyrics pane + `progress_ms > duration_ms` EOF clamping
//! 3. `music-airplay-readonly` — AirPlay timeline without interactive seek slider
//! 4. `youtube-hud-rtl-captions` — playback HUD, chapter/SponsorBlock markers, Hebrew RTL captions
//! 5. `youtube-listen-only` — Audio-Only "Listen Only" stage with poster + Resume video control
//! 6. `youtube-kids-blocked` — calm full-bleed Kids Mode blocked card, zero browse/scrubber chrome
//! 7. `music-transfer` — room picker with separately selectable destinations

#![cfg(feature = "qa")]

use std::path::{Path, PathBuf};

use image::ColorType;
use quack::quack_qa::audit_layout;
use quack::ui::renderer::{Kind, prepare_fb};
use quack::ui::{MusicView, Screen};
use serde_json::{Value, json};
use slint::{Image, PhysicalSize, Rgba8Pixel, SharedPixelBuffer};

const HEBREW_RTL_CAPTION: &str =
    "שלום עולם · ברווזים באגם בבוקר\nשורה שנייה עם ניקוד וטקסט עברי";

const PLAIN_LYRICS_SAMPLE: &str = "Ani ve'ata neshane et ha'olam\n\
Ani ve'ata az yavo'u kvar kulam\n\n\
Amru et ze kodem lefanai\n\
Lo meshane — ani ve'ata neshane et ha'olam";

struct AuditedFrame {
    tree: Value,
    snapshot: Value,
}

fn output_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("QUACK_MEDIA_UI_QA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("QUACK_UI_QA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("media-qa");
    }
    let container_target = Path::new("/target");
    if container_target.is_dir() {
        return container_target.join("quack-ui-qa/media-qa");
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../out/media-ui-qa")
}

fn load_fixture_image(rel_path: &str) -> Image {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../spike-ui/fixtures")
        .join(rel_path);
    let rgba = image::open(&path)
        .unwrap_or_else(|e| panic!("load fixture {}: {e}", path.display()))
        .into_rgba8();
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    );
    Image::from_rgba8(buf)
}

fn elements(tree: &Value) -> &[Value] {
    tree["elements"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn find_element<'a>(tree: &'a Value, role: &str, label: &str) -> Option<&'a Value> {
    elements(tree)
        .iter()
        .find(|el| el["role"] == role && el["label"] == label)
}

fn find_text_containing<'a>(tree: &'a Value, needle: &str) -> Option<&'a Value> {
    elements(tree).iter().find(|el| {
        el["role"] == "Text"
            && el["label"]
                .as_str()
                .is_some_and(|txt| txt.contains(needle))
    })
}

fn count_text_exact(tree: &Value, exact: &str) -> usize {
    elements(tree)
        .iter()
        .filter(|el| el["role"] == "Text" && el["label"] == exact)
        .count()
}

fn bounds_of(el: &Value) -> [f64; 4] {
    let b = el["bounds"].as_array().expect("element bounds array");
    [
        b[0].as_f64().expect("bounds[0]"),
        b[1].as_f64().expect("bounds[1]"),
        b[2].as_f64().expect("bounds[2]"),
        b[3].as_f64().expect("bounds[3]"),
    ]
}

fn audit_and_capture(
    screen: &impl Screen,
    out_dir: &Path,
    orientation: &str,
    state_name: &str,
    size: (u32, u32),
    expected_page: &str,
) -> AuditedFrame {
    slint::platform::update_timers_and_animations();
    let pixels = screen
        .window()
        .take_snapshot()
        .unwrap_or_else(|e| panic!("{orientation}-{state_name}: take_snapshot failed: {e}"));
    assert_eq!(
        (pixels.width(), pixels.height()),
        size,
        "{orientation}-{state_name}: rendered buffer size mismatch"
    );

    let png_path = out_dir.join(format!("{orientation}-{state_name}.png"));
    image::save_buffer(
        &png_path,
        pixels.as_bytes(),
        pixels.width(),
        pixels.height(),
        ColorType::Rgba8,
    )
    .unwrap_or_else(|e| panic!("save {}: {e}", png_path.display()));
    let png_bytes = std::fs::metadata(&png_path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", png_path.display()))
        .len();
    assert!(
        png_bytes > 2048,
        "{orientation}-{state_name}: PNG {} is unexpectedly tiny ({png_bytes} bytes)",
        png_path.display()
    );

    // Build the Slint element tree (via `quack::quack_qa::collect_ui_tree`) and QA snapshot
    // matching `quack_bridge/qa.rs`'s `qa.audit_layout` pipeline.
    let (mut tree, _refs) = screen.qa_ui_tree();
    if let Some(obj) = tree.as_object_mut() {
        obj.insert("page".into(), json!(screen.get_page()));
        obj.insert("state".into(), json!(screen.get_state()));
    }

    let is_portrait = size.1 > size.0;
    let mut snapshot = screen.qa_snapshot();
    if let Some(obj) = snapshot.as_object_mut() {
        obj.entry("language").or_insert_with(|| json!("en"));
    }
    assert_eq!(
        snapshot["page"],
        json!(expected_page),
        "{orientation}-{state_name}: active page mismatch"
    );
    assert_eq!(
        snapshot["portrait"],
        json!(is_portrait),
        "{orientation}-{state_name}: portrait flag mismatch"
    );
    assert_eq!(
        snapshot["viewport_width"],
        json!(size.0),
        "{orientation}-{state_name}: viewport_width mismatch"
    );
    assert_eq!(
        snapshot["viewport_height"],
        json!(size.1),
        "{orientation}-{state_name}: viewport_height mismatch"
    );

    let report = audit_layout(&tree, &snapshot, Some(&pixels));
    let blockers = report["summary"]["blockers"].as_u64().unwrap_or(u64::MAX);
    let majors = report["summary"]["majors"].as_u64().unwrap_or(u64::MAX);
    assert!(
        blockers == 0 && majors == 0 && report["pass"] == json!(true),
        "{orientation}-{state_name} ({}x{}, page={expected_page}) failed audit_layout \
         (blockers={blockers}, majors={majors}, png={}):\nsummary={}\nwarnings={}\nfindings={}",
        size.0,
        size.1,
        png_path.display(),
        report["summary"],
        tree["warnings"],
        serde_json::to_string_pretty(&report["findings"]).unwrap_or_else(|_| report.to_string()),
    );

    AuditedFrame { tree, snapshot }
}

fn audit_media_states_for_orientation(
    screen: &impl Screen,
    out_dir: &Path,
    orientation: &str,
    size: (u32, u32),
    cover: &Image,
    poster: &Image,
) {
    screen.set_still(true);
    screen.set_state("home");
    screen.set_clock("07:24");
    screen.set_night(false, "", false);
    screen.set_palette("citrus");
    screen.set_ui_language("en");
    screen.set_character_visible(false);
    screen.clear_sounds_fullbleed();
    screen.set_airplay_meta("Quack Display", true);

    // ---- 1. music-ytm-active ----
    screen.set_youtube_kids_blocked(false, "");
    screen.set_youtube_audio_only(false);
    screen.set_youtube_captions(false, "");
    screen.set_youtube_playback(false, Image::default(), "", "", "", "", 0.0, false);

    screen.set_music(Some(&MusicView {
        title: "Ani Ve'ata".into(),
        artist: "Arik Einstein".into(),
        album: "Deshe".into(),
        source: "YouTube Music".into(),
    }));
    screen.set_music_cover(Some(cover.clone()), false);
    let transfer_rooms = [String::from("Living Room"), String::from("Bedroom")];
    screen.set_airplay_extended(92_000, 224_000, "Kitchen", 15, &transfer_rooms);
    screen.set_music_lyrics("", "", "", "");
    screen.set_music_lyrics_plain(false, "");
    screen.set_music_lyrics_available(true);
    screen.set_music_lyrics_open(false);
    screen.set_music_control_target("music");
    screen.set_page("airplay");

    assert!(
        !screen.get_music_lyrics_open(),
        "{orientation}-music-ytm-active: lyrics must be closed"
    );
    let ytm = audit_and_capture(screen, out_dir, orientation, "music-ytm-active", size, "airplay");
    assert_eq!(ytm.snapshot["music_playing"], json!(true));
    assert_eq!(ytm.snapshot["music_lyrics_available"], json!(true));
    assert_eq!(ytm.snapshot["music_lyrics_open"], json!(false));
    assert_eq!(count_text_exact(&ytm.tree, "1:32"), 1, "{orientation}: elapsed 1:32 missing");
    assert_eq!(count_text_exact(&ytm.tree, "3:44"), 1, "{orientation}: duration 3:44 missing");
    assert!(
        find_element(&ytm.tree, "Text", "Kitchen").is_some(),
        "{orientation}: active account badge 'Kitchen' missing"
    );
    let scrubber = find_element(&ytm.tree, "Slider", "Seek track position")
        .unwrap_or_else(|| panic!("{orientation}-music-ytm-active: interactive track scrubber missing"));
    assert_eq!(scrubber["interactive"], json!(true));
    let scrub_b = bounds_of(scrubber);
    let scrub_bottom = scrub_b[1] + scrub_b[3];

    let tap = |tree: &Value, label: &str| {
        use slint::platform::{PointerEventButton, WindowEvent};
        let el = find_element(tree, "Button", label)
            .unwrap_or_else(|| panic!("{orientation}: missing '{label}'"));
        let [x, y, w, h] = bounds_of(el);
        assert!(w >= 56.0 && h >= 56.0);
        let position = slint::LogicalPosition::new((x + w / 2.0) as f32, (y + h / 2.0) as f32);
        let button = PointerEventButton::Left;
        screen.window().dispatch_event(WindowEvent::PointerMoved { position });
        screen.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        screen.window().dispatch_event(WindowEvent::PointerReleased { position, button });
        slint::platform::update_timers_and_animations();
    };
    let picker = find_element(&ytm.tree, "Button", "Move music").expect("room picker");
    assert!(bounds_of(picker)[1] >= scrub_bottom + 4.0, "transfer must clear the timeline");
    tap(&ytm.tree, "Move music");
    let transfer = audit_and_capture(screen, out_dir, orientation, "music-transfer", size, "airplay");
    let mut lower_edge = 0.0;
    for room_label in ["Move music to Living Room", "Move music to Bedroom"] {
        assert!(find_element(&ytm.tree, "Button", room_label).is_none());
        let btn = find_element(&transfer.tree, "Button", room_label)
            .unwrap_or_else(|| panic!("{orientation}: transfer-room button '{room_label}' missing"));
        assert_eq!(btn["interactive"], json!(true));
        let [_, y, _, height] = bounds_of(btn);
        assert!(height >= 80.0 && y >= lower_edge + 4.0 && y + height <= f64::from(size.1));
        lower_edge = y + height;
    }
    tap(&transfer.tree, "Close");
    let (closed, _) = screen.qa_ui_tree();
    assert!(find_element(&closed, "Button", "Move music to Bedroom").is_none());
    assert_eq!(
        count_text_exact(&ytm.tree, "SLEEP"),
        0,
        "{orientation}: SLEEP bar must not appear on Music player"
    );
    let stop_btn = find_element(&ytm.tree, "Button", "Stop playback")
        .unwrap_or_else(|| panic!("{orientation}: Stop playback button missing"));
    let stop_b = bounds_of(stop_btn);
    assert!(
        stop_b[1] >= f64::from(size.1) - 120.0,
        "{orientation}: Stop playback button y={} must sit in the bottom transport dock (height={})",
        stop_b[1],
        size.1
    );

    // ---- 2. music-plain-lyrics-eof ----
    screen.set_airplay_extended(250_000, 224_000, "Kitchen", 0, &[]);
    screen.set_music_lyrics("", "", "", "");
    screen.set_music_lyrics_plain(true, PLAIN_LYRICS_SAMPLE);
    screen.set_music_lyrics_available(true);
    screen.set_music_lyrics_open(true);

    assert!(
        screen.get_music_lyrics_open(),
        "{orientation}-music-plain-lyrics-eof: lyrics must be open"
    );
    let plain = audit_and_capture(
        screen,
        out_dir,
        orientation,
        "music-plain-lyrics-eof",
        size,
        "airplay",
    );
    assert_eq!(plain.snapshot["music_lyrics_open"], json!(true));
    assert_eq!(plain.snapshot["music_lyrics_is_plain"], json!(true));
    assert!(
        find_element(&plain.tree, "Text", "Lyrics · Scroll to read").is_some(),
        "{orientation}: static lyrics badge missing"
    );
    assert!(
        find_text_containing(&plain.tree, "Ani ve'ata neshane et ha'olam").is_some(),
        "{orientation}: plain lyrics text missing"
    );
    assert_eq!(
        count_text_exact(&plain.tree, "4:10"),
        0,
        "{orientation}: unclamped 250_000ms timestamp 4:10 must not appear when duration is 224_000ms"
    );
    assert_eq!(
        count_text_exact(&plain.tree, "3:44"),
        2,
        "{orientation}: progress overshoot must clamp to duration 3:44 on both sides of the timeline"
    );
    assert!(
        find_element(&plain.tree, "Slider", "Seek track position").is_some(),
        "{orientation}: seekable scrubber must remain interactive during plain lyrics view"
    );

    // ---- 3. music-airplay-readonly ----
    screen.set_music(Some(&MusicView {
        title: "Midnight in the Greenhouse".into(),
        artist: "Nils Frahm".into(),
        album: "Spaces".into(),
        source: "AirPlay".into(),
    }));
    screen.set_music_cover(Some(cover.clone()), false);
    screen.set_music_control_target("airplay");
    screen.set_airplay_extended(64_000, 210_000, "", 0, &[]);
    screen.set_music_lyrics("", "", "", "");
    screen.set_music_lyrics_plain(false, "");
    screen.set_music_lyrics_open(false);
    screen.set_music_lyrics_available(false);
    screen.set_page("airplay");

    let readonly = audit_and_capture(
        screen,
        out_dir,
        orientation,
        "music-airplay-readonly",
        size,
        "airplay",
    );
    assert_eq!(readonly.snapshot["music_playing"], json!(true));
    assert_eq!(readonly.snapshot["music_lyrics_open"], json!(false));
    assert_eq!(readonly.snapshot["music_lyrics_available"], json!(false));
    assert!(
        find_element(&readonly.tree, "Text", "Midnight in the Greenhouse").is_some(),
        "{orientation}: AirPlay track title missing"
    );
    assert_eq!(count_text_exact(&readonly.tree, "1:04"), 1, "{orientation}: elapsed 1:04 missing");
    assert_eq!(count_text_exact(&readonly.tree, "3:30"), 1, "{orientation}: duration 3:30 missing");
    assert!(
        find_element(&readonly.tree, "Slider", "Seek track position").is_none(),
        "{orientation}: AirPlay target must render read-only timeline with no seek slider"
    );

    // ---- 4. youtube-hud-rtl-captions ----
    screen.set_music(None);
    screen.set_music_cover(None, false);
    screen.set_youtube_kids_blocked(false, "");
    screen.set_youtube_audio_only(false);
    screen.set_youtube_playback(
        true,
        poster.clone(),
        "Morning Mallards by the Pond",
        "Nature Calm · 720p",
        "02:14",
        "06:42",
        0.33,
        false,
    );
    screen.set_youtube_poster(poster.clone());
    screen.set_youtube_playback_ext(134, 402, Some(true), 0);
    screen.set_youtube_scrubber_markers(&[0.0, 0.28, 0.61], &[(0.12, 0.19), (0.72, 0.78)]);
    screen.set_youtube_captions(true, HEBREW_RTL_CAPTION);
    screen.set_page("youtube");

    let yt_hud = audit_and_capture(
        screen,
        out_dir,
        orientation,
        "youtube-hud-rtl-captions",
        size,
        "youtube",
    );
    assert_eq!(yt_hud.snapshot["youtube_playing"], json!(true));
    assert_eq!(yt_hud.snapshot["youtube_audio_only"], json!(false));
    assert_eq!(yt_hud.snapshot["youtube_kids_blocked"], json!(false));
    assert_eq!(yt_hud.snapshot["youtube_hud_shown"], json!(true));
    assert_eq!(yt_hud.snapshot["youtube_captions_enabled"], json!(true));
    assert_eq!(yt_hud.snapshot["youtube_chapter_count"], json!(3));
    assert_eq!(yt_hud.snapshot["youtube_sponsor_band_count"], json!(2));
    assert!(
        yt_hud.snapshot["youtube_caption_text"]
            .as_str()
            .is_some_and(|txt| txt.starts_with('\u{2067}') && txt.contains("שלום עולם")),
        "{orientation}: Hebrew caption must be RTL-isolated: {}",
        yt_hud.snapshot["youtube_caption_text"]
    );
    let yt_scrubber = find_element(&yt_hud.tree, "Slider", "Seek video position")
        .unwrap_or_else(|| panic!("{orientation}-youtube-hud-rtl-captions: video scrubber missing"));
    assert_eq!(yt_scrubber["interactive"], json!(true));
    let caption_el = find_text_containing(&yt_hud.tree, "שלום עולם")
        .unwrap_or_else(|| panic!("{orientation}-youtube-hud-rtl-captions: RTL caption text missing"));
    let cap_b = bounds_of(caption_el);
    let yt_scrub_b = bounds_of(yt_scrubber);
    assert!(
        cap_b[1] + cap_b[3] <= yt_scrub_b[1],
        "{orientation}: caption bottom={} must clear bottom HUD scrubber y={}",
        cap_b[1] + cap_b[3],
        yt_scrub_b[1]
    );
    assert!(
        find_element(&yt_hud.tree, "Button", "Captions on").is_some(),
        "{orientation}: CC active icon button missing"
    );
    assert!(
        find_element(&yt_hud.tree, "Button", "Listen only off").is_some(),
        "{orientation}: Listen toggle icon button missing"
    );
    assert!(
        find_element(&yt_hud.tree, "Button", "Autoplay on").is_some(),
        "{orientation}: Autoplay toggle icon button missing"
    );
    for text_pill in ["CC", "Listen", "Autoplay"] {
        assert_eq!(
            count_text_exact(&yt_hud.tree, text_pill),
            0,
            "{orientation}: YouTube HUD toggle '{text_pill}' must be icon-only (no text pill)"
        );
    }

    // ---- 5. youtube-listen-only ----
    screen.set_youtube_kids_blocked(false, "");
    screen.set_youtube_playback(
        true,
        poster.clone(),
        "Morning Mallards by the Pond",
        "Nature Calm · 720p",
        "02:14",
        "06:42",
        0.33,
        false,
    );
    // Set poster after set_youtube_playback so title transitions never clear it.
    screen.set_youtube_poster(poster.clone());
    screen.set_youtube_playback_ext(134, 402, Some(true), 0);
    screen.set_youtube_audio_only(true);
    screen.set_youtube_captions(false, "");
    screen.set_page("youtube");

    let yt_listen = audit_and_capture(
        screen,
        out_dir,
        orientation,
        "youtube-listen-only",
        size,
        "youtube",
    );
    assert_eq!(yt_listen.snapshot["youtube_playing"], json!(true));
    assert_eq!(yt_listen.snapshot["youtube_audio_only"], json!(true));
    assert_eq!(yt_listen.snapshot["youtube_captions_enabled"], json!(false));
    assert_eq!(yt_listen.snapshot["youtube_hud_shown"], json!(true));
    assert!(
        find_element(&yt_listen.tree, "Text", "Listen only").is_some(),
        "{orientation}: Listen only badge missing"
    );
    assert!(
        find_element(&yt_listen.tree, "Button", "Resume video").is_some(),
        "{orientation}: Resume video button missing"
    );
    assert!(
        find_element(&yt_listen.tree, "Button", "Listen only on").is_some(),
        "{orientation}: active Listen HUD toggle missing"
    );
    assert!(
        find_text_containing(&yt_listen.tree, "שלום עולם").is_none(),
        "{orientation}: captions must stay hidden in listen-only mode"
    );

    // ---- 6. youtube-kids-blocked ----
    screen.set_youtube_playback(false, Image::default(), "", "", "", "", 0.0, false);
    screen.set_youtube_audio_only(false);
    screen.set_youtube_captions(false, "");
    screen.set_youtube_scrubber_markers(&[], &[]);
    screen.set_youtube_kids_blocked(
        true,
        "Time's up for today. Videos are back tomorrow morning.",
    );
    screen.set_page("youtube");

    let yt_kids = audit_and_capture(
        screen,
        out_dir,
        orientation,
        "youtube-kids-blocked",
        size,
        "youtube",
    );
    assert_eq!(yt_kids.snapshot["youtube_kids_blocked"], json!(true));
    assert_eq!(yt_kids.snapshot["youtube_playing"], json!(false));
    assert_eq!(
        yt_kids.snapshot["youtube_kids_block_reason"],
        json!("Time's up for today. Videos are back tomorrow morning.")
    );
    assert!(
        find_element(&yt_kids.tree, "Text", "Time for a break").is_some(),
        "{orientation}: Kids Mode blocked heading missing"
    );
    assert!(
        find_element(
            &yt_kids.tree,
            "Text",
            "A parent can unlock YouTube in the Quack app."
        )
        .is_some(),
        "{orientation}: Kids Mode blocked guidance text missing"
    );
    assert!(
        find_element(&yt_kids.tree, "Button", "Back to Clock").is_some(),
        "{orientation}: Kids Mode Back to Clock button missing"
    );
    assert!(
        find_element(&yt_kids.tree, "Slider", "Seek video position").is_none(),
        "{orientation}: playback scrubber must be hidden when Kids Mode blocks YouTube"
    );
    assert!(
        find_element(&yt_kids.tree, "Text", "Listen only").is_none(),
        "{orientation}: listen-only stage must be hidden when Kids Mode blocks YouTube"
    );

    // Leave media state clean for the next orientation pass.
    screen.set_youtube_kids_blocked(false, "");
    screen.clear_youtube_frame();
}

#[test]
fn media_ui_landscape_and_portrait_visual_and_layout_audit() {
    let display = prepare_fb(Kind::Headless, Path::new(""), 0)
        .expect("headless software framebuffer must initialize");
    let out_dir = output_dir();
    std::fs::create_dir_all(&out_dir)
        .unwrap_or_else(|e| panic!("create {}: {e}", out_dir.display()));

    let cover = load_fixture_image("youtube/airplay-cover.png");
    let poster = load_fixture_image("sounds/mallard-duck.png");

    let fb_window = display
        .fb_window()
        .expect("headless prepared display must expose MinimalSoftwareWindow");

    for (orientation, size) in [
        ("landscape", (1280u32, 800u32)),
        ("portrait", (800u32, 1280u32)),
    ] {
        fb_window.set_size(PhysicalSize::new(size.0, size.1));
        audit_media_states_for_orientation(
            &display.screen,
            &out_dir,
            orientation,
            size,
            &cover,
            &poster,
        );
    }
}
