// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Headless Slint rendering test for English, Hebrew, Russian (Cyrillic), and mixed BiDi strings.
//!
//! Verifies that embedded Hebrew and Cyrillic fonts rasterize real non-background ink pixels
//! without system fontconfig, and writes a PNG screenshot for visual inspection (path from
//! `QUACK_BIDI_SCREENSHOT`, or `$TMPDIR/gate2_bidi_render.png`).

use std::path::{Path, PathBuf};

use home_companion::ui::Screen;
use home_companion::ui::bidi::wrap_rtl_isolate;
use home_companion::ui::renderer::{Kind, prepare_fb};
use home_companion::ui::screen::save_png;
use slint::Color;

fn render_and_verify<S: Screen>(w: &S) {
    // Show the chat page with distinct rows for English, Hebrew, Russian, and mixed BiDi phrases.
    w.set_character_background(Color::from_rgb_u8(0x03, 0x05, 0x0d));
    w.set_character_name("Alfred");
    w.set_clock("14:30");
    w.set_page("chat");
    w.set_state("home");

    let rows = vec![
        ("sep".into(), "Gate 2 · Font & BiDi Verification".into()),
        (
            "character".into(),
            "English: Good morning, timer ready.".into(),
        ),
        (
            "user".into(),
            wrap_rtl_isolate("עברית: שלום עולם, מה השעה?"),
        ),
        (
            "character".into(),
            "Русский: Привет мир, таймер готов.".into(),
        ),
        ("user".into(), wrap_rtl_isolate("YouTube מוכן")),
        ("character".into(), wrap_rtl_isolate("3:30 דקות")),
    ];
    w.set_chat(&rows);

    let snapshot = w
        .window()
        .take_snapshot()
        .expect("headless snapshot renders");
    assert_eq!(snapshot.width(), 1280);
    assert_eq!(snapshot.height(), 800);

    // Count bright text pixels inside the desk column (x: 424..1232, y: 112..608) to verify
    // glyphs actually rasterized (not blank missing-font spaces).
    let pixels = snapshot.as_slice();
    let stride = snapshot.width() as usize;
    let mut bright_in_rows = 0usize;
    for y in 112..608usize {
        for x in 424..1232usize {
            let p = pixels[y * stride + x];
            if p.r > 140 || p.g > 140 || p.b > 140 {
                bright_in_rows += 1;
            }
        }
    }
    assert!(
        bright_in_rows > 1500,
        "expected visible rendered text across English/Hebrew/Russian/BiDi rows, got {bright_in_rows} bright pixels"
    );

    let out_path = std::env::var_os("QUACK_BIDI_SCREENSHOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("gate2_bidi_render.png"));
    save_png(w, &out_path).expect("save bidi screenshot");
    assert!(
        std::fs::metadata(&out_path).is_ok_and(|m| m.len() > 2048),
        "screenshot {} should be a non-trivial PNG",
        out_path.display()
    );
}

#[test]
fn headless_renders_english_hebrew_russian_and_mixed_bidi() {
    let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).expect("headless fb prepares");
    render_and_verify(&prepared.screen);
}
