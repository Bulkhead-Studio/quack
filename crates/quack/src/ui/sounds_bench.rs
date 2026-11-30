// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Sounds overlay controller with off-UI-thread pack decoding, pure `#000000` stage,
//! and support for both legacy Alfred delta-sheets and compact 4-pose v2 packs (`timeline.json`).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use character::{Crop, Rgb, Sheet, State};
use serde::Deserialize;
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};

use super::Screen;
use super::anim::{Clip, Playhead};
use super::bidi::wrap_rtl_isolate;
use super::screen::PLATE_TOLERANCE;

/// Pure black stage colour so opaque black-matted poses blend seamlessly on the panel.
pub const STAGE_BLACK: Rgb = Rgb(0, 0, 0);

/// Default per-channel threshold below which near-black pixels snap to `#000000`.
pub const DEFAULT_NEAR_BLACK_THRESHOLD: u8 = 8;

/// Default RMS thresholds mapping `[0.0..1.0]` loudness to 4 poses (`0..=3`).
pub const DEFAULT_RMS_THRESHOLDS: [f32; 3] = [0.08, 0.25, 0.55];

/// Default RMS envelope window size in milliseconds.
pub const DEFAULT_FRAME_MS: u32 = 25;

/// Minimum horizontal width (pixels) for a full-bleed 1280×800 Quack Voices pack visual.
pub const PACK_VISUAL_MIN_WIDTH: u32 = 1280;
/// Minimum vertical height (pixels) for a full-bleed 1280×800 Quack Voices pack visual.
pub const PACK_VISUAL_MIN_HEIGHT: u32 = 800;
/// Accepted landscape aspect-ratio bounds (`width / height`, 16:10 = 1.60).
pub const PACK_VISUAL_MIN_ASPECT: f32 = 1.45;
pub const PACK_VISUAL_MAX_ASPECT: f32 = 1.85;

/// Validates that a Quack Voices Pack visual meets the full-bleed 1280×800 16:10 quality gate
/// (rejecting undersized, portrait, square, or overly stretched assets).
pub fn validate_pack_visual(width: u32, height: u32) -> Result<(), String> {
    if width < PACK_VISUAL_MIN_WIDTH || height < PACK_VISUAL_MIN_HEIGHT {
        return Err(format!(
            "pack visual {width}x{height} is smaller than minimum {PACK_VISUAL_MIN_WIDTH}x{PACK_VISUAL_MIN_HEIGHT}"
        ));
    }
    if width <= height {
        return Err(format!(
            "pack visual {width}x{height} must be landscape (width > height)"
        ));
    }
    let aspect = width as f32 / height as f32;
    if !(PACK_VISUAL_MIN_ASPECT..=PACK_VISUAL_MAX_ASPECT).contains(&aspect) {
        return Err(format!(
            "pack visual {width}x{height} aspect ratio {aspect:.2} is outside 16:10-compatible range {PACK_VISUAL_MIN_ASPECT:.2}..={PACK_VISUAL_MAX_ASPECT:.2}"
        ));
    }
    Ok(())
}

/// Decoded RGBA image buffer (`Send`, so PNG decoding and matte clamping run off the UI thread).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRgba {
    pub width: u32,
    pub height: u32,
    /// Tightly packed `width * height * 4` RGBA8 bytes.
    pub pixels: Vec<u8>,
}

impl DecodedRgba {
    pub fn into_image(self) -> Image {
        Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &self.pixels,
            self.width,
            self.height,
        ))
    }

    pub fn to_image(&self) -> Image {
        Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &self.pixels,
            self.width,
            self.height,
        ))
    }
}

/// One explicit pose keyframe in `timeline.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct TimelineKeyframe {
    pub at_ms: u32,
    pub pose: u8,
}

/// On-disk schema of a 4-pose v2 pack's `timeline.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct TimelineFile {
    pub title: Option<String>,
    pub audio: Option<PathBuf>,
    /// Optional 1024×1024 (or any even W×H) 2×2 `#000000`-matted sprite sheet.
    pub sprite_sheet: Option<PathBuf>,
    /// Optional 4 separate pose PNG files (used when `sprite_sheet` is omitted).
    pub poses: Option<[PathBuf; 4]>,
    #[serde(default = "default_frame_ms")]
    pub frame_ms: u32,
    #[serde(default = "default_thresholds")]
    pub thresholds: [f32; 3],
    pub rms_envelope: Option<Vec<f32>>,
    pub keyframes: Option<Vec<TimelineKeyframe>>,
    #[serde(default = "default_near_black_threshold")]
    pub near_black_threshold: u8,
}

fn default_frame_ms() -> u32 {
    DEFAULT_FRAME_MS
}

fn default_thresholds() -> [f32; 3] {
    DEFAULT_RMS_THRESHOLDS
}

fn default_near_black_threshold() -> u8 {
    DEFAULT_NEAR_BLACK_THRESHOLD
}

/// Runtime pose selector for a 4-pose v2 animation.
#[derive(Debug, Clone)]
pub struct PoseTimeline {
    pub frame_ms: u32,
    pub thresholds: [f32; 3],
    pub rms_envelope: Vec<f32>,
    pub keyframes: Vec<TimelineKeyframe>,
}

impl PoseTimeline {
    /// Pose index (`0..=3`) active at `elapsed_ms`.
    pub fn pose_at(&self, elapsed_ms: u32) -> usize {
        if !self.keyframes.is_empty() {
            let mut pose = 0usize;
            for kf in &self.keyframes {
                if kf.at_ms <= elapsed_ms {
                    pose = (kf.pose as usize).min(3);
                } else {
                    break;
                }
            }
            return pose;
        }
        if !self.rms_envelope.is_empty() {
            let step = self.frame_ms.max(1);
            let idx = (elapsed_ms / step) as usize;
            return self
                .rms_envelope
                .get(idx)
                .map_or(0, |&rms| rms_to_pose(rms, self.thresholds));
        }
        0
    }
}

/// Maps a normalized RMS value (`0.0..=1.0`) to a 4-pose index (`0..=3`) using ascending thresholds.
pub fn rms_to_pose(rms: f32, thresholds: [f32; 3]) -> usize {
    if rms >= thresholds[2] {
        3
    } else if rms >= thresholds[1] {
        2
    } else if rms >= thresholds[0] {
        1
    } else {
        0
    }
}

/// Computes a normalized `[0.0, 1.0]` RMS envelope from mono `i16` PCM samples.
pub fn envelope_from_pcm(samples: &[i16], sample_rate: u32, frame_ms: u32) -> Vec<f32> {
    let window = ((sample_rate as u64 * frame_ms.max(1) as u64) / 1000).max(1) as usize;
    samples
        .chunks(window)
        .map(|chunk| {
            let sum: f64 = chunk
                .iter()
                .map(|&s| {
                    let v = s as f64 / 32768.0;
                    v * v
                })
                .sum();
            ((sum / chunk.len() as f64).sqrt() as f32).clamp(0.0, 1.0)
        })
        .collect()
}

/// Splits a `#000000`-matted 2×2 sprite sheet (e.g. 1024×1024 → 4× 512×512) into 4 RGBA poses
/// in row-major order `[top-left, top-right, bottom-left, bottom-right]`, compositing any
/// translucency onto pure black and clamping near-black pixels and quadrant border fringes to
/// exact `#000000` (`[0, 0, 0, 255]`).
pub fn slice_2x2_black_matte(
    rgba: &[u8],
    width: u32,
    height: u32,
    near_black_threshold: u8,
) -> Result<[DecodedRgba; 4], String> {
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "2x2 sprite sheet must have even dimensions >= 2x2, got {width}x{height}"
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("sprite sheet dimensions overflow")?;
    if rgba.len() != expected {
        return Err(format!(
            "sprite sheet buffer length {} does not match {width}x{height} RGBA ({expected})",
            rgba.len()
        ));
    }

    let tile_w = width / 2;
    let tile_h = height / 2;
    let border_threshold = near_black_threshold.saturating_mul(2);
    let quadrants = [(0, 0), (tile_w, 0), (0, tile_h), (tile_w, tile_h)];

    let mut out = Vec::with_capacity(4);
    for (ox, oy) in quadrants {
        let mut pixels = vec![0u8; (tile_w * tile_h * 4) as usize];
        for y in 0..tile_h {
            let src_row = ((oy + y) as usize) * (width as usize) * 4;
            let dst_row = (y as usize) * (tile_w as usize) * 4;
            let on_y_edge = y == 0 || y + 1 == tile_h;
            for x in 0..tile_w {
                let s = src_row + ((ox + x) as usize) * 4;
                let d = dst_row + (x as usize) * 4;
                let a = rgba[s + 3] as u16;
                let mut r = ((rgba[s] as u16 * a) / 255) as u8;
                let mut g = ((rgba[s + 1] as u16 * a) / 255) as u8;
                let mut b = ((rgba[s + 2] as u16 * a) / 255) as u8;
                let on_edge = on_y_edge || x == 0 || x + 1 == tile_w;
                let thresh = if on_edge {
                    border_threshold
                } else {
                    near_black_threshold
                };
                if r <= thresh && g <= thresh && b <= thresh {
                    r = 0;
                    g = 0;
                    b = 0;
                }
                pixels[d] = r;
                pixels[d + 1] = g;
                pixels[d + 2] = b;
                pixels[d + 3] = 255;
            }
        }
        out.push(DecodedRgba {
            width: tile_w,
            height: tile_h,
            pixels,
        });
    }
    out.try_into().map_err(|_| "expected 4 quadrants".into())
}

#[derive(Deserialize)]
struct Manifest {
    gestures: BTreeMap<String, Gesture>,
    takes: BTreeMap<String, Take>,
}

#[derive(Deserialize)]
struct Gesture {
    alfred_animation: String,
    take_id: String,
}

#[derive(Deserialize)]
struct Take {
    file: PathBuf,
}

enum DecodedVisual {
    DeltaSheet {
        pose: DecodedRgba,
        rect: [f32; 4],
        clip: Arc<Clip>,
    },
    FourPose {
        poses: [DecodedRgba; 4],
        timeline: PoseTimeline,
    },
}

struct DecodedPack {
    title: String,
    sound: Arc<audio::Clip>,
    visual: DecodedVisual,
}

struct LoadRequest {
    generation: u64,
    root: PathBuf,
    pack: String,
    action: String,
}

struct LoadResult {
    generation: u64,
    pack: String,
    action: String,
    outcome: Result<DecodedPack, String>,
}

enum ActiveVisual {
    DeltaSheet(Playhead),
    FourPose {
        poses: [Image; 4],
        timeline: PoseTimeline,
        current: usize,
    },
}

struct Presentation {
    visual: ActiveVisual,
    started: Instant,
    source: audio::SourceId,
}

pub struct Bench {
    root: PathBuf,
    socket: UnixDatagram,
    player: audio::Player,
    showing: Option<Presentation>,
    generation: u64,
    load_tx: Sender<LoadRequest>,
    load_rx: Receiver<LoadResult>,
}

impl Bench {
    pub fn open(root: PathBuf, player: audio::Player) -> Result<Self, String> {
        let address = root.join("control.sock");
        let _ = std::fs::remove_file(&address);
        let socket =
            UnixDatagram::bind(&address).map_err(|e| format!("{}: {e}", address.display()))?;
        socket.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (load_tx, worker_rx) = mpsc::channel::<LoadRequest>();
        let (worker_tx, load_rx) = mpsc::channel::<LoadResult>();
        std::thread::Builder::new()
            .name("sounds-loader".into())
            .spawn(move || loader_loop(worker_rx, worker_tx))
            .map_err(|e| format!("sounds-loader thread: {e}"))?;
        Ok(Self {
            root,
            socket,
            player,
            showing: None,
            generation: 0,
            load_tx,
            load_rx,
        })
    }

    pub fn poll(&mut self, screen: &impl Screen) {
        let mut message = [0; 256];
        match self.socket.recv(&mut message) {
            Ok(size) => {
                let command = String::from_utf8_lossy(&message[..size]);
                let words: Vec<_> = command.split_ascii_whitespace().collect();
                let result = match words.as_slice() {
                    ["play", pack, action] => self.enqueue_play(pack, action),
                    ["close"] => {
                        self.generation = self.generation.wrapping_add(1);
                        self.close(screen);
                        log::info!(event = "sounds_closed"; "Sounds returned to the clock");
                        Ok(())
                    }
                    _ => Err("expected play PACKAGE ACTION or close".into()),
                };
                if let Err(e) = result {
                    log::warn!(event = "sounds_rejected"; "Sounds rejected: {e}");
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => log::warn!("Sounds socket: {e}"),
        }

        // Apply only the newest decoded pack matching the current generation.
        while let Ok(res) = self.load_rx.try_recv() {
            if res.generation != self.generation {
                continue;
            }
            match res.outcome {
                Ok(decoded) => {
                    if let Err(e) = self.present(screen, &res.pack, &res.action, decoded) {
                        log::warn!(event = "sounds_rejected"; "Sounds failed: {e}");
                    }
                }
                Err(e) => {
                    log::warn!(event = "sounds_rejected"; "Sounds rejected: {e}");
                }
            }
        }

        if let Some(showing) = &mut self.showing {
            let elapsed = showing.started.elapsed();
            match &mut showing.visual {
                ActiveVisual::DeltaSheet(head) => {
                    let frame = (elapsed.as_secs_f32() * head.clip.anim.fps) as u32;
                    if head.seek(frame) {
                        screen.set_sounds_gesture(frame_image(head));
                    }
                }
                ActiveVisual::FourPose {
                    poses,
                    timeline,
                    current,
                } => {
                    let next = timeline.pose_at(elapsed.as_millis() as u32);
                    if next != *current {
                        *current = next;
                        screen.set_sounds_gesture(poses[next].clone());
                    }
                }
            }
        }
    }

    fn enqueue_play(&mut self, pack: &str, action: &str) -> Result<(), String> {
        if !valid_id(pack) {
            return Err("invalid package id".into());
        }
        if !valid_id(action) {
            return Err("invalid action id".into());
        }
        self.generation = self.generation.wrapping_add(1);
        let req = LoadRequest {
            generation: self.generation,
            root: self.root.clone(),
            pack: pack.to_string(),
            action: action.to_string(),
        };
        self.load_tx
            .send(req)
            .map_err(|_| "sounds loader thread stopped".to_string())
    }

    fn present(
        &mut self,
        screen: &impl Screen,
        pack: &str,
        action: &str,
        decoded: DecodedPack,
    ) -> Result<(), String> {
        self.close(screen);
        let title = wrap_rtl_isolate(&decoded.title);
        let stage_bg = Color::from_rgb_u8(STAGE_BLACK.0, STAGE_BLACK.1, STAGE_BLACK.2);

        let visual = match decoded.visual {
            DecodedVisual::DeltaSheet { pose, rect, clip } => {
                let head = Playhead::new(clip);
                screen.set_sounds_view(&title, stage_bg, pose.into_image(), rect);
                screen.set_sounds_gesture(frame_image(&head));
                ActiveVisual::DeltaSheet(head)
            }
            DecodedVisual::FourPose { poses, timeline } => {
                let images: [Image; 4] = poses.map(DecodedRgba::into_image);
                let initial = timeline.pose_at(0);
                // Full 620x620 stage rect so gesture image swaps cleanly without flashing the base pose.
                screen.set_sounds_view(
                    &title,
                    stage_bg,
                    Image::default(),
                    [0.0, 0.0, 620.0, 620.0],
                );
                screen.set_sounds_gesture(images[initial].clone());
                ActiveVisual::FourPose {
                    poses: images,
                    timeline,
                    current: initial,
                }
            }
        };

        if let Err(error) = screen.window().take_snapshot() {
            self.close(screen);
            return Err(format!("first headless frame: {error}"));
        }
        log::info!(event = "sounds_frame_ready", package = pack; "Sounds first frame: {pack}");
        let started = Instant::now();
        let source = self.player.play(&decoded.sound);
        log::info!(
            event = "sounds_audio_queued",
            package = pack,
            source = source.0,
            duration_ms = decoded.sound.duration().as_millis() as u64;
            "Sounds queued {action} from {pack}"
        );
        self.showing = Some(Presentation {
            visual,
            started,
            source,
        });
        Ok(())
    }

    fn close(&mut self, screen: &impl Screen) {
        if let Some(showing) = self.showing.take() {
            self.player.stop(showing.source);
        }
        screen.set_sounds_view("", Color::default(), Image::default(), [0.0; 4]);
        screen.set_sounds_gesture(Image::default());
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.root.join("control.sock"));
    }
}

fn loader_loop(rx: Receiver<LoadRequest>, tx: Sender<LoadResult>) {
    while let Ok(req) = rx.recv() {
        // Coalesce burst requests: always decode the latest pending command.
        let mut latest = req;
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        let outcome = decode_pack(&latest.root, &latest.pack, &latest.action);
        if tx
            .send(LoadResult {
                generation: latest.generation,
                pack: latest.pack,
                action: latest.action,
                outcome,
            })
            .is_err()
        {
            break;
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Decodes a Sounds package off the UI thread (supports both 4-pose v2 `timeline.json` and
/// legacy Alfred delta-sheet packs).
fn decode_pack(root: &Path, pack: &str, action: &str) -> Result<DecodedPack, String> {
    if !valid_id(pack) {
        return Err("invalid package id".into());
    }
    let dir = root.join(pack).canonicalize().map_err(|e| e.to_string())?;
    let canon_root = root.canonicalize().map_err(|e| e.to_string())?;
    if dir.parent() != Some(canon_root.as_path()) {
        return Err("package is outside the library".into());
    }

    if dir.join("timeline.json").is_file() {
        decode_four_pose_pack(&dir, pack, action)
    } else {
        decode_delta_sheet_pack(&dir, action)
    }
}

fn decode_four_pose_pack(dir: &Path, pack: &str, action: &str) -> Result<DecodedPack, String> {
    let timeline_path = within(dir, &dir.join("timeline.json"))?;
    let file: TimelineFile = serde_json::from_slice(
        &std::fs::read(&timeline_path).map_err(|e| format!("{}: {e}", timeline_path.display()))?,
    )
    .map_err(|e| format!("timeline.json: {e}"))?;

    let poses = if let Some(sheet_rel) = &file.sprite_sheet {
        let sheet_path = within(dir, &dir.join(sheet_rel))?;
        let raw = decode_png_rgba(&sheet_path)?;
        slice_2x2_black_matte(
            &raw.pixels,
            raw.width,
            raw.height,
            file.near_black_threshold,
        )?
    } else if let Some(pose_paths) = &file.poses {
        let mut decoded = Vec::with_capacity(4);
        for rel in pose_paths {
            let p = within(dir, &dir.join(rel))?;
            let mut img = decode_png_rgba(&p)?;
            clamp_rgba_black_matte(&mut img.pixels, file.near_black_threshold);
            decoded.push(img);
        }
        decoded
            .try_into()
            .map_err(|_| "expected 4 poses".to_string())?
    } else {
        return Err("timeline.json must specify either sprite_sheet or poses".into());
    };

    let audio_rel = if let Some(a) = file.audio {
        a
    } else if dir.join("sounds.json").is_file() {
        let manifest: Manifest = serde_json::from_slice(
            &std::fs::read(within(dir, &dir.join("sounds.json"))?).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let gesture = manifest.gestures.get(action).ok_or("gesture unavailable")?;
        manifest
            .takes
            .get(&gesture.take_id)
            .ok_or("take unavailable")?
            .file
            .clone()
    } else {
        PathBuf::from(format!("{action}.wav"))
    };
    let sound =
        audio::Clip::from_wav(&within(dir, &dir.join(audio_rel))?).map_err(|e| e.to_string())?;

    let mut keyframes = file.keyframes.unwrap_or_default();
    keyframes.sort_by_key(|k| k.at_ms);

    let rms_envelope = match file.rms_envelope {
        Some(env) => env,
        None if keyframes.is_empty() => {
            envelope_from_pcm(&sound.samples, audio::OUTPUT_RATE, file.frame_ms)
        }
        None => Vec::new(),
    };

    Ok(DecodedPack {
        title: file.title.unwrap_or_else(|| pack.to_string()),
        sound,
        visual: DecodedVisual::FourPose {
            poses,
            timeline: PoseTimeline {
                frame_ms: file.frame_ms.max(1),
                thresholds: file.thresholds,
                rms_envelope,
                keyframes,
            },
        },
    })
}

fn decode_delta_sheet_pack(dir: &Path, action: &str) -> Result<DecodedPack, String> {
    let character = character::load(dir).map_err(|errors| errors.join(", "))?;
    let manifest: Manifest = serde_json::from_slice(
        &std::fs::read(within(dir, &dir.join("sounds.json"))?).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let gesture = manifest.gestures.get(action).ok_or("gesture unavailable")?;
    let take = manifest
        .takes
        .get(&gesture.take_id)
        .ok_or("take unavailable")?;
    let animation = character
        .animation(&gesture.alfred_animation)
        .ok_or("animation unavailable")?
        .clone();
    let (path, crop) = character.pose(State::Idle);
    let pose = decode_cropped_pose(&within(dir, path)?, crop, character.background, STAGE_BLACK)?;
    let [x0, y0, x1, y1] = animation.rect;
    let width = crop.width() as f32;
    let height = crop.height() as f32;
    let scale = 620.0 / width.max(height);
    let rect = [
        (620.0 - width * scale) / 2.0 + (x0 - crop.x0 as f32) * scale,
        (620.0 - height * scale) / 2.0 + (y0 - crop.y0 as f32) * scale,
        (x1 - x0) * scale,
        (y1 - y0) * scale,
    ];
    let mut sheet = Sheet::load(&within(dir, &animation.file)?, animation.size)?;
    sheet.flatten(character.background, PLATE_TOLERANCE);
    if character.background != STAGE_BLACK {
        remap_sheet_background(&mut sheet, character.background, STAGE_BLACK);
    }
    let clip = Arc::new(Clip::new(animation, Arc::new(sheet)));
    let sound =
        audio::Clip::from_wav(&within(dir, &dir.join(&take.file))?).map_err(|e| e.to_string())?;

    Ok(DecodedPack {
        title: character.name,
        sound,
        visual: DecodedVisual::DeltaSheet { pose, rect, clip },
    })
}

fn remap_sheet_background(sheet: &mut Sheet, from: Rgb, to: Rgb) {
    for frame in &mut sheet.frames {
        for px in frame.pixels.chunks_exact_mut(4) {
            if px[0] == from.0 && px[1] == from.1 && px[2] == from.2 {
                px[0] = to.0;
                px[1] = to.1;
                px[2] = to.2;
            }
        }
    }
}

fn decode_png_rgba(path: &Path) -> Result<DecodedRgba, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut data = vec![0; reader.output_buffer_size().ok_or("png too large")?];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let channels = info.color_type.samples();
    let w = info.width;
    let h = info.height;
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let row = &data[y as usize * info.line_size..];
        for x in 0..w {
            let p = &row[x as usize * channels..];
            let d = ((y * w + x) * 4) as usize;
            match channels {
                4 => {
                    pixels[d..d + 4].copy_from_slice(&p[..4]);
                }
                3 => {
                    pixels[d] = p[0];
                    pixels[d + 1] = p[1];
                    pixels[d + 2] = p[2];
                    pixels[d + 3] = 255;
                }
                2 => {
                    pixels[d] = p[0];
                    pixels[d + 1] = p[0];
                    pixels[d + 2] = p[0];
                    pixels[d + 3] = p[1];
                }
                _ => {
                    pixels[d] = p[0];
                    pixels[d + 1] = p[0];
                    pixels[d + 2] = p[0];
                    pixels[d + 3] = 255;
                }
            }
        }
    }
    Ok(DecodedRgba {
        width: w,
        height: h,
        pixels,
    })
}

fn clamp_rgba_black_matte(pixels: &mut [u8], near_black_threshold: u8) {
    for px in pixels.chunks_exact_mut(4) {
        let a = px[3] as u16;
        let r = ((px[0] as u16 * a) / 255) as u8;
        let g = ((px[1] as u16 * a) / 255) as u8;
        let b = ((px[2] as u16 * a) / 255) as u8;
        if r <= near_black_threshold && g <= near_black_threshold && b <= near_black_threshold {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
        px[3] = 255;
    }
}

fn decode_cropped_pose(
    path: &Path,
    crop: Crop,
    src_bg: Rgb,
    stage_bg: Rgb,
) -> Result<DecodedRgba, String> {
    let raw = decode_png_rgba(path)?;
    if crop.x1 > raw.width || crop.y1 > raw.height {
        return Err(format!("{}: crop exceeds image bounds", path.display()));
    }
    let w = crop.width();
    let h = crop.height();
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let src_row = ((crop.y0 + y) as usize) * (raw.width as usize) * 4;
        let dst_row = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            let s = src_row + ((crop.x0 + x) as usize) * 4;
            let d = dst_row + (x as usize) * 4;
            let mut px = [
                raw.pixels[s],
                raw.pixels[s + 1],
                raw.pixels[s + 2],
                raw.pixels[s + 3],
            ];
            character::flatten(&mut px, src_bg, PLATE_TOLERANCE);
            if px[0] == src_bg.0 && px[1] == src_bg.1 && px[2] == src_bg.2 {
                px[0] = stage_bg.0;
                px[1] = stage_bg.1;
                px[2] = stage_bg.2;
            }
            pixels[d..d + 4].copy_from_slice(&px);
        }
    }
    Ok(DecodedRgba {
        width: w,
        height: h,
        pixels,
    })
}

fn within(dir: &Path, path: &Path) -> Result<PathBuf, String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if !path.starts_with(dir) {
        return Err("asset is outside its package".into());
    }
    Ok(path)
}

fn frame_image(head: &Playhead) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &head.pixels,
        head.clip.width(),
        head.clip.height(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(rgba).unwrap();
    }

    fn write_test_wav(path: &Path, samples: &[i16]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for &s in samples {
            w.write_sample(s).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn slice_2x2_black_matte_splits_1024_and_clamps_near_black_edges() {
        let w = 1024u32;
        let h = 1024u32;
        let mut sheet = vec![0u8; (w * h * 4) as usize];
        // Fill entire sheet with noisy near-black (#040506) that must clamp to #000000.
        for px in sheet.chunks_exact_mut(4) {
            px.copy_from_slice(&[4, 5, 6, 255]);
        }
        // Place a distinct bright marker at the center of each 512x512 quadrant.
        let markers = [
            (256u32, 256u32, [240u8, 60, 40, 255]), // TL
            (768, 256, [40, 230, 80, 255]),         // TR
            (256, 768, [50, 120, 245, 255]),        // BL
            (768, 768, [250, 210, 40, 255]),        // BR
        ];
        for (mx, my, color) in markers {
            let off = ((my * w + mx) * 4) as usize;
            sheet[off..off + 4].copy_from_slice(&color);
        }
        // Place a slightly brighter fringe (12, 12, 12) right on the quadrant border (x=511, y=10)
        // which should clamp under the 2x edge-border threshold (16).
        let seam = ((10 * w + 511) * 4) as usize;
        sheet[seam..seam + 4].copy_from_slice(&[12, 12, 12, 255]);
        // Place a semi-transparent pixel at (100, 100) to verify black-matte premultiplication.
        let semi = ((100 * w + 100) * 4) as usize;
        sheet[semi..semi + 4].copy_from_slice(&[200, 100, 50, 128]);

        let poses = slice_2x2_black_matte(&sheet, w, h, DEFAULT_NEAR_BLACK_THRESHOLD).unwrap();
        for (idx, pose) in poses.iter().enumerate() {
            assert_eq!(pose.width, 512);
            assert_eq!(pose.height, 512);
            assert_eq!(pose.pixels.len(), 512 * 512 * 4);
            // Background corner clamped to exact #000000 opaque.
            assert_eq!(&pose.pixels[0..4], &[0, 0, 0, 255]);
            // Center marker preserved intact.
            let c = ((256 * 512 + 256) * 4) as usize;
            assert_eq!(&pose.pixels[c..c + 4], &markers[idx].2);
        }
        // Seam pixel on right edge of TL tile clamped to #000000.
        let tl_seam = ((10 * 512 + 511) * 4) as usize;
        assert_eq!(&poses[0].pixels[tl_seam..tl_seam + 4], &[0, 0, 0, 255]);
        // Semi-transparent pixel composited over #000000.
        let tl_semi = ((100 * 512 + 100) * 4) as usize;
        assert_eq!(&poses[0].pixels[tl_semi..tl_semi + 4], &[100, 50, 25, 255]);
    }

    #[test]
    fn slice_2x2_black_matte_rejects_invalid_inputs() {
        assert!(slice_2x2_black_matte(&[0; 12], 3, 2, 8).is_err());
        assert!(slice_2x2_black_matte(&[0; 12], 4, 4, 8).is_err());
    }

    #[test]
    fn rms_envelope_and_timeline_pose_switching() {
        let tl = PoseTimeline {
            frame_ms: 50,
            thresholds: DEFAULT_RMS_THRESHOLDS,
            rms_envelope: vec![0.02, 0.12, 0.35, 0.80, 0.01],
            keyframes: Vec::new(),
        };
        assert_eq!(tl.pose_at(0), 0);
        assert_eq!(tl.pose_at(50), 1);
        assert_eq!(tl.pose_at(110), 2);
        assert_eq!(tl.pose_at(175), 3);
        assert_eq!(tl.pose_at(220), 0);
        assert_eq!(tl.pose_at(999), 0);

        let kf_tl = PoseTimeline {
            frame_ms: 25,
            thresholds: DEFAULT_RMS_THRESHOLDS,
            rms_envelope: Vec::new(),
            keyframes: vec![
                TimelineKeyframe { at_ms: 0, pose: 0 },
                TimelineKeyframe {
                    at_ms: 120,
                    pose: 2,
                },
                TimelineKeyframe {
                    at_ms: 300,
                    pose: 3,
                },
            ],
        };
        assert_eq!(kf_tl.pose_at(50), 0);
        assert_eq!(kf_tl.pose_at(120), 2);
        assert_eq!(kf_tl.pose_at(500), 3);
    }

    #[test]
    fn four_pose_pack_decodes_off_thread_with_auto_rms_envelope() {
        let root =
            std::env::temp_dir().join(format!("quack-sounds-v2-test-{}", std::process::id()));
        let pack_dir = root.join("duck");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&pack_dir).unwrap();

        // Build a compact 16x16 2x2 sprite sheet PNG and a 200 ms WAV (100 ms silence + 100 ms loud).
        let mut sheet = vec![3u8; 16 * 16 * 4];
        for px in sheet.chunks_exact_mut(4) {
            px[3] = 255;
        }
        sheet[((4 * 16 + 4) * 4)..((4 * 16 + 4) * 4 + 4)].copy_from_slice(&[255, 200, 0, 255]);
        write_test_png(&pack_dir.join("sheet.png"), 16, 16, &sheet);

        let mut samples = vec![0i16; 1600]; // 100 ms quiet
        samples.extend(std::iter::repeat_n(26_000i16, 1600)); // 100 ms loud (~0.79 RMS)
        write_test_wav(&pack_dir.join("quack.wav"), &samples);

        std::fs::write(
            pack_dir.join("timeline.json"),
            r#"{"title":"Duck","sprite_sheet":"sheet.png","audio":"quack.wav","frame_ms":50}"#,
        )
        .unwrap();

        // Run through the real background loader worker channel.
        let (req_tx, worker_rx) = mpsc::channel();
        let (worker_tx, res_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || loader_loop(worker_rx, worker_tx));
        req_tx
            .send(LoadRequest {
                generation: 1,
                root: root.clone(),
                pack: "duck".into(),
                action: "quack".into(),
            })
            .unwrap();
        let res = res_rx.recv().unwrap();
        drop(req_tx);
        handle.join().unwrap();

        assert_eq!(res.generation, 1);
        let decoded = res.outcome.expect("4-pose pack decodes");
        assert_eq!(decoded.title, "Duck");
        let DecodedVisual::FourPose { poses, timeline } = decoded.visual else {
            panic!("expected FourPose visual");
        };
        assert_eq!(poses[0].width, 8);
        assert_eq!(poses[0].height, 8);
        assert_eq!(timeline.pose_at(10), 0, "quiet first 100 ms -> pose 0");
        assert_eq!(timeline.pose_at(125), 3, "loud second 100 ms -> pose 3");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_pack_visual_enforces_1280x800_landscape_16_10() {
        assert!(validate_pack_visual(1280, 800).is_ok());
        assert!(validate_pack_visual(1920, 1200).is_ok());
        assert!(validate_pack_visual(1920, 1080).is_ok());

        // Reject undersized, portrait, square, and overly wide assets.
        assert!(validate_pack_visual(254, 660).is_err());
        assert!(validate_pack_visual(512, 512).is_err());
        assert!(validate_pack_visual(1024, 1024).is_err());
        assert!(validate_pack_visual(1280, 1280).is_err());
        assert!(validate_pack_visual(800, 1280).is_err());
        assert!(validate_pack_visual(1279, 800).is_err());
        assert!(validate_pack_visual(1280, 799).is_err());
        assert!(validate_pack_visual(2560, 800).is_err());
    }
}
