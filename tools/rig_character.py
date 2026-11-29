#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Streaming Transparent WebP & Animated WebP builder & validator for Project Quack character kits.

Converts normalized 1024x1024 character poses (poses/*.png on #03050d) and optional
animations (MP4 clips, frame directories, or fal.ai Veo 3.1 Lite first-last-frame loops)
into cohesive, zero-slicing transparent WebP / Animated WebP clips (`rig/*.webp`) +
`rig.json` (v1).
"""

from __future__ import annotations

import argparse
import base64
import io
import ipaddress
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse
import urllib.request
from collections import deque
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple, Union

import numpy as np
from PIL import Image, ImageDraw, ImageFilter

BG_HEX = "#03050d"
BG_RGB = np.array([3, 5, 13], dtype=np.int16)
CANVAS_SIZE = 512
RIG_VERSION = 1

VALID_ARCHETYPES = ("adult", "child", "pet", "extra")
REQUIRED_CLIPS = ("idle", "listening", "thinking", "speaking", "music", "error", "dnd", "sleep")

STAGE_HEIGHT_BY_ARCHETYPE: Dict[str, int] = {
    "adult": 320,
    "extra": 320,
    "child": 220,
    "pet": 260,
}

CURLED_SLEEP_MAX_DIM = 220

MAX_MANIFEST_BYTES = 256 * 1024
MAX_CLIP_FILE_BYTES = 768 * 1024
MAX_PART_DIM = 4096
MAX_PART_PIXELS = 4_000_000
MAX_ACTIVE_RAM_BYTES = 4 * 1024 * 1024
MAX_DOWNLOAD_BYTES = 100 * 1024 * 1024

DEFAULT_VEO_MODEL = "fal-ai/veo3.1/lite/first-last-frame-to-video"
DEFAULT_ENV_FILES = (
    Path.home() / ".config/quack/secrets.env",
)

VEO_BASE_CONSTRAINTS = (
    "Static locked camera, completely flat solid dark navy-black (#03050d) background "
    "with zero background drift, zero floor shadow, zero lighting flicker. "
    "Preserve exact 2D hand-drawn storybook ink-and-cel illustration style. "
    "Feet and paws remain firmly planted in place. Smooth gentle motion returning cleanly to the start pose."
)

DEFAULT_CLIP_PROMPTS: Dict[str, str] = {
    "idle": "Subtle calm breathing, natural blink, slight relaxed posture sway returning cleanly to start.",
    "listening": "Attentive slight head tilt and subtle welcoming nod, blinking naturally.",
    "thinking": "Gentle thoughtful ponder, subtle eyebrow/head movement returning cleanly to start.",
    "speaking": "Warm natural talking mouth movement and expressive gentle hand/body gesture.",
    "music": "Rhythmic joyful musical sway and expressive performance returning cleanly to start.",
    "error": "Playful brief puzzled reaction returning cleanly to the start pose.",
}


def load_spec_member(spec_path: Optional[Path], char_id: str) -> Dict[str, object]:
    """Load optional per-character rig overrides (stage_height, veo_prompts) from JSON."""
    if spec_path is None:
        return {}
    data = json.loads(spec_path.read_text(encoding="utf-8"))
    members = data.get("members") if isinstance(data, dict) else None
    if isinstance(members, dict) and isinstance(members.get(char_id), dict):
        return dict(members[char_id])
    return {}


def read_presence_meta(char_dir: Path) -> Tuple[str, Optional[float], Optional[float]]:
    """Read archetype (role), height_cm, and sleep_scale from character.toml."""
    toml_path = char_dir / "character.toml"
    if not toml_path.is_file():
        return "adult", None, None
    try:
        with toml_path.open("rb") as f:
            data = tomllib.load(f)
        pres = data.get("presence") or {}
        role = pres.get("role")
        archetype = role if isinstance(role, str) and role in VALID_ARCHETYPES else "adult"
        h = pres.get("height_cm")
        s = pres.get("sleep_scale")
        height_cm = float(h) if isinstance(h, (int, float)) and not isinstance(h, bool) and h > 0 else None
        sleep_scale = float(s) if isinstance(s, (int, float)) and not isinstance(s, bool) and 0 < s <= 1 else None
        return archetype, height_cm, sleep_scale
    except Exception:
        return "adult", None, None


def target_stage_height(
    archetype: str,
    *,
    stage_height: Optional[int] = None,
    spec_member: Optional[Dict[str, object]] = None,
) -> int:
    if stage_height is not None and stage_height > 0:
        return stage_height
    if spec_member:
        cand = spec_member.get("stage_height")
        if isinstance(cand, int) and not isinstance(cand, bool) and cand > 0:
            return cand
    return STAGE_HEIGHT_BY_ARCHETYPE.get(archetype, 320)


def label_components(mask: np.ndarray, connectivity: int = 1) -> Tuple[np.ndarray, np.ndarray]:
    """Connected component labeling (scipy fast path with pure-Python BFS fallback)."""
    try:
        from scipy.ndimage import label as sp_label  # type: ignore

        structure = np.ones((3, 3), dtype=bool) if connectivity == 2 else None
        labels, count = sp_label(mask, structure=structure)
        counts = np.bincount(labels.ravel(), minlength=count + 1)
        return labels, counts
    except ImportError:
        h, w = mask.shape
        labels = np.zeros((h, w), dtype=np.int32)
        ys, xs = np.where(mask)
        offsets = (
            ((-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1))
            if connectivity == 2
            else ((-1, 0), (1, 0), (0, -1), (0, 1))
        )
        cid = 0
        for y0, x0 in zip(ys.tolist(), xs.tolist()):
            if labels[y0, x0] != 0:
                continue
            cid += 1
            labels[y0, x0] = cid
            q = deque([(y0, x0)])
            while q:
                y, x = q.popleft()
                for dy, dx in offsets:
                    ny, nx = y + dy, x + dx
                    if 0 <= ny < h and 0 <= nx < w and mask[ny, nx] and labels[ny, nx] == 0:
                        labels[ny, nx] = cid
                        q.append((ny, nx))
        counts = np.bincount(labels.ravel(), minlength=cid + 1)
        return labels, counts


def _to_rgb_array(source: Union[Path, Image.Image, np.ndarray]) -> np.ndarray:
    if isinstance(source, Path):
        with Image.open(source) as im:
            rgb = im.convert("RGB")
            return np.array(rgb, dtype=np.uint8)
    if isinstance(source, Image.Image):
        return np.array(source.convert("RGB"), dtype=np.uint8)
    arr = np.asarray(source)
    if arr.ndim == 3 and arr.shape[2] >= 3:
        return arr[:, :, :3].astype(np.uint8)
    raise ValueError(f"Unsupported image array shape: {arr.shape}")


def key_exterior_rgba(
    source: Union[Path, Image.Image, np.ndarray],
    *,
    tol: Optional[int] = None,
    feather: float = 0.6,
    drop_small_islands: int = 200,
) -> Image.Image:
    """Border flood-fill background keying preserving dark interior clothes, fur, and ink outlines.

    Uses adaptive tolerance (< 13 on clean #03050d plates so [0,0,0] ink outlines and dark
    tuxedos/fur are never pierced) plus interior pocket removal and <200 px dust-island stripping.
    """
    rgb_u8 = _to_rgb_array(source)
    arr = rgb_u8.astype(np.int16)
    h, w, _ = arr.shape
    c = max(4, min(20, h // 10, w // 10))
    corners = np.concatenate([
        arr[:c, :c].reshape(-1, 3),
        arr[:c, -c:].reshape(-1, 3),
        arr[-c:, :c].reshape(-1, 3),
        arr[-c:, -c:].reshape(-1, 3),
    ], axis=0)
    corner_bg = np.median(corners, axis=0)
    dist_corner = np.max(np.abs(arr - corner_bg), axis=2)
    dist_plate = np.max(np.abs(arr - BG_RGB), axis=2)

    if tol is None:
        corner_p99 = float(np.percentile(np.max(np.abs(corners - BG_RGB), axis=1), 99))
        # Exact lossless PNG plates (corner_p99 <= 1) use tol=4 so even 60%-dimmed dark ink ([5,5,5])
        # stays 100% opaque (|B - 13| >= 5). Clean compressed plates stay < 13.
        if corner_p99 <= 1.0:
            eff_tol = 4
        elif corner_p99 <= 4.0:
            eff_tol = 10
        else:
            eff_tol = min(20, max(12, int(round(corner_p99)) + 6))
    else:
        eff_tol = tol

    near = (dist_corner <= eff_tol) | (dist_plate <= eff_tol)
    near_labels, _ = label_components(near, connectivity=1)
    border_ids = np.unique(
        np.concatenate([near_labels[0], near_labels[-1], near_labels[:, 0], near_labels[:, -1]])
    )
    border_ids = border_ids[border_ids != 0]
    bg = np.isin(near_labels, border_ids)
    fg = ~bg

    # Remove enclosed #03050d background pockets (e.g. between arms or legs) without eating dark fur/cloth.
    # On exact-plate PNGs (corner_p99 <= 2), true background pockets sit within dist <= 2 of #03050d,
    # whereas 60%-dimmed dark night coats sit at dist ~5-8 and must stay 100% opaque.
    pocket_tol = 2 if (tol is None and corner_p99 <= 2.0) else min(6, max(2, eff_tol - 4))
    plate_inside = fg & (dist_plate <= pocket_tol)
    if plate_inside.any():
        core = (
            np.asarray(Image.fromarray(plate_inside.astype(np.uint8) * 255).filter(ImageFilter.MinFilter(3)))
            > 0
        )
        p_labels, p_counts = label_components(plate_inside, connectivity=1)
        core_counts = np.bincount(p_labels[core], minlength=len(p_counts))
        for cid in range(1, len(p_counts)):
            if p_counts[cid] >= 180 and core_counts[cid] >= 25:
                fg[p_labels == cid] = False

    if drop_small_islands > 0:
        f_labels, f_counts = label_components(fg, connectivity=2)
        if len(f_counts) > 1:
            main_id = int(np.argmax(f_counts[1:]) + 1)
            for cid in range(1, len(f_counts)):
                if cid != main_id and f_counts[cid] < drop_small_islands:
                    fg[f_labels == cid] = False

    alpha_img = Image.fromarray(fg.astype(np.uint8) * 255, "L")
    if feather > 0:
        alpha_img = alpha_img.filter(ImageFilter.GaussianBlur(feather))
    a_np = np.array(alpha_img, dtype=np.uint8)
    a_np[a_np < 24] = 0

    # Decontaminate 1px semi-transparent fringe so exterior #03050d never halos on light/teal checks.
    clean_rgb = rgb_u8.copy()
    fringe = (~fg) & (a_np > 0)
    if fringe.any():
        for dy, dx in ((-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (-1, 1), (1, -1), (1, 1)):
            ys = slice(max(0, -dy), h - max(0, dy))
            xs = slice(max(0, -dx), w - max(0, dx))
            ny = slice(max(0, dy), h - max(0, -dy))
            nx = slice(max(0, dx), w - max(0, -dx))
            take = fringe[ys, xs] & fg[ny, nx]
            if take.any():
                clean_rgb[ys, xs][take] = rgb_u8[ny, nx][take]
                fringe[ys, xs][take] = False

    return Image.fromarray(np.dstack([clean_rgb, a_np]), "RGBA")


def rgba_content_box_512(img_rgba: Image.Image, pad: int = 4) -> List[float]:
    arr = np.array(img_rgba)
    ys, xs = np.where(arr[:, :, 3] > 16)
    if len(ys) == 0:
        return [0.0, 0.0, float(CANVAS_SIZE), float(CANVAS_SIZE)]
    sx = CANVAS_SIZE / float(img_rgba.width)
    sy = CANVAS_SIZE / float(img_rgba.height)
    x0 = max(0.0, round(float(xs.min()) * sx - pad, 1))
    y0 = max(0.0, round(float(ys.min()) * sy - pad, 1))
    x1 = min(float(CANVAS_SIZE), round(float(xs.max() + 1) * sx + pad, 1))
    y1 = min(float(CANVAS_SIZE), round(float(ys.max() + 1) * sy + pad, 1))
    return [x0, y0, x1, y1]


def _union_bbox(images: Sequence[Image.Image], pad: int = 2, alpha_thresh: int = 16) -> Tuple[int, int, int, int]:
    xs_min, ys_min = images[0].width, images[0].height
    xs_max, ys_max = 0, 0
    found = False
    for im in images:
        a = np.array(im.getchannel("A"))
        ys, xs = np.where(a > alpha_thresh)
        if len(ys) == 0:
            continue
        found = True
        xs_min = min(xs_min, int(xs.min()))
        ys_min = min(ys_min, int(ys.min()))
        xs_max = max(xs_max, int(xs.max()))
        ys_max = max(ys_max, int(ys.max()))
    if not found:
        return (0, 0, images[0].width, images[0].height)
    return (
        max(0, xs_min - pad),
        max(0, ys_min - pad),
        min(images[0].width, xs_max + 1 + pad),
        min(images[0].height, ys_max + 1 + pad),
    )


def _scaled_dims(cw: int, ch: int, target_h: int, *, is_sleep: bool = False) -> Tuple[int, int]:
    if is_sleep and cw > ch * 1.15:
        # Curled-up horizontal sleep pose (e.g. a pet) fits within CURLED_SLEEP_MAX_DIM max dimension.
        scale = CURLED_SLEEP_MAX_DIM / float(max(cw, ch))
    else:
        scale = target_h / float(max(1, ch))
    return max(4, int(round(cw * scale))), max(4, int(round(ch * scale)))


def save_still_webp(
    img_rgba: Image.Image,
    out_path: Path,
    *,
    target_h: int,
    is_sleep: bool = False,
    quality: int = 90,
) -> Tuple[int, int, int]:
    x0, y0, x1, y1 = _union_bbox([img_rgba], pad=2)
    cw, ch = x1 - x0, y1 - y0
    tw, th = _scaled_dims(cw, ch, target_h, is_sleep=is_sleep)
    cropped = img_rgba.crop((x0, y0, x1, y1)).convert("RGBa").resize((tw, th), Image.Resampling.LANCZOS).convert("RGBA")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    cropped.save(out_path, format="WEBP", quality=quality, method=6)
    return tw, th, out_path.stat().st_size


def save_animated_webp(
    frames_rgba: Sequence[Image.Image],
    out_path: Path,
    *,
    fps: int,
    target_h: int,
    quality: int = 88,
    method: int = 6,
    max_kb: int = 280,
) -> Tuple[int, int, int, int]:
    """Crop all frames to union bbox, scale preserving aspect ratio, and encode Transparent Animated WebP."""
    if len(frames_rgba) < 2:
        raise ValueError("Animated WebP requires at least 2 frames")
    x0, y0, x1, y1 = _union_bbox(frames_rgba, pad=2)
    cw, ch = x1 - x0, y1 - y0
    tw, th = _scaled_dims(cw, ch, target_h, is_sleep=False)
    scaled = [
        im.crop((x0, y0, x1, y1)).convert("RGBa").resize((tw, th), Image.Resampling.LANCZOS).convert("RGBA")
        for im in frames_rgba
    ]
    dur_ms = max(16, int(round(1000.0 / max(1, fps))))
    out_path.parent.mkdir(parents=True, exist_ok=True)

    # Preserve exact frame count first (minimize_size=False); step quality down cleanly to hit max_kb.
    eff_method = method if len(scaled) <= 24 else min(method, 4)
    qualities = [quality] + [q for q in (82, 78, 74, 70, 66) if q < quality]
    best_bytes: Optional[bytes] = None
    for min_sz in (False, True):
        for q in qualities:
            buf = io.BytesIO()
            scaled[0].save(
                buf,
                format="WEBP",
                save_all=True,
                append_images=scaled[1:],
                duration=dur_ms,
                loop=0,
                disposal=2,
                background=(0, 0, 0, 0),
                quality=q,
                method=eff_method,
                minimize_size=min_sz,
            )
            data = buf.getvalue()
            best_bytes = data
            if len(data) <= max_kb * 1024:
                break
        if best_bytes is not None and len(best_bytes) <= max_kb * 1024:
            break
    assert best_bytes is not None
    out_path.write_bytes(best_bytes)
    with Image.open(out_path) as check_im:
        written_frames = getattr(check_im, "n_frames", len(scaled))
    return tw, th, len(scaled), len(best_bytes)


def load_delta_sheet_frames(
    sheet_path: Path,
    frame_h: int,
    start: int = 0,
    end: Optional[int] = None,
    stride: int = 1,
) -> List[np.ndarray]:
    """Reconstruct full RGB frames from a stacked RGBA delta sheet (crates/character Sheet format)."""
    with Image.open(sheet_path) as im:
        arr = np.array(im.convert("RGBA"))
    total = arr.shape[0] // frame_h
    if total == 0 or arr.shape[0] % frame_h != 0:
        raise ValueError(f"{sheet_path}: height {arr.shape[0]} is not divisible by frame_h={frame_h}")
    eff_end = total if end is None else min(end, total)
    if start < 0 or start >= eff_end:
        raise ValueError(f"{sheet_path}: invalid range [{start}, {eff_end}) for {total} frames")
    cur = arr[:frame_h, :, :3].copy()
    frames: List[np.ndarray] = []
    for idx in range(eff_end):
        chunk = arr[idx * frame_h : (idx + 1) * frame_h]
        if idx > 0:
            mask = chunk[:, :, 3] == 255
            cur[mask] = chunk[mask, :3]
        if idx >= start and (idx - start) % max(1, stride) == 0:
            frames.append(cur.copy())
    return frames


def extract_mp4_frames(mp4_path: Path, fps: int = 12, max_frames: int = 96) -> List[np.ndarray]:
    """Decode MP4 frames at target fps via ffmpeg (supports Jetson h264_nvv4l2dec fallback)."""
    with tempfile.TemporaryDirectory(prefix="quack_mp4_") as tmp:
        tmp_dir = Path(tmp)
        attempts = [
            ["ffmpeg", "-v", "error", "-i", str(mp4_path), "-vf", f"fps={fps}", "-vframes", str(max_frames), str(tmp_dir / "frame_%04d.png")],
            ["ffmpeg", "-v", "error", "-c:v", "h264_nvv4l2dec", "-i", str(mp4_path), "-vf", f"fps={fps}", "-vframes", str(max_frames), str(tmp_dir / "frame_%04d.png")],
        ]
        last_err: Optional[Exception] = None
        for cmd in attempts:
            for old in tmp_dir.glob("frame_*.png"):
                old.unlink(missing_ok=True)
            try:
                subprocess.run(cmd, check=True, capture_output=True)
                paths = sorted(tmp_dir.glob("frame_*.png"))
                if paths:
                    return [_to_rgb_array(p) for p in paths]
            except subprocess.CalledProcessError as exc:
                last_err = exc
        # Fallback: raw YUV420p decode via Jetson h264_nvv4l2dec (when PNG filter lacks swscale path)
        import re as _re
        probe = subprocess.run(["ffmpeg", "-c:v", "h264_nvv4l2dec", "-i", str(mp4_path)], capture_output=True, text=True)
        m = _re.search(r"Video:.*?\b(\d{3,4})x(\d{3,4})\b", probe.stderr)
        if not m:
            raise RuntimeError(f"ffmpeg could not decode {mp4_path}: {last_err}")
        w, h = int(m.group(1)), int(m.group(2))
        raw = subprocess.check_output([
            "ffmpeg", "-v", "error", "-c:v", "h264_nvv4l2dec", "-i", str(mp4_path),
            "-vf", f"fps={fps}", "-vframes", str(max_frames),
            "-f", "rawvideo", "-pix_fmt", "yuv420p", "pipe:1",
        ])
        y_sz = w * h
        uv_sz = (w // 2) * (h // 2)
        fb = y_sz + 2 * uv_sz
        n_frames = len(raw) // fb
        if n_frames <= 0:
            raise RuntimeError(f"ffmpeg extracted 0 frames from {mp4_path}")
        frames: List[np.ndarray] = []
        for i in range(n_frames):
            off = i * fb
            Y = np.frombuffer(raw, dtype=np.uint8, count=y_sz, offset=off).reshape((h, w)).astype(np.float32)
            U = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=off + y_sz).reshape((h // 2, w // 2)).astype(np.float32)
            V = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=off + y_sz + uv_sz).reshape((h // 2, w // 2)).astype(np.float32)
            U_up = np.repeat(np.repeat(U, 2, axis=0), 2, axis=1)
            V_up = np.repeat(np.repeat(V, 2, axis=0), 2, axis=1)
            y_n = (Y - 16.0) * (255.0 / 219.0)
            u_n = (U_up - 128.0) * (255.0 / 224.0)
            v_n = (V_up - 128.0) * (255.0 / 224.0)
            r = np.clip(y_n + 1.5748 * v_n, 0, 255)
            g = np.clip(y_n - 0.187324 * u_n - 0.468124 * v_n, 0, 255)
            b = np.clip(y_n + 1.8556 * u_n, 0, 255)
            frames.append(np.stack([r, g, b], axis=2).astype(np.uint8))
        return frames


def parse_anim_spec(spec: str) -> Tuple[str, Dict[str, object]]:
    """Parse `--anim clip=source` specifications.

    Supported formats:
      clip=sheet.png:<fh>:<fps>[:<start>:<end>:<stride>[:<pause_sec>]]
      clip=video.mp4[:<fps>[:<max_frames>[:<pause_sec>]]]
      clip=frames_dir[:<fps>[:<stride>[:<pause_sec>]]]
    """
    if "=" not in spec:
        raise ValueError(f"Invalid --anim '{spec}' (expected clip=source)")
    clip_name, raw = spec.split("=", 1)
    clip_name = clip_name.strip()
    parts = raw.split(":")
    src_path = Path(parts[0])
    if not src_path.exists():
        raise FileNotFoundError(f"Animation source not found: {src_path}")

    if src_path.is_dir():
        fps = int(parts[1]) if len(parts) > 1 and parts[1] else 12
        stride = int(parts[2]) if len(parts) > 2 and parts[2] else 1
        pause = float(parts[3]) if len(parts) > 3 and parts[3] else None
        return clip_name, {"kind": "dir", "path": src_path, "fps": fps, "stride": stride, "pause_sec": pause}

    if src_path.suffix.lower() in {".mp4", ".mov", ".webm"}:
        fps = int(parts[1]) if len(parts) > 1 and parts[1] else 12
        max_frames = int(parts[2]) if len(parts) > 2 and parts[2] else 96
        pause = float(parts[3]) if len(parts) > 3 and parts[3] else None
        return clip_name, {"kind": "mp4", "path": src_path, "fps": fps, "max_frames": max_frames, "pause_sec": pause}

    if len(parts) < 3:
        raise ValueError(f"Delta sheet --anim '{spec}' requires path:fh:fps[:start:end:stride[:pause]]")
    fh = int(parts[1])
    fps = int(parts[2])
    start = int(parts[3]) if len(parts) > 3 and parts[3] else 0
    end = int(parts[4]) if len(parts) > 4 and parts[4] else None
    stride = int(parts[5]) if len(parts) > 5 and parts[5] else 1
    pause = float(parts[6]) if len(parts) > 6 and parts[6] else None
    return clip_name, {
        "kind": "sheet",
        "path": src_path,
        "fh": fh,
        "fps": fps,
        "start": start,
        "end": end,
        "stride": stride,
        "pause_sec": pause,
    }


def _load_frames_from_anim_spec(info: Dict[str, object]) -> Tuple[List[Image.Image], int, Optional[float]]:
    kind = info["kind"]
    fps = int(info["fps"])  # type: ignore[arg-type]
    pause_sec = info.get("pause_sec")
    if kind == "sheet":
        raw_frames = load_delta_sheet_frames(
            info["path"],  # type: ignore[arg-type]
            int(info["fh"]),  # type: ignore[arg-type]
            start=int(info["start"]),  # type: ignore[arg-type]
            end=info["end"],  # type: ignore[arg-type]
            stride=int(info["stride"]),  # type: ignore[arg-type]
        )
    elif kind == "mp4":
        raw_frames = extract_mp4_frames(
            info["path"],  # type: ignore[arg-type]
            fps=fps,
            max_frames=int(info["max_frames"]),  # type: ignore[arg-type]
        )
    elif kind == "dir":
        files = sorted(
            p for p in Path(info["path"]).iterdir() if p.suffix.lower() in {".png", ".webp"}  # type: ignore[arg-type]
        )
        stride = int(info["stride"])  # type: ignore[arg-type]
        raw_frames = [_to_rgb_array(p) for p in files[::stride]]
    else:
        raise ValueError(f"Unsupported animation kind: {kind}")

    keyed = [key_exterior_rgba(f, drop_small_islands=200) for f in raw_frames]
    return keyed, fps, float(pause_sec) if pause_sec is not None else None


def resolve_pose_path(char_dir: Path, clip_name: str) -> Path:
    poses_dir = char_dir / "poses"
    if clip_name == "music":
        for cand in ("music_pose.png", "speaking.png", "idle.png"):
            p = poses_dir / cand
            if p.is_file():
                return p
    elif clip_name == "dnd":
        for cand in ("muted.png", "idle.png"):
            p = poses_dir / cand
            if p.is_file():
                return p
    elif clip_name == "sleep":
        for cand in ("sleeping.png", "idle.png"):
            p = poses_dir / cand
            if p.is_file():
                return p
    else:
        for cand in (f"{clip_name}.png", "idle.png"):
            p = poses_dir / cand
            if p.is_file():
                return p
    raise FileNotFoundError(f"No pose found for clip '{clip_name}' in {poses_dir}")


def pack_rig(
    char_dir: Path,
    *,
    anim_specs: Optional[Sequence[str]] = None,
    spec_path: Optional[Path] = None,
    stage_height: Optional[int] = None,
    quality: int = 88,
    method: int = 6,
    max_kb: int = 280,
) -> Dict[str, object]:
    """Pack clean zero-slicing Transparent WebP & Animated WebP kit (`rig.json` + `rig/*.webp`)."""
    char_dir = char_dir.resolve()
    poses_dir = char_dir / "poses"
    if not (poses_dir / "idle.png").is_file():
        raise FileNotFoundError(f"Missing required poses/idle.png in {poses_dir}")

    rig_dir = char_dir / "rig"
    if rig_dir.exists():
        shutil.rmtree(rig_dir)
    rig_dir.mkdir(parents=True)

    spec_member = load_spec_member(spec_path, char_dir.name)
    archetype, height_cm, sleep_scale = read_presence_meta(char_dir)
    target_h = target_stage_height(archetype, stage_height=stage_height, spec_member=spec_member)

    parsed_anims: Dict[str, Dict[str, object]] = {}
    for spec in anim_specs or ():
        cname, info = parse_anim_spec(spec)
        if cname in ("sleep", "dnd"):
            raise ValueError(f"Clip '{cname}' must stay a static fps_cap=0 still pose")
        parsed_anims[cname] = info

    idle_rgba = key_exterior_rgba(poses_dir / "idle.png", drop_small_islands=200)
    content_box = rgba_content_box_512(idle_rgba, pad=4)

    clips: Dict[str, object] = {}
    for clip_name in REQUIRED_CLIPS:
        out_webp = rig_dir / f"{clip_name}.webp"
        if clip_name in parsed_anims:
            frames, fps, pause_sec = _load_frames_from_anim_spec(parsed_anims[clip_name])
            tw, th, n_frames, _ = save_animated_webp(
                frames,
                out_webp,
                fps=fps,
                target_h=target_h,
                quality=quality,
                method=method,
                max_kb=max_kb,
            )
            entry: Dict[str, object] = {
                "file": f"rig/{clip_name}.webp",
                "fps_cap": fps,
                "duration": round(n_frames / float(fps), 3),
                "loop": True,
                "fx": [],
            }
            if pause_sec is not None:
                entry["pause_sec"] = round(pause_sec, 3)
            clips[clip_name] = entry
        else:
            pose_path = resolve_pose_path(char_dir, clip_name)
            rgba = idle_rgba if pose_path == (poses_dir / "idle.png") else key_exterior_rgba(
                pose_path, drop_small_islands=200
            )
            is_sleep = clip_name == "sleep"
            save_still_webp(rgba, out_webp, target_h=target_h, is_sleep=is_sleep, quality=90)
            entry = {
                "file": f"rig/{clip_name}.webp",
                "fps_cap": 0,
                "duration": 1.0,
                "loop": True,
                "fx": [],
            }
            if is_sleep:
                sleep_box = rgba_content_box_512(rgba, pad=4)
                if abs(sleep_box[2] - sleep_box[0]) > abs(sleep_box[3] - sleep_box[1]) * 1.15:
                    entry["content_box"] = sleep_box
            clips[clip_name] = entry

    rig: Dict[str, object] = {
        "version": RIG_VERSION,
        "id": char_dir.name,
        "archetype": archetype,
    }
    if height_cm is not None:
        rig["height_cm"] = height_cm
    if sleep_scale is not None:
        rig["sleep_scale"] = sleep_scale
    rig["canvas"] = [CANVAS_SIZE, CANVAS_SIZE]
    rig["content_box"] = content_box
    rig["parts"] = {}
    rig["bones"] = []
    rig["clips"] = clips

    (char_dir / "rig.json").write_text(json.dumps(rig, indent=2) + "\n", encoding="utf-8")
    return rig


def strip_detached_music_notes(rgba: Image.Image) -> Image.Image:
    """Strip detached floating music-note islands while preserving shoes/paws and main figure."""
    arr = np.array(rgba)
    fg = arr[:, :, 3] > 24
    h, _ = fg.shape
    labels, counts = label_components(fg, connectivity=2)
    if len(counts) <= 2:
        return rgba
    main_id = int(np.argmax(counts[1:]) + 1)
    keep = labels == main_id
    for cid in range(1, len(counts)):
        if cid == main_id:
            continue
        ys, _ = np.where(labels == cid)
        # Keep large components (>= 3600 px) or separated shoes/paws in the lower 22% floor band.
        if counts[cid] >= 3600 or (len(ys) > 0 and int(ys.max()) >= int(h * 0.78) and counts[cid] >= 900):
            keep |= labels == cid
    out = arr.copy()
    out[~keep, 3] = 0
    return Image.fromarray(out, "RGBA")


def prepare_veo_portrait_frame(char_dir: Path, clip_name: str, out_path: Path) -> Image.Image:
    """Prepare a clean 9:16 (720x1280) #03050d portrait frame for Veo first-last-frame I2V."""
    pose_path = resolve_pose_path(char_dir, clip_name)
    rgba = key_exterior_rgba(pose_path, drop_small_islands=200)
    if clip_name == "music":
        rgba = strip_detached_music_notes(rgba)
    x0, y0, x1, y1 = _union_bbox([rgba], pad=8)
    cropped = rgba.crop((x0, y0, x1, y1))

    canvas_w, canvas_h = 720, 1280
    max_w, max_h = 620, 1000
    scale = min(max_w / float(cropped.width), max_h / float(cropped.height))
    tw = max(4, int(round(cropped.width * scale)))
    th = max(4, int(round(cropped.height * scale)))
    resized = cropped.convert("RGBa").resize((tw, th), Image.Resampling.LANCZOS).convert("RGBA")

    plate = Image.new("RGBA", (canvas_w, canvas_h), (3, 5, 13, 255))
    ox = (canvas_w - tw) // 2
    oy = (canvas_h - th) // 2
    plate.alpha_composite(resized, (ox, oy))
    rgb = plate.convert("RGB")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    rgb.save(out_path, format="PNG")
    return rgb


def _load_env_secret(name: str, key_file: Optional[Path] = None) -> str:
    if key_file and key_file.is_file():
        return key_file.read_text(encoding="utf-8").strip()
    val = os.environ.get(name, "").strip()
    if val:
        return val
    for env_path in DEFAULT_ENV_FILES:
        if not env_path.is_file():
            continue
        for line in env_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            s = line.strip()
            if not s or s.startswith("#") or "=" not in s:
                continue
            k, v = s.split("=", 1)
            if k.strip() == name:
                cleaned = v.strip().strip('"').strip("'")
                if cleaned:
                    return cleaned
    return ""


def _validate_remote_https_url(url: str) -> str:
    """Ensure download URL uses https:// and does not resolve to loopback/private/link-local hosts."""
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or not parsed.hostname:
        raise ValueError(f"Refusing non-HTTPS video URL: {url!r}")
    host = parsed.hostname
    if host.lower() in {"localhost", "localhost.localdomain"} or host.lower().endswith(".localhost"):
        raise ValueError(f"Refusing loopback host in video URL: {host!r}")

    def _check_ip(ip_str: str) -> None:
        addr = ipaddress.ip_address(ip_str)
        if (
            addr.is_loopback
            or addr.is_link_local
            or addr.is_private
            or addr.is_multicast
            or addr.is_unspecified
            or addr.is_reserved
        ):
            raise ValueError(f"Refusing non-public IP {ip_str!r} for video URL host {host!r}")

    try:
        _check_ip(host)
    except ValueError as exc:
        if "Refusing non-public IP" in str(exc):
            raise
        port = parsed.port or 443
        try:
            infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
        except socket.gaierror as gai_exc:
            raise ValueError(f"Could not resolve video URL host {host!r}: {gai_exc}") from gai_exc
        if not infos:
            raise ValueError(f"No addresses resolved for video URL host {host!r}")
        for info in infos:
            _check_ip(info[4][0].split("%", 1)[0])
    return url


class _SafeHTTPSRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        _validate_remote_https_url(newurl)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _download_https_limited(url: str, out_path: Path, max_bytes: int = MAX_DOWNLOAD_BYTES, timeout: float = 60.0) -> None:
    _validate_remote_https_url(url)
    opener = urllib.request.build_opener(_SafeHTTPSRedirectHandler())
    out_path.parent.mkdir(parents=True, exist_ok=True)
    req = urllib.request.Request(url, headers={"User-Agent": "ProjectQuack-RigCharacter/1.0"})
    fd, tmp_name = tempfile.mkstemp(dir=out_path.parent, prefix=f".{out_path.name}.", suffix=".tmp")
    tmp_path = Path(tmp_name)
    total = 0
    try:
        with os.fdopen(fd, "wb") as f, opener.open(req, timeout=timeout) as resp:
            content_len = resp.headers.get("Content-Length")
            if content_len is not None and int(content_len) > max_bytes:
                raise ValueError(f"Remote video exceeds {max_bytes} byte cap ({content_len} bytes)")
            while True:
                chunk = resp.read(65536)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise ValueError(f"Remote video exceeded {max_bytes} byte cap")
                f.write(chunk)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, out_path)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def _fal_request(url: str, fal_key: str, payload: Optional[dict] = None) -> dict:
    _validate_remote_https_url(url)
    headers = {
        "Authorization": f"Key {fal_key}",
        "User-Agent": "ProjectQuack-RigCharacter/1.0",
    }
    data = None
    method = "GET"
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
        method = "POST"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(_SafeHTTPSRedirectHandler())
    try:
        with opener.open(req, timeout=60.0) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        body = exc.read(500).decode("utf-8", errors="replace")
        raise RuntimeError(f"fal.ai HTTP {exc.code} on {url}: {body}") from exc


def _png_data_uri(img: Image.Image) -> str:
    buf = io.BytesIO()
    img.convert("RGB").save(buf, format="JPEG", quality=92)
    return "data:image/jpeg;base64," + base64.b64encode(buf.getvalue()).decode("ascii")


def run_veo_loop(
    char_dir: Path,
    *,
    clips: Sequence[str],
    model: str = DEFAULT_VEO_MODEL,
    fps: int = 12,
    dry_run: bool = False,
    key_file: Optional[Path] = None,
    pause_overrides: Optional[Dict[str, float]] = None,
    spec_path: Optional[Path] = None,
    stage_height: Optional[int] = None,
    prompt_overrides: Optional[Dict[str, str]] = None,
    quality: int = 86,
    max_kb: int = 360,
) -> Dict[str, object]:
    """Generate seamless Veo 3.1 first-last-frame loops and pack into rig/<clip>.webp + rig.json."""
    char_dir = char_dir.resolve()
    for c in clips:
        if c in ("sleep", "dnd"):
            raise ValueError(f"Clip '{c}' must remain a static fps_cap=0 still pose")

    if not (char_dir / "rig.json").is_file():
        pack_rig(char_dir, spec_path=spec_path, stage_height=stage_height)

    spec_member = load_spec_member(spec_path, char_dir.name)
    rig = json.loads((char_dir / "rig.json").read_text(encoding="utf-8"))
    archetype = str(rig.get("archetype", "adult"))
    target_h = target_stage_height(archetype, stage_height=stage_height, spec_member=spec_member)
    default_pauses = {"idle": 0.0, "music": 0.0, "speaking": 0.0}
    if pause_overrides:
        default_pauses.update(pause_overrides)

    fal_key = ""
    if not dry_run:
        fal_key = _load_env_secret("FAL_KEY", key_file)
        if not fal_key:
            raise RuntimeError("Missing FAL_KEY (checked env, --key-file, ~/.config/quack/secrets.env)")

    preview_dir = Path(tempfile.gettempdir()) / f"quack_veo_{char_dir.name}"
    preview_dir.mkdir(parents=True, exist_ok=True)

    summary: Dict[str, object] = {"id": char_dir.name, "model": model, "dry_run": dry_run, "clips": {}}
    submit_url = f"https://queue.fal.run/{model.lstrip('/')}"
    raw_spec_prompts = spec_member.get("veo_prompts")
    spec_prompts = raw_spec_prompts if isinstance(raw_spec_prompts, dict) else {}

    for clip_name in clips:
        frame_path = preview_dir / f"{clip_name}_9x16.png"
        frame_img = prepare_veo_portrait_frame(char_dir, clip_name, frame_path)
        prompt_body = (
            (prompt_overrides or {}).get(clip_name)
            or spec_prompts.get(clip_name)
            or DEFAULT_CLIP_PROMPTS.get(clip_name, DEFAULT_CLIP_PROMPTS["idle"])
        )
        prompt = f"{prompt_body} {VEO_BASE_CONSTRAINTS}"

        if dry_run:
            summary["clips"][clip_name] = {  # type: ignore[index]
                "prepared_frame": str(frame_path),
                "frame_size": [frame_img.width, frame_img.height],
                "payload": {
                    "first_frame_url": "<data_uri:same_as_last_frame>",
                    "last_frame_url": "<data_uri:same_as_first_frame>",
                    "prompt": prompt,
                    "resolution": "720p",
                    "duration": "4s",
                    "aspect_ratio": "9:16",
                    "generate_audio": False,
                },
            }
            continue

        frame_uri = _png_data_uri(frame_img)
        payload = {
            "first_frame_url": frame_uri,
            "last_frame_url": frame_uri,
            "prompt": prompt,
            "resolution": "720p",
            "duration": "4s",
            "aspect_ratio": "9:16",
            "generate_audio": False,
        }
        job = _fal_request(submit_url, fal_key, payload)
        status_url = job["status_url"]
        response_url = job["response_url"]
        while True:
            st = _fal_request(status_url, fal_key)
            state = st.get("status")
            if state == "COMPLETED":
                break
            if state in ("FAILED", "CANCELLED"):
                raise RuntimeError(f"fal.ai job failed for {char_dir.name}/{clip_name}: {st}")
            time.sleep(3)

        result = _fal_request(response_url, fal_key)
        video_url = result["video"]["url"]
        mp4_path = preview_dir / f"{clip_name}.mp4"
        _download_https_limited(video_url, mp4_path)

        raw_frames = extract_mp4_frames(mp4_path, fps=fps, max_frames=max(24, fps * 5))
        # Drop duplicate loop-seam closing frame if it virtually matches frame 0
        if len(raw_frames) >= 6:
            seam_diff = float(np.abs(raw_frames[-1].astype(np.int16) - raw_frames[0].astype(np.int16)).mean())
            if seam_diff < 2.5:
                raw_frames = raw_frames[:-1]
        keyed = [key_exterior_rgba(f, drop_small_islands=200) for f in raw_frames]
        out_webp = char_dir / "rig" / f"{clip_name}.webp"
        tw, th, n_frames, n_bytes = save_animated_webp(
            keyed,
            out_webp,
            fps=fps,
            target_h=target_h,
            quality=quality,
            method=4,
            max_kb=max_kb,
        )
        clip_entry: Dict[str, object] = {
            "file": f"rig/{clip_name}.webp",
            "fps_cap": fps,
            "duration": round(n_frames / float(fps), 3),
            "loop": True,
            "fx": [],
        }
        if clip_name in default_pauses and default_pauses[clip_name] > 0:
            clip_entry["pause_sec"] = default_pauses[clip_name]
        rig["clips"][clip_name] = clip_entry
        summary["clips"][clip_name] = {  # type: ignore[index]
            "size": [tw, th],
            "frames": n_frames,
            "disk_kb": round(n_bytes / 1024.0, 1),
        }

    if not dry_run:
        (char_dir / "rig.json").write_text(json.dumps(rig, indent=2) + "\n", encoding="utf-8")
    return summary


def inspect_rig_stats(char_dir: Path) -> Tuple[bool, List[str], Dict[str, object]]:
    """Validate rig.json + rig/*.webp and compute disk/frame/RAM telemetry."""
    errors: List[str] = []
    stats: Dict[str, object] = {"id": char_dir.name, "clips": {}, "total_disk_bytes": 0, "est_active_ram_bytes": 0}
    char_dir = char_dir.resolve()
    rig_path = char_dir / "rig.json"
    if not rig_path.is_file():
        return False, ["Missing rig.json"], stats
    if rig_path.stat().st_size > MAX_MANIFEST_BYTES:
        errors.append("rig.json exceeds 256 KiB")
    try:
        rig = json.loads(rig_path.read_text(encoding="utf-8"))
    except Exception as exc:
        return False, [f"Invalid JSON in rig.json: {exc}"], stats

    if rig.get("version") != RIG_VERSION:
        errors.append(f"Unsupported rig version: {rig.get('version')}")
    if rig.get("id") != char_dir.name:
        errors.append(f"rig.id '{rig.get('id')}' != dir '{char_dir.name}'")
    if rig.get("archetype") not in VALID_ARCHETYPES:
        errors.append(f"Invalid archetype: {rig.get('archetype')!r}")
    if rig.get("parts") != {}:
        errors.append(f"Expected empty parts {{}} (zero slicing), got {len(rig.get('parts') or {})} parts")
    if rig.get("bones") != []:
        errors.append(f"Expected empty bones [] (zero slicing), got {len(rig.get('bones') or [])} bones")
    if rig.get("canvas") != [CANVAS_SIZE, CANVAS_SIZE]:
        errors.append(f"Invalid canvas: {rig.get('canvas')!r}")
    cbox = rig.get("content_box")
    if not isinstance(cbox, list) or len(cbox) != 4 or not all(isinstance(v, (int, float)) for v in cbox):
        errors.append(f"Invalid content_box: {cbox!r}")

    clips = rig.get("clips")
    if not isinstance(clips, dict):
        return False, errors + ["clips must be an object"], stats
    for req in REQUIRED_CLIPS:
        if req not in clips:
            errors.append(f"Missing required clip '{req}'")

    rig_root = (char_dir / "rig").resolve()
    if not rig_root.is_dir():
        return False, errors + ["Missing rig/ directory"], stats

    referenced_files = set()
    total_disk = 0
    max_frame_rgba = 0

    for cname, spec in clips.items():
        if not isinstance(spec, dict):
            errors.append(f"clips.{cname} must be an object")
            continue
        rel = spec.get("file", "")
        if (
            not isinstance(rel, str)
            or not rel.startswith("rig/")
            or not rel.endswith(".webp")
            or ".." in rel
            or "\n" in rel
            or "\r" in rel
            or "\x00" in rel
        ):
            errors.append(f"clips.{cname}.file invalid path: {rel!r}")
            continue
        p = (char_dir / rel).resolve()
        if not str(p).startswith(str(rig_root) + os.sep) or not p.is_file():
            errors.append(f"clips.{cname}.file escapes rig/ or missing: {rel}")
            continue
        referenced_files.add(p.name)

        fps_cap = spec.get("fps_cap")
        duration = spec.get("duration")
        loop = spec.get("loop")
        if not isinstance(fps_cap, int) or isinstance(fps_cap, bool) or fps_cap < 0:
            errors.append(f"clips.{cname}.fps_cap must be integer >= 0")
        if not isinstance(duration, (int, float)) or isinstance(duration, bool) or duration <= 0:
            errors.append(f"clips.{cname}.duration must be > 0")
        if loop is not True:
            errors.append(f"clips.{cname}.loop must be true")
        if cname in ("sleep", "dnd") and fps_cap != 0:
            errors.append(f"clips.{cname} MUST have fps_cap = 0")
        if spec.get("fx") != []:
            errors.append(f"clips.{cname}.fx must be []")

        fsize = p.stat().st_size
        total_disk += fsize
        if fsize > MAX_CLIP_FILE_BYTES:
            errors.append(
                f"clips.{cname} file exceeds {MAX_CLIP_FILE_BYTES // 1024} KB ({fsize / 1024:.1f} KB)"
            )

        try:
            with Image.open(p) as im:
                if im.format != "WEBP":
                    errors.append(f"clips.{cname}: expected WEBP, got {im.format}")
                w, h = im.size
                n_frames = getattr(im, "n_frames", 1)
                if w > MAX_PART_DIM or h > MAX_PART_DIM or w * h > MAX_PART_PIXELS:
                    errors.append(f"clips.{cname} dimensions too large: {w}x{h}")
                if fps_cap == 0 and n_frames != 1:
                    errors.append(f"clips.{cname} has fps_cap=0 but {n_frames} frames")
                if isinstance(fps_cap, int) and fps_cap > 0 and n_frames < 2:
                    errors.append(f"clips.{cname} has fps_cap={fps_cap} but only {n_frames} frame")
                max_frame_rgba = max(max_frame_rgba, w * h * 4)

                # Inspect alpha transparency & opaque figure fill on frame 0 (and midpoint if animated).
                sample_idxs = [0] if n_frames == 1 else [0, n_frames // 2]
                for fidx in sample_idxs:
                    im.seek(fidx)
                    rgba = np.array(im.convert("RGBA"))
                    alpha = rgba[:, :, 3]
                    corners = np.array([alpha[0, 0], alpha[0, -1], alpha[-1, 0], alpha[-1, -1]])
                    if int(corners.max()) >= 32:
                        errors.append(f"clips.{cname}[f{fidx}] corners are not transparent (max alpha {int(corners.max())})")
                    opaque = alpha >= 200
                    if int(opaque.sum()) < max(100, (w * h) // 25):
                        errors.append(f"clips.{cname}[f{fidx}] has too little opaque foreground ({int(opaque.sum())} px)")
                    # Check core fill isn't Swiss-cheesed by bad dark-color keying.
                    ys, xs = np.where(alpha > 24)
                    if len(ys) > 0:
                        bbox_area = max(1, (int(ys.max()) - int(ys.min()) + 1) * (int(xs.max()) - int(xs.min()) + 1))
                        fill_ratio = float(opaque.sum()) / float(bbox_area)
                        if fill_ratio < 0.22:
                            errors.append(f"clips.{cname}[f{fidx}] opaque fill too sparse ({fill_ratio:.2f}) — check chroma key")

                stats["clips"][cname] = {  # type: ignore[index]
                    "file": rel,
                    "size": [w, h],
                    "frames": n_frames,
                    "fps_cap": fps_cap,
                    "disk_kb": round(fsize / 1024.0, 1),
                }
        except Exception as exc:
            errors.append(f"clips.{cname}: cannot read WebP ({exc})")

    # Reject leftover sliced cutout files or unreferenced garbage in rig/
    actual_files = {p.name for p in rig_root.iterdir() if p.is_file()}
    extra_files = sorted(actual_files - referenced_files)
    if extra_files:
        errors.append(f"Unreferenced files in rig/: {extra_files}")

    est_active_ram = total_disk + 2 * max_frame_rgba
    stats["total_disk_bytes"] = total_disk
    stats["est_active_ram_bytes"] = est_active_ram
    if est_active_ram > MAX_ACTIVE_RAM_BYTES:
        errors.append(
            f"Estimated active RAM {est_active_ram / (1024 * 1024):.2f} MiB exceeds 4.0 MiB budget"
        )

    return (len(errors) == 0, errors, stats)


def validate_rig(char_dir: Path) -> Tuple[bool, List[str]]:
    ok, errors, _ = inspect_rig_stats(char_dir)
    return ok, errors


def build_rig(char_dir: Path) -> Dict[str, object]:
    """Compatibility alias for character_kit.py."""
    return pack_rig(char_dir)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Pack, Veo-loop, and validate Streaming Transparent WebP character rigs"
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_pack = sub.add_parser("pack", help="Pack poses/ + optional --anim sources into rig/*.webp + rig.json")
    p_pack.add_argument("dirs", nargs="+", type=Path)
    p_pack.add_argument(
        "--anim",
        action="append",
        default=[],
        help="Optional clip animation source: clip=file.mp4[:fps[:max[:pause]]] or clip=dir[:fps[:stride[:pause]]]",
    )
    p_pack.add_argument("--spec", type=Path, default=None, help="Optional JSON spec with per-character stage_height")
    p_pack.add_argument("--stage-height", type=int, default=None)
    p_pack.add_argument("--quality", type=int, default=88)
    p_pack.add_argument("--method", type=int, default=6)
    p_pack.add_argument("--max-kb", type=int, default=280)

    p_veo = sub.add_parser("veo-loop", help="Generate seamless 9:16 Veo 3.1 first-last-frame loops into rig/*.webp")
    p_veo.add_argument("char_dir", type=Path)
    p_veo.add_argument("--clips", type=str, default="idle,speaking,music", help="Comma-separated clip names")
    p_veo.add_argument("--model", type=str, default=DEFAULT_VEO_MODEL)
    p_veo.add_argument("--fps", type=int, default=12)
    p_veo.add_argument("--dry-run", action="store_true")
    p_veo.add_argument("--key-file", type=Path, default=None)
    p_veo.add_argument("--spec", type=Path, default=None, help="Optional JSON spec with stage_height & veo_prompts")
    p_veo.add_argument("--stage-height", type=int, default=None)
    p_veo.add_argument("--prompt", action="append", default=[], help="Optional clip=text motion prompt override")
    p_veo.add_argument("--pause", action="append", default=[], help="Optional clip=seconds pause hold override")

    p_val = sub.add_parser("validate", help="Validate rig.json schema, WebP integrity, alpha fill, and RAM budgets")
    p_val.add_argument("dirs", nargs="+", type=Path)

    args = parser.parse_args()

    if args.cmd == "pack":
        all_ok = True
        for d in args.dirs:
            pack_rig(
                d,
                anim_specs=args.anim,
                spec_path=args.spec,
                stage_height=args.stage_height,
                quality=args.quality,
                method=args.method,
                max_kb=args.max_kb,
            )
            ok, errs, st = inspect_rig_stats(d)
            disk_kb = st["total_disk_bytes"] / 1024.0  # type: ignore[operator]
            ram_kb = st["est_active_ram_bytes"] / 1024.0  # type: ignore[operator]
            anim_cnt = sum(1 for c in st["clips"].values() if c["frames"] > 1)  # type: ignore[union-attr]
            print(
                f"{'OK' if ok else 'FAIL'} {d.name:10s}: {len(st['clips'])} clips ({anim_cnt} animated), "  # type: ignore[arg-type]
                f"{disk_kb:6.1f} KB disk, {ram_kb:7.1f} KB active RAM {errs if errs else ''}"
            )
            if not ok:
                all_ok = False
        return 0 if all_ok else 1

    if args.cmd == "veo-loop":
        clip_list = [c.strip() for c in args.clips.split(",") if c.strip()]
        pauses: Dict[str, float] = {}
        for item in args.pause:
            k, v = item.split("=", 1)
            pauses[k.strip()] = float(v)
        prompts: Dict[str, str] = {}
        for item in args.prompt:
            k, v = item.split("=", 1)
            prompts[k.strip()] = v.strip()
        summary = run_veo_loop(
            args.char_dir,
            clips=clip_list,
            model=args.model,
            fps=args.fps,
            dry_run=args.dry_run,
            key_file=args.key_file,
            pause_overrides=pauses,
            spec_path=args.spec,
            stage_height=args.stage_height,
            prompt_overrides=prompts,
        )
        print(json.dumps(summary, indent=2))
        if not args.dry_run:
            ok, errs, _ = inspect_rig_stats(args.char_dir)
            if not ok:
                for e in errs:
                    print(f"FAIL: {e}", file=sys.stderr)
                return 1
        return 0

    if args.cmd == "validate":
        rc = 0
        for d in args.dirs:
            ok, errs, st = inspect_rig_stats(d)
            disk_kb = st["total_disk_bytes"] / 1024.0  # type: ignore[operator]
            ram_kb = st["est_active_ram_bytes"] / 1024.0  # type: ignore[operator]
            frames_str = ", ".join(
                f"{k}:{v['frames']}f({v['disk_kb']}KB)" for k, v in st["clips"].items()  # type: ignore[union-attr]
            )
            if ok:
                print(f"OK   {d.name:10s}: {disk_kb:6.1f} KB disk, {ram_kb:7.1f} KB active RAM | {frames_str}")
            else:
                rc = 1
                print(f"FAIL {d.name:10s}: {errs}", file=sys.stderr)
        return rc

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
