#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Automated 0 dB multimodal Media QA auditor for Project Quack Sound Packs.

Evaluates installed or staged Sound Pack v2 directories (`pack.toml`) using:
1. Deterministic geometry + DSP checks (resolution >= 1280x800, dHash dedup,
   click-free < 300 counts in first 2 ms, -14 LUFS active loudness, duration).
2. Gemini multimodal Vision QA across all photos in a pack:
   - Subject accuracy, cleanliness (no random tourists/heavy HDR/logo-only/watermarks),
     aesthetic quality, photo distinctness, normalized focal point (`focal_x`, `focal_y`),
     subject horizontal span, and recommended portrait framing (`"cover"` vs `"matte"`).
3. Silent 0 dB Gemini multimodal Audio QA across all takes in a pack:
   - Subject accuracy, cleanliness (no speech/narration/unwanted music/static),
     distinctness across takes, and concise human-readable take variation notes.

Never plays physical speaker audio (strictly 0 dB) and never logs API keys.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import math
import os
import re
import struct
import subprocess
import sys
import tempfile
import tomllib
import urllib.error
import urllib.request
import wave
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from typing import Any

from PIL import Image, ImageDraw, ImageOps

DEFAULT_GEMINI_MODEL = os.environ.get("QUACK_MEDIA_QA_MODEL", "gemini-3.8-flash")
GEMINI_BASE_URL = "https://generativelanguage.googleapis.com/v1beta/models"

VISION_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "best_photo_index": {"type": "INTEGER"},
        "photos": {
            "type": "ARRAY",
            "items": {
                "type": "OBJECT",
                "properties": {
                    "index": {"type": "INTEGER"},
                    "verdict": {"type": "STRING", "enum": ["pass", "warn", "reject"]},
                    "subject_match": {"type": "INTEGER"},
                    "cleanliness": {"type": "INTEGER"},
                    "aesthetic_quality": {"type": "INTEGER"},
                    "family_safe": {"type": "BOOLEAN"},
                    "focal_x": {"type": "NUMBER"},
                    "focal_y": {"type": "NUMBER"},
                    "subject_width_fraction": {"type": "NUMBER"},
                    "portrait_mode": {"type": "STRING", "enum": ["cover", "matte"]},
                    "variant_label": {"type": "STRING"},
                    "caption": {"type": "STRING"},
                    "issues": {"type": "ARRAY", "items": {"type": "STRING"}},
                },
                "required": [
                    "index",
                    "verdict",
                    "subject_match",
                    "cleanliness",
                    "aesthetic_quality",
                    "family_safe",
                    "focal_x",
                    "focal_y",
                    "subject_width_fraction",
                    "portrait_mode",
                    "variant_label",
                    "caption",
                    "issues",
                ],
            },
        },
    },
    "required": ["best_photo_index", "photos"],
}

AUDIO_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "best_take_index": {"type": "INTEGER"},
        "takes": {
            "type": "ARRAY",
            "items": {
                "type": "OBJECT",
                "properties": {
                    "index": {"type": "INTEGER"},
                    "verdict": {"type": "STRING", "enum": ["pass", "warn", "reject"]},
                    "subject_match": {"type": "INTEGER"},
                    "cleanliness": {"type": "INTEGER"},
                    "distinct": {"type": "BOOLEAN"},
                    "variation_note": {"type": "STRING"},
                    "issues": {"type": "ARRAY", "items": {"type": "STRING"}},
                },
                "required": [
                    "index",
                    "verdict",
                    "subject_match",
                    "cleanliness",
                    "distinct",
                    "variation_note",
                    "issues",
                ],
            },
        },
    },
    "required": ["best_take_index", "takes"],
}


def _mime_for_path(path: Path) -> str:
    ext = path.suffix.lower()
    return {
        ".webp": "image/webp",
        ".jpg": "image/jpeg",
        ".jpeg": "image/jpeg",
        ".png": "image/png",
        ".ogg": "audio/ogg",
        ".oga": "audio/ogg",
        ".opus": "audio/ogg",
        ".wav": "audio/wav",
        ".mp3": "audio/mpeg",
        ".flac": "audio/flac",
    }.get(ext, "application/octet-stream")


def _encode_inline_image(path: Path, max_dim: int = 768) -> tuple[str, str]:
    """Encode an image compactly as JPEG for fast multimodal Vision QA."""
    with Image.open(path) as im:
        im = ImageOps.exif_transpose(im).convert("RGB")
        if max(im.size) > max_dim:
            im.thumbnail((max_dim, max_dim), Image.Resampling.LANCZOS)
        buf = io.BytesIO()
        im.save(buf, format="JPEG", quality=82)
        return "image/jpeg", base64.b64encode(buf.getvalue()).decode("ascii")


def _encode_inline_audio(path: Path) -> tuple[str, str]:
    raw = path.read_bytes()
    mime = _mime_for_path(path)
    # Gemini inline audio accepts audio/ogg, audio/wav, audio/mp3; transcode exotic formats if needed.
    if mime == "audio/ogg":
        # Some Gemini endpoints prefer WAV/MP3 over Opus-in-Ogg; convert compactly to 16 kHz mono WAV
        # (~150 KB for 4.8 s) so multimodal audio understanding is 100% deterministic across models.
        with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
            wav_tmp = Path(tf.name)
        try:
            subprocess.run(
                [
                    "ffmpeg",
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    str(path),
                    "-ac",
                    "1",
                    "-ar",
                    "16000",
                    "-c:a",
                    "pcm_s16le",
                    str(wav_tmp),
                ],
                capture_output=True,
                check=True,
            )
            return "audio/wav", base64.b64encode(wav_tmp.read_bytes()).decode("ascii")
        finally:
            if wav_tmp.exists():
                wav_tmp.unlink()
    return mime, base64.b64encode(raw).decode("ascii")


def _gemini_generate_json(
    api_key: str,
    model: str,
    parts: list[dict[str, Any]],
    schema: dict[str, Any],
    cache_dir: Path | None = None,
    cache_key: str | None = None,
    timeout: int = 90,
    retries: int = 3,
) -> dict[str, Any]:
    cache_path = None
    if cache_dir is not None and cache_key:
        prompt_text = "\n".join(str(p.get("text") or "") for p in parts if "text" in p)
        schema_json = json.dumps(schema, sort_keys=True, separators=(",", ":"))
        h = hashlib.sha256(
            f"{model}:{cache_key}:{prompt_text}:{schema_json}".encode("utf-8")
        ).hexdigest()
        cache_path = cache_dir / "qa-llm" / h[:2] / f"{h}.json"
        if cache_path.is_file():
            try:
                return json.loads(cache_path.read_text(encoding="utf-8"))
            except Exception:
                pass

    url = f"{GEMINI_BASE_URL}/{model}:generateContent"
    payload = {
        "contents": [{"role": "user", "parts": parts}],
        "safetySettings": [
            {"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_LOW_AND_ABOVE"},
            {"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_LOW_AND_ABOVE"},
            {"category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_LOW_AND_ABOVE"},
            {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "BLOCK_LOW_AND_ABOVE"},
            {"category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "BLOCK_LOW_AND_ABOVE"},
        ],
        "generationConfig": {
            "temperature": 0.0,
            "responseMimeType": "application/json",
            "responseSchema": schema,
        },
    }
    body = json.dumps(payload).encode("utf-8")
    last_err: Exception | None = None
    for attempt in range(retries):
        req = urllib.request.Request(
            url,
            data=body,
            headers={
                "Content-Type": "application/json",
                "x-goog-api-key": api_key,
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = json.loads(resp.read().decode("utf-8"))
            cand = (raw.get("candidates") or [{}])[0]
            text = "".join(
                str(p.get("text") or "")
                for p in (cand.get("content") or {}).get("parts", [])
            )
            parsed = json.loads(text)
            if cache_path is not None:
                cache_path.parent.mkdir(parents=True, exist_ok=True)
                tmp = cache_path.with_suffix(".tmp")
                tmp.write_text(json.dumps(parsed, indent=2), encoding="utf-8")
                tmp.replace(cache_path)
            return parsed
        except urllib.error.HTTPError as e:
            # Never echo raw provider headers or body text (even in `error.status` or `x-request-id`);
            # only surface a static allowlist of canonical Google RPC status identifiers.
            _SAFE_RPC_STATUS = frozenset(
                {
                    "INVALID_ARGUMENT",
                    "FAILED_PRECONDITION",
                    "OUT_OF_RANGE",
                    "UNAUTHENTICATED",
                    "PERMISSION_DENIED",
                    "NOT_FOUND",
                    "ABORTED",
                    "ALREADY_EXISTS",
                    "RESOURCE_EXHAUSTED",
                    "CANCELLED",
                    "INTERNAL",
                    "UNAVAILABLE",
                    "DEADLINE_EXCEEDED",
                }
            )
            safe_status = ""
            try:
                parsed_err = json.loads(e.read().decode("utf-8", errors="replace"))
                raw_st = str((parsed_err.get("error") or {}).get("status") or "").strip().upper()
                if raw_st in _SAFE_RPC_STATUS:
                    safe_status = f" ({raw_st})"
            except Exception:
                pass
            last_err = RuntimeError(f"Gemini HTTP {e.code}{safe_status}")
            if e.code in (429, 500, 502, 503, 504) and attempt + 1 < retries:
                import time

                time.sleep(2.0 * (attempt + 1))
                continue
            raise last_err from None
        except Exception as e:
            last_err = e
            if attempt + 1 < retries:
                import time

                time.sleep(1.5 * (attempt + 1))
                continue
            raise
    raise RuntimeError(f"Gemini QA failed: {last_err}")


def compute_dhash(img: Image.Image) -> int:
    gray = img.convert("L").resize((9, 8), Image.Resampling.BILINEAR)
    px = list(gray.getdata())
    bits = 0
    for y in range(8):
        row = y * 9
        for x in range(8):
            bits = (bits << 1) | (1 if px[row + x] > px[row + x + 1] else 0)
    return bits


def analyze_audio_dsp(path: Path) -> dict[str, Any]:
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
        wav_tmp = Path(tf.name)
    try:
        subprocess.run(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-i",
                str(path),
                "-ac",
                "1",
                "-ar",
                "48000",
                "-c:a",
                "pcm_s16le",
                str(wav_tmp),
            ],
            capture_output=True,
            check=True,
        )
        with wave.open(str(wav_tmp), "rb") as wf:
            n = wf.getnframes()
            pcm = wf.readframes(n)
    finally:
        if wav_tmp.exists():
            wav_tmp.unlink()

    sr = 48000
    if n == 0:
        return {
            "duration_ms": 0,
            "first_2ms_peak": 0,
            "peak": 0,
            "rms_dbfs": -120.0,
            "dsp_ok": False,
            "dsp_issues": ["empty audio"],
        }
    samples = struct.unpack(f"<{n}h", pcm[: n * 2])
    first_2ms_peak = max(abs(s) for s in samples[: min(n, int(sr * 0.002))])
    peak = max(abs(s) for s in samples)
    rms = math.sqrt(sum(s * s for s in samples) / n)
    rms_dbfs = round(20.0 * math.log10(rms / 32768.0), 2) if rms > 0 else -120.0
    duration_ms = int(round(n * 1000.0 / sr))
    hop = max(1, sr // 20)
    active_frames = 0
    total_frames = 0
    for i in range(0, n, hop):
        chunk = samples[i : i + hop]
        if len(chunk) < hop // 2:
            continue
        total_frames += 1
        if math.sqrt(sum(s * s for s in chunk) / len(chunk)) >= 412.0:
            active_frames += 1
    active_ratio = round(active_frames / total_frames, 3) if total_frames > 0 else 0.0
    issues: list[str] = []
    if first_2ms_peak >= 300:
        issues.append(f"start click ({first_2ms_peak} counts >= 300)")
    if duration_ms < 650 or duration_ms > 4580:
        issues.append(f"duration outside Nest-grade 0.65-4.58s range ({duration_ms} ms)")
    if active_ratio < 0.35:
        issues.append(f"too much silence (active_ratio={active_ratio:.2f} < 0.35)")
    if peak < 1800 or rms_dbfs < -42.0:
        issues.append(f"too quiet (peak={peak}, rms={rms_dbfs} dBFS)")
    if peak > 31800:
        issues.append(f"hard peak clipping (peak={peak} > 31800)")
    return {
        "duration_ms": duration_ms,
        "first_2ms_peak": first_2ms_peak,
        "peak": peak,
        "rms_dbfs": rms_dbfs,
        "active_ratio": active_ratio,
        "dsp_ok": not issues,
        "dsp_issues": issues,
    }


def judge_pack_photos(
    subject_en: str,
    category: str,
    photo_paths: list[Path],
    api_key: str,
    model: str = DEFAULT_GEMINI_MODEL,
    cache_dir: Path | None = None,
) -> dict[str, Any]:
    if not photo_paths:
        return {"best_photo_index": 0, "photos": []}

    low_subj = subject_en.lower()
    is_fictional = category in ("dinosaurs", "mythical", "fantasy") or any(
        kw in low_subj
        for kw in ("dragon", "unicorn", "dinosaur", "t-rex", "phoenix", "yeti", "alien", "ghost", "monster", "lightsaber")
    )
    style_rule = (
        "Photorealistic cinematic photography or hyper-realistic natural renders are strongly preferred "
        "even for fictional/extinct subjects. IMMEDIATELY REJECT flat cartoons, sketches, black-and-white "
        "engravings, labeled diagrams, sterile white studio cutouts, text overlays, or watermarks."
        if is_fictional
        else "Rich, realistic full-bleed color photographs in natural real-world environments are REQUIRED. "
        "Kids must recognize ONE WHOLE, INTACT, HEALTHY subject at a single glance. IMMEDIATELY REJECT: "
        "black-and-white engravings or sketches, labeled diagrams, sterile white/plain-gray studio cutouts "
        "or drab flat product shots, cartoons/illustrations, disassembled or exploded parts (e.g. a trumpet "
        "taken apart on a towel), injured/distressed animals (e.g. porcupine quills in face, cones, blood), "
        "wrong lookalike machines (e.g. lawnmower instead of tractor) or wrong places, brand-logo-only close-ups, "
        "random tourists/people/players dominating the shot, heavy HDR halos, text overlays, watermarks, or cluttered rooms."
    )
    prompt = (
        f"You are a strict visual quality judge for a family countertop smart display "
        f"(1280x800 landscape AND 800x1280 portrait).\n"
        f"Subject: '{subject_en}' (category: '{category}').\n"
        f"{style_rule}\n"
        f"Below are {len(photo_paths)} candidate images numbered 1..{len(photo_paths)}.\n"
        "For EACH image, return:\n"
        "- index (1-based)\n"
        "- verdict: 'pass' (great, iconic, clean), 'warn' (usable but imperfect), or 'reject' "
        "(weird, distracting person, wrong subject, logo-only, bad crop, ugly HDR, text/watermark, blurry)\n"
        "- subject_match (1..5): 5 = unmistakable iconic hero of the subject\n"
        "- cleanliness (1..5): 5 = clean, calm, zero distracting people/clutter/artifacts\n"
        "- aesthetic_quality (1..5): 5 = crisp editorial wildlife/photography quality\n"
        "- family_safe (bool): true ONLY if 100% appropriate for young children (false for violence, blood, weapons, scary horror, injury, or adult content)\n"
        "- focal_x (0.0..1.0) and focal_y (0.0..1.0): normalized center of the subject's hero/face\n"
        "- subject_width_fraction (0.0..1.0): horizontal span occupied by the main subject\n"
        "- portrait_mode: 'cover' if a centered 39% vertical strip around focal_x frames the subject "
        "cleanly on an 800x1280 portrait screen without chopping essential parts; 'matte' if the "
        "subject is wide/panoramic (e.g. airplane, train, whale, grand piano, fire truck) and needs "
        "full-width framing over an ambient blurred matte in portrait.\n"
        "- variant_label: short 1-3 word specific breed, species, or subtype name ONLY when clearly "
        "identifiable in the photo and more specific than the general subject (e.g. 'Golden Retriever', "
        "'Border Collie', 'Mallard Duck', 'Barn Owl', 'Grand Piano', 'African Elephant', 'Steam Train', "
        "'Acoustic Guitar'), or empty string '' when generic (e.g. rain, thunder, doorbell) or when "
        "every photo shows the same generic subject without a distinct breed/subtype\n"
        "- caption: concise 3-6 word description of what the image actually depicts\n"
        "- issues: list of concrete defects (empty array if clean)\n"
        "Also set best_photo_index (1-based) to the single strongest photo (or 0 if all are rejected)."
    )

    parts: list[dict[str, Any]] = [{"text": prompt}]
    hashes: list[str] = [subject_en, category]
    for idx, p in enumerate(photo_paths, start=1):
        mime, b64 = _encode_inline_image(p)
        hashes.append(hashlib.sha256(p.read_bytes()).hexdigest()[:16])
        parts.append({"text": f"Photo {idx} ({p.name}):"})
        parts.append({"inline_data": {"mime_type": mime, "data": b64}})

    res = _gemini_generate_json(
        api_key=api_key,
        model=model,
        parts=parts,
        schema=VISION_RESPONSE_SCHEMA,
        cache_dir=cache_dir,
        cache_key="vision_v5:" + "|".join(hashes),
    )

    # Enforce deterministic strictness rules on top of model ratings.
    for item in res.get("photos", []):
        item["subject_width_fraction"] = max(
            0.05, min(1.0, float(item.get("subject_width_fraction", 0.5)))
        )
        if item["subject_width_fraction"] >= 0.55 and item.get("portrait_mode") == "cover":
            item["portrait_mode"] = "matte"
        if (
            not bool(item.get("family_safe", True))
            or int(item.get("subject_match", 0)) < 4
            or int(item.get("cleanliness", 0)) < 3
            or int(item.get("aesthetic_quality", 0)) < 3
        ):
            item["verdict"] = "reject"
    return res


def judge_pack_audio(
    subject_en: str,
    category: str,
    audio_paths: list[Path],
    api_key: str,
    model: str = DEFAULT_GEMINI_MODEL,
    cache_dir: Path | None = None,
) -> dict[str, Any]:
    if not audio_paths:
        return {"best_take_index": 0, "takes": []}

    prompt = (
        f"You are a strict audio quality judge for a family countertop smart display.\n"
        f"Subject: '{subject_en}' (category: '{category}').\n"
        f"Below are {len(audio_paths)} short audio clips numbered 1..{len(audio_paths)}.\n"
        "Listen carefully to EACH clip and return:\n"
        "- index (1-based)\n"
        "- verdict: 'pass' (clear, authentic, unmistakable subject), 'warn' (recognizable but noisy/weak), "
        "or 'reject' (wrong subject, human talking/narration, ANY drums/percussion/background music/singing on non-instrument packs, harsh static/clipping, or mostly silence)\n"
        "- subject_match (1..5): 5 = unmistakable, classic sound of the subject\n"
        "- cleanliness (1..5): 5 = clean isolated recording, zero music/drums/human narration/distortion\n"
        "- distinct (bool): true if this take sounds meaningfully distinct from earlier takes in this pack\n"
        "- variation_note: short 3-6 word description of what the clip actually sounds like\n"
        "- issues: list of concrete defects (empty array if clean)\n"
        "Also set best_take_index (1-based) to the single best take (or 0 if all are rejected)."
    )

    parts: list[dict[str, Any]] = [{"text": prompt}]
    hashes: list[str] = [subject_en, category]
    for idx, p in enumerate(audio_paths, start=1):
        mime, b64 = _encode_inline_audio(p)
        hashes.append(hashlib.sha256(p.read_bytes()).hexdigest()[:16])
        parts.append({"text": f"Take {idx} ({p.name}):"})
        parts.append({"inline_data": {"mime_type": mime, "data": b64}})

    res = _gemini_generate_json(
        api_key=api_key,
        model=model,
        parts=parts,
        schema=AUDIO_RESPONSE_SCHEMA,
        cache_dir=cache_dir,
        cache_key="audio:" + "|".join(hashes),
    )
    for item in res.get("takes", []):
        if int(item.get("subject_match", 0)) < 4 or int(item.get("cleanliness", 0)) < 3:
            item["verdict"] = "reject"
    return res


def focal_coordinates(value: Any, fallback: tuple[float, float]) -> tuple[float, float]:
    if not isinstance(value, (tuple, list)) or len(value) != 2:
        return fallback
    x, y = value

    def coordinate(point: Any, default: float) -> float:
        if type(point) in (float, int) and math.isfinite(float(point)):
            return max(0.0, min(1.0, float(point)))
        return default

    return coordinate(x, fallback[0]), coordinate(y, fallback[1])


def _parse_strict_qa_index(raw_idx: Any) -> int | None:
    """Accept only exact positive integers (never bools, floats, None, or oversized/non-integer strings)."""
    if isinstance(raw_idx, bool) or raw_idx is None:
        return None
    if isinstance(raw_idx, int):
        return raw_idx if 1 <= raw_idx <= 999_999 else None
    if isinstance(raw_idx, str):
        s = raw_idx.strip()
        if re.fullmatch(r"[1-9]\d{0,5}", s):
            return int(s)
    return None


def _index_audit_verdicts(items: Any) -> tuple[dict[int, dict[str, Any]], set[int]]:
    """Index 1-based QA verdicts strictly, tracking duplicate integer indices and ignoring malformed entries."""
    by_idx: dict[int, dict[str, Any]] = {}
    dup_indices: set[int] = set()
    if not isinstance(items, list):
        return by_idx, dup_indices
    for item in items:
        if not isinstance(item, dict):
            continue
        idx = _parse_strict_qa_index(item.get("index"))
        if idx is None:
            continue
        if idx in by_idx:
            dup_indices.add(idx)
        else:
            by_idx[idx] = item
    return by_idx, dup_indices


def audit_pack_dir(
    pack_dir: Path,
    api_key: str | None = None,
    model: str = DEFAULT_GEMINI_MODEL,
    cache_dir: Path | None = None,
    skip_vision: bool = False,
    skip_audio: bool = False,
) -> dict[str, Any]:
    manifest_path = pack_dir / "pack.toml"
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    cid = str(manifest.get("canonical_id") or manifest.get("id") or pack_dir.name)
    category = str(manifest.get("category") or "general")
    titles = manifest.get("titles") or {}
    subject_en = str(titles.get("en") or manifest.get("title") or cid.replace("_", " "))

    pack_focal = focal_coordinates(manifest.get("focal"), (0.5, 0.25))
    raw_photos = manifest.get("photos") or manifest.get("images") or []
    photo_paths: list[Path] = []
    photo_det: list[dict[str, Any]] = []
    missing_photos: list[dict[str, Any]] = []
    dhashes: list[int] = []
    for ph in raw_photos:
        rel = str(ph.get("file") or ph.get("path") or "")
        p = pack_dir / rel
        if not rel or not p.is_file():
            missing_photos.append(
                {
                    "file": rel or "<missing>",
                    "width": 0,
                    "height": 0,
                    "bytes": 0,
                    "det_issues": [f"missing photo file on disk: {rel or '<empty>'}"],
                    "focal": pack_focal,
                }
            )
            continue
        photo_paths.append(p)
        with Image.open(p) as im:
            im_rgb = ImageOps.exif_transpose(im).convert("RGB")
            w, h = im_rgb.size
            dh = compute_dhash(im_rgb)
            dup = any((dh ^ prev).bit_count() <= 8 for prev in dhashes)
            dhashes.append(dh)
        det_issues = []
        if w < 1280 or h < 800:
            det_issues.append(f"small ({w}x{h})")
        if dup:
            det_issues.append("near-duplicate dHash")
        photo_det.append(
            {
                "file": rel,
                "width": w,
                "height": h,
                "bytes": p.stat().st_size,
                "det_issues": det_issues,
                "focal": focal_coordinates((ph.get("focal_x"), ph.get("focal_y")), pack_focal),
            }
        )

    raw_takes = manifest.get("takes") or []
    audio_paths: list[Path] = []
    audio_det: list[dict[str, Any]] = []
    missing_takes: list[dict[str, Any]] = []
    for tk in raw_takes:
        rel = str(tk.get("file") or tk.get("path") or "")
        p = pack_dir / rel
        if not rel or not p.is_file():
            missing_takes.append(
                {
                    "file": rel or "<missing>",
                    "duration_ms": 0,
                    "first_2ms_peak": 0,
                    "peak": 0,
                    "rms_dbfs": -120.0,
                    "active_ratio": 0.0,
                    "dsp_ok": False,
                    "dsp_issues": [f"missing audio take file on disk: {rel or '<empty>'}"],
                    "bytes": 0,
                }
            )
            continue
        audio_paths.append(p)
        dsp = analyze_audio_dsp(p)
        dsp["file"] = rel
        dsp["bytes"] = p.stat().st_size
        audio_det.append(dsp)

    vision_res: dict[str, Any] = {"best_photo_index": 1 if photo_paths else 0, "photos": []}
    if api_key and not skip_vision and photo_paths:
        vision_res = judge_pack_photos(
            subject_en=subject_en,
            category=category,
            photo_paths=photo_paths,
            api_key=api_key,
            model=model,
            cache_dir=cache_dir,
        )

    audio_res: dict[str, Any] = {"best_take_index": 1 if audio_paths else 0, "takes": []}
    if api_key and not skip_audio and audio_paths:
        audio_res = judge_pack_audio(
            subject_en=subject_en,
            category=category,
            audio_paths=audio_paths,
            api_key=api_key,
            model=model,
            cache_dir=cache_dir,
        )

    merged_photos: list[dict[str, Any]] = []
    vision_qa_ran = bool(api_key and not skip_vision)
    v_by_idx, dup_v_indices = _index_audit_verdicts(vision_res.get("photos"))
    for idx, det in enumerate(photo_det, start=1):
        v = v_by_idx.get(idx)
        issues = list(det["det_issues"])
        if not vision_qa_ran:
            verdict = "pass" if not det["det_issues"] else "reject"
            v = v or {}
        elif idx in dup_v_indices:
            verdict = "reject"
            issues.append("duplicate semantic QA verdict index")
            v = v or {}
        elif v is None:
            verdict = "reject"
            issues.append("missing semantic QA verdict")
            v = {}
        else:
            raw_v = str(v.get("verdict") or "").strip().lower()
            if raw_v not in ("pass", "warn", "reject"):
                verdict = "reject"
                issues.append(f"invalid semantic QA verdict: {raw_v or '<empty>'}")
            else:
                verdict = raw_v
            issues.extend(list(v.get("issues") or []))
            if det["det_issues"] and verdict == "pass":
                verdict = "warn"
        fx, fy = focal_coordinates((v.get("focal_x"), v.get("focal_y")), det["focal"])
        merged_photos.append(
            {
                "index": idx,
                **det,
                "verdict": verdict,
                "subject_match": v.get("subject_match"),
                "cleanliness": v.get("cleanliness"),
                "aesthetic_quality": v.get("aesthetic_quality"),
                "focal": [fx, fy],
                "focal_x": fx,
                "focal_y": fy,
                "subject_width_fraction": v.get("subject_width_fraction", 0.5),
                "portrait_mode": v.get("portrait_mode", "cover"),
                "variant_label": str(v.get("variant_label", "")).strip(),
                "caption": v.get("caption", ""),
                "issues": issues,
            }
        )
    for mp in missing_photos:
        merged_photos.append(
            {
                "index": len(merged_photos) + 1,
                **mp,
                "verdict": "reject",
                "focal_x": mp["focal"][0],
                "focal_y": mp["focal"][1],
                "portrait_mode": "cover",
                "variant_label": "",
                "caption": "",
                "issues": list(mp["det_issues"]),
            }
        )
    if not merged_photos:
        merged_photos.append(
            {
                "index": 1,
                "file": "<none>",
                "width": 0,
                "height": 0,
                "bytes": 0,
                "det_issues": ["pack has zero photos"],
                "verdict": "reject",
                "focal": pack_focal,
                "focal_x": pack_focal[0],
                "focal_y": pack_focal[1],
                "portrait_mode": "cover",
                "variant_label": "",
                "caption": "",
                "issues": ["pack has zero photos"],
            }
        )

    merged_takes: list[dict[str, Any]] = []
    audio_qa_ran = bool(api_key and not skip_audio)
    a_by_idx, dup_a_indices = _index_audit_verdicts(audio_res.get("takes"))
    for idx, det in enumerate(audio_det, start=1):
        a = a_by_idx.get(idx)
        issues = list(det["dsp_issues"])
        if not audio_qa_ran:
            verdict = "pass" if det["dsp_ok"] else "reject"
            a = a or {}
        elif idx in dup_a_indices:
            verdict = "reject"
            issues.append("duplicate semantic QA verdict index")
            a = a or {}
        elif a is None:
            verdict = "reject"
            issues.append("missing semantic QA verdict")
            a = {}
        else:
            raw_v = str(a.get("verdict") or "").strip().lower()
            if raw_v not in ("pass", "warn", "reject"):
                verdict = "reject"
                issues.append(f"invalid semantic QA verdict: {raw_v or '<empty>'}")
            else:
                verdict = raw_v
            issues.extend(list(a.get("issues") or []))
        if not det["dsp_ok"]:
            verdict = "reject"
        merged_takes.append(
            {
                "index": idx,
                **det,
                "verdict": verdict,
                "subject_match": a.get("subject_match"),
                "cleanliness": a.get("cleanliness"),
                "distinct": a.get("distinct", True),
                "variation_note": a.get("variation_note", ""),
                "issues": issues,
            }
        )
    for mt in missing_takes:
        merged_takes.append(
            {
                "index": len(merged_takes) + 1,
                **mt,
                "verdict": "reject",
                "distinct": False,
                "variation_note": "",
                "issues": list(mt["dsp_issues"]),
            }
        )
    if not merged_takes:
        merged_takes.append(
            {
                "index": 1,
                "file": "<none>",
                "duration_ms": 0,
                "first_2ms_peak": 0,
                "peak": 0,
                "rms_dbfs": -120.0,
                "active_ratio": 0.0,
                "dsp_ok": False,
                "dsp_issues": ["pack has zero audio takes"],
                "bytes": 0,
                "verdict": "reject",
                "distinct": False,
                "variation_note": "",
                "issues": ["pack has zero audio takes"],
            }
        )

    return {
        "canonical_id": cid,
        "subject_en": subject_en,
        "category": category,
        "pack_dir": str(pack_dir),
        "focal": merged_photos[0]["focal"] if merged_photos else pack_focal,
        "best_photo_index": vision_res.get("best_photo_index", 1),
        "best_take_index": audio_res.get("best_take_index", 1),
        "photos": merged_photos,
        "takes": merged_takes,
    }


def build_flagged_contact_sheet(
    reports: list[dict[str, Any]], out_path: Path, include_all: bool = False
) -> int:
    """Render a side-by-side landscape + portrait-slice visual sheet for flagged photos."""
    rows: list[tuple[str, Path, dict[str, Any]]] = []
    for rep in reports:
        pdir = Path(rep["pack_dir"])
        for ph in rep["photos"]:
            if include_all or ph["verdict"] in ("reject", "warn"):
                rows.append((rep["canonical_id"], pdir / ph["file"], ph))
    if not rows:
        return 0

    cols = 2
    cell_w = 520
    cell_h = 220
    nrows = math.ceil(len(rows) / cols)
    sheet = Image.new("RGB", (cols * cell_w, nrows * cell_h), (12, 14, 18))
    draw = ImageDraw.Draw(sheet)

    for i, (cid, path, ph) in enumerate(rows):
        r, c = divmod(i, cols)
        ox, oy = c * cell_w, r * cell_h
        try:
            with Image.open(path) as im:
                rgb = ImageOps.exif_transpose(im).convert("RGB")
                land = rgb.resize((272, 170), Image.Resampling.LANCZOS)
                sheet.paste(land, (ox + 10, oy + 36))

                # Simulate hybrid portrait rendering (800x1280 = 106x170 preview):
                # - "matte": dimmed ambient backdrop + full-width 16:10 hero plate
                # - "cover": focal-x panned 39% vertical crop
                w, h = rgb.size
                pmode = str(ph.get("portrait_mode", "cover"))
                fx_norm = max(0.05, min(0.95, float(ph.get("focal_x", 0.5))))
                if pmode == "matte":
                    from PIL import ImageEnhance, ImageFilter
                    slice_w = int(round(w * 0.39))
                    bg_left = max(0, min(w - slice_w, int(round(fx_norm * w - slice_w / 2))))
                    port = rgb.crop((bg_left, 0, bg_left + slice_w, h)).resize(
                        (106, 170), Image.Resampling.LANCZOS
                    )
                    port = ImageEnhance.Brightness(port.filter(ImageFilter.GaussianBlur(4))).enhance(0.28)
                    hero = rgb.resize((106, 66), Image.Resampling.LANCZOS)
                    port.paste(hero, (0, (170 - 66) // 2))
                else:
                    slice_w = int(round(w * 0.39))
                    left = max(0, min(w - slice_w, int(round(fx_norm * w - slice_w / 2))))
                    port = rgb.crop((left, 0, left + slice_w, h)).resize(
                        (106, 170), Image.Resampling.LANCZOS
                    )
                sheet.paste(port, (ox + 292, oy + 36))

                fx = int(round(ox + 10 + float(ph.get("focal_x", 0.5)) * 272))
                fy = int(round(oy + 36 + float(ph.get("focal_y", 0.25)) * 170))
                draw.ellipse((fx - 6, fy - 6, fx + 6, fy + 6), outline=(74, 222, 128), width=2)
        except Exception:
            pass

        color = (239, 68, 68) if ph["verdict"] == "reject" else (245, 158, 11)
        if ph["verdict"] == "pass":
            color = (34, 197, 94)
        draw.rectangle((ox + 2, oy + 2, ox + cell_w - 3, oy + cell_h - 3), outline=color, width=2)
        header = (
            f"{cid} #{ph['index']} [{ph['verdict'].upper()}] "
            f"m={ph.get('subject_match')} c={ph.get('cleanliness')} "
            f"a={ph.get('aesthetic_quality')} p={ph.get('portrait_mode')}"
        )
        draw.text((ox + 10, oy + 8), header[:68], fill=color)
        issue_txt = "; ".join(ph.get("issues") or [ph.get("caption", "")])
        # Wrap short note into right column
        tx = ox + 406
        ty = oy + 40
        words = issue_txt.split()
        line = ""
        for wd in words:
            if len(line) + len(wd) + 1 > 16:
                draw.text((tx, ty), line, fill=(220, 225, 232))
                ty += 15
                line = wd
                if ty > oy + cell_h - 20:
                    break
            else:
                line = f"{line} {wd}".strip()
        if line and ty <= oy + cell_h - 20:
            draw.text((tx, ty), line, fill=(220, 225, 232))

    out_path.parent.mkdir(parents=True, exist_ok=True)
    sheet.save(out_path)
    return len(rows)


def main() -> int:
    ap = argparse.ArgumentParser(description="0 dB multimodal Sound Pack QA auditor")
    ap.add_argument("--packs-dir", type=Path, required=True, help="Directory containing <id>/pack.toml")
    ap.add_argument("--out", type=Path, required=True, help="Output JSON report path")
    ap.add_argument("--contact-sheet", type=Path, default=None, help="Optional PNG sheet of flagged photos")
    ap.add_argument("--include-all", action="store_true", help="Include passing photos in contact sheet too")
    ap.add_argument("--cache-dir", type=Path, default=Path("/tmp/quack-sounds-audit/cache"))
    ap.add_argument("--model", default=DEFAULT_GEMINI_MODEL)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--only", nargs="*", default=None, help="Audit only specific canonical IDs")
    ap.add_argument("--skip-vision", action="store_true")
    ap.add_argument("--skip-audio", action="store_true")
    args = ap.parse_args()

    api_key = os.environ.get("GEMINI_API_KEY", "").strip() or None
    if not api_key and not (args.skip_vision and args.skip_audio):
        print("ERROR: GEMINI_API_KEY is required unless --skip-vision --skip-audio", file=sys.stderr)
        return 2

    pack_dirs = sorted(p.parent for p in args.packs_dir.glob("*/pack.toml"))
    if args.only:
        want = set(args.only)
        pack_dirs = [d for d in pack_dirs if d.name in want]
    if not pack_dirs:
        print(f"No packs found under {args.packs_dir}", file=sys.stderr)
        return 1

    reports: list[dict[str, Any]] = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futs = {
            pool.submit(
                audit_pack_dir,
                d,
                api_key,
                args.model,
                args.cache_dir,
                args.skip_vision,
                args.skip_audio,
            ): d
            for d in pack_dirs
        }
        for fut in as_completed(futs):
            d = futs[fut]
            try:
                reports.append(fut.result())
            except Exception as e:
                reports.append(
                    {
                        "canonical_id": d.name,
                        "pack_dir": str(d),
                        "error": str(e),
                        "photos": [],
                        "takes": [],
                    }
                )
    reports.sort(key=lambda r: r["canonical_id"])

    photo_counts = {"pass": 0, "warn": 0, "reject": 0}
    audio_counts = {"pass": 0, "warn": 0, "reject": 0}
    portrait_matte = 0
    portrait_cover = 0
    for rep in reports:
        for ph in rep.get("photos", []):
            photo_counts[ph["verdict"]] = photo_counts.get(ph["verdict"], 0) + 1
            if ph.get("portrait_mode") == "matte":
                portrait_matte += 1
            else:
                portrait_cover += 1
        for tk in rep.get("takes", []):
            audio_counts[tk["verdict"]] = audio_counts.get(tk["verdict"], 0) + 1

    error_count = sum(1 for rep in reports if rep.get("error"))
    summary = {
        "model": args.model,
        "packs_audited": len(reports),
        "errors": error_count,
        "photos": photo_counts,
        "takes": audio_counts,
        "portrait_modes": {"cover": portrait_cover, "matte": portrait_matte},
        "packs": reports,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")

    sheet_count = 0
    if args.contact_sheet is not None:
        sheet_count = build_flagged_contact_sheet(
            reports, args.contact_sheet, include_all=args.include_all
        )

    print(
        json.dumps(
            {
                "packs_audited": len(reports),
                "errors": error_count,
                "photos": photo_counts,
                "takes": audio_counts,
                "portrait_modes": {"cover": portrait_cover, "matte": portrait_matte},
                "flagged_sheet_items": sheet_count,
                "report": str(args.out),
            },
            indent=2,
        )
    )
    rejected_total = photo_counts.get("reject", 0) + audio_counts.get("reject", 0)
    return 1 if (error_count > 0 or rejected_total > 0) else 0


if __name__ == "__main__":
    raise SystemExit(main())
