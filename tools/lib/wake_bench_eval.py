#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Validated acoustic-profile, resampling, leakage-free split, FRR@FAPH, and AEC3 provenance helpers
for `tools/quack-wake-bench.py`.

Zero non-stdlib imports at module import time so pure-stdlib `--self-test` works everywhere.
"""

from __future__ import annotations

import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import struct
from typing import Any
import wave

SAMPLE_RATE = 16_000
MAX_DELAY_MS = 1_000
MAX_RT60_MS = 2_000
MAX_HTF_SAMPLES = (MAX_RT60_MS * SAMPLE_RATE) // 1000  # 32,000 samples (2.0 s @ 16 kHz)
MAX_HTF_WAV_BYTES = 8 * 1024 * 1024
MIN_HTF_WAV_RATE = 8_000
MAX_HTF_WAV_RATE = 192_000
MIN_CLIP_SAMPLES = 8_000
MAX_COMPILER_CHUNK_SAMPLES = 96_000  # 6.0 s @ 16 kHz (matches compile_whisper_wake_pack.py)
MAX_BENCH_CLIP_SAMPLES = 160_000  # 10.0 s @ 16 kHz

# Runtime detector parity constants matching `crates/wakeword/src/fbank.rs` and `whisper_wake.rs`.
WINDOW_RMS_TARGET = 0.10
WINDOW_RMS_MIN_SPEECH_FLOOR = 0.0063  # -44.0 dBFS
WINDOW_RMS_DEFAULT_MAX_GAIN = 6.0  # +15.56 dB
WHISPER_REFRACTORY_SAMPLES = 28_800  # 1.8 s @ 16 kHz
WHISPER_WAKE_MAX_MEDIA_DELTA = 0.02
WHISPER_WAKE_LOW_BLEED_DBFS = -38.0

_SAFE_BOARD_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")

TRAIN_CAL_MANIFEST_NAME = "train_cal_pcm_hashes.json"

# Shared train/cal parquets used by `packaging/wake-pack/compile_whisper_wake_pack.py`.
TRAIN_CAL_PARQUETS = frozenset(
    {
        "fleurs_en_val.parquet",
        "fleurs_he_val.parquet",
        "fleurs_ru_val.parquet",
        "librispeech_test_other.parquet",
    }
)
# Everything else in a wake pack counts: an encoder can keep its weights in a side file of any name.
WAKE_NOTES = frozenset({"SHA256SUMS", "calibration-summary.json", "train_cal_pcm_hashes.json", ".DS_Store"})
WAKE_CHECKS = frozenset(f"whisper-wake-{name}" for name in ("faph", "frr", "repo-model", "unseen-speakers", "eval-duty", "eval-total-cpu", "50step-map-drift"))
HELDOUT_CORPUS_PREFIXES = (
    "fleurs_en_test",
    "fleurs_he_test",
    "fleurs_ru_test",
    "librispeech_test_clean",
    "ami_sdm_test",
    "audioset",
    "esc50",
    "musan",
    "dipco",
    "wake_holdout",
)


def is_holdout_corpus_path(path: Path) -> bool:
    """Mirror `compile_whisper_wake_pack.py::is_holdout_corpus_path` for dedicated held-out corpora."""
    parts_low = [p.lower() for p in path.parts]
    if any(p == "holdout" or p.startswith("holdout_") or p.startswith("holdout-") for p in parts_low[:-1]):
        return True
    name_low = path.name.lower()
    if name_low in TRAIN_CAL_PARQUETS:
        return False
    if "holdout" in name_low:
        return True
    return any(name_low.startswith(pref) for pref in HELDOUT_CORPUS_PREFIXES)


def discover_bench_cache(explicit: Path | None = None, env: dict[str, str] | None = None) -> Path:
    """Resolve wake-bench corpus cache portably (explicit > QUACK_EVAL_CACHE > QUACK_WAKE_BENCH_DIR > ~/.cache)."""
    if explicit is not None:
        return Path(explicit).expanduser()
    env_map = os.environ if env is None else env
    for key in ("QUACK_EVAL_CACHE", "QUACK_WAKE_BENCH_DIR"):
        raw = env_map.get(key, "").strip()
        if raw:
            return Path(raw).expanduser()
    candidates = [
        Path.home() / ".cache" / "quack-eval-cache",
        Path.home() / ".cache" / "quack-wake-bench",
    ]
    # Prefer an existing portable cache that already has dedicated holdout corpora hydrated.
    for cand in candidates:
        data_dir = cand / "data"
        if data_dir.is_dir() and any(is_holdout_corpus_path(p) for p in data_dir.rglob("*") if p.is_file()):
            return cand
    for cand in candidates:
        if (cand / "data").is_dir():
            return cand
    return Path.home() / ".cache" / "quack-wake-bench"


def sha256_file(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def recordings_sha256(files: list[Path]) -> str:
    """Names one set of recordings, so that two results can be told to come from the same one."""
    return hashlib.sha256("".join(f"{p.name}:{sha256_file(p)}\n" for p in files).encode()).hexdigest()


def wake_pack_sha256(pack_dir: Path) -> str:
    """Identity of a wake pack: every file in it except notes the app never reads.

    The installer on each display computes the same digest and accepts only the pack a release was measured with.
    """
    files = {p.relative_to(pack_dir).as_posix(): p for p in pack_dir.rglob("*") if (p.is_symlink() or p.is_file()) and p.name not in WAKE_NOTES}
    lines = "".join(f"{'not a regular file' if p.is_symlink() else sha256_file(p)}  {name}\n" for name, p in sorted(files.items()))
    return hashlib.sha256(lines.encode()).hexdigest()


def measured_on_unseen_audio(metrics: dict[str, Any]) -> bool:
    """The pack provably never trained on the audio it was scored with: its own training manifest excluded every
    match, or every recording was pinned by content as newer than the pack. File names prove nothing."""
    audit = metrics.get("leakage_audit") or {}
    return audit.get("manifest_verified") is True or audit.get("pinned_corpora") is True


def household_pack_args(baseline: dict[str, Any] | None) -> list[str]:
    """Let the benchmark score the household's own pack, which has no training manifest, on recordings newer than it."""
    voice = (baseline or {}).get("voice_reference") or {}
    corpora = (voice.get("wake_unseen_corpora") or {}).values()
    return ["--household-pack", voice.get("wake_pack_sha256") or "", *(arg for sha in corpora for arg in ("--unseen-corpus", sha))]


def known_household_false_wakes(scorecard: dict[str, Any], baseline: dict[str, Any] | None) -> str | None:
    """Mark the false-wake check `known` when the household already runs this exact pack. Returns the shortfall.

    WHY: on audio it never trained on, the installed pack wakes falsely more often than the limit allows.
    Refusing to ship the same files again protects no one. Another pack, a worse result, too little audio,
    audio the pack may have trained on, a missing check or a second red one still fails.
    """
    household_pack = ((baseline or {}).get("voice_reference") or {}).get("wake_pack_sha256")
    household_faph = ((baseline or {}).get("measured_metrics") or {}).get("faph")
    metrics, checks = scorecard.get("metrics") or {}, scorecard.get("gates") or []
    red = [g for g in checks if g.get("status") != "pass"]
    numbers = [metrics.get("faph"), household_faph, metrics.get("unique_audio_hours"), metrics.get("requested_neg_hours")]
    if (not household_pack or metrics.get("pack_sha256") != household_pack or not measured_on_unseen_audio(metrics)
            or not WAKE_CHECKS <= {g.get("id") for g in checks}
            or [(g.get("id"), g.get("status")) for g in red] != [("whisper-wake-faph", "fail")]
            or [scorecard.get(k) for k in ("failed", "blocked", "skipped")] != [1, 0, 0]
            or any(type(n) not in (int, float) or not math.isfinite(n) for n in numbers)):
        return None
    faph, limit, heard, wanted = numbers
    if not (0 <= faph <= limit and 0 < wanted and wanted * 0.99 <= heard):
        return None
    red[0]["status"] = "known"
    return f"{faph:.2f} false wakes an hour on unseen audio (the household's own wake pack)"


def pcm_content_sha256(samples: Any) -> str:
    """Content-address 16 kHz mono float32/int16 PCM so duplicate/symlinked clips are never double-counted."""
    if hasattr(samples, "tobytes") and hasattr(samples, "dtype"):
        import numpy as np

        arr = np.asarray(samples, dtype=np.float32).reshape(-1)
        q = np.rint(np.clip(arr, -1.0, 1.0) * 32767.0).astype("<i2")
        return hashlib.sha256(q.tobytes()).hexdigest()
    vals = [max(-32768, min(32767, int(round(max(-1.0, min(1.0, float(v))) * 32767.0)))) for v in samples]
    return hashlib.sha256(struct.pack(f"<{len(vals)}h", *vals)).hexdigest()


def clip_pcm_hashes(samples: Any) -> set[str]:
    """Return full-clip + 6 s chunk PCM SHA-256 hashes matching `compile_whisper_wake_pack.py`."""
    n = len(samples)
    out = {pcm_content_sha256(samples[:MAX_BENCH_CLIP_SAMPLES])}
    if n >= MIN_CLIP_SAMPLES:
        for start in range(0, n, MAX_COMPILER_CHUNK_SAMPLES):
            seg = samples[start : start + MAX_COMPILER_CHUNK_SAMPLES]
            if len(seg) >= MIN_CLIP_SAMPLES:
                out.add(pcm_content_sha256(seg))
    return out


def load_train_cal_pcm_manifest(
    pack_dir: Path,
    *,
    allow_legacy_pack: bool = False,
    require_manifest: bool = False,
) -> tuple[frozenset[str], bool, str]:
    """Load `train_cal_pcm_hashes.json` emitted by `compile_whisper_wake_pack.py`.

    Fails closed when the manifest is corrupt or missing unless `allow_legacy_pack=True` and
    `require_manifest=False` (pre-manifest pack opt-in, reporting `manifest_verified=False`).
    """
    mpath = pack_dir / TRAIN_CAL_MANIFEST_NAME
    if not mpath.is_file():
        if allow_legacy_pack and not require_manifest:
            return frozenset(), False, "legacy_pack_unverified"
        raise FileNotFoundError(
            f"missing {mpath}: WhisperWake pack lacks train/cal PCM leakage manifest; "
            "recompile with packaging/wake-pack/compile_whisper_wake_pack.py or pass "
            "--allow-legacy-pack for pre-manifest packs"
        )
    data = json.loads(mpath.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise ValueError(f"{mpath}: unsupported schema_version={data.get('schema_version')!r}")
    if data.get("hash_format") != "sha256_pcm16le_16khz_mono":
        raise ValueError(f"{mpath}: unsupported hash_format={data.get('hash_format')!r}")
    raw_hashes = data.get("hashes")
    if not isinstance(raw_hashes, list) or not raw_hashes:
        raise ValueError(f"{mpath}: manifest hashes must be a non-empty list")
    cleaned: set[str] = set()
    for h in raw_hashes:
        if not isinstance(h, str) or not _SHA256_HEX_RE.fullmatch(h):
            raise ValueError(f"{mpath}: invalid sha256 entry {h!r}")
        cleaned.add(h)
    return frozenset(cleaned), True, "verified"


def resample_bandlimited_f32(samples: Any, src_rate: int, dst_rate: int = SAMPLE_RATE) -> Any:
    """Anti-aliased FFT bandlimited resampler matching `quack-board-calibrator.py` (no `np.interp`)."""
    import numpy as np

    x = np.asarray(samples, dtype=np.float64).reshape(-1)
    n_in = len(x)
    if src_rate == dst_rate or n_in == 0:
        return x.astype(np.float32)
    if src_rate <= 0 or dst_rate <= 0:
        raise ValueError(f"invalid sample rates src={src_rate} dst={dst_rate}")
    n_out = max(1, int(round(n_in * dst_rate / src_rate)))
    xf = np.fft.rfft(x)
    yf = np.zeros(n_out // 2 + 1, dtype=np.complex128)
    k_copy = min(len(xf), len(yf))
    taper = np.ones(k_copy, dtype=np.float64)
    roll = max(4, int(round(0.04 * k_copy)))
    if k_copy > roll:
        t = np.linspace(0.0, math.pi, roll, dtype=np.float64)
        taper[k_copy - roll :] = 0.5 * (1.0 + np.cos(t))
    yf[:k_copy] = xf[:k_copy] * taper * (n_out / n_in)
    return np.fft.irfft(yf, n=n_out).astype(np.float32)


def read_validated_htf_f32_16k(path: Path) -> Any:
    """Read and validate `htf.wav` with size/channel/rate/finiteness/energy parity to `board_profile.rs`."""
    import numpy as np
    import soundfile as sf

    st = path.stat()
    if st.st_size < 44 or st.st_size > MAX_HTF_WAV_BYTES:
        raise ValueError(f"{path}: HTF wav size {st.st_size} outside [44, {MAX_HTF_WAV_BYTES}]")
    info = sf.info(str(path))
    if not (1 <= info.channels <= 8):
        raise ValueError(f"{path}: unsupported HTF channel count {info.channels}")
    if not (MIN_HTF_WAV_RATE <= info.samplerate <= MAX_HTF_WAV_RATE):
        raise ValueError(f"{path}: unsupported HTF sample rate {info.samplerate}")
    if info.frames <= 0 or info.frames > 4 * MAX_HTF_WAV_RATE:
        raise ValueError(f"{path}: HTF frame count {info.frames} out of bounds")

    data, sr = sf.read(str(path), dtype="float32")
    if data.ndim > 1:
        data = data[:, 0]
    if len(data) == 0 or not bool(np.all(np.isfinite(data))):
        raise ValueError(f"{path}: HTF contains empty or non-finite samples")
    if sr != SAMPLE_RATE:
        data = resample_bandlimited_f32(data, int(sr), SAMPLE_RATE)
        if not bool(np.all(np.isfinite(data))):
            raise ValueError(f"{path}: resampled HTF contains non-finite samples")
    if len(data) > MAX_HTF_SAMPLES:
        data = data[:MAX_HTF_SAMPLES]
    energy = float(np.sum(data.astype(np.float64) ** 2))
    if not math.isfinite(energy) or energy <= 1e-12:
        raise ValueError(f"{path}: HTF has zero energy")
    return (data / math.sqrt(energy)).astype(np.float32)


def _is_finite_num(v: Any) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(float(v))


def validate_htf_wav_stdlib(path: Path) -> None:
    """Pure-stdlib validation of HTF WAV header, bounds, finiteness, and non-zero energy."""
    import struct

    st = path.stat()
    if st.st_size < 44 or st.st_size > MAX_HTF_WAV_BYTES:
        raise ValueError(f"{path}: HTF wav size {st.st_size} outside [44, {MAX_HTF_WAV_BYTES}]")
    raw = path.read_bytes()
    if len(raw) < 44 or raw[:4] != b"RIFF" or raw[8:12] != b"WAVE":
        raise ValueError(f"{path}: invalid RIFF/WAVE header")
    off = 12
    fmt_code = channels = rate = bits = None
    pcm_bytes = None
    while off + 8 <= len(raw):
        cid = raw[off : off + 4]
        (csize,) = struct.unpack_from("<I", raw, off + 4)
        off += 8
        chunk = raw[off : off + csize]
        off += csize + (csize & 1)
        if cid == b"fmt " and len(chunk) >= 16:
            fmt_code, channels, rate, _, _, bits = struct.unpack_from("<HHIIHH", chunk, 0)
        elif cid == b"data":
            pcm_bytes = chunk
    if fmt_code is None or pcm_bytes is None or not channels or not rate or not bits:
        raise ValueError(f"{path}: missing fmt/data chunks")
    if not (1 <= channels <= 8):
        raise ValueError(f"{path}: unsupported HTF channel count {channels}")
    if not (MIN_HTF_WAV_RATE <= rate <= MAX_HTF_WAV_RATE):
        raise ValueError(f"{path}: unsupported HTF sample rate {rate}")
    bps = bits // 8
    if bps <= 0 or (fmt_code == 3 and bits != 32) or (fmt_code == 1 and bits not in (16, 24, 32)) or fmt_code not in (1, 3):
        raise ValueError(f"{path}: unsupported HTF WAV fmt={fmt_code} bits={bits}")
    n_frames = len(pcm_bytes) // (channels * bps)
    if n_frames <= 0 or n_frames > 4 * MAX_HTF_WAV_RATE:
        raise ValueError(f"{path}: HTF frame count {n_frames} out of bounds")
    # Inspect channel 0 samples for finiteness and non-zero energy.
    energy = 0.0
    stride = channels * bps
    max_check = min(n_frames, MAX_HTF_SAMPLES * max(1, (rate + SAMPLE_RATE - 1) // SAMPLE_RATE))
    for i in range(max_check):
        pos = i * stride
        if fmt_code == 3:
            (val,) = struct.unpack_from("<f", pcm_bytes, pos)
            if not math.isfinite(val):
                raise ValueError(f"{path}: HTF contains non-finite float sample")
        elif bits == 16:
            (s16,) = struct.unpack_from("<h", pcm_bytes, pos)
            val = s16 / 32768.0
        elif bits == 24:
            b0, b1, b2 = pcm_bytes[pos], pcm_bytes[pos + 1], pcm_bytes[pos + 2]
            s24 = b0 | (b1 << 8) | (b2 << 16)
            if s24 >= 0x800000:
                s24 -= 0x1000000
            val = s24 / 8_388_608.0
        else:
            (s32,) = struct.unpack_from("<i", pcm_bytes, pos)
            val = s32 / 2_147_483_648.0
        energy += val * val
    if not math.isfinite(energy) or energy <= 1e-12:
        raise ValueError(f"{path}: HTF has zero energy")


def load_validated_board_profile(
    repo_root: Path,
    *,
    board: str,
    profile_path: Path | None = None,
    preset: str | None = None,
) -> dict[str, Any]:
    """Load and validate `acoustic-profile.json` + optional `htf.wav` with full `board_profile.rs` parity."""
    if profile_path is not None:
        path = profile_path.resolve()
    else:
        b = str(board).strip()
        if not b or b in (".", "..") or "/" in b or "\\" in b or not _SAFE_BOARD_NAME_RE.fullmatch(b):
            raise ValueError(f"unsafe board identifier: {board!r}")
        boards_root = (repo_root / "os" / "boards").resolve()
        path = (boards_root / b / "acoustic-profile.json").resolve()
        if not path.is_relative_to(boards_root):
            raise ValueError(f"board path escaped os/boards: {board!r}")
    if not path.is_file():
        raise FileNotFoundError(f"board acoustic profile not found: {path}")

    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise ValueError(f"{path}: unsupported schema_version={data.get('schema_version')!r}")
    bname = str(data.get("board") or "").strip()
    if not bname:
        raise ValueError(f"{path}: board must be non-empty")
    if data.get("sample_rate_hz") != SAMPLE_RATE:
        raise ValueError(f"{path}: sample_rate_hz={data.get('sample_rate_hz')!r} unsupported (expected {SAMPLE_RATE})")
    mic_ch = data.get("mic_channels")
    if not isinstance(mic_ch, int) or isinstance(mic_ch, bool) or not (1 <= mic_ch <= 8):
        raise ValueError(f"{path}: mic_channels={mic_ch!r} out of range 1..=8")
    spacing = data.get("mic_spacing_m")
    if not _is_finite_num(spacing) or float(spacing) <= 0.0 or float(spacing) > 2.0:
        raise ValueError(f"{path}: invalid mic_spacing_m={spacing!r}")
    sos = data.get("speed_of_sound_mps")
    if not _is_finite_num(sos) or not (250.0 <= float(sos) <= 450.0):
        raise ValueError(f"{path}: invalid speed_of_sound_mps={sos!r}")
    cal_status = str(data.get("calibration_status") or "")
    if cal_status not in ("parametric", "measured"):
        raise ValueError(f"{path}: invalid calibration_status={cal_status!r}")

    seen_ch: set[int] = set()
    for ch in data.get("speaker_channels") or []:
        if not isinstance(ch, dict):
            raise ValueError(f"{path}: invalid speaker_channels entry")
        mc = ch.get("mic_channel")
        if not isinstance(mc, int) or isinstance(mc, bool) or mc < 0 or mc >= mic_ch or mc in seen_ch:
            raise ValueError(f"{path}: invalid or duplicate speaker_channels mic_channel={mc!r}")
        seen_ch.add(mc)
        if not _is_finite_num(ch.get("coupling_db")):
            raise ValueError(f"{path}: non-finite speaker_channels coupling_db")
        ed = ch.get("extra_delay_samples", 0.0)
        if not _is_finite_num(ed) or abs(float(ed)) > 160.0:
            raise ValueError(f"{path}: invalid extra_delay_samples={ed!r}")
        cd = ch.get("delay_ms")
        if cd is not None and (not isinstance(cd, int) or isinstance(cd, bool) or cd < 0 or cd > MAX_DELAY_MS):
            raise ValueError(f"{path}: invalid speaker_channels delay_ms={cd!r}")

    presets = data.get("presets")
    default_preset = data.get("default_preset")
    if not isinstance(presets, dict) or default_preset not in presets:
        raise ValueError(f"{path}: default_preset {default_preset!r} not in presets")
    for pname, ps in presets.items():
        if not isinstance(ps, dict):
            raise ValueError(f"{path}: invalid preset {pname!r}")
        for fkey in ("coupling_db", "nonlinear_drive", "direct_to_reverb_db", "noise_dbfs"):
            if not _is_finite_num(ps.get(fkey)):
                raise ValueError(f"{path}: preset {pname!r} invalid {fkey}")
        if float(ps["nonlinear_drive"]) < 0.0:
            raise ValueError(f"{path}: preset {pname!r} negative nonlinear_drive")
        if not isinstance(ps.get("delay_ms"), int) or isinstance(ps.get("delay_ms"), bool) or not (0 <= ps["delay_ms"] <= MAX_DELAY_MS):
            raise ValueError(f"{path}: preset {pname!r} invalid delay_ms")
        if not isinstance(ps.get("rt60_ms"), int) or isinstance(ps.get("rt60_ms"), bool) or not (0 <= ps["rt60_ms"] <= MAX_RT60_MS):
            raise ValueError(f"{path}: preset {pname!r} invalid rt60_ms")
        seed = ps.get("seed")
        if not isinstance(seed, int) or isinstance(seed, bool) or not (0 <= seed <= (1 << 64) - 1):
            raise ValueError(f"{path}: preset {pname!r} missing or invalid seed={seed!r}")

    measured = data.get("measured") or {}
    if not isinstance(measured, dict):
        raise ValueError(f"{path}: invalid measured block")
    if measured.get("bulk_delay_ms") is not None and (
        not isinstance(measured["bulk_delay_ms"], int) or isinstance(measured["bulk_delay_ms"], bool) or not (0 <= measured["bulk_delay_ms"] <= MAX_DELAY_MS)
    ):
        raise ValueError(f"{path}: invalid measured.bulk_delay_ms")
    if measured.get("rt60_ms") is not None and (
        not isinstance(measured["rt60_ms"], int) or isinstance(measured["rt60_ms"], bool) or not (0 <= measured["rt60_ms"] <= MAX_RT60_MS)
    ):
        raise ValueError(f"{path}: invalid measured.rt60_ms")
    if measured.get("coupling_db") is not None and not _is_finite_num(measured["coupling_db"]):
        raise ValueError(f"{path}: invalid measured.coupling_db")
    if measured.get("nonlinear_drive") is not None and (
        not _is_finite_num(measured["nonlinear_drive"]) or float(measured["nonlinear_drive"]) < 0.0
    ):
        raise ValueError(f"{path}: invalid measured.nonlinear_drive")
    if measured.get("direct_to_reverb_db") is not None and (
        not _is_finite_num(measured["direct_to_reverb_db"])
        or not (-20.0 <= float(measured["direct_to_reverb_db"]) <= 40.0)
    ):
        raise ValueError(f"{path}: invalid measured.direct_to_reverb_db")
    if measured.get("noise_dbfs") is not None and (
        not _is_finite_num(measured["noise_dbfs"])
        or not (-120.0 <= float(measured["noise_dbfs"]) <= -10.0)
    ):
        raise ValueError(f"{path}: invalid measured.noise_dbfs")
    thd_map = measured.get("thd_pct_by_volume")
    if thd_map is not None:
        if not isinstance(thd_map, dict):
            raise ValueError(f"{path}: invalid measured.thd_pct_by_volume")
        for vol_k, thd_v in thd_map.items():
            if not _is_finite_num(thd_v) or float(thd_v) < 0.0:
                raise ValueError(f"{path}: invalid measured.thd_pct_by_volume[{vol_k!r}]={thd_v!r}")

    def _validate_rel_htf(rel_str: str) -> Path:
        rel_p = Path(rel_str)
        if rel_p.is_absolute() or ".." in rel_p.parts:
            raise ValueError(f"{path}: unsafe htf_wav path: {rel_str!r}")
        base_resolved = path.parent.resolve()
        cand = (base_resolved / rel_p).resolve()
        if not cand.is_relative_to(base_resolved):
            raise ValueError(f"{path}: htf_wav escaped board directory after canonicalization: {rel_str!r}")
        if not cand.is_file():
            raise FileNotFoundError(f"{path}: referenced htf_wav missing: {cand}")
        validate_htf_wav_stdlib(cand)
        return cand

    # Mirror `board_profile.rs::from_json_str`: eagerly validate `measured.htf_wav` whenever set.
    measured_htf_rel = measured.get("htf_wav")
    if isinstance(measured_htf_rel, str) and measured_htf_rel.strip():
        _validate_rel_htf(measured_htf_rel.strip())

    preset_name = preset or default_preset
    if preset_name not in presets:
        raise ValueError(f"{path}: preset {preset_name!r} not in {sorted(presets)}")
    spec = dict(presets[preset_name])
    is_default_preset = preset_name == default_preset
    explicit_htf = spec.get("htf_wav")
    has_explicit_htf = isinstance(explicit_htf, str) and bool(explicit_htf.strip())
    use_measured_override = is_default_preset and not has_explicit_htf and cal_status == "measured"
    htf_rel = explicit_htf if has_explicit_htf else (measured.get("htf_wav") if use_measured_override else None)
    htf_path: Path | None = None
    htf_sha256: str | None = None
    if isinstance(htf_rel, str) and htf_rel.strip():
        cand = _validate_rel_htf(htf_rel.strip())
        htf_path = cand
        htf_sha256 = sha256_file(cand)

    return {
        "board": bname,
        "profile_path": str(path),
        "profile_sha256": sha256_file(path),
        "preset": str(preset_name),
        "calibration_status": cal_status,
        "coupling_db": float(measured["coupling_db"] if use_measured_override and measured.get("coupling_db") is not None else spec["coupling_db"]),
        "nonlinear_drive": float(measured["nonlinear_drive"] if use_measured_override and measured.get("nonlinear_drive") is not None else spec["nonlinear_drive"]),
        "delay_ms": int(measured["bulk_delay_ms"] if use_measured_override and measured.get("bulk_delay_ms") is not None else spec["delay_ms"]),
        "rt60_ms": int(measured["rt60_ms"] if use_measured_override and measured.get("rt60_ms") is not None else spec["rt60_ms"]),
        "direct_to_reverb_db": float(measured["direct_to_reverb_db"] if use_measured_override and measured.get("direct_to_reverb_db") is not None else spec["direct_to_reverb_db"]),
        "noise_dbfs": float(measured["noise_dbfs"] if use_measured_override and measured.get("noise_dbfs") is not None else spec["noise_dbfs"]),
        "seed": int(spec["seed"]),
        "htf_path": str(htf_path) if htf_path else None,
        "htf_sha256": htf_sha256,
    }


def window_rms_norm_parity(
    samples: Any,
    target_rms: float = WINDOW_RMS_TARGET,
    max_gain: float = WINDOW_RMS_DEFAULT_MAX_GAIN,
) -> Any:
    """Bit-accurate match to `crates/wakeword/src/fbank.rs::window_rms_normalize`."""
    if hasattr(samples, "dtype"):
        import numpy as np

        xf = np.asarray(samples, dtype=np.float32)
        if len(xf) == 0:
            return xf
        rms = float(np.sqrt(np.mean(xf * xf)))
        if rms < WINDOW_RMS_MIN_SPEECH_FLOOR:
            return xf
        cap = min(max(float(max_gain), 1.0), WINDOW_RMS_DEFAULT_MAX_GAIN)
        gain = min(cap, max(0.5, float(target_rms) / rms))
        return np.clip(xf * gain, -1.0, 1.0).astype(np.float32)
    vals = [float(v) for v in samples]
    if not vals:
        return []
    rms = math.sqrt(sum(v * v for v in vals) / len(vals))
    if rms < WINDOW_RMS_MIN_SPEECH_FLOOR:
        return vals
    cap = min(max(float(max_gain), 1.0), WINDOW_RMS_DEFAULT_MAX_GAIN)
    gain = min(cap, max(0.5, float(target_rms) / rms))
    return [max(-1.0, min(1.0, v * gain)) for v in vals]


def effective_media_threshold_parity(
    base_threshold: float,
    media_delta: float,
    *,
    media_playing: bool = True,
    pre_agc_bleed_dbfs: float | None = None,
) -> float:
    """Bit-accurate match to `crates/wakeword/src/whisper_wake.rs::effective_threshold_with_bleed`."""
    if not media_playing:
        return float(base_threshold)
    low_bleed = pre_agc_bleed_dbfs is not None and math.isfinite(pre_agc_bleed_dbfs) and pre_agc_bleed_dbfs <= WHISPER_WAKE_LOW_BLEED_DBFS
    if low_bleed:
        return float(base_threshold)
    eff_delta = min(max(float(media_delta), 0.0), WHISPER_WAKE_MAX_MEDIA_DELTA) if math.isfinite(media_delta) else 0.0
    return float(base_threshold) + eff_delta


def _read_audio_clip_16k(path: Path) -> Any | None:
    """Read a WAV/FLAC/OGG audio clip as 16 kHz mono float32 (numpy if installed, stdlib wave fallback)."""
    try:
        import numpy as np
        import soundfile as sf

        data, sr = sf.read(str(path), dtype="float32")
        if data.ndim > 1:
            data = data[:, 0]
        if int(sr) != SAMPLE_RATE and len(data) > 1:
            data = resample_bandlimited_f32(data, int(sr), SAMPLE_RATE)
        return np.asarray(data[:MAX_BENCH_CLIP_SAMPLES], dtype=np.float32)
    except Exception:
        pass
    if path.suffix.lower() != ".wav":
        return None
    try:
        from array import array

        with wave.open(str(path), "rb") as wf:
            sr, sw, ch = wf.getframerate(), wf.getsampwidth(), wf.getnchannels()
            raw = wf.readframes(wf.getnframes())
        if sw != 2:
            return None
        n_samp = len(raw) // 2
        ints = struct.unpack(f"<{n_samp}h", raw)
        if ch > 1:
            ints = ints[::ch]
        vals = [v / 32768.0 for v in ints[:MAX_BENCH_CLIP_SAMPLES]]
        if sr != SAMPLE_RATE and len(vals) > 1:
            n_out = max(1, int(round(len(vals) * SAMPLE_RATE / sr)))
            scale = (len(vals) - 1) / max(1, n_out - 1)
            vals = [
                vals[int(i * scale)] * (1.0 - (i * scale - int(i * scale)))
                + vals[min(len(vals) - 1, int(i * scale) + 1)] * (i * scale - int(i * scale))
                for i in range(n_out)
            ]
        return array("f", vals[:MAX_BENCH_CLIP_SAMPLES])
    except Exception:
        return None


def _iter_parquet_clips_16k(pq_path: Path) -> Any:
    """Lazily yield 16 kHz mono float32 clips from a parquet table with an `audio` column."""
    import numpy as np
    import pyarrow.parquet as pq
    import soundfile as sf

    pf = pq.ParquetFile(pq_path)
    if "audio" not in pf.schema_arrow.names:
        return
    for batch in pf.iter_batches(batch_size=32, columns=["audio"]):
        for row in batch.column("audio").to_pylist():
            raw_b = row["bytes"] if isinstance(row, dict) else row
            if not raw_b:
                continue
            try:
                audio, sr = sf.read(io.BytesIO(raw_b), dtype="float32")
            except Exception:
                continue
            if audio.ndim > 1:
                audio = audio[:, 0]
            if int(sr) != SAMPLE_RATE and len(audio) > 1:
                audio = resample_bandlimited_f32(audio, int(sr), SAMPLE_RATE)
            if len(audio) < MIN_CLIP_SAMPLES:
                continue
            yield pq_path.stem, np.asarray(audio[:MAX_BENCH_CLIP_SAMPLES], dtype=np.float32)


def iter_heldout_cache_clips(
    bench_cache: Path,
    *,
    train_cal_hashes: frozenset[str],
    stats_out: dict[str, Any] | None = None,
    only: frozenset[str] | None = None,
) -> Any:
    """Real held-out negative clip loader shared by `quack-wake-bench.py` and self-tests.

    `only` names files by SHA-256 for a pack without a training manifest, and nothing else is loaded.

    Discovers held-out parquets & raw audio (`holdout/` dirs, `*holdout*`, `wake_holdout_*`,
    `fleurs_*_test`, `librispeech_test_clean`, `audioset*`, `esc50*`, `musan*`, `dipco*`),
    excludes EVERY PCM SHA-256 present in `train_cal_hashes` (both full clip and 6 s chunks),
    and deduplicates remaining clips by PCM content SHA-256.
    """
    data_dir = bench_cache / "data"
    dedicated_pqs: list[Path] = []
    dedicated_audio: list[Path] = []
    shared_pqs: list[Path] = []
    excluded_train_cal_files: list[str] = []
    seen_files: set[Path] = set()

    if data_dir.is_dir():
        for ext in ("*.parquet", "*.wav", "*.flac", "*.ogg"):
            for p in sorted(data_dir.rglob(ext)):
                if not p.is_file():
                    continue
                rp = p.resolve()
                if rp in seen_files:
                    continue
                seen_files.add(rp)
                if only is not None:
                    if sha256_file(rp) in only:
                        (dedicated_pqs if rp.suffix.lower() == ".parquet" else dedicated_audio).append(p)
                    continue
                is_ho = is_holdout_corpus_path(p) or is_holdout_corpus_path(rp)
                if p.suffix.lower() == ".parquet":
                    if is_ho:
                        dedicated_pqs.append(p)
                    elif p.name.lower() in TRAIN_CAL_PARQUETS:
                        shared_pqs.append(p)
                elif is_ho:
                    dedicated_audio.append(p)

    has_dedicated = bool(dedicated_pqs or dedicated_audio)
    if has_dedicated:
        excluded_train_cal_files = [p.name for p in shared_pqs]
        active_pqs = dedicated_pqs
    else:
        active_pqs = shared_pqs

    stats: dict[str, Any] = {
        "dedicated_holdout_only": has_dedicated,
        "pinned_corpora": only is not None and has_dedicated,
        "files": [str(p) for p in (*active_pqs, *dedicated_audio)],
        "excluded_train_cal_files": excluded_train_cal_files,
        "corpora_loaded": [p.name for p in active_pqs] + ([f"holdout_audio({len(dedicated_audio)})"] if dedicated_audio else []),
        "manifest_excluded_clips": 0,
        "content_dedup_dropped": 0,
    }
    if stats_out is not None:
        stats_out.clear()
        stats_out.update(stats)

    seen_pcm: set[str] = set()

    def _accept(clip: Any) -> bool:
        if len(clip) < MIN_CLIP_SAMPLES:
            return False
        hashes = clip_pcm_hashes(clip)
        if train_cal_hashes and (hashes & train_cal_hashes):
            stats["manifest_excluded_clips"] += 1
            if stats_out is not None:
                stats_out["manifest_excluded_clips"] = stats["manifest_excluded_clips"]
            return False
        primary = pcm_content_sha256(clip[:MAX_BENCH_CLIP_SAMPLES])
        if primary in seen_pcm:
            stats["content_dedup_dropped"] += 1
            if stats_out is not None:
                stats_out["content_dedup_dropped"] = stats["content_dedup_dropped"]
            return False
        seen_pcm.add(primary)
        return True

    for ap in dedicated_audio:
        clip = _read_audio_clip_16k(ap)
        if clip is not None and _accept(clip):
            yield ap.parent.name, clip

    active_iters = [_iter_parquet_clips_16k(p) for p in active_pqs]
    while active_iters:
        next_iters = []
        for it in active_iters:
            try:
                label, clip = next(it)
            except StopIteration:
                continue
            if _accept(clip):
                yield label, clip
            next_iters.append(it)
        active_iters = next_iters


def verify_aec3_cache_provenance(
    cache_root: Path,
    *,
    conditions: tuple[tuple[str, float, float], ...],
    pos_wavs: list[Path],
    board_profile: dict[str, Any],
) -> tuple[bool, str, float | None]:
    """Verify real WebRTC AEC3 cache provenance (board, preset, profile/HTF SHA-256, input & output WAV digests)."""
    mean_erle_vals: list[float] = []
    want_board = board_profile["board"]
    want_preset = board_profile["preset"]
    want_prof_sha = board_profile["profile_sha256"]
    want_htf_sha = board_profile.get("htf_sha256")
    in_shas = {wp.name: sha256_file(wp) for wp in pos_wavs}

    for cond_id, m_db, s_db in conditions:
        cdir = cache_root / cond_id
        meta_path = cdir / "meta.json"
        if not meta_path.is_file():
            return False, f"missing {cond_id}/meta.json", None
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            return False, f"corrupt {cond_id}/meta.json: {exc}", None
        if meta.get("aec3_backend") != "webrtc-aec3":
            return False, f"{cond_id}: non-webrtc backend {meta.get('aec3_backend')!r}", None
        if meta.get("wake_tap") != "linear":
            return False, f"{cond_id}: not recorded from the signal the wake model hears", None
        if meta.get("board") != want_board:
            return False, f"{cond_id}: board mismatch ({meta.get('board')!r} != {want_board!r})", None
        if meta.get("preset") != want_preset:
            return False, f"{cond_id}: preset mismatch ({meta.get('preset')!r} != {want_preset!r})", None
        if meta.get("profile_sha256") != want_prof_sha:
            return False, f"{cond_id}: profile_sha256 mismatch", None
        if meta.get("htf_sha256") != want_htf_sha:
            return False, f"{cond_id}: htf_sha256 mismatch", None
        if abs(float(meta.get("music_dbfs", 999.0)) - m_db) > 0.05 or abs(float(meta.get("speech_dbfs", 999.0)) - s_db) > 0.05:
            return False, f"{cond_id}: music/speech level mismatch", None
        files_by_name = {
            f.get("file"): f for f in (meta.get("files") or []) if isinstance(f, dict) and f.get("file")
        }
        for wp in pos_wavs:
            out_wav = cdir / wp.name
            if not out_wav.is_file():
                return False, f"{cond_id}: missing {wp.name}", None
            fmeta = files_by_name.get(wp.name)
            if not isinstance(fmeta, dict):
                return False, f"{cond_id}: missing provenance row for {wp.name}", None
            if fmeta.get("input_sha256") != in_shas[wp.name]:
                return False, f"{cond_id}: input_sha256 mismatch for {wp.name}", None
            if fmeta.get("output_sha256") != sha256_file(out_wav):
                return False, f"{cond_id}: output_sha256 mismatch for {wp.name}", None
        if isinstance(meta.get("mean_erle_db"), (int, float)) and math.isfinite(float(meta["mean_erle_db"])):
            mean_erle_vals.append(float(meta["mean_erle_db"]))

    mean_erle = round(sum(mean_erle_vals) / len(mean_erle_vals), 2) if mean_erle_vals else None
    return True, "verified", mean_erle


def compute_exact_frr_at_faph_curve(
    neg_events: list[tuple[int, float]],
    neg_hours: float,
    pos_scores: list[float],
    music_pos_scores: list[float],
    *,
    target_faphs: tuple[float, ...],
    cooldown_samples: int,
    nominal_threshold: float,
    poisson_upper_95_fn: Any,
    count_triggers_fn: Any,
    black_magic_target_faph: float = 0.10,
    unique_audio_hours: float | None = None,
    requested_neg_hours: float | None = None,
) -> tuple[dict[str, dict[str, Any]], dict[str, Any]]:
    """Compute FRR @ fixed FAPH curve using exact representable floats (`math.nextafter`, zero rounding loss)."""
    hours = max(float(neg_hours), 1e-6)
    unique_h = hours if unique_audio_hours is None else max(float(unique_audio_hours), 0.0)
    ordered = sorted(neg_events, key=lambda pair: pair[0])
    uniq_scores = sorted({float(sc) for _, sc in ordered})
    # Exact representable candidate thresholds strictly above each observed score via math.nextafter.
    candidates = [float(nominal_threshold)]
    for sc in uniq_scores:
        candidates.append(math.nextafter(sc, math.inf))
    if uniq_scores:
        candidates.append(math.nextafter(uniq_scores[0], -math.inf))
        candidates.append(math.nextafter(uniq_scores[-1], math.inf))
    candidates = sorted(set(candidates))

    def _frr_at(scores: list[float], t: float) -> float | None:
        if not scores:
            return None
        missed = sum(1 for sc in scores if sc < t)
        return round(missed / float(len(scores)), 4)

    curve: dict[str, dict[str, Any]] = {}
    all_pos = [*pos_scores, *music_pos_scores]
    for target in target_faphs:
        chosen_thr = candidates[-1]
        for cand_thr in candidates:
            fa = count_triggers_fn(ordered, cand_thr, cooldown_samples)
            if (fa / hours) <= target + 1e-12:
                chosen_thr = cand_thr
                break
        # Re-verify counts at the exact serialized IEEE-754 float value (zero rounding drift!).
        serialized_thr = float(json.loads(json.dumps(chosen_thr)))
        verified_fa = count_triggers_fn(ordered, serialized_thr, cooldown_samples)
        achieved_faph = verified_fa / hours
        curve[f"{target:.2f}"] = {
            "target_faph": target,
            "threshold": serialized_thr,
            "false_alarms": verified_fa,
            "achieved_faph": round(achieved_faph, 4),
            "faph_95ci_upper": round(poisson_upper_95_fn(verified_fa) / hours, 4),
            "frr_standard": _frr_at(pos_scores, serialized_thr),
            "frr_wake_over_music_aec3": _frr_at(music_pos_scores, serialized_thr),
            "frr_combined": _frr_at(all_pos, serialized_thr),
        }

    bm = curve.get(f"{black_magic_target_faph:.2f}", {})
    bm_fa = int(bm.get("false_alarms", 0))
    bm_upper = round(poisson_upper_95_fn(bm_fa) / hours, 4)
    nom_fa = count_triggers_fn(ordered, float(nominal_threshold), cooldown_samples)
    nom_upper = round(poisson_upper_95_fn(nom_fa) / hours, 4)
    min_req = float(requested_neg_hours) if requested_neg_hours is not None else 10.0
    black_magic = {
        "target_faph": black_magic_target_faph,
        "neg_hours_measured": round(hours, 4),
        "unique_audio_hours": round(unique_h, 4),
        "exposure_10h_met": unique_h >= 9.95,
        "requested_exposure_met": unique_h >= min_req * 0.99,
        "threshold_at_0_10_faph": bm.get("threshold"),
        "achieved_faph": bm.get("achieved_faph"),
        "faph_95ci_upper": bm_upper,
        "faph_95ci_upper_meets_0_10": bm_upper <= black_magic_target_faph + 1e-9,
        "frr_standard_at_0_10_faph": bm.get("frr_standard"),
        "frr_wake_over_music_at_0_10_faph": bm.get("frr_wake_over_music_aec3"),
        "frr_combined_at_0_10_faph": bm.get("frr_combined"),
        "nominal_threshold_meets_0_10_faph": (nom_fa / hours) <= black_magic_target_faph + 1e-9,
        "nominal_faph_95ci_upper": nom_upper,
        "nominal_faph_95ci_upper_meets_0_10": nom_upper <= black_magic_target_faph + 1e-9,
    }
    return curve, black_magic


def run_r1_selftest_controls(
    repo_root: Path,
    *,
    poisson_upper_95_fn: Any,
    count_triggers_fn: Any,
    evaluate_metrics_fn: Any,
    repro_cmd: str,
) -> dict[str, Any]:
    """Pure-stdlib negative & positive controls for P1 #4, #8, #9, #10, #11 in wake-bench."""
    import struct
    import tempfile
    import time

    t0 = time.perf_counter()

    def _rejects(fn: Any) -> bool:
        try:
            fn()
            return False
        except Exception:
            return True

    def _write_f32_wav(p: Path, vals: list[float], sr: int = SAMPLE_RATE, ch: int = 1) -> None:
        raw = b"".join(struct.pack("<f", v) for v in vals)
        fmt = struct.pack("<4sIHHIIHH", b"fmt ", 16, 3, ch, sr, sr * ch * 4, ch * 4, 32)
        dat = struct.pack("<4sI", b"data", len(raw)) + raw
        riff = struct.pack("<4sI4s", b"RIFF", 4 + len(fmt) + len(dat), b"WAVE")
        p.write_bytes(riff + fmt + dat)

    with tempfile.TemporaryDirectory(prefix="quack-wb-r1-") as td:
        tmp = Path(td)
        # P1 #4 + P2 #2: Schema + WAV validation parity with board_profile.rs
        bad_sr = tmp / "bad-sr.json"
        base_j = json.loads((repo_root / "os" / "boards" / "qemu-virt" / "acoustic-profile.json").read_text(encoding="utf-8"))
        bad_sr.write_text(json.dumps({**base_j, "sample_rate_hz": 44100}), encoding="utf-8")
        p4_bad_sr = _rejects(lambda: load_validated_board_profile(repo_root, board="x", profile_path=bad_sr))

        bad_ch = tmp / "bad-ch.json"
        bad_ch.write_text(json.dumps({**base_j, "mic_channels": 0}), encoding="utf-8")
        p4_bad_ch = _rejects(lambda: load_validated_board_profile(repo_root, board="x", profile_path=bad_ch))

        bad_seed_j = json.loads(json.dumps(base_j))
        bad_seed_j["presets"]["linear_clean"].pop("seed")
        bad_seed = tmp / "bad-seed.json"
        bad_seed.write_text(json.dumps(bad_seed_j), encoding="utf-8")
        p4_bad_seed = _rejects(lambda: load_validated_board_profile(repo_root, board="x", profile_path=bad_seed))

        bad_thd_j = json.loads(json.dumps(base_j))
        bad_thd_j["measured"]["thd_pct_by_volume"] = {"65": -1.5}
        bad_thd = tmp / "bad-thd.json"
        bad_thd.write_text(json.dumps(bad_thd_j), encoding="utf-8")
        p4_bad_thd = _rejects(lambda: load_validated_board_profile(repo_root, board="x", profile_path=bad_thd))

        missing_mhtf_j = json.loads(json.dumps(base_j))
        missing_mhtf_j["measured"]["htf_wav"] = "does-not-exist.wav"
        missing_mhtf = tmp / "missing-mhtf.json"
        missing_mhtf.write_text(json.dumps(missing_mhtf_j), encoding="utf-8")
        p4_missing_mhtf = _rejects(
            lambda: load_validated_board_profile(repo_root, board="x", profile_path=missing_mhtf, preset="linear_clean")
        )

        bdir = tmp / "bdir"
        outside = tmp / "outside"
        bdir.mkdir()
        outside.mkdir()
        _write_f32_wav(bdir / "zero.wav", [0.0] * 32)
        _write_f32_wav(bdir / "nan.wav", [1.0, float("nan"), 0.0])
        _write_f32_wav(outside / "esc.wav", [1.0, 0.2, 0.0])
        (bdir / "link.wav").symlink_to(outside / "esc.wav")
        p4_zero = _rejects(lambda: validate_htf_wav_stdlib(bdir / "zero.wav"))
        p4_nan = _rejects(lambda: validate_htf_wav_stdlib(bdir / "nan.wav"))
        sym_prof = bdir / "sym.json"
        sym_j = json.loads(json.dumps(base_j))
        sym_j["presets"]["linear_clean"]["htf_wav"] = "link.wav"
        sym_prof.write_text(json.dumps(sym_j), encoding="utf-8")
        p4_sym = _rejects(lambda: load_validated_board_profile(repo_root, board="x", profile_path=sym_prof))

        # P1 #1 (R1 P1 #8): Run BOTH the real compiler loader and real bench loader over the SAME synthetic cache!
        import importlib.util

        def _write_s16_wav(p: Path, freq_hz: float, secs: float, amp: float = 0.25) -> list[float]:
            n = int(round(secs * SAMPLE_RATE))
            vals = [amp * math.sin(2.0 * math.pi * freq_hz * i / SAMPLE_RATE) for i in range(n)]
            pcm = struct.pack(f"<{n}h", *(max(-32768, min(32767, int(round(v * 32767.0)))) for v in vals))
            p.parent.mkdir(parents=True, exist_ok=True)
            with wave.open(str(p), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(SAMPLE_RATE)
                wf.writeframes(pcm)
            return vals

        comp_path = repo_root / "packaging" / "wake-pack" / "compile_whisper_wake_pack.py"
        cspec = importlib.util.spec_from_file_location("quack_wake_compiler_st", comp_path)
        assert cspec is not None and cspec.loader is not None
        comp_mod = importlib.util.module_from_spec(cspec)
        cspec.loader.exec_module(comp_mod)

        syn_cache = tmp / "syn-cache"
        syn_data = syn_cache / "data"
        tr_a = _write_s16_wav(syn_data / "train_a.wav", 310.0, 2.0)
        tr_b = _write_s16_wav(syn_data / "train_b_long.wav", 430.0, 7.5)  # >6s to verify chunk hashing
        ho_c = _write_s16_wav(syn_data / "holdout" / "held_clean.wav", 570.0, 2.0)
        _write_s16_wav(syn_data / "holdout" / "leaked_train_a.wav", 310.0, 2.0)  # exact copy of train_a inside holdout/
        # Also leak the exact first 6s chunk of train_b_long into holdout/
        leak_chunk_p = syn_data / "holdout" / "leaked_train_b_chunk.wav"
        with wave.open(str(leak_chunk_p), "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(SAMPLE_RATE)
            wf.writeframes(struct.pack(f"<{MAX_COMPILER_CHUNK_SAMPLES}h", *(int(round(v * 32767.0)) for v in tr_b[:MAX_COMPILER_CHUNK_SAMPLES])))
        ho_d = _write_s16_wav(syn_data / "wake_holdout_extra.wav", 690.0, 2.0)

        # When pyarrow + soundfile + numpy are available (uv run), also verify real parquet train/cal vs holdout.
        pq_checked = False
        ho_pq_hash: str | None = None
        expected_manifest_excl = 2
        try:
            import numpy as _np
            import pyarrow as _pa
            import pyarrow.parquet as _pq
            import soundfile as _sf

            def _wav_bytes_f(freq: float) -> tuple[bytes, list[float]]:
                n = SAMPLE_RATE * 2
                arr = (0.25 * _np.sin(2.0 * math.pi * freq * _np.arange(n, dtype=_np.float32) / SAMPLE_RATE)).astype(_np.float32)
                buf = io.BytesIO()
                _sf.write(buf, arr, SAMPLE_RATE, format="WAV", subtype="PCM_16")
                return buf.getvalue(), arr.tolist()

            tr_pq_b, _ = _wav_bytes_f(810.0)
            ho_pq_b, _ = _wav_bytes_f(930.0)
            ho_pq_rt, _ = _sf.read(io.BytesIO(ho_pq_b), dtype="float32")
            ho_pq_hash = pcm_content_sha256(ho_pq_rt)
            _pq.write_table(_pa.table({"audio": [{"bytes": tr_pq_b}]}), syn_data / "fleurs_en_val.parquet")
            _pq.write_table(
                _pa.table({"audio": [{"bytes": ho_pq_b}, {"bytes": tr_pq_b}]}),
                syn_data / "wake_holdout_0.parquet",
            )
            pq_checked = True
            expected_manifest_excl = 3
        except ImportError:
            pass

        tc_hashes: set[str] = set()
        tc_excl: list[str] = []
        tr_clips = comp_mod.load_background_clips([syn_data], hashes_out=tc_hashes, excluded_out=tc_excl)
        pack_dir = tmp / "compiled-pack"
        comp_mod.write_train_cal_pcm_manifest(pack_dir, tc_hashes, excluded_holdout_files=tc_excl)

        loaded_tc, m_verified, _ = load_train_cal_pcm_manifest(pack_dir, allow_legacy_pack=False)
        empty_pack = tmp / "legacy-pack"
        empty_pack.mkdir()
        p8_fail_closed = _rejects(lambda: load_train_cal_pcm_manifest(empty_pack, allow_legacy_pack=False))
        p8_autocompile_fail_closed = _rejects(
            lambda: load_train_cal_pcm_manifest(empty_pack, allow_legacy_pack=True, require_manifest=True)
        )
        _, leg_ver, _ = load_train_cal_pcm_manifest(empty_pack, allow_legacy_pack=True, require_manifest=False)

        bench_stats: dict[str, Any] = {}
        bench_clips = list(iter_heldout_cache_clips(syn_cache, train_cal_hashes=loaded_tc, stats_out=bench_stats))
        bench_hashes = {h for _, cl in bench_clips for h in clip_pcm_hashes(cl)}
        p8_compiler_excluded_holdout = (
            len(tr_clips) > 0
            and "held_clean.wav" in tc_excl
            and "wake_holdout_extra.wav" in tc_excl
            and (not pq_checked or "wake_holdout_0.parquet" in tc_excl)
            and pcm_content_sha256(ho_c) not in loaded_tc
            and pcm_content_sha256(ho_d) not in loaded_tc
            and (not pq_checked or ho_pq_hash not in loaded_tc)
        )
        p8_zero_overlap = (
            m_verified
            and p8_fail_closed
            and p8_autocompile_fail_closed
            and (leg_ver is False)
            and p8_compiler_excluded_holdout
            and len(bench_hashes & loaded_tc) == 0
            and bench_stats["manifest_excluded_clips"] == expected_manifest_excl
            and pcm_content_sha256(ho_c) in bench_hashes
            and pcm_content_sha256(ho_d) in bench_hashes
            and (not pq_checked or ho_pq_hash in bench_hashes)
            and pcm_content_sha256(tr_a) not in bench_hashes
        )

        # Without a manifest only recordings pinned by content count. A held-out name on training audio does not.
        (syn_data / "holdout" / "looks_unseen.wav").symlink_to(next(p for p in syn_data.rglob("*.wav") if pcm_content_sha256(_read_audio_clip_16k(p)) == pcm_content_sha256(tr_a)))
        pin_stats: dict[str, Any] = {}
        pinned = list(iter_heldout_cache_clips(syn_cache, train_cal_hashes=frozenset(), stats_out=pin_stats,
                                               only=frozenset({sha256_file(syn_data / "wake_holdout_extra.wav")})))
        named = list(iter_heldout_cache_clips(syn_cache, train_cal_hashes=frozenset()))
        unpinned: dict[str, Any] = {}
        p8_zero_overlap = (
            p8_zero_overlap
            and [pcm_content_sha256(clip) for _, clip in pinned] == [pcm_content_sha256(ho_d)]
            and pcm_content_sha256(tr_a) in {pcm_content_sha256(clip) for _, clip in named}  # What pinning prevents.
            and not list(iter_heldout_cache_clips(syn_cache, train_cal_hashes=frozenset(), stats_out=unpinned, only=frozenset()))
            and measured_on_unseen_audio({"leakage_audit": pin_stats})
            and not measured_on_unseen_audio({"leakage_audit": unpinned})
            and not measured_on_unseen_audio({"leakage_audit": bench_stats})
        )

        # Device installers and fleet verification expect this exact digest contract. Change both together.
        for name, data in (("tiny-encoder.int8.onnx", "encoder"), ("neg_bank.qnb1", "bank"), ("presets/hey_quack.qwake", "preset"), *((n, "note") for n in WAKE_NOTES)):
            (tmp / "digest-pack" / name).parent.mkdir(parents=True, exist_ok=True)
            (tmp / "digest-pack" / name).write_text(data)
        p8_zero_overlap = p8_zero_overlap and wake_pack_sha256(tmp / "digest-pack") == "15cd286e53558ff01958e1aa2bded9ab1d9af6aaf2e7aed2e9622f07ceb0cb43"
        (tmp / "digest-pack" / "encoder.weights").write_text("a side file the encoder loads")
        p8_zero_overlap = p8_zero_overlap and wake_pack_sha256(tmp / "digest-pack") != "15cd286e53558ff01958e1aa2bded9ab1d9af6aaf2e7aed2e9622f07ceb0cb43"

        # The household's own pack is `known` only for its false wakes, and only while nothing else is wrong.
        house = {"voice_reference": {"wake_pack_sha256": "c" * 64}, "measured_metrics": {"faph": 1.0}}
        red_faph = {"faph": 1.0, "pack_sha256": "c" * 64, "unique_audio_hours": 1.6, "requested_neg_hours": 1.6, "leakage_audit": pin_stats}

        def _known(changes: dict[str, Any] | None = None, drop: str = "", also_red: str = "", baseline: Any = house, **counts: Any) -> bool:
            card = {"failed": 1, "blocked": 0, "skipped": 0, **counts, "metrics": {**red_faph, **(changes or {})}, "gates": [
                {"id": check, "status": "fail" if check in ("whisper-wake-faph", also_red) else "pass"} for check in sorted(WAKE_CHECKS) if check != drop]}
            return known_household_false_wakes(card, baseline) is not None

        p8_zero_overlap = p8_zero_overlap and _known() and not any((
            _known({"pack_sha256": "d" * 64}), _known({"faph": 1.01}), _known({"faph": float("nan")}), _known({"faph": True}),
            _known({"unique_audio_hours": 0.58}), _known({"leakage_audit": bench_stats}), _known(drop="whisper-wake-frr"),
            _known(also_red="whisper-wake-frr"), _known(blocked=1), _known(skipped=1), _known(failed=2), _known(baseline={}),
        ))

        # P1 #9 + P1 #3: Under-hydrated corpus reports status='blocked' (not 'pass' and not 'fail'),
        # real FAPH violation reports 'fail', zero-music-recall fails closed, 0/10h 95% CI upper != <=0.10.
        base_ok_m = {
            "faph": 0.0,
            "faph_unique": 0.0,
            "corpora_loaded": ["fleurs_en_test.parquet", "ami_sdm_test_0.parquet"],
            "leakage_audit": {"trained_on_manifest_complete": True},
            "short_burst": {"clips": 200, "false_alarms": 0, "faph": 0.0, "nm55_per_1k": 1.0, "p90_shift_vs_continuous": 0.20},
            "frr": 0.0,
            "eval_duty_pct": 1.0,
            "eval_total_cpu_pct": 2.0,
            "adapt_max_neg_margin": 0.6,
            "adapt_steps": 50,
            "adapt_calls": 34,
            "false_alarms": 0,
            "neg_hours": 10.0,
            "unique_audio_hours": 10.0,
            "requested_neg_hours": 10.0,
            "pos_missed": 0,
            "pos_total": 50,
            "adapt_max_drift_l2": 0.5,
            "unseen_speakers": {"recordings": 60, "rooms": 12, "pos_total": 600, "pos_missed": 60, "frr": 0.10},
            "repo_model": True,
            "wake_over_music_aec3": {"pos_total": 15, "pos_hits": 14, "pos_missed": 1, "frr": 0.0667, "aec3_measured": True, "aec3_backend": "webrtc-aec3"},
        }
        short_gates, short_ok = evaluate_metrics_fn(
            {**base_ok_m, "neg_hours": 0.0139, "unique_audio_hours": 0.0139, "requested_neg_hours": 10.0},
            repro_cmd=repro_cmd,
        )
        short_faph_g = next(g for g in short_gates if g["id"] == "whisper-wake-faph")
        high_faph_gates, high_faph_ok = evaluate_metrics_fn(
            {**base_ok_m, "faph": 0.9, "neg_hours": 0.0139, "unique_audio_hours": 0.0139, "requested_neg_hours": 10.0},
            repro_cmd=repro_cmd,
        )
        high_faph_g = next(g for g in high_faph_gates if g["id"] == "whisper-wake-faph")
        p9_short_rej = (not short_ok) and short_faph_g["status"] == "blocked" and (not high_faph_ok) and high_faph_g["status"] == "fail"
        p9_zero_music_rej = evaluate_metrics_fn(base_ok_m, repro_cmd=repro_cmd)[1] and not evaluate_metrics_fn(
            {**base_ok_m, "wake_over_music_aec3": {"pos_total": 30, "pos_hits": 0, "pos_missed": 30, "frr": 1.0}},
            repro_cmd=repro_cmd,
        )[1]
        _, bm_zero = compute_exact_frr_at_faph_curve(
            [], 10.0, [1.5], [1.2],
            target_faphs=(0.10,), cooldown_samples=WHISPER_REFRACTORY_SAMPLES, nominal_threshold=1.0,
            poisson_upper_95_fn=poisson_upper_95_fn, count_triggers_fn=count_triggers_fn,
            unique_audio_hours=10.0, requested_neg_hours=10.0,
        )
        p9_ci_honest = bm_zero["exposure_10h_met"] is True and bm_zero["faph_95ci_upper_meets_0_10"] is False

        # P1 #10: Exact nextafter threshold prevents 1.10001 -> 1.1 rounding doubling FA from 1 to 2!
        curve10, _ = compute_exact_frr_at_faph_curve(
            [(100_000, 1.50), (500_000, 1.10001)],
            10.0,
            [1.6, 1.2],
            [1.2],
            target_faphs=(0.10,),
            cooldown_samples=WHISPER_REFRACTORY_SAMPLES,
            nominal_threshold=1.30,
            poisson_upper_95_fn=poisson_upper_95_fn,
            count_triggers_fn=count_triggers_fn,
        )
        thr10 = curve10["0.10"]["threshold"]
        p10_exact = (
            thr10 > 1.10001
            and count_triggers_fn([(100_000, 1.50), (500_000, 1.10001)], thr10, WHISPER_REFRACTORY_SAMPLES) == 1
            and curve10["0.10"]["false_alarms"] == 1
        )

        # P1 #11: AEC3 cache provenance tamper rejection + runtime detector parity (fbank.rs & whisper_wake.rs)
        bp = load_validated_board_profile(repo_root, board="qemu-virt")
        in_wav = tmp / "pos__hey_quack__test.wav"
        _write_f32_wav(in_wav, [0.2, -0.2] * 400)
        croot = tmp / "aec3-cache"
        cdir = croot / "music20_sp22"
        cdir.mkdir(parents=True)
        out_wav = cdir / in_wav.name
        _write_f32_wav(out_wav, [0.15, -0.15] * 400)
        good_meta = {
            "aec3_backend": "webrtc-aec3",
            "wake_tap": "linear",
            "board": bp["board"],
            "preset": bp["preset"],
            "profile_sha256": bp["profile_sha256"],
            "htf_sha256": bp["htf_sha256"],
            "music_dbfs": -20.0,
            "speech_dbfs": -22.0,
            "mean_erle_db": 28.5,
            "files": [{"file": in_wav.name, "input_sha256": sha256_file(in_wav), "output_sha256": sha256_file(out_wav)}],
        }
        (cdir / "meta.json").write_text(json.dumps(good_meta), encoding="utf-8")
        ok_good, _, erle_good = verify_aec3_cache_provenance(
            croot, conditions=(("music20_sp22", -20.0, -22.0),), pos_wavs=[in_wav], board_profile=bp
        )
        # A recording of the suppressed signal, as made before the wake model heard the linear one
        (cdir / "meta.json").write_text(json.dumps({**good_meta, "wake_tap": None}), encoding="utf-8")
        ok_stale, _, _ = verify_aec3_cache_provenance(
            croot, conditions=(("music20_sp22", -20.0, -22.0),), pos_wavs=[in_wav], board_profile=bp
        )
        (cdir / "meta.json").write_text(json.dumps(good_meta), encoding="utf-8")
        # Tamper output wav -> provenance MUST reject
        _write_f32_wav(out_wav, [0.05, -0.05] * 400)
        ok_tamper, _, _ = verify_aec3_cache_provenance(
            croot, conditions=(("music20_sp22", -20.0, -22.0),), pos_wavs=[in_wav], board_profile=bp
        )
        # Runtime detector parity checks
        hum_in = [0.004, -0.004] * 100  # -48 dBFS (< -44 dBFS floor -> untouched!)
        hum_out = window_rms_norm_parity(hum_in)
        soft_in = [0.01, -0.01] * 100  # above floor -> capped at 6.0x (0.06, NOT 0.10!)
        soft_out = window_rms_norm_parity(soft_in)
        p11_rms = (
            abs(hum_out[0] - 0.004) < 1e-6
            and abs(soft_out[0] - 0.06) < 1e-5
            and abs(effective_media_threshold_parity(0.54, 0.10, media_playing=True, pre_agc_bleed_dbfs=-30.0) - 0.56) < 1e-6
            and abs(effective_media_threshold_parity(0.54, 0.10, media_playing=True, pre_agc_bleed_dbfs=-40.0) - 0.54) < 1e-6
        )
        p11_ok = ok_good and erle_good == 28.5 and not (ok_tamper or ok_stale) and p11_rms

    all_ok = all(
        [
            p4_bad_sr, p4_bad_ch, p4_bad_seed, p4_bad_thd, p4_missing_mhtf, p4_zero, p4_nan, p4_sym,
            p8_zero_overlap,
            p9_short_rej, p9_zero_music_rej, p9_ci_honest,
            p10_exact, p11_ok,
        ]
    )
    return {
        "id": "selftest-r1-parity-leakage-exposure-provenance",
        "status": "pass" if all_ok else "fail",
        "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "details": (
            f"p4_parity={all([p4_bad_sr, p4_bad_ch, p4_bad_seed, p4_bad_thd, p4_missing_mhtf, p4_zero, p4_nan, p4_sym])}, "
            f"p8_leakage={p8_zero_overlap}, "
            f"p9_gates={all([p9_short_rej, p9_zero_music_rej, p9_ci_honest])}, "
            f"p10_exact_thr={p10_exact}, p11_prov_parity={p11_ok}"
        ),
        "repro_cmd": repro_cmd,
        "artifacts": [],
    }


MAX_ADAPT_DRIFT = 3.0
MAX_ADAPT_BIAS_RISE = 0.001
MAX_ADAPT_NORM_RATIO = 1.001
MAX_ADAPT_NEG_BANK_RISE = 0.08
ADAPT_NEG_BANK_BARRIER_RISE = 0.05
ADAPT_NEG_BANK_ROW_BARRIER_RISE = 0.0
MAX_ADAPT_NEG_BANK_P90_RISE = 0.02
ADAPT_POS_MARGIN = 0.70
ADAPT_POS_BETA = 4.0


def run_50step_map_drift_check_numpy(
    probe: Any,
    bank_matrix: Any,
    pos_embs: list[Any],
    hard_neg_embs: list[Any],
    *,
    steps: int = 50,
    stream_neg_windows: list[tuple[int, Any]] | None = None,
    neg_hours: float = 0.0,
    count_triggers_fn: Any = None,
) -> dict[str, Any]:
    """Run 50 sequential online MAP adaptation steps plus a 24-call positive-only (`fp=[]`) drift check.

    Exact mirror of `crates/wakeword/src/whisper_wake/adapt.rs::adapt_probe_online`.
    """
    import numpy as np

    w_prior = np.asarray(probe.weights, dtype=np.float64)
    w_prior_norm = float(np.linalg.norm(w_prior))
    b_prior = float(probe.bias)
    thr = float(probe.threshold)
    bank = np.asarray(bank_matrix, dtype=np.float64)
    base_bank_scores = (bank @ w_prior + b_prior) if len(bank) else np.zeros((0,), dtype=np.float64)
    base_max = float(np.max(base_bank_scores)) if len(base_bank_scores) else float("-inf")
    ceiling = min(thr - 0.55, base_max + MAX_ADAPT_NEG_BANK_RISE)
    bank_cap = min(thr - 0.55, base_max + ADAPT_NEG_BANK_BARRIER_RISE)
    headroom = min(1.0, max(0.20, (thr - 0.55 - base_max) / 0.35))
    pos_pool = [np.asarray(e, dtype=np.float64) for e in pos_embs]
    neg_pool = [np.asarray(e, dtype=np.float64) for e in hard_neg_embs]
    min_bias = b_prior - 0.08
    max_bias = b_prior

    def _project(wc: Any, bc: float) -> tuple[Any, float]:
        nrm = float(np.linalg.norm(wc))
        if nrm > w_prior_norm and nrm > 1e-12:
            wc = wc * (w_prior_norm / nrm)
        return wc, min(max_bias, max(min_bias, bc))

    def _solve_np(
        pos_list: list[Any], fp_list: list[Any], pos_weight: float, hard_neg_weight: float, bank_weight: float
    ) -> tuple[Any, float]:
        xp = np.stack(pos_list, axis=0) if pos_list else np.zeros((0, probe.dims), dtype=np.float64)
        xh = np.stack(fp_list, axis=0) if fp_list else np.zeros((0, probe.dims), dtype=np.float64)
        w = w_prior.copy()
        b = b_prior
        lam = 12.0

        def _obj_grad(wc: Any, bc: float) -> tuple[float, Any, float]:
            diff_w = wc - w_prior
            diff_b = bc - b_prior
            obj = 0.5 * lam * (float(np.dot(diff_w, diff_w)) + 4.0 * diff_b * diff_b)
            gw = lam * diff_w
            gb = 4.0 * lam * diff_b
            if len(xp):
                u = ADAPT_POS_BETA * (ADAPT_POS_MARGIN - ((xp @ wc + bc) - thr))
                uc = np.clip(u, -30.0, 30.0)
                loss = np.where(
                    u > 0.0, u + np.log1p(np.exp(-np.clip(u, 0.0, 30.0))), np.log1p(np.exp(uc))
                ) / ADAPT_POS_BETA
                sig = 1.0 / (1.0 + np.exp(-uc))
                obj += pos_weight * float(np.sum(loss))
                err = -pos_weight * sig
                gb += float(np.sum(err))
                gw += err @ xp
            if len(xh):
                u = ((xh @ wc + bc) - thr) + 1.0
                uc = np.clip(u, -30.0, 30.0)
                loss = np.where(u > 0.0, u + np.log1p(np.exp(-np.clip(u, 0.0, 30.0))), np.log1p(np.exp(uc)))
                sig = 1.0 / (1.0 + np.exp(-uc))
                obj += hard_neg_weight * float(np.sum(loss))
                err = hard_neg_weight * sig
                gb += float(np.sum(err))
                gw += err @ xh
            if len(bank):
                scores = bank @ wc + bc
                excess = scores - bank_cap
                mask = excess > 0.0
                if np.any(mask):
                    ex = excess[mask]
                    obj += 0.5 * bank_weight * float(np.dot(ex, ex))
                    err = bank_weight * ex
                    gb += float(np.sum(err))
                    gw += err @ bank[mask]
                row_excess = scores - (base_bank_scores + ADAPT_NEG_BANK_ROW_BARRIER_RISE)
                rmask = row_excess > 0.0
                if np.any(rmask):
                    rex = row_excess[rmask]
                    row_w = bank_weight * 0.5
                    obj += 0.5 * row_w * float(np.dot(rex, rex))
                    rerr = row_w * rex
                    gb += float(np.sum(rerr))
                    gw += rerr @ bank[rmask]
            return obj, gw, gb

        cur_obj, gw, gb = _obj_grad(w, b)
        prev_w, prev_g, prev_b, prev_gb = w.copy(), gw.copy(), b, gb
        step = 1.0 / (lam + 10.0)
        for it in range(40):
            gnorm2 = float(np.dot(gw, gw)) + gb * gb
            if math.sqrt(gnorm2) < 1e-4:
                break
            if it > 0:
                ds = w - prev_w
                dy = gw - prev_g
                sy = float(np.dot(ds, dy)) + (b - prev_b) * (gb - prev_gb)
                ss = float(np.dot(ds, ds)) + (b - prev_b) ** 2
                if sy > 1e-12 and ss > 1e-16:
                    step = max(1e-5, min(10.0, ss / sy))
            alpha = step
            accepted = False
            for _ in range(8):
                cw, cb = _project(w - alpha * gw, b - alpha * gb)
                g_dot_d = float(np.dot(w - cw, gw)) + (b - cb) * gb
                cobj, cgw, cgb = _obj_grad(cw, cb)
                if g_dot_d > 1e-12 and cobj <= cur_obj - 1e-4 * g_dot_d:
                    prev_w, prev_g, prev_b, prev_gb = w, gw, b, gb
                    w, gw, b, gb, cur_obj = cw, cgw, cb, cgb, cobj
                    accepted = True
                    break
                alpha *= 0.4
            if not accepted:
                break
        return w, b

    def _keeps_guards(w: Any, b: float) -> bool:
        wn = float(np.linalg.norm(w))
        along = float(w @ w_prior) / w_prior_norm
        recall_ok = along >= 0.90 * wn and b_prior - b <= 0.12 and w_prior_norm + b_prior - along - b <= 0.20
        sens_ok = (b - b_prior) <= MAX_ADAPT_BIAS_RISE and (wn / w_prior_norm) <= MAX_ADAPT_NORM_RATIO
        return recall_ok and sens_ok

    def _run_adapt(p_list: list[Any], f_list: list[Any]) -> tuple[Any, float, float, float, float, bool]:
        damped = headroom / (1.0 + 0.25 * max(0, len(p_list) - 3)) / (1.0 + 0.20 * len(f_list))
        pos_weight = min(4.0, max(0.25, 4.0 * damped))
        fp_scale = 1.0 / (1.0 + 0.40 * max(0, len(f_list) - 1))
        hard_neg_weight = min(8.0, max(1.0, 8.0 * fp_scale))
        bank_weight = 80.0
        new_w, new_b = w_prior, b_prior
        bank_max, p90_rise = float("-inf"), float("-inf")
        for _ in range(3):
            new_w, new_b = _solve_np(p_list, f_list, pos_weight, hard_neg_weight, bank_weight)
            if len(bank):
                scores = bank @ new_w + new_b
                bank_max = float(np.max(scores))
                shifts = np.sort(scores - base_bank_scores)
                p90_rise = float(shifts[(len(shifts) * 9) // 10])
            if (not len(bank)) or (bank_max <= ceiling and p90_rise <= MAX_ADAPT_NEG_BANK_P90_RISE):
                break
            pos_weight, bank_weight = max(0.05, pos_weight * 0.30), bank_weight * 2.0
        drift = float(np.linalg.norm(new_w - w_prior))
        bank_ok = (not len(bank)) or (bank_max <= ceiling and p90_rise <= MAX_ADAPT_NEG_BANK_P90_RISE)
        accepted = math.isfinite(drift) and drift <= MAX_ADAPT_DRIFT and bank_ok and _keeps_guards(new_w, new_b)
        return new_w, new_b, drift, bank_max, p90_rise, accepted

    ring_pos: list[Any] = []
    ring_fp: list[Any] = []
    min_neg_margin = float("inf")
    max_drift = 0.0
    accepted_steps = 0
    rejected_steps = 0
    calls = [0, 0]

    for step_idx in range(steps):
        kept_pos, kept_fp = ring_pos, ring_fp
        if neg_pool and step_idx % 3 == 2:
            ring_fp = [*ring_fp, neg_pool[(step_idx // 3) % len(neg_pool)]][-24:]
        elif pos_pool:
            ring_pos = [*ring_pos, pos_pool[step_idx % len(pos_pool)]][-24:]

        new_w, new_b, drift, bank_max, _p90_rise, accepted = _run_adapt(ring_pos, ring_fp)
        margin = thr - bank_max
        calls[accepted] += ring_pos is not kept_pos
        if accepted:
            accepted_steps += 1
            max_drift = max(max_drift, drift)
            min_neg_margin = min(min_neg_margin, margin)
        else:
            rejected_steps += 1
            ring_pos, ring_fp = kept_pos, kept_fp
            min_neg_margin = min(min_neg_margin, thr - base_max)

    pos_only_list = [pos_pool[i % len(pos_pool)] for i in range(min(24, len(pos_pool)))] if pos_pool else []
    pos_only_summary: dict[str, Any] | None = None
    if pos_only_list:
        pw_w, pw_b, pw_drift, pw_bmax, pw_p90, pw_acc = _run_adapt(pos_only_list, [])
        if not pw_acc:
            pw_w, pw_b, pw_drift, pw_bmax, pw_p90 = w_prior, b_prior, 0.0, base_max, 0.0
        pw_fa = 0
        pw_faph = 0.0
        if stream_neg_windows and neg_hours > 0.0 and count_triggers_fn is not None:
            scored_events = [(pos, float(np.dot(emb, pw_w) + pw_b)) for pos, emb in stream_neg_windows]
            pw_fa = count_triggers_fn(scored_events, thr, WHISPER_REFRACTORY_SAMPLES)
            pw_faph = pw_fa / neg_hours
        pos_only_summary = {
            "pos_count": len(pos_only_list),
            "accepted": bool(pw_acc),
            "bias_rise": round(float(pw_b - b_prior), 5),
            "norm_ratio": round(float(np.linalg.norm(pw_w) / w_prior_norm), 5),
            "neg_p90_rise": round(float(pw_p90), 4) if math.isfinite(pw_p90) else 0.0,
            "neg_margin": round(float(thr - pw_bmax), 4) if math.isfinite(pw_bmax) else 0.0,
            "drift_l2": round(float(pw_drift), 4),
            "false_alarms": pw_fa,
            "faph": round(float(pw_faph), 4),
        }

    return {
        "steps": steps,
        "accepted_steps": accepted_steps,
        "rejected_steps": rejected_steps,
        "calls_refused": calls[0],
        "calls": sum(calls),
        "adapt_max_drift_l2": round(max_drift, 4),
        "adapt_max_neg_margin": round(min_neg_margin, 4) if math.isfinite(min_neg_margin) else 0.0,
        "adapt_pos_only": pos_only_summary,
    }
