#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Compile `QWK1` WhisperWake phrase probes (~15.4 KB) and `QNB1` quantized negative banks (~2 MB).

Bit-accurate counterpart to `crates/wakeword/src/whisper_wake.rs` and `crates/wakeword/src/fbank.rs`:
  - Window RMS normalization with `-44 dBFS` speech floor (`0.0063`) and `<= 6.0x` (`+15.56 dB`) cap
    so quiet ambient room hum is never boosted to speech amplitude
  - Exact 80-bin Whisper Slaney log-mel spectrogram (16 kHz, n_fft=400, hop=160, reflect pad 200)
  - 12 MB MIT `tiny-encoder.int8.onnx` top-2 layer cross-V concatenation (`[cv[3], cv[2]]`, 768 dims)
  - 5-bin temporal pyramid over 1.00 s sliding windows (200 ms hop) -> 3,840-dim L2-normalized vectors
  - L2-regularized logistic regression trained on multi-voice TTS + vocal-tract pitch/speed warp +
    standalone & continuous-speech continuations + phonetic hard negatives against a noise-matched
    clean + reverberant/kitchen + TV-babble + quiet-hum background corpus
  - Held-out multi-hour negative calibration stratified with room RIRs, kitchen/TV noise, and
    phonetic confusers, enforcing refractory-accurate `FAPH <= 0.5/h` (configurable) and reporting
    explicit `FAPH` + out-of-sample `FRR` metrics in stdout and JSON.

"Hey Quack" itself is not compiled here: `train_hey_quack.py` made it, on far more voices, and it is copied in.
Zero user recordings required. Strictly 0 dB silent (file/memory synthesis only).
"""
from __future__ import annotations

import argparse
from array import array
import glob
import hashlib
import io
import json
import math
import os
import struct
import subprocess
import tempfile
import wave
from pathlib import Path
from typing import Any

try:
    import numpy as np  # type: ignore[import-not-found]
except ImportError:
    np = None  # type: ignore[assignment]

QWAKE_MAGIC = b"QWK1"
QWAKE_VERSION = 1
QNB_MAGIC = b"QNB1"
QNB_VERSION = 1
TRAIN_CAL_MANIFEST_NAME = "train_cal_pcm_hashes.json"
TRAIN_CAL_PARQUETS = frozenset(
    {
        "fleurs_en_val.parquet",
        "fleurs_he_val.parquet",
        "fleurs_ru_val.parquet",
        "librispeech_test_other.parquet",
    }
)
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
SAMPLE_RATE = 16000
WIN_MEL_FRAMES = 100
HOP_MEL_FRAMES = 20
N_BINS = 5
HIDDEN_DIMS = 768
EMBED_DIMS = N_BINS * HIDDEN_DIMS

# DSP & safety-gate constants matching Rust `crates/wakeword/src/fbank.rs` and `whisper_wake.rs`.
WINDOW_RMS_TARGET = 0.10
WINDOW_RMS_MIN_SPEECH_FLOOR = 0.0063  # ~ -44.0 dBFS
WINDOW_RMS_DEFAULT_MAX_GAIN = 6.0  # +15.56 dB
ADAPT_NEG_BANK_MIN_MARGIN = 0.55
# 1.8 s refractory matching `WHISPER_REFRACTORY_SAMPLES = 28_800` at 200 ms window hop.
REFRACTORY_HOPS = 9
# Exact max samples encoded per `whisper_mel` call (600 mel frames * 160 hop = 6.0 s).
MAX_CLIP_SAMPLES = 96000
MIN_CLIP_SAMPLES = 12000


def fnv1a_64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x00000100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def write_qwake(
    path: Path,
    *,
    phrase_id: str,
    phrase: str,
    language_hint: str,
    threshold: float,
    media_delta: float,
    sens_delta: float,
    bias: float,
    weights: np.ndarray,
) -> None:
    w = np.asarray(weights, dtype=np.float32)
    assert w.ndim == 1 and w.shape[0] == EMBED_DIMS, f"expected ({EMBED_DIMS},), got {w.shape}"
    id_b = phrase_id.encode("utf-8")
    ph_b = phrase.encode("utf-8")
    lg_b = language_hint.encode("utf-8")
    header = struct.pack(
        "<4sIIIIffffHHHH",
        QWAKE_MAGIC,
        QWAKE_VERSION,
        EMBED_DIMS,
        N_BINS,
        WIN_MEL_FRAMES,
        float(threshold),
        float(media_delta),
        float(sens_delta),
        float(bias),
        len(id_b),
        len(ph_b),
        len(lg_b),
        0,
    )
    body = header + id_b + ph_b + lg_b + w.astype("<f4").tobytes()
    csum = struct.pack("<Q", fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_bytes(body + csum)
    tmp.replace(path)


def write_qnb1(path: Path, embeddings: np.ndarray) -> None:
    arr = np.asarray(embeddings, dtype=np.float32)
    assert arr.ndim == 2 and arr.shape[1] == EMBED_DIMS
    n_rows, dims = arr.shape
    parts = [struct.pack("<4sIII", QNB_MAGIC, QNB_VERSION, n_rows, dims)]
    for i in range(n_rows):
        row = arr[i]
        max_abs = float(np.max(np.abs(row)))
        scale = max_abs / 127.0 if max_abs > 1e-8 else 1.0
        q = np.clip(np.round(row / scale), -127, 127).astype(np.int8)
        parts.append(struct.pack("<f", scale))
        parts.append(q.tobytes())
    body = b"".join(parts)
    csum = struct.pack("<Q", fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_bytes(body + csum)
    tmp.replace(path)


def build_whisper_mel_fb(sr: int = SAMPLE_RATE, n_fft: int = 400, n_mels: int = 80) -> np.ndarray:
    def hz_to_mel(f):
        f_sp = 200.0 / 3.0
        min_log_hz = 1000.0
        min_log_mel = min_log_hz / f_sp
        logstep = np.log(6.4) / 27.0
        if np.ndim(f):
            return np.where(
                f >= min_log_hz,
                min_log_mel + np.log(np.maximum(f, 1e-10) / min_log_hz) / logstep,
                f / f_sp,
            )
        return min_log_mel + np.log(f / min_log_hz) / logstep if f >= min_log_hz else f / f_sp

    def mel_to_hz(m):
        f_sp = 200.0 / 3.0
        min_log_hz = 1000.0
        min_log_mel = min_log_hz / f_sp
        logstep = np.log(6.4) / 27.0
        return np.where(m >= min_log_mel, min_log_hz * np.exp(logstep * (m - min_log_mel)), m * f_sp)

    fftfreqs = np.linspace(0.0, sr / 2.0, n_fft // 2 + 1)
    f_pts = mel_to_hz(np.linspace(hz_to_mel(0.0), hz_to_mel(sr / 2.0), n_mels + 2))
    fb = np.zeros((n_mels, n_fft // 2 + 1), dtype=np.float32)
    for i in range(n_mels):
        lower = (fftfreqs - f_pts[i]) / (f_pts[i + 1] - f_pts[i])
        upper = (f_pts[i + 2] - fftfreqs) / (f_pts[i + 2] - f_pts[i + 1])
        fb[i] = np.maximum(0.0, np.minimum(lower, upper)) * (2.0 / (f_pts[i + 2] - f_pts[i]))
    return fb


MEL_FB = build_whisper_mel_fb() if np is not None else None
HANN_400 = np.hanning(401)[:-1].astype(np.float32) if np is not None else None


def window_rms_norm(
    x: np.ndarray,
    target_rms: float = WINDOW_RMS_TARGET,
    max_gain: float = WINDOW_RMS_DEFAULT_MAX_GAIN,
) -> np.ndarray:
    """Bit-accurate match to `crates/wakeword/src/fbank.rs::window_rms_normalize`."""
    xf = np.asarray(x, dtype=np.float32)
    if len(xf) == 0:
        return xf
    rms = float(np.sqrt(np.mean(xf * xf)))
    if rms < WINDOW_RMS_MIN_SPEECH_FLOOR:
        return xf
    capped_max = min(float(max_gain), WINDOW_RMS_DEFAULT_MAX_GAIN)
    gain = min(capped_max, max(0.5, float(target_rms) / rms))
    return np.clip(xf * gain, -1.0, 1.0).astype(np.float32)


def whisper_mel(x: np.ndarray) -> np.ndarray:
    xp = np.pad(x.astype(np.float32), (200, 200), mode="reflect")
    nf = (len(xp) - 400) // 160 + 1
    frames = np.lib.stride_tricks.as_strided(
        xp, shape=(nf, 400), strides=(xp.strides[0] * 160, xp.strides[0])
    )
    sp = np.fft.rfft(frames * HANN_400[None, :], axis=1)
    mel = MEL_FB @ (sp.real ** 2 + sp.imag ** 2).astype(np.float32).T
    ls = np.log10(np.maximum(mel, 1e-10))
    ls = np.maximum(ls, ls.max() - 8.0)
    ls = (ls + 4.0) / 4.0
    t_even = min(600, ls.shape[1] & ~1)
    return ls[None, :, :t_even].astype(np.float32)


def extract_pyramid_windows(enc: ort.InferenceSession, x: np.ndarray) -> list[np.ndarray]:
    mel = whisper_mel(window_rms_norm(x))
    if mel.shape[2] < 6:
        return []
    (cv,) = enc.run(["n_layer_cross_v"], {"mel": mel})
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
    return feats


def _solve_weighted_logreg(
    x_mat: np.ndarray,
    y: np.ndarray,
    w_cls: np.ndarray,
    lam_eff: float,
) -> tuple[np.ndarray, float]:
    d = x_mat.shape[1]
    reg = lam_eff * np.eye(d)
    reg[-1, -1] = 1e-4
    coef = np.linalg.solve(
        (x_mat * w_cls[:, None]).T @ x_mat + reg,
        (x_mat * w_cls[:, None]).T @ (2.0 * y - 1.0),
    )
    for _ in range(10):
        z = np.clip(x_mat @ coef, -20.0, 20.0)
        p = 1.0 / (1.0 + np.exp(-z))
        r = w_cls * p * (1.0 - p) + 1e-6
        grad = x_mat.T @ (w_cls * (p - y)) + reg @ coef
        hess = (x_mat * r[:, None]).T @ x_mat + reg
        step = np.linalg.solve(hess, grad)
        coef -= step
        if np.linalg.norm(step) < 1e-4:
            break
    return coef[:-1].astype(np.float32), float(coef[-1])


def fit_logreg(
    pos: list[np.ndarray],
    neg: list[np.ndarray],
    hard_neg: list[np.ndarray],
    hard_w: float = 8.0,
    lam: float = 20.0,
) -> tuple[np.ndarray, float]:
    """Two-stage hard-negative-mined L2 logistic regression with corpus-size-invariant weighting."""
    xp = np.stack(pos, axis=0).astype(np.float64)
    xn = np.stack(neg, axis=0).astype(np.float64)
    n_neg = float(max(1, len(xn)))
    # Keep L2 regularization and class/hard-negative mass invariant as background corpus grows
    # from 0.2 h (~2k windows) to multi-hour corpora (50k+ windows).
    scale = max(1.0, n_neg / 5000.0)
    lam_eff = lam * scale
    pos_mass = n_neg
    hard_mass = 0.35 * n_neg

    def _fit_once(extra_hard: np.ndarray | None) -> tuple[np.ndarray, float]:
        parts = [xp, xn]
        ys = [np.ones(len(xp)), np.zeros(len(xn))]
        ws = [np.full(len(xp), pos_mass / max(1, len(xp))), np.ones(len(xn))]
        if hard_neg:
            xh = np.stack(hard_neg, axis=0).astype(np.float64)
            parts.append(xh)
            ys.append(np.zeros(len(xh)))
            w_h = max(hard_w, hard_mass / max(1, len(xh)))
            ws.append(np.full(len(xh), w_h))
        if extra_hard is not None and len(extra_hard) > 0:
            parts.append(extra_hard)
            ys.append(np.zeros(len(extra_hard)))
            w_m = max(hard_w, (0.30 * n_neg) / max(1, len(extra_hard)))
            ws.append(np.full(len(extra_hard), w_m))
        x_mat = np.hstack([np.vstack(parts), np.ones((sum(len(p) for p in parts), 1), dtype=np.float64)])
        return _solve_weighted_logreg(x_mat, np.concatenate(ys), np.concatenate(ws), lam_eff)

    # Stage 1: fit against full background + phonetic confusers.
    w1, b1 = _fit_once(None)
    # Stage 2: mine top-512 hardest real background windows and refit for crisp margin separation.
    neg_scores = xn @ w1.astype(np.float64) + b1
    k_mine = min(512, max(64, len(xn) // 50))
    top_idx = np.argpartition(neg_scores, -k_mine)[-k_mine:]
    mined_hard = xn[top_idx]
    return _fit_once(mined_hard)


def synth_macos_tts(text: str, voice: str, rate: int | None = None, pad_samp: int = 800) -> np.ndarray:
    with tempfile.NamedTemporaryFile(suffix=".aiff", delete=False) as tf:
        aiff = tf.name
    wav = aiff + ".wav"
    try:
        cmd = ["say", "-v", voice, "-o", aiff] + (["-r", str(rate)] if rate else []) + [text]
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run(
            ["afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", aiff, wav],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        with wave.open(wav, "rb") as wf:
            x = np.frombuffer(wf.readframes(wf.getnframes()), dtype=np.int16).astype(np.float32) / 32768.0
        pad = np.zeros(pad_samp, dtype=np.float32)
        return np.concatenate([pad, x, pad])
    finally:
        for p in (aiff, wav):
            if os.path.exists(p):
                os.unlink(p)


def read_rir(path: str) -> np.ndarray:
    with wave.open(path, "rb") as wf:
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
        if sr != SAMPLE_RATE:
            raw = raw[:: max(1, round(sr / SAMPLE_RATE))]
        return raw / (np.sqrt(np.sum(raw * raw)) + 1e-12)


def make_pink(n: int, rng: np.random.Generator) -> np.ndarray:
    w = rng.standard_normal(n).astype(np.float32)
    f = np.fft.rfft(w)
    freqs = np.fft.rfftfreq(n, d=1.0 / SAMPLE_RATE)
    shaping = 1.0 / np.maximum(freqs, 80.0) ** 0.5
    shaping[0] = 0.0
    p = np.fft.irfft(f * shaping, n=n).astype(np.float32)
    return p / (np.sqrt(np.mean(p * p)) + 1e-12)


def make_kitchen_noise(n: int, rng: np.random.Generator) -> np.ndarray:
    """Synthetic kitchen ambience: range-hood fan + running tap water + impulsive dish clinks."""
    freqs = np.fft.rfftfreq(n, d=1.0 / SAMPLE_RATE)
    w_fan = np.fft.rfft(rng.standard_normal(n).astype(np.float32))
    fan_mask = ((freqs >= 110.0) & (freqs <= 1400.0)).astype(np.float32) / np.maximum(freqs, 110.0) ** 0.45
    fan = np.fft.irfft(w_fan * fan_mask, n=n).astype(np.float32)
    fan /= np.sqrt(np.mean(fan * fan)) + 1e-12

    w_tap = np.fft.rfft(rng.standard_normal(n).astype(np.float32))
    tap_mask = ((freqs >= 1400.0) & (freqs <= 6500.0)).astype(np.float32)
    tap = np.fft.irfft(w_tap * tap_mask, n=n).astype(np.float32)
    tap /= np.sqrt(np.mean(tap * tap)) + 1e-12

    mix = 0.72 * fan + 0.42 * tap
    # Overlay 2..5 impulsive ceramic/cutlery clinks.
    n_clinks = int(rng.integers(2, 6))
    for _ in range(n_clinks):
        dur = min(n, int(rng.integers(320, 1280)))
        if dur >= n:
            continue
        start = int(rng.integers(0, n - dur))
        t = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
        f0 = float(rng.uniform(2200.0, 5600.0))
        decay = float(rng.uniform(28.0, 75.0))
        clink = np.sin(2.0 * np.pi * f0 * t) * np.exp(-t * decay)
        mix[start : start + dur] += clink.astype(np.float32) * float(rng.uniform(0.9, 2.2))

    return (mix / (np.sqrt(np.mean(mix * mix)) + 1e-12)).astype(np.float32)


def make_quiet_room_hum(n: int, rng: np.random.Generator) -> np.ndarray:
    """Quiet ~-46 dBFS room hum + mains tone verifying the -44 dBFS RMS speech floor."""
    t = np.arange(n, dtype=np.float32) / SAMPLE_RATE
    mains_hz = 50.0 if rng.random() < 0.5 else 60.0
    hum = 0.65 * make_pink(n, rng) + 0.35 * np.sin(2.0 * np.pi * mains_hz * t)
    hum /= np.sqrt(np.mean(hum * hum)) + 1e-12
    target_rms = float(rng.uniform(0.0032, 0.0056))  # -50..-45 dBFS
    return np.clip(hum * target_rms, -1.0, 1.0).astype(np.float32)


def make_tv_babble(
    source_clips: list[np.ndarray],
    n: int,
    rirs: list[np.ndarray],
    rng: np.random.Generator,
) -> np.ndarray:
    """Multi-talker reverberant TV / living-room chatter sampled strictly from one split."""
    mix = np.zeros(n, dtype=np.float32)
    n_talkers = 3
    for _ in range(n_talkers):
        src = source_clips[int(rng.integers(0, len(source_clips)))]
        if len(src) >= n:
            off = int(rng.integers(0, len(src) - n + 1))
            seg = src[off : off + n]
        else:
            reps = (n + len(src) - 1) // len(src)
            seg = np.tile(src, reps)[:n]
        seg = seg / (np.sqrt(np.mean(seg * seg)) + 1e-12)
        mix += seg * float(rng.uniform(0.4, 1.0))
    rir = rirs[int(rng.integers(0, len(rirs)))]
    rev = np.convolve(mix, rir, mode="full")[:n].astype(np.float32)
    rev /= np.sqrt(np.mean(rev * rev)) + 1e-12
    level = float(rng.uniform(0.04, 0.14))
    return np.clip(rev * level, -1.0, 1.0).astype(np.float32)


def add_true_snr_noise(
    x: np.ndarray,
    snr_db: float,
    rng: np.random.Generator,
    noise_kind: str = "pink",
) -> np.ndarray:
    frame_rms = np.array(
        [np.sqrt(np.mean(x[i : i + 320] ** 2)) for i in range(0, max(320, len(x) - 320), 160)]
    )
    peak_r = float(np.max(frame_rms)) if len(frame_rms) else 0.05
    active = frame_rms[frame_rms >= peak_r * 0.20]
    rms_s = float(np.sqrt(np.mean(active ** 2))) if len(active) else 0.05
    noise = make_kitchen_noise(len(x), rng) if noise_kind == "kitchen" else make_pink(len(x), rng)
    return np.clip(x + noise * (rms_s / (10.0 ** (snr_db / 20.0))), -1.0, 1.0).astype(np.float32)


def resample_speed_pitch(x: np.ndarray, factor: float) -> np.ndarray:
    n_out = max(4000, int(round(len(x) / factor)))
    idx = np.linspace(0, len(x) - 1, n_out)
    return np.interp(idx, np.arange(len(x)), x).astype(np.float32)


def trim_silence(x: np.ndarray, thr: float = 0.015) -> np.ndarray:
    idx = np.where(np.abs(x) > thr)[0]
    if len(idx) == 0:
        return x
    return x[max(0, idx[0] - 800) : min(len(x), idx[-1] + 800)]


def is_holdout_corpus_path(path: Path) -> bool:
    """Return True for held-out evaluation corpora that MUST never enter train or calibration."""
    parts_low = [p.lower() for p in path.parts]
    if any(p == "holdout" or p.startswith("holdout_") or p.startswith("holdout-") for p in parts_low[:-1]):
        return True
    name_low = path.name.lower()
    if name_low in TRAIN_CAL_PARQUETS:
        return False
    if "holdout" in name_low:
        return True
    return any(name_low.startswith(pref) for pref in HELDOUT_CORPUS_PREFIXES)


def pcm_content_sha256(samples: Any) -> str:
    """Bit-exact SHA-256 of normalized 16 kHz mono PCM16LE matching `tools/lib/wake_bench_eval.py`."""
    if np is not None and hasattr(samples, "tobytes") and hasattr(samples, "dtype"):
        arr = np.asarray(samples, dtype=np.float32).reshape(-1)
        q = np.rint(np.clip(arr, -1.0, 1.0) * 32767.0).astype("<i2")
        return hashlib.sha256(q.tobytes()).hexdigest()
    vals = [max(-32768, min(32767, int(round(max(-1.0, min(1.0, float(v))) * 32767.0)))) for v in samples]
    return hashlib.sha256(struct.pack(f"<{len(vals)}h", *vals)).hexdigest()


def write_train_cal_pcm_manifest(
    out_dir: Path,
    hashes: set[str] | list[str],
    *,
    excluded_holdout_files: list[str] | None = None,
) -> Path:
    """Write sibling `train_cal_pcm_hashes.json` recording every normalized 16 kHz PCM clip used in train+cal."""
    sorted_hashes = sorted({str(h) for h in hashes if isinstance(h, str) and len(h) == 64})
    payload = {
        "schema_version": 1,
        "hash_format": "sha256_pcm16le_16khz_mono",
        "clip_count": len(sorted_hashes),
        "excluded_holdout_files": sorted(set(excluded_holdout_files or ())),
        "hashes": sorted_hashes,
    }
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / TRAIN_CAL_MANIFEST_NAME
    path.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return path


def _to_mono_16k(data: Any, sr: int) -> Any:
    if np is None:
        arr = list(data)
        if sr != SAMPLE_RATE and len(arr) > 1:
            n_out = max(1, int(round(len(arr) * SAMPLE_RATE / sr)))
            scale = (len(arr) - 1) / max(1, n_out - 1)
            out: list[float] = []
            for i in range(n_out):
                pos = i * scale
                lo = int(pos)
                hi = min(len(arr) - 1, lo + 1)
                frac = pos - lo
                out.append(float(arr[lo]) * (1.0 - frac) + float(arr[hi]) * frac)
            return array("f", out)
        return array("f", (float(v) for v in arr))
    arr = np.asarray(data, dtype=np.float32)
    if arr.ndim > 1:
        arr = arr[:, 0]
    if sr != SAMPLE_RATE and len(arr) > 1:
        x = arr.astype(np.float64)
        n_in = len(x)
        n_out = max(1, int(round(n_in * SAMPLE_RATE / sr)))
        xf = np.fft.rfft(x)
        yf = np.zeros(n_out // 2 + 1, dtype=np.complex128)
        k_copy = min(len(xf), len(yf))
        taper = np.ones(k_copy, dtype=np.float64)
        roll = max(4, int(round(0.04 * k_copy)))
        if k_copy > roll:
            t = np.linspace(0.0, math.pi, roll, dtype=np.float64)
            taper[k_copy - roll :] = 0.5 * (1.0 + np.cos(t))
        yf[:k_copy] = xf[:k_copy] * taper * (n_out / n_in)
        arr = np.fft.irfft(yf, n=n_out).astype(np.float32)
    return arr


def _chunk_audio(arr: Any) -> list[Any]:
    """Slice long recordings into <=6.0 s windows so zero seconds are truncated by whisper_mel."""
    chunks: list[Any] = []
    n = len(arr)
    if n < MIN_CLIP_SAMPLES:
        return chunks
    for start in range(0, n, MAX_CLIP_SAMPLES):
        seg = arr[start : start + MAX_CLIP_SAMPLES]
        if len(seg) >= MIN_CLIP_SAMPLES:
            chunks.append(seg.astype(np.float32, copy=False) if np is not None and hasattr(seg, "astype") else seg)
    return chunks


def _read_audio_file(path: Path) -> tuple[Any, int] | None:
    if np is not None:
        try:
            import soundfile as sf

            data, sr = sf.read(str(path), dtype="float32")
            return np.asarray(data, dtype=np.float32), int(sr)
        except Exception:
            pass
    if path.suffix.lower() != ".wav":
        return None
    try:
        with wave.open(str(path), "rb") as wf:
            sr = wf.getframerate()
            sw = wf.getsampwidth()
            ch = wf.getnchannels()
            raw = wf.readframes(wf.getnframes())
        if sw != 2:
            return None
        if np is not None:
            x = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
            if ch > 1:
                x = x[::ch]
            return x, sr
        n_samp = len(raw) // 2
        ints = struct.unpack(f"<{n_samp}h", raw)
        if ch > 1:
            ints = ints[::ch]
        return array("f", (v / 32768.0 for v in ints)), sr
    except Exception:
        return None


def load_background_clips(
    data_dirs: list[Path],
    max_neg_hours: float = 0.0,
    *,
    hashes_out: set[str] | None = None,
    excluded_out: list[str] | None = None,
) -> list[tuple[str, Any]]:
    """Load non-holdout negative speech/ambient clips across parquet + wav/flac/ogg corpora.

    Excludes held-out evaluation corpora (`holdout/` dirs, `*holdout*`, `wake_holdout_*`,
    and dedicated `*_test`/`test_clean`/`audioset`/`esc50`/`musan`/`dipco` files) at the source.
    When `hashes_out` is provided, records the PCM SHA-256 of every loaded clip and 6s chunk so
    downstream evaluation can guarantee 0 train/cal overlap.
    """
    raw_sources: list[Path] = []
    for root in data_dirs:
        if not root.exists():
            continue
        for ext in ("*.parquet", "*.wav", "*.flac", "*.ogg"):
            raw_sources.extend(sorted(root.rglob(ext)))
    sources: list[Path] = []
    seen_resolved: set[Path] = set()
    for p in raw_sources:
        if not p.is_file():
            continue
        rp = p.resolve()
        if rp in seen_resolved:
            continue
        seen_resolved.add(rp)
        if is_holdout_corpus_path(p) or is_holdout_corpus_path(rp):
            if excluded_out is not None:
                excluded_out.append(p.name)
            continue
        sources.append(rp)
    if not sources:
        return []

    per_file_cap_s = (max_neg_hours * 3600.0 / len(sources)) if max_neg_hours > 0.0 else float("inf")
    clips: list[tuple[str, Any]] = []
    pq_mod = None
    sf_mod = None

    for p in sources:
        file_s = 0.0
        suffix = p.suffix.lower()
        if suffix == ".parquet":
            if pq_mod is None:
                import pyarrow.parquet as pq_mod
            if sf_mod is None:
                import soundfile as sf_mod
            try:
                schema = pq_mod.read_schema(p)
                if "audio" not in schema.names:
                    continue
                t = pq_mod.read_table(p, columns=["audio"])
            except Exception:
                continue
            for row_idx, row in enumerate(t.column("audio").to_pylist()):
                b = row["bytes"] if isinstance(row, dict) else row
                if not b:
                    continue
                try:
                    data, sr = sf_mod.read(io.BytesIO(b), dtype="float32")
                except Exception:
                    continue
                mono = _to_mono_16k(data, int(sr))
                group_id = f"{p.name}#row{row_idx}"
                if hashes_out is not None and len(mono) >= MIN_CLIP_SAMPLES:
                    hashes_out.add(pcm_content_sha256(mono[:160000]))
                for seg in _chunk_audio(mono):
                    if hashes_out is not None:
                        hashes_out.add(pcm_content_sha256(seg))
                    clips.append((group_id, seg))
                    file_s += len(seg) / SAMPLE_RATE
                if file_s >= per_file_cap_s:
                    break
        else:
            loaded = _read_audio_file(p)
            if loaded is None:
                continue
            data, sr = loaded
            mono = _to_mono_16k(data, sr)
            if hashes_out is not None and len(mono) >= MIN_CLIP_SAMPLES:
                hashes_out.add(pcm_content_sha256(mono[:160000]))
            # Group long single-file ambient recordings in 60 s blocks (10 x 6 s chunks) so both
            # train and validation receive coverage without adjacent-chunk leakage.
            for ci, seg in enumerate(_chunk_audio(mono)):
                if hashes_out is not None:
                    hashes_out.add(pcm_content_sha256(seg))
                group_id = f"{p.name}#blk{ci // 10}"
                clips.append((group_id, seg))
                file_s += len(seg) / SAMPLE_RATE
                if file_s >= per_file_cap_s:
                    break
    return clips


def count_false_alarms_with_refractory(
    clip_scores: list[np.ndarray],
    threshold: float,
    refractory_hops: int = REFRACTORY_HOPS,
) -> int:
    """Count distinct false-alarm triggers using runtime refractory (1.8 s = 9 x 200 ms hops)."""
    fa = 0
    for sc in clip_scores:
        if sc.size == 0:
            continue
        last_hit = -refractory_hops - 1
        hits = np.flatnonzero(sc >= threshold)
        for idx in hits:
            ii = int(idx)
            if ii - last_hit >= refractory_hops:
                fa += 1
                last_hit = ii
    return fa


def calibrate_threshold(
    *,
    va_neg_scores: list[np.ndarray],
    va_neg_hours: float,
    va_confuser_peaks: np.ndarray,
    va_pos_peaks: np.ndarray,
    bank_max: float,
    target_faph: float = 0.5,
) -> dict[str, float | int | bool]:
    """Select probe threshold enforcing `FAPH <= target_faph` and `thr >= bank_max + 0.55`.

    Minimizes held-out `FRR` while rejecting phonetic confusers and adding a small bounded cushion
    across flat 0%-FRR plateaus so unseen live speakers get extra headroom against false wakes.
    """
    min_safe_thr = float(bank_max) + ADAPT_NEG_BANK_MIN_MARGIN
    neg_peaks = np.array([float(np.max(s)) for s in va_neg_scores if s.size > 0], dtype=np.float64)
    va_max = float(np.max(neg_peaks)) if neg_peaks.size else float("-inf")
    pos_med = float(np.median(va_pos_peaks)) if va_pos_peaks.size else min_safe_thr + 1.0
    pos_p10 = float(np.percentile(va_pos_peaks, 10)) if va_pos_peaks.size else min_safe_thr + 0.5
    max_pos = float(np.max(va_pos_peaks)) if va_pos_peaks.size else min_safe_thr + 1.5

    # Build exact breakpoints + dense grid so every FA/FRR step is inspected.
    cands: list[float] = [min_safe_thr, va_max + 1e-4]
    if neg_peaks.size:
        # Include top-256 negative peaks + 1e-4 to pinpoint the exact FAPH <= target boundary.
        top_neg = np.sort(neg_peaks)[-256:]
        cands.extend(float(v + 1e-4) for v in top_neg if v + 1e-4 >= min_safe_thr)
    if va_confuser_peaks.size:
        cands.extend(float(v + 1e-4) for v in va_confuser_peaks if v + 1e-4 >= min_safe_thr)
    hi_grid = max(min_safe_thr + 0.5, va_max + 0.35, max_pos + 0.25)
    cands.extend(float(v) for v in np.linspace(min_safe_thr, hi_grid, 200))
    cands = sorted(set(c for c in cands if c >= min_safe_thr))

    n_pos = int(va_pos_peaks.size)
    n_conf = int(va_confuser_peaks.size)
    feasible: list[tuple[int, float, int, float, float]] = []
    # Tuple: (confuser_fa, frr, va_fa, faph, thr)
    for thr in cands:
        va_fa = count_false_alarms_with_refractory(va_neg_scores, thr)
        faph = (va_fa / va_neg_hours) if va_neg_hours > 0.0 else (0.0 if va_fa == 0 else float("inf"))
        if faph > target_faph + 1e-9:
            continue
        conf_fa = int(np.sum(va_confuser_peaks >= thr)) if n_conf else 0
        misses = int(np.sum(va_pos_peaks < thr)) if n_pos else 0
        frr = (misses / n_pos) if n_pos else 0.0
        feasible.append((conf_fa, frr, va_fa, faph, thr))

    if not feasible:
        # Guaranteed 0-FA fallback strictly above every observed validation & confuser peak.
        conf_max = float(np.max(va_confuser_peaks)) if n_conf else float("-inf")
        thr = max(min_safe_thr, va_max + 0.05, conf_max + 0.05)
        va_fa = count_false_alarms_with_refractory(va_neg_scores, thr)
        faph = (va_fa / va_neg_hours) if va_neg_hours > 0.0 else 0.0
        conf_fa = int(np.sum(va_confuser_peaks >= thr)) if n_conf else 0
        misses = int(np.sum(va_pos_peaks < thr)) if n_pos else 0
        frr = (misses / n_pos) if n_pos else 0.0
    else:
        # Prefer operating points with FRR <= 0.05 (target recall >= 95%) while satisfying
        # FAPH <= target_faph; among those minimize (confuser_fa, faph, frr, -thr headroom).
        low_frr = [row for row in feasible if row[1] <= 0.05 + 1e-9]
        if low_frr:
            best_conf, best_frr, _, _, tightest_thr = min(
                low_frr, key=lambda r: (r[0], r[3], r[1], r[4])
            )
        else:
            best_conf, best_frr, _, _, tightest_thr = min(
                feasible, key=lambda r: (r[1], r[0], r[3], r[4])
            )
        # Add a modest safety cushion (<= +0.20) only if it does NOT worsen FRR or confuser_fa.
        cushion_target = min(tightest_thr + 0.20, max(tightest_thr, pos_p10 - 0.35))
        thr = tightest_thr
        if cushion_target > tightest_thr:
            c_misses = int(np.sum(va_pos_peaks < cushion_target)) if n_pos else 0
            c_frr = (c_misses / n_pos) if n_pos else 0.0
            c_conf = int(np.sum(va_confuser_peaks >= cushion_target)) if n_conf else 0
            if c_frr <= best_frr + 1e-9 and c_conf <= best_conf:
                thr = cushion_target
        va_fa = count_false_alarms_with_refractory(va_neg_scores, thr)
        faph = (va_fa / va_neg_hours) if va_neg_hours > 0.0 else 0.0
        conf_fa = int(np.sum(va_confuser_peaks >= thr)) if n_conf else 0
        misses = int(np.sum(va_pos_peaks < thr)) if n_pos else 0
        frr = (misses / n_pos) if n_pos else 0.0

    return {
        "threshold": float(thr),
        "bank_max": float(bank_max),
        "va_max": float(va_max),
        "va_fa": int(va_fa),
        "va_hours": float(va_neg_hours),
        "faph": float(faph),
        "faph_pass": bool(faph <= target_faph + 1e-9),
        "val_pos_total": int(n_pos),
        "val_pos_misses": int(misses),
        "frr": float(frr),
        "confuser_total": int(n_conf),
        "confuser_fa": int(conf_fa),
        "pos_p10": float(pos_p10),
        "pos_med": float(pos_med),
    }


# "Hey Quack" has its own recipe on far more voices, `train_hey_quack.py`. Its result is part of the
# repository and copied into every pack; the hashes name the recordings it learned from.
HEY_QUACK = Path(__file__).resolve().with_name("hey_quack.qwake")
HEY_QUACK_TRAINED_ON = HEY_QUACK.with_name("hey_quack.trained-on.sha256")

PRESET_SPECS = [
    {
        "id": "okay_alfred",
        "phrase": "Okay Alfred",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": [
            "Okay", "Alfred", "Okay Albert", "Okay Alex", "Okay Alan", "Okay Arnold",
            "Hey Alfred", "No way Alfred", "Okay all right", "Okay already", "Okay Alice",
        ],
    },
    {
        "id": "computer",
        "phrase": "Computer",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": [
            "Compute", "Commuter", "Computing", "Complete", "Compare", "Composer",
            "Company", "Confuse", "Continue", "Consumer", "Commute",
        ],
    },
    {
        "id": "shalom_quack",
        "phrase": "שלום קוואק",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": [
            "שלום", "קוואק", "שלום אבא", "שלום אמא", "שלום עולם", "שלום קפה",
            "שלום חבר", "בוקר טוב קוואק", "אני הולך למטבח",
        ],
    },
    {
        "id": "privet_kvak",
        "phrase": "Привет Квак",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": [
            "Привет", "Квак", "Привет как", "Привет друг", "Привет всем",
            "Привет как дела", "Добрый день Квак", "Давайте обсудим наш план",
        ],
    },
]


def main() -> None:
    ap = argparse.ArgumentParser(description="Compile WhisperWake QWK1 probes and QNB1 negative bank")
    ap.add_argument("--encoder", type=Path, required=True, help="Path to tiny-encoder.int8.onnx")
    ap.add_argument("--out-dir", type=Path, required=True, help="Output WhisperWake pack directory")
    ap.add_argument(
        "--bench-cache",
        type=Path,
        default=Path.home() / ".cache" / "quack-wake-bench",
        help="Cache directory containing data/*.parquet|wav|flac and rirs/*.wav",
    )
    ap.add_argument(
        "--extra-neg-dirs",
        type=Path,
        nargs="*",
        default=[],
        help="Optional additional directories of negative speech/ambient audio clips",
    )
    ap.add_argument(
        "--max-neg-hours",
        type=float,
        default=0.0,
        help="Optional cap on clean source negative hours (default 0.0 = use ALL available clips)",
    )
    ap.add_argument(
        "--target-faph",
        type=float,
        default=0.5,
        help="Maximum allowed false alarms per hour on held-out stratified negatives (default 0.5)",
    )
    ap.add_argument("--neg-bank-rows", type=int, default=512, help="Number of quantized rows in neg_bank.qnb1")
    ap.add_argument("--threads", type=int, default=6)
    ap.add_argument(
        "--summary-json",
        type=Path,
        default=None,
        help="Optional path to write calibration metrics JSON (defaults to <out-dir>/calibration_summary.json)",
    )
    ap.add_argument("--json", action="store_true", help="Emit only structured JSON calibration summary to stdout")
    args = ap.parse_args()

    def log(msg: str) -> None:
        if not args.json:
            print(msg, flush=True)

    rng = np.random.default_rng(20261207)
    rirs = [read_rir(p) for p in sorted(glob.glob(str(args.bench_cache / "rirs" / "*.wav")))[:24]]
    if not rirs:
        # Clean synthetic exponential-decay fallback RIR if offline cache has no MIT RIRs.
        t = np.arange(4800, dtype=np.float32) / SAMPLE_RATE
        r = rng.standard_normal(4800).astype(np.float32) * np.exp(-t * 14.0)
        r[0] = 1.0
        rirs = [r / np.sqrt(np.sum(r * r))]

    if np is None:
        raise SystemExit("numpy is required to compile WhisperWake packs")
    import onnxruntime as ort

    so = ort.SessionOptions()
    so.intra_op_num_threads = args.threads
    so.inter_op_num_threads = 1
    enc = ort.InferenceSession(str(args.encoder), sess_options=so, providers=["CPUExecutionProvider"])

    # 1. Load non-holdout negative speech/ambient clips and record their normalized 16 kHz PCM SHA-256 hashes.
    neg_dirs = [args.bench_cache / "data", *args.extra_neg_dirs]
    train_cal_hashes: set[str] = set()
    excluded_holdout_files: list[str] = []
    bg_grouped = load_background_clips(
        neg_dirs,
        max_neg_hours=args.max_neg_hours,
        hashes_out=train_cal_hashes,
        excluded_out=excluded_holdout_files,
    )
    if not bg_grouped:
        raise SystemExit(f"No negative audio clips found under {[str(d) for d in neg_dirs]}")

    group_order: dict[str, int] = {}
    tr_clean: list[np.ndarray] = []
    va_clean: list[np.ndarray] = []
    for gid, clip in bg_grouped:
        train_cal_hashes.add(pcm_content_sha256(clip))
        gidx = group_order.setdefault(gid, len(group_order))
        # Deterministic 60% train / 40% held-out validation split grouped by source utterance/block.
        if gidx % 10 < 6:
            tr_clean.append(clip)
        else:
            va_clean.append(clip)
    if not va_clean:
        split = max(1, len(tr_clean) // 2)
        va_clean = tr_clean[split:]
        tr_clean = tr_clean[:split]
    trained_on = HEY_QUACK_TRAINED_ON.read_bytes()
    train_cal_hashes |= {trained_on[i : i + 32].hex() for i in range(0, len(trained_on), 32)}
    manifest_path = write_train_cal_pcm_manifest(
        args.out_dir, train_cal_hashes, excluded_holdout_files=excluded_holdout_files
    )
    log(
        f"Wrote {manifest_path} ({len(train_cal_hashes)} train/cal PCM hashes; "
        f"excluded {len(excluded_holdout_files)} holdout files)"
    )

    # Build leak-free stratified augmentations for TRAIN and VALIDATION separately:
    # room RIRs + pink/kitchen appliance noise + multi-talker TV babble + quiet -46 dBFS room hum.
    tr_rir_kitchen = [
        add_true_snr_noise(
            np.convolve(x, rirs[i % len(rirs)], mode="full")[: len(x)],
            [10.0, 5.0, 0.0][i % 3],
            rng,
            noise_kind="kitchen" if i % 2 == 0 else "pink",
        )
        for i, x in enumerate(tr_clean)
    ]
    tr_tv = [
        make_tv_babble(tr_clean, MAX_CLIP_SAMPLES, rirs, rng)
        for _ in range(max(16, min(240, len(tr_clean) // 6)))
    ]
    tr_ambient = [make_kitchen_noise(32000, rng) * float(rng.uniform(0.03, 0.14)) for _ in range(24)] + [
        make_quiet_room_hum(32000, rng) for _ in range(24)
    ]
    tr_bg = tr_clean + tr_rir_kitchen + tr_tv + tr_ambient

    va_rir_kitchen = [
        add_true_snr_noise(
            np.convolve(x, rirs[(i + 5) % len(rirs)], mode="full")[: len(x)],
            [10.0, 5.0, 0.0][i % 3],
            rng,
            noise_kind="kitchen" if i % 2 == 0 else "pink",
        )
        for i, x in enumerate(va_clean)
    ]
    va_tv = [
        make_tv_babble(va_clean, MAX_CLIP_SAMPLES, rirs, rng)
        for _ in range(max(24, min(400, len(va_clean) // 4)))
    ]
    va_ambient = [make_kitchen_noise(32000, rng) * float(rng.uniform(0.03, 0.14)) for _ in range(32)] + [
        make_quiet_room_hum(32000, rng) for _ in range(24)
    ]

    va_strata: dict[str, list[np.ndarray]] = {
        "clean_speech": va_clean,
        "rir_kitchen": va_rir_kitchen,
        "tv_babble": va_tv,
        "ambient_kitchen_hum": va_ambient,
    }
    va_strata_hours = {
        name: sum(len(c) for c in clips) / (SAMPLE_RATE * 3600.0)
        for name, clips in va_strata.items()
    }
    clean_hours = sum(len(c) for _, c in bg_grouped) / (SAMPLE_RATE * 3600.0)
    tr_hours = sum(len(c) for c in tr_bg) / (SAMPLE_RATE * 3600.0)
    va_neg_hours = sum(va_strata_hours.values())
    va_bg = [c for clips in va_strata.values() for c in clips]

    tr_neg_feats = [e for x in tr_bg for e in extract_pyramid_windows(enc, x)]
    va_neg_mats: list[np.ndarray] = []
    for x in va_bg:
        fs = extract_pyramid_windows(enc, x)
        if fs:
            va_neg_mats.append(np.stack(fs, axis=0))
    log(
        f"Encoded background corpus: clean={clean_hours:.2f}h train={tr_hours:.2f}h ({len(tr_neg_feats)} wins) "
        f"val={va_neg_hours:.2f}h ({len(va_neg_mats)} clips; "
        + ", ".join(f"{k}={v:.2f}h" for k, v in va_strata_hours.items())
        + ")"
    )

    # 2. Save stratified 512-row quantized negative bank (`neg_bank.qnb1`) for safe on-device adaptation.
    idx_bank = np.linspace(0, len(tr_neg_feats) - 1, min(args.neg_bank_rows, len(tr_neg_feats))).astype(int)
    bank_arr = np.stack([tr_neg_feats[i] for i in idx_bank], axis=0)
    write_qnb1(args.out_dir / "neg_bank.qnb1", bank_arr)
    log(f"Wrote {args.out_dir / 'neg_bank.qnb1'} ({len(bank_arr)} rows)")

    # 3. Compile & calibrate every preset probe (`.qwake`).
    presets_dir = args.out_dir / "presets"
    presets_dir.mkdir(parents=True, exist_ok=True)
    probe_reports: list[dict[str, object]] = []
    raw = HEY_QUACK.read_bytes()
    start = 44 + sum(struct.unpack_from("<3H", raw, 36))
    limit, _, _, bias = struct.unpack_from("<4f", raw, 20)
    closest = float(np.max(bank_arr @ np.frombuffer(raw, "<f4", EMBED_DIMS, start))) + bias - limit
    if closest > -ADAPT_NEG_BANK_MIN_MARGIN:
        raise SystemExit(f"stored everyday sound comes within {-closest:.2f} of the Hey Quack limit: displays would never learn; run train_hey_quack.py --bank {args.out_dir / 'neg_bank.qnb1'}")
    (presets_dir / HEY_QUACK.name).write_bytes(raw)
    log(f"Copied {HEY_QUACK.name} (closest stored everyday sound {closest:+.2f} from its limit)")

    for spec in PRESET_SPECS:
        pid = spec["id"]
        phrase = spec["phrase"]
        lang = spec["lang"]
        voices = spec["voices"]
        rates = [150, None, 205] if len(voices) > 1 else [145, 165, 185, 205, 225]

        pos_train_feats: list[np.ndarray] = []
        pos_val_clips: list[np.ndarray] = []
        for vi, v in enumerate(voices):
            for ri, rate in enumerate(rates):
                c = trim_silence(synth_macos_tts(phrase, v, rate, pad_samp=800))
                factors = [0.91, 1.0, 1.11] if len(voices) > 1 else [0.88, 0.94, 1.0, 1.06, 1.13]
                for fi, factor in enumerate(factors):
                    w = resample_speed_pitch(c, factor)
                    pad_l = np.zeros(int(rng.integers(800, 3600)), dtype=np.float32)
                    pad_r = np.zeros(int(rng.integers(800, 4400)), dtype=np.float32)
                    standalone = np.concatenate([pad_l, w, pad_r])
                    tail_pool = va_clean if (vi + ri + fi) % 4 == 0 else tr_clean
                    tail = tail_pool[(vi * 13 + ri * 7 + fi) % len(tail_pool)][:16000]
                    cont = np.concatenate([np.zeros(1600, dtype=np.float32), w, np.zeros(1200, dtype=np.float32), tail])
                    is_val_combo = (vi + ri + fi) % 4 == 0
                    for sample in (standalone, cont):
                        far = np.convolve(sample, rirs[(vi + ri + fi) % len(rirs)], mode="full")[
                            : len(sample) + 1200
                        ].astype(np.float32)
                        noisy = add_true_snr_noise(
                            far,
                            [10.0, 5.0, 0.0][(vi + ri + fi) % 3],
                            rng,
                            noise_kind="kitchen" if (vi + ri) % 2 == 0 else "pink",
                        )
                        if is_val_combo:
                            for aug in (sample, far, noisy):
                                fs = extract_pyramid_windows(enc, aug)[:3]
                                if fs:
                                    pos_val_clips.append(np.stack(fs, axis=0))
                        else:
                            for aug in (sample, far, noisy):
                                pos_train_feats.extend(extract_pyramid_windows(enc, aug)[:3])

        hard_train_feats: list[np.ndarray] = []
        va_confuser_mats: list[np.ndarray] = []
        # Include both this preset's phonetic confusers AND cross-preset phrases (prevents
        # cross-language bleed such as English "-ack" words firing Russian "Привет Квак").
        cross_phrases = [
            (other["phrase"], other["voices"][0])
            for other in PRESET_SPECS
            if other["id"] != pid
        ] + [("Hey Quack", "Daniel")]
        for hi, hn in enumerate(spec["hard_neg"]):
            for vi, v in enumerate(voices[: min(3, len(voices))]):
                hc = synth_macos_tts(hn, v, pad_samp=1600)
                hard_train_feats.extend(extract_pyramid_windows(enc, hc))
                hc_rir = np.convolve(hc, rirs[(hi + vi + 1) % len(rirs)], mode="full")[
                    : len(hc) + 800
                ].astype(np.float32)
                hard_train_feats.extend(extract_pyramid_windows(enc, hc_rir))
                if hi % 2 == 0:
                    hard_train_feats.extend(
                        extract_pyramid_windows(enc, add_true_snr_noise(hc_rir, 5.0, rng, noise_kind="kitchen"))
                    )
                # Held-out pitch-warped + reverberant confuser for validation gate.
                if vi == 0:
                    hc_val = add_true_snr_noise(
                        np.convolve(
                            resample_speed_pitch(hc, 0.93 if hi % 2 == 0 else 1.07),
                            rirs[hi % len(rirs)],
                            mode="full",
                        )[: len(hc) + 800].astype(np.float32),
                        5.0,
                        rng,
                        noise_kind="kitchen",
                    )
                    fs = extract_pyramid_windows(enc, hc_val)
                    if fs:
                        va_confuser_mats.append(np.stack(fs, axis=0))
        for ci, (cp_txt, cp_voice) in enumerate(cross_phrases):
            hc = synth_macos_tts(cp_txt, cp_voice, pad_samp=1600)
            hard_train_feats.extend(extract_pyramid_windows(enc, hc))
            hc_val = np.convolve(resample_speed_pitch(hc, 0.95), rirs[ci % len(rirs)], mode="full")[
                : len(hc) + 800
            ].astype(np.float32)
            fs = extract_pyramid_windows(enc, hc_val)
            if fs:
                va_confuser_mats.append(np.stack(fs, axis=0))

        w_vec, bias = fit_logreg(pos_train_feats, tr_neg_feats, hard_train_feats, hard_w=8.0, lam=20.0)
        bank_max = float(np.max(bank_arr @ w_vec + bias))
        va_neg_scores = [mat @ w_vec + bias for mat in va_neg_mats]
        va_confuser_peaks = np.array(
            [float(np.max(mat @ w_vec + bias)) for mat in va_confuser_mats],
            dtype=np.float64,
        )
        va_pos_peaks = np.array(
            [float(np.max(mat @ w_vec + bias)) for mat in pos_val_clips],
            dtype=np.float64,
        )
        cal = calibrate_threshold(
            va_neg_scores=va_neg_scores,
            va_neg_hours=va_neg_hours,
            va_confuser_peaks=va_confuser_peaks,
            va_pos_peaks=va_pos_peaks,
            bank_max=bank_max,
            target_faph=args.target_faph,
        )
        thr = float(cal["threshold"])

        out_p = presets_dir / f"{pid}.qwake"
        write_qwake(
            out_p,
            phrase_id=pid,
            phrase=phrase,
            language_hint=lang,
            threshold=thr,
            media_delta=0.10,
            sens_delta=0.25,
            bias=bias,
            weights=w_vec,
        )
        report = {
            "id": pid,
            "phrase": phrase,
            "language_hint": lang,
            "artifact": out_p.name,
            **cal,
        }
        probe_reports.append(report)
        log(
            f"Compiled {out_p.name:20s} | FAPH={cal['faph']:.3f}/h ({cal['va_fa']}/{cal['va_hours']:.2f}h) "
            f"FRR={cal['frr'] * 100.0:.1f}% ({cal['val_pos_misses']}/{cal['val_pos_total']}) "
            f"conf_fa={cal['confuser_fa']}/{cal['confuser_total']} | "
            f"va_max={cal['va_max']:+.3f} bank_max={cal['bank_max']:+.3f} thr={thr:+.3f} | "
            f"pos_p10={cal['pos_p10']:+.3f} pos_med={cal['pos_med']:+.3f}"
        )

    summary = {
        "target_faph": float(args.target_faph),
        "window_rms_floor": WINDOW_RMS_MIN_SPEECH_FLOOR,
        "window_rms_max_gain": WINDOW_RMS_DEFAULT_MAX_GAIN,
        "neg_bank_min_margin": ADAPT_NEG_BANK_MIN_MARGIN,
        "neg_corpus": {
            "clean_hours": round(clean_hours, 4),
            "train_hours": round(tr_hours, 4),
            "val_hours": round(va_neg_hours, 4),
            "val_clips": len(va_neg_mats),
            "val_strata_hours": {k: round(v, 4) for k, v in va_strata_hours.items()},
            "neg_bank_rows": int(len(bank_arr)),
            "train_cal_pcm_hashes": len(train_cal_hashes),
            "excluded_holdout_files": len(excluded_holdout_files),
        },
        "probes": probe_reports,
    }
    summary_path = args.summary_json or (args.out_dir / "calibration_summary.json")
    summary_path.parent.mkdir(parents=True, exist_ok=True)
    summary_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(summary, indent=2, ensure_ascii=False), flush=True)
    else:
        print("CALIBRATION_SUMMARY_JSON: " + json.dumps(summary, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
