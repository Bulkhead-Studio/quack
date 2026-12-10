#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "numpy>=1.26",
#   "onnxruntime>=1.18",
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
  - adapt_max_neg_margin >= 0.35 (minimum threshold margin above neg_bank.qnb1 across 50 online MAP steps)
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import glob
import io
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
DEFAULT_BENCH_CACHE = Path.home() / ".cache" / "quack-wake-bench"
DEFAULT_WAKE_PACK = Path.home() / ".cache" / "quack-wake-pack"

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
COOLDOWN_SECS = 2.0
STREAM_WIN_SAMPLES = 19200  # 1.20 s ring window (matches WHISPER_WAKE_WINDOW_SAMPLES)
STREAM_HOP_SAMPLES = 6400   # 0.40 s streaming eval stride
VAD_RMS_THRESHOLD = 0.008

# Hard audio gate thresholds (synchronized with eval/baseline.json)
MAX_FAPH = 0.5
MAX_FRR = 0.05
MAX_EVAL_DUTY_PCT = 15.0
MAX_EVAL_TOTAL_CPU_PCT = 25.0
MIN_ADAPT_MAX_NEG_MARGIN = 0.35
MAX_ADAPT_DRIFT = 4.0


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
    return so

REQUIRED_DATA_PARQUETS = (
    "fleurs_en_val.parquet",
    "fleurs_he_val.parquet",
    "fleurs_ru_val.parquet",
    "librispeech_test_other.parquet",
)
OPTIONAL_CORPUS_PREFIXES = ("dipco", "musan", "audioset")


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
) -> dict[str, Any]:
    """Run 50 sequential online MAP adaptation steps with numpy vectorized BB gradient descent."""
    import numpy as np

    w_prior = np.asarray(probe.weights, dtype=np.float64)
    b_prior = float(probe.bias)
    thr = float(probe.threshold)
    bank = np.asarray(bank_matrix, dtype=np.float64)
    bank_cap = thr - MIN_ADAPT_MAX_NEG_MARGIN
    pos_pool = [np.asarray(e, dtype=np.float64) for e in pos_embs]
    neg_pool = [np.asarray(e, dtype=np.float64) for e in hard_neg_embs]

    def _solve_np(pos_list: list[Any], fp_list: list[Any]) -> tuple[Any, float]:
        xp = np.stack(pos_list, axis=0) if pos_list else np.zeros((0, probe.dims), dtype=np.float64)
        xh = np.stack(fp_list, axis=0) if fp_list else np.zeros((0, probe.dims), dtype=np.float64)
        w = w_prior.copy()
        b = b_prior
        lam = 12.0

        def _obj_grad(wc: Any, bc: float) -> tuple[float, Any, float]:
            diff_w = wc - w_prior
            diff_b = bc - b_prior
            obj = 0.5 * lam * (float(np.dot(diff_w, diff_w)) + diff_b * diff_b)
            gw = lam * diff_w
            gb = lam * diff_b
            if len(xp):
                u = 1.5 - ((xp @ wc + bc) - thr)
                uc = np.clip(u, -30.0, 30.0)
                loss = np.where(u > 0.0, u + np.log1p(np.exp(-np.clip(u, 0.0, 30.0))), np.log1p(np.exp(uc)))
                sig = 1.0 / (1.0 + np.exp(-uc))
                obj += 4.0 * float(np.sum(loss))
                err = -4.0 * sig
                gb += float(np.sum(err))
                gw += err @ xp
            if len(xh):
                u = ((xh @ wc + bc) - thr) + 1.0
                uc = np.clip(u, -30.0, 30.0)
                loss = np.where(u > 0.0, u + np.log1p(np.exp(-np.clip(u, 0.0, 30.0))), np.log1p(np.exp(uc)))
                sig = 1.0 / (1.0 + np.exp(-uc))
                obj += 8.0 * float(np.sum(loss))
                err = 8.0 * sig
                gb += float(np.sum(err))
                gw += err @ xh
            if len(bank):
                excess = (bank @ wc + bc) - bank_cap
                mask = excess > 0.0
                if np.any(mask):
                    ex = excess[mask]
                    obj += 0.5 * 40.0 * float(np.dot(ex, ex))
                    err = 40.0 * ex
                    gb += float(np.sum(err))
                    gw += err @ bank[mask]
            return obj, gw, gb

        cur_obj, gw, gb = _obj_grad(w, b)
        prev_w, prev_g, prev_b, prev_gb = w.copy(), gw.copy(), b, gb
        step = 1.0 / (lam + 10.0)
        for it in range(35):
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
                cw = w - alpha * gw
                cb = b - alpha * gb
                cobj, cgw, cgb = _obj_grad(cw, cb)
                if cobj <= cur_obj - 1e-4 * alpha * gnorm2:
                    prev_w, prev_g, prev_b, prev_gb = w, gw, b, gb
                    w, gw, b, gb, cur_obj = cw, cgw, cb, cgb, cobj
                    accepted = True
                    break
                alpha *= 0.4
            if not accepted:
                break
        return w, b

    ring_pos: list[Any] = []
    ring_fp: list[Any] = []
    min_neg_margin = float("inf")
    max_drift = 0.0
    accepted_steps = 0
    rejected_steps = 0

    for step_idx in range(steps):
        if pos_pool:
            ring_pos.append(pos_pool[step_idx % len(pos_pool)])
            if len(ring_pos) > 16:
                ring_pos.pop(0)
        if neg_pool and (step_idx % 3 == 2):
            ring_fp.append(neg_pool[(step_idx // 3) % len(neg_pool)])
            if len(ring_fp) > 16:
                ring_fp.pop(0)

        new_w, new_b = _solve_np(ring_pos, ring_fp)
        drift = float(np.linalg.norm(new_w - w_prior))
        bank_max = float(np.max(bank @ new_w + new_b)) if len(bank) else float("-inf")
        margin = thr - bank_max
        if math.isfinite(drift) and drift <= MAX_ADAPT_DRIFT and bank_max < thr - 0.05:
            accepted_steps += 1
            max_drift = max(max_drift, drift)
            min_neg_margin = min(min_neg_margin, margin)
        else:
            rejected_steps += 1
            # Safety gate kept base_probe intact; verify base margin
            base_max = float(np.max(bank @ w_prior + b_prior)) if len(bank) else float("-inf")
            min_neg_margin = min(min_neg_margin, thr - base_max)

    return {
        "steps": steps,
        "accepted_steps": accepted_steps,
        "rejected_steps": rejected_steps,
        "adapt_max_drift_l2": round(max_drift, 4),
        "adapt_max_neg_margin": round(min_neg_margin, 4) if math.isfinite(min_neg_margin) else 0.0,
    }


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

    faph_ok = math.isfinite(faph) and faph <= MAX_FAPH
    frr_ok = math.isfinite(frr) and frr <= MAX_FRR
    duty_ok = math.isfinite(duty) and duty <= MAX_EVAL_DUTY_PCT
    total_cpu_ok = math.isfinite(total_cpu) and total_cpu <= MAX_EVAL_TOTAL_CPU_PCT
    margin_ok = math.isfinite(margin) and margin >= MIN_ADAPT_MAX_NEG_MARGIN and adapt_steps >= 50

    gates = [
        {
            "id": "whisper-wake-faph",
            "status": "pass" if faph_ok else "fail",
            "duration_ms": float(metrics.get("neg_eval_ms", 0.0)),
            "details": f"faph={faph:.3f}/hr (threshold <= {MAX_FAPH:.2f}, false_alarms={metrics.get('false_alarms')}, neg_hours={metrics.get('neg_hours')})",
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
            "details": f"adapt_max_neg_margin={margin:.3f} (threshold >= {MIN_ADAPT_MAX_NEG_MARGIN:.2f}, steps={adapt_steps}, max_drift_l2={metrics.get('adapt_max_drift_l2')})",
            "repro_cmd": repro_cmd,
            "artifacts": [],
        },
    ]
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


def run_real_audio_benchmark(
    *,
    pack_dir: Path,
    bench_cache: Path,
    probe_id: str = "hey_quack",
    neg_hours: float = 0.40,
    adapt_steps: int = 50,
    threads: int = 4,
) -> dict[str, Any]:
    """Run real WhisperWake streaming benchmark over cached multilingual corpora + RIRs + confusers."""
    import numpy as np
    import onnxruntime as ort
    import pyarrow.parquet as pq
    import soundfile as sf

    t_all = time.perf_counter()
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
        rms = float(np.sqrt(np.mean(x * x))) if len(x) else 0.0
        if rms >= 1e-4:
            gain = min(16.0, max(0.5, 0.10 / rms))
            xn = np.clip(x * gain, -1.0, 1.0).astype(np.float32)
        else:
            xn = x.astype(np.float32)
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

    rng = np.random.default_rng(20261208)
    data_dir = bench_cache / "data"
    rirs = []
    for rp in sorted(glob.glob(str(bench_cache / "rirs" / "*.wav")))[:12]:
        r = _read_wav_f32_16k(Path(rp))
        rirs.append(r / (float(np.sqrt(np.sum(r * r))) + 1e-12))
    if not rirs:
        t_ir = np.arange(4800, dtype=np.float32) / SAMPLE_RATE
        r = rng.standard_normal(4800).astype(np.float32) * np.exp(-t_ir * 14.0)
        r[0] = 1.0
        rirs = [r / (float(np.sqrt(np.sum(r * r))) + 1e-12)]

    # 1. Load held-out negative clips from FLEURS EN/HE/RU + LibriSpeech + optional DiPCo/MUSAN/AudioSet.
    neg_clips: list[tuple[str, Any]] = []
    corpora_loaded: list[str] = []
    per_ds_sec = max(30.0, (neg_hours * 3600.0) / 4.0)

    parquet_files = [data_dir / fn for fn in REQUIRED_DATA_PARQUETS if (data_dir / fn).is_file()]
    for opt_p in sorted(data_dir.glob("*.parquet")):
        if any(opt_p.name.lower().startswith(pref) for pref in OPTIONAL_CORPUS_PREFIXES):
            if opt_p not in parquet_files:
                parquet_files.append(opt_p)

    for pq_path in parquet_files:
        corpora_loaded.append(pq_path.name)
        table = pq.read_table(pq_path, columns=["audio"])
        rows = table.column("audio").to_pylist()
        # Start from the tail half (held-out vs compile_whisper_wake_pack's head slice).
        start_idx = len(rows) // 2
        ds_sec = 0.0
        for row in rows[start_idx:]:
            raw_b = row["bytes"] if isinstance(row, dict) else row
            audio, sr = sf.read(io.BytesIO(raw_b), dtype="float32")
            if audio.ndim > 1:
                audio = audio[:, 0]
            if sr != SAMPLE_RATE and len(audio) > 1:
                idx = np.linspace(0, len(audio) - 1, max(1, int(round(len(audio) * SAMPLE_RATE / sr))))
                audio = np.interp(idx, np.arange(len(audio)), audio).astype(np.float32)
            if len(audio) < 8000:
                continue
            if len(audio) > 80000:
                audio = audio[:80000]
            neg_clips.append((pq_path.stem, audio.astype(np.float32)))
            ds_sec += len(audio) / SAMPLE_RATE
            if ds_sec >= per_ds_sec:
                break

    # Optional raw WAV/FLAC files under dipco/musan/audioset subdirectories.
    for pref in OPTIONAL_CORPUS_PREFIXES:
        sub = data_dir / pref
        if sub.is_dir():
            opt_loaded = 0
            for ap in sorted(sub.rglob("*")):
                if ap.suffix.lower() not in (".wav", ".flac"):
                    continue
                audio, sr = sf.read(str(ap), dtype="float32")
                if audio.ndim > 1:
                    audio = audio[:, 0]
                if sr != SAMPLE_RATE and len(audio) > 1:
                    idx = np.linspace(0, len(audio) - 1, max(1, int(round(len(audio) * SAMPLE_RATE / sr))))
                    audio = np.interp(idx, np.arange(len(audio)), audio).astype(np.float32)
                neg_clips.append((pref, audio[:80000].astype(np.float32)))
                opt_loaded += 1
                if opt_loaded >= 24:
                    break
            if opt_loaded:
                corpora_loaded.append(f"{pref}({opt_loaded})")

    # Add phonetic confusers (rust-parity-wavs neg__* + repo negatives).
    for conf_dir in (bench_cache / "rust-parity-wavs", REPO_ROOT / "crates" / "wakeword" / "fixtures" / "negatives"):
        if not conf_dir.is_dir():
            continue
        for wp in sorted(conf_dir.glob("*.wav")):
            if conf_dir.name == "rust-parity-wavs" and not wp.name.startswith("neg__"):
                continue
            neg_clips.append((f"confuser:{wp.stem}", _read_wav_f32_16k(wp)))

    # Add synthetic kitchen/TV noise + RIR-reverberated noisy variants.
    kitchen_noise = _make_kitchen_tv_noise(SAMPLE_RATE * 12, rng)
    neg_clips.append(("synthetic_kitchen_tv", kitchen_noise * 0.08))
    base_len = len(neg_clips)
    for i in range(min(24, base_len)):
        src_name, clip = neg_clips[i]
        rev = np.convolve(clip, rirs[i % len(rirs)], mode="full")[: len(clip)].astype(np.float32)
        noisy = _mix_snr(rev, kitchen_noise, [10.0, 5.0, 0.0][i % 3])
        neg_clips.append((f"{src_name}_rir_noisy", noisy))

    # 2. Stream negative audio with realistic ambient quiet intervals + VAD gating to measure
    # FAPH, single-thread eval_duty_pct, and multi-thread total process CPU (eval_total_cpu_pct).
    t_neg0 = time.perf_counter()
    cpu_neg0 = process_cpu_secs()
    false_alarms = 0
    total_neg_samples = 0
    ort_eval_secs = 0.0
    vad_active_windows = 0
    total_stream_windows = 0
    hard_neg_embs: list[Any] = []
    last_trigger_sample = -int(COOLDOWN_SECS * SAMPLE_RATE) * 10
    ambient_quiet = rng.standard_normal(SAMPLE_RATE * 4).astype(np.float32) * 0.0015

    for idx_c, (_label, clip) in enumerate(neg_clips):
        # Realistic household duty cycle: speech clip interleaved with quiet ambient gap.
        seg = np.concatenate([ambient_quiet, clip, ambient_quiet[: SAMPLE_RATE * 2]])
        n_seg = len(seg)
        pos = 0
        while pos + STREAM_WIN_SAMPLES <= n_seg:
            win = seg[pos : pos + STREAM_WIN_SAMPLES]
            total_stream_windows += 1
            win_rms = float(np.sqrt(np.mean(win * win)))
            if win_rms >= VAD_RMS_THRESHOLD:
                vad_active_windows += 1
                feats, es = _extract_windows(win)
                ort_eval_secs += es
                if feats:
                    scores = [float(np.dot(f, w_np) + b_f) for f in feats]
                    best_idx = int(np.argmax(scores))
                    best_sc = scores[best_idx]
                    abs_sample = total_neg_samples + pos
                    if best_sc >= thr and (abs_sample - last_trigger_sample) >= int(COOLDOWN_SECS * SAMPLE_RATE):
                        false_alarms += 1
                        last_trigger_sample = abs_sample
                    if best_sc >= thr - 1.2 and len(hard_neg_embs) < 32:
                        hard_neg_embs.append(feats[best_idx])
            pos += STREAM_HOP_SAMPLES
        total_neg_samples += n_seg

    neg_eval_ms = (time.perf_counter() - t_neg0) * 1000.0
    neg_cpu_secs = max(0.0, process_cpu_secs() - cpu_neg0)
    total_neg_secs = total_neg_samples / float(SAMPLE_RATE)
    neg_hours_measured = max(total_neg_secs / 3600.0, 1e-6)
    faph = false_alarms / neg_hours_measured
    eval_duty_pct = (ort_eval_secs / max(total_neg_secs, 1e-6)) * 100.0
    eval_total_cpu_pct = (neg_cpu_secs / max(total_neg_secs, 1e-6)) * 100.0

    # 3. Positive recall / FRR over real positive recordings + reverberant & noisy kitchen augmentations.
    t_pos0 = time.perf_counter()
    pos_wavs = sorted((bench_cache / "rust-parity-wavs").glob(f"pos__{probe_id}__*.wav"))
    if not pos_wavs:
        raise FileNotFoundError(f"No positive WAVs matching pos__{probe_id}__*.wav in {bench_cache / 'rust-parity-wavs'}")
    pos_samples: list[tuple[str, Any]] = []
    for wi, wp in enumerate(pos_wavs):
        clean = _read_wav_f32_16k(wp)
        pad = np.zeros(1600, dtype=np.float32)
        base = np.concatenate([pad, clean, pad])
        pos_samples.append((f"{wp.stem}:clean", base))
        for ri in range(3):
            far = np.convolve(base, rirs[(wi + ri) % len(rirs)], mode="full")[: len(base) + 1200].astype(np.float32)
            pos_samples.append((f"{wp.stem}:rir{ri}", far))
            pos_samples.append((f"{wp.stem}:rir{ri}_snr10", _mix_snr(far, kitchen_noise, 10.0)))
            pos_samples.append((f"{wp.stem}:rir{ri}_snr5", _mix_snr(far, kitchen_noise, 5.0)))

    pos_hits = 0
    pos_embs_for_adapt: list[Any] = []
    for _pname, clip in pos_samples:
        feats, _ = _extract_windows(clip)
        if feats:
            scores = [float(np.dot(f, w_np) + b_f) for f in feats]
            best_i = int(np.argmax(scores))
            if scores[best_i] >= thr:
                pos_hits += 1
            pos_embs_for_adapt.append(feats[best_i])
    pos_eval_ms = (time.perf_counter() - t_pos0) * 1000.0
    pos_total = len(pos_samples)
    pos_missed = pos_total - pos_hits
    frr = pos_missed / float(max(1, pos_total))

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
    )
    adapt_ms = (time.perf_counter() - t_adapt0) * 1000.0

    metrics = {
        "probe_id": probe.phrase_id,
        "threshold": round(thr, 4),
        "corpora_loaded": corpora_loaded,
        "neg_clips": len(neg_clips),
        "neg_hours": round(neg_hours_measured, 4),
        "false_alarms": false_alarms,
        "faph": round(faph, 4),
        "pos_total": pos_total,
        "pos_hits": pos_hits,
        "pos_missed": pos_missed,
        "frr": round(frr, 4),
        "eval_duty_pct": round(eval_duty_pct, 3),
        "eval_total_cpu_pct": round(eval_total_cpu_pct, 3),
        "ort_allow_spinning": False,
        "vad_active_ratio_pct": round((vad_active_windows / max(1, total_stream_windows)) * 100.0, 2),
        "adapt_steps": adapt_res["steps"],
        "adapt_accepted_steps": adapt_res["accepted_steps"],
        "adapt_rejected_steps": adapt_res["rejected_steps"],
        "adapt_max_drift_l2": adapt_res["adapt_max_drift_l2"],
        "adapt_max_neg_margin": adapt_res["adapt_max_neg_margin"],
        "neg_eval_ms": round(neg_eval_ms, 2),
        "pos_eval_ms": round(pos_eval_ms, 2),
        "adapt_ms": round(adapt_ms, 2),
        "total_ms": round((time.perf_counter() - t_all) * 1000.0, 2),
    }
    repro = f"uv run --script tools/quack-wake-bench.py --probe {shlex.quote(probe_id)} --json"
    gates, all_ok = evaluate_wake_bench_metrics(metrics, repro_cmd=repro)
    return {
        "schema_version": 1,
        "suite": "quack-wake-bench",
        "status": "pass" if all_ok else "fail",
        "passed": sum(1 for g in gates if g["status"] == "pass"),
        "skipped": 0,
        "failed": sum(1 for g in gates if g["status"] == "fail"),
        "total_ms": metrics["total_ms"],
        "metrics": metrics,
        "gates": gates,
    }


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
            "frr": 0.02,
            "eval_duty_pct": 8.4,
            "eval_total_cpu_pct": 14.2,
            "adapt_max_neg_margin": 0.42,
            "adapt_steps": 50,
            "false_alarms": 0,
            "neg_hours": 1.0,
            "pos_missed": 1,
            "pos_total": 50,
            "adapt_max_drift_l2": 0.4,
        }
        clean_gates, clean_pass = evaluate_wake_bench_metrics(clean_m, repro_cmd=repro)
        has_total_cpu_gate = any(g.get("id") == "whisper-wake-eval-total-cpu" for g in clean_gates)
        neg_muts = [
            {"faph": 0.51},
            {"frr": 0.06},
            {"eval_duty_pct": 15.1},
            {"eval_total_cpu_pct": 25.1},
            {"eval_total_cpu_pct": float("nan")},
            {"adapt_max_neg_margin": 0.34},
            {"adapt_steps": 10},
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
                    f"all_7_regressions_rejected={neg_rejected}, missing_total_cpu_rejected={missing_total_cpu_rejected}"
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
            real_ort_verified = real_so.get_session_config_entry("session.intra_op.allow_spinning") == "0"
        cpu_before = process_cpu_secs()
        _burn = sum(i * i for i in range(20000))
        cpu_after = process_cpu_secs()
        ort_cfg_ok = (
            fake_so.intra_op_num_threads == 2
            and fake_so.inter_op_num_threads == 1
            and fake_so.entries.get("session.intra_op.allow_spinning") == "0"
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
    ap.add_argument("--bench-cache", type=Path, default=DEFAULT_BENCH_CACHE, help="Cache dir with data/*.parquet, rirs/*.wav, rust-parity-wavs/")
    ap.add_argument("--probe", default="hey_quack", help="Preset probe ID to benchmark (default: hey_quack)")
    ap.add_argument("--neg-hours", type=float, default=0.40, help="Target speech hours sampled across negative corpora (default: 0.40)")
    ap.add_argument("--adapt-steps", type=int, default=50, help="Sequential online MAP adaptation steps (default: 50)")
    ap.add_argument("--threads", type=int, default=4, help="ONNX Runtime intra-op threads (default: 4)")
    ap.add_argument("--auto-compile", action="store_true", help="Compile WhisperWake pack if presets are missing")
    ap.add_argument("--out", type=Path, default=None, help="Optional output JSON scorecard path")
    ap.add_argument("--json", action="store_true", help="Print ONLY valid JSON scorecard to stdout")
    args = ap.parse_args(argv)

    if args.self_test:
        sc = run_self_test()
    else:
        try:
            pack_dir = _locate_pack_dir(args.pack_dir, args.bench_cache, args.auto_compile)
            sc = run_real_audio_benchmark(
                pack_dir=pack_dir,
                bench_cache=args.bench_cache,
                probe_id=args.probe,
                neg_hours=args.neg_hours,
                adapt_steps=args.adapt_steps,
                threads=args.threads,
            )
        except Exception as exc:
            repro = f"uv run --script tools/quack-wake-bench.py --probe {shlex.quote(args.probe)} --json"
            sc = {
                "schema_version": 1,
                "suite": "quack-wake-bench",
                "status": "fail",
                "passed": 0,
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

    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(sc, indent=2) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(sc, indent=2))
    else:
        print(f"WhisperWake Bench ({sc.get('status', 'unknown').upper()}): {sc['passed']} passed, {sc['failed']} failed")
        for g in sc.get("gates", []):
            print(f"  [{g['status'].upper()}] {g['id']}: {g['details']}")
    return 0 if sc.get("failed", 1) == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
