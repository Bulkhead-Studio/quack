// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Option 1B Cutout Rig v1 schema, security-hardened loader, evaluator,
//! and fast CPU affine RGBA compositor.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::f32::consts::{PI, TAU};
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::Rgb;

pub const RIG_VERSION: u32 = 1;
pub const RIG_MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const RIG_MAX_PART_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const RIG_MAX_CLIP_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const RIG_MAX_COMPRESSED_BYTES: usize = 6 * 1024 * 1024;
pub const RIG_MAX_CLIP_FRAMES: u32 = 300;
pub const RIG_MAX_PARTS: usize = 32;
pub const RIG_MAX_BONES: usize = 32;
pub const RIG_MAX_CLIPS: usize = 24;
pub const RIG_MAX_FX_PER_CLIP: usize = 16;
pub const RIG_MAX_PART_DIM: u32 = 4096;
pub const RIG_MAX_PART_PIXELS: u64 = 4_000_000;
pub const RIG_MAX_DECODED_BYTES: usize = 4 * 1024 * 1024;

const RIG_CROSSFADE_SECS: f32 = 0.18;

fn default_archetype() -> String {
    "adult".to_string()
}

fn default_duration() -> f32 {
    4.0
}

fn default_true() -> bool {
    true
}

fn default_one() -> f32 {
    1.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigManifest {
    pub version: u32,
    pub id: String,
    #[serde(default = "default_archetype")]
    pub archetype: String,
    #[serde(default)]
    pub height_cm: Option<f32>,
    #[serde(default)]
    pub sleep_scale: Option<f32>,
    pub canvas: [u32; 2],
    pub content_box: [f32; 4],
    pub parts: BTreeMap<String, RigPartSpec>,
    pub bones: Vec<RigBoneSpec>,
    pub clips: BTreeMap<String, RigClipSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigPartSpec {
    pub file: String,
    pub rect: [f32; 4],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigBoneSpec {
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    pub pivot: [f32; 2],
    #[serde(default)]
    pub z: i32,
    #[serde(default)]
    pub part: Option<String>,
    #[serde(default)]
    pub slot: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigClipSpec {
    pub fps_cap: u32,
    #[serde(default = "default_duration")]
    pub duration: f32,
    #[serde(rename = "loop", default = "default_true")]
    pub looping: bool,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub pause_sec: f32,
    #[serde(default)]
    pub content_box: Option<[f32; 4]>,
    #[serde(default)]
    pub slots: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub tracks: BTreeMap<String, RigTrackSpec>,
    #[serde(default)]
    pub blink: Option<RigBlinkSpec>,
    #[serde(default)]
    pub fx: Vec<RigFxSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigBlinkSpec {
    pub bone: String,
    pub part: String,
    pub interval_sec: f32,
    pub duration_sec: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RigFxKind {
    GoldNote,
    Sparkle,
    Dot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigFxSpec {
    pub kind: RigFxKind,
    pub origin: [f32; 2],
    pub drift: [f32; 2],
    pub period: f32,
    #[serde(default)]
    pub phase: f32,
    #[serde(default = "default_one")]
    pub scale: f32,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RigTrackSpec {
    pub rot_base: f32,
    pub rot_amp: f32,
    pub rot_hz: f32,
    pub rot_phase: f32,
    pub rot_amp2: f32,
    pub rot_hz2: f32,
    pub rot_phase2: f32,
    pub dx_base: f32,
    pub dx_amp: f32,
    pub dx_hz: f32,
    pub dx_phase: f32,
    pub dy_base: f32,
    pub dy_amp: f32,
    pub dy_hz: f32,
    pub dy_phase: f32,
    pub scale_x_base: f32,
    pub scale_x_amp: f32,
    pub scale_y_base: f32,
    pub scale_y_amp: f32,
    pub scale_hz: f32,
    pub scale_phase: f32,
    pub audio_rot_deg: f32,
    pub audio_dy: f32,
    pub audio_scale_y: f32,
    pub alpha: f32,
}

impl Default for RigTrackSpec {
    fn default() -> Self {
        Self {
            rot_base: 0.0,
            rot_amp: 0.0,
            rot_hz: 0.0,
            rot_phase: 0.0,
            rot_amp2: 0.0,
            rot_hz2: 0.0,
            rot_phase2: 0.0,
            dx_base: 0.0,
            dx_amp: 0.0,
            dx_hz: 0.0,
            dx_phase: 0.0,
            dy_base: 0.0,
            dy_amp: 0.0,
            dy_hz: 0.0,
            dy_phase: 0.0,
            scale_x_base: 1.0,
            scale_x_amp: 0.0,
            scale_y_base: 1.0,
            scale_y_amp: 0.0,
            scale_hz: 0.0,
            scale_phase: 0.0,
            audio_rot_deg: 0.0,
            audio_dy: 0.0,
            audio_scale_y: 0.0,
            alpha: 1.0,
        }
    }
}

#[derive(Clone, Debug)]
struct DecodedPart {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
struct LoadedClipFile {
    width: u32,
    height: u32,
    is_animated: bool,
    has_alpha: bool,
    num_frames: u32,
    loop_duration_ms: u64,
    is_webp: bool,
    bytes: Arc<[u8]>,
}

#[derive(Clone, Debug)]
pub struct LoadedRig {
    manifest: RigManifest,
    parts: BTreeMap<String, DecodedPart>,
    clip_files: BTreeMap<String, LoadedClipFile>,
    bone_index: BTreeMap<String, usize>,
    topo_order: Vec<usize>,
    draw_order: Vec<usize>,
    decoded_bytes: usize,
}

impl LoadedRig {
    /// Loads and validates `kit_dir/rig.json`, decodes part textures, and inspects
    /// clip file headers with strict path-containment, dimension, and memory-budget enforcement.
    pub fn load(kit_dir: &Path) -> Result<Self, String> {
        let canon_kit = kit_dir
            .canonicalize()
            .map_err(|e| format!("canonicalize kit dir {}: {e}", kit_dir.display()))?;
        let kit_name = canon_kit
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "invalid kit directory name".to_string())?;

        let rig_path = kit_dir.join("rig.json");
        let canon_rig = rig_path
            .canonicalize()
            .map_err(|e| format!("canonicalize rig.json: {e}"))?;
        if !canon_rig.starts_with(&canon_kit) {
            return Err("rig.json escapes kit directory".into());
        }
        let manifest_bytes = read_bounded_file(&canon_rig, RIG_MAX_MANIFEST_BYTES, "rig.json")?;
        let manifest: RigManifest =
            serde_json::from_slice(&manifest_bytes).map_err(|e| format!("parse rig.json: {e}"))?;

        if manifest.id != kit_name {
            return Err(format!(
                "rig id {:?} does not match kit directory {:?}",
                manifest.id, kit_name
            ));
        }

        let (bone_index, topo_order, draw_order) = validate_manifest(&manifest)?;

        let has_clip_files = manifest.clips.values().any(|c| c.file.is_some());
        let rig_dir_canon = if !manifest.parts.is_empty() || has_clip_files {
            let rig_dir = canon_kit.join("rig");
            let canon = rig_dir
                .canonicalize()
                .map_err(|e| format!("canonicalize rig/ directory: {e}"))?;
            if !canon.starts_with(&canon_kit) || !canon.is_dir() {
                return Err("rig/ directory escapes kit directory or is not a directory".into());
            }
            Some(canon)
        } else {
            None
        };

        let mut parts = BTreeMap::new();
        let mut parts_decoded_bytes = 0usize;
        for (part_key, spec) in &manifest.parts {
            validate_part_rel_path(part_key, &spec.file)?;
            let rig_root = rig_dir_canon
                .as_ref()
                .ok_or_else(|| "missing rig/ directory".to_string())?;
            let canon_part = resolve_rig_subpath(part_key, &canon_kit, rig_root, &spec.file)?;
            let remaining = RIG_MAX_DECODED_BYTES.saturating_sub(parts_decoded_bytes);
            let decoded = decode_part_file(part_key, &canon_part, &spec.file, remaining)?;
            parts_decoded_bytes += decoded.rgba.len();
            parts.insert(part_key.clone(), decoded);
        }

        let mut clip_files = BTreeMap::new();
        let mut total_clip_compressed = 0usize;
        let mut max_clip_frame_rgba = 0usize;
        for (clip_name, clip) in &manifest.clips {
            let Some(rel) = &clip.file else {
                continue;
            };
            if clip_files.contains_key(rel) {
                continue;
            }
            let label = format!("clip:{clip_name}");
            validate_part_rel_path(&label, rel)?;
            let rig_root = rig_dir_canon
                .as_ref()
                .ok_or_else(|| "missing rig/ directory".to_string())?;
            let canon_clip = resolve_rig_subpath(&label, &canon_kit, rig_root, rel)?;
            let cf = load_clip_file_header(&label, &canon_clip, rel)?;
            total_clip_compressed = total_clip_compressed
                .checked_add(cf.bytes.len())
                .ok_or_else(|| "clip compressed size overflow".to_string())?;
            if total_clip_compressed > RIG_MAX_COMPRESSED_BYTES {
                return Err(format!(
                    "clip '{clip_name}' pushes total compressed size {total_clip_compressed} past limit {RIG_MAX_COMPRESSED_BYTES}"
                ));
            }
            let frame_rgba = (cf.width as usize)
                .saturating_mul(cf.height as usize)
                .saturating_mul(4);
            max_clip_frame_rgba = max_clip_frame_rgba.max(frame_rgba);
            clip_files.insert(rel.clone(), cf);
        }

        let decoded_bytes = parts_decoded_bytes
            .saturating_add(total_clip_compressed)
            .saturating_add(max_clip_frame_rgba.saturating_mul(2));

        Ok(Self {
            manifest,
            parts,
            clip_files,
            bone_index,
            topo_order,
            draw_order,
            decoded_bytes,
        })
    }

    pub fn decoded_bytes(&self) -> usize {
        self.decoded_bytes
    }

    pub fn manifest(&self) -> &RigManifest {
        &self.manifest
    }

    pub fn clip_or_fallback(&self, name: &str) -> Option<(&str, &RigClipSpec)> {
        let mapped = match name {
            "sleeping" => "sleep",
            "muted" => "dnd",
            other => other,
        };
        if let Some((k, v)) = self.manifest.clips.get_key_value(mapped) {
            return Some((k.as_str(), v));
        }
        if let Some((k, v)) = self.manifest.clips.get_key_value(name) {
            return Some((k.as_str(), v));
        }
        self.manifest
            .clips
            .get_key_value("idle")
            .map(|(k, v)| (k.as_str(), v))
    }

    pub fn is_clip_still(&self, name: &str) -> bool {
        self.clip_or_fallback(name)
            .is_some_and(|(_, clip)| clip.fps_cap == 0)
    }

    pub fn content_aspect(&self, clip_name: &str) -> f32 {
        if let Some((_, clip)) = self.clip_or_fallback(clip_name) {
            if let Some([x0, y0, x1, y1]) = clip.content_box {
                let w = (x1 - x0).max(1.0);
                let h = (y1 - y0).max(1.0);
                return w / h;
            }
            if let Some(rel) = &clip.file
                && let Some(cf) = self.clip_files.get(rel)
            {
                return cf.width as f32 / cf.height.max(1) as f32;
            }
        }
        let [x0, y0, x1, y1] = self.manifest.content_box;
        let w = (x1 - x0).max(1.0);
        let h = (y1 - y0).max(1.0);
        w / h
    }
}

fn resolve_rig_subpath(
    label: &str,
    canon_kit: &Path,
    rig_root: &Path,
    rel: &str,
) -> Result<std::path::PathBuf, String> {
    let target = canon_kit.join(rel);
    let canon = target
        .canonicalize()
        .map_err(|e| format!("{label} ({rel}): {e}"))?;
    if !canon.starts_with(rig_root) {
        return Err(format!("{label} ({rel}) escapes rig/ directory"));
    }
    Ok(canon)
}

fn read_bounded_file(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{label}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{label}: not a regular file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{label}: size {} exceeds limit {max_bytes}",
            meta.len()
        ));
    }
    let file = File::open(path).map_err(|e| format!("{label}: {e}"))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{label}: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("{label}: exceeds limit {max_bytes} bytes"));
    }
    Ok(buf)
}

fn validate_part_rel_path(part_key: &str, rel: &str) -> Result<(), String> {
    if rel.is_empty()
        || rel.contains("..")
        || rel.contains('\0')
        || rel.contains('\r')
        || rel.contains('\n')
        || rel.contains('\\')
        || rel.starts_with('/')
    {
        return Err(format!("part '{part_key}' has unsafe file path {rel:?}"));
    }
    if !rel.starts_with("rig/") {
        return Err(format!(
            "part '{part_key}' file {rel:?} must start with \"rig/\""
        ));
    }
    let lower = rel.to_ascii_lowercase();
    if !(lower.ends_with(".webp") || lower.ends_with(".png")) {
        return Err(format!(
            "part '{part_key}' file {rel:?} must end with .webp or .png"
        ));
    }
    Ok(())
}

fn validate_part_dims(
    part_key: &str,
    w: u32,
    h: u32,
    remaining_budget: usize,
) -> Result<(), String> {
    if w == 0 || h == 0 || w > RIG_MAX_PART_DIM || h > RIG_MAX_PART_DIM {
        return Err(format!(
            "part '{part_key}' dimensions {w}x{h} outside 1..={RIG_MAX_PART_DIM}"
        ));
    }
    let pixels = (w as u64) * (h as u64);
    if pixels > RIG_MAX_PART_PIXELS {
        return Err(format!(
            "part '{part_key}' pixel count {pixels} exceeds {RIG_MAX_PART_PIXELS}"
        ));
    }
    let rgba_bytes = pixels
        .checked_mul(4)
        .and_then(|b| usize::try_from(b).ok())
        .ok_or_else(|| format!("part '{part_key}' byte size overflow"))?;
    if rgba_bytes > remaining_budget {
        return Err(format!(
            "part '{part_key}' decoded size {rgba_bytes} exceeds remaining rig budget {remaining_budget} (max {RIG_MAX_DECODED_BYTES})"
        ));
    }
    Ok(())
}

fn decode_png_bytes(label: &str, bytes: &[u8], remaining_budget: usize) -> Result<DecodedPart, String> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{label} png header: {e}"))?;
    let (w, h) = (reader.info().width, reader.info().height);
    validate_part_dims(label, w, h, remaining_budget)?;
    let out_size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("{label} png size overflow"))?;
    if out_size > RIG_MAX_DECODED_BYTES {
        return Err(format!("{label} png output exceeds budget"));
    }
    let mut raw = vec![0u8; out_size];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|e| format!("{label} png decode: {e}"))?;
    let ch = info.color_type.samples();
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        let row = &raw[y * info.line_size..];
        for x in 0..w as usize {
            let p = &row[x * ch..];
            let d = (y * w as usize + x) * 4;
            match ch {
                4 => rgba[d..d + 4].copy_from_slice(&p[..4]),
                3 => {
                    rgba[d] = p[0];
                    rgba[d + 1] = p[1];
                    rgba[d + 2] = p[2];
                    rgba[d + 3] = 255;
                }
                2 => {
                    rgba[d] = p[0];
                    rgba[d + 1] = p[0];
                    rgba[d + 2] = p[0];
                    rgba[d + 3] = p[1];
                }
                _ => {
                    rgba[d] = p[0];
                    rgba[d + 1] = p[0];
                    rgba[d + 2] = p[0];
                    rgba[d + 3] = 255;
                }
            }
        }
    }
    Ok(DecodedPart {
        width: w,
        height: h,
        rgba,
    })
}

fn expand_webp_pixels(raw: Vec<u8>, w: u32, h: u32, has_alpha: bool) -> Vec<u8> {
    if has_alpha {
        raw
    } else {
        let mut expanded = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for rgb in raw.chunks_exact(3) {
            expanded.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        expanded
    }
}

fn copy_webp_into_rgba(dst: &mut [u8], src: &[u8], has_alpha: bool) {
    if has_alpha {
        dst.copy_from_slice(src);
    } else {
        for (rgb, rgba) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
            rgba[0] = rgb[0];
            rgba[1] = rgb[1];
            rgba[2] = rgb[2];
            rgba[3] = 255;
        }
    }
}

fn load_clip_file_header(
    label: &str,
    canon_path: &Path,
    rel_name: &str,
) -> Result<LoadedClipFile, String> {
    let bytes = read_bounded_file(canon_path, RIG_MAX_CLIP_FILE_BYTES, label)?;
    let lower = rel_name.to_ascii_lowercase();
    if lower.ends_with(".webp") {
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(&bytes))
            .map_err(|e| format!("{label} webp header: {e}"))?;
        decoder.set_memory_limit(RIG_MAX_DECODED_BYTES);
        let (w, h) = decoder.dimensions();
        validate_part_dims(label, w, h, RIG_MAX_DECODED_BYTES)?;
        let out_size = decoder
            .output_buffer_size()
            .ok_or_else(|| format!("{label} webp size overflow"))?;
        if out_size > RIG_MAX_DECODED_BYTES {
            return Err(format!("{label} webp output exceeds budget"));
        }
        let is_animated = decoder.is_animated();
        let has_alpha = decoder.has_alpha();
        let num_frames = if is_animated { decoder.num_frames() } else { 1 };
        let loop_duration_ms = decoder.loop_duration();
        if is_animated && !(1..=RIG_MAX_CLIP_FRAMES).contains(&num_frames) {
            return Err(format!(
                "{label} animated frame count {num_frames} outside 1..={RIG_MAX_CLIP_FRAMES}"
            ));
        }
        Ok(LoadedClipFile {
            width: w,
            height: h,
            is_animated,
            has_alpha,
            num_frames,
            loop_duration_ms,
            is_webp: true,
            bytes: Arc::from(bytes),
        })
    } else {
        let mut decoder = png::Decoder::new(Cursor::new(&bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let reader = decoder
            .read_info()
            .map_err(|e| format!("{label} png header: {e}"))?;
        let (w, h) = (reader.info().width, reader.info().height);
        validate_part_dims(label, w, h, RIG_MAX_DECODED_BYTES)?;
        let out_size = reader
            .output_buffer_size()
            .ok_or_else(|| format!("{label} png size overflow"))?;
        if out_size > RIG_MAX_DECODED_BYTES {
            return Err(format!("{label} png output exceeds budget"));
        }
        let has_alpha = matches!(
            reader.info().color_type,
            png::ColorType::Rgba | png::ColorType::GrayscaleAlpha
        ) || reader.info().trns.is_some();
        Ok(LoadedClipFile {
            width: w,
            height: h,
            is_animated: false,
            has_alpha,
            num_frames: 1,
            loop_duration_ms: 0,
            is_webp: false,
            bytes: Arc::from(bytes),
        })
    }
}

fn decode_part_file(
    part_key: &str,
    canon_path: &Path,
    rel_name: &str,
    remaining_budget: usize,
) -> Result<DecodedPart, String> {
    let bytes = read_bounded_file(
        canon_path,
        RIG_MAX_PART_FILE_BYTES,
        &format!("part '{part_key}'"),
    )?;
    let lower = rel_name.to_ascii_lowercase();
    if lower.ends_with(".webp") {
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(&bytes))
            .map_err(|e| format!("part '{part_key}' webp header: {e}"))?;
        decoder.set_memory_limit(RIG_MAX_DECODED_BYTES);
        let (w, h) = decoder.dimensions();
        validate_part_dims(part_key, w, h, remaining_budget)?;
        let out_size = decoder
            .output_buffer_size()
            .ok_or_else(|| format!("part '{part_key}' webp size overflow"))?;
        if out_size > RIG_MAX_DECODED_BYTES {
            return Err(format!("part '{part_key}' webp output exceeds budget"));
        }
        let mut raw = vec![0u8; out_size];
        decoder
            .read_image(&mut raw)
            .map_err(|e| format!("part '{part_key}' webp decode: {e}"))?;
        let rgba = expand_webp_pixels(raw, w, h, decoder.has_alpha());
        Ok(DecodedPart {
            width: w,
            height: h,
            rgba,
        })
    } else {
        decode_png_bytes(&format!("part '{part_key}'"), &bytes, remaining_budget)
    }
}

fn validate_box(label: &str, b: [f32; 4], canvas: [u32; 2]) -> Result<(), String> {
    if !b.iter().all(|v| v.is_finite()) {
        return Err(format!("{label}: non-finite coordinates"));
    }
    let [x0, y0, x1, y1] = b;
    let cw = canvas[0] as f32;
    let ch = canvas[1] as f32;
    if x0 < 0.0 || y0 < 0.0 || x0 >= x1 || y0 >= y1 || x1 > cw || y1 > ch {
        return Err(format!(
            "{label}: {b:?} must satisfy 0 <= x0 < x1 <= {cw}, 0 <= y0 < y1 <= {ch}"
        ));
    }
    Ok(())
}

fn validate_track(clip_name: &str, bone_id: &str, tr: &RigTrackSpec) -> Result<(), String> {
    let values = [
        tr.rot_base,
        tr.rot_amp,
        tr.rot_hz,
        tr.rot_phase,
        tr.rot_amp2,
        tr.rot_hz2,
        tr.rot_phase2,
        tr.dx_base,
        tr.dx_amp,
        tr.dx_hz,
        tr.dx_phase,
        tr.dy_base,
        tr.dy_amp,
        tr.dy_hz,
        tr.dy_phase,
        tr.scale_x_base,
        tr.scale_x_amp,
        tr.scale_y_base,
        tr.scale_y_amp,
        tr.scale_hz,
        tr.scale_phase,
        tr.audio_rot_deg,
        tr.audio_dy,
        tr.audio_scale_y,
        tr.alpha,
    ];
    if !values.iter().all(|v| v.is_finite()) {
        return Err(format!(
            "clip '{clip_name}' track '{bone_id}' has non-finite float"
        ));
    }
    if !(0.0..=1.0).contains(&tr.alpha) {
        return Err(format!(
            "clip '{clip_name}' track '{bone_id}' alpha {} outside 0..=1",
            tr.alpha
        ));
    }
    Ok(())
}

fn validate_manifest(
    m: &RigManifest,
) -> Result<(BTreeMap<String, usize>, Vec<usize>, Vec<usize>), String> {
    if m.version != RIG_VERSION {
        return Err(format!("unsupported rig version {}", m.version));
    }
    if m.id.is_empty()
        || !m
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "invalid rig id {:?}: only lowercase ASCII letters, digits, and '-' allowed",
            m.id
        ));
    }
    if !matches!(
        m.archetype.as_str(),
        "adult" | "child" | "pet" | "extra"
    ) {
        return Err(format!("invalid rig archetype {:?}", m.archetype));
    }
    if let Some(h_cm) = m.height_cm
        && (!h_cm.is_finite() || h_cm <= 0.0 || h_cm > 400.0)
    {
        return Err(format!(
            "invalid height_cm {h_cm} (must be finite in (0, 400])"
        ));
    }
    if let Some(scale) = m.sleep_scale
        && (!scale.is_finite() || scale <= 0.0 || scale > 1.0)
    {
        return Err(format!(
            "invalid sleep_scale {scale} (must be finite in (0, 1])"
        ));
    }
    if !(1..=2048).contains(&m.canvas[0]) || !(1..=2048).contains(&m.canvas[1]) {
        return Err(format!(
            "canvas {:?} outside 1..=2048",
            m.canvas
        ));
    }
    validate_box("content_box", m.content_box, m.canvas)?;

    if m.parts.len() > RIG_MAX_PARTS {
        return Err(format!(
            "too many parts ({}, max {RIG_MAX_PARTS})",
            m.parts.len()
        ));
    }
    if m.bones.len() > RIG_MAX_BONES {
        return Err(format!(
            "too many bones ({}, max {RIG_MAX_BONES})",
            m.bones.len()
        ));
    }
    if m.clips.len() > RIG_MAX_CLIPS {
        return Err(format!(
            "too many clips ({}, max {RIG_MAX_CLIPS})",
            m.clips.len()
        ));
    }

    for (key, part) in &m.parts {
        validate_part_rel_path(key, &part.file)?;
        if !part.rect.iter().all(|v| v.is_finite()) || part.rect[2] <= 0.0 || part.rect[3] <= 0.0 {
            return Err(format!("part '{key}' has invalid rect {:?}", part.rect));
        }
    }

    let mut bone_index = BTreeMap::new();
    for (idx, bone) in m.bones.iter().enumerate() {
        if bone.id.is_empty() {
            return Err("bone id cannot be empty".into());
        }
        if bone_index.insert(bone.id.clone(), idx).is_some() {
            return Err(format!("duplicate bone id {:?}", bone.id));
        }
        if !bone.pivot[0].is_finite() || !bone.pivot[1].is_finite() {
            return Err(format!("bone '{}' has non-finite pivot", bone.id));
        }
        if let Some(part_key) = &bone.part
            && !m.parts.contains_key(part_key)
        {
            return Err(format!(
                "bone '{}' references unknown part {:?}",
                bone.id, part_key
            ));
        }
    }

    // Build parent -> children DAG and verify acyclic topological order.
    let n_bones = m.bones.len();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n_bones];
    let mut indegree = vec![0usize; n_bones];
    for (idx, bone) in m.bones.iter().enumerate() {
        if let Some(parent_id) = &bone.parent {
            let Some(&p_idx) = bone_index.get(parent_id) else {
                return Err(format!(
                    "bone '{}' references unknown parent {:?}",
                    bone.id, parent_id
                ));
            };
            if p_idx == idx {
                return Err(format!("bone '{}' cannot be its own parent", bone.id));
            }
            children[p_idx].push(idx);
            indegree[idx] += 1;
        }
    }
    let mut queue = VecDeque::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(idx);
        }
    }
    let mut topo_order = Vec::with_capacity(n_bones);
    while let Some(u) = queue.pop_front() {
        topo_order.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    if topo_order.len() != n_bones {
        return Err("bone hierarchy contains a parent cycle".into());
    }

    let mut draw_order: Vec<usize> = (0..n_bones).collect();
    draw_order.sort_by_key(|&idx| (m.bones[idx].z, idx));

    let bone_ids: BTreeSet<&str> = bone_index.keys().map(String::as_str).collect();
    for (clip_name, clip) in &m.clips {
        if clip.fps_cap > 60 {
            return Err(format!(
                "clip '{clip_name}' fps_cap {} exceeds 60",
                clip.fps_cap
            ));
        }
        if !clip.duration.is_finite() || clip.duration <= 0.0 {
            return Err(format!(
                "clip '{clip_name}' duration {} must be finite and > 0",
                clip.duration
            ));
        }
        if !clip.pause_sec.is_finite() || clip.pause_sec < 0.0 {
            return Err(format!(
                "clip '{clip_name}' pause_sec {} must be finite and >= 0",
                clip.pause_sec
            ));
        }
        if let Some(rel) = &clip.file {
            validate_part_rel_path(&format!("clip:{clip_name}"), rel)?;
        }
        if let Some(cbox) = clip.content_box {
            validate_box(&format!("clip '{clip_name}' content_box"), cbox, m.canvas)?;
        }
        for (slot_name, part_opt) in &clip.slots {
            if let Some(part_key) = part_opt
                && !m.parts.contains_key(part_key)
            {
                return Err(format!(
                    "clip '{clip_name}' slot '{slot_name}' references unknown part {:?}",
                    part_key
                ));
            }
        }
        for (bone_id, track) in &clip.tracks {
            if !bone_ids.contains(bone_id.as_str()) {
                return Err(format!(
                    "clip '{clip_name}' track references unknown bone {:?}",
                    bone_id
                ));
            }
            validate_track(clip_name, bone_id, track)?;
        }
        if let Some(blink) = &clip.blink {
            if !bone_ids.contains(blink.bone.as_str()) {
                return Err(format!(
                    "clip '{clip_name}' blink references unknown bone {:?}",
                    blink.bone
                ));
            }
            if !m.parts.contains_key(&blink.part) {
                return Err(format!(
                    "clip '{clip_name}' blink references unknown part {:?}",
                    blink.part
                ));
            }
            if !blink.interval_sec.is_finite()
                || blink.interval_sec <= 0.0
                || !blink.duration_sec.is_finite()
                || blink.duration_sec <= 0.0
                || blink.duration_sec >= blink.interval_sec
            {
                return Err(format!("clip '{clip_name}' has invalid blink timings"));
            }
        }
        if clip.fx.len() > RIG_MAX_FX_PER_CLIP {
            return Err(format!(
                "clip '{clip_name}' has {} fx (max {RIG_MAX_FX_PER_CLIP})",
                clip.fx.len()
            ));
        }
        for (i, fx) in clip.fx.iter().enumerate() {
            if !fx.origin[0].is_finite()
                || !fx.origin[1].is_finite()
                || !fx.drift[0].is_finite()
                || !fx.drift[1].is_finite()
                || !fx.period.is_finite()
                || fx.period <= 0.0
                || !fx.phase.is_finite()
                || !fx.scale.is_finite()
                || fx.scale <= 0.0
            {
                return Err(format!("clip '{clip_name}' fx[{i}] has invalid numbers"));
            }
            if let Some(color_str) = &fx.color
                && Rgb::parse(color_str).is_none()
            {
                return Err(format!(
                    "clip '{clip_name}' fx[{i}] invalid color {:?}",
                    color_str
                ));
            }
        }
    }

    Ok((bone_index, topo_order, draw_order))
}

#[derive(Clone, Copy, Debug)]
struct Affine2D {
    a: f32,
    c: f32,
    tx: f32,
    b: f32,
    d: f32,
    ty: f32,
}

impl Affine2D {
    const IDENTITY: Self = Self {
        a: 1.0,
        c: 0.0,
        tx: 0.0,
        b: 0.0,
        d: 1.0,
        ty: 0.0,
    };

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.c * rhs.b,
            c: self.a * rhs.c + self.c * rhs.d,
            tx: self.a * rhs.tx + self.c * rhs.ty + self.tx,
            b: self.b * rhs.a + self.d * rhs.b,
            d: self.b * rhs.c + self.d * rhs.d,
            ty: self.b * rhs.tx + self.d * rhs.ty + self.ty,
        }
    }

    #[inline]
    fn transform_point(self, x: f32, y: f32) -> (f32, f32) {
        (self.a * x + self.c * y + self.tx, self.b * x + self.d * y + self.ty)
    }

    #[inline]
    fn invert(self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < 1e-8 {
            return None;
        }
        let inv = 1.0 / det;
        let ia = self.d * inv;
        let ic = -self.c * inv;
        let ib = -self.b * inv;
        let id = self.a * inv;
        Some(Self {
            a: ia,
            c: ic,
            tx: -(ia * self.tx + ic * self.ty),
            b: ib,
            d: id,
            ty: -(ib * self.tx + id * self.ty),
        })
    }

    #[inline]
    fn bone_local(pivot: [f32; 2], eval: BoneEval) -> Self {
        let (px, py) = (pivot[0], pivot[1]);
        let rad = eval.rot_deg.to_radians();
        let (sin, cos) = rad.sin_cos();
        let a = cos * eval.sx;
        let c = -sin * eval.sy;
        let b = sin * eval.sx;
        let d = cos * eval.sy;
        Self {
            a,
            c,
            tx: px + eval.dx - (a * px + c * py),
            b,
            d,
            ty: py + eval.dy - (b * px + d * py),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BoneEval {
    rot_deg: f32,
    dx: f32,
    dy: f32,
    sx: f32,
    sy: f32,
    alpha: f32,
}

impl Default for BoneEval {
    fn default() -> Self {
        Self {
            rot_deg: 0.0,
            dx: 0.0,
            dy: 0.0,
            sx: 1.0,
            sy: 1.0,
            alpha: 1.0,
        }
    }
}

impl BoneEval {
    #[inline]
    fn lerp(a: Self, b: Self, t: f32) -> Self {
        let u = 1.0 - t;
        Self {
            rot_deg: a.rot_deg * u + b.rot_deg * t,
            dx: a.dx * u + b.dx * t,
            dy: a.dy * u + b.dy * t,
            sx: a.sx * u + b.sx * t,
            sy: a.sy * u + b.sy * t,
            alpha: a.alpha * u + b.alpha * t,
        }
    }
}

#[derive(Clone, Debug)]
struct PrevClipState {
    name: String,
    started_at: f32,
}

#[derive(Clone)]
struct ArcSlice(Arc<[u8]>);

impl AsRef<[u8]> for ArcSlice {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

struct ActiveClipStream {
    clip_name: String,
    rel_path: String,
    width: u32,
    height: u32,
    is_animated: bool,
    has_alpha: bool,
    num_frames: u32,
    anim_total_ms: u64,
    frame_idx: u32,
    frame_start_ms: u64,
    frame_dur_ms: u64,
    frame_rgba: Vec<u8>,
    decode_scratch: Vec<u8>,
    decoder: Option<image_webp::WebPDecoder<Cursor<ArcSlice>>>,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn decode_static_clip_file(label: &str, cf: &LoadedClipFile) -> Result<Vec<u8>, String> {
    if cf.is_webp {
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(ArcSlice(cf.bytes.clone())))
            .map_err(|e| format!("{label} webp open: {e}"))?;
        decoder.set_memory_limit(RIG_MAX_DECODED_BYTES);
        let out_size = decoder
            .output_buffer_size()
            .ok_or_else(|| format!("{label} webp size overflow"))?;
        if out_size > RIG_MAX_DECODED_BYTES {
            return Err(format!("{label} webp output exceeds budget"));
        }
        let mut raw = vec![0u8; out_size];
        if cf.is_animated {
            decoder
                .read_frame(&mut raw)
                .map_err(|e| format!("{label} webp frame 0: {e}"))?;
        } else {
            decoder
                .read_image(&mut raw)
                .map_err(|e| format!("{label} webp decode: {e}"))?;
        }
        Ok(expand_webp_pixels(raw, cf.width, cf.height, cf.has_alpha))
    } else {
        Ok(decode_png_bytes(label, &cf.bytes, RIG_MAX_DECODED_BYTES)?.rgba)
    }
}

fn open_webp_stream_at_frame_0(
    label: &str,
    bytes: Arc<[u8]>,
    has_alpha: bool,
    decode_scratch: &mut Vec<u8>,
    frame_rgba: &mut [u8],
) -> Result<(image_webp::WebPDecoder<Cursor<ArcSlice>>, u64), String> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(ArcSlice(bytes)))
        .map_err(|e| format!("{label} webp stream: {e}"))?;
    decoder.set_memory_limit(RIG_MAX_DECODED_BYTES);
    let out_size = decoder
        .output_buffer_size()
        .ok_or_else(|| format!("{label} webp size overflow"))?;
    if out_size > RIG_MAX_DECODED_BYTES {
        return Err(format!("{label} webp output exceeds budget"));
    }
    if decode_scratch.len() != out_size {
        decode_scratch.resize(out_size, 0);
    }
    let dur = decoder
        .read_frame(decode_scratch)
        .map_err(|e| format!("{label} webp frame 0: {e}"))?;
    copy_webp_into_rgba(frame_rgba, decode_scratch, has_alpha);
    Ok((decoder, u64::from(dur).max(16)))
}

pub struct RigPlayer {
    rig: LoadedRig,
    current_clip: String,
    started_at: f32,
    prev_clip: Option<PrevClipState>,
    crossfade_start: f32,
    active_stream: Option<ActiveClipStream>,
    world_scratch: Vec<Affine2D>,
    eval_scratch: Vec<BoneEval>,
    prev_eval_scratch: Vec<BoneEval>,
}

impl RigPlayer {
    pub fn new(rig: LoadedRig) -> Self {
        let initial_clip = rig
            .clip_or_fallback("idle")
            .map(|(name, _)| name.to_string())
            .unwrap_or_else(|| "idle".to_string());
        let n = rig.manifest.bones.len();
        Self {
            rig,
            current_clip: initial_clip,
            started_at: 0.0,
            prev_clip: None,
            crossfade_start: 0.0,
            active_stream: None,
            world_scratch: vec![Affine2D::IDENTITY; n],
            eval_scratch: vec![BoneEval::default(); n],
            prev_eval_scratch: vec![BoneEval::default(); n],
        }
    }

    pub fn rig(&self) -> &LoadedRig {
        &self.rig
    }

    pub fn current_clip(&self) -> &str {
        &self.current_clip
    }

    pub fn is_active_clip_still(&self) -> bool {
        let Some((_, clip)) = self.rig.clip_or_fallback(&self.current_clip) else {
            return true;
        };
        if clip.fps_cap == 0 {
            return true;
        }
        if let Some(rel) = &clip.file
            && let Some(cf) = self.rig.clip_files.get(rel)
        {
            return !cf.is_animated && clip.fx.is_empty();
        }
        false
    }

    pub fn is_current_clip_still(&self) -> bool {
        self.is_active_clip_still()
    }

    pub fn peek_stream_frame_key(&mut self, now_secs: f32) -> Option<(u64, u32)> {
        let (resolved_name, curr_clip) = self.rig.clip_or_fallback(&self.current_clip)?;
        let rel = curr_clip.file.as_deref()?;
        if curr_clip.fps_cap > 0 && !curr_clip.fx.is_empty() {
            return None;
        }
        let resolved_name = resolved_name.to_string();
        let rel = rel.to_string();
        let fps_cap = curr_clip.fps_cap;
        let looping = curr_clip.looping;
        let pause_sec = curr_clip.pause_sec;
        self.ensure_stream_at(&resolved_name, &rel, fps_cap, looping, pause_sec, now_secs)
            .ok()?;
        let frame_idx = self.active_stream.as_ref().map_or(0, |s| s.frame_idx);
        Some((fnv1a_64(resolved_name.as_bytes()), frame_idx))
    }

    pub fn set_clip(&mut self, clip_name: &str, now_secs: f32) {
        let Some((resolved_name, target_clip)) = self.rig.clip_or_fallback(clip_name) else {
            return;
        };
        if resolved_name == self.current_clip {
            return;
        }
        let (current_still, current_has_file) = self
            .rig
            .clip_or_fallback(&self.current_clip)
            .map_or((false, false), |(_, c)| (c.fps_cap == 0, c.file.is_some()));
        let target_has_file = target_clip.file.is_some();
        if current_still || target_clip.fps_cap == 0 || current_has_file || target_has_file {
            self.prev_clip = None;
        } else {
            self.prev_clip = Some(PrevClipState {
                name: self.current_clip.clone(),
                started_at: self.started_at,
            });
            self.crossfade_start = now_secs;
        }
        self.active_stream = None;
        self.current_clip = resolved_name.to_string();
        self.started_at = now_secs;
    }

    fn ensure_stream_at(
        &mut self,
        clip_name: &str,
        rel_path: &str,
        fps_cap: u32,
        looping: bool,
        pause_sec: f32,
        now_secs: f32,
    ) -> Result<(), String> {
        let cf = self
            .rig
            .clip_files
            .get(rel_path)
            .ok_or_else(|| format!("missing clip file {rel_path:?} for clip '{clip_name}'"))?;
        let label = format!("clip:{clip_name}");

        let needs_init = self.active_stream.as_ref().is_none_or(|s| {
            s.clip_name != clip_name
                || s.rel_path != rel_path
                || (cf.is_animated && fps_cap > 0 && s.decoder.is_none())
        });
        if needs_init {
            if !cf.is_animated || fps_cap == 0 {
                let frame_rgba = decode_static_clip_file(&label, cf)?;
                self.active_stream = Some(ActiveClipStream {
                    clip_name: clip_name.to_string(),
                    rel_path: rel_path.to_string(),
                    width: cf.width,
                    height: cf.height,
                    is_animated: cf.is_animated,
                    has_alpha: cf.has_alpha,
                    num_frames: cf.num_frames,
                    anim_total_ms: cf.loop_duration_ms.max(16),
                    frame_idx: 0,
                    frame_start_ms: 0,
                    frame_dur_ms: 0,
                    frame_rgba,
                    decode_scratch: Vec::new(),
                    decoder: None,
                });
                return Ok(());
            }

            let mut frame_rgba = vec![0u8; (cf.width as usize) * (cf.height as usize) * 4];
            let mut decode_scratch = Vec::new();
            let (decoder, frame_dur_ms) = open_webp_stream_at_frame_0(
                &label,
                cf.bytes.clone(),
                cf.has_alpha,
                &mut decode_scratch,
                &mut frame_rgba,
            )?;
            let min_total = u64::from(cf.num_frames.max(1)).saturating_mul(16);
            let anim_total_ms = cf.loop_duration_ms.max(min_total).max(frame_dur_ms);
            self.active_stream = Some(ActiveClipStream {
                clip_name: clip_name.to_string(),
                rel_path: rel_path.to_string(),
                width: cf.width,
                height: cf.height,
                is_animated: true,
                has_alpha: cf.has_alpha,
                num_frames: cf.num_frames,
                anim_total_ms,
                frame_idx: 0,
                frame_start_ms: 0,
                frame_dur_ms,
                frame_rgba,
                decode_scratch,
                decoder: Some(decoder),
            });
        }

        let stream = self.active_stream.as_mut().expect("initialized above");
        if !stream.is_animated || fps_cap == 0 {
            return Ok(());
        }

        let elapsed_ms = ((now_secs - self.started_at).max(0.0) * 1000.0) as u64;
        let anim_total_ms = stream.anim_total_ms.max(16);
        let pause_ms = (pause_sec.max(0.0) * 1000.0) as u64;
        let period_ms = anim_total_ms.saturating_add(pause_ms).max(1);
        let pos_ms = if looping {
            elapsed_ms % period_ms
        } else {
            elapsed_ms.min(anim_total_ms.saturating_sub(1))
        };

        if pos_ms >= anim_total_ms {
            if stream.frame_idx != 0 {
                let (decoder, frame_dur_ms) = open_webp_stream_at_frame_0(
                    &label,
                    cf.bytes.clone(),
                    stream.has_alpha,
                    &mut stream.decode_scratch,
                    &mut stream.frame_rgba,
                )?;
                stream.decoder = Some(decoder);
                stream.frame_idx = 0;
                stream.frame_start_ms = 0;
                stream.frame_dur_ms = frame_dur_ms;
            }
            return Ok(());
        }

        if pos_ms < stream.frame_start_ms || stream.decoder.is_none() {
            let (decoder, frame_dur_ms) = open_webp_stream_at_frame_0(
                &label,
                cf.bytes.clone(),
                stream.has_alpha,
                &mut stream.decode_scratch,
                &mut stream.frame_rgba,
            )?;
            stream.decoder = Some(decoder);
            stream.frame_idx = 0;
            stream.frame_start_ms = 0;
            stream.frame_dur_ms = frame_dur_ms;
        }

        let max_steps = stream.num_frames.saturating_add(2);
        for _ in 0..max_steps {
            let next_start = stream.frame_start_ms.saturating_add(stream.frame_dur_ms);
            if pos_ms < next_start || stream.frame_idx + 1 >= stream.num_frames {
                break;
            }
            let Some(decoder) = stream.decoder.as_mut() else {
                break;
            };
            match decoder.read_frame(&mut stream.decode_scratch) {
                Ok(dur) => {
                    stream.frame_start_ms = next_start;
                    stream.frame_dur_ms = u64::from(dur).max(16);
                    stream.frame_idx += 1;
                    copy_webp_into_rgba(
                        &mut stream.frame_rgba,
                        &stream.decode_scratch,
                        stream.has_alpha,
                    );
                }
                Err(image_webp::DecodingError::NoMoreFrames) => {
                    stream.anim_total_ms = stream.frame_start_ms.saturating_add(stream.frame_dur_ms);
                    break;
                }
                Err(e) => {
                    return Err(format!(
                        "{label} webp frame {}: {e}",
                        stream.frame_idx + 1
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn render_rgba(
        &mut self,
        now_secs: f32,
        width: u32,
        height: u32,
        bg: Option<Rgb>,
        audio_rms: f32,
    ) -> Result<Vec<u8>, String> {
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(format!("invalid render dimensions {width}x{height}"));
        }
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| "render buffer overflow".to_string())?;
        let mut out = vec![0u8; len];
        self.render_into(now_secs, width, height, bg, audio_rms, &mut out)?;
        Ok(out)
    }

    pub fn render_into(
        &mut self,
        now_secs: f32,
        width: u32,
        height: u32,
        bg: Option<Rgb>,
        audio_rms: f32,
        out: &mut [u8],
    ) -> Result<(), String> {
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(format!("invalid render dimensions {width}x{height}"));
        }
        let expected = (width as usize) * (height as usize) * 4;
        if out.len() != expected {
            return Err(format!(
                "output buffer len {} != expected {expected}",
                out.len()
            ));
        }

        if let Some(c) = bg {
            for px in out.chunks_exact_mut(4) {
                px[0] = c.0;
                px[1] = c.1;
                px[2] = c.2;
                px[3] = 255;
            }
        } else {
            out.fill(0);
        }

        let Some((resolved_name, curr_clip)) = self.rig.clip_or_fallback(&self.current_clip) else {
            return Ok(());
        };
        let resolved_name = resolved_name.to_string();
        let curr_clip = curr_clip.clone();
        let curr_t = clip_time(&curr_clip, now_secs, self.started_at);
        let opaque_bg = bg.is_some();

        if let Some(rel) = &curr_clip.file {
            self.ensure_stream_at(
                &resolved_name,
                rel,
                curr_clip.fps_cap,
                curr_clip.looping,
                curr_clip.pause_sec,
                now_secs,
            )?;
            let stream = self.active_stream.as_ref().expect("stream initialized");
            let sw = stream.width as f32;
            let sh = stream.height as f32;
            blit_rgba_fit_bottom(
                out,
                width,
                height,
                opaque_bg,
                &stream.frame_rgba,
                stream.width,
                stream.height,
            );
            if curr_clip.fps_cap > 0 && !curr_clip.fx.is_empty() {
                let [bx0, by0, bx1, by1] = curr_clip.content_box.unwrap_or([0.0, 0.0, sw, sh]);
                let bw = (bx1 - bx0).max(1.0);
                let bh = (by1 - by0).max(1.0);
                let view_scale = (width as f32 / bw).min(height as f32 / bh);
                let ox = (width as f32 - bw * view_scale) * 0.5;
                let oy = height as f32 - bh * view_scale;
                let m_view = Affine2D {
                    a: view_scale,
                    c: 0.0,
                    tx: ox - bx0 * view_scale,
                    b: 0.0,
                    d: view_scale,
                    ty: oy - by0 * view_scale,
                };
                render_fx_list(
                    out,
                    width,
                    height,
                    opaque_bg,
                    m_view,
                    view_scale,
                    &curr_clip.fx,
                    curr_t,
                    1.0,
                );
            }
            return Ok(());
        }

        let curr_rms = if curr_clip.fps_cap == 0 {
            0.0
        } else {
            audio_rms.clamp(0.0, 1.0)
        };
        eval_clip_tracks(
            &self.rig.manifest.bones,
            &curr_clip,
            curr_t,
            curr_rms,
            &mut self.eval_scratch,
        );

        let mut content_box = curr_clip.content_box.unwrap_or(self.rig.manifest.content_box);
        let mut blend_t = 1.0f32;
        let mut prev_clip_opt = None;
        let mut prev_t = 0.0f32;

        if let Some(prev) = &self.prev_clip {
            let elapsed_cf = now_secs - self.crossfade_start;
            if elapsed_cf >= RIG_CROSSFADE_SECS {
                self.prev_clip = None;
            } else if elapsed_cf >= 0.0 {
                let raw = (elapsed_cf / RIG_CROSSFADE_SECS).clamp(0.0, 1.0);
                blend_t = raw * raw * (3.0 - 2.0 * raw);
                if let Some((_, prev_spec)) = self.rig.clip_or_fallback(&prev.name) {
                    let prev_spec = prev_spec.clone();
                    prev_t = clip_time(&prev_spec, now_secs, prev.started_at);
                    let prev_rms = if prev_spec.fps_cap == 0 {
                        0.0
                    } else {
                        audio_rms.clamp(0.0, 1.0)
                    };
                    eval_clip_tracks(
                        &self.rig.manifest.bones,
                        &prev_spec,
                        prev_t,
                        prev_rms,
                        &mut self.prev_eval_scratch,
                    );
                    for i in 0..self.eval_scratch.len() {
                        self.eval_scratch[i] =
                            BoneEval::lerp(self.prev_eval_scratch[i], self.eval_scratch[i], blend_t);
                    }
                    let pbox = prev_spec.content_box.unwrap_or(self.rig.manifest.content_box);
                    for k in 0..4 {
                        content_box[k] = pbox[k] * (1.0 - blend_t) + content_box[k] * blend_t;
                    }
                    prev_clip_opt = Some(prev_spec);
                }
            }
        }

        // Compute world matrices in topological order.
        for &idx in &self.rig.topo_order {
            let bone = &self.rig.manifest.bones[idx];
            let local = Affine2D::bone_local(bone.pivot, self.eval_scratch[idx]);
            let world = match &bone.parent {
                Some(parent_id) => {
                    let p_idx = self.rig.bone_index[parent_id];
                    self.world_scratch[p_idx].mul(local)
                }
                None => local,
            };
            self.world_scratch[idx] = world;
        }

        // Viewport mapping preserving aspect ratio, bottom-centered.
        let [bx0, by0, bx1, by1] = content_box;
        let bw = (bx1 - bx0).max(1.0);
        let bh = (by1 - by0).max(1.0);
        let view_scale = (width as f32 / bw).min(height as f32 / bh);
        let ox = (width as f32 - bw * view_scale) * 0.5;
        let oy = height as f32 - bh * view_scale;
        let m_view = Affine2D {
            a: view_scale,
            c: 0.0,
            tx: ox - bx0 * view_scale,
            b: 0.0,
            d: view_scale,
            ty: oy - by0 * view_scale,
        };

        let opaque_bg = bg.is_some();
        for &idx in &self.rig.draw_order {
            let bone = &self.rig.manifest.bones[idx];
            let eval_alpha = self.eval_scratch[idx].alpha;
            if eval_alpha <= 0.001 {
                continue;
            }
            let curr_part = resolve_bone_part(bone, &curr_clip, curr_t);
            let prev_part = prev_clip_opt
                .as_ref()
                .and_then(|pc| resolve_bone_part(bone, pc, prev_t));

            let m_total = m_view.mul(self.world_scratch[idx]);

            if let Some(prev_key) = prev_part
                && Some(prev_key) != curr_part
                && blend_t < 0.999
                && let (Some(part_spec), Some(part_img)) = (
                    self.rig.manifest.parts.get(prev_key),
                    self.rig.parts.get(prev_key),
                )
            {
                draw_part(
                    out,
                    width,
                    height,
                    opaque_bg,
                    m_total,
                    part_spec.rect,
                    part_img,
                    eval_alpha * (1.0 - blend_t),
                );
            }

            if let Some(curr_key) = curr_part
                && let (Some(part_spec), Some(part_img)) = (
                    self.rig.manifest.parts.get(curr_key),
                    self.rig.parts.get(curr_key),
                )
            {
                let a = if prev_part.is_some() && prev_part != Some(curr_key) && prev_clip_opt.is_some() {
                    eval_alpha * blend_t
                } else {
                    eval_alpha
                };
                draw_part(
                    out,
                    width,
                    height,
                    opaque_bg,
                    m_total,
                    part_spec.rect,
                    part_img,
                    a,
                );
            }
        }

        // Render procedural FX (never on fps_cap == 0 clips).
        if curr_clip.fps_cap > 0 && !curr_clip.fx.is_empty() {
            let fx_alpha = if prev_clip_opt.is_some() {
                blend_t
            } else {
                1.0
            };
            render_fx_list(
                out,
                width,
                height,
                opaque_bg,
                m_view,
                view_scale,
                &curr_clip.fx,
                curr_t,
                fx_alpha,
            );
        }
        Ok(())
    }
}

fn clip_time(clip: &RigClipSpec, now_secs: f32, started_at: f32) -> f32 {
    if clip.fps_cap == 0 {
        return 0.0;
    }
    let elapsed = (now_secs - started_at).max(0.0);
    if clip.looping {
        elapsed
    } else {
        elapsed.min(clip.duration)
    }
}

fn eval_clip_tracks(
    bones: &[RigBoneSpec],
    clip: &RigClipSpec,
    t: f32,
    rms: f32,
    out: &mut [BoneEval],
) {
    for (idx, bone) in bones.iter().enumerate() {
        let Some(tr) = clip.tracks.get(&bone.id) else {
            out[idx] = BoneEval::default();
            continue;
        };
        let w1 = TAU * tr.rot_hz * t + tr.rot_phase;
        let w2 = TAU * tr.rot_hz2 * t + tr.rot_phase2;
        let rot_deg =
            tr.rot_base + tr.rot_amp * w1.sin() + tr.rot_amp2 * w2.sin() + tr.audio_rot_deg * rms;

        let wx = TAU * tr.dx_hz * t + tr.dx_phase;
        let dx = tr.dx_base + tr.dx_amp * wx.sin();

        let wy = TAU * tr.dy_hz * t + tr.dy_phase;
        let dy = tr.dy_base + tr.dy_amp * wy.sin() + tr.audio_dy * rms;

        let ws = TAU * tr.scale_hz * t + tr.scale_phase;
        let s_sin = ws.sin();
        let sx = (tr.scale_x_base + tr.scale_x_amp * s_sin).max(0.01);
        let sy = (tr.scale_y_base + tr.scale_y_amp * s_sin + tr.audio_scale_y * rms).max(0.01);

        out[idx] = BoneEval {
            rot_deg,
            dx,
            dy,
            sx,
            sy,
            alpha: tr.alpha.clamp(0.0, 1.0),
        };
    }
}

fn resolve_bone_part<'a>(
    bone: &'a RigBoneSpec,
    clip: &'a RigClipSpec,
    t: f32,
) -> Option<&'a str> {
    if clip.fps_cap > 0
        && let Some(blink) = &clip.blink
        && blink.bone == bone.id
        && (t % blink.interval_sec) >= (blink.interval_sec - blink.duration_sec)
    {
        return Some(blink.part.as_str());
    }
    if let Some(slot_name) = &bone.slot
        && let Some(override_part) = clip.slots.get(slot_name)
    {
        return override_part.as_deref();
    }
    bone.part.as_deref()
}

#[inline]
fn composite_premul_pixel(
    out: &mut [u8],
    d: usize,
    opaque_bg: bool,
    pr: f32,
    pg: f32,
    pb: f32,
    pa: f32,
) {
    if pa <= 0.002 {
        return;
    }
    let inv_a = 1.0 - pa;
    if opaque_bg {
        out[d] = (pr + out[d] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[d + 1] = (pg + out[d + 1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[d + 2] = (pb + out[d + 2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[d + 3] = 255;
    } else {
        let da = out[d + 3] as f32 / 255.0;
        let out_a = pa + da * inv_a;
        if out_a > 0.002 {
            let inv_out = 1.0 / out_a;
            let da_inv = da * inv_a;
            out[d] = ((pr + out[d] as f32 * da_inv) * inv_out).clamp(0.0, 255.0) as u8;
            out[d + 1] = ((pg + out[d + 1] as f32 * da_inv) * inv_out).clamp(0.0, 255.0) as u8;
            out[d + 2] = ((pb + out[d + 2] as f32 * da_inv) * inv_out).clamp(0.0, 255.0) as u8;
            out[d + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
        }
    }
}

#[inline]
fn blend_rgba_pixel(out: &mut [u8], d: usize, opaque_bg: bool, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 {
        return;
    }
    if a == 255 {
        out[d] = r;
        out[d + 1] = g;
        out[d + 2] = b;
        out[d + 3] = 255;
        return;
    }
    let sa = a as f32 / 255.0;
    composite_premul_pixel(
        out,
        d,
        opaque_bg,
        r as f32 * sa,
        g as f32 * sa,
        b as f32 * sa,
        sa,
    );
}

fn blit_rgba_fit_bottom(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    src: &[u8],
    src_w: u32,
    src_h: u32,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let sw = src_w as f32;
    let sh = src_h as f32;
    let scale = (dst_w as f32 / sw).min(dst_h as f32 / sh);
    let dw = ((sw * scale).round() as u32).clamp(1, dst_w);
    let dh = ((sh * scale).round() as u32).clamp(1, dst_h);
    let ox = (dst_w - dw) / 2;
    let oy = dst_h - dh;
    let dst_stride = dst_w as usize * 4;
    let src_stride = src_w as usize * 4;

    if dw == src_w && dh == src_h {
        for sy in 0..src_h as usize {
            let src_row = sy * src_stride;
            let dst_row = (oy as usize + sy) * dst_stride + ox as usize * 4;
            for sx in 0..src_w as usize {
                let s = src_row + sx * 4;
                blend_rgba_pixel(
                    out,
                    dst_row + sx * 4,
                    opaque_bg,
                    src[s],
                    src[s + 1],
                    src[s + 2],
                    src[s + 3],
                );
            }
        }
        return;
    }

    let sw_i = src_w as i32;
    let sh_i = src_h as i32;
    let inv_255 = 1.0 / 255.0;
    let step_x = sw / dw as f32;
    let step_y = sh / dh as f32;

    let mut x_samples = Vec::with_capacity(dw as usize);
    for dx in 0..dw {
        let sx = (dx as f32 + 0.5) * step_x - 0.5;
        let x0 = sx.floor() as i32;
        let fx = sx - x0 as f32;
        x_samples.push((x0.clamp(0, sw_i - 1) as usize, (x0 + 1).clamp(0, sw_i - 1) as usize, fx));
    }

    for dy in 0..dh {
        let sy = (dy as f32 + 0.5) * step_y - 0.5;
        let y0 = sy.floor() as i32;
        let fy = sy - y0 as f32;
        let y0c = y0.clamp(0, sh_i - 1) as usize;
        let y1c = (y0 + 1).clamp(0, sh_i - 1) as usize;
        let row0 = y0c * src_stride;
        let row1 = y1c * src_stride;
        let dst_row = (oy as usize + dy as usize) * dst_stride + ox as usize * 4;
        let wy0 = 1.0 - fy;
        let wy1 = fy;

        for (dx, &(x0c, x1c, fx)) in x_samples.iter().enumerate() {
            let wx0 = 1.0 - fx;
            let wx1 = fx;
            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let s00 = row0 + x0c * 4;
            let s10 = row0 + x1c * 4;
            let s01 = row1 + x0c * 4;
            let s11 = row1 + x1c * 4;

            let a00 = src[s00 + 3] as f32 * inv_255 * w00;
            let a10 = src[s10 + 3] as f32 * inv_255 * w10;
            let a01 = src[s01 + 3] as f32 * inv_255 * w01;
            let a11 = src[s11 + 3] as f32 * inv_255 * w11;
            let pa = a00 + a10 + a01 + a11;
            if pa <= 0.002 {
                continue;
            }
            let pr = src[s00] as f32 * a00
                + src[s10] as f32 * a10
                + src[s01] as f32 * a01
                + src[s11] as f32 * a11;
            let pg = src[s00 + 1] as f32 * a00
                + src[s10 + 1] as f32 * a10
                + src[s01 + 1] as f32 * a01
                + src[s11 + 1] as f32 * a11;
            let pb = src[s00 + 2] as f32 * a00
                + src[s10 + 2] as f32 * a10
                + src[s01 + 2] as f32 * a01
                + src[s11 + 2] as f32 * a11;

            composite_premul_pixel(out, dst_row + dx * 4, opaque_bg, pr, pg, pb, pa);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_part(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    m_total: Affine2D,
    rect: [f32; 4],
    part: &DecodedPart,
    bone_alpha: f32,
) {
    if bone_alpha <= 0.001 || part.width == 0 || part.height == 0 {
        return;
    }
    let pw = part.width as f32;
    let ph = part.height as f32;
    let m_part = Affine2D {
        a: rect[2] / pw,
        c: 0.0,
        tx: rect[0],
        b: 0.0,
        d: rect[3] / ph,
        ty: rect[1],
    };
    let fwd = m_total.mul(m_part);
    let Some(inv) = fwd.invert() else {
        return;
    };

    let c0 = fwd.transform_point(0.0, 0.0);
    let c1 = fwd.transform_point(pw, 0.0);
    let c2 = fwd.transform_point(0.0, ph);
    let c3 = fwd.transform_point(pw, ph);

    let min_x = c0.0.min(c1.0).min(c2.0).min(c3.0).floor().max(0.0) as i32;
    let max_x = c0
        .0
        .max(c1.0)
        .max(c2.0)
        .max(c3.0)
        .ceil()
        .min((dst_w as i32 - 1) as f32) as i32;
    let min_y = c0.1.min(c1.1).min(c2.1).min(c3.1).floor().max(0.0) as i32;
    let max_y = c0
        .1
        .max(c1.1)
        .max(c2.1)
        .max(c3.1)
        .ceil()
        .min((dst_h as i32 - 1) as f32) as i32;

    if min_x > max_x || min_y > max_y {
        return;
    }

    let sw = part.width as i32;
    let sh = part.height as i32;
    let src = &part.rgba;
    let dst_stride = dst_w as usize * 4;
    let src_stride = part.width as usize * 4;
    let inv_255 = 1.0 / 255.0;

    for vy in min_y..=max_y {
        let cy = vy as f32 + 0.5;
        let cx0 = min_x as f32 + 0.5;
        let mut sx = inv.a * cx0 + inv.c * cy + inv.tx - 0.5;
        let mut sy = inv.b * cx0 + inv.d * cy + inv.ty - 0.5;
        let row_off = vy as usize * dst_stride;

        for vx in min_x..=max_x {
            if sx > -1.0 && sx < pw && sy > -1.0 && sy < ph {
                let x0 = sx.floor() as i32;
                let y0 = sy.floor() as i32;
                let fx = sx - x0 as f32;
                let fy = sy - y0 as f32;
                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let mut pr = 0.0f32;
                let mut pg = 0.0f32;
                let mut pb = 0.0f32;
                let mut pa = 0.0f32;

                let sample = |tx: i32, ty: i32, w: f32, pr: &mut f32, pg: &mut f32, pb: &mut f32, pa: &mut f32| {
                    if tx >= 0 && tx < sw && ty >= 0 && ty < sh {
                        let off = ty as usize * src_stride + tx as usize * 4;
                        let a = src[off + 3] as f32 * inv_255 * w;
                        if a > 0.0 {
                            *pr += src[off] as f32 * a;
                            *pg += src[off + 1] as f32 * a;
                            *pb += src[off + 2] as f32 * a;
                            *pa += a;
                        }
                    }
                };
                sample(x0, y0, w00, &mut pr, &mut pg, &mut pb, &mut pa);
                sample(x0 + 1, y0, w10, &mut pr, &mut pg, &mut pb, &mut pa);
                sample(x0, y0 + 1, w01, &mut pr, &mut pg, &mut pb, &mut pa);
                sample(x0 + 1, y0 + 1, w11, &mut pr, &mut pg, &mut pb, &mut pa);

                pa *= bone_alpha;
                if pa > 0.002 {
                    composite_premul_pixel(
                        out,
                        row_off + vx as usize * 4,
                        opaque_bg,
                        pr * bone_alpha,
                        pg * bone_alpha,
                        pb * bone_alpha,
                        pa,
                    );
                }
            }
            sx += inv.a;
            sy += inv.b;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_fx_list(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    m_view: Affine2D,
    view_scale: f32,
    fx_list: &[RigFxSpec],
    t: f32,
    master_alpha: f32,
) {
    for fx in fx_list {
        let u = (t / fx.period + fx.phase).rem_euclid(1.0);
        let env = (PI * u).sin() * master_alpha;
        if env <= 0.01 {
            continue;
        }
        let wobble_x = (TAU * 1.5 * u + fx.phase * TAU).sin() * 6.0 * fx.scale;
        let rx = fx.origin[0] + fx.drift[0] * u + wobble_x;
        let ry = fx.origin[1] + fx.drift[1] * u;
        let (cx, cy) = m_view.transform_point(rx, ry);
        let s = (fx.scale * view_scale).max(0.25);

        let color = fx
            .color
            .as_deref()
            .and_then(Rgb::parse)
            .unwrap_or(match fx.kind {
                RigFxKind::GoldNote => Rgb(0xf5, 0xc8, 0x68),
                RigFxKind::Sparkle => Rgb(0xfa, 0xdd, 0x8e),
                RigFxKind::Dot => Rgb(0xf5, 0xc8, 0x68),
            });

        match fx.kind {
            RigFxKind::GoldNote => draw_gold_note(out, dst_w, dst_h, opaque_bg, cx, cy, s, color, env),
            RigFxKind::Sparkle => draw_sparkle(out, dst_w, dst_h, opaque_bg, cx, cy, s, color, env),
            RigFxKind::Dot => draw_dot(out, dst_w, dst_h, opaque_bg, cx, cy, s, color, env),
        }
    }
}

#[inline]
fn blend_fx_pixel(out: &mut [u8], idx: usize, opaque_bg: bool, color: Rgb, sa: f32) {
    if sa <= 0.002 {
        return;
    }
    let sa = sa.clamp(0.0, 1.0);
    let inv_a = 1.0 - sa;
    if opaque_bg {
        out[idx] = (color.0 as f32 * sa + out[idx] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[idx + 1] =
            (color.1 as f32 * sa + out[idx + 1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[idx + 2] =
            (color.2 as f32 * sa + out[idx + 2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
        out[idx + 3] = 255;
    } else {
        let da = out[idx + 3] as f32 / 255.0;
        let out_a = sa + da * inv_a;
        if out_a > 0.002 {
            let inv_out = 1.0 / out_a;
            let da_inv = da * inv_a;
            out[idx] =
                ((color.0 as f32 * sa + out[idx] as f32 * da_inv) * inv_out).clamp(0.0, 255.0) as u8;
            out[idx + 1] =
                ((color.1 as f32 * sa + out[idx + 1] as f32 * da_inv) * inv_out).clamp(0.0, 255.0)
                    as u8;
            out[idx + 2] =
                ((color.2 as f32 * sa + out[idx + 2] as f32 * da_inv) * inv_out).clamp(0.0, 255.0)
                    as u8;
            out[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_gold_note(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    cx: f32,
    cy: f32,
    scale: f32,
    color: Rgb,
    alpha: f32,
) {
    let r = 24.0 * scale;
    let min_x = (cx - r).floor().max(0.0) as i32;
    let max_x = (cx + r).ceil().min((dst_w as i32 - 1) as f32) as i32;
    let min_y = (cy - r * 1.4).floor().max(0.0) as i32;
    let max_y = (cy + r * 0.8).ceil().min((dst_h as i32 - 1) as f32) as i32;

    let head_rx = 7.2 * scale;
    let head_ry = 5.2 * scale;
    let (sin_t, cos_t) = (-0.35f32).sin_cos();
    let stem_x = 5.4 * scale;
    let stem_top = -18.0 * scale;
    let stem_half_w = 1.4 * scale;

    for py in min_y..=max_y {
        let dy = py as f32 + 0.5 - cy;
        for px in min_x..=max_x {
            let dx = px as f32 + 0.5 - cx;
            // Tilted oval notehead.
            let rx = (dx * cos_t + dy * sin_t) / head_rx;
            let ry = (-dx * sin_t + dy * cos_t) / head_ry;
            let head_dist = ((rx * rx + ry * ry).sqrt() - 1.0) * head_ry;

            // Vertical stem.
            let stem_dx = (dx - stem_x).abs() - stem_half_w;
            let stem_dy = if dy < stem_top {
                stem_top - dy
            } else if dy > 0.0 {
                dy
            } else {
                0.0
            };
            let stem_dist = stem_dx.max(stem_dy);

            // Curved flag sweeping down-right from top of stem.
            let flag_y_curve = stem_top + ((dx - stem_x) / (9.0 * scale)).clamp(0.0, 1.0) * (7.5 * scale);
            let flag_dist = if dx >= stem_x && dx <= stem_x + 9.5 * scale {
                (dy - flag_y_curve).abs() - 1.8 * scale
            } else {
                10.0
            };

            let d = head_dist.min(stem_dist).min(flag_dist);
            let cov = (0.75 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_fx_pixel(
                    out,
                    (py as usize * dst_w as usize + px as usize) * 4,
                    opaque_bg,
                    color,
                    cov * alpha,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkle(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    cx: f32,
    cy: f32,
    scale: f32,
    color: Rgb,
    alpha: f32,
) {
    let rad = 18.0 * scale;
    let min_x = (cx - rad).floor().max(0.0) as i32;
    let max_x = (cx + rad).ceil().min((dst_w as i32 - 1) as f32) as i32;
    let min_y = (cy - rad).floor().max(0.0) as i32;
    let max_y = (cy + rad).ceil().min((dst_h as i32 - 1) as f32) as i32;
    let arm = 14.0 * scale;
    let waist = 2.6 * scale;

    for py in min_y..=max_y {
        let dy = (py as f32 + 0.5 - cy).abs();
        for px in min_x..=max_x {
            let dx = (px as f32 + 0.5 - cx).abs();
            // 4-point star: two crossed tapered diamonds + soft core.
            let h_star = (dy / (waist * (1.0 - (dx / arm).min(1.0)) + 0.35)).max(dx / arm);
            let v_star = (dx / (waist * (1.0 - (dy / arm).min(1.0)) + 0.35)).max(dy / arm);
            let star = h_star.min(v_star);
            let cov = (1.15 - star).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_fx_pixel(
                    out,
                    (py as usize * dst_w as usize + px as usize) * 4,
                    opaque_bg,
                    color,
                    cov * alpha,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dot(
    out: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    opaque_bg: bool,
    cx: f32,
    cy: f32,
    scale: f32,
    color: Rgb,
    alpha: f32,
) {
    let rad = 10.0 * scale;
    let min_x = (cx - rad).floor().max(0.0) as i32;
    let max_x = (cx + rad).ceil().min((dst_w as i32 - 1) as f32) as i32;
    let min_y = (cy - rad).floor().max(0.0) as i32;
    let max_y = (cy + rad).ceil().min((dst_h as i32 - 1) as f32) as i32;
    for py in min_y..=max_y {
        let dy = py as f32 + 0.5 - cy;
        for px in min_x..=max_x {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt() / rad;
            if dist < 1.0 {
                let cov = (1.0 - dist) * (1.0 - dist);
                blend_fx_pixel(
                    out,
                    (py as usize * dst_w as usize + px as usize) * 4,
                    opaque_bg,
                    color,
                    cov * alpha,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufWriter;

    fn write_test_png(path: &Path, w: u32, h: u32, rgba: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::create(path).unwrap();
        let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(rgba).unwrap();
    }

    fn write_test_webp(path: &Path, w: u32, h: u32, rgba: &[u8], has_alpha: bool) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::create(path).unwrap();
        let enc = image_webp::WebPEncoder::new(BufWriter::new(file));
        let color = if has_alpha {
            image_webp::ColorType::Rgba8
        } else {
            image_webp::ColorType::Rgb8
        };
        enc.encode(rgba, w, h, color).unwrap();
    }

    fn build_synthetic_rig_dir(root: &Path, id: &str) -> std::path::PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(dir.join("rig")).unwrap();

        // 40x60 RGBA PNG body part (warm gold) + 32x32 RGB WebP head part (blue) + 32x32 RGBA WebP blink eyes.
        let mut body_rgba = vec![0u8; 40 * 60 * 4];
        for px in body_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[210, 170, 90, 255]);
        }
        write_test_png(&dir.join("rig/body.png"), 40, 60, &body_rgba);

        let mut head_rgb = vec![0u8; 32 * 32 * 3];
        for px in head_rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[70, 130, 220]);
        }
        write_test_webp(&dir.join("rig/head.webp"), 32, 32, &head_rgb, false);

        let mut blink_rgba = vec![0u8; 32 * 32 * 4];
        for px in blink_rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[240, 80, 80, 255]);
        }
        write_test_webp(&dir.join("rig/head_blink.webp"), 32, 32, &blink_rgba, true);

        let manifest = serde_json::json!({
            "version": 1,
            "id": id,
            "archetype": "adult",
            "canvas": [200, 300],
            "content_box": [20.0, 20.0, 180.0, 290.0],
            "parts": {
                "body": { "file": "rig/body.png", "rect": [80.0, 140.0, 40.0, 120.0] },
                "head": { "file": "rig/head.webp", "rect": [76.0, 60.0, 48.0, 64.0] },
                "head_blink": { "file": "rig/head_blink.webp", "rect": [76.0, 60.0, 48.0, 64.0] }
            },
            "bones": [
                { "id": "torso", "parent": null, "pivot": [100.0, 260.0], "z": 10, "part": "body" },
                { "id": "head", "parent": "torso", "pivot": [100.0, 130.0], "z": 20, "part": "head", "slot": "face" }
            ],
            "clips": {
                "idle": {
                    "fps_cap": 30,
                    "duration": 4.0,
                    "loop": true,
                    "tracks": {
                        "torso": { "dy_amp": 6.0, "dy_hz": 0.5 },
                        "head": { "rot_amp": 12.0, "rot_hz": 0.5 }
                    },
                    "blink": {
                        "bone": "head",
                        "part": "head_blink",
                        "interval_sec": 3.0,
                        "duration_sec": 0.2
                    }
                },
                "music": {
                    "fps_cap": 30,
                    "duration": 2.0,
                    "loop": true,
                    "tracks": {
                        "head": { "rot_amp": 15.0, "rot_hz": 1.0 }
                    },
                    "fx": [
                        { "kind": "gold_note", "origin": [140.0, 80.0], "drift": [10.0, -35.0], "period": 2.0 },
                        { "kind": "sparkle", "origin": [60.0, 90.0], "drift": [-6.0, -20.0], "period": 1.6 },
                        { "kind": "dot", "origin": [100.0, 50.0], "drift": [0.0, -15.0], "period": 1.5 }
                    ]
                },
                "sleep": {
                    "fps_cap": 0,
                    "duration": 4.0,
                    "loop": false,
                    "slots": { "face": null },
                    "tracks": {
                        "torso": { "dy_base": 4.0 }
                    }
                }
            }
        });
        std::fs::write(
            dir.join("rig.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn loads_webp_and_png_rig_animates_crossfades_and_keeps_sleep_pixel_identical() {
        let tmp = std::env::temp_dir().join(format!("quack-rig-valid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = build_synthetic_rig_dir(&tmp, "hero");

        let rig = LoadedRig::load(&dir).unwrap();
        assert!(rig.decoded_bytes() > 0 && rig.decoded_bytes() <= RIG_MAX_DECODED_BYTES);
        assert!(rig.is_clip_still("sleeping"));
        assert!(!rig.is_clip_still("idle"));
        assert_eq!(rig.clip_or_fallback("muted").unwrap().0, "idle");

        let mut player = RigPlayer::new(rig);
        let f0 = player.render_rgba(0.0, 240, 400, None, 0.0).unwrap();
        let f1 = player.render_rgba(0.5, 240, 400, None, 0.0).unwrap();
        assert!(f0.chunks_exact(4).any(|p| p[3] > 0), "frame must be non-empty");
        assert_ne!(f0, f1, "idle clip must animate across time");

        // Crossfade into music clip (with gold_note / sparkle / dot FX).
        player.set_clip("music", 0.6);
        let m_mid = player.render_rgba(0.69, 240, 400, Some(Rgb(3, 5, 13)), 0.4).unwrap();
        let m_settled = player.render_rgba(1.1, 240, 400, Some(Rgb(3, 5, 13)), 0.4).unwrap();
        assert_ne!(m_mid, m_settled);

        // Sleep clip (fps_cap: 0) must be 100% pixel-identical regardless of time or audio_rms.
        player.set_clip("sleeping", 1.2);
        let s0 = player.render_rgba(1.2, 240, 400, Some(Rgb(0, 0, 0)), 0.0).unwrap();
        let s1 = player.render_rgba(99.5, 240, 400, Some(Rgb(0, 0, 0)), 1.0).unwrap();
        assert_eq!(s0, s1, "still clip must stay 100% pixel-identical");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_traversal_symlink_escape_cycles_and_oversize() {
        let tmp = std::env::temp_dir().join(format!("quack-rig-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = build_synthetic_rig_dir(&tmp, "pup");
        let raw_orig = std::fs::read_to_string(dir.join("rig.json")).unwrap();

        // 1. Path traversal `..`
        std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/body.png", "rig/../secret.png")).unwrap();
        assert!(LoadedRig::load(&dir).is_err());

        // 2. Control char in part path
        std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/body.png", "rig/bo\\ndy.png")).unwrap();
        assert!(LoadedRig::load(&dir).is_err());

        // 3. Symlink escaping rig/
        let outside = tmp.join("outside.png");
        write_test_png(&outside, 4, 4, &[255; 64]);
        let link_path = dir.join("rig/escape.png");
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();
        std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/body.png", "rig/escape.png")).unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("escapes rig/"));
        let _ = std::fs::remove_file(&link_path);

        // 4. Bone parent cycle
        let mut cyc: RigManifest = serde_json::from_str(&raw_orig).unwrap();
        cyc.bones[0].parent = Some("head".into());
        std::fs::write(dir.join("rig.json"), serde_json::to_vec(&cyc).unwrap()).unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("cycle"));

        // 5. Unknown version
        let mut ver: RigManifest = serde_json::from_str(&raw_orig).unwrap();
        ver.version = 2;
        std::fs::write(dir.join("rig.json"), serde_json::to_vec(&ver).unwrap()).unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("version"));

        // 5b. Invalid height_cm / sleep_scale bounds
        for bad_height in [0.0, -10.0, 401.0] {
            let mut h: RigManifest = serde_json::from_str(&raw_orig).unwrap();
            h.height_cm = Some(bad_height);
            std::fs::write(dir.join("rig.json"), serde_json::to_vec(&h).unwrap()).unwrap();
            assert!(LoadedRig::load(&dir).unwrap_err().contains("height_cm"));
        }
        for bad_sleep in [0.0, -0.2, 1.5] {
            let mut s: RigManifest = serde_json::from_str(&raw_orig).unwrap();
            s.sleep_scale = Some(bad_sleep);
            std::fs::write(dir.join("rig.json"), serde_json::to_vec(&s).unwrap()).unwrap();
            assert!(LoadedRig::load(&dir).unwrap_err().contains("sleep_scale"));
        }
        let mut valid_meta: RigManifest = serde_json::from_str(&raw_orig).unwrap();
        valid_meta.height_cm = Some(72.0);
        valid_meta.sleep_scale = Some(0.65);
        std::fs::write(dir.join("rig.json"), serde_json::to_vec(&valid_meta).unwrap()).unwrap();
        let loaded_meta = LoadedRig::load(&dir).unwrap();
        assert_eq!(loaded_meta.manifest().height_cm, Some(72.0));
        assert_eq!(loaded_meta.manifest().sleep_scale, Some(0.65));

        // 6. Oversized decoded byte budget (> 4 MiB total)
        std::fs::write(dir.join("rig.json"), &raw_orig).unwrap();
        let big = vec![0u8; 1100 * 1100 * 4]; // ~4.84 MB > 4 MiB
        write_test_png(&dir.join("rig/body.png"), 1100, 1100, &big);
        assert!(LoadedRig::load(&dir).unwrap_err().contains("budget"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn frame_render_performance_sanity() {
        let tmp = std::env::temp_dir().join(format!("quack-rig-perf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = build_synthetic_rig_dir(&tmp, "bot");
        let rig = LoadedRig::load(&dir).unwrap();
        let mut player = RigPlayer::new(rig);
        let mut buf = vec![0u8; 240 * 400 * 4];
        let start = std::time::Instant::now();
        for i in 0..10 {
            player
                .render_into(i as f32 * 0.033, 240, 400, Some(Rgb(3, 5, 13)), 0.3, &mut buf)
                .unwrap();
        }
        let per_frame = start.elapsed() / 10;
        assert!(
            per_frame < std::time::Duration::from_millis(200),
            "unexpectedly slow frame render: {per_frame:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn write_le24(out: &mut Vec<u8>, v: u32) {
        out.push((v & 0xff) as u8);
        out.push(((v >> 8) & 0xff) as u8);
        out.push(((v >> 16) & 0xff) as u8);
    }

    fn push_riff_chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
    }

    fn build_test_animated_webp(w: u32, h: u32, frames: &[(&[u8], u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"WEBP");

        // VP8X: animation (0x02) + alpha (0x10).
        let mut vp8x = Vec::with_capacity(10);
        vp8x.extend_from_slice(&[0x12, 0, 0, 0]);
        write_le24(&mut vp8x, w - 1);
        write_le24(&mut vp8x, h - 1);
        push_riff_chunk(&mut body, b"VP8X", &vp8x);

        // ANIM: transparent background, loop forever.
        push_riff_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);

        for &(rgba, dur_ms) in frames {
            let mut single = Vec::new();
            image_webp::WebPEncoder::new(&mut single)
                .encode(rgba, w, h, image_webp::ColorType::Rgba8)
                .unwrap();
            let vp8l_chunk = &single[12..];

            let mut anmf = Vec::with_capacity(16 + vp8l_chunk.len());
            write_le24(&mut anmf, 0);
            write_le24(&mut anmf, 0);
            write_le24(&mut anmf, w - 1);
            write_le24(&mut anmf, h - 1);
            write_le24(&mut anmf, dur_ms);
            anmf.push(0x03); // dispose=1, no alpha blend=1
            anmf.extend_from_slice(vp8l_chunk);
            push_riff_chunk(&mut body, b"ANMF", &anmf);
        }

        let mut riff = Vec::with_capacity(8 + body.len());
        riff.extend_from_slice(b"RIFF");
        riff.extend_from_slice(&(body.len() as u32).to_le_bytes());
        riff.extend_from_slice(&body);
        riff
    }

    fn make_bordered_rgba(w: u32, h: u32, center_rgba: [u8; 4]) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 2..(h - 2) {
            for x in 2..(w - 2) {
                let off = ((y * w + x) * 4) as usize;
                // Slightly vary luma by (x+y) so VP8L payload stays >= 16 bytes for ANMF >= 32 bytes.
                let delta = ((x + y) & 3) as u8;
                buf[off] = center_rgba[0].saturating_sub(delta);
                buf[off + 1] = center_rgba[1].saturating_sub(delta);
                buf[off + 2] = center_rgba[2].saturating_sub(delta);
                buf[off + 3] = center_rgba[3];
            }
        }
        buf
    }

    #[test]
    fn streaming_animated_webp_advances_loops_pauses_and_respects_still_and_aspect() {
        let tmp = std::env::temp_dir().join(format!("quack-rig-webp-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = tmp.join("streamer");
        std::fs::create_dir_all(dir.join("rig")).unwrap();

        let f0_rgba = make_bordered_rgba(16, 16, [240, 190, 80, 255]);
        let f1_rgba = make_bordered_rgba(16, 16, [60, 210, 220, 255]);
        let anim_webp = build_test_animated_webp(16, 16, &[(&f0_rgba, 100), (&f1_rgba, 100)]);
        // Sanity check via image_webp directly.
        let dec = image_webp::WebPDecoder::new(Cursor::new(&anim_webp)).unwrap();
        assert!(dec.is_animated());
        assert!(dec.has_alpha());
        assert_eq!(dec.num_frames(), 2);
        assert_eq!(dec.loop_duration(), 200);
        std::fs::write(dir.join("rig/idle.webp"), &anim_webp).unwrap();

        let sleep_rgba = make_bordered_rgba(32, 16, [120, 120, 200, 255]);
        write_test_webp(&dir.join("rig/sleep.webp"), 32, 16, &sleep_rgba, true);

        let manifest = serde_json::json!({
            "version": 1,
            "id": "streamer",
            "archetype": "pet",
            "canvas": [100, 200],
            "content_box": [10.0, 10.0, 90.0, 190.0],
            "parts": {},
            "bones": [],
            "clips": {
                "idle": {
                    "fps_cap": 24,
                    "duration": 0.2,
                    "loop": true,
                    "pause_sec": 0.25,
                    "file": "rig/idle.webp"
                },
                "still_anim": {
                    "fps_cap": 0,
                    "duration": 0.2,
                    "loop": false,
                    "file": "rig/idle.webp"
                },
                "sleep": {
                    "fps_cap": 0,
                    "duration": 1.0,
                    "loop": false,
                    "file": "rig/sleep.webp"
                }
            }
        });
        std::fs::write(
            dir.join("rig.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let rig = LoadedRig::load(&dir).unwrap();
        assert!(rig.decoded_bytes() > anim_webp.len());
        assert!((rig.content_aspect("idle") - 1.0).abs() < 1e-4);
        assert!(
            (rig.content_aspect("sleep") - 2.0).abs() < 1e-4,
            "wide sleep.webp must report its own 2.0 aspect instead of tall manifest content_box"
        );

        let mut player = RigPlayer::new(rig);
        assert!(!player.is_active_clip_still());
        assert_eq!(player.peek_stream_frame_key(0.0).map(|(_, f)| f), Some(0));
        let frame0 = player.render_rgba(0.0, 16, 16, None, 0.0).unwrap();
        // Border pixel stays transparent (alpha == 0); center pixel is gold.
        assert_eq!(frame0[3], 0);
        let center = (8 * 16 + 8) * 4;
        assert!(frame0[center] > 200 && frame0[center + 2] < 100);

        // Advance to Frame 1 (cyan).
        assert_eq!(player.peek_stream_frame_key(0.12).map(|(_, f)| f), Some(1));
        let frame1 = player.render_rgba(0.12, 16, 16, None, 0.0).unwrap();
        assert_ne!(frame0, frame1);
        assert!(frame1[center] < 100 && frame1[center + 2] > 180);

        // During pause_sec (pos_ms = 250 >= anim_total_ms = 200), hold Frame 0.
        assert_eq!(player.peek_stream_frame_key(0.25).map(|(_, f)| f), Some(0));
        let held = player.render_rgba(0.25, 16, 16, None, 0.0).unwrap();
        assert_eq!(held, frame0);

        // Next loop (period = 450 ms; t = 0.57 -> pos = 120 ms) advances to Frame 1 again.
        assert_eq!(player.peek_stream_frame_key(0.57).map(|(_, f)| f), Some(1));
        let looped = player.render_rgba(0.57, 16, 16, None, 0.0).unwrap();
        assert_eq!(looped, frame1);

        // fps_cap: 0 stays strictly pixel-identical at Frame 0 regardless of timestamp.
        player.set_clip("still_anim", 1.0);
        assert!(player.is_active_clip_still());
        assert_eq!(player.peek_stream_frame_key(1.12).map(|(_, f)| f), Some(0));
        let s0 = player.render_rgba(1.0, 16, 16, None, 0.0).unwrap();
        let s1 = player.render_rgba(1.12, 16, 16, None, 1.0).unwrap();
        assert_eq!(s0, frame0);
        assert_eq!(s0, s1);

        // Still sleep clip (wide 32x16 scaled bottom-centered into 32x32).
        player.set_clip("sleep", 2.0);
        assert!(player.is_active_clip_still());
        let sleep_out = player.render_rgba(2.0, 32, 32, None, 0.0).unwrap();
        // Top half (y = 0..16) must stay transparent; bottom half has blue figure.
        assert!(sleep_out[..32 * 16 * 4].chunks_exact(4).all(|p| p[3] == 0));
        assert!(sleep_out[32 * 16 * 4..].chunks_exact(4).any(|p| p[3] > 0));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clip_file_security_rejects_traversal_symlink_bad_pause_and_oversize() {
        let tmp = std::env::temp_dir().join(format!("quack-rig-clip-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let dir = tmp.join("sec");
        std::fs::create_dir_all(dir.join("rig")).unwrap();

        let rgba = make_bordered_rgba(16, 16, [200, 160, 80, 255]);
        write_test_webp(&dir.join("rig/idle.webp"), 16, 16, &rgba, true);

        let base = serde_json::json!({
            "version": 1,
            "id": "sec",
            "archetype": "adult",
            "canvas": [100, 100],
            "content_box": [0.0, 0.0, 100.0, 100.0],
            "parts": {},
            "bones": [],
            "clips": {
                "idle": {
                    "fps_cap": 24,
                    "duration": 1.0,
                    "pause_sec": 0.0,
                    "file": "rig/idle.webp"
                }
            }
        });
        let raw_orig = serde_json::to_string_pretty(&base).unwrap();

        // 1. Traversal & non-rig/ prefix.
        for bad in ["rig/../secret.webp", "poses/idle.webp", "/tmp/idle.webp", "rig/a\\b.webp"] {
            std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/idle.webp", bad)).unwrap();
            assert!(LoadedRig::load(&dir).is_err(), "must reject {bad:?}");
        }

        // 2. Symlink escaping rig/.
        let outside = tmp.join("outside.webp");
        write_test_webp(&outside, 16, 16, &rgba, true);
        let link_path = dir.join("rig/escape.webp");
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();
        std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/idle.webp", "rig/escape.webp")).unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("escapes rig/"));
        let _ = std::fs::remove_file(&link_path);

        // 3. Negative pause_sec.
        std::fs::write(
            dir.join("rig.json"),
            raw_orig.replace("\"pause_sec\": 0.0", "\"pause_sec\": -0.5"),
        )
        .unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("pause_sec"));

        // 4. Oversized frame dimensions (> 4 MiB single-frame RGBA).
        std::fs::write(dir.join("rig.json"), &raw_orig).unwrap();
        let big = vec![0u8; 1100 * 1100 * 4];
        write_test_png(&dir.join("rig/big.png"), 1100, 1100, &big);
        std::fs::write(dir.join("rig.json"), raw_orig.replace("rig/idle.webp", "rig/big.png")).unwrap();
        assert!(LoadedRig::load(&dir).unwrap_err().contains("budget"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn loads_brand_startup_rig_and_renders_ivory_monolith() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../brand/startup");
        let rig = LoadedRig::load(&dir).expect("brand/startup/rig.json must load cleanly");
        assert_eq!(rig.manifest.id, "startup");
        assert!(rig.manifest.clips.contains_key("wake"));
        assert!(rig.manifest.clips.contains_key("idle"));
        assert!(rig.manifest.clips.contains_key("sleep"));

        let mut player = RigPlayer::new(rig);
        player.set_clip("wake", 0.0);
        let rgba = player
            .render_rgba(0.25, 256, 256, Some(Rgb(0, 0, 0)), 0.25)
            .expect("startup rig must render cleanly");
        // Verify warm-ivory duck pixels are present on pure #000000 obsidian.
        let bright_pixels = rgba
            .chunks_exact(4)
            .filter(|px| px[0] > 200 && px[1] > 200 && px[2] > 190)
            .count();
        assert!(
            bright_pixels > 5_000,
            "expected visible ivory duck silhouette, got {bright_pixels} bright pixels"
        );
    }
}
