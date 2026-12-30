#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "numpy>=1.26",
#   "onnxruntime==1.23.2",
#   "pyarrow>=15.0",
#   "soundfile>=0.12",
# ]
# ///
"""WhisperWake real-audio streaming FAPH / FRR / CPU-duty & 50-step online MAP drift benchmark.

Bit-accurate Python companion to `crates/wakeword/src/whisper_wake.rs` and
`packaging/wake-pack/compile_whisper_wake_pack.py`.

Strictly 0 dB silent (reads cached parquet/WAV files in memory only; never opens speakers).
Enforces:
  - faph <= 0.50 (false alarms per hour over FLEURS EN/HE/RU + LibriSpeech + optional DiPCo/MUSAN/AudioSet
    + MIT RIRs + synthetic kitchen/TV noise + phonetic confusers)
  - frr <= 0.05 (false reject rate over real + far-field reverberant + noisy positives)
  - eval_duty_pct <= 15.0 (streaming VAD-gated encoder wall duty cycle %)
  - eval_total_cpu_pct <= 25.0 (total multi-thread process CPU ru_utime+ru_stime / audio duration %)
  - adapt_max_neg_margin >= 0.35 (minimum threshold margin above neg_bank.qnb1 across 50 online MAP steps),
    and a display learns at least nine in ten confirmed calls
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import glob
import importlib.util
import json
import math
import os
from pathlib import Path
import random
import resource
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any
import wave

REPO_ROOT = Path(__file__).resolve().parent.parent


def _load_wake_bench_eval() -> dict[str, Any]:
    path = REPO_ROOT / "tools" / "lib" / "wake_bench_eval.py"
    spec = importlib.util.spec_from_file_location("quack_wake_bench_eval", path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return vars(mod)


WB = _load_wake_bench_eval()

DEFAULT_BENCH_CACHE = WB["discover_bench_cache"]()
DEFAULT_WAKE_PACK = Path.home() / ".cache" / "quack-wake-pack"
DEFAULT_BOARD = "thinksmart-view"

QWAKE_MAGIC = b"QWK1"
QWAKE_VERSION = 1
QNB_MAGIC = b"QNB1"
QNB_VERSION = 1
WIN_MEL_FRAMES = 100
HOP_MEL_FRAMES = 20
N_BINS = 5
HIDDEN_DIMS = 768
EMBED_DIMS = N_BINS * HIDDEN_DIMS
SAMPLE_RATE = 16000
COOLDOWN_SECS = WB["WHISPER_REFRACTORY_SAMPLES"] / float(SAMPLE_RATE)  # 1.8 s matching whisper_wake.rs
STREAM_WIN_SAMPLES = 19200  # 1.20 s ring window (matches WHISPER_WAKE_WINDOW_SAMPLES)
STREAM_HOP_SAMPLES = 3200   # 0.20 s; doubled in long talk, see `run_real_audio_benchmark`
# Match `VadConfig::for_wake_gate().min_rms_dbfs = -48.0` (~0.0040) so quiet far-field speech is not skipped.
VAD_RMS_THRESHOLD = 0.004
# Match `whisper_dispatch.rs::QUIET_NEAR_MISS_MARGIN` & `RECHECK_DELAY_SAMPLES` (200 ms).
QUIET_RECHECK_NEAR_MISS_MARGIN = 0.45
RECHECK_DELAY_SAMPLES = 3200

# Hard audio gate thresholds (synchronized with eval/baseline.json)
MAX_FAPH = 0.5
# Isolated 0.40-0.90 s conversational bursts in quiet rooms must not trigger a temporal-envelope shortcut.
MAX_SHORT_BURST_FAPH = 1.0
MAX_SHORT_BURST_P90_SHIFT = 0.55
MAX_FRR = 0.05
MAX_MUSIC_AEC3_FRR = 0.20
# Non-native speakers and child-like voices that trained no model: close, across rooms, softly, over dishes.
MAX_UNSEEN_FRR = 0.30  # The first model misses 0.40.
MIN_UNSEEN_RECORDINGS = 50
MAX_EVAL_DUTY_PCT = 15.0
MAX_EVAL_TOTAL_CPU_PCT = 25.0
MIN_ADAPT_MAX_NEG_MARGIN = 0.35
MIN_ADAPT_CALLS, MAX_CALLS_REFUSED = 30, 0.1
UNSEEN_ROOMS = 12
MAX_ADAPT_DRIFT = WB["MAX_ADAPT_DRIFT"]
MAX_ADAPT_BIAS_RISE = WB["MAX_ADAPT_BIAS_RISE"]
MAX_ADAPT_NORM_RATIO = WB["MAX_ADAPT_NORM_RATIO"]
MAX_ADAPT_NEG_BANK_P90_RISE = WB["MAX_ADAPT_NEG_BANK_P90_RISE"]
BLACK_MAGIC_TARGET_FAPH = 0.10
FRR_CURVE_FAPH_TARGETS = (0.05, 0.10, 0.25, 0.50, 1.00)
QUICK_NEG_HOURS = 0.40


def process_cpu_secs() -> float:
    """Return total multi-thread process CPU seconds (ru_utime + ru_stime)."""
    ru = resource.getrusage(resource.RUSAGE_SELF)
    return float(ru.ru_utime) + float(ru.ru_stime)


def build_ort_session_options(ort_module: Any, *, threads: int) -> Any:
    """Create ONNX Runtime SessionOptions with intra-op worker spin-waiting disabled."""
    so = ort_module.SessionOptions()
    so.intra_op_num_threads = threads
    so.inter_op_num_threads = 1
    so.add_session_config_entry("session.intra_op.allow_spinning", "0")
    so.add_session_config_entry("mlas.disable_kleidiai", "1")  # WHY: no display has it, and it shifts the scores. 1.23.2 has none either; newer ones do.
    return so

REQUIRED_DATA_PARQUETS = (
    "fleurs_en_val.parquet",
    "fleurs_he_val.parquet",
    "fleurs_ru_val.parquet",
    "librispeech_test_other.parquet",
)
# Dedicated 100%-held-out test and noise/music/TV corpora (full split used, not just tail half).
FULL_HELDOUT_PARQUET_PREFIXES = (
    "fleurs_en_test",
    "fleurs_he_test",
    "fleurs_ru_test",
    "librispeech_test_clean",
    "ami_sdm_test",
    "dipco",
    "musan",
    "audioset",
    "esc50",
)
OPTIONAL_CORPUS_PREFIXES = ("dipco", "musan", "audioset", "esc50")


def load_board_acoustic_profile(
    *,
    board: str = DEFAULT_BOARD,
    profile_path: Path | None = None,
    preset: str | None = None,
) -> dict[str, Any]:
    """Load and validate `os/boards/<board>/acoustic-profile.json` + optional `htf.wav` with Rust parity."""
    return WB["load_validated_board_profile"](
        REPO_ROOT, board=board, profile_path=profile_path, preset=preset
    )


def poisson_upper_95(k: int) -> float:
    """Exact/Wilson-Hilferty 95% one-sided upper confidence bound on Poisson count `k`."""
    exact_table = (2.9957, 4.7439, 6.2958, 7.7537, 9.1535, 10.5130, 11.8424, 13.1481, 14.4347, 15.7052, 16.9622)
    if k < 0:
        return 0.0
    if k < len(exact_table):
        return exact_table[k]
    df = 2.0 * (k + 1)
    z = 1.6448536269514722
    t = 1.0 - 2.0 / (9.0 * df) + z * math.sqrt(2.0 / (9.0 * df))
    return 0.5 * df * (t ** 3)


def count_cooldown_triggers(
    events: list[tuple[int, float]],
    threshold: float,
    cooldown_samples: int,
) -> int:
    """Count cooldown-gated false alarms at `threshold` from chronologically ordered `(sample_pos, score)` events."""
    count = 0
    last_pos = -cooldown_samples * 10
    for pos, score in events:
        if score >= threshold and (pos - last_pos) >= cooldown_samples:
            count += 1
            last_pos = pos
    return count


def compute_frr_at_faph_curve(
    neg_events: list[tuple[int, float]],
    neg_hours: float,
    pos_scores: list[float],
    music_pos_scores: list[float],
    *,
    target_faphs: tuple[float, ...] = FRR_CURVE_FAPH_TARGETS,
    cooldown_samples: int = int(round(COOLDOWN_SECS * SAMPLE_RATE)),
    nominal_threshold: float = 0.0,
    unique_audio_hours: float | None = None,
    requested_neg_hours: float | None = None,
) -> tuple[dict[str, dict[str, Any]], dict[str, Any]]:
    """Compute exact-threshold FRR @ fixed FAPH operating curve and `<= 0.10 FAPH` telemetry."""
    return WB["compute_exact_frr_at_faph_curve"](
        neg_events,
        neg_hours,
        pos_scores,
        music_pos_scores,
        target_faphs=target_faphs,
        cooldown_samples=cooldown_samples,
        nominal_threshold=nominal_threshold,
        poisson_upper_95_fn=poisson_upper_95,
        count_triggers_fn=count_cooldown_triggers,
        black_magic_target_faph=BLACK_MAGIC_TARGET_FAPH,
        unique_audio_hours=unique_audio_hours,
        requested_neg_hours=requested_neg_hours,
    )


def fnv1a_64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x00000100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


@dataclass
class WhisperPhraseProbe:
    phrase_id: str
    phrase: str
    language_hint: str
    dims: int
    n_bins: int
    win_mel_frames: int
    threshold: float
    media_delta: float
    sens_delta: float
    bias: float
    weights: list[float]

    def score_vec(self, emb: list[float]) -> float:
        return self.bias + sum(w * x for w, x in zip(self.weights, emb))


@dataclass
class NegativeBank:
    dims: int
    scales: list[float]
    rows_i8: list[bytes]

    @property
    def num_rows(self) -> int:
        return len(self.scales)

    def max_score_pure(self, weights: list[float], bias: float) -> float:
        if not self.scales:
            return float("-inf")
        best = float("-inf")
        for sc, raw in zip(self.scales, self.rows_i8):
            vals = struct.unpack(f"<{self.dims}b", raw)
            dot = sum(v * w for v, w in zip(vals, weights))
            z = dot * sc + bias
            if z > best:
                best = z
        return best


def write_qwake_pure(
    path: Path,
    *,
    phrase_id: str,
    phrase: str,
    language_hint: str,
    threshold: float,
    media_delta: float,
    sens_delta: float,
    bias: float,
    weights: list[float],
    n_bins: int = N_BINS,
    win_mel_frames: int = WIN_MEL_FRAMES,
) -> None:
    dims = len(weights)
    id_b = phrase_id.encode("utf-8")
    ph_b = phrase.encode("utf-8")
    lg_b = language_hint.encode("utf-8")
    header = struct.pack(
        "<4sIIIIffffHHHH",
        QWAKE_MAGIC,
        QWAKE_VERSION,
        dims,
        n_bins,
        win_mel_frames,
        float(threshold),
        float(media_delta),
        float(sens_delta),
        float(bias),
        len(id_b),
        len(ph_b),
        len(lg_b),
        0,
    )
    w_bytes = struct.pack(f"<{dims}f", *[float(x) for x in weights])
    body = header + id_b + ph_b + lg_b + w_bytes
    csum = struct.pack("<Q", fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(body + csum)


def read_qwake(path: Path) -> WhisperPhraseProbe:
    raw = path.read_bytes()
    hdr_size = struct.calcsize("<4sIIIIffffHHHH")
    if len(raw) < hdr_size + 8:
        raise ValueError(f"{path}: truncated qwake file ({len(raw)} bytes)")
    body, csum_b = raw[:-8], raw[-8:]
    (expected_csum,) = struct.unpack("<Q", csum_b)
    if fnv1a_64(body) != expected_csum:
        raise ValueError(f"{path}: qwake FNV-1a checksum mismatch")
    (
        magic,
        version,
        dims,
        n_bins,
        win_mel_frames,
        threshold,
        media_delta,
        sens_delta,
        bias,
        id_len,
        ph_len,
        lg_len,
        _reserved,
    ) = struct.unpack_from("<4sIIIIffffHHHH", body, 0)
    if magic != QWAKE_MAGIC or version != QWAKE_VERSION:
        raise ValueError(f"{path}: unsupported qwake header ({magic!r} v{version})")
    off = hdr_size
    phrase_id = body[off : off + id_len].decode("utf-8")
    off += id_len
    phrase = body[off : off + ph_len].decode("utf-8")
    off += ph_len
    language_hint = body[off : off + lg_len].decode("utf-8")
    off += lg_len
    expected_w_bytes = dims * 4
    if len(body) - off != expected_w_bytes:
        raise ValueError(f"{path}: weight payload mismatch ({len(body) - off} != {expected_w_bytes})")
    weights = list(struct.unpack_from(f"<{dims}f", body, off))
    if any(not math.isfinite(w) for w in weights):
        raise ValueError(f"{path}: non-finite weight in qwake")
    return WhisperPhraseProbe(
        phrase_id=phrase_id,
        phrase=phrase,
        language_hint=language_hint,
        dims=dims,
        n_bins=n_bins,
        win_mel_frames=win_mel_frames,
        threshold=threshold,
        media_delta=media_delta,
        sens_delta=sens_delta,
        bias=bias,
        weights=weights,
    )


def write_qnb1_pure(path: Path, rows: list[list[float]]) -> None:
    if not rows:
        raise ValueError("rows must be non-empty")
    dims = len(rows[0])
    parts = [struct.pack("<4sIII", QNB_MAGIC, QNB_VERSION, len(rows), dims)]
    for row in rows:
        if len(row) != dims:
            raise ValueError("inconsistent row dims")
        max_abs = max((abs(x) for x in row), default=0.0)
        scale = max_abs / 127.0 if max_abs > 1e-8 else 1.0
        q = [max(-127, min(127, round(x / scale))) for x in row]
        parts.append(struct.pack("<f", scale))
        parts.append(struct.pack(f"<{dims}b", *q))
    body = b"".join(parts)
    csum = struct.pack("<Q", fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(body + csum)


def read_qnb1(path: Path) -> NegativeBank:
    raw = path.read_bytes()
    if len(raw) < 24:
        raise ValueError(f"{path}: truncated qnb1 file")
    body, csum_b = raw[:-8], raw[-8:]
    (expected_csum,) = struct.unpack("<Q", csum_b)
    if fnv1a_64(body) != expected_csum:
        raise ValueError(f"{path}: qnb1 FNV-1a checksum mismatch")
    magic, version, n_rows, dims = struct.unpack_from("<4sIII", body, 0)
    if magic != QNB_MAGIC or version != QNB_VERSION:
        raise ValueError(f"{path}: unsupported qnb1 header ({magic!r} v{version})")
    row_stride = 4 + dims
    if len(body) - 16 != n_rows * row_stride:
        raise ValueError(f"{path}: qnb1 payload length mismatch")
    scales: list[float] = []
    rows_i8: list[bytes] = []
    off = 16
    for _ in range(n_rows):
        (sc,) = struct.unpack_from("<f", body, off)
        off += 4
        rows_i8.append(body[off : off + dims])
        off += dims
        scales.append(sc)
    return NegativeBank(dims=dims, scales=scales, rows_i8=rows_i8)


def solve_map_logreg_pure(
    dims: int,
    w_prior: list[float],
    b_prior: float,
    threshold: float,
    pos_embs: list[list[float]],
    hard_neg_embs: list[list[float]],
    neg_bank_rows: list[list[float]],
    *,
    pos_weight: float = 4.0,
    hard_neg_weight: float = 8.0,
    neg_bank_weight: float = 40.0,
    lam: float = 12.0,
    max_iters: int = 35,
) -> tuple[list[float], float]:
    """Pure-Python exact mirror of `crates/wakeword/src/whisper_wake.rs::solve_map_logreg`."""
    pos_margin = 1.5
    neg_margin = 1.0
    bank_margin = 0.35
    bank_cap = threshold - bank_margin

    w = [float(x) for x in w_prior]
    b = float(b_prior)

    def eval_obj_grad(wc: list[float], bc: float) -> tuple[float, list[float], float]:
        b_diff = bc - b_prior
        obj = 0.5 * lam * b_diff * b_diff
        gb = lam * b_diff
        gw = [lam * (wc[d] - w_prior[d]) for d in range(dims)]
        for d in range(dims):
            diff = wc[d] - w_prior[d]
            obj += 0.5 * lam * diff * diff

        for x in pos_embs:
            z = bc + sum(x[d] * wc[d] for d in range(dims))
            u = pos_margin - (z - threshold)
            uc = max(-30.0, min(30.0, u))
            loss = (u + math.log1p(math.exp(-u))) if u > 0.0 else math.log1p(math.exp(u))
            sig = 1.0 / (1.0 + math.exp(-uc))
            obj += pos_weight * loss
            err = -pos_weight * sig
            gb += err
            for d in range(dims):
                gw[d] += err * x[d]

        for x in hard_neg_embs:
            z = bc + sum(x[d] * wc[d] for d in range(dims))
            u = (z - threshold) + neg_margin
            uc = max(-30.0, min(30.0, u))
            loss = (u + math.log1p(math.exp(-u))) if u > 0.0 else math.log1p(math.exp(u))
            sig = 1.0 / (1.0 + math.exp(-uc))
            obj += hard_neg_weight * loss
            err = hard_neg_weight * sig
            gb += err
            for d in range(dims):
                gw[d] += err * x[d]

        for row in neg_bank_rows:
            z = bc + sum(row[d] * wc[d] for d in range(dims))
            excess = z - bank_cap
            if excess > 0.0:
                obj += 0.5 * neg_bank_weight * excess * excess
                err = neg_bank_weight * excess
                gb += err
                for d in range(dims):
                    gw[d] += err * row[d]

        return obj, gw, gb

    cur_obj, gw, gb = eval_obj_grad(w, b)
    prev_w = list(w)
    prev_g = list(gw)
    prev_b = b
    prev_gb = gb
    step = 1.0 / (lam + 10.0)

    for it in range(max(1, max_iters)):
        gnorm2 = sum(g * g for g in gw) + gb * gb
        if math.sqrt(gnorm2) < 1e-4:
            break
        if it > 0:
            sy = (b - prev_b) * (gb - prev_gb) + sum((w[d] - prev_w[d]) * (gw[d] - prev_g[d]) for d in range(dims))
            ss = (b - prev_b) ** 2 + sum((w[d] - prev_w[d]) ** 2 for d in range(dims))
            if sy > 1e-12 and ss > 1e-16:
                step = max(1e-5, min(10.0, ss / sy))

        alpha = step
        accepted = False
        for _ in range(8):
            cand_w = [w[d] - alpha * gw[d] for d in range(dims)]
            cand_b = b - alpha * gb
            cand_obj, cand_gw, cand_gb = eval_obj_grad(cand_w, cand_b)
            if cand_obj <= cur_obj - 1e-4 * alpha * gnorm2:
                prev_w, prev_g, prev_b, prev_gb = w, gw, b, gb
                w, gw, b, gb, cur_obj = cand_w, cand_gw, cand_b, cand_gb, cand_obj
                accepted = True
                break
            alpha *= 0.4
        if not accepted:
            break

    return w, b


def run_50step_map_drift_check_numpy(
    probe: WhisperPhraseProbe,
    bank_matrix: Any,
    pos_embs: list[Any],
    hard_neg_embs: list[Any],
    *,
    steps: int = 50,
    stream_neg_windows: list[tuple[int, Any]] | None = None,
    neg_hours: float = 0.0,
) -> dict[str, Any]:
    """Run 50 sequential online MAP adaptation steps plus a 24-call positive-only (`fp=[]`) drift check."""
    return WB["run_50step_map_drift_check_numpy"](
        probe,
        bank_matrix,
        pos_embs,
        hard_neg_embs,
        steps=steps,
        stream_neg_windows=stream_neg_windows,
        neg_hours=neg_hours,
        count_triggers_fn=count_cooldown_triggers,
    )


def evaluate_wake_bench_metrics(metrics: dict[str, Any], *, repro_cmd: str) -> tuple[list[dict[str, Any]], bool]:
    """Evaluate hard WhisperWake audio bench thresholds against measured metrics."""
    faph = float(metrics.get("faph", 999.0))
    frr = float(metrics.get("frr", 1.0))
    duty = float(metrics.get("eval_duty_pct", 100.0))
    total_cpu_raw = metrics.get("eval_total_cpu_pct")
    total_cpu = (
        float(total_cpu_raw)
        if isinstance(total_cpu_raw, (int, float)) and not isinstance(total_cpu_raw, bool)
        else float("nan")
    )
    margin = float(metrics.get("adapt_max_neg_margin", -999.0))
    adapt_steps = int(metrics.get("adapt_steps", 0))
    calls, calls_refused = int(metrics.get("adapt_calls", 0)), int(metrics.get("adapt_calls_refused", 0))
    neg_hours = float(metrics.get("neg_hours", 0.0))
    unique_hours_raw = metrics.get("unique_audio_hours")
    unique_hours = float(unique_hours_raw) if isinstance(unique_hours_raw, (int, float)) else neg_hours
    req_hours_raw = metrics.get("requested_neg_hours")
    req_hours = float(req_hours_raw) if isinstance(req_hours_raw, (int, float)) else 0.0
    exposure_ok = unique_hours >= req_hours * 0.99 if req_hours > 0.0 else unique_hours > 0.0

    music_m = metrics.get("wake_over_music_aec3")
    has_music = isinstance(music_m, dict)
    music_total = int(music_m.get("pos_total", 0)) if has_music else 0
    music_frr = float(music_m.get("frr", 1.0)) if has_music else 1.0
    music_measured = bool(music_m.get("aec3_measured", False)) if has_music else True
    music_ok = (not has_music) or (music_total > 0 and math.isfinite(music_frr) and music_frr <= MAX_MUSIC_AEC3_FRR)

    faph_unique_raw = metrics.get("faph_unique")
    faph_unique = (
        float(faph_unique_raw)
        if isinstance(faph_unique_raw, (int, float)) and not isinstance(faph_unique_raw, bool)
        else float("nan")
    )
    short_burst = metrics.get("short_burst")
    sb_ok = False
    sb_detail = ", short_burst=MISSING"
    if isinstance(short_burst, dict):
        sb_faph = float(short_burst.get("faph", 999.0))
        sb_shift = float(short_burst.get("p90_shift_vs_continuous", 999.0))
        sb_clips = int(short_burst.get("clips", 0))
        sb_ok = (
            sb_clips > 0
            and math.isfinite(sb_faph)
            and sb_faph <= MAX_SHORT_BURST_FAPH
            and math.isfinite(sb_shift)
            and sb_shift <= MAX_SHORT_BURST_P90_SHIFT
        )
        sb_detail = (
            f", short_burst(faph={sb_faph:.2f}<={MAX_SHORT_BURST_FAPH:.2f}, "
            f"nm55/1k={float(short_burst.get('nm55_per_1k', 0.0)):.1f}, "
            f"p90_shift={sb_shift:+.2f}<={MAX_SHORT_BURST_P90_SHIFT:+.2f}, "
            f"fa={short_burst.get('false_alarms')}/{sb_clips})"
        )

    corpora_loaded = metrics.get("corpora_loaded")
    leakage_audit = metrics.get("leakage_audit") or {}
    pinned_legacy_only = leakage_audit.get("pinned_corpora") is True
    ami_missing = (
        isinstance(corpora_loaded, list)
        and not pinned_legacy_only
        and not any(isinstance(c, str) and "ami_sdm_test" in c.lower() for c in corpora_loaded)
    )
    ami_detail = ", ami_sdm_test=MISSING" if ami_missing else ""

    faph_within_limit = (
        math.isfinite(faph)
        and faph <= MAX_FAPH
        and math.isfinite(faph_unique)
        and faph_unique <= MAX_FAPH
        and sb_ok
        and not ami_missing
    )
    faph_status = "pass" if (faph_within_limit and exposure_ok) else ("blocked" if faph_within_limit else "fail")
    faph_details = (
        (
            f"blocked: under-hydrated negative corpus (unique_hours={unique_hours:.4f} < requested_hours={req_hours:.2f}; "
            f"hydrate held-out corpora or pass --bench-cache / set QUACK_EVAL_CACHE; "
            f"observed faph={faph:.3f}/hr, faph_unique={faph_unique:.3f}/hr, false_alarms={metrics.get('false_alarms')}, streamed_hours={neg_hours:.4f}{sb_detail}{ami_detail})"
        )
        if faph_status == "blocked"
        else (
            f"faph={faph:.3f}/hr, faph_unique={faph_unique:.3f}/hr (threshold <= {MAX_FAPH:.2f}, "
            f"false_alarms={metrics.get('false_alarms')}, unique_hours={unique_hours:.4f}, "
            f"requested_hours={req_hours:.2f}, streamed_hours={neg_hours:.4f}{sb_detail}{ami_detail})"
        )
    )
    frr_ok = math.isfinite(frr) and frr <= MAX_FRR
    duty_ok = math.isfinite(duty) and duty <= MAX_EVAL_DUTY_PCT
    total_cpu_ok = math.isfinite(total_cpu) and total_cpu <= MAX_EVAL_TOTAL_CPU_PCT
    margin_ok = math.isfinite(margin) and margin >= MIN_ADAPT_MAX_NEG_MARGIN and adapt_steps >= 50
    margin_ok = margin_ok and calls >= MIN_ADAPT_CALLS and calls_refused <= MAX_CALLS_REFUSED * calls
    pos_only = metrics.get("adapt_pos_only")
    pos_only_detail = ""
    if isinstance(pos_only, dict):
        po_bias = float(pos_only.get("bias_rise", 999.0))
        po_norm = float(pos_only.get("norm_ratio", 999.0))
        po_p90 = float(pos_only.get("neg_p90_rise", 999.0))
        po_faph = float(pos_only.get("faph", 999.0))
        po_faph_cap = MAX_FAPH if (math.isfinite(faph) and faph <= MAX_FAPH) else max(MAX_FAPH, faph)
        pos_only_ok = (
            math.isfinite(po_bias)
            and po_bias <= MAX_ADAPT_BIAS_RISE
            and math.isfinite(po_norm)
            and po_norm <= MAX_ADAPT_NORM_RATIO
            and math.isfinite(po_p90)
            and po_p90 <= MAX_ADAPT_NEG_BANK_P90_RISE
            and math.isfinite(po_faph)
            and po_faph <= po_faph_cap + 1e-6
        )
        margin_ok = margin_ok and pos_only_ok
        pos_only_detail = (
            f", pos_only(db={po_bias:+.4f}, norm_r={po_norm:.4f}, p90_rise={po_p90:+.3f}, "
            f"faph={po_faph:.3f}<={po_faph_cap:.2f})"
        )

    gates = [
        {
            "id": "whisper-wake-faph",
            "status": faph_status,
            "duration_ms": float(metrics.get("neg_eval_ms", 0.0)),
            "details": faph_details,
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
        {
            "id": "whisper-wake-frr",
            "status": "pass" if frr_ok else "fail",
            "duration_ms": float(metrics.get("pos_eval_ms", 0.0)),
            "details": f"frr={frr:.4f} (threshold <= {MAX_FRR:.2f}, missed={metrics.get('pos_missed')}/{metrics.get('pos_total')})",
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
        {
            "id": "whisper-wake-eval-duty",
            "status": "pass" if duty_ok else "fail",
            "duration_ms": 0.0,
            "details": f"eval_duty_pct={duty:.2f}% (threshold <= {MAX_EVAL_DUTY_PCT:.1f}%)",
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
        {
            "id": "whisper-wake-eval-total-cpu",
            "status": "pass" if total_cpu_ok else "fail",
            "duration_ms": 0.0,
            "details": f"eval_total_cpu_pct={total_cpu:.2f}% (threshold <= {MAX_EVAL_TOTAL_CPU_PCT:.1f}%)",
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
        {
            "id": "whisper-wake-50step-map-drift",
            "status": "pass" if margin_ok else "fail",
            "duration_ms": float(metrics.get("adapt_ms", 0.0)),
            "details": f"adapt_max_neg_margin={margin:.3f} (threshold >= {MIN_ADAPT_MAX_NEG_MARGIN:.2f}, steps={adapt_steps}, calls refused={calls_refused}/{calls}, "
            f"false alarms refused={int(metrics.get('adapt_rejected_steps', 0)) - calls_refused}/{adapt_steps - calls}, max_drift_l2={metrics.get('adapt_max_drift_l2')}{pos_only_detail})",
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
    ]
    unseen = metrics.get("unseen_speakers") or {}
    unseen_frr, recordings = float(unseen.get("frr", 1.0)), int(unseen.get("recordings", 0))
    known_set = recordings >= MIN_UNSEEN_RECORDINGS and unseen.get("rooms") == UNSEEN_ROOMS
    unseen_ok = known_set and math.isfinite(unseen_frr) and unseen_frr <= MAX_UNSEEN_FRR
    trained_on_complete = leakage_audit.get("trained_on_manifest_complete", True) is True
    repo_model_ok = metrics.get("repo_model") is True and trained_on_complete
    gates.append(
        {
            "id": "whisper-wake-repo-model",
            "status": "pass" if repo_model_ok else "fail",
            "duration_ms": 0.0,
            "details": (
                "the pack must carry this version's Hey Quack model and a complete train_cal_pcm_hashes.json "
                "covering every hash in packaging/wake-pack/hey_quack.trained-on.sha256; rebuild with "
                "packaging/wake-pack/build-whisper-wake-pack.sh"
                + (
                    f" (stale manifest missing {leakage_audit.get('trained_on_hashes_missing')} trained-on hashes)"
                    if not trained_on_complete
                    else ""
                )
            ),
            "repro_cmd": repro_cmd,
            "artifacts": [],
        }
    )
    gates.append(
        {
            "id": "whisper-wake-unseen-speakers",
            "status": "pass" if unseen_ok else "fail",
            "duration_ms": 0.0,
            "details": (
                f"unseen_frr={unseen_frr:.4f} (threshold <= {MAX_UNSEEN_FRR:.2f}, missed={unseen.get('pos_missed')}/{unseen.get('pos_total')}, "
                f"recordings={recordings}, rooms={unseen.get('rooms')}, needs {MIN_UNSEEN_RECORDINGS} and {UNSEEN_ROOMS}: "
                "packaging/wake-pack/train_hey_quack.py --work DIR --test-voices <bench cache>)"
            ),
            "repro_cmd": repro_cmd,
            "artifacts": [],
        }
    )
    if has_music:
        music_status = "fail" if not music_ok else ("pass" if music_measured else "blocked")
        gates.append(
            {
                "id": "whisper-wake-music-aec3-frr",
                "status": music_status,
                "duration_ms": 0.0,
                "details": (
                    f"music_frr={music_frr:.4f} (threshold <= {MAX_MUSIC_AEC3_FRR:.2f}, "
                    f"missed={music_m.get('pos_missed')}/{music_total}, backend={music_m.get('aec3_backend')}, "
                    f"measured={music_m.get('aec3_measured')}; pass --aec3-bin with audio-bench webrtc-system to verify)"
                ),
                "repro_cmd": repro_cmd,
                "artifacts": [],
            }
        )
    return gates, all(g["status"] == "pass" for g in gates)


def _locate_pack_dir(explicit: Path | None, bench_cache: Path, auto_compile: bool) -> Path:
    candidates: list[Path] = []
    if explicit is not None:
        candidates.append(explicit)
    for env_k in ("QUACK_WHISPER_WAKE_PACK", "QUACK_WHISPER_WAKE_DIR", "QUACK_WAKE_PACK_DIR"):
        val = os.environ.get(env_k, "").strip()
        if val:
            candidates.append(Path(val))
    candidates.extend([DEFAULT_WAKE_PACK, REPO_ROOT / "out" / "whisper-wake"])

    for cand in candidates:
        if (cand / "tiny-encoder.int8.onnx").is_file() and (cand / "presets" / "hey_quack.qwake").is_file():
            return cand.resolve()

    if auto_compile:
        enc = bench_cache / "models" / "whisper-tiny" / "tiny-encoder.int8.onnx"
        compiler = REPO_ROOT / "packaging" / "wake-pack" / "compile_whisper_wake_pack.py"
        if enc.is_file() and compiler.is_file():
            target = (explicit or DEFAULT_WAKE_PACK).resolve()
            target.mkdir(parents=True, exist_ok=True)
            shutil.copy2(enc, target / "tiny-encoder.int8.onnx")
            cmd = [
                sys.executable,
                str(compiler),
                "--encoder",
                str(target / "tiny-encoder.int8.onnx"),
                "--out-dir",
                str(target),
                "--bench-cache",
                str(bench_cache),
            ]
            subprocess.run(cmd, check=True)
            return target

    raise FileNotFoundError(
        "WhisperWake pack with tiny-encoder.int8.onnx + presets/hey_quack.qwake not found; "
        "build with `packaging/wake-pack/build-whisper-wake-pack.sh ~/.cache/quack-wake-pack` "
        "or pass --auto-compile"
    )


def _build_whisper_mel_fb() -> Any:
    import numpy as np

    sr, n_fft, n_mels = SAMPLE_RATE, 400, 80

    def hz_to_mel(f: Any) -> Any:
        f_sp = 200.0 / 3.0
        min_log_hz = 1000.0
        min_log_mel = min_log_hz / f_sp
        logstep = np.log(6.4) / 27.0
        return np.where(
            f >= min_log_hz,
            min_log_mel + np.log(np.maximum(f, 1e-10) / min_log_hz) / logstep,
            f / f_sp,
        )

    def mel_to_hz(m: Any) -> Any:
        f_sp = 200.0 / 3.0
        min_log_hz = 1000.0
        min_log_mel = min_log_hz / f_sp
        logstep = np.log(6.4) / 27.0
        return np.where(m >= min_log_mel, min_log_hz * np.exp(logstep * (m - min_log_mel)), m * f_sp)

    fftfreqs = np.linspace(0.0, sr / 2.0, n_fft // 2 + 1)
    f_pts = mel_to_hz(np.linspace(hz_to_mel(np.array(0.0)), hz_to_mel(np.array(sr / 2.0)), n_mels + 2))
    fb = np.zeros((n_mels, n_fft // 2 + 1), dtype=np.float32)
    for i in range(n_mels):
        lower = (fftfreqs - f_pts[i]) / (f_pts[i + 1] - f_pts[i])
        upper = (f_pts[i + 2] - fftfreqs) / (f_pts[i + 2] - f_pts[i + 1])
        fb[i] = np.maximum(0.0, np.minimum(lower, upper)) * (2.0 / (f_pts[i + 2] - f_pts[i]))
    return fb


def _read_wav_f32_16k(path: Path) -> Any:
    import numpy as np

    with wave.open(str(path), "rb") as wf:
        sw, sr, ch = wf.getsampwidth(), wf.getframerate(), wf.getnchannels()
        buf = wf.readframes(wf.getnframes())
    if sw == 2:
        raw = np.frombuffer(buf, dtype=np.int16).astype(np.float32) / 32768.0
    elif sw == 3:
        b = np.frombuffer(buf, dtype=np.uint8).reshape(-1, 3)
        s = b[:, 0].astype(np.int32) | (b[:, 1].astype(np.int32) << 8) | (b[:, 2].astype(np.int32) << 16)
        raw = np.where(s >= 0x800000, s - 0x1000000, s).astype(np.float32) / 8388608.0
    else:
        raw = np.frombuffer(buf, dtype=np.int32).astype(np.float32) / 2147483648.0
    if ch > 1:
        raw = raw[::ch]
    if sr != SAMPLE_RATE and len(raw) > 1:
        idx = np.linspace(0, len(raw) - 1, max(1, int(round(len(raw) * SAMPLE_RATE / sr))))
        raw = np.interp(idx, np.arange(len(raw)), raw).astype(np.float32)
    return raw.astype(np.float32)


def _make_kitchen_tv_noise(n: int, rng: Any) -> Any:
    import numpy as np

    w = rng.standard_normal(n).astype(np.float32)
    f = np.fft.rfft(w)
    freqs = np.fft.rfftfreq(n, d=1.0 / SAMPLE_RATE)
    shaping = 1.0 / np.maximum(freqs, 80.0) ** 0.5
    shaping[0] = 0.0
    pink = np.fft.irfft(f * shaping, n=n).astype(np.float32)
    pink /= float(np.sqrt(np.mean(pink * pink))) + 1e-12
    # Add short transient dish/cutlery clinks (2.4 kHz + 4.8 kHz damped impulses)
    t = np.arange(n, dtype=np.float32) / SAMPLE_RATE
    clink = np.zeros(n, dtype=np.float32)
    for pos in rng.integers(0, max(1, n - 1600), size=max(1, n // 16000)):
        seg = np.arange(min(1600, n - int(pos)), dtype=np.float32) / SAMPLE_RATE
        burst = np.exp(-seg * 45.0) * (0.6 * np.sin(2.0 * math.pi * 2400.0 * seg) + 0.4 * np.sin(2.0 * math.pi * 4850.0 * seg))
        clink[int(pos) : int(pos) + len(seg)] += burst.astype(np.float32)
    # Add soft modulated TV-like voice-band rumble (300-1400 Hz)
    tv = 0.15 * np.sin(2.0 * math.pi * 440.0 * t + 0.5 * np.sin(2.0 * math.pi * 3.5 * t)).astype(np.float32)
    mix = 0.70 * pink + 0.20 * clink + 0.10 * tv
    return (mix / (float(np.sqrt(np.mean(mix * mix))) + 1e-12)).astype(np.float32)


def _softly(speech: Any) -> Any:
    """A voice across a quiet room, -42 dBFS while it speaks: the calls Kitchen missed on 28 December 2026."""
    import numpy as np

    loudness = np.sqrt(np.mean(speech[: len(speech) // 320 * 320].reshape(-1, 320) ** 2, axis=1))
    speaking = loudness[loudness > loudness.max() * 0.12]
    return (speech / float(np.sqrt(np.mean(speaking**2))) * 10 ** (-42.0 / 20.0)).astype(np.float32)


def _mix_snr(speech: Any, noise: Any, snr_db: float) -> Any:
    import numpy as np

    n = len(speech)
    if len(noise) < n:
        noise = np.tile(noise, int(math.ceil(n / max(1, len(noise)))))[:n]
    else:
        noise = noise[:n]
    s_rms = float(np.sqrt(np.mean(speech * speech))) + 1e-8
    n_rms = float(np.sqrt(np.mean(noise * noise))) + 1e-8
    scale = (s_rms / n_rms) / (10.0 ** (snr_db / 20.0))
    return np.clip(speech + noise * scale, -1.0, 1.0).astype(np.float32)


def _read_htf_f32_16k(path: Path) -> Any:
    return WB["read_validated_htf_f32_16k"](path)


def _synth_music_bed_16k_np(n_samples: int, music_dbfs: float, seed: int) -> Any:
    import numpy as np

    rng = np.random.default_rng(seed)
    t = np.arange(n_samples, dtype=np.float32) / SAMPLE_RATE
    chords = (
        (110.0, 220.0, 261.63, 329.63, 493.88, 659.25),
        (146.83, 220.0, 293.66, 349.23, 523.25, 659.25),
    )
    mus = np.zeros(n_samples, dtype=np.float32)
    half = n_samples // 2
    for f_hz in chords[0]:
        mus[:half] += np.sin(2.0 * math.pi * f_hz * t[:half])
    for f_hz in chords[1]:
        mus[half:] += np.sin(2.0 * math.pi * f_hz * t[half:])
    brush = rng.standard_normal(n_samples).astype(np.float32)
    bf = np.fft.rfftfreq(n_samples, d=1.0 / SAMPLE_RATE)
    brush = np.fft.irfft(np.fft.rfft(brush) * np.where((bf >= 200.0) & (bf <= 6000.0), 1.0, 0.0), n=n_samples).astype(np.float32)
    brush /= float(np.std(brush)) + 1e-8
    beat = 0.25 + 0.75 * np.exp(-((t * 2.0) % 1.0) * 10.0).astype(np.float32)
    mix = mus / (float(np.max(np.abs(mus))) + 1e-8) * 0.60 + brush * beat * 0.35
    rms = float(np.sqrt(np.mean(mix * mix))) + 1e-8
    target = 10.0 ** (music_dbfs / 20.0)
    return np.clip(mix * (target / rms), -0.98, 0.98).astype(np.float32)


def _python_board_room_and_aec_fallback(
    speech_16k: Any,
    board_profile: dict[str, Any],
    *,
    music_dbfs: float,
    speech_dbfs: float,
    seed: int,
) -> Any:
    """Deterministic Python fallback modeling BoardAcousticProfile + the linear echo subtraction the wake model hears."""
    import numpy as np

    sr = SAMPLE_RATE
    warmup = sr * 2
    tail = sr // 2
    # Level near-end speech to active speech_dbfs
    active = speech_16k[np.abs(speech_16k) > 0.0056]
    s_rms = float(np.sqrt(np.mean(active * active))) if len(active) else (float(np.sqrt(np.mean(speech_16k * speech_16k))) + 1e-8)
    s_target = 10.0 ** (speech_dbfs / 20.0)
    speech_lvl = np.clip(speech_16k * min(s_target / max(s_rms, 1e-8), 0.95 / max(float(np.max(np.abs(speech_16k))), 1e-6)), -0.98, 0.98).astype(np.float32)

    total = warmup + len(speech_lvl) + tail
    music = _synth_music_bed_16k_np(total, music_dbfs, seed)
    g = 10.0 ** (float(board_profile["coupling_db"]) / 20.0)
    drive = float(board_profile["nonlinear_drive"])
    delay_samp = (int(board_profile["delay_ms"]) * sr) // 1000
    if board_profile.get("htf_path"):
        rir = _read_htf_f32_16k(Path(board_profile["htf_path"]))
    else:
        rt60_s = max(0.05, int(board_profile["rt60_ms"]) / 1000.0)
        r_len = max(64, int(rt60_s * sr))
        rng = np.random.default_rng(int(board_profile["seed"]) & 0xFFFFFFFF)
        t_r = np.arange(r_len, dtype=np.float32) / sr
        rir = rng.standard_normal(r_len).astype(np.float32) * np.exp(-6.9077554 * t_r / rt60_s)
        rir[0] = 0.0
        refl_e = float(np.sum(rir * rir)) + 1e-12
        rir *= math.sqrt((10.0 ** (-float(board_profile["direct_to_reverb_db"]) / 10.0)) / refl_e)
        rir[0] = 1.0
        rir /= float(np.linalg.norm(rir)) + 1e-12

    u_lin = g * music
    if drive > 1e-4:
        u_nl = g * np.tanh(drive * music) / math.tanh(drive)
    else:
        u_nl = u_lin
    # The subtraction removes 80% (-14 dB) of the linear echo path, as measured on a real display with music
    # (10 to 16 dB). Distortion and late reverb survive, and nothing suppresses the near end.
    n_fft = 1 << (total + len(rir) - 1).bit_length()
    rir_f = np.fft.rfft(rir.astype(np.float64), n=n_fft)
    u_del = np.zeros(total, dtype=np.float64)
    u_lin_del = np.zeros(total, dtype=np.float64)
    if delay_samp < total:
        u_del[delay_samp:] = u_nl[: total - delay_samp]
        u_lin_del[delay_samp:] = u_lin[: total - delay_samp]
    echo_total = np.fft.irfft(np.fft.rfft(u_del, n=n_fft) * rir_f, n=n_fft)[:total]
    # AEC3 linear filter covers first 200 ms of RIR
    rir_aec = rir.copy()
    rir_aec[min(len(rir_aec), 3200) :] = 0.0
    echo_linear_est = np.fft.irfft(np.fft.rfft(u_lin_del, n=n_fft) * np.fft.rfft(rir_aec.astype(np.float64), n=n_fft), n=n_fft)[:total]
    residual_echo = (echo_total - 0.80 * echo_linear_est).astype(np.float32)

    near = np.zeros(total, dtype=np.float32)
    near[warmup : warmup + len(speech_lvl)] = speech_lvl
    noise_rms = 10.0 ** (float(board_profile["noise_dbfs"]) / 20.0) if float(board_profile["noise_dbfs"]) > -119.0 else 0.0
    rng_n = np.random.default_rng(seed ^ 0x5155)
    noise = (rng_n.standard_normal(total).astype(np.float32) * noise_rms) if noise_rms > 0.0 else 0.0
    out = np.clip(near + residual_echo + noise, -1.0, 1.0).astype(np.float32)
    win_lo = max(0, warmup - int(0.15 * sr))
    win_hi = min(total, warmup + len(speech_lvl) + int(0.35 * sr))
    return out[win_lo:win_hi]


def _build_wake_over_music_aec3_positives(
    pos_wavs: list[Path],
    board_profile: dict[str, Any],
    *,
    bench_cache: Path,
    aec3_bin: Path | None = None,
    aec3_cache_dir: Path | None = None,
) -> tuple[list[tuple[str, Any]], str, bool, float | None, str]:
    """Build wake-over-music-through-AEC3 positives with strict provenance verification."""
    import hashlib

    conditions = (
        ("music20_sp22", -20.0, -22.0),
        ("music17_sp22", -17.0, -22.0),
        ("music20_sp26", -20.0, -26.0),
    )
    h = hashlib.sha256()
    h.update(json.dumps(board_profile, sort_keys=True).encode("utf-8"))
    if board_profile.get("htf_path"):
        h.update(Path(board_profile["htf_path"]).read_bytes())
    for wp in pos_wavs:
        h.update(wp.name.encode("utf-8"))
        h.update(wp.read_bytes())
    key = f"{board_profile['board']}-{h.hexdigest()[:16]}"

    cache_root = aec3_cache_dir or (bench_cache / "aec3-music-positives" / key)
    samples: list[tuple[str, Any]] = []

    cache_ok, prov_status, mean_erle = WB["verify_aec3_cache_provenance"](
        cache_root, conditions=conditions, pos_wavs=pos_wavs, board_profile=board_profile
    )

    if aec3_bin is not None and aec3_bin.is_file() and os.access(aec3_bin, os.X_OK) and not cache_ok:
        in_dir = pos_wavs[0].parent
        for cond_id, m_db, s_db in conditions:
            cdir = cache_root / cond_id
            cdir.mkdir(parents=True, exist_ok=True)
            cmd = [
                str(aec3_bin),
                "virtual-room-aec3",
                "--board-profile",
                board_profile["profile_path"],
                "--preset",
                board_profile["preset"],
                "--in-dir",
                str(in_dir),
                "--out-dir",
                str(cdir),
                "--music-dbfs",
                str(m_db),
                "--speech-dbfs",
                str(s_db),
            ]
            res = subprocess.run(cmd, capture_output=True, text=True, check=True, timeout=180)
            for line in res.stdout.splitlines():
                if line.startswith("RESULT "):
                    meta = json.loads(line[len("RESULT ") :])
                    meta["preset"] = board_profile["preset"]
                    meta["profile_sha256"] = board_profile["profile_sha256"]
                    meta["htf_sha256"] = board_profile.get("htf_sha256")
                    in_shas = {wp.name: WB["sha256_file"](wp) for wp in pos_wavs}
                    for row in meta.get("files") or []:
                        fn = row.get("file")
                        if fn in in_shas and (cdir / fn).is_file():
                            row["input_sha256"] = in_shas[fn]
                            row["output_sha256"] = WB["sha256_file"](cdir / fn)
                    (cdir / "meta.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
                    break
        cache_ok, prov_status, mean_erle = WB["verify_aec3_cache_provenance"](
            cache_root, conditions=conditions, pos_wavs=pos_wavs, board_profile=board_profile
        )

    if cache_ok:
        for cond_id, _, _ in conditions:
            cdir = cache_root / cond_id
            for wp in pos_wavs:
                samples.append((f"{wp.stem}:{cond_id}", _read_wav_f32_16k(cdir / wp.name)))
        return samples, "webrtc-aec3", True, mean_erle, "verified"

    for c_idx, (cond_id, m_db, s_db) in enumerate(conditions):
        for w_idx, wp in enumerate(pos_wavs):
            clean = _read_wav_f32_16k(wp)
            post = _python_board_room_and_aec_fallback(
                clean,
                board_profile,
                music_dbfs=m_db,
                speech_dbfs=s_db,
                seed=0xA3C3_0000 ^ (c_idx * 1000 + w_idx),
            )
            samples.append((f"{wp.stem}:{cond_id}", post))
    return samples, "python-board-aec-fallback", False, None, f"fallback:{prov_status}"


def run_real_audio_benchmark(
    *,
    pack_dir: Path,
    bench_cache: Path,
    probe_id: str = "hey_quack",
    neg_hours: float = 0.40,
    adapt_steps: int = 50,
    threads: int = 4,
    board: str = DEFAULT_BOARD,
    board_profile_path: Path | None = None,
    board_preset: str | None = None,
    aec3_bin: Path | None = None,
    aec3_cache_dir: Path | None = None,
    allow_legacy_pack: bool = False,
    require_manifest: bool = False,
    unseen_corpora: frozenset[str] | None = None,
) -> dict[str, Any]:
    """Run real WhisperWake streaming benchmark over cached multilingual corpora + RIRs + AEC3 music positives."""
    import numpy as np
    import onnxruntime as ort

    t_all = time.perf_counter()
    train_cal_hashes, manifest_verified, manifest_status = WB["load_train_cal_pcm_manifest"](
        pack_dir, allow_legacy_pack=allow_legacy_pack, require_manifest=require_manifest
    )
    only = unseen_corpora  # Set for the household's own pack, whatever manifest someone adds to it later.
    board_profile = load_board_acoustic_profile(
        board=board, profile_path=board_profile_path, preset=board_preset
    )
    encoder_path = pack_dir / "tiny-encoder.int8.onnx"
    probe_path = pack_dir / "presets" / f"{probe_id}.qwake"
    neg_bank_path = pack_dir / "neg_bank.qnb1"
    probe = read_qwake(probe_path)
    neg_bank = read_qnb1(neg_bank_path) if neg_bank_path.is_file() else None

    so = build_ort_session_options(ort, threads=threads)
    enc = ort.InferenceSession(str(encoder_path), sess_options=so, providers=["CPUExecutionProvider"])

    mel_fb = _build_whisper_mel_fb()
    hann = np.hanning(401)[:-1].astype(np.float32)
    w_np = np.asarray(probe.weights, dtype=np.float32)
    b_f = float(probe.bias)
    thr = float(probe.threshold)

    def _extract_windows(x: Any) -> tuple[list[Any], float]:
        xn = WB["window_rms_norm_parity"](x)
        xp = np.pad(xn, (200, 200), mode="reflect")
        nf = (len(xp) - 400) // 160 + 1
        frames = np.lib.stride_tricks.as_strided(
            xp, shape=(nf, 400), strides=(xp.strides[0] * 160, xp.strides[0])
        )
        sp = np.fft.rfft(frames * hann[None, :], axis=1)
        mel = mel_fb @ (sp.real ** 2 + sp.imag ** 2).astype(np.float32).T
        ls = np.log10(np.maximum(mel, 1e-10))
        ls = np.maximum(ls, ls.max() - 8.0)
        ls = (ls + 4.0) / 4.0
        t_even = min(600, ls.shape[1] & ~1)
        if t_even < 6:
            return [], 0.0
        mel_in = ls[None, :, :t_even].astype(np.float32)
        t_e0 = time.perf_counter()
        (cv,) = enc.run(["n_layer_cross_v"], {"mel": mel_in})
        eval_s = time.perf_counter() - t_e0
        h = np.concatenate([cv[-1, 0], cv[-2, 0]], axis=-1)
        te = h.shape[0]
        ewin = WIN_MEL_FRAMES // 2
        ehop = HOP_MEL_FRAMES // 2
        if te <= ewin:
            slices = [h]
        else:
            slices = [h[s : s + ewin] for s in range(0, te - ewin + 1, ehop)]
            if (te - ewin) % ehop != 0:
                slices.append(h[te - ewin : te])
        feats = []
        for sl in slices:
            n = sl.shape[0]
            bins = [
                sl[(b * n) // N_BINS : max((b * n) // N_BINS + 1, ((b + 1) * n) // N_BINS)].mean(axis=0)
                for b in range(N_BINS)
            ]
            v = np.concatenate(bins)
            feats.append((v / (np.linalg.norm(v) + 1e-8)).astype(np.float32))
        return feats, eval_s

    def _display_looks(clip: Any) -> list[Any]:
        """What a display computes around the end of a call: hiss before and after, and the last 1.2 s every 200 ms.
        It starts before the recording ends: a display looks while someone speaks, and some end in 0.3 s of silence.

        WHY: whole clips are something no display ever hears; they hid how the model does on real calls."""
        around = np.random.default_rng(5).standard_normal(len(clip) + SAMPLE_RATE * 3).astype(np.float32) * 8e-4
        around[SAMPLE_RATE * 2 : SAMPLE_RATE * 2 + len(clip)] += clip
        end = SAMPLE_RATE * 2 + len(clip) - 1600
        looks = [_extract_windows(around[at - STREAM_WIN_SAMPLES : at])[0] for at in range(end - 6400, end + 6401, STREAM_HOP_SAMPLES)]
        return [f for feats in looks for f in feats]

    rng = np.random.default_rng(20261208)
    rirs = []
    for rp in sorted(glob.glob(str(bench_cache / "rirs" / "*.wav")))[:12]:
        r = _read_wav_f32_16k(Path(rp))
        rirs.append(r / (float(np.sqrt(np.sum(r * r))) + 1e-12))
    if not rirs:
        t_ir = np.arange(4800, dtype=np.float32) / SAMPLE_RATE
        r = rng.standard_normal(4800).astype(np.float32) * np.exp(-t_ir * 14.0)
        r[0] = 1.0
        rirs = [r / (float(np.sqrt(np.sum(r * r))) + 1e-12)]

    # 1. Discover held-out negative corpora lazily via the shared leak-free manifest loader
    # (supports 10+ hours with <200 MB RAM and excludes every PCM SHA-256 in train_cal_pcm_hashes.json).
    static_neg_clips: list[tuple[str, Any]] = []
    # Add phonetic confusers (rust-parity-wavs neg__* + repo negatives).
    for conf_dir in (bench_cache / "rust-parity-wavs", REPO_ROOT / "crates" / "wakeword" / "fixtures" / "negatives"):
        if only is not None or not conf_dir.is_dir():
            continue  # The pack may have trained on these confusers.
        for wp in sorted(conf_dir.glob("*.wav")):
            if conf_dir.name == "rust-parity-wavs" and not wp.name.startswith("neg__"):
                continue
            static_neg_clips.append((f"confuser:{wp.stem}", _read_wav_f32_16k(wp)))

    # Add synthetic kitchen/TV noise.
    kitchen_noise = _make_kitchen_tv_noise(SAMPLE_RATE * 12, rng)
    static_neg_clips.append(("synthetic_kitchen_tv", kitchen_noise * 0.08))

    # Build round-robin lazy clip stream filtered by train_cal_pcm_hashes.json + PCM content SHA-256 dedup.
    target_unique_samples = int(max(60.0, neg_hours * 3600.0) * SAMPLE_RATE)
    seen_pcm_hashes: set[str] = set()
    neg_stats: dict[str, Any] = {}
    static_dedup_dropped = 0
    static_manifest_excluded = 0

    def _iter_all_negative_clips() -> Any:
        nonlocal static_dedup_dropped, static_manifest_excluded
        rir_aug_count = 0
        for label, clip in static_neg_clips:
            if train_cal_hashes and (WB["clip_pcm_hashes"](clip) & train_cal_hashes):
                static_manifest_excluded += 1
                continue
            ch = WB["pcm_content_sha256"](clip)
            if ch in seen_pcm_hashes:
                static_dedup_dropped += 1
                continue
            seen_pcm_hashes.add(ch)
            yield label, clip
        for label, clip in WB["iter_heldout_cache_clips"](
            bench_cache, train_cal_hashes=train_cal_hashes, stats_out=neg_stats, only=only
        ):
            clip_np = np.asarray(clip, dtype=np.float32)
            ch = WB["pcm_content_sha256"](clip_np)
            if ch in seen_pcm_hashes:
                static_dedup_dropped += 1
                continue
            seen_pcm_hashes.add(ch)
            yield label, clip_np
            if rir_aug_count < 36:
                rev = np.convolve(clip_np, rirs[rir_aug_count % len(rirs)], mode="full")[: len(clip_np)].astype(np.float32)
                noisy = _mix_snr(rev, kitchen_noise, [10.0, 5.0, 0.0][rir_aug_count % 3])
                yield f"{label}_rir_noisy", noisy
                rir_aug_count += 1

    # 2. Stream negative audio with realistic ambient quiet intervals + VAD gating.
    # Track unique raw audio hours separately from quiet-padded streamed hours; retain ALL VAD-active scores.
    t_neg0 = time.perf_counter()
    cpu_neg0 = process_cpu_secs()
    false_alarms = 0
    neg_clips_streamed = 0
    total_neg_samples = 0
    unique_audio_samples = 0
    ort_eval_secs = 0.0
    vad_active_windows = 0
    total_stream_windows = 0
    hard_neg_embs: list[Any] = []
    stream_neg_windows: list[tuple[int, Any]] = []
    neg_event_scores: list[tuple[int, float]] = []
    corpus_seconds: dict[str, float] = {}
    corpus_scores: dict[str, list[float]] = {}
    corpus_fas: dict[str, int] = {}
    short_burst_pool: dict[str, list[Any]] = {}
    refractory_samples = int(round(COOLDOWN_SECS * SAMPLE_RATE))
    last_trigger_sample = -refractory_samples * 10
    ambient_quiet = rng.standard_normal(SAMPLE_RATE * 4).astype(np.float32) * 0.0015

    for label, clip in _iter_all_negative_clips():
        corpus_key = label.split(":")[0]
        if (
            not label.startswith("confuser:")
            and not label.startswith("synthetic_")
            and not label.endswith("_rir_noisy")
            and len(clip) >= int(1.0 * SAMPLE_RATE)
        ):
            pool = short_burst_pool.setdefault(corpus_key, [])
            if len(pool) < 200:
                pool.append(clip)
        seg = np.concatenate([ambient_quiet, clip, ambient_quiet[: SAMPLE_RATE * 2]])
        n_seg = len(seg)
        pos, talk_since, near_miss = 0, None, -SAMPLE_RATE * 10
        recheck_at: int | None = None
        last_recheck_pos = -1

        def _score_window(win_pcm: Any, at_pos: int, is_recheck: bool) -> float | None:
            nonlocal false_alarms, last_trigger_sample, ort_eval_secs, near_miss, recheck_at, last_recheck_pos
            feats, es = _extract_windows(win_pcm)
            ort_eval_secs += es
            if not feats:
                return None
            scores = [float(np.dot(f, w_np) + b_f) for f in feats]
            best_idx = int(np.argmax(scores))
            best_sc = scores[best_idx]
            abs_sample = total_neg_samples + at_pos
            neg_event_scores.append((abs_sample, best_sc))
            corpus_scores.setdefault(corpus_key, []).append(best_sc)
            if best_sc >= thr and (abs_sample - last_trigger_sample) >= refractory_samples:
                false_alarms += 1
                corpus_fas[corpus_key] = corpus_fas.get(corpus_key, 0) + 1
                last_trigger_sample = abs_sample
            if best_sc >= thr - 1.2 and len(hard_neg_embs) < 32:
                hard_neg_embs.append(feats[best_idx])
            if best_sc >= thr - 1.2 and len(stream_neg_windows) < 4000:
                stream_neg_windows.append((abs_sample, feats[best_idx]))
            if best_sc >= thr - 0.15:
                near_miss = at_pos
            if is_recheck:
                last_recheck_pos = at_pos
                recheck_at = None
            elif at_pos != last_recheck_pos and (thr - QUIET_RECHECK_NEAR_MISS_MARGIN) <= best_sc < thr:
                recheck_at = at_pos + RECHECK_DELAY_SAMPLES
            return best_sc

        while pos + STREAM_WIN_SAMPLES <= n_seg:
            win = seg[pos : pos + STREAM_WIN_SAMPLES]
            total_stream_windows += 1
            win_rms = float(np.sqrt(np.mean(win * win)))
            hop = STREAM_HOP_SAMPLES
            if win_rms < VAD_RMS_THRESHOLD:
                talk_since = None
                if recheck_at is not None and pos >= recheck_at:
                    vad_active_windows += 1
                    _score_window(win, pos, is_recheck=True)
            else:
                talk_since = pos if talk_since is None else talk_since
                vad_active_windows += 1
                recheck_at = None
                _score_window(win, pos, is_recheck=False)
                if pos - talk_since > 40_000 and pos - near_miss >= 24_000:
                    hop *= 2  # `ChatterEvalHopController` in whisper_dispatch.rs
            pos += hop
        total_neg_samples += n_seg
        unique_audio_samples += len(clip)
        neg_clips_streamed += 1
        corpus_seconds[corpus_key] = corpus_seconds.get(corpus_key, 0.0) + (len(clip) / float(SAMPLE_RATE))
        if unique_audio_samples >= target_unique_samples:
            break

    neg_eval_ms = (time.perf_counter() - t_neg0) * 1000.0
    neg_cpu_secs = max(0.0, process_cpu_secs() - cpu_neg0)
    total_neg_secs = total_neg_samples / float(SAMPLE_RATE)
    unique_audio_hours = unique_audio_samples / (3600.0 * SAMPLE_RATE)
    neg_hours_measured = max(total_neg_secs / 3600.0, 1e-6)
    faph = false_alarms / neg_hours_measured
    faph_unique = false_alarms / max(unique_audio_hours, 1e-6)
    eval_duty_pct = (ort_eval_secs / max(total_neg_secs, 1e-6)) * 100.0
    eval_total_cpu_pct = (neg_cpu_secs / max(total_neg_secs, 1e-6)) * 100.0

    # 2b. Per-corpus breakdown + isolated short-burst conversational stress evaluation.
    # WHY: real household speech contains many isolated 0.4-0.9 s turns/babbles/clinks in a quiet
    # room; continuous 6-10 s read-speech streams alone miss temporal-envelope shortcuts (+0.9 logit).
    all_cont_scores = np.array([sc for _, sc in neg_event_scores], dtype=np.float32)
    cont_p90 = float(np.percentile(all_cont_scores, 90)) if len(all_cont_scores) else -99.0
    cont_nm55 = int(np.sum((all_cont_scores >= thr - 0.55) & (all_cont_scores < thr))) if len(all_cont_scores) else 0
    per_corpus: dict[str, dict[str, Any]] = {}
    for ck in sorted(corpus_seconds):
        arr = np.asarray(corpus_scores.get(ck) or [], dtype=np.float32)
        c_hrs = corpus_seconds[ck] / 3600.0
        c_fa = corpus_fas.get(ck, 0)
        c_nm55 = int(np.sum((arr >= thr - 0.55) & (arr < thr))) if len(arr) else 0
        per_corpus[ck] = {
            "unique_hours": round(c_hrs, 4),
            "evals": int(len(arr)),
            "false_alarms": int(c_fa),
            "faph_unique": round(c_fa / max(c_hrs, 1e-6), 4),
            "nm55": c_nm55,
            "nm55_per_1k": round(1000.0 * c_nm55 / max(1, len(arr)), 2),
            "p50": round(float(np.percentile(arr, 50)), 3) if len(arr) else None,
            "p90": round(float(np.percentile(arr, 90)), 3) if len(arr) else None,
            "p99": round(float(np.percentile(arr, 99)), 3) if len(arr) else None,
            "max": round(float(np.max(arr)), 3) if len(arr) else None,
        }

    sb_rng = np.random.default_rng(20261230)
    sb_scores: list[float] = []
    sb_fa = 0
    sb_clips = 0
    sb_audio_s = 0.0
    sb_fade = np.linspace(0.0, math.pi, 240, dtype=np.float32)
    sb_fade_in = 0.5 * (1.0 - np.cos(sb_fade))
    sb_fade_out = 0.5 * (1.0 + np.cos(sb_fade))
    for ck in sorted(short_burst_pool):
        for ci, clip in enumerate(short_burst_pool[ck]):
            crops = 2 if len(clip) >= int(2.4 * SAMPLE_RATE) else 1
            for crop_i in range(crops):
                dur = int(sb_rng.uniform(0.40, 0.90) * SAMPLE_RATE)
                if len(clip) < dur + 480:
                    continue
                if crops == 2:
                    half = len(clip) // 2
                    lo = 0 if crop_i == 0 else max(0, half)
                    hi = max(lo + 1, (half if crop_i == 0 else len(clip)) - dur)
                    if hi <= lo:
                        continue
                    st = int(sb_rng.integers(lo, hi))
                else:
                    st = int(sb_rng.integers(0, len(clip) - dur))
                snip = clip[st : st + dur].copy()
                snip[:240] *= sb_fade_in
                snip[-240:] *= sb_fade_out
                if (ci + crop_i) % 2 == 1 and rirs:
                    snip = np.convolve(snip, rirs[(ci + crop_i) % len(rirs)], mode="full")[:dur].astype(np.float32)
                s_rms = float(np.sqrt(np.mean(snip * snip)))
                if s_rms < 1e-4:
                    continue
                lvl = 10.0 ** (float(sb_rng.uniform(-42.0, -20.0)) / 20.0)
                snip = np.clip(snip * (lvl / s_rms), -0.98, 0.98).astype(np.float32)
                lead = int(1.3 * SAMPLE_RATE)
                buf = sb_rng.standard_normal(lead + dur + int(0.6 * SAMPLE_RATE)).astype(np.float32) * (
                    10.0 ** (float(sb_rng.uniform(-62.0, -52.0)) / 20.0)
                )
                buf[lead : lead + dur] += snip
                sb_clips += 1
                sb_audio_s += len(buf) / float(SAMPLE_RATE)
                burst_end = lead + dur
                hit_burst = False
                burst_recheck_at: int | None = None
                for end_pos in range(lead + 5600, min(len(buf), burst_end + 2400) + 1, STREAM_HOP_SAMPLES):
                    if end_pos < STREAM_WIN_SAMPLES:
                        continue
                    feats, _ = _extract_windows(buf[end_pos - STREAM_WIN_SAMPLES : end_pos])
                    if not feats:
                        continue
                    sc = max(float(np.dot(f, w_np) + b_f) for f in feats)
                    sb_scores.append(sc)
                    if sc >= thr:
                        hit_burst = True
                    elif (thr - QUIET_RECHECK_NEAR_MISS_MARGIN) <= sc < thr:
                        burst_recheck_at = end_pos + RECHECK_DELAY_SAMPLES
                if not hit_burst and burst_recheck_at is not None and burst_recheck_at <= len(buf):
                    feats, _ = _extract_windows(buf[burst_recheck_at - STREAM_WIN_SAMPLES : burst_recheck_at])
                    if feats:
                        sc = max(float(np.dot(f, w_np) + b_f) for f in feats)
                        sb_scores.append(sc)
                        if sc >= thr:
                            hit_burst = True
                if hit_burst:
                    sb_fa += 1
    sb_arr = np.asarray(sb_scores, dtype=np.float32)
    sb_hours = max(sb_audio_s / 3600.0, 1e-6)
    sb_nm55 = int(np.sum((sb_arr >= thr - 0.55) & (sb_arr < thr))) if len(sb_arr) else 0
    sb_p90 = float(np.percentile(sb_arr, 90)) if len(sb_arr) else -99.0
    short_burst_metrics = {
        "clips": sb_clips,
        "evals": int(len(sb_arr)),
        "unique_hours": round(sb_hours, 4),
        "false_alarms": sb_fa,
        "faph": round(sb_fa / sb_hours, 4) if sb_clips else 0.0,
        "nm55": sb_nm55,
        "nm55_per_1k": round(1000.0 * sb_nm55 / max(1, len(sb_arr)), 2),
        "p50": round(float(np.percentile(sb_arr, 50)), 3) if len(sb_arr) else None,
        "p90": round(sb_p90, 3) if len(sb_arr) else None,
        "p99": round(float(np.percentile(sb_arr, 99)), 3) if len(sb_arr) else None,
        "max": round(float(np.max(sb_arr)), 3) if len(sb_arr) else None,
        "continuous_p90": round(cont_p90, 3) if len(all_cont_scores) else None,
        "p90_shift_vs_continuous": round(sb_p90 - cont_p90, 3) if (len(sb_arr) and len(all_cont_scores)) else 0.0,
    }

    # 3. Positive recall / FRR: standard (clean + RIR + noisy) AND wake-over-music-through-AEC3.
    t_pos0 = time.perf_counter()
    pos_wavs = sorted((bench_cache / "rust-parity-wavs").glob(f"pos__{probe_id}__*.wav"))
    if not pos_wavs:
        raise FileNotFoundError(f"No positive WAVs matching pos__{probe_id}__*.wav in {bench_cache / 'rust-parity-wavs'}")
    unseen_wavs = sorted((bench_cache / "unseen-voices").glob(f"{probe_id}__*.wav"))
    room_wavs = sorted((bench_cache / "unseen-voices").glob("room_*.wav"))
    unseen_rooms = [r / (float(np.sqrt(np.sum(r * r))) + 1e-12) for r in map(_read_wav_f32_16k, room_wavs)] or rirs
    pos_samples: list[tuple[str, Any]] = []
    for wi, wp in enumerate(pos_wavs + unseen_wavs):
        clean = _read_wav_f32_16k(wp)
        pad = np.zeros(1600, dtype=np.float32)
        base = np.concatenate([pad, clean, pad])
        pos_samples.append((f"{wp.stem}:clean", base))
        for ri in range(3):
            near = rirs if wi < len(pos_wavs) else unseen_rooms
            far = np.convolve(base, near[(wi + ri) % len(near)], mode="full")[: len(base) + 1200].astype(np.float32)
            pos_samples.append((f"{wp.stem}:rir{ri}", far))
            pos_samples.append((f"{wp.stem}:rir{ri}_snr10", _mix_snr(far, kitchen_noise, 10.0)))
            if wi < len(pos_wavs):
                pos_samples.append((f"{wp.stem}:rir{ri}_snr5", _mix_snr(far, kitchen_noise, 5.0)))
            else:
                pos_samples.append((f"{wp.stem}:rir{ri}_soft", _softly(far)))

    pos_hits = 0
    unseen_hits = 0
    pos_scores: list[float] = []
    pos_embs_for_adapt: list[Any] = []
    for pname, clip in pos_samples:
        feats = _display_looks(clip)
        if feats:
            scores = [float(np.dot(f, w_np) + b_f) for f in feats]
            best_i = int(np.argmax(scores))
            best_s = scores[best_i]
            pos_scores.append(best_s)
            if best_s >= thr and pname.startswith("pos__"):
                pos_hits += 1
            elif best_s >= thr:
                unseen_hits += 1
            if pname.startswith("pos__"):
                pos_embs_for_adapt.append(feats[best_i])
        else:
            pos_scores.append(float("-inf"))

    # 3b. Wake-over-music-through-AEC3 positives with runtime media_delta parity (`whisper_wake.rs`).
    music_pos_samples, aec3_backend, aec3_measured, aec3_mean_erle, aec3_prov = _build_wake_over_music_aec3_positives(
        pos_wavs,
        board_profile,
        bench_cache=bench_cache,
        aec3_bin=aec3_bin,
        aec3_cache_dir=aec3_cache_dir,
    )
    music_hits = 0
    music_scores: list[float] = []
    music_missed_cases: list[str] = []
    for pname, clip in music_pos_samples:
        # Estimate pre-speech residual media bleed from the 150 ms prefix matching `effective_threshold_with_bleed`.
        pre_n = min(len(clip), int(0.15 * SAMPLE_RATE))
        pre_rms = float(np.sqrt(np.mean(clip[:pre_n] ** 2))) if pre_n > 0 else 0.0
        bleed_dbfs = 20.0 * math.log10(max(pre_rms, 1e-9))
        eff_music_thr = WB["effective_media_threshold_parity"](
            thr, probe.media_delta, media_playing=True, pre_agc_bleed_dbfs=bleed_dbfs
        )
        feats = _display_looks(clip)
        if feats:
            scores = [float(np.dot(f, w_np) + b_f) for f in feats]
            best_s = max(scores)
            music_scores.append(best_s)
            if best_s >= eff_music_thr:
                music_hits += 1
            else:
                music_missed_cases.append(f"{pname}({best_s:.2f}<{eff_music_thr:.2f})")
        else:
            music_scores.append(float("-inf"))
            music_missed_cases.append(f"{pname}(empty)")

    pos_eval_ms = (time.perf_counter() - t_pos0) * 1000.0
    pos_total = sum(name.startswith("pos__") for name, _ in pos_samples)
    pos_missed = pos_total - pos_hits
    unseen_total = len(pos_samples) - pos_total
    frr = pos_missed / float(max(1, pos_total))
    music_total = len(music_pos_samples)
    music_missed = music_total - music_hits
    music_frr = music_missed / float(max(1, music_total))

    frr_at_faph_curve, black_magic = compute_frr_at_faph_curve(
        neg_event_scores,
        neg_hours_measured,
        pos_scores,
        music_scores,
        nominal_threshold=thr,
        unique_audio_hours=unique_audio_hours,
        requested_neg_hours=neg_hours,
    )

    # 4. 50-step Online MAP Drift Check against quantized neg_bank.qnb1.
    t_adapt0 = time.perf_counter()
    if neg_bank is not None and neg_bank.num_rows > 0:
        bank_rows = []
        for sc, raw_row in zip(neg_bank.scales, neg_bank.rows_i8):
            bank_rows.append(np.frombuffer(raw_row, dtype=np.int8).astype(np.float32) * float(sc))
        bank_mat = np.stack(bank_rows, axis=0)
    else:
        bank_mat = np.stack(hard_neg_embs, axis=0) if hard_neg_embs else np.zeros((0, probe.dims), dtype=np.float32)

    adapt_res = run_50step_map_drift_check_numpy(
        probe,
        bank_mat,
        pos_embs_for_adapt,
        hard_neg_embs,
        steps=adapt_steps,
        stream_neg_windows=stream_neg_windows,
        neg_hours=neg_hours_measured,
    )
    adapt_ms = (time.perf_counter() - t_adapt0) * 1000.0

    repo_model_match = (
        probe_path.read_bytes() == (REPO_ROOT / "packaging" / "wake-pack" / probe_path.name).read_bytes()
        if probe_id == "hey_quack"
        else True
    )
    trained_on_expected = 0
    trained_on_missing = 0
    trained_on_manifest_complete = True
    trained_on_path = REPO_ROOT / "packaging" / "wake-pack" / "hey_quack.trained-on.sha256"
    if probe_id == "hey_quack" and repo_model_match and trained_on_path.is_file() and only is None:
        raw_to = trained_on_path.read_bytes()
        to_hashes = {raw_to[i : i + 32].hex() for i in range(0, len(raw_to), 32) if i + 32 <= len(raw_to)}
        trained_on_expected = len(to_hashes)
        trained_on_missing = len(to_hashes - train_cal_hashes)
        if trained_on_missing > 0:
            trained_on_manifest_complete = False
            manifest_verified = False
            manifest_status = f"stale_manifest_missing_{trained_on_missing}_trained_on_hashes"

    metrics = {
        "probe_id": probe.phrase_id,
        "board": board_profile["board"],
        "board_preset": board_profile["preset"],
        "board_calibration_status": board_profile["calibration_status"],
        "board_profile_sha256": board_profile["profile_sha256"],
        "board_htf_sha256": board_profile.get("htf_sha256"),
        "bench_cache": str(bench_cache),
        "pack_sha256": WB["wake_pack_sha256"](pack_dir),
        "threshold": thr,
        "corpora_loaded": list(neg_stats.get("corpora_loaded") or []),
        "corpus_hours": {k: round(v / 3600.0, 4) for k, v in sorted(corpus_seconds.items())},
        "leakage_audit": {
            "manifest_verified": manifest_verified,
            "manifest_status": manifest_status,
            "manifest_hashes_loaded": len(train_cal_hashes),
            "trained_on_hashes_expected": trained_on_expected,
            "trained_on_hashes_missing": trained_on_missing,
            "trained_on_manifest_complete": trained_on_manifest_complete,
            "manifest_excluded_clips": int(neg_stats.get("manifest_excluded_clips", 0)) + static_manifest_excluded,
            "dedicated_holdout_only": bool(neg_stats.get("dedicated_holdout_only", False)),
            # Checked again after use: a recording replaced during the run is not the pinned one.
            "pinned_corpora": bool(neg_stats.get("pinned_corpora")) and all(WB["sha256_file"](Path(p)) in only for p in neg_stats["files"]),
            "excluded_train_cal_files": list(neg_stats.get("excluded_train_cal_files") or []),
            "content_dedup_dropped": int(neg_stats.get("content_dedup_dropped", 0)) + static_dedup_dropped,
        },
        "neg_clips": neg_clips_streamed,
        "requested_neg_hours": round(float(neg_hours), 4),
        "unique_audio_hours": round(unique_audio_hours, 4),
        "neg_hours": round(neg_hours_measured, 4),
        "padded_hours": round(max(0.0, neg_hours_measured - unique_audio_hours), 4),
        "false_alarms": false_alarms,
        "faph": round(faph, 4),
        "faph_unique": round(faph_unique, 4),
        "faph_95ci_upper": round(poisson_upper_95(false_alarms) / neg_hours_measured, 4),
        "nm55_per_1k": round(1000.0 * cont_nm55 / max(1, len(all_cont_scores)), 2),
        "per_corpus": per_corpus,
        "short_burst": short_burst_metrics,
        "pos_total": pos_total,
        "pos_hits": pos_hits,
        "pos_missed": pos_missed,
        "frr": round(frr, 4),
        "repo_model": repo_model_match,
        "unseen_speakers": {
            "recordings": len(unseen_wavs),
            "rooms": len(room_wavs),
            "sha256": WB["recordings_sha256"](unseen_wavs + room_wavs),  # Made by a synthesizer: another set is another test.
            "pos_total": unseen_total,
            "pos_missed": unseen_total - unseen_hits,
            "missed_softly": sum(s < thr for (n, _), s in zip(pos_samples, pos_scores) if n.endswith("_soft")),
            "frr": round(1.0 - unseen_hits / max(1, unseen_total), 4),
        },
        "wake_over_music_aec3": {
            "aec3_backend": aec3_backend,
            "aec3_measured": aec3_measured,
            "provenance_status": aec3_prov,
            "mean_erle_db": aec3_mean_erle,
            "board": board_profile["board"],
            "pos_total": music_total,
            "pos_hits": music_hits,
            "pos_missed": music_missed,
            "frr": round(music_frr, 4),
            "missed_cases": music_missed_cases[:15],
        },
        "frr_at_faph_curve": frr_at_faph_curve,
        "black_magic_target": black_magic,
        "eval_duty_pct": round(eval_duty_pct, 3),
        "eval_total_cpu_pct": round(eval_total_cpu_pct, 3),
        "ort_allow_spinning": False,
        "vad_active_ratio_pct": round((vad_active_windows / max(1, total_stream_windows)) * 100.0, 2),
        "adapt_steps": adapt_res["steps"],
        "adapt_accepted_steps": adapt_res["accepted_steps"],
        "adapt_rejected_steps": adapt_res["rejected_steps"],
        "adapt_calls": adapt_res["calls"],
        "adapt_calls_refused": adapt_res["calls_refused"],
        "adapt_max_drift_l2": adapt_res["adapt_max_drift_l2"],
        "adapt_max_neg_margin": adapt_res["adapt_max_neg_margin"],
        "adapt_pos_only": adapt_res.get("adapt_pos_only"),
        "neg_eval_ms": round(neg_eval_ms, 2),
        "pos_eval_ms": round(pos_eval_ms, 2),
        "adapt_ms": round(adapt_ms, 2),
        "total_ms": round((time.perf_counter() - t_all) * 1000.0, 2),
    }
    repro = f"uv run --script tools/quack-wake-bench.py --probe {shlex.quote(probe_id)} --board {shlex.quote(board_profile['board'])} --neg-hours {neg_hours:g} --json"
    gates, all_ok = evaluate_wake_bench_metrics(metrics, repro_cmd=repro)
    passed_cnt = sum(1 for g in gates if g["status"] == "pass")
    blocked_cnt = sum(1 for g in gates if g["status"] == "blocked")
    failed_cnt = sum(1 for g in gates if g["status"] == "fail")
    top_status = "fail" if failed_cnt > 0 else ("blocked" if blocked_cnt > 0 else ("pass" if all_ok else "fail"))
    out_sc: dict[str, Any] = {
        "schema_version": 2,
        "suite": "quack-wake-bench",
        "status": top_status,
        "passed": passed_cnt,
        "blocked": blocked_cnt,
        "skipped": 0,
        "failed": failed_cnt,
        "total_ms": metrics["total_ms"],
        "metrics": metrics,
        "gates": gates,
    }
    if blocked_cnt > 0:
        first_blk = next((g["details"] for g in gates if g["status"] == "blocked"), "under-hydrated corpus")
        out_sc["blocked_reason"] = str(first_blk).removeprefix("blocked: ").strip()
    return out_sc


def run_self_test() -> dict[str, Any]:
    """Offline $0 pure-stdlib verification of QWK1/QNB1 binary codecs, 50-step MAP drift, and gate thresholds."""
    t_all = time.perf_counter()
    repro = "python3 tools/quack-wake-bench.py --self-test --json"
    gates: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="quack-wake-bench-selftest-") as td:
        tmp = Path(td)

        # 1. QWK1 & QNB1 binary roundtrip + FNV-1a corruption rejection.
        t0 = time.perf_counter()
        dims = 16
        w_vec = [0.4 if i < 4 else -0.1 for i in range(dims)]
        qw_path = tmp / "hey_quack.qwake"
        write_qwake_pure(
            qw_path,
            phrase_id="hey_quack",
            phrase="Hey Quack",
            language_hint="",
            threshold=1.25,
            media_delta=0.10,
            sens_delta=0.25,
            bias=-0.15,
            weights=w_vec,
        )
        loaded_probe = read_qwake(qw_path)
        corrupt_qw = tmp / "corrupt.qwake"
        raw_qw = bytearray(qw_path.read_bytes())
        raw_qw[-10] ^= 0x55
        corrupt_qw.write_bytes(bytes(raw_qw))
        qw_corrupt_rejected = False
        try:
            read_qwake(corrupt_qw)
        except ValueError:
            qw_corrupt_rejected = True

        qnb_path = tmp / "neg_bank.qnb1"
        rng = random.Random(20261208)
        bank_rows: list[list[float]] = []
        for _ in range(12):
            vec = [rng.uniform(-0.2, 0.05) if i < 4 else rng.uniform(-0.3, 0.3) for i in range(dims)]
            norm = math.sqrt(sum(x * x for x in vec)) + 1e-8
            bank_rows.append([x / norm for x in vec])
        write_qnb1_pure(qnb_path, bank_rows)
        loaded_bank = read_qnb1(qnb_path)
        corrupt_qnb = tmp / "corrupt.qnb1"
        raw_qnb = bytearray(qnb_path.read_bytes())
        raw_qnb[20] ^= 0xFF
        corrupt_qnb.write_bytes(bytes(raw_qnb))
        qnb_corrupt_rejected = False
        try:
            read_qnb1(corrupt_qnb)
        except ValueError:
            qnb_corrupt_rejected = True

        codec_ok = (
            loaded_probe.phrase_id == "hey_quack"
            and loaded_probe.dims == dims
            and abs(loaded_probe.threshold - 1.25) < 1e-5
            and qw_corrupt_rejected
            and loaded_bank.num_rows == 12
            and loaded_bank.dims == dims
            and qnb_corrupt_rejected
        )
        gates.append(
            {
                "id": "selftest-qwake-qnb1-codec",
                "status": "pass" if codec_ok else "fail",
                "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "details": f"qwake_roundtrip=ok, qnb1_rows={loaded_bank.num_rows}, corruption_rejected={qw_corrupt_rejected and qnb_corrupt_rejected}",
                "repro_cmd": repro,
                "artifacts": [],
            }
        )

        # 2. 50-step online MAP drift check (pure stdlib) preserving >= 0.35 margin.
        t0 = time.perf_counter()
        pos_embs: list[list[float]] = []
        for _ in range(8):
            v = [rng.uniform(0.45, 0.65) if i < 4 else rng.uniform(-0.08, 0.08) for i in range(dims)]
            nrm = math.sqrt(sum(x * x for x in v))
            pos_embs.append([x / nrm for x in v])
        fp_embs = bank_rows[:3]

        w_cur = list(w_vec)
        b_cur = -0.15
        min_margin = float("inf")
        max_drift = 0.0
        ring_p: list[list[float]] = []
        ring_f: list[list[float]] = []
        for step in range(50):
            ring_p.append(pos_embs[step % len(pos_embs)])
            if len(ring_p) > 8:
                ring_p.pop(0)
            if step % 3 == 2:
                ring_f.append(fp_embs[(step // 3) % len(fp_embs)])
                if len(ring_f) > 8:
                    ring_f.pop(0)
            nw, nb = solve_map_logreg_pure(dims, w_vec, -0.15, 1.25, ring_p, ring_f, bank_rows, max_iters=15)
            drift = math.sqrt(sum((a - b) ** 2 for a, b in zip(nw, w_vec)))
            bmax = max(nb + sum(nw[d] * r[d] for d in range(dims)) for r in bank_rows)
            min_margin = min(min_margin, 1.25 - bmax)
            max_drift = max(max_drift, drift)
            w_cur, b_cur = nw, nb
        drift_ok = min_margin >= MIN_ADAPT_MAX_NEG_MARGIN and max_drift <= MAX_ADAPT_DRIFT and len(w_cur) == dims and math.isfinite(b_cur)
        gates.append(
            {
                "id": "selftest-50step-map-drift",
                "status": "pass" if drift_ok else "fail",
                "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "details": f"steps=50, min_neg_margin={min_margin:.3f} (>=0.35), max_drift_l2={max_drift:.3f}",
                "repro_cmd": repro,
                "artifacts": [],
            }
        )

        # 3. Threshold enforcement + negative controls for FAPH, FRR, eval_duty_pct, eval_total_cpu_pct, and margin.
        t0 = time.perf_counter()
        clean_m = {
            "faph": 0.25,
            "faph_unique": 0.35,
            "corpora_loaded": ["fleurs_en_test.parquet", "ami_sdm_test_0.parquet"],
            "leakage_audit": {"trained_on_manifest_complete": True},
            "short_burst": {"clips": 200, "false_alarms": 0, "faph": 0.0, "nm55_per_1k": 1.0, "p90_shift_vs_continuous": 0.20},
            "wake_over_music_aec3": {"pos_total": 15, "pos_hits": 14, "pos_missed": 1, "frr": 0.0667, "aec3_measured": True, "aec3_backend": "webrtc-aec3"},
            "frr": 0.02,
            "eval_duty_pct": 8.4,
            "eval_total_cpu_pct": 14.2,
            "adapt_max_neg_margin": 0.42,
            "adapt_steps": 50,
            "adapt_calls": 34,
            "adapt_calls_refused": 0,
            "false_alarms": 0,
            "neg_hours": 1.0,
            "pos_missed": 1,
            "pos_total": 50,
            "unseen_speakers": {"recordings": 60, "rooms": UNSEEN_ROOMS, "pos_total": 600, "pos_missed": 60, "frr": 0.10},
            "repo_model": True,
            "adapt_max_drift_l2": 0.4,
            "adapt_pos_only": {"bias_rise": 0.0, "norm_ratio": 1.0, "neg_p90_rise": 0.01, "faph": 0.25},
        }
        clean_gates, clean_pass = evaluate_wake_bench_metrics(clean_m, repro_cmd=repro)
        has_total_cpu_gate = any(g.get("id") == "whisper-wake-eval-total-cpu" for g in clean_gates)
        neg_muts = [
            {"faph": 0.51},
            {"faph_unique": 0.51},
            {"faph_unique": None},
            {"corpora_loaded": ["fleurs_en_test.parquet"]},
            {"leakage_audit": {"trained_on_manifest_complete": False, "trained_on_hashes_missing": 100}},
            {"wake_over_music_aec3": {"pos_total": 15, "pos_hits": 14, "pos_missed": 1, "frr": 0.0667, "aec3_measured": False, "aec3_backend": "python-board-aec-fallback"}},
            {"short_burst": None},
            {"short_burst": {"clips": 200, "false_alarms": 3, "faph": MAX_SHORT_BURST_FAPH + 0.1, "nm55_per_1k": 11.0, "p90_shift_vs_continuous": 0.20}},
            {"short_burst": {"clips": 200, "false_alarms": 0, "faph": 0.0, "nm55_per_1k": 11.0, "p90_shift_vs_continuous": MAX_SHORT_BURST_P90_SHIFT + 0.1}},
            {"short_burst": {"clips": 0, "false_alarms": 0, "faph": 0.0, "nm55_per_1k": 0.0, "p90_shift_vs_continuous": 0.0}},
            {"frr": 0.06},
            {"eval_duty_pct": 15.1},
            {"eval_total_cpu_pct": 25.1},
            {"eval_total_cpu_pct": float("nan")},
            {"adapt_max_neg_margin": 0.34},
            {"adapt_steps": 10},
            {"adapt_calls": MIN_ADAPT_CALLS - 1},
            {"adapt_calls_refused": 4},
            {"adapt_pos_only": {"bias_rise": 0.02, "norm_ratio": 1.0, "neg_p90_rise": 0.01, "faph": 0.25}},
            {"adapt_pos_only": {"bias_rise": 0.0, "norm_ratio": 1.03, "neg_p90_rise": 0.01, "faph": 0.25}},
            {"adapt_pos_only": {"bias_rise": 0.0, "norm_ratio": 1.0, "neg_p90_rise": 0.03, "faph": 0.25}},
            {"adapt_pos_only": {"bias_rise": 0.0, "norm_ratio": 1.0, "neg_p90_rise": 0.01, "faph": 0.90}},
            {"unseen_speakers": {"recordings": 60, "rooms": UNSEEN_ROOMS, "pos_total": 600, "pos_missed": 186, "frr": MAX_UNSEEN_FRR + 0.01}},
            {"unseen_speakers": {"recordings": MIN_UNSEEN_RECORDINGS - 1, "rooms": UNSEEN_ROOMS, "pos_total": 490, "pos_missed": 0, "frr": 0.0}},
            {"unseen_speakers": {"recordings": 60, "rooms": UNSEEN_ROOMS - 1, "pos_total": 600, "pos_missed": 0, "frr": 0.0}},
            {"unseen_speakers": None},
            {"repo_model": False},
        ]
        neg_rejected = all(
            not evaluate_wake_bench_metrics({**clean_m, **mut}, repro_cmd=repro)[1]
            for mut in neg_muts
        )
        missing_total_cpu = dict(clean_m)
        missing_total_cpu.pop("eval_total_cpu_pct")
        missing_total_cpu_rejected = not evaluate_wake_bench_metrics(missing_total_cpu, repro_cmd=repro)[1]
        gates.append(
            {
                "id": "selftest-threshold-negctrl",
                "status": "pass" if (clean_pass and has_total_cpu_gate and neg_rejected and missing_total_cpu_rejected) else "fail",
                "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "details": (
                    f"clean_pass={clean_pass}, has_total_cpu_gate={has_total_cpu_gate}, "
                    f"all_{len(neg_muts)}_regressions_rejected={neg_rejected}, missing_total_cpu_rejected={missing_total_cpu_rejected}"
                ),
                "repro_cmd": repro,
                "artifacts": [],
            }
        )

        # 4. ORT intra_op.allow_spinning="0" config & multi-thread rusage CPU metering check.
        t0 = time.perf_counter()

        class _FakeSessionOptions:
            def __init__(self) -> None:
                self.intra_op_num_threads = 0
                self.inter_op_num_threads = 0
                self.entries: dict[str, str] = {}

            def add_session_config_entry(self, key: str, value: str) -> None:
                self.entries[key] = value

        class _FakeOrt:
            SessionOptions = _FakeSessionOptions

        fake_so = build_ort_session_options(_FakeOrt, threads=2)
        real_ort_verified = False
        try:
            import onnxruntime as _real_ort  # type: ignore[import-not-found]
        except ImportError:
            _real_ort = None
        if _real_ort is not None:
            real_so = build_ort_session_options(_real_ort, threads=2)
            real_ort_verified = real_so.get_session_config_entry("mlas.disable_kleidiai") == "1" and real_so.get_session_config_entry("session.intra_op.allow_spinning") == "0"
        cpu_before = process_cpu_secs()
        _burn = sum(i * i for i in range(20000))
        cpu_after = process_cpu_secs()
        ort_cfg_ok = (
            fake_so.intra_op_num_threads == 2
            and fake_so.inter_op_num_threads == 1
            and fake_so.entries == {"session.intra_op.allow_spinning": "0", "mlas.disable_kleidiai": "1"}
            and (_real_ort is None or real_ort_verified)
            and math.isfinite(cpu_before)
            and math.isfinite(cpu_after)
            and cpu_after >= cpu_before
            and _burn > 0
        )
        gates.append(
            {
                "id": "selftest-ort-no-spin-and-rusage",
                "status": "pass" if ort_cfg_ok else "fail",
                "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "details": (
                    f"allow_spinning={fake_so.entries.get('session.intra_op.allow_spinning')!r}, "
                    f"real_ort_verified={real_ort_verified}, "
                    f"rusage_delta_s={cpu_after - cpu_before:.6f}"
                ),
                "repro_cmd": repro,
                "artifacts": [],
            }
        )

        # 5. BoardAcousticProfile loader + FRR @ fixed FAPH curve (<= 0.10 FAPH black-magic target).
        t0 = time.perf_counter()
        bp_qemu = load_board_acoustic_profile(board="qemu-virt")
        bp_ts = load_board_acoustic_profile(board="thinksmart-view")
        # 10.0 h stream: 1 high-score cluster (2 events within 2s cooldown = 1 FA), 1 medium, 2 low.
        neg_evs = [
            (100_000, 1.50),
            (110_000, 1.48),  # within 2s cooldown of 100_000 -> same FA
            (500_000, 1.10),
            (900_000, 0.80),
            (1_300_000, 0.70),
        ]
        curve, bm = compute_frr_at_faph_curve(
            neg_evs,
            10.0,
            pos_scores=[2.0, 1.8, 1.4, 1.2],
            music_pos_scores=[1.6, 1.0, 0.9],
            nominal_threshold=1.30,
        )
        pt_010 = curve["0.10"]
        # At <= 0.10 FAPH over 10h, at most 1 FA is allowed -> threshold strictly above 1.10 (allows the 1.50 cluster).
        curve_ok = (
            bp_qemu["board"] == "qemu-virt"
            and bp_qemu["delay_ms"] == 60
            and bp_ts["board"] == "thinksmart-view"
            and bp_ts["delay_ms"] == 70
            and bp_ts["calibration_status"] == "measured"
            and bool(bp_ts["htf_path"])
            and pt_010["false_alarms"] == 1
            and abs(pt_010["achieved_faph"] - 0.10) < 1e-4
            and pt_010["threshold"] > 1.10
            and pt_010["threshold"] < 1.1001
            and pt_010["frr_standard"] == 0.0
            and abs(pt_010["frr_wake_over_music_aec3"] - (2.0 / 3.0)) < 1e-3
            and bm["exposure_10h_met"] is True
            and bm["faph_95ci_upper_meets_0_10"] is False
            and bm["nominal_threshold_meets_0_10_faph"] is True
            and curve["0.05"]["false_alarms"] == 0
        )
        gates.append(
            {
                "id": "selftest-board-profile-and-frr-at-faph-curve",
                "status": "pass" if curve_ok else "fail",
                "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "details": (
                    f"boards=({bp_qemu['board']},{bp_ts['board']}), "
                    f"faph_0.10_thr={pt_010['threshold']}, frr_std={pt_010['frr_standard']}, "
                    f"frr_music={pt_010['frr_wake_over_music_aec3']}, exposure_10h={bm['exposure_10h_met']}"
                ),
                "repro_cmd": repro,
                "artifacts": [],
            }
        )
        gates.append(
            WB["run_r1_selftest_controls"](
                REPO_ROOT,
                poisson_upper_95_fn=poisson_upper_95,
                count_triggers_fn=count_cooldown_triggers,
                evaluate_metrics_fn=evaluate_wake_bench_metrics,
                repro_cmd=repro,
            )
        )

    total_ms = round((time.perf_counter() - t_all) * 1000.0, 2)
    passed = sum(1 for g in gates if g["status"] == "pass")
    failed = sum(1 for g in gates if g["status"] == "fail")
    return {
        "schema_version": 1,
        "suite": "quack-wake-bench",
        "mode": "self-test",
        "status": "pass" if failed == 0 else "fail",
        "passed": passed,
        "skipped": 0,
        "failed": failed,
        "total_ms": total_ms,
        "gates": gates,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--self-test", action="store_true", help="Run offline $0 stdlib self-test + negative controls")
    ap.add_argument("--pack-dir", type=Path, default=None, help="WhisperWake pack dir containing tiny-encoder.int8.onnx + presets/")
    ap.add_argument("--bench-cache", type=Path, default=DEFAULT_BENCH_CACHE, help="Cache dir with data/*.parquet, rirs/*.wav, rust-parity-wavs/ (override via QUACK_EVAL_CACHE)")
    ap.add_argument("--probe", default="hey_quack", help="Preset probe ID to benchmark (default: hey_quack)")
    ap.add_argument("--quick", action="store_true", help="Fast CI mode (--neg-hours 0.40)")
    ap.add_argument("--neg-hours", type=float, default=0.40, help="Target negative hours streamed across cached corpora (default: 0.40; use 10.0 for full FAPH confidence)")
    ap.add_argument("--board", default=DEFAULT_BOARD, help="Board acoustic profile under os/boards/<board>/acoustic-profile.json (default: thinksmart-view)")
    ap.add_argument("--board-profile", type=Path, default=None, help="Explicit path to acoustic-profile.json")
    ap.add_argument("--board-preset", default=None, help="Optional named preset inside acoustic-profile.json")
    ap.add_argument("--aec3-bin", type=Path, default=None, help="Optional audio-bench binary built with webrtc/webrtc-system for real WebRTC AEC3 wake-over-music positives")
    ap.add_argument("--aec3-cache-dir", type=Path, default=None, help="Optional cache directory for pre-rendered WebRTC AEC3 wake-over-music positives")
    ap.add_argument("--adapt-steps", type=int, default=50, help="Sequential online MAP adaptation steps (default: 50)")
    ap.add_argument("--threads", type=int, default=4, help="ONNX Runtime intra-op threads (default: 4)")
    ap.add_argument("--auto-compile", action="store_true", help="Compile WhisperWake pack if presets are missing")
    ap.add_argument("--allow-legacy-pack", action="store_true", help="Permit pre-manifest WhisperWake packs lacking train_cal_pcm_hashes.json (reports manifest_verified=false)")
    ap.add_argument("--household-pack", default="", metavar="SHA256", help="Accept this pre-manifest pack, scored only on --unseen-corpus files")
    ap.add_argument("--unseen-corpus", action="append", default=[], metavar="SHA256", help="A recording file the household pack cannot have trained on (repeatable)")
    ap.add_argument("--out", type=Path, default=None, help="Optional output JSON scorecard path")
    ap.add_argument("--json", action="store_true", help="Print ONLY valid JSON scorecard to stdout")
    args = ap.parse_args(argv)

    if args.self_test:
        sc = run_self_test()
    else:
        snapshot = tempfile.TemporaryDirectory(prefix="quack-wake-pack-")
        try:
            eff_neg_hours = QUICK_NEG_HOURS if args.quick else args.neg_hours
            # Score a private copy, so the reported digest always names the files that were scored.
            pack_dir = Path(shutil.copytree(_locate_pack_dir(args.pack_dir, args.bench_cache, args.auto_compile), Path(snapshot.name) / "pack", symlinks=True))
            household = bool(args.household_pack) and WB["wake_pack_sha256"](pack_dir) == args.household_pack
            sc = run_real_audio_benchmark(
                pack_dir=pack_dir,
                bench_cache=args.bench_cache,
                probe_id=args.probe,
                neg_hours=eff_neg_hours,
                adapt_steps=args.adapt_steps,
                threads=args.threads,
                board=args.board,
                board_profile_path=args.board_profile,
                board_preset=args.board_preset,
                aec3_bin=args.aec3_bin,
                aec3_cache_dir=args.aec3_cache_dir,
                allow_legacy_pack=args.allow_legacy_pack or household,
                require_manifest=args.auto_compile and not household,
                unseen_corpora=frozenset(args.unseen_corpus) if household else None,
            )
        except Exception as exc:
            repro = f"uv run --script tools/quack-wake-bench.py --probe {shlex.quote(args.probe)} --json"
            sc = {
                "schema_version": 1,
                "suite": "quack-wake-bench",
                "status": "fail",
                "passed": 0,
                "blocked": 0,
                "skipped": 0,
                "failed": 1,
                "total_ms": 0.0,
                "metrics": {},
                "gates": [
                    {
                        "id": "whisper-wake-bench",
                        "status": "fail",
                        "duration_ms": 0.0,
                        "details": f"benchmark unavailable/failed: {exc}",
                        "repro_cmd": repro,
                        "artifacts": [],
                    }
                ],
            }
        finally:
            snapshot.cleanup()

    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(sc, indent=2) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(sc, indent=2))
    else:
        print(
            f"WhisperWake Bench ({sc.get('status', 'unknown').upper()}): "
            f"{sc['passed']} passed, {sc.get('blocked', 0)} blocked, {sc['failed']} failed"
        )
        for g in sc.get("gates", []):
            print(f"  [{g['status'].upper()}] {g['id']}: {g['details']}")
    return 0 if sc.get("status") == "pass" else 1


if __name__ == "__main__":
    raise SystemExit(main())
