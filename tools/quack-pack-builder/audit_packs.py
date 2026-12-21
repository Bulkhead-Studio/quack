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
import cmath
import collections
import hashlib
import io
import json
import math
import os
import random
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

from sound_source import spoken_recording

try:
    from PIL import Image, ImageDraw, ImageOps
except ImportError:  # pragma: no cover - optional for audio-only & --self-test runs
    Image = None  # type: ignore[assignment]
    ImageDraw = None  # type: ignore[assignment]
    ImageOps = None  # type: ignore[assignment]

DEFAULT_GEMINI_MODEL = os.environ.get("QUACK_MEDIA_QA_MODEL", "gemini-3.8-flash")
GEMINI_BASE_URL = "https://generativelanguage.googleapis.com/v1beta/models"

AMBIENT_NOISE_EXEMPT_IDS = frozenset(
    {
        "white_noise",
        "pink_noise",
        "brown_noise",
        "rain",
        "heavy_rain",
        "ocean_waves",
        "waterfall",
        "wind",
        "blizzard",
        "river",
        "babbling_brook",
        "crackling_fire",
        "oscillating_fan",
        "baby_shusher",
        "vacuum_cleaner",
        "dishwasher",
        "washing_machine",
        "kettle",
        "coffee_maker",
        "blender",
        "forest",
        "country_night",
        "volcano",
        "thunder",
        "jet",
        "rocket",
        "airplane",
        "helicopter",
        "chainsaw",
        "lawnmower",
        "drill",
        "saw",
        "fireworks",
    }
)
SUB_BASS_EXEMPT_IDS = frozenset(
    {
        "thunder",
        "volcano",
        "heartbeat",
        "brown_noise",
        "whale",
        "humpback_whale",
        "submarine",
        "rocket",
        "bass_guitar",
        "double_bass",
        "tuba",
        "cello",
        "drums",
        "gong",
        "ship",
        "foghorn",
    }
)
HUMAN_VOCAL_EXEMPT_IDS = frozenset(
    {
        "crying",
        "laughter",
        "applause",
        "sneeze",
        "yawn",
        "snoring",
        "baby_shusher",
        "lullaby",
        "whistle",
        "ghost",
        "witch",
        "zombie",
        "pirate",
        "cheering",
    }
)
MUSIC_TONAL_EXEMPT_IDS = frozenset(
    {
        "lullaby",
        "music_box",
        "doorbell",
        "alarm_clock",
        "cuckoo_clock",
        "church_bell",
        "sleigh_bells",
        "bell",
        "party_horn",
        "ice_cream_truck",
        "telephone",
        "whistle",
        "wind_chimes",
    }
)
# Sci-fi / mythical packs whose authentic sound design legitimately uses synthesized beams/whooshes/tones.
SYNTH_SFX_EXEMPT_IDS = frozenset(
    {
        "spaceship",
        "alien",
        "robot",
        "unicorn",
        "ghost",
        "wizard",
        "fairy",
        "magic",
    }
)
CATEGORY_CONFUSERS: dict[str, tuple[str, ...]] = {
    "animals": (
        "African Elephant trumpeting",
        "Squawking tropical bird",
        "Lion or big cat roaring",
        "Dog barking",
        "Frog or toad croaking",
        "Pig or wild boar grunting",
    ),
    "vehicles": (
        "Rocket launch thruster roar",
        "Car engine accelerating",
        "Diesel train horn",
        "Helicopter rotor blades",
        "Jet airplane flyby",
        "Boat foghorn",
    ),
    "instruments": (
        "Acoustic guitar strumming",
        "Grand piano chords",
        "Brass trumpet fanfare",
        "Violin bowed melody",
        "Drum kit percussion beat",
        "Synthesizer organ drone",
    ),
    "fantasy": (
        "Lion or bear growling",
        "Storm wind howling",
        "Explosion or static burst",
        "Eerie horror synthesizer drone",
        "Cartoon retro sci-fi blip",
        "Human yelling or distorted speech",
    ),
    "nature": (
        "Heavy rain falling",
        "Ocean waves crashing",
        "Thunderclap rumble",
        "Wind howling",
        "Crackling campfire",
        "Flowing river stream",
    ),
    "everyday": (
        "Kitchen blender motor",
        "Running faucet water",
        "Doorbell chime",
        "Alarm clock ringing",
        "Vacuum cleaner hum",
        "Hammer hitting wood",
    ),
}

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

BLIND_AUDIO_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "clips": {
            "type": "ARRAY",
            "items": {
                "type": "OBJECT",
                "properties": {
                    "index": {"type": "INTEGER"},
                    "literal_description": {"type": "STRING"},
                    "unprimed_guesses": {"type": "ARRAY", "items": {"type": "STRING"}},
                    "cleanliness": {"type": "INTEGER"},
                    "distinct": {"type": "BOOLEAN"},
                    "has_human_speech": {"type": "BOOLEAN"},
                    "has_music_or_synth": {"type": "BOOLEAN"},
                    "has_white_noise_static": {"type": "BOOLEAN"},
                    "is_ambiguous_drone": {"type": "BOOLEAN"},
                    "has_harsh_distortion": {"type": "BOOLEAN"},
                    "defects": {"type": "ARRAY", "items": {"type": "STRING"}},
                },
                "required": [
                    "index",
                    "literal_description",
                    "unprimed_guesses",
                    "cleanliness",
                    "distinct",
                    "has_human_speech",
                    "has_music_or_synth",
                    "has_white_noise_static",
                    "is_ambiguous_drone",
                    "has_harsh_distortion",
                    "defects",
                ],
            },
        },
    },
    "required": ["clips"],
}

CHOICE_AUDIO_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "best_take_index": {"type": "INTEGER"},
        "takes": {
            "type": "ARRAY",
            "items": {
                "type": "OBJECT",
                "properties": {
                    "index": {"type": "INTEGER"},
                    "selected_option": {"type": "INTEGER"},
                    "subject_match": {"type": "INTEGER"},
                    "verdict": {"type": "STRING", "enum": ["pass", "warn", "reject"]},
                    "variation_note": {"type": "STRING"},
                    "issues": {"type": "ARRAY", "items": {"type": "STRING"}},
                },
                "required": [
                    "index",
                    "selected_option",
                    "subject_match",
                    "verdict",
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


def _radix2_fft(x: list[complex]) -> list[complex]:
    n = len(x)
    if n <= 1:
        return x
    even = _radix2_fft(x[0::2])
    odd = _radix2_fft(x[1::2])
    half = n // 2
    out = [0j] * n
    for k in range(half):
        t = cmath.exp(-2j * math.pi * k / n) * odd[k]
        out[k] = even[k] + t
        out[k + half] = even[k] - t
    return out


def _compute_spectral_dsp(samples: tuple[int, ...] | list[int], sr: int) -> dict[str, float]:
    """Compute spectral flatness (SFM), centroid, and 220-8000 Hz 2-inch speaker audibility ratio."""
    # Keep full 48 kHz bandwidth up to 16 kHz (small 2" speakers roll off below ~220 Hz, not above 8 kHz).
    if sr == 48000:
        s_eff = samples[::2]
        eff_sr = 24000
    else:
        s_eff = samples
        eff_sr = sr
    n = len(s_eff)
    win = 512
    if n < win:
        return {
            "spectral_flatness_med": 0.0,
            "spectral_flatness_p90": 0.0,
            "spectral_centroid_hz": 0.0,
            "speaker_band_ratio": 0.0,
        }
    hann = [0.5 * (1.0 - math.cos(2.0 * math.pi * i / (win - 1))) for i in range(win)]
    step = max(win // 2, (n - win) // 20)
    bin_hz = eff_sr / float(win)
    sfms: list[float] = []
    cents: list[float] = []
    spk_e = 0.0
    tot_e = 0.0
    for start in range(0, max(1, n - win + 1), step):
        frame = [(s_eff[start + i] / 32768.0) * hann[i] for i in range(win)]
        rms = math.sqrt(sum(v * v for v in frame) / win)
        if rms < 0.008:
            continue
        spec = _radix2_fft([complex(v, 0.0) for v in frame])[: (win // 2) + 1]
        mags2 = [abs(z) ** 2 for z in spec]
        pv = [mags2[k] + 1e-18 for k in range(1, len(mags2)) if k * bin_hz >= 20.0]
        fv = [k * bin_hz for k in range(1, len(mags2)) if k * bin_hz >= 20.0]
        if not pv:
            continue
        gm = math.exp(sum(math.log(v) for v in pv) / len(pv))
        am = sum(pv) / len(pv)
        sfms.append(gm / am)
        cents.append(sum(f * v for f, v in zip(fv, pv)) / sum(pv))
        for k in range(1, len(mags2)):
            fk = k * bin_hz
            if fk >= 20.0:
                tot_e += mags2[k]
            if 220.0 <= fk <= 16000.0:
                spk_e += mags2[k]
    if not sfms:
        return {
            "spectral_flatness_med": 0.0,
            "spectral_flatness_p90": 0.0,
            "spectral_centroid_hz": 0.0,
            "speaker_band_ratio": 0.0,
        }
    sfms.sort()
    cents.sort()
    return {
        "spectral_flatness_med": round(sfms[len(sfms) // 2], 4),
        "spectral_flatness_p90": round(sfms[min(len(sfms) - 1, int(len(sfms) * 0.9))], 4),
        "spectral_centroid_hz": round(cents[len(cents) // 2], 1),
        "speaker_band_ratio": round(spk_e / max(tot_e, 1e-12), 4),
    }


def analyze_audio_dsp(path: Path, pack_id: str = "") -> dict[str, Any]:
    sr = 48000
    pcm = b""
    pcm16_16k = b""
    used_direct_wav = False
    if path.suffix.lower() == ".wav":
        try:
            with wave.open(str(path), "rb") as wf:
                if wf.getnchannels() == 1 and wf.getsampwidth() == 2 and wf.getframerate() in (16000, 48000):
                    sr = wf.getframerate()
                    pcm = wf.readframes(wf.getnframes())
                    pcm16_16k = pcm if sr == 16000 else pcm[::6]  # approximate only if ffmpeg absent
                    used_direct_wav = True
        except Exception:
            used_direct_wav = False

    if not used_direct_wav:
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
                sr = 48000
                pcm = wf.readframes(wf.getnframes())
        finally:
            if wav_tmp.exists():
                wav_tmp.unlink()

        pcm16_res = subprocess.run(
            [
                "ffmpeg",
                "-v",
                "error",
                "-i",
                str(path),
                "-ac",
                "1",
                "-ar",
                "16000",
                "-f",
                "s16le",
                "-",
            ],
            capture_output=True,
            check=True,
        )
        pcm16_16k = pcm16_res.stdout
    elif sr == 48000:
        # Exact 3:1 integer decimation for mono PCM16 WAV when ffmpeg is bypassed
        s48 = struct.unpack(f"<{len(pcm) // 2}h", pcm)
        pcm16_16k = struct.pack(f"<{len(s48[::3])}h", *s48[::3])

    n = len(pcm) // 2
    pcm16_sha256 = hashlib.sha256(pcm16_16k).hexdigest()
    if n == 0:
        return {
            "pcm16_sha256": pcm16_sha256,
            "duration_ms": 0,
            "first_2ms_peak": 0,
            "peak": 0,
            "rms_dbfs": -120.0,
            "active_ratio": 0.0,
            "env_cv": 0.0,
            "spectral_flatness_med": 0.0,
            "spectral_flatness_p90": 0.0,
            "spectral_centroid_hz": 0.0,
            "speaker_band_ratio": 0.0,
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
    frame_rms: list[float] = []
    for i in range(0, n, hop):
        chunk = samples[i : i + hop]
        if len(chunk) < hop // 2:
            continue
        total_frames += 1
        fr = math.sqrt(sum(s * s for s in chunk) / len(chunk))
        frame_rms.append(fr)
        if fr >= 412.0:
            active_frames += 1
    active_ratio = round(active_frames / total_frames, 3) if total_frames > 0 else 0.0
    if frame_rms:
        mr = sum(frame_rms) / len(frame_rms)
        env_cv = round(math.sqrt(sum((x - mr) ** 2 for x in frame_rms) / len(frame_rms)) / max(mr, 1e-9), 3)
    else:
        env_cv = 0.0
    spec = _compute_spectral_dsp(samples, sr)

    body_start = int(n * 0.20)
    body_end = max(body_start + 1, int(n * 0.80))
    body_slice = samples[body_start:body_end]
    body_rms = math.sqrt(sum(s * s for s in body_slice) / max(len(body_slice), 1))
    end_180_n = max(1, min(n, int(sr * 0.18)))
    end_slice = samples[n - end_180_n :]
    end_180_rms = math.sqrt(sum(s * s for s in end_slice) / max(len(end_slice), 1))
    end_180ms_ratio = round(end_180_rms / max(body_rms, 1.0), 3) if body_rms > 0 else 0.0

    def _tail_window_ratio(start_before_end_s: float, end_before_end_s: float) -> float:
        if rms <= 1.0:
            return 0.0
        lo = max(0, n - int(round(sr * start_before_end_s)))
        hi = max(lo + 1, n - int(round(sr * end_before_end_s)))
        seg = samples[lo:hi]
        seg_rms = math.sqrt(sum(s * s for s in seg) / max(len(seg), 1))
        return round(seg_rms / rms, 3)

    prefade_ratio = _tail_window_ratio(0.60, 0.20)
    end_400_200_ratio = _tail_window_ratio(0.40, 0.20)
    end_200_ratio = _tail_window_ratio(0.20, 0.00)

    late_spike_ratio = 0.0
    if rms > 1.0:
        win_100 = max(1, int(round(sr * 0.10)))
        for off_ms in range(600, 80, -20):
            lo = max(0, n - int(round(sr * off_ms / 1000.0)))
            hi = min(n, lo + win_100)
            if hi > lo:
                seg = samples[lo:hi]
                r = math.sqrt(sum(s * s for s in seg) / len(seg)) / rms
                if r > late_spike_ratio:
                    late_spike_ratio = r
    late_spike_ratio = round(late_spike_ratio, 3)

    step_10ms = max(1, int(round(sr * 0.01)))
    quiet_tail_ms = 0
    if rms > 1.0:
        quiet_thresh = 0.15 * rms
        for end_i in range(n, step_10ms - 1, -step_10ms):
            seg = samples[end_i - step_10ms : end_i]
            seg_rms = math.sqrt(sum(s * s for s in seg) / len(seg))
            if seg_rms < quiet_thresh:
                quiet_tail_ms += 10
            else:
                break

    tail_200_max_20ms_ratio = 0.0
    if rms > 1.0:
        win_20 = max(1, int(round(sr * 0.02)))
        tail_lo = max(0, n - int(round(sr * 0.20)))
        for lo in range(tail_lo, max(tail_lo + 1, n - win_20 + 1), max(1, win_20 // 2)):
            hi = min(n, lo + win_20)
            seg = samples[lo:hi]
            r = math.sqrt(sum(s * s for s in seg) / len(seg)) / rms
            if r > tail_200_max_20ms_ratio:
                tail_200_max_20ms_ratio = r
    tail_200_max_20ms_ratio = round(tail_200_max_20ms_ratio, 3)

    issues: list[str] = []
    cid = pack_id.strip().lower()
    smooth_ambient_fade = (
        cid in AMBIENT_NOISE_EXEMPT_IDS
        and end_180ms_ratio < 0.35
        and end_200_ratio < 0.35
        and quiet_tail_ms >= 80
        and end_400_200_ratio < 0.92
        and tail_200_max_20ms_ratio < 0.65
    )
    if first_2ms_peak >= 300:
        issues.append(f"start click ({first_2ms_peak} counts >= 300)")
    if duration_ms < 1950 or duration_ms > 5500:
        issues.append(f"duration outside unified 1.95-5.50s range ({duration_ms} ms)")
    if duration_ms >= 1950 and end_180ms_ratio >= 0.50:
        issues.append(f"abrupt_ending_cut (end_180ms_ratio={end_180ms_ratio:.2f} >= 0.50 at {duration_ms} ms)")
    if duration_ms >= 1950 and rms > 1.0 and not smooth_ambient_fade:
        if quiet_tail_ms < 170 and prefade_ratio >= 0.70:
            issues.append(
                f"abrupt_prefade_cut (prefade_ratio={prefade_ratio:.2f} >= 0.70, quiet_tail={quiet_tail_ms} ms < 170 ms)"
            )
        elif quiet_tail_ms < 170 and late_spike_ratio >= 1.25:
            issues.append(
                f"abrupt_prefade_cut (late_spike_ratio={late_spike_ratio:.2f} >= 1.25, quiet_tail={quiet_tail_ms} ms < 170 ms)"
            )
        elif quiet_tail_ms < 100 and end_400_200_ratio >= 0.55 and end_200_ratio >= 0.30:
            issues.append(
                f"abrupt_prefade_cut (end_400_200={end_400_200_ratio:.2f}, end_200={end_200_ratio:.2f}, quiet_tail={quiet_tail_ms} ms < 100 ms)"
            )
    if active_ratio < 0.35:
        issues.append(f"too much silence (active_ratio={active_ratio:.2f} < 0.35)")
    if peak < 1800 or rms_dbfs < -42.0:
        issues.append(f"too quiet (peak={peak}, rms={rms_dbfs} dBFS)")
    if peak > 31800:
        issues.append(f"hard peak clipping (peak={peak} > 31800)")
    if cid and cid not in SUB_BASS_EXEMPT_IDS and spec["speaker_band_ratio"] < 0.20:
        issues.append(
            f"sub_bass_inaudible_on_small_speaker (220-8000Hz ratio={spec['speaker_band_ratio']:.2f}, "
            f"centroid={spec['spectral_centroid_hz']:.0f}Hz)"
        )
    if cid and cid not in AMBIENT_NOISE_EXEMPT_IDS:
        sfm_m = spec["spectral_flatness_med"]
        sfm_p = spec["spectral_flatness_p90"]
        if sfm_m >= 0.14 or (sfm_m >= 0.08 and env_cv < 0.25) or (sfm_p >= 0.28 and sfm_m >= 0.06):
            issues.append(
                f"broadband_noise_hiss (sfm_med={sfm_m:.3f}, sfm_p90={sfm_p:.3f}, env_cv={env_cv:.3f})"
            )
    return {
        "pcm16_sha256": pcm16_sha256,
        "duration_ms": duration_ms,
        "first_2ms_peak": first_2ms_peak,
        "peak": peak,
        "rms_dbfs": rms_dbfs,
        "active_ratio": active_ratio,
        "env_cv": env_cv,
        "end_180ms_ratio": end_180ms_ratio,
        "prefade_ratio": prefade_ratio,
        "late_spike_ratio": late_spike_ratio,
        "end_400_200_ratio": end_400_200_ratio,
        "end_200_ratio": end_200_ratio,
        "quiet_tail_ms": quiet_tail_ms,
        **spec,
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


def _build_blind_audio_prompt(num_clips: int) -> str:
    """Pass A prompt: 100% blind — contains ZERO subject, category, or filename hints."""
    return (
        f"You are an objective, unprimed acoustic analyst listening to {num_clips} short unlabeled audio clips "
        f"numbered Clip 1..Clip {num_clips}.\n"
        "You are NOT told what these clips are supposed to be. Do NOT guess generously or invent context.\n"
        "For EACH clip, report strictly what is physically audible in the waveform:\n"
        "- index (1-based)\n"
        "- literal_description: concise literal description of the exact sound waves heard (e.g. 'short rhythmic percussive taps', "
        "'rapid high-pitched tonal chirps', 'broadband static hiss', 'dissonant sustained synthetic chord')\n"
        "- unprimed_guesses: top 3 most likely real-world sources of this sound\n"
        "- cleanliness (1..5): 5 = crisp isolated recording; 1 = harsh static, clipping, blown-out noise, or garbled artifacts\n"
        "- distinct (bool): true if meaningfully distinct from earlier clips in this batch\n"
        "- has_human_speech (bool): true if any human talking, narration, or words are audible\n"
        "- has_music_or_synth (bool): true if musical instruments, drums, singing, or synth chords/blips are audible\n"
        "- has_white_noise_static (bool): true if clip is predominantly broadband hiss, static, or harsh white/pink noise\n"
        "- is_ambiguous_drone (bool): true if clip is an indistinct low rumble/hum/drone with no clear recognizable event\n"
        "- has_harsh_distortion (bool): true if distorted, clipped, metallic, or poorly synthesized\n"
        "- defects: list of concrete audible defects (empty array if clean)"
    )


def _confuser_overlaps_subject(subject_low: str, confuser_low: str) -> bool:
    if subject_low in confuser_low or confuser_low in subject_low:
        return True
    # Avoid near-synonym distractors that create impossible forced-choice ties.
    overlap_groups = (
        ("spaceship", "spacecraft", "ufo", "rocket", "jet"),
        ("yeti", "monster", "dragon", "dinosaur", "t rex", "bear", "lion", "tiger", "growl", "roar"),
        ("hippopotamus", "hippo", "rhinoceros", "rhino", "pig", "boar", "warthog", "walrus"),
        ("wind", "blizzard", "storm", "yeti", "ghost"),
        ("train", "steam train", "subway", "tram"),
        ("ship", "boat", "ferry", "tugboat", "foghorn"),
    )
    for grp in overlap_groups:
        if any(k in subject_low for k in grp) and any(k in confuser_low for k in grp):
            return True
    return False


def _build_forced_choice_options(
    subject_en: str, category: str, seed_key: str
) -> tuple[list[str], int]:
    """Build deterministic shuffled 6-option forced-choice list to block label-priming sycophancy."""
    cat_key = category.strip().lower()
    pool = list(CATEGORY_CONFUSERS.get(cat_key, CATEGORY_CONFUSERS["everyday"]))
    subj_low = subject_en.strip().lower()
    confusers = [c for c in pool if not _confuser_overlaps_subject(subj_low, c.lower())]
    if len(confusers) < 3:
        fallback = [
            "Acoustic guitar strumming",
            "Church bell ringing",
            "Running faucet water",
            "Dog barking",
            "Hammer hitting wood",
        ]
        confusers.extend(c for c in fallback if not _confuser_overlaps_subject(subj_low, c.lower()) and c not in confusers)
    rng = random.Random(hashlib.sha256(seed_key.encode("utf-8")).hexdigest())
    rng.shuffle(confusers)
    options = [
        subject_en.strip(),
        *confusers[:3],
        "White noise, static hiss, or indistinct low ambient rumble",
        "None of the above / unrelated or distorted sound",
    ]
    rng.shuffle(options)
    target_option_1based = options.index(subject_en.strip()) + 1
    return options, target_option_1based


def _apply_blind_audio_post_gates(
    subject_en: str,
    category: str,
    pack_id: str,
    blind_clips: list[dict[str, Any]],
    choice_takes: list[dict[str, Any]],
    target_option: int,
    options: list[str],
) -> dict[str, Any]:
    """Deterministically combine blind Pass A + forced-choice Pass B and force-reject sycophancy."""
    cid = (pack_id or subject_en).strip().lower().replace(" ", "_")
    is_ambient = cid in AMBIENT_NOISE_EXEMPT_IDS
    is_human_vocal = cid in HUMAN_VOCAL_EXEMPT_IDS
    is_music = category.strip().lower() == "instruments" or cid in MUSIC_TONAL_EXEMPT_IDS or cid in SYNTH_SFX_EXEMPT_IDS

    blind_by_idx, _ = _index_audit_verdicts(blind_clips)
    choice_by_idx, _ = _index_audit_verdicts(choice_takes)
    merged: list[dict[str, Any]] = []
    all_idxs = sorted(set(blind_by_idx.keys()) | set(choice_by_idx.keys()))
    for idx in all_idxs:
        b = blind_by_idx.get(idx) or {}
        c = choice_by_idx.get(idx) or {}
        issues = list(b.get("defects") or []) + list(c.get("issues") or [])
        verdict = str(c.get("verdict") or "reject").strip().lower()
        if verdict not in ("pass", "warn", "reject"):
            verdict = "reject"
        sel_opt = _parse_strict_qa_index(c.get("selected_option"))
        subject_match = int(c.get("subject_match") or 0)
        cleanliness = int(b.get("cleanliness") or 0)

        if sel_opt != target_option:
            picked = options[sel_opt - 1] if (sel_opt and 1 <= sel_opt <= len(options)) else "unknown"
            verdict = "reject"
            issues.append(f"blind_forced_choice_mismatch (picked={picked!r}, expected={subject_en!r})")
        if (not is_human_vocal) and bool(b.get("has_human_speech")):
            verdict = "reject"
            issues.append("blind_detected_human_speech")
        if (not is_music) and bool(b.get("has_music_or_synth")):
            verdict = "reject"
            issues.append("blind_detected_music_or_synth")
        if (not is_ambient) and bool(b.get("has_white_noise_static")):
            verdict = "reject"
            issues.append("blind_detected_white_noise_static")
        if (not is_ambient) and bool(b.get("is_ambiguous_drone")):
            verdict = "reject"
            issues.append("blind_detected_ambiguous_drone")
        if bool(b.get("has_harsh_distortion")):
            verdict = "reject"
            issues.append("blind_detected_harsh_distortion")
        if subject_match < 4 or cleanliness < 3:
            verdict = "reject"

        merged.append(
            {
                "index": idx,
                "verdict": verdict,
                "subject_match": subject_match,
                "cleanliness": cleanliness,
                "distinct": bool(b.get("distinct", True)),
                "variation_note": str(b.get("literal_description") or c.get("variation_note") or "").strip(),
                "blind_guesses": list(b.get("unprimed_guesses") or []),
                "selected_option": sel_opt,
                "expected_option": target_option,
                "issues": list(dict.fromkeys(issues)),
            }
        )

    passing = [t for t in merged if t["verdict"] == "pass"]
    best_idx = 0
    if passing:
        passing.sort(key=lambda t: (t["subject_match"] + t["cleanliness"], t["distinct"]), reverse=True)
        best_idx = passing[0]["index"]
    return {"best_take_index": best_idx, "takes": merged}


def judge_pack_audio(
    subject_en: str,
    category: str,
    audio_paths: list[Path],
    api_key: str,
    model: str = DEFAULT_GEMINI_MODEL,
    cache_dir: Path | None = None,
    pack_id: str = "",
) -> dict[str, Any]:
    """Two-pass anti-sycophancy audio QA: Pass A is 100% blind, Pass B is shuffled forced-choice."""
    if not audio_paths:
        return {"best_take_index": 0, "takes": []}

    # Encode audio once; NEVER leak filenames into blind Pass A!
    encoded: list[tuple[str, str, str]] = []
    hashes: list[str] = []
    for p in audio_paths:
        mime, b64 = _encode_inline_audio(p)
        h = hashlib.sha256(p.read_bytes()).hexdigest()[:16]
        encoded.append((mime, b64, h))
        hashes.append(h)

    # Pass A: 100% BLIND (zero subject, zero category, zero filenames)
    blind_parts: list[dict[str, Any]] = [{"text": _build_blind_audio_prompt(len(audio_paths))}]
    for idx, (mime, b64, _) in enumerate(encoded, start=1):
        blind_parts.append({"text": f"Clip {idx}:"})
        blind_parts.append({"inline_data": {"mime_type": mime, "data": b64}})

    blind_res = _gemini_generate_json(
        api_key=api_key,
        model=model,
        parts=blind_parts,
        schema=BLIND_AUDIO_RESPONSE_SCHEMA,
        cache_dir=cache_dir,
        cache_key="audio_blind_v2_passA:" + "|".join(hashes),
    )

    # Pass B: Shuffled 6-option forced choice anchored to Pass A's blind descriptions
    seed_key = f"{subject_en}|{category}|{'|'.join(hashes)}"
    options, target_option = _build_forced_choice_options(subject_en, category, seed_key)
    opt_lines = "\n".join(f"  {i}. {opt}" for i, opt in enumerate(options, start=1))
    blind_summary = json.dumps(blind_res.get("clips") or [], ensure_ascii=False)
    choice_prompt = (
        f"You previously listened blindly to {len(audio_paths)} unlabeled audio clips and noted:\n"
        f"{blind_summary}\n\n"
        "Now listen again to each clip and pick the SINGLE BEST matching option (1-based `selected_option`) "
        "from this shuffled list. Do NOT rationalize a weak match—if a clip sounds like noise, a different animal, "
        "a bird, a cartoon synth, or music, pick the matching distractor or 'None of the above':\n"
        f"{opt_lines}\n\n"
        "For EACH clip return:\n"
        "- index (1-based)\n"
        "- selected_option (1..6)\n"
        "- subject_match (1..5): 5 = unmistakable, classic example of the selected option\n"
        "- verdict: 'pass' ONLY if unmistakable & clean, 'warn' if weak/ambiguous, 'reject' if wrong/noisy/distorted\n"
        "- variation_note: concise 3-6 word factual acoustic note\n"
        "- issues: list of defects\n"
        "Also set best_take_index (1-based, or 0 if all rejected)."
    )
    choice_parts: list[dict[str, Any]] = [{"text": choice_prompt}]
    for idx, (mime, b64, _) in enumerate(encoded, start=1):
        choice_parts.append({"text": f"Clip {idx}:"})
        choice_parts.append({"inline_data": {"mime_type": mime, "data": b64}})

    choice_res = _gemini_generate_json(
        api_key=api_key,
        model=model,
        parts=choice_parts,
        schema=CHOICE_AUDIO_RESPONSE_SCHEMA,
        cache_dir=cache_dir,
        cache_key="audio_blind_v2_passB:" + seed_key,
    )

    return _apply_blind_audio_post_gates(
        subject_en=subject_en,
        category=category,
        pack_id=pack_id,
        blind_clips=blind_res.get("clips") or [],
        choice_takes=choice_res.get("takes") or [],
        target_option=target_option,
        options=options,
    )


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
        blocked = spoken_recording(tk, p)
        if not rel or not p.is_file() or blocked:
            missing_takes.append(
                {
                    "file": rel or "<missing>",
                    "duration_ms": 0,
                    "first_2ms_peak": 0,
                    "peak": 0,
                    "rms_dbfs": -120.0,
                    "active_ratio": 0.0,
                    "dsp_ok": False,
                    "dsp_issues": ["spoken recording" if blocked else f"missing audio take file on disk: {rel or '<empty>'}"],
                    "bytes": 0,
                }
            )
            continue
        audio_paths.append(p)
        dsp = analyze_audio_dsp(p, pack_id=cid)
        dsp["file"] = rel
        dsp["source_url"] = str(tk.get("source_url") or "")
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
            pack_id=cid,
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


def _apply_cross_pack_duplicate_gate(reports: list[dict[str, Any]]) -> int:
    """Reject any audio take duplicated across multiple packs by decoded PCM hash or source_url."""
    by_pcm: dict[str, list[tuple[str, dict[str, Any]]]] = collections.defaultdict(list)
    by_url: dict[str, list[tuple[str, dict[str, Any]]]] = collections.defaultdict(list)
    for rep in reports:
        cid = str(rep.get("canonical_id") or "")
        for tk in rep.get("takes") or []:
            sha = str(tk.get("pcm16_sha256") or "").strip()
            if sha:
                by_pcm[sha].append((cid, tk))
            url = str(tk.get("source_url") or "").strip()
            if url and not url.startswith("generated:"):
                by_url[url].append((cid, tk))

    flagged = 0
    for kind, index in (("pcm", by_pcm), ("url", by_url)):
        for entries in index.values():
            pack_ids = sorted({cid for cid, _ in entries})
            if len(pack_ids) <= 1:
                continue
            for cid, tk in entries:
                peers = [f"{ocid}/{otk.get('file', '')}" for ocid, otk in entries if ocid != cid]
                msg = f"cross_pack_duplicate_{kind}:{peers[:3]}"
                issues = tk.setdefault("issues", [])
                if msg not in issues:
                    issues.append(msg)
                if tk.get("verdict") != "reject":
                    tk["verdict"] = "reject"
                    flagged += 1
    return flagged


def _merge_local_judge_report(reports: list[dict[str, Any]], local_judge_path: Path) -> int:
    """Merge local `tools/quack-audio-judge.py packs` verdicts so `build_packs.py --repair-from-audit` can act on them."""
    doc = json.loads(local_judge_path.read_text(encoding="utf-8"))
    by_key: dict[tuple[str, str], dict[str, Any]] = {}
    for p in doc.get("packs") or []:
        cid = str(p.get("canonical_id") or "")
        for tk in p.get("takes") or []:
            by_key[(cid, str(tk.get("file") or ""))] = tk

    rank = {"pass": 0, "warn": 1, "reject": 2}
    merged_count = 0
    for rep in reports:
        cid = str(rep.get("canonical_id") or "")
        for tk in rep.get("takes") or []:
            lt = by_key.get((cid, str(tk.get("file") or "")))
            if lt is None:
                continue
            merged_count += 1
            lv = str(lt.get("verdict") or "pass")
            cur = str(tk.get("verdict") or "pass")
            if rank.get(lv, 0) > rank.get(cur, 0):
                tk["verdict"] = lv
            for iss in lt.get("issues") or []:
                if iss not in tk.setdefault("issues", []):
                    tk["issues"].append(iss)
            tk["local_judge"] = {
                "verdict": lv,
                "aesthetics": lt.get("aesthetics"),
                "audioset_top5": lt.get("audioset_top5"),
                "clap": lt.get("clap"),
            }
    return merged_count


def run_self_test() -> int:
    """Offline negative-control self-test proving blind QA, DSP physics, and cross-pack dedup catch violations."""
    checks: list[tuple[str, bool, str]] = []

    bad = "https://example.org/wiki/File%3ANl%2Dgrijze_marmot.ogg"
    checks.append(("spoken_source_rejected", all(spoken_recording(item) for item in [
        {"title": "Marmot", "url": bad, "alt_files": [{"url": "preview.ogg"}]},
        {"url": "preview.ogg", "alt_files": [{"url": bad}]},
        {"title": "Marmot", "source_url": bad}, {"tags": [{"name": "speech"}]},
        {"url": bad.replace(".ogg", ".wav/preview.mp3")},
        {"title": "Sheep", "source_url": "https://freesound.org/people/esperar/sounds/171151"},
        {"title": "Sheep vocal imitation", "description": "comedic human imitation of a sheep"},
    ]), "pronunciation file, aliases, hidden preview, speech tag, or human vocal imitation"))
    checks.append(("natural_source_allowed", not spoken_recording({
        "url": "https://upload.wikimedia.org/wikipedia/commons/f/fc/Adult_marmot_whistling.ogv",
        "source_url": "https://example.org/CC-BY-SA/hi-hat.ogg?region=us-east-1",
    }), "animal field recording"))

    # 1. Blind prompt MUST leak zero subject/category/filename strings
    blind_prompt = _build_blind_audio_prompt(4)
    leaks = [s for s in ("Rhinoceros", "Elephant", "animals", "take_1.ogg") if s.lower() in blind_prompt.lower()]
    checks.append(("blind_prompt_zero_label_leakage", not leaks, f"leaks={leaks}"))

    # 2. Forced-choice post-gate MUST reject when Pass B picks a distractor or Pass A flags bird/speech/noise
    options, target_opt = _build_forced_choice_options("Rhinoceros", "animals", "seed-rhino")
    wrong_opt = 1 if target_opt != 1 else 2
    gated = _apply_blind_audio_post_gates(
        subject_en="Rhinoceros",
        category="animals",
        pack_id="rhinoceros",
        blind_clips=[
            {
                "index": 1,
                "literal_description": "squawking tropical bird",
                "unprimed_guesses": ["hornbill", "parrot", "crow"],
                "cleanliness": 5,
                "distinct": True,
                "has_human_speech": False,
                "has_music_or_synth": False,
                "has_white_noise_static": False,
                "is_ambiguous_drone": False,
                "has_harsh_distortion": False,
                "defects": [],
            },
            {
                "index": 2,
                "literal_description": "harsh static white noise hiss",
                "unprimed_guesses": ["white noise"],
                "cleanliness": 4,
                "distinct": True,
                "has_human_speech": False,
                "has_music_or_synth": False,
                "has_white_noise_static": True,
                "is_ambiguous_drone": False,
                "has_harsh_distortion": False,
                "defects": [],
            },
        ],
        choice_takes=[
            {"index": 1, "selected_option": wrong_opt, "subject_match": 5, "verdict": "pass", "variation_note": "ok", "issues": []},
            {"index": 2, "selected_option": target_opt, "subject_match": 5, "verdict": "pass", "variation_note": "ok", "issues": []},
        ],
        target_option=target_opt,
        options=options,
    )
    t1, t2 = gated["takes"][0], gated["takes"][1]
    checks.append(
        (
            "blind_post_gate_rejects_sycophancy_and_white_noise",
            t1["verdict"] == "reject"
            and t2["verdict"] == "reject"
            and gated["best_take_index"] == 0,
            f"t1={t1['verdict']} ({t1['issues']}), t2={t2['verdict']} ({t2['issues']})",
        )
    )

    # 3. Cross-pack duplicate gate catches shared PCM across elephant & rhinoceros
    fake_reports = [
        {"canonical_id": "elephant", "takes": [{"file": "takes/take_3.ogg", "pcm16_sha256": "deadbeef", "source_url": "https://example.com/1", "verdict": "pass", "issues": []}]},
        {"canonical_id": "rhinoceros", "takes": [{"file": "takes/take_2.ogg", "pcm16_sha256": "deadbeef", "source_url": "https://example.com/1", "verdict": "pass", "issues": []}]},
    ]
    n_flagged = _apply_cross_pack_duplicate_gate(fake_reports)
    checks.append(
        (
            "cross_pack_duplicate_gate_rejects_shared_pcm",
            n_flagged == 2
            and fake_reports[0]["takes"][0]["verdict"] == "reject"
            and fake_reports[1]["takes"][0]["verdict"] == "reject",
            f"flagged={n_flagged}",
        )
    )

    # 4. DSP spectral flatness, sub-bass rejection, and pre-fade cutoff detection on real temp WAVs
    sr = 16000
    n = int(sr * 2.5)
    rng = random.Random(7)
    def _write_wav(p: Path, vals: list[float], fade_out_s: float = 0.0, power: float = 2.0) -> None:
        buf = list(vals)
        fi = int(sr * 0.03)
        for i in range(min(fi, len(buf))):
            buf[i] *= (i / fi) ** 3
        if fade_out_s > 0.0:
            fo = int(sr * fade_out_s)
            for i in range(min(fo, len(buf))):
                t = i / max(fo, 1)
                buf[len(buf) - 1 - i] *= math.sin(0.5 * math.pi * t) ** power
        ints = [max(-32767, min(32767, int(round(x * 32767.0)))) for x in buf]
        with wave.open(str(p), "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(sr)
            wf.writeframes(struct.pack(f"<{len(ints)}h", *ints))

    with tempfile.TemporaryDirectory(prefix="quack-audit-selftest-") as td:
        w_noise = Path(td) / "white.wav"
        w_sub = Path(td) / "sub55.wav"
        _write_wav(w_noise, [rng.uniform(-0.35, 0.35) for _ in range(n)], fade_out_s=0.75, power=2.5)
        _write_wav(w_sub, [0.35 * math.sin(2.0 * math.pi * 55.0 * i / sr) for i in range(n)], fade_out_s=0.75, power=2.5)
        st_noise = analyze_audio_dsp(w_noise, pack_id="spaceship")
        st_sub = analyze_audio_dsp(w_sub, pack_id="spaceship")
        checks.append(
            (
                "dsp_rejects_white_noise_and_subbass",
                (not st_noise["dsp_ok"]) and (not st_sub["dsp_ok"]),
                f"noise={st_noise['dsp_issues']}, sub={st_sub['dsp_issues']}",
            )
        )

        # 4b. Pre-fade cutoff positive & negative controls (cow/guitar/drums/dog chops vs natural/smooth endings)
        w_guitar_chop = Path(td) / "guitar_chop.wav"
        w_drums_chop = Path(td) / "drums_chop.wav"
        w_cow_chop = Path(td) / "cow_chop.wav"
        w_dog_chop = Path(td) / "dog_chop.wav"
        w_dog_nat = Path(td) / "dog_nat.wav"
        w_smooth_long = Path(td) / "guitar_smooth.wav"
        _write_wav(
            w_guitar_chop,
            [0.3 * math.sin(2.0 * math.pi * 440.0 * i / sr) for i in range(int(sr * 3.6))],
            fade_out_s=0.42,
            power=2.0,
        )
        _write_wav(
            w_drums_chop,
            [
                (0.45 if (i % int(sr * 0.50)) < int(sr * 0.22) else 0.14)
                * math.sin(2.0 * math.pi * 320.0 * i / sr)
                for i in range(int(sr * 3.6))
            ],
            fade_out_s=0.42,
            power=2.0,
        )
        _write_wav(
            w_cow_chop,
            [
                (0.45 if i < int(sr * 1.70) else (0.14 if i < int(sr * 2.22) else 0.25))
                * math.sin(2.0 * math.pi * 280.0 * i / sr)
                for i in range(int(sr * 2.62))
            ],
            fade_out_s=0.06,
            power=2.0,
        )
        dog_chop_vals = [0.004 * math.sin(2.0 * math.pi * 400.0 * i / sr) for i in range(int(sr * 3.8))]
        for s0, s1 in ((0.2, 0.65), (1.1, 1.55), (2.0, 2.45), (3.30, 3.72)):
            for i in range(int(sr * s0), min(len(dog_chop_vals), int(sr * s1))):
                dog_chop_vals[i] = 0.45 * math.sin(2.0 * math.pi * 520.0 * i / sr)
        _write_wav(w_dog_chop, dog_chop_vals, fade_out_s=0.42, power=2.0)

        dog_nat_vals = [0.002 * math.sin(2.0 * math.pi * 400.0 * i / sr) for i in range(int(sr * 3.05))]
        for s0, s1 in ((0.15, 0.65), (1.05, 1.55), (2.10, 2.60)):
            for i in range(int(sr * s0), min(len(dog_nat_vals), int(sr * s1))):
                dog_nat_vals[i] = 0.45 * math.sin(2.0 * math.pi * 520.0 * i / sr)
        _write_wav(w_dog_nat, dog_nat_vals, fade_out_s=0.14, power=2.0)

        _write_wav(
            w_smooth_long,
            [0.3 * math.sin(2.0 * math.pi * 440.0 * i / sr) for i in range(int(sr * 5.0))],
            fade_out_s=0.78,
            power=2.5,
        )
        w_short_eof = Path(td) / "short_eof_burst.wav"
        _write_wav(
            w_short_eof,
            [
                (0.35 if (i < int(sr * 1.20) or i >= int(sr * 1.90)) else 0.0)
                * math.sin(2.0 * math.pi * 520.0 * i / sr)
                for i in range(int(sr * 2.00))
            ],
            fade_out_s=0.0,
            power=2.0,
        )
        rain_rng = random.Random(42)
        rain_vals = [0.22 * rain_rng.uniform(-1.0, 1.0) for _ in range(int(sr * 3.6))]
        w_rain_smooth = Path(td) / "rain_smooth.wav"
        w_rain_chop = Path(td) / "rain_chop.wav"
        w_rain_restart = Path(td) / "rain_restart.wav"
        _write_wav(w_rain_smooth, rain_vals, fade_out_s=0.42, power=2.0)
        _write_wav(w_rain_chop, rain_vals, fade_out_s=0.0, power=2.0)
        rain_restart_vals = (
            list(rain_vals[: int(sr * 3.40)])
            + ([0.0] * int(sr * 0.08))
            + list(rain_vals[int(sr * 3.48) : int(sr * 3.50)])
            + ([0.0] * int(sr * 0.10))
        )
        _write_wav(w_rain_restart, rain_restart_vals, fade_out_s=0.0, power=2.0)
        st_gc = analyze_audio_dsp(w_guitar_chop, pack_id="guitar")
        st_dc = analyze_audio_dsp(w_drums_chop, pack_id="drums")
        st_cc = analyze_audio_dsp(w_cow_chop, pack_id="cow")
        st_dogc = analyze_audio_dsp(w_dog_chop, pack_id="dog")
        st_dogn = analyze_audio_dsp(w_dog_nat, pack_id="dog")
        st_sl = analyze_audio_dsp(w_smooth_long, pack_id="guitar")
        st_seof = analyze_audio_dsp(w_short_eof, pack_id="dog")
        st_rs = analyze_audio_dsp(w_rain_smooth, pack_id="rain")
        st_rc = analyze_audio_dsp(w_rain_chop, pack_id="rain")
        st_rr = analyze_audio_dsp(w_rain_restart, pack_id="rain")
        checks.append(
            (
                "dsp_prefade_cutoff_catches_chops_and_passes_natural_endings",
                (not st_gc["dsp_ok"])
                and any("abrupt_prefade_cut" in x for x in st_gc["dsp_issues"])
                and (not st_dc["dsp_ok"])
                and any("abrupt_prefade_cut" in x for x in st_dc["dsp_issues"])
                and (not st_cc["dsp_ok"])
                and any("abrupt_prefade_cut" in x for x in st_cc["dsp_issues"])
                and (not st_dogc["dsp_ok"])
                and any("abrupt_prefade_cut" in x for x in st_dogc["dsp_issues"])
                and (not st_seof["dsp_ok"])
                and any("abrupt_ending_cut" in x for x in st_seof["dsp_issues"])
                and st_seof["late_spike_ratio"] >= 1.20
                and st_dogn["dsp_ok"]
                and st_sl["dsp_ok"]
                and st_rs["dsp_ok"]
                and (not st_rc["dsp_ok"])
                and (not st_rr["dsp_ok"])
                and any("abrupt_prefade_cut" in x for x in st_rr["dsp_issues"]),
                f"guitar={st_gc['dsp_issues']}, drums={st_dc['dsp_issues']}, cow={st_cc['dsp_issues']}, "
                f"dog_chop={st_dogc['dsp_issues']}, short_eof={st_seof['dsp_issues']}, "
                f"dog_nat_ok={st_dogn['dsp_ok']}, smooth_long_ok={st_sl['dsp_ok']}, "
                f"rain_smooth_ok={st_rs['dsp_ok']}, rain_chop_ok={st_rc['dsp_ok']}, rain_restart_ok={st_rr['dsp_ok']}",
            )
        )

    # 5. Confuser overlap guard blocks impossible ties (Rocket vs Spaceship, Lion/bear vs Yeti)
    #    and SYNTH_SFX_EXEMPT_IDS permits sci-fi synthesized tones on spaceship.
    sp_opts, sp_target = _build_forced_choice_options("Spaceship", "vehicles", "seed-ship")
    yt_opts, _yt_target = _build_forced_choice_options("Yeti", "fantasy", "seed-yeti")
    sp_gated = _apply_blind_audio_post_gates(
        subject_en="Spaceship",
        category="vehicles",
        pack_id="spaceship",
        blind_clips=[
            {
                "index": 1,
                "literal_description": "rising sci-fi turbine swoosh and oscillating beam",
                "unprimed_guesses": ["spaceship takeoff"],
                "cleanliness": 5,
                "distinct": True,
                "has_human_speech": False,
                "has_music_or_synth": True,
                "has_white_noise_static": False,
                "is_ambiguous_drone": False,
                "has_harsh_distortion": False,
                "defects": [],
            }
        ],
        choice_takes=[
            {"index": 1, "selected_option": sp_target, "subject_match": 5, "verdict": "pass", "variation_note": "ok", "issues": []}
        ],
        target_option=sp_target,
        options=sp_opts,
    )
    checks.append(
        (
            "confuser_overlap_and_synth_sfx_exemption",
            (not any("rocket" in o.lower() for o in sp_opts))
            and (not any("lion" in o.lower() or "bear" in o.lower() for o in yt_opts))
            and sp_gated["takes"][0]["verdict"] == "pass",
            f"sp_opts={sp_opts}, yt_opts={yt_opts}, verdict={sp_gated['takes'][0]['verdict']}",
        )
    )

    # 6. Remastering SSRF/redirect URL guard, provenance/license fail-closed checks, and empty PCM safety.
    import build_packs as bp

    bad_urls = [
        "https://evil.example/?freesound.org/s/123/",
        "https://freesound.org.evil.example/s/123/",
        "http://freesound.org/s/123/",
        "https://127.0.0.1/s/123/",
        "https://localhost/s/123/",
        "https://printer." + "local/s/123/",
        "https://router.home.arpa/s/123/",
        "https://user:pass@freesound.org/s/123/",
        "https://freesound.org:8443/s/123/",
    ]
    ssrf_blocked = True
    for bad_u in bad_urls:
        try:
            bp._validate_remote_url(bad_u, allowed_hosts=bp.REMASTER_SOURCE_HOSTS)
            ssrf_blocked = False
        except ValueError:
            pass
    # Redirect handler must reject hop to non-allowlisted / loopback target or mismatched Freesound preview ID.
    redir_handler = bp._ValidatedRedirectHandler(allowed_hosts=bp.REMASTER_SOURCE_HOSTS)
    redir_req = urllib.request.Request("https://freesound.org/s/123/")
    redir_blocked = False
    try:
        redir_handler.redirect_request(redir_req, None, 302, "Found", {}, "https://127.0.0.1/internal")
    except ValueError:
        redir_blocked = True
    fs_redir_handler = bp._ValidatedRedirectHandler(
        allowed_hosts=bp.REMASTER_DOWNLOAD_HOSTS,
        expected_path_re=bp._freesound_preview_path_re("123456"),
    )
    fs_redir_req = urllib.request.Request("https://cdn.freesound.org/previews/123/123456_7-hq.ogg")
    fs_redir_wrong_id_blocked = False
    try:
        fs_redir_handler.redirect_request(
            fs_redir_req, None, 302, "Found", {}, "https://cdn.freesound.org/previews/999/999999_1-hq.ogg"
        )
    except ValueError:
        fs_redir_wrong_id_blocked = True
    # Freesound API parser accepts exact-ID open-license CC URL previews and rejects query-spoofed
    # mismatched preview IDs (varying ONLY the preview URL between positive and negative controls).
    fs_api_base = {
        "id": 123456,
        "name": "Dog bark",
        "username": "fieldrec",
        "license": "http://creativecommons.org/publicdomain/zero/1.0/",
        "tags": ["dog"],
        "description": "real dog",
    }
    fs_api_ok = bp._parse_freesound_api_candidate(
        {
            **fs_api_base,
            "previews": {"preview-hq-ogg": "https://cdn.freesound.org/previews/123/123456_7-hq.ogg"},
        },
        "123456",
    )
    fs_api_spoof = bp._parse_freesound_api_candidate(
        {
            **fs_api_base,
            "previews": {
                "preview-hq-ogg": "https://cdn.freesound.org/previews/999/999999_1-hq.ogg?ref=/123456_7"
            },
        },
        "123456",
    )
    # Freesound HTML parser rejects sidebar wrong-ID previews, blocked IDs, CC-BY-NC (including
    # scheme-relative //creativecommons.org/...), unrecognized rel="license", apostrophe-containing
    # imitation descriptions, conflicting licenses/authors, and external rel="author" links.
    fs_wrong_id = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/999/999999_1-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_nc = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://creativecommons.org/licenses/by-nc/4.0/">NC</a>'
        'https://cdn.freesound.org/previews/123/123456_1-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_scheme_rel_nc = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="//creativecommons.org/licenses/by-nc/4.0/">NC</a>'
        '<a href="https://creativecommons.org/publicdomain/zero/1.0/">sidebar CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_unknown_rel_lic = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://example.org/proprietary-license">Prop</a>'
        '<a href="https://creativecommons.org/publicdomain/zero/1.0/">sidebar CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_spoof_host_cc0 = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://example.org/publicdomain/zero/1.0/">Spoof CC0</a>'
        '<a href="https://creativecommons.org/publicdomain/zero/1.0/">sidebar CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_bad_port_cc0 = bp._normalize_cc_license_url("https://creativecommons.org:80/publicdomain/zero/1.0/")
    fs_bad_ver_cc0 = bp._normalize_cc_license_url("https://creativecommons.org/publicdomain/zero/1..0/")
    fs_external_author = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><a rel="author" href="https://example.org/people/unrelated/">Other</a>'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/s/123456/",
    )
    fs_conflict_authors = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><a href="/people/alice/sounds/123456/">a</a>'
        '<a href="/people/bob/sounds/123456/">b</a>'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/s/123456/",
    )
    fs_apostrophe_imitation = bp._parse_freesound_html_candidate(
        '<title>Dog</title><meta name="description" content="It\'s a human imitation of a dog">'
        '<link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_no_author = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/s/123456/",
    )
    fs_conflict_lic = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        '<a href="https://creativecommons.org/licenses/by/4.0/">CC-BY</a>'
        'https://cdn.freesound.org/previews/123/123456_7-hq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    fs_blocked_id = bp._parse_freesound_html_candidate(
        '<title>Sheep</title><link rel="canonical" href="https://freesound.org/people/u/sounds/171151/">'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/171/171151_1-hq.ogg',
        "171151",
        "https://freesound.org/people/u/sounds/171151/",
    )
    fs_ok = bp._parse_freesound_html_candidate(
        '<title>Dog bark</title><link rel="canonical" href="https://freesound.org/people/fieldrec/sounds/123456/">'
        '<a rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/">CC0</a>'
        'https://cdn.freesound.org/previews/999/999999_1-lq.ogg '
        'https://cdn.freesound.org/previews/123/123456_7-lq.ogg',
        "123456",
        "https://freesound.org/people/fieldrec/sounds/123456/",
    )
    # ATTRIBUTION.md sync updates author & license when remastering updates take metadata.
    with tempfile.TemporaryDirectory(prefix="quack-attr-test-") as td_attr:
        ap_file = Path(td_attr) / "ATTRIBUTION.md"
        ap_file.write_text(
            "# Attribution\n\n## Audio Takes\n\n"
            "- `takes/take_1.ogg` — **OldAuthor** (CC0-1.0, via freesound): https://freesound.org/s/123456/\n",
            encoding="utf-8",
        )
        bp._patch_attribution_md_takes(
            ap_file,
            [{"file": "takes/take_1.ogg", "author": "OldAuthor", "license": "CC0-1.0", "source": "freesound", "source_url": "https://freesound.org/s/123456/"}],
            {"takes/take_1.ogg": {"author": "NewAuthor", "license": "CC-BY-4.0"}},
        )
        attr_updated = ap_file.read_text(encoding="utf-8")
    # Wikimedia imageinfo parser rejects CC-BY-NC & spoken pronunciation entries, accepts open audio.
    wm_nc = bp._parse_wikimedia_imageinfo_candidate(
        {
            "query": {
                "pages": {
                    "1": {
                        "title": "File:Dog.ogg",
                        "imageinfo": [
                            {
                                "url": "https://upload.wikimedia.org/wikipedia/commons/a/a1/Dog.ogg",
                                "extmetadata": {"LicenseShortName": {"value": "CC BY-NC 4.0"}},
                            }
                        ],
                    }
                }
            }
        },
        "https://commons.wikimedia.org/wiki/File:Dog.ogg",
    )
    wm_ok = bp._parse_wikimedia_imageinfo_candidate(
        {
            "query": {
                "pages": {
                    "1": {
                        "title": "File:Dog_bark.ogg",
                        "imageinfo": [
                            {
                                "url": "https://upload.wikimedia.org/wikipedia/commons/a/a1/Dog_bark.ogg",
                                "extmetadata": {
                                    "LicenseShortName": {"value": "CC BY 4.0"},
                                    "Artist": {"value": "Field Recordist"},
                                },
                            }
                        ],
                    }
                }
            }
        },
        "https://commons.wikimedia.org/wiki/File:Dog_bark.ogg",
    )
    empty_st = bp.analyze_pcm16(b"")
    checks.append(
        (
            "remaster_ssrf_provenance_license_and_empty_pcm_safety",
            ssrf_blocked
            and redir_blocked
            and fs_redir_wrong_id_blocked
            and fs_api_ok == {
                "url": "https://cdn.freesound.org/previews/123/123456_7-hq.ogg",
                "license": "CC0-1.0",
                "author": "fieldrec",
                "sound_id": "123456",
            }
            and fs_api_spoof is None
            and fs_wrong_id is None
            and fs_nc is None
            and fs_scheme_rel_nc is None
            and fs_unknown_rel_lic is None
            and fs_spoof_host_cc0 is None
            and fs_bad_port_cc0 is None
            and fs_bad_ver_cc0 is None
            and fs_external_author is None
            and fs_conflict_authors is None
            and fs_apostrophe_imitation is None
            and fs_no_author is None
            and fs_conflict_lic is None
            and fs_blocked_id is None
            and fs_ok == {
                "url": "https://cdn.freesound.org/previews/123/123456_7-hq.ogg",
                "license": "CC0-1.0",
                "author": "fieldrec",
                "sound_id": "123456",
            }
            and "**NewAuthor** (CC-BY-4.0, via freesound)" in attr_updated
            and wm_nc is None
            and wm_ok == {
                "url": "https://upload.wikimedia.org/wikipedia/commons/a/a1/Dog_bark.ogg",
                "license": "CC-BY-4.0",
                "author": "Field Recordist",
            }
            and empty_st["abrupt_prefade_cut"] is False
            and empty_st["prefade_ratio"] == 0.0
            and empty_st["quiet_tail_ms"] == 0,
            f"ssrf={ssrf_blocked}, redir={redir_blocked}, fs_redir_id={fs_redir_wrong_id_blocked}, fs_ok={fs_ok}, wm_ok={wm_ok}, empty_cut={empty_st['abrupt_prefade_cut']}",
        )
    )

    failed = 0
    for name, ok, det in checks:
        print(f"[{'PASS' if ok else 'FAIL'}] {name}: {det}")
        if not ok:
            failed += 1
    print(f"\naudit_packs self-test: {len(checks) - failed}/{len(checks)} passed")
    return 0 if failed == 0 else 1


def main() -> int:
    ap = argparse.ArgumentParser(description="0 dB multimodal Sound Pack QA auditor")
    ap.add_argument("--self-test", action="store_true", help="Run offline anti-sycophancy & DSP self-test")
    ap.add_argument("--packs-dir", type=Path, default=None, help="Directory containing <id>/pack.toml")
    ap.add_argument("--out", type=Path, default=None, help="Output JSON report path")
    ap.add_argument("--contact-sheet", type=Path, default=None, help="Optional PNG sheet of flagged photos")
    ap.add_argument("--include-all", action="store_true", help="Include passing photos in contact sheet too")
    ap.add_argument("--cache-dir", type=Path, default=Path("/tmp/quack-sounds-audit/cache"))
    ap.add_argument("--model", default=DEFAULT_GEMINI_MODEL)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--only", nargs="*", default=None, help="Audit only specific canonical IDs")
    ap.add_argument("--skip-vision", action="store_true")
    ap.add_argument("--skip-audio", action="store_true")
    ap.add_argument(
        "--local-judge",
        type=Path,
        default=None,
        help="Optional JSON report from tools/quack-audio-judge.py packs to merge into take verdicts",
    )
    args = ap.parse_args()

    if args.self_test:
        return run_self_test()
    if args.packs_dir is None or args.out is None:
        print("ERROR: --packs-dir and --out are required unless --self-test is set", file=sys.stderr)
        return 2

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
    cross_dup_flagged = _apply_cross_pack_duplicate_gate(reports)
    local_merged = _merge_local_judge_report(reports, args.local_judge) if args.local_judge else 0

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
        "cross_pack_duplicates_rejected": cross_dup_flagged,
        "local_judge_takes_merged": local_merged,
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
