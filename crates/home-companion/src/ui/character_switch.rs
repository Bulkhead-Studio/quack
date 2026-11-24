// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dynamic off-UI-thread Character Pack switcher with 60 fps animated crossfade and strict 2 GB RAM hygiene.
//!
//! Discovers installed character Packs (`characters/<id>/character.toml` + `poses/` + optional
//! `animations/`). During a live switch, the outgoing character stays calmly visible on stage while
//! the incoming Pack decodes off the UI thread (zero blank flash). Once decoded, the outgoing pose
//! crossfades/slides smoothly out over 300 ms while the incoming character and its declared
//! `colors.background` (`#03050d` for Alfred, `#000000` for pure-black family Packs) glide in at
//! 60 fps, after which `finish_transition` / `tick_transition` evicts the outgoing Pack's bitmaps
//! so RAM stays flat at 1 Pack.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use character::{Character, Crop, Rgb, State};
use slint::{Color, Image};

use super::Screen;
use super::screen::{PLATE_TOLERANCE, set_character, set_mouth};
use super::sounds_bench::DecodedRgba;

/// Duration of the 60 fps character crossfade/slide transition in `companion.slint`.
pub const SWAP_TRANSITION_DURATION: Duration = Duration::from_millis(300);

/// Lightweight metadata for a discovered character Pack (no bitmaps retained in RAM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterPackMeta {
    pub id: String,
    pub name: String,
    pub dir: PathBuf,
    pub background: Rgb,
    pub has_animations: bool,
}

/// Scans a single `characters_root` directory for valid installed character Packs
/// (`<root>/<id>/character.toml` + `poses/`).
pub fn discover_character_packs(characters_root: &Path) -> Vec<CharacterPackMeta> {
    discover_packs(&[characters_root.to_path_buf()])
}

/// Scans `roots` for valid installed character Packs (`<root>/<id>/character.toml` + `poses/`).
/// Invalid directories are ignored so a broken third-party Pack never breaks discovery.
pub fn discover_packs(roots: &[PathBuf]) -> Vec<CharacterPackMeta> {
    let mut by_id: BTreeMap<String, CharacterPackMeta> = BTreeMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.join("character.toml").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            match character::load(&dir) {
                Ok(c) => {
                    by_id.entry(c.id.clone()).or_insert_with(|| CharacterPackMeta {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        dir: c.dir.clone(),
                        background: c.background,
                        has_animations: c.animations().next().is_some(),
                    });
                }
                Err(errs) => {
                    log::warn!(
                        event = "character_pack_skipped",
                        dir = dir.to_string_lossy().as_ref();
                        "Skipping invalid character pack {}: {}",
                        dir.display(),
                        errs.join("; ")
                    );
                }
            }
        }
    }
    by_id.into_values().collect()
}

/// Decoded RGBA pose and prop buffers produced on the background worker thread (`Send`).
struct DecodedCharacterPack {
    character: Character,
    lang: String,
    poses: BTreeMap<State, DecodedRgba>,
    dnd_prop: Option<DecodedRgba>,
    music_prop: Option<DecodedRgba>,
    total_bitmap_bytes: usize,
}

struct LoadRequest {
    generation: u64,
    dir: PathBuf,
    lang: String,
}

struct LoadResult {
    generation: u64,
    outcome: Result<DecodedCharacterPack, String>,
}

#[allow(dead_code)]
struct LoadedCharacter {
    character: Character,
    poses: HashMap<State, Image>,
    error_pose: Image,
    dnd_prop: Image,
    music_prop: Image,
    bitmap_bytes: usize,
}

#[allow(dead_code)]
struct OutgoingTransition {
    character_id: String,
    bitmap_bytes: usize,
    started_at: Instant,
    held: LoadedCharacter,
}

/// Live runtime Character Pack switcher: decode-first (zero blank flash), 300 ms 60 fps spring
/// crossfade, and immediate post-transition eviction so steady-state RAM stays flat at 1 Pack.
pub struct CharacterSwitcher {
    roots: Vec<PathBuf>,
    packs: Vec<CharacterPackMeta>,
    active: Option<LoadedCharacter>,
    outgoing: Option<OutgoingTransition>,
    generation: u64,
    pending_generation: Option<u64>,
    last_evicted_id: Option<String>,
    evicted_count: usize,
    load_tx: Sender<LoadRequest>,
    load_rx: Receiver<LoadResult>,
}

impl CharacterSwitcher {
    /// Creates a switcher scanning `roots` and spawns its background decode worker thread.
    /// Starts with zero bitmaps loaded in RAM (characters off by default).
    pub fn new(roots: Vec<PathBuf>) -> Result<Self, String> {
        let packs = discover_packs(&roots);
        let (load_tx, worker_rx) = mpsc::channel::<LoadRequest>();
        let (worker_tx, load_rx) = mpsc::channel::<LoadResult>();
        std::thread::Builder::new()
            .name("character-loader".into())
            .spawn(move || loader_loop(worker_rx, worker_tx))
            .map_err(|e| format!("character-loader thread: {e}"))?;
        Ok(Self {
            roots,
            packs,
            active: None,
            outgoing: None,
            generation: 0,
            pending_generation: None,
            last_evicted_id: None,
            evicted_count: 0,
            load_tx,
            load_rx,
        })
    }

    /// Re-scans configured Pack roots so newly added family Packs appear without a restart.
    pub fn refresh_packs(&mut self) -> &[CharacterPackMeta] {
        self.packs = discover_packs(&self.roots);
        &self.packs
    }

    pub fn packs(&self) -> &[CharacterPackMeta] {
        &self.packs
    }

    pub fn active_id(&self) -> Option<&str> {
        self.active.as_ref().map(|a| a.character.id.as_str())
    }

    pub fn active_background(&self) -> Option<Rgb> {
        self.active.as_ref().map(|a| a.character.background)
    }

    /// Idle accent colour declared by the active character's `character.toml`.
    pub fn active_accent(&self) -> Option<Rgb> {
        self.active.as_ref().map(|a| a.character.color(State::Idle))
    }

    pub fn active_has_dnd_prop(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.dnd_prop.size().width > 0)
    }

    pub fn active_has_music_prop(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.music_prop.size().width > 0)
    }

    /// Decoded RGBA bitmap bytes currently retained in RAM for the active character.
    pub fn active_decoded_bytes(&self) -> usize {
        self.active.as_ref().map_or(0, |a| a.bitmap_bytes)
    }

    /// Decoded RGBA bitmap bytes temporarily held for an outgoing character during its 300 ms
    /// crossfade (returns `0` once `finish_transition` / `tick_transition` evicts it).
    pub fn outgoing_decoded_bytes(&self) -> usize {
        self.outgoing.as_ref().map_or(0, |o| o.bitmap_bytes)
    }

    /// True while a 300 ms crossfade transition is holding an outgoing character pose.
    pub fn is_transitioning(&self) -> bool {
        self.outgoing.is_some()
    }

    /// The ID of the most recently evicted character Pack.
    pub fn last_evicted_id(&self) -> Option<&str> {
        self.last_evicted_id.as_deref()
    }

    pub fn evicted_count(&self) -> usize {
        self.evicted_count
    }

    /// Completes any active crossfade transition immediately, clearing `outgoing-pose` on `screen`
    /// and dropping the outgoing character's bitmaps from RAM so steady-state RAM stays at 1 Pack.
    pub fn finish_transition(&mut self, screen: &impl Screen) {
        screen.set_outgoing_pose(Image::default());
        screen.set_character_swap_t(1.0);
        if let Some(out) = self.outgoing.take() {
            log::info!(
                event = "character_evicted",
                id = out.character_id.as_str(),
                freed_bytes = out.bitmap_bytes as u64;
                "Evicted outgoing character {} ({} bytes) after transition",
                out.character_id,
                out.bitmap_bytes
            );
            let evicted_id = out.character_id;
            drop(out.held);
            self.last_evicted_id = Some(evicted_id);
            self.evicted_count += 1;
        }
    }

    /// Checks whether an in-flight 300 ms crossfade has elapsed and, if so, evicts the outgoing
    /// character's bitmaps from RAM. Returns `true` when an outgoing character was evicted.
    pub fn tick_transition(&mut self, screen: &impl Screen) -> bool {
        if let Some(out) = &self.outgoing {
            if out.started_at.elapsed() >= SWAP_TRANSITION_DURATION {
                self.finish_transition(screen);
                return true;
            }
        }
        false
    }

    /// Evicts both any outgoing transition and the currently active character's decoded bitmaps
    /// from RAM (used when characters are toggled OFF).
    pub fn evict_active(&mut self, screen: &impl Screen) {
        self.finish_transition(screen);
        screen.set_pose(Image::default());
        screen.set_frame(Image::default());
        screen.set_dnd_prop(Image::default());
        screen.set_music_prop(Image::default());
        screen.set_error_pose(Image::default());
        if let Some(prev) = self.active.take() {
            log::info!(
                event = "character_evicted",
                id = prev.character.id.as_str(),
                freed_bytes = prev.bitmap_bytes as u64;
                "Evicted character {} ({} bytes)",
                prev.character.id,
                prev.bitmap_bytes
            );
            let evicted_id = prev.character.id.clone();
            drop(prev);
            self.last_evicted_id = Some(evicted_id);
            self.evicted_count += 1;
        }
    }

    /// Decode-first live switch: keeps the currently visible character calmly on stage while the
    /// background worker decodes Pack `id` off the UI thread (zero blank flash, zero UI stall).
    pub fn request_switch(
        &mut self,
        screen: &impl Screen,
        id: &str,
        lang: &str,
    ) -> Result<u64, String> {
        let dir = self
            .packs
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.dir.clone())
            .or_else(|| {
                self.refresh_packs();
                self.packs.iter().find(|p| p.id == id).map(|p| p.dir.clone())
            })
            .ok_or_else(|| format!("character pack '{id}' not found"))?;

        // Drop any stale outgoing transition before starting a fresh decode so at most 1 active
        // Pack stays in RAM while the incoming Pack decodes off the UI thread.
        self.finish_transition(screen);

        self.generation = self.generation.wrapping_add(1);
        self.pending_generation = Some(self.generation);
        self.load_tx
            .send(LoadRequest {
                generation: self.generation,
                dir,
                lang: lang.to_string(),
            })
            .map_err(|_| "character-loader thread stopped".to_string())?;
        Ok(self.generation)
    }

    /// Non-blocking UI-thread poll: completes elapsed transitions and applies the newest decoded Pack.
    pub fn poll(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
    ) -> Option<Result<String, String>> {
        self.tick_transition(screen);
        let mut applied = None;
        while let Ok(res) = self.load_rx.try_recv() {
            if res.generation != self.generation {
                continue;
            }
            self.pending_generation = None;
            applied = Some(self.apply_outcome(screen, visible_state, res.outcome));
        }
        applied
    }

    /// Blocks up to `timeout` for the currently pending switch generation to finish decoding off
    /// the UI thread, then applies it cleanly to `screen` and starts the 300 ms crossfade.
    pub fn wait_and_apply(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        timeout: Duration,
    ) -> Result<String, String> {
        let target = self
            .pending_generation
            .ok_or_else(|| "no pending character switch".to_string())?;
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("timed out waiting for character pack decode".into());
            }
            match self.load_rx.recv_timeout(rem) {
                Ok(res) if res.generation == target => {
                    self.pending_generation = None;
                    return self.apply_outcome(screen, visible_state, res.outcome);
                }
                Ok(_) => continue, // stale generation
                Err(RecvTimeoutError::Timeout) => {
                    return Err("timed out waiting for character pack decode".into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("character-loader thread disconnected".into());
                }
            }
        }
    }

    /// Updates `screen`'s displayed pose for `state` from the currently active character Pack.
    pub fn set_active_state_pose(&self, screen: &impl Screen, state: State) {
        if let Some(active) = &self.active {
            if let Some(img) = active
                .poses
                .get(&state)
                .or_else(|| active.poses.get(&State::Idle))
            {
                screen.set_frame(Image::default());
                screen.set_pose(img.clone());
            }
        }
    }

    fn apply_outcome(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        outcome: Result<DecodedCharacterPack, String>,
    ) -> Result<String, String> {
        let decoded = outcome?;
        let id = decoded.character.id.clone();

        // Ensure no previous transition is lingering before starting the new crossfade.
        self.finish_transition(screen);

        let mut poses = HashMap::with_capacity(decoded.poses.len());
        for (state, rgba) in decoded.poses {
            poses.insert(state, rgba.into_image());
        }
        let error_pose = poses
            .get(&State::Error)
            .or_else(|| poses.get(&State::Idle))
            .cloned()
            .unwrap_or_default();
        let dnd_prop = decoded
            .dnd_prop
            .map(DecodedRgba::into_image)
            .unwrap_or_default();
        let music_prop = decoded
            .music_prop
            .map(DecodedRgba::into_image)
            .unwrap_or_default();

        // Hand the previous character's displayed pose to `outgoing-pose` for a smooth 300 ms
        // 60 fps spring crossfade/slide instead of blanking the stage.
        if let Some(prev) = self.active.take() {
            let outgoing_img = prev
                .poses
                .get(&visible_state)
                .or_else(|| prev.poses.get(&State::Idle))
                .cloned()
                .unwrap_or_default();
            screen.set_outgoing_pose(outgoing_img);
            screen.set_character_swap_t(0.0);
            self.outgoing = Some(OutgoingTransition {
                character_id: prev.character.id.clone(),
                bitmap_bytes: prev.bitmap_bytes,
                started_at: Instant::now(),
                held: prev,
            });
        } else {
            screen.set_outgoing_pose(Image::default());
            screen.set_character_swap_t(1.0);
        }

        // Apply character metadata, smoothly-animated declared background, poses, and mouth rect.
        set_character(screen, &decoded.character, &decoded.lang);
        screen.set_character_id(&id);
        screen.set_character_background(Color::from_rgb_u8(
            decoded.character.background.0,
            decoded.character.background.1,
            decoded.character.background.2,
        ));
        set_mouth(screen, &decoded.character);
        screen.set_frame(Image::default());
        screen.set_error_pose(error_pose.clone());
        screen.set_dnd_prop(dnd_prop.clone());
        screen.set_music_prop(music_prop.clone());
        if let Some(initial) = poses
            .get(&visible_state)
            .or_else(|| poses.get(&State::Idle))
        {
            screen.set_pose(initial.clone());
        }

        // Kick off the 300 ms spring crossfade (0 -> 1; instantaneous in Night/still mode).
        if self.outgoing.is_some() {
            screen.set_character_swap_t(1.0);
        }

        let bitmap_bytes = decoded.total_bitmap_bytes;
        self.active = Some(LoadedCharacter {
            character: decoded.character,
            poses,
            error_pose,
            dnd_prop,
            music_prop,
            bitmap_bytes,
        });
        log::info!(
            event = "character_switched",
            id = id.as_str(),
            bitmap_bytes = bitmap_bytes as u64;
            "Switched active character to {id} ({bitmap_bytes} bytes)"
        );
        Ok(id)
    }
}

fn loader_loop(rx: Receiver<LoadRequest>, tx: Sender<LoadResult>) {
    while let Ok(req) = rx.recv() {
        // Coalesce burst switches: only decode the most recent request.
        let mut latest = req;
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        let outcome = decode_character_pack(&latest.dir, &latest.lang);
        if tx
            .send(LoadResult {
                generation: latest.generation,
                outcome,
            })
            .is_err()
        {
            break;
        }
    }
}

fn decode_character_pack(dir: &Path, lang: &str) -> Result<DecodedCharacterPack, String> {
    let character = character::load(dir).map_err(|errs| errs.join("; "))?;
    let mut poses = BTreeMap::new();
    let mut total_bitmap_bytes = 0usize;

    // Decode each unique own-pose state once (fallbacks resolve cleanly at lookup time or via Idle/Speaking).
    for state in State::ALL {
        let is_required = state.fallback().is_none();
        if !is_required && !character.has_pose(state) {
            continue;
        }
        let (rel, crop) = character.pose(state);
        let rgba = decode_cropped_flattened(&dir.join(rel), crop, character.background)?;
        total_bitmap_bytes += rgba.pixels.len();
        poses.insert(state, rgba);
    }

    let dnd_prop = decode_optional_prop(&dir.join("poses/dnd.png"), character.background);
    if let Some(ref p) = dnd_prop {
        total_bitmap_bytes += p.pixels.len();
    }
    let music_prop = decode_optional_prop(&dir.join("poses/music.png"), character.background);
    if let Some(ref p) = music_prop {
        total_bitmap_bytes += p.pixels.len();
    }

    Ok(DecodedCharacterPack {
        character,
        lang: lang.to_string(),
        poses,
        dnd_prop,
        music_prop,
        total_bitmap_bytes,
    })
}

fn decode_optional_prop(path: &Path, bg: Rgb) -> Option<DecodedRgba> {
    if !path.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .ok()?;
    let crop = Crop {
        x0: 0,
        y0: 0,
        x1: reader.info().width,
        y1: reader.info().height,
    };
    decode_cropped_rgba(path, crop, bg, true).ok()
}

/// Decodes a compact downscaled portrait thumbnail (fitting within `max_w × max_h`) from a
/// character Pack's idle pose crop so the Character Library never retains full 1024×1024 bitmaps.
pub fn load_portrait_thumbnail(
    pack: &CharacterPackMeta,
    max_w: u32,
    max_h: u32,
) -> Result<Image, String> {
    let character = character::load(&pack.dir).map_err(|errs| errs.join("; "))?;
    let (rel, crop) = character.pose(State::Idle);
    let full = decode_cropped_rgba(&pack.dir.join(rel), crop, character.background, false)?;
    let scale = (max_w as f32 / full.width as f32)
        .min(max_h as f32 / full.height as f32)
        .min(1.0);
    let dst_w = ((full.width as f32 * scale).round() as u32).max(1);
    let dst_h = ((full.height as f32 * scale).round() as u32).max(1);

    // Clean box-averaged downscale for crisp portrait thumbnails without external resize deps.
    let mut pixels = vec![0u8; (dst_w * dst_h * 4) as usize];
    for dy in 0..dst_h {
        let sy0 = (dy as f32 * full.height as f32 / dst_h as f32).floor() as u32;
        let sy1 = (((dy + 1) as f32 * full.height as f32 / dst_h as f32).ceil() as u32)
            .min(full.height)
            .max(sy0 + 1);
        for dx in 0..dst_w {
            let sx0 = (dx as f32 * full.width as f32 / dst_w as f32).floor() as u32;
            let sx1 = (((dx + 1) as f32 * full.width as f32 / dst_w as f32).ceil() as u32)
                .min(full.width)
                .max(sx0 + 1);
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for sy in sy0..sy1 {
                let row = (sy * full.width) as usize;
                for sx in sx0..sx1 {
                    let off = (row + sx as usize) * 4;
                    r += full.pixels[off] as u64;
                    g += full.pixels[off + 1] as u64;
                    b += full.pixels[off + 2] as u64;
                    a += full.pixels[off + 3] as u64;
                    n += 1;
                }
            }
            let out = ((dy * dst_w + dx) * 4) as usize;
            pixels[out] = (r / n) as u8;
            pixels[out + 1] = (g / n) as u8;
            pixels[out + 2] = (b / n) as u8;
            pixels[out + 3] = (a / n) as u8;
        }
    }
    Ok(DecodedRgba {
        width: dst_w,
        height: dst_h,
        pixels,
    }
    .into_image())
}

fn decode_cropped_flattened(path: &Path, crop: Crop, bg: Rgb) -> Result<DecodedRgba, String> {
    decode_cropped_rgba(path, crop, bg, false)
}

/// Decodes `crop` from `path`. When `preserve_rgba_alpha` is true (transparent RGBA floor props
/// `dnd.png` / `music.png`), alpha pixels are preserved verbatim without flattening transparent
/// edges onto opaque `bg`.
fn decode_cropped_rgba(
    path: &Path,
    crop: Crop,
    bg: Rgb,
    preserve_rgba_alpha: bool,
) -> Result<DecodedRgba, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut data = vec![0u8; reader.output_buffer_size().ok_or("png too large")?];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if crop.x1 > info.width || crop.y1 > info.height {
        return Err(format!("{}: crop exceeds image bounds", path.display()));
    }
    let channels = info.color_type.samples();
    let has_alpha = channels == 4 || channels == 2;
    let w = crop.width();
    let h = crop.height();
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let row = &data[(crop.y0 + y) as usize * info.line_size..];
        for x in 0..w {
            let p = &row[(crop.x0 + x) as usize * channels..];
            let a = match channels {
                4 => p[3],
                2 => p[1],
                _ => 255,
            };
            let mut px = [
                p[0],
                if channels >= 3 { p[1] } else { p[0] },
                if channels >= 3 { p[2] } else { p[0] },
                a,
            ];
            if !(preserve_rgba_alpha && has_alpha) && a == 255 {
                character::flatten(&mut px, bg, PLATE_TOLERANCE);
            }
            let dst = ((y * w + x) * 4) as usize;
            pixels[dst..dst + 4].copy_from_slice(&px);
        }
    }
    Ok(DecodedRgba {
        width: w,
        height: h,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_solid_png(path: &Path, width: u32, height: u32, bg: [u8; 3], accent: [u8; 3]) {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let in_figure = x >= width / 4
                    && x < width * 3 / 4
                    && y >= height / 8
                    && y < height * 7 / 8;
                let c = if in_figure { accent } else { bg };
                let off = ((y * width + x) * 4) as usize;
                pixels[off] = c[0];
                pixels[off + 1] = c[1];
                pixels[off + 2] = c[2];
                pixels[off + 3] = 255;
            }
        }
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&pixels).unwrap();
    }

    pub(crate) fn create_temp_family_pack(root: &Path, id: &str, bg_hex: &str, bg_rgb: [u8; 3]) {
        let dir = root.join(id);
        let poses = dir.join("poses");
        std::fs::create_dir_all(&poses).unwrap();
        let toml = format!(
            r##"format = 1
id = "{id}"
name = "Family Member"
license = "CC0-1.0"
authors = ["Quack Test"]
languages = ["en"]
wake_word = "Hey Quack"
crop = [64, 0, 448, 512]
mouth = [200, 120, 300, 180]

[colors]
background = "{bg_hex}"
idle = "#d4ab63"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Say Hey Quack"
listening = "Listening…"
thinking = "Thinking…"
error = "Didn't catch that"
offline = "Offline"
"##
        );
        std::fs::write(dir.join("character.toml"), toml).unwrap();
        for name in ["idle", "listening", "thinking", "speaking", "error"] {
            write_solid_png(&poses.join(format!("{name}.png")), 512, 512, bg_rgb, [212, 171, 99]);
        }
    }

    #[test]
    fn discovers_alfred_and_family_pack_and_ignores_broken_dirs() {
        let workspace_chars = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../characters");
        let tmp = std::env::temp_dir().join(format!("quack-char-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("broken-pack")).unwrap();
        std::fs::write(tmp.join("broken-pack/character.toml"), "invalid = true").unwrap();
        create_temp_family_pack(&tmp, "family-member", "#000000", [0, 0, 0]);

        let packs = discover_packs(&[workspace_chars.clone(), tmp.clone()]);
        for expected in ["alfred", "guy", "character_a", "character_c", "character_b"] {
            assert!(
                packs.iter().any(|p| p.id == expected),
                "expected installed character kit '{expected}' in discovered packs"
            );
        }
        assert!(packs.iter().any(|p| p.id == "alfred" && p.background == Rgb(0x03, 0x05, 0x0d)));
        assert!(packs.iter().any(|p| p.id == "family-member" && p.background == Rgb(0, 0, 0)));
        assert!(!packs.iter().any(|p| p.id == "broken-pack"));

        let installed_five = discover_character_packs(&workspace_chars);
        assert!(
            installed_five.len() >= 5,
            "expected all 5 installed character kits, found {}",
            installed_five.len()
        );

        let single = discover_character_packs(&tmp);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, "family-member");
        assert_eq!(single[0].background, Rgb(0, 0, 0));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
