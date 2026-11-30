// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Screen setup helpers, pose/cover image loading, QR generation, and clock/caption formatting.

use super::*;

pub(super) fn color(c: Rgb) -> Color {
    Color::from_rgb_u8(c.0, c.1, c.2)
}

/// How far (per channel) a pose's background may be from the character's and still count as it.
pub const PLATE_TOLERANCE: u8 = 6;

/// A pose picture cropped to `crop`, as a Slint image (RGBA). Pixels within
/// [`PLATE_TOLERANCE`] of `bg` become exactly `bg`: the pictures' backgrounds are a shade off
/// the window's, which shows as a faint rectangle around the stage on the panel in the dark.
pub fn load_pose(path: &Path, crop: Crop, bg: Rgb) -> Result<Image, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut data = vec![0; reader.output_buffer_size().ok_or("png too large")?];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let channels = info.color_type.samples();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(crop.width(), crop.height());
    let out = buf.make_mut_slice();
    for y in 0..crop.height() {
        let row = &data[(crop.y0 + y) as usize * info.line_size..];
        for x in 0..crop.width() {
            let p = &row[(crop.x0 + x) as usize * channels..];
            let a = if channels == 4 { p[3] } else { 255 };
            let mut px = [p[0], p[1], p[2], a];
            character::flatten(&mut px, bg, PLATE_TOLERANCE);
            out[(y * crop.width() + x) as usize] = Rgba8Pixel {
                r: px[0],
                g: px[1],
                b: px[2],
                a,
            };
        }
    }
    Ok(Image::from_rgba8(buf))
}

/// The link's QR code as a picture of the page's 264 px square: dark modules on ivory, each
/// module a whole number of pixels (centred; the quiet zone takes the rest), so no module is
/// drawn wider than another.
pub(crate) fn qr_image(text: &str) -> Option<Image> {
    const SIZE: usize = 264;
    let (side, modules) = crate::ha::link::qr_modules(text)?;
    let k = (SIZE / side).max(1);
    let size = SIZE.max(side * k);
    let off = (size - side * k) / 2;
    let (dark, light) = ([0x03, 0x05, 0x0d], [0xef, 0xe9, 0xdf]);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % size, i / size);
        let on = x >= off
            && y >= off
            && (x - off) / k < side
            && (y - off) / k < side
            && modules[(y - off) / k * side + (x - off) / k];
        let c = if on { dark } else { light };
        *px = Rgba8Pixel {
            r: c[0],
            g: c[1],
            b: c[2],
            a: 255,
        };
    }
    Some(Image::from_rgba8(buf))
}

/// A word of the locale with `{wake}` and `{name}` filled in.
pub(super) fn word_with_wake(t: &Locale, key: &str, name: &str, wake: Option<&str>) -> String {
    let default_wake;
    let wake_str = match wake.filter(|s| !s.trim().is_empty()) {
        Some(w) => w,
        None => {
            default_wake = format!("Okay {name}");
            &default_wake
        }
    };
    t.text(key)
        .replace("{wake}", wake_str)
        .replace("{name}", name)
}

/// A word of the locale with `{name}` filled in.
pub(super) fn word(t: &Locale, key: &str, name: &str) -> String {
    word_with_wake(t, key, name, None)
}

/// The body's words of a language (locales/<code>.toml).
pub fn set_body_text<S: Screen>(app: &S, t: &Locale, name: &str) {
    set_body_text_with_wake(app, t, name, None);
}

pub fn set_body_text_with_wake<S: Screen>(app: &S, t: &Locale, name: &str, wake: Option<&str>) {
    app.set_words(&|k| word_with_wake(t, k, name, wake));
    app.set_phrase_starting(t.text("starting"));
    // Monday first, one letter (L M M G V S D).
    let letters: Vec<String> = (1..=7)
        .map(|i| {
            t.days[i % 7]
                .chars()
                .next()
                .map_or(String::new(), |c| c.to_uppercase().collect())
        })
        .collect();
    app.set_day_letters(&letters);
}

pub fn set_character<S: Screen>(app: &S, c: &Character, lang: &str) {
    let p = c.phrases(lang);
    app.set_character_name(&c.name);
    app.set_character_background(color(c.background));
    app.set_color_listening(color(c.color(State::Listening)));
    app.set_color_thinking(color(c.color(State::Thinking)));
    app.set_color_speaking(color(c.color(State::Speaking)));
    app.set_color_error(color(c.color(State::Error)));
    app.set_phrase_listening(&p.listening);
    app.set_phrase_thinking(&p.thinking);
    app.set_phrase_error(&p.error);
    app.set_phrase_idle(&p.idle);
}

pub(super) const DEVICE_NAME: &str = "Quack";

/// The initial screen text, with a character only for the legacy presentation; returns the locale in use (English if `lang`
/// has none).
pub fn set_language<S: Screen>(
    app: &S,
    c: Option<&Character>,
    locales: &Path,
    lang: &str,
) -> Result<Locale, String> {
    let text = locale::load_or_english(locales, lang).map_err(|e| e.join("; "))?;
    if let Some(c) = c {
        set_character(app, c, lang);
        set_mouth(app, c);
    } else {
        app.set_character_name(DEVICE_NAME);
    }
    set_body_text(app, &text, c.map_or(DEVICE_NAME, |c| c.name.as_str()));
    Ok(text)
}

/// The mouth's box on screen, scaled and placed like the idle pose.
pub fn set_mouth<S: Screen>(app: &S, c: &Character) {
    let (_, crop) = c.pose(State::Idle);
    let scale = app.get_character_height() / crop.height() as f32;
    let left = app.get_character_cx() - crop.width() as f32 * scale / 2.0;
    let top = app.get_character_top();
    app.set_mouth(
        left + (c.mouth.x0 - crop.x0) as f32 * scale,
        top + (c.mouth.y0 - crop.y0) as f32 * scale,
        c.mouth.width() as f32 * scale,
        c.mouth.height() as f32 * scale,
    );
}

/// Local time as (day of week 0 = Sunday, day, month 0-11, hour, minute).
pub fn local_now() -> (usize, i32, usize, i32, i32) {
    // SAFETY: time(NULL) and localtime_r only write into the struct we pass.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (
            tm.tm_wday as usize,
            tm.tm_mday,
            tm.tm_mon as usize,
            tm.tm_hour,
            tm.tm_min,
        )
    }
}

pub fn save_png<S: Screen>(app: &S, path: &Path) -> Result<(), String> {
    let buf = app
        .window()
        .take_snapshot()
        .map_err(|e| format!("take_snapshot: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), buf.width(), buf.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| format!("png: {e}"))?;
    w.write_image_data(buf.as_bytes())
        .map_err(|e| format!("png: {e}"))?;
    log::info!(event = "screenshot", path = path.to_string_lossy().as_ref(); "screenshot {}", path.display());
    Ok(())
}

/// Screen state and pose of a phase.
pub(super) fn view(p: Phase) -> (&'static str, State) {
    match p {
        Phase::Home => ("home", State::Idle),
        Phase::Offline => ("home", State::Offline),
        Phase::Ringing => ("ringing", State::TimerFinished),
        Phase::Listening => ("listening", State::Listening),
        Phase::Thinking => ("thinking", State::Thinking),
        Phase::Speaking => ("speaking", State::Speaking),
        Phase::Error => ("error", State::Error),
    }
}

/// Screen state (companion.slint) → pose, for the debug keys 1-5.
pub(super) fn character_state(screen: &str) -> State {
    match screen {
        "listening" => State::Listening,
        "thinking" => State::Thinking,
        "speaking" => State::Speaking,
        "error" => State::Error,
        "ringing" => State::TimerFinished,
        _ => State::Idle,
    }
}

/// An answer longer than this leaves the bar over Home Assistant's view for Alfred's layout.
pub(super) const BAR_ANSWER: usize = 70;
/// Who answers (one brain for now: Home Assistant's Assist pipeline).
pub(super) const BRAIN: &str = "Home Assistant";
/// "Now" in demo mode: 2026-11-03 14:25 UTC (tools/shoot-golden.sh runs with TZ=UTC).
pub(super) const DEMO_NOW: f64 = 1_793_715_900.0;
/// The demo conversation's second session (seconds after the first).
pub(super) const SESSION_DEMO: i64 = 24 * 3600;

/// The control center's brightness by hand: `percent` of the configured full level when
/// awake, the home's dim level in the same proportion.
pub(super) fn manual_levels(full: Levels, percent: u8) -> Levels {
    let active = (full.active as u64 * percent.clamp(1, 100) as u64 / 100).max(20) as u32;
    let idle = (active as u64 * full.idle as u64 / full.active.max(1) as u64).max(10) as u32;
    Levels { idle, active }
}

/// "15/11 · 13:56" of a photo's name ("photo-20261115-135638").
pub(super) fn photo_caption(stem: &str) -> String {
    let d = stem.strip_prefix("photo-").unwrap_or(stem);
    match (d.get(6..8), d.get(4..6), d.get(9..11), d.get(11..13)) {
        (Some(day), Some(mon), Some(h), Some(m)) => format!("{day}/{mon} · {h}:{m}"),
        _ => String::new(),
    }
}

/// AirPlay's cover art, decoded here and not with `Image::load_from_path`: Slint caches images
/// by path, and every cover is written to the same file. At most 320 px (the page shows 304).
pub(super) fn load_cover(path: &std::path::Path) -> Option<Image> {
    let bytes = std::fs::read(path).ok()?;
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| log::warn!("cover {}: {e}", path.display()))
        .ok()?
        .into_dimensions()
        .map_err(|e| log::warn!("cover {}: {e}", path.display()))
        .ok()?;
    if w == 0 || h == 0 || w > 12_000 || h > 12_000 || u64::from(w) * u64::from(h) > 64_000_000 {
        log::warn!(
            "cover {}: rejecting oversized or empty image ({w}x{h})",
            path.display()
        );
        return None;
    }
    let img = image::load_from_memory(&bytes)
        .map_err(|e| log::warn!("cover {}: {e}", path.display()))
        .ok()?;
    let rgba = img.thumbnail(320, 320).to_rgba8();
    let (w, h) = rgba.dimensions();
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h);
    Some(Image::from_rgba8(buf))
}
