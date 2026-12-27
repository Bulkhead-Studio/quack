#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "numpy>=1.26",
# ]
# ///
"""Board-agnostic one-time acoustic calibrator for Project Quack hardware boards.

Runs ONLY on explicit human daytime invocation (`--allow-speaker-audio`, strictly blocked
20:00-09:00 local time and whenever `QUACK_0DB_QA=1`): plays a 30-second log-sine sweep +
pink noise + 1 kHz harmonic probe + music snippet at 35%/65%/85% volume on any Linux/ALSA
Quack board over SSH while capturing raw pre-AEC 2-ch ALSA mic audio, deconvolves the
Hardware Transfer Function (`htf.wav`), estimates bulk ALSA+acoustic delay, coupling gain,
soft-clipping drive, RT60, DRR, and noise floor, and writes:
  - `os/boards/<board>/htf.wav` (16 kHz mono 32-bit IEEE float WAV)
  - `os/boards/<board>/acoustic-profile.json`

`--self-test` and `--from-wav` are strictly 0 dB offline modes (zero speakers, zero SSH).
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import json
import math
import os
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any
import wave

REPO_ROOT = Path(__file__).resolve().parent.parent
SAMPLE_RATE = 16_000
PLAYBACK_RATE = 48_000
STIMULUS_SECS = 30.0
STIMULUS_SAMPLES = int(SAMPLE_RATE * STIMULUS_SECS)

SWEEP_START_S = 1.0
SWEEP_DUR_S = 10.0
SWEEP_F1_HZ = 25.0
SWEEP_F2_HZ = 7_950.0
SWEEP_AMP = 0.35

VOLUME_LEVELS_PCT = (35, 65, 85)
MAX_DELAY_MS = 1_000
HTF_OUTPUT_MS = 500
HTF_OUTPUT_SAMPLES = (HTF_OUTPUT_MS * SAMPLE_RATE) // 1000
MAX_WAV_BYTES = 64 * 1024 * 1024
MIN_SWEEP_PEAK_SNR_DB = 20.0
MIN_SWEEP_COHERENCE = 0.45
MIN_FIT_R2 = 0.20

DAYTIME_START_HOUR = 9
DAYTIME_END_HOUR = 20
SWEEP_COMPLETION_MARGIN_SECS = int(math.ceil(STIMULUS_SECS)) + 15

_SAFE_BOARD_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_SAFE_REMOTE_DIR_RE = re.compile(r"^/tmp/quack-cal\.[A-Za-z0-9._-]{6,64}$")
_ALLOWED_SSH_OPT_KEYS = frozenset(
    {
        "userknownhostsfile",
        "stricthostkeychecking",
        "identityfile",
        "port",
        "connecttimeout",
        "identitiesonly",
        "proxyjump",
    }
)


def validate_board_name(board: str) -> str:
    """Enforce single-component board directory name under `os/boards/<board>/`."""
    if not isinstance(board, str):
        raise ValueError("board name must be a string")
    b = board.strip()
    if not b or b in (".", "..") or "/" in b or "\\" in b or not _SAFE_BOARD_NAME_RE.fullmatch(b):
        raise ValueError(f"unsafe --board name {board!r}: must match {_SAFE_BOARD_NAME_RE.pattern}")
    return b


def validate_ssh_target(target: str) -> str:
    """Reject empty, whitespace/control-char, or leading-dash SSH option-injection targets."""
    if not isinstance(target, str):
        raise ValueError("SSH target must be a string")
    t = target.strip()
    if not t or t.startswith("-") or any(c.isspace() or ord(c) < 32 for c in t):
        raise ValueError(f"unsafe --ssh target {target!r}")
    return t


def validate_ssh_opts(opts: list[str] | None) -> list[str]:
    """Validate repeatable `-o KEY=VALUE` options against a strict safe transport allowlist."""
    validated: list[str] = []
    for raw in opts or []:
        if not isinstance(raw, str) or "=" not in raw:
            raise ValueError(f"invalid --ssh-opt {raw!r}: expected KEY=VALUE")
        key, val = raw.split("=", 1)
        key = key.strip()
        val = val.strip()
        if key.lower() not in _ALLOWED_SSH_OPT_KEYS:
            raise ValueError(
                f"disallowed --ssh-opt key {key!r} (allowed: {sorted(_ALLOWED_SSH_OPT_KEYS)})"
            )
        if not val or val.startswith("-") or any(c in val for c in ("\n", "\r", "\x00")):
            raise ValueError(f"unsafe --ssh-opt value for {key!r}")
        validated.append(f"{key}={val}")
    return validated


def check_daytime_speaker_gate(
    *,
    allow_speaker_audio: bool,
    now_local: datetime | None = None,
    env: dict[str, str] | None = None,
    duration_margin_secs: int = SWEEP_COMPLETION_MARGIN_SECS,
) -> tuple[bool, str]:
    """Fail-closed daytime & 0 dB acoustic safety gate requiring the full sweep to finish before 20:00."""
    env_map = os.environ if env is None else env
    if str(env_map.get("QUACK_0DB_QA", "")).strip() == "1":
        return False, "blocked: QUACK_0DB_QA=1 forbids live speaker audio"
    if not allow_speaker_audio:
        return False, "blocked: live calibration requires explicit human --allow-speaker-audio"
    dt = datetime.now().astimezone() if now_local is None else now_local
    start_bound = dt.replace(hour=DAYTIME_START_HOUR, minute=0, second=0, microsecond=0)
    end_bound = dt.replace(hour=DAYTIME_END_HOUR, minute=0, second=0, microsecond=0)
    finish_dt = dt + timedelta(seconds=max(1, int(duration_margin_secs)))
    if dt < start_bound or finish_dt > end_bound:
        return (
            False,
            f"blocked: quiet-hours policy requires calibration (+{duration_margin_secs}s margin) to stay within "
            f"{DAYTIME_START_HOUR:02d}:00-{DAYTIME_END_HOUR:02d}:00 local time "
            f"(now {dt.strftime('%H:%M:%S')}, est finish {finish_dt.strftime('%H:%M:%S')})",
        )
    return True, f"allowed (human daytime {dt.strftime('%H:%M:%S')}, est finish {finish_dt.strftime('%H:%M:%S')})"


def _write_wav_f32_mono(path: Path, samples: Any, rate: int = SAMPLE_RATE) -> None:
    """Write a 32-bit IEEE float mono WAV using stdlib struct (no external WAV library needed)."""
    import numpy as np

    arr = np.asarray(samples, dtype="<f4").reshape(-1)
    data = arr.tobytes()
    n_bytes = len(data)
    # RIFF WAVE header for IEEE float (format code 3)
    fmt_chunk = struct.pack("<4sIHHIIHH", b"fmt ", 16, 3, 1, rate, rate * 4, 4, 32)
    fact_chunk = struct.pack("<4sII", b"fact", 4, len(arr))
    data_chunk = struct.pack("<4sI", b"data", n_bytes) + data
    riff = struct.pack("<4sI4s", b"RIFF", 4 + len(fmt_chunk) + len(fact_chunk) + len(data_chunk), b"WAVE")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(riff + fmt_chunk + fact_chunk + data_chunk)


def _read_wav_f32_channels(path: Path) -> tuple[Any, int]:
    """Read 16-bit PCM or 32-bit IEEE float WAV into shape (channels, samples) float32 array."""
    import numpy as np

    st = path.stat()
    if st.st_size < 44 or st.st_size > MAX_WAV_BYTES:
        raise ValueError(f"{path}: WAV size {st.st_size} outside [44, {MAX_WAV_BYTES}] bytes")
    raw = path.read_bytes()
    if len(raw) < 44 or raw[:4] != b"RIFF" or raw[8:12] != b"WAVE":
        raise ValueError(f"{path}: invalid RIFF/WAVE header")
    off = 12
    fmt_code = None
    channels = None
    rate = None
    bits = None
    pcm_bytes = None
    while off + 8 <= len(raw):
        cid = raw[off : off + 4]
        (csize,) = struct.unpack_from("<I", raw, off + 4)
        off += 8
        chunk = raw[off : off + csize]
        off += csize + (csize & 1)
        if cid == b"fmt " and len(chunk) >= 16:
            fmt_code, channels, rate, _byte_rate, _align, bits = struct.unpack_from("<HHIIHH", chunk, 0)
        elif cid == b"data":
            pcm_bytes = chunk
    if fmt_code is None or channels is None or rate is None or bits is None or pcm_bytes is None:
        raise ValueError(f"{path}: missing fmt or data chunk")
    if not (1 <= channels <= 8) or not (8_000 <= rate <= 192_000):
        raise ValueError(f"{path}: unsupported WAV format ch={channels} rate={rate}")
    if fmt_code == 3 and bits == 32:
        data = np.frombuffer(pcm_bytes, dtype="<f4").astype(np.float32)
    elif fmt_code == 1 and bits == 16:
        data = np.frombuffer(pcm_bytes, dtype="<i2").astype(np.float32) / 32768.0
    elif fmt_code == 1 and bits == 32:
        data = np.frombuffer(pcm_bytes, dtype="<i4").astype(np.float32) / 2147483648.0
    else:
        raise ValueError(f"{path}: unsupported WAV format={fmt_code} bits={bits}")
    n_frames = len(data) // channels
    if n_frames == 0:
        raise ValueError(f"{path}: empty audio")
    if not bool(np.all(np.isfinite(data))):
        raise ValueError(f"{path}: WAV contains non-finite samples")
    shaped = data[: n_frames * channels].reshape(n_frames, channels).T.copy()
    return shaped, int(rate)


def _write_wav_s16_stereo_48k(path: Path, mono_16k: Any) -> None:
    """Upsample 16 kHz mono float32 stimulus cleanly to 48 kHz interleaved stereo S16_LE WAV."""
    import numpy as np

    x = np.asarray(mono_16k, dtype=np.float64)
    n = len(x)
    # Zero-stuff 3x and filter with ideal windowed-sinc lowpass (fc = 7.5 kHz @ 48 kHz) via FFT
    n_up = n * 3
    xf = np.fft.rfft(x)
    yf = np.zeros(n_up // 2 + 1, dtype=np.complex128)
    yf[: len(xf)] = xf * 3.0
    up = np.fft.irfft(yf, n=n_up)
    pcm = np.rint(np.clip(up, -0.999, 0.999) * 32767.0).astype("<i2")
    stereo = np.repeat(pcm[:, None], 2, axis=1).reshape(-1)
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as wf:
        wf.setparams((2, 2, PLAYBACK_RATE, n_up, "NONE", "not compressed"))
        wf.writeframes(stereo.tobytes())


def generate_calibration_stimulus(seed: int = 20261227) -> tuple[Any, dict[str, Any]]:
    """Generate the deterministic 30.0 s calibration stimulus at 16 kHz mono float32.

    Layout:
      0.00- 1.00 s: digital silence (ambient room/DMIC noise floor capture)
      1.00-11.00 s: Farina exponential log-sine sweep (80 -> 7600 Hz @ 35% amplitude)
     11.00-11.75 s: reverb tail silence
     11.75-18.50 s: pink noise bursts @ 35%, 65%, 85% (2.0 s each, 0.25 s gaps)
     18.50-21.75 s: 1 kHz harmonic probe @ 35%, 65%, 85% (0.8 s each, 0.25 s gaps)
     21.75-29.50 s: broadband music snippet @ 35%, 65%, 85% (2.25 s each, 0.25 s gaps)
     29.50-30.00 s: trailing silence
    """
    import numpy as np

    rng = np.random.default_rng(seed)
    sig = np.zeros(STIMULUS_SAMPLES, dtype=np.float32)

    # 1. Farina exponential log-sine sweep (1.0 .. 11.0 s)
    n_sw = int(SWEEP_DUR_S * SAMPLE_RATE)
    t_sw = np.arange(n_sw, dtype=np.float64) / SAMPLE_RATE
    k_rate = SWEEP_DUR_S / math.log(SWEEP_F2_HZ / SWEEP_F1_HZ)
    phase = 2.0 * math.pi * SWEEP_F1_HZ * k_rate * (np.exp(t_sw / k_rate) - 1.0)
    sweep = np.sin(phase)
    fade = int(0.02 * SAMPLE_RATE)
    win_in = 0.5 * (1.0 - np.cos(math.pi * np.arange(fade) / fade))
    win_out = 0.5 * (1.0 + np.cos(math.pi * np.arange(fade) / fade))
    sweep[:fade] *= win_in
    sweep[-fade:] *= win_out
    sw_lo = int(SWEEP_START_S * SAMPLE_RATE)
    sig[sw_lo : sw_lo + n_sw] = (sweep * SWEEP_AMP).astype(np.float32)

    # 2. Pink noise bursts at 35%, 65%, 85% peak amplitude
    pink_segs: list[dict[str, Any]] = []
    cursor = int(11.75 * SAMPLE_RATE)
    pink_len = int(2.0 * SAMPLE_RATE)
    gap_len = int(0.25 * SAMPLE_RATE)
    for pct in VOLUME_LEVELS_PCT:
        w = rng.standard_normal(pink_len)
        freqs = np.fft.rfftfreq(pink_len, d=1.0 / SAMPLE_RATE)
        shaping = np.where((freqs >= 100.0) & (freqs <= 7200.0), 1.0 / np.maximum(freqs, 100.0) ** 0.5, 0.0)
        pink = np.fft.irfft(np.fft.rfft(w) * shaping, n=pink_len)
        pink /= max(float(np.max(np.abs(pink))), 1e-9)
        amp = pct / 100.0
        seg = (pink * amp).astype(np.float32)
        seg[:320] *= np.linspace(0.0, 1.0, 320, dtype=np.float32)
        seg[-320:] *= np.linspace(1.0, 0.0, 320, dtype=np.float32)
        sig[cursor : cursor + pink_len] = seg
        pink_segs.append({"pct": pct, "start": cursor, "end": cursor + pink_len})
        cursor += pink_len + gap_len

    # 3. 1 kHz harmonic distortion probes at 35%, 65%, 85%
    tone_segs: list[dict[str, Any]] = []
    tone_len = int(0.8 * SAMPLE_RATE)
    t_tone = np.arange(tone_len, dtype=np.float64) / SAMPLE_RATE
    for pct in VOLUME_LEVELS_PCT:
        amp = pct / 100.0
        tone = (amp * np.sin(2.0 * math.pi * 1000.0 * t_tone)).astype(np.float32)
        tone[:320] *= np.linspace(0.0, 1.0, 320, dtype=np.float32)
        tone[-320:] *= np.linspace(1.0, 0.0, 320, dtype=np.float32)
        sig[cursor : cursor + tone_len] = tone
        tone_segs.append({"pct": pct, "start": cursor, "end": cursor + tone_len})
        cursor += tone_len + gap_len

    # 4. Broadband music snippet (chords + brushed acoustic percussion) at 35%, 65%, 85%
    music_segs: list[dict[str, Any]] = []
    music_len = int(2.25 * SAMPLE_RATE)
    t_m = np.arange(music_len, dtype=np.float64) / SAMPLE_RATE
    chords = (
        (110.0, 220.0, 261.63, 329.63, 493.88, 659.25),
        (146.83, 220.0, 293.66, 349.23, 523.25, 659.25),
        (130.81, 196.0, 261.63, 329.63, 493.88, 783.99),
    )
    for idx_m, pct in enumerate(VOLUME_LEVELS_PCT):
        mus = np.zeros(music_len, dtype=np.float64)
        for f_hz in chords[idx_m % len(chords)]:
            mus += np.sin(2.0 * math.pi * f_hz * t_m)
        brush = rng.standard_normal(music_len)
        bf = np.fft.rfftfreq(music_len, d=1.0 / SAMPLE_RATE)
        bshape = np.where((bf >= 200.0) & (bf <= 6000.0), 1.0, 0.0)
        brush = np.fft.irfft(np.fft.rfft(brush) * bshape, n=music_len)
        brush /= max(float(np.std(brush)), 1e-9)
        beat_env = 0.25 + 0.75 * np.exp(-((t_m * 2.0) % 1.0) * 10.0)
        mus = mus / max(float(np.max(np.abs(mus))), 1e-9) * 0.65 + brush * beat_env * 0.28
        mus /= max(float(np.max(np.abs(mus))), 1e-9)
        amp = pct / 100.0
        seg = (mus * amp).astype(np.float32)
        seg[:320] *= np.linspace(0.0, 1.0, 320, dtype=np.float32)
        seg[-320:] *= np.linspace(1.0, 0.0, 320, dtype=np.float32)
        end_pos = min(STIMULUS_SAMPLES, cursor + music_len)
        sig[cursor:end_pos] = seg[: end_pos - cursor]
        music_segs.append({"pct": pct, "start": cursor, "end": end_pos})
        cursor += music_len + gap_len

    layout = {
        "sample_rate": SAMPLE_RATE,
        "duration_s": STIMULUS_SECS,
        "quiet": {"start": int(0.1 * SAMPLE_RATE), "end": int(0.9 * SAMPLE_RATE)},
        "sweep": {
            "start": sw_lo,
            "end": sw_lo + n_sw,
            "tail_end": sw_lo + n_sw + int(0.75 * SAMPLE_RATE),
            "f1_hz": SWEEP_F1_HZ,
            "f2_hz": SWEEP_F2_HZ,
            "amp": SWEEP_AMP,
            "k_rate": k_rate,
        },
        "pink": pink_segs,
        "tones": tone_segs,
        "music": music_segs,
    }
    return sig, layout


def _fft_convolve_same_len(x: Any, h: Any, out_len: int) -> Any:
    import numpy as np

    n_conv = len(x) + len(h) - 1
    n_fft = 1 << (n_conv - 1).bit_length()
    y = np.fft.irfft(np.fft.rfft(x, n=n_fft) * np.fft.rfft(h, n=n_fft), n=n_fft)
    return y[:out_len]


def _deconvolve_farina(
    y_sweep_window: Any,
    x_sweep: Any,
    *,
    k_rate: float,
    htf_samples: int = HTF_OUTPUT_SAMPLES,
) -> tuple[Any, int, float, dict[str, float]]:
    """Kirkeby-regularized Farina exponential sine-sweep deconvolution with strict SNR & coherence gates.

    Harmonic distortion from speaker nonlinearity maps strictly to negative circular lags
    (`n_fft - L * ln(k)`), keeping the causal linear impulse response at `[0 .. htf_samples)`
    uncontaminated while achieving flat in-band frequency response across `[30 .. 7850] Hz`.
    """
    import numpy as np

    _ = k_rate  # Kept in signature for caller provenance
    x_sw = np.asarray(x_sweep, dtype=np.float64)
    y_sw = np.asarray(y_sweep_window, dtype=np.float64)
    if len(y_sw) < len(x_sw) or not bool(np.all(np.isfinite(x_sw))) or not bool(np.all(np.isfinite(y_sw))):
        raise ValueError("captured sweep window is truncated or contains non-finite samples")
    n_conv = len(y_sw) + len(x_sw) - 1
    n_fft = 1 << (n_conv - 1).bit_length()
    x_f = np.fft.rfft(x_sw, n=n_fft)
    y_f = np.fft.rfft(y_sw, n=n_fft)

    freqs = np.fft.rfftfreq(n_fft, d=1.0 / SAMPLE_RATE)
    in_band = (freqs >= SWEEP_F1_HZ * 1.15) & (freqs <= SWEEP_F2_HZ * 0.985)
    p_max = float(np.max(np.abs(x_f) ** 2))
    if p_max <= 1e-12:
        raise ValueError("degenerate sweep spectrum")
    reg = np.where(in_band, 1e-8 * p_max, 1e-1 * p_max)
    ir_full = np.fft.irfft((y_f * np.conj(x_f)) / (np.abs(x_f) ** 2 + reg), n=n_fft)
    if not bool(np.all(np.isfinite(ir_full))):
        raise ValueError("deconvolved impulse response contains non-finite samples")

    # Search causal bulk delay range [0 .. MAX_DELAY_MS] samples.
    max_delay_samp = (MAX_DELAY_MS * SAMPLE_RATE) // 1000
    search_end = min(len(ir_full), max_delay_samp + 1)
    causal = ir_full[:search_end]
    abs_causal = np.abs(causal)
    peak_rel = int(np.argmax(abs_causal))
    peak_val = float(abs_causal[peak_rel])
    if peak_val <= 1e-9:
        raise ValueError("captured sweep contains no detectable acoustic coupling")

    # Guard against a slightly louder early reflection beating the direct arrival.
    earliest_direct = peak_rel
    lookback = min(peak_rel, int(0.025 * SAMPLE_RATE))
    if lookback > 2:
        pre = abs_causal[peak_rel - lookback : peak_rel]
        hits = np.flatnonzero(pre >= 0.45 * peak_val)
        if len(hits) > 0:
            earliest_direct = (peak_rel - lookback) + int(hits[0])

    delay_samples = int(earliest_direct)
    end_idx = min(len(ir_full), delay_samples + htf_samples)
    h_eq = np.zeros(htf_samples, dtype=np.float64)
    h_eq[: end_idx - delay_samples] = ir_full[delay_samples:end_idx]

    energy = float(np.sum(h_eq * h_eq))
    if not math.isfinite(energy) or energy <= 1e-12:
        raise ValueError("deconvolved HTF has zero energy")
    linear_gain = math.sqrt(energy)
    h_unit = (h_eq / linear_gain).astype(np.float32)

    # Quality Gate 1: impulse peak-to-noise-floor SNR (rejects pure random noise / disconnected mic).
    noise_lo = min(len(ir_full), delay_samples + htf_samples + 1600)
    noise_hi = min(len(ir_full), noise_lo + 16000)
    if noise_hi - noise_lo >= 1024:
        noise_med = float(np.median(np.abs(ir_full[noise_lo:noise_hi])))
    else:
        noise_med = float(np.median(abs_causal))
    peak_snr_db = float(20.0 * math.log10(peak_val / max(noise_med * 1.4826, 1e-12)))
    if not math.isfinite(peak_snr_db) or peak_snr_db < MIN_SWEEP_PEAK_SNR_DB:
        raise ValueError(
            f"sweep deconvolution SNR too low ({peak_snr_db:.1f} dB < {MIN_SWEEP_PEAK_SNR_DB:.1f} dB)"
        )

    # Quality Gate 2: reconstructed sweep coherence against the captured sweep window.
    y_hat = _fft_convolve_same_len(x_sw, h_eq, len(x_sw))
    seg_hi = min(len(y_sw), delay_samples + len(x_sw))
    seg_len = seg_hi - delay_samples
    if seg_len < int(0.8 * len(x_sw)):
        raise ValueError("captured sweep ended before acoustic propagation delay")
    obs = y_sw[delay_samples:seg_hi]
    pred = y_hat[:seg_len]
    denom = float(np.linalg.norm(obs) * np.linalg.norm(pred))
    sweep_coherence = float(np.dot(obs, pred) / denom) if denom > 1e-12 else 0.0
    if not math.isfinite(sweep_coherence) or sweep_coherence < MIN_SWEEP_COHERENCE:
        raise ValueError(
            f"sweep reconstruction coherence too low ({sweep_coherence:.3f} < {MIN_SWEEP_COHERENCE:.2f})"
        )

    return h_unit, delay_samples, linear_gain, {
        "peak_snr_db": round(peak_snr_db, 2),
        "sweep_coherence": round(sweep_coherence, 4),
    }


def _estimate_rt60_and_drr(h_unit: Any) -> tuple[int, float]:
    """Estimate RT60 (ms, Schroeder T20 fit) and Direct-to-Reverberant Ratio (dB)."""
    import numpy as np

    h2 = np.asarray(h_unit, dtype=np.float64) ** 2
    total = float(np.sum(h2))
    if total <= 1e-15:
        return 0, 40.0

    # Direct arrival vs reflections split at 1.5 ms (24 samples, before ~2.2 ms tabletop bounce).
    direct_n = min(len(h2), 24)
    e_direct = float(np.sum(h2[:direct_n]))
    e_reverb = float(np.sum(h2[direct_n:]))
    if e_reverb <= 1e-12:
        return 0, 40.0
    drr_db = float(10.0 * math.log10(max(e_direct, 1e-15) / e_reverb))
    drr_db = max(-20.0, min(40.0, drr_db))

    # Schroeder backward energy decay curve (EDC) in dB.
    edc = np.cumsum(h2[::-1])[::-1]
    edc_db = 10.0 * np.log10(np.maximum(edc / max(edc[0], 1e-15), 1e-12))
    # Fit T20 (-5 dB .. -25 dB) or T15 (-5 dB .. -20 dB) if noise floor rises early.
    idx = np.flatnonzero((edc_db <= -5.0) & (edc_db >= -25.0))
    if len(idx) < 16:
        idx = np.flatnonzero((edc_db <= -3.0) & (edc_db >= -18.0))
    if len(idx) < 8:
        return 0, round(drr_db, 2)
    t_s = idx.astype(np.float64) / SAMPLE_RATE
    y_db = edc_db[idx]
    slope, _intercept = np.polyfit(t_s, y_db, 1)
    if slope >= -1e-3:
        return 0, round(drr_db, 2)
    rt60_ms = int(round((-60.0 / slope) * 1000.0))
    rt60_ms = max(0, min(2000, rt60_ms))
    return rt60_ms, round(drr_db, 2)


def _estimate_nonlinearity_and_coupling(
    stim: Any,
    capture_ch0: Any,
    h_unit: Any,
    delay_samples: int,
    layout: dict[str, Any],
) -> tuple[float, float, dict[str, float]]:
    """Recover soft-clipping `nonlinear_drive` and linear `coupling_gain` via joint least squares.

    Minimizes `||y - conv(g * tanh(d * x(n - D)) / tanh(d), h_unit)||_2^2` across the 35%/65%/85%
    pink noise + music snippet windows via coarse grid + golden-section search.
    """
    import numpy as np

    n = min(len(stim), len(capture_ch0))
    x = stim[:n].astype(np.float64)
    y = capture_ch0[:n].astype(np.float64)
    h = np.asarray(h_unit, dtype=np.float64)

    # Shift stimulus by exact recovered bulk delay so alignment matches VirtualAcousticRoom.
    x_del = np.zeros(n, dtype=np.float64)
    if delay_samples < n:
        x_del[delay_samples:] = x[: n - delay_samples]

    # Evaluate residual strictly over steady-state 35%/65%/85% pink + music + tone segments.
    mask = np.zeros(n, dtype=bool)
    settle = int(0.35 * SAMPLE_RATE)
    for seg_group in ("pink", "tones", "music"):
        for seg in layout[seg_group]:
            lo = min(n, seg["start"] + delay_samples + settle)
            hi = min(n, seg["end"] + delay_samples - 320)
            if hi > lo + 160:
                mask[lo:hi] = True
    y_m = y[mask]
    if len(y_m) < 1000:
        raise ValueError("insufficient steady-state calibration samples for nonlinear fit")

    def eval_drive(drive: float) -> tuple[float, float]:
        if drive <= 1e-4:
            u = x_del
        else:
            u = np.tanh(drive * x_del) / math.tanh(drive)
        z = _fft_convolve_same_len(u, h, n)
        z_m = z[mask]
        denom = float(np.dot(z_m, z_m))
        if denom <= 1e-12:
            return float("inf"), 0.0
        g_opt = max(1e-6, float(np.dot(y_m, z_m)) / denom)
        err = y_m - g_opt * z_m
        mse = float(np.dot(err, err)) / len(y_m)
        return mse, g_opt

    # 1. Coarse grid over [0.0 .. 4.5]
    grid = [0.0, 0.25, 0.5, 0.8, 1.1, 1.4, 1.7, 2.0, 2.4, 2.8, 3.3, 3.9, 4.5]
    scored = [(eval_drive(d), d) for d in grid]
    best_idx = min(range(len(scored)), key=lambda i: scored[i][0][0])
    lo_d = grid[max(0, best_idx - 1)]
    hi_d = grid[min(len(grid) - 1, best_idx + 1)]

    # 2. Golden-section refinement to < 1e-3 drive precision
    phi = (math.sqrt(5.0) - 1.0) / 2.0
    a, b = lo_d, hi_d
    c = b - phi * (b - a)
    d = a + phi * (b - a)
    fc, _ = eval_drive(c)
    fd, _ = eval_drive(d)
    for _ in range(18):
        if fc < fd:
            b, d, fd = d, c, fc
            c = b - phi * (b - a)
            fc, _ = eval_drive(c)
        else:
            a, c, fc = c, d, fd
            d = a + phi * (b - a)
            fd, _ = eval_drive(d)
    best_d = 0.5 * (a + b)
    mse_best, g_best = eval_drive(best_d)
    mse_zero, g_zero = eval_drive(0.0)
    # Snap negligible numerical drive cleanly to 0.0 when linear fit is within 0.5% MSE.
    if best_d < 0.05 or mse_zero <= mse_best * 1.005:
        best_d = 0.0
        g_best = g_zero
        mse_final = mse_zero
    else:
        mse_final = mse_best
    var_y = float(np.dot(y_m, y_m)) / len(y_m)
    fit_r2 = 1.0 - (mse_final / max(var_y, 1e-15))
    if not (math.isfinite(g_best) and g_best > 1e-5 and math.isfinite(fit_r2) and fit_r2 >= MIN_FIT_R2):
        raise ValueError(
            f"nonlinear/coupling fit quality too low (r2={fit_r2:.3f} < {MIN_FIT_R2:.2f}, g={g_best:.6f})"
        )

    # 3. Equalized odd-harmonic THD (3 kHz + 5 kHz vs 1 kHz) per volume level on 1 kHz probes.
    h_spec = np.abs(np.fft.rfft(h, n=SAMPLE_RATE))
    h1 = max(float(h_spec[1000]), 1e-6)
    h3 = max(float(h_spec[3000]), 1e-6)
    h5 = max(float(h_spec[5000]), 1e-6)
    thd_by_vol: dict[str, float] = {}
    for seg in layout["tones"]:
        lo = min(n, seg["start"] + delay_samples + int(0.15 * SAMPLE_RATE))
        hi = min(n, lo + 8000)  # 0.5 s = exact integer cycles of 1/3/5 kHz
        if hi - lo < 1600:
            continue
        seg_y = y[lo:hi]
        m_len = (len(seg_y) // 160) * 160
        seg_y = seg_y[:m_len]
        spec = np.abs(np.fft.rfft(seg_y))
        bin_1k = m_len // 16
        f1_a = float(spec[bin_1k]) / h1
        f3_a = float(spec[3 * bin_1k]) / h3 if 3 * bin_1k < len(spec) else 0.0
        f5_a = float(spec[5 * bin_1k]) / h5 if 5 * bin_1k < len(spec) else 0.0
        thd = 100.0 * math.hypot(f3_a, f5_a) / max(f1_a, 1e-9)
        thd_by_vol[str(seg["pct"])] = round(thd, 2)

    return float(best_d), float(g_best), thd_by_vol, round(float(fit_r2), 4)


def _resample_bandlimited(samples: Any, src_rate: int, dst_rate: int) -> Any:
    """Anti-aliased FFT bandlimited resampler for 1-D float arrays (zero aliasing on decimation)."""
    import numpy as np

    x = np.asarray(samples, dtype=np.float64).reshape(-1)
    n_in = len(x)
    if src_rate == dst_rate or n_in == 0:
        return x.astype(np.float32)
    n_out = max(1, int(round(n_in * dst_rate / src_rate)))
    xf = np.fft.rfft(x)
    yf = np.zeros(n_out // 2 + 1, dtype=np.complex128)
    k_copy = min(len(xf), len(yf))
    # Gentle 4% raised-cosine rolloff near target Nyquist to prevent Gibbs ringing on truncation.
    taper = np.ones(k_copy, dtype=np.float64)
    roll = max(4, int(round(0.04 * k_copy)))
    if k_copy > roll:
        t = np.linspace(0.0, math.pi, roll, dtype=np.float64)
        taper[k_copy - roll :] = 0.5 * (1.0 + np.cos(t))
    yf[:k_copy] = xf[:k_copy] * taper * (n_out / n_in)
    return np.fft.irfft(yf, n=n_out).astype(np.float32)


def analyze_capture(
    capture_channels: Any,
    capture_rate: int,
    stimulus: Any,
    layout: dict[str, Any],
    *,
    board: str,
    existing_profile: dict[str, Any] | None = None,
    launch_offset_ms: float = 0.0,
) -> dict[str, Any]:
    """Deconvolve HTF and estimate full BoardAcousticProfile metrics from a raw pre-AEC capture."""
    import numpy as np

    board = validate_board_name(board)
    cap_arr = np.asarray(capture_channels, dtype=np.float32)
    if cap_arr.ndim != 2 or cap_arr.shape[0] < 1 or cap_arr.shape[0] > 8 or cap_arr.shape[1] < SAMPLE_RATE:
        raise ValueError(f"invalid capture shape {cap_arr.shape}")
    if not bool(np.all(np.isfinite(cap_arr))):
        raise ValueError("capture contains non-finite (NaN/Inf) samples")
    if not (8_000 <= int(capture_rate) <= 192_000):
        raise ValueError(f"invalid capture_rate {capture_rate}")
    if not math.isfinite(float(launch_offset_ms)) or float(launch_offset_ms) < 0.0 or float(launch_offset_ms) > 5_000.0:
        raise ValueError(f"invalid launch_offset_ms {launch_offset_ms}")

    if capture_rate != SAMPLE_RATE:
        cap_arr = np.stack(
            [_resample_bandlimited(ch, capture_rate, SAMPLE_RATE) for ch in cap_arr],
            axis=0,
        ).astype(np.float32)
        if not bool(np.all(np.isfinite(cap_arr))):
            raise ValueError("resampled capture contains non-finite samples")

    ch0 = cap_arr[0].astype(np.float64)
    n_ch = cap_arr.shape[0]

    # 1. Ambient room / DMIC noise floor from quiet prefix (0.1 .. 0.9 s)
    q_lo, q_hi = layout["quiet"]["start"], min(len(ch0), layout["quiet"]["end"])
    q_rms = float(np.sqrt(np.mean(ch0[q_lo:q_hi] ** 2))) if q_hi > q_lo else 1e-6
    noise_dbfs = round(max(-120.0, min(-10.0, 20.0 * math.log10(max(q_rms, 1e-6)))), 2)

    # 2. Deconvolve linear HTF & bulk delay on channel 0 from 35% Farina sweep
    # Stop strictly before pink[0] begins so zero pink-noise energy leaks into the sweep window.
    sw = layout["sweep"]
    x_sw = stimulus[sw["start"] : sw["end"]]
    launch_pad = int(round(max(0.0, launch_offset_ms) * SAMPLE_RATE / 1000.0))
    y_sw_end = min(len(ch0), layout["pink"][0]["start"] + launch_pad)
    y_sw0 = ch0[sw["start"] : y_sw_end]
    h_unit, delay_samples, _lin_gain0, ch0_q = _deconvolve_farina(
        y_sw0, x_sw, k_rate=sw["k_rate"], htf_samples=HTF_OUTPUT_SAMPLES
    )
    raw_delay_ms = (delay_samples * 1000.0) / SAMPLE_RATE
    bulk_delay_ms = round(max(0.0, raw_delay_ms - max(0.0, launch_offset_ms)), 2)
    bulk_delay_ms_int = int(round(bulk_delay_ms))
    if bulk_delay_ms_int > MAX_DELAY_MS:
        raise ValueError(f"estimated bulk_delay_ms {bulk_delay_ms_int} exceeds MAX_DELAY_MS={MAX_DELAY_MS}")

    # 3. Joint nonlinear soft-clipping drive + exact coupling gain across 35%/65%/85%
    nonlinear_drive, coupling_gain, thd_by_vol, fit_r2 = _estimate_nonlinearity_and_coupling(
        stimulus, ch0, h_unit, delay_samples, layout
    )
    coupling_db = round(20.0 * math.log10(max(coupling_gain, 1e-6)), 2)
    if not (-45.0 <= coupling_db <= 0.0) or not (0.0 <= nonlinear_drive <= 10.0):
        raise ValueError(
            f"estimated parameters out of physical bounds: coupling_db={coupling_db}, drive={nonlinear_drive}"
        )

    # 4. RT60 and DRR from deconvolved HTF
    rt60_ms, drr_db = _estimate_rt60_and_drr(h_unit)

    # 5. Per-channel asymmetric speaker coupling (fail closed on 2-ch capture if ch1 fails quality gates)
    speaker_channels: list[dict[str, Any]] = [
        {"mic_channel": 0, "coupling_db": coupling_db, "extra_delay_samples": 0.0}
    ]
    ch1_q: dict[str, float] | None = None
    if n_ch >= 2:
        ch1 = cap_arr[1].astype(np.float64)
        y_sw1 = ch1[sw["start"] : y_sw_end]
        _h1, delay1, lin_gain1, ch1_q = _deconvolve_farina(
            y_sw1, x_sw, k_rate=sw["k_rate"], htf_samples=HTF_OUTPUT_SAMPLES
        )
        rel_db = 20.0 * math.log10(max(lin_gain1, 1e-6) / max(_lin_gain0, 1e-6))
        extra_delay = float(delay1 - delay_samples)
        if not math.isfinite(rel_db) or abs(rel_db) > 25.0 or abs(extra_delay) > 160.0:
            raise ValueError(
                f"channel 1 calibration out of physical bounds: rel_db={rel_db:.2f}, extra_delay={extra_delay:.1f}"
            )
        speaker_channels.append(
            {
                "mic_channel": 1,
                "coupling_db": round(coupling_db + rel_db, 2),
                "extra_delay_samples": round(extra_delay, 2),
            }
        )

    base = dict(existing_profile) if isinstance(existing_profile, dict) else {}
    presets = dict(base.get("presets") or {})
    default_preset = str(base.get("default_preset") or "living_room_75pct")
    measured_preset = {
        "coupling_db": coupling_db,
        "nonlinear_drive": round(nonlinear_drive, 4),
        "delay_ms": bulk_delay_ms_int,
        "rt60_ms": rt60_ms,
        "direct_to_reverb_db": drr_db,
        "noise_dbfs": noise_dbfs,
        "seed": 89426611161973,
        "htf_wav": "htf.wav",
    }
    if default_preset not in presets:
        presets[default_preset] = dict(measured_preset)
    else:
        updated_default = dict(presets[default_preset])
        updated_default["rt60_ms"] = rt60_ms
        updated_default["direct_to_reverb_db"] = drr_db
        updated_default["htf_wav"] = "htf.wav"
        presets[default_preset] = updated_default
    presets["measured_sweep"] = measured_preset

    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    profile = {
        "schema_version": 1,
        "board": board,
        "description": base.get("description") or f"Calibrated acoustic profile for {board}",
        "calibration_status": "measured",
        "sample_rate_hz": SAMPLE_RATE,
        "mic_channels": int(n_ch),
        "mic_spacing_m": float(base.get("mic_spacing_m", 0.14)),
        "speed_of_sound_mps": float(base.get("speed_of_sound_mps", 343.0)),
        "default_preset": default_preset,
        "speaker_channels": speaker_channels,
        "presets": presets,
        "measured": {
            "htf_wav": "htf.wav",
            "measured_at_utc": now_iso,
            "volume_levels_pct": list(VOLUME_LEVELS_PCT),
            "bulk_delay_ms": bulk_delay_ms_int,
            "coupling_db": coupling_db,
            "nonlinear_drive": round(nonlinear_drive, 4),
            "thd_pct_by_volume": thd_by_vol,
            "rt60_ms": rt60_ms,
            "direct_to_reverb_db": drr_db,
            "noise_dbfs": noise_dbfs,
        },
    }
    return {
        "profile": profile,
        "htf": h_unit,
        "diagnostics": {
            "delay_samples": delay_samples,
            "bulk_delay_ms_exact": bulk_delay_ms,
            "coupling_gain": round(coupling_gain, 6),
            "coupling_db": coupling_db,
            "nonlinear_drive": round(nonlinear_drive, 4),
            "thd_pct_by_volume": thd_by_vol,
            "rt60_ms": rt60_ms,
            "direct_to_reverb_db": drr_db,
            "noise_dbfs": noise_dbfs,
            "mic_channels": int(n_ch),
            "fit_r2": fit_r2,
            "ch0_quality": ch0_q,
            "ch1_quality": ch1_q,
        },
    }


def _atomic_write_calibration(board_dir: Path, profile: dict[str, Any], htf: Any) -> tuple[Path, Path]:
    """Validate and atomically commit `htf.wav` and `acoustic-profile.json` via staged temp files."""
    import numpy as np

    h_arr = np.asarray(htf, dtype=np.float32).reshape(-1)
    if len(h_arr) != HTF_OUTPUT_SAMPLES or not bool(np.all(np.isfinite(h_arr))):
        raise ValueError("staged HTF is non-finite or wrong length")
    norm = float(np.linalg.norm(h_arr.astype(np.float64)))
    if not math.isfinite(norm) or abs(norm - 1.0) > 1e-3:
        raise ValueError(f"staged HTF failed unit-energy check (norm={norm})")

    serialized = json.dumps(profile, indent=2, allow_nan=False) + "\n"
    parsed = json.loads(serialized)
    if parsed.get("calibration_status") != "measured" or int(parsed.get("schema_version", 0)) != 1:
        raise ValueError("staged profile failed schema validation")

    board_dir.mkdir(parents=True, exist_ok=True)
    htf_path = board_dir / "htf.wav"
    profile_path = board_dir / "acoustic-profile.json"
    pid = os.getpid()
    htf_tmp = board_dir / f".htf.wav.tmp.{pid}"
    prof_tmp = board_dir / f".acoustic-profile.json.tmp.{pid}"
    try:
        _write_wav_f32_mono(htf_tmp, h_arr, SAMPLE_RATE)
        loaded_ch, loaded_sr = _read_wav_f32_channels(htf_tmp)
        if loaded_sr != SAMPLE_RATE or loaded_ch.shape != (1, HTF_OUTPUT_SAMPLES):
            raise ValueError("staged htf.wav failed read-back verification")
        prof_tmp.write_text(serialized, encoding="utf-8")
        os.replace(htf_tmp, htf_path)
        os.replace(prof_tmp, profile_path)
    except Exception:
        htf_tmp.unlink(missing_ok=True)
        prof_tmp.unlink(missing_ok=True)
        raise
    return profile_path, htf_path


def build_remote_calibration_script(
    *,
    remote_dir: str,
    playback_device: str,
    capture_device: str,
    mic_channels: int,
    cap_rate: int,
    rec_secs: int,
) -> str:
    """Build hardened remote SSH calibration script with trap-before-stop, PID reap, and restart error propagation."""
    if not _SAFE_REMOTE_DIR_RE.fullmatch(remote_dir):
        raise ValueError(f"unsafe remote temp dir: {remote_dir!r}")
    r_dir = shlex.quote(remote_dir)
    r_stim = shlex.quote(f"{remote_dir}/stim.wav")
    r_cap = shlex.quote(f"{remote_dir}/cap.wav")
    return (
        f"set -e; "
        f"WAS_ACTIVE=0; REC_PID=''; "
        f"cleanup() {{ "
        f"rc=$?; "
        f"if [ -n \"$REC_PID\" ]; then kill \"$REC_PID\" 2>/dev/null || true; wait \"$REC_PID\" 2>/dev/null || true; fi; "
        f"rm -rf {r_dir}; "
        f"if [ \"$WAS_ACTIVE\" = 1 ]; then systemctl start quack || rc=$?; fi; "
        f"return $rc; "
        f"}}; "
        f"trap cleanup EXIT INT TERM; "
        f"if systemctl is-active --quiet quack 2>/dev/null; then WAS_ACTIVE=1; systemctl stop quack; sleep 0.5; fi; "
        f"CAP_RATE={int(cap_rate)}; "
        f"if ! arecord -q -D {shlex.quote(capture_device)} -f S16_LE -r $CAP_RATE -c {int(mic_channels)} -d 1 /dev/null 2>/dev/null; then "
        f"CAP_RATE={SAMPLE_RATE}; fi; "
        f"echo \"QUACK_CAL_CAPTURE_RATE=$CAP_RATE\" >&2; "
        f"T_REC=$(date +%s%N 2>/dev/null || echo 0); "
        f"arecord -q -D {shlex.quote(capture_device)} -f S16_LE -r $CAP_RATE -c {int(mic_channels)} "
        f"-d {int(rec_secs)} {r_cap} & REC_PID=$!; "
        f"sleep 0.15; "
        f"T_PLAY=$(date +%s%N 2>/dev/null || echo 0); "
        f"if [ \"$T_REC\" -gt 0 ] && [ \"$T_PLAY\" -gt \"$T_REC\" ]; then "
        f"echo \"QUACK_CAL_LAUNCH_OFFSET_NS=$((T_PLAY - T_REC))\" >&2; fi; "
        f"aplay -q -D {shlex.quote(playback_device)} {r_stim}; "
        f"wait \"$REC_PID\"; REC_PID=''; "
        f"cat {r_cap}"
    )


def _simulate_virtual_room_python(
    far_16k: Any,
    *,
    htf_unit: Any,
    delay_samples: int,
    coupling_db: float,
    nonlinear_drive: float,
    noise_dbfs: float,
    seed: int = 12345,
) -> Any:
    """Bit-faithful Python forward model of `VirtualAcousticRoom` for 0 dB self-test."""
    import numpy as np

    n = len(far_16k)
    x = np.asarray(far_16k, dtype=np.float64)
    g = 10.0 ** (coupling_db / 20.0)
    if nonlinear_drive > 1e-4:
        u = g * np.tanh(nonlinear_drive * x) / math.tanh(nonlinear_drive)
    else:
        u = g * x
    u_del = np.zeros(n, dtype=np.float64)
    if delay_samples < n:
        u_del[delay_samples:] = u[: n - delay_samples]
    echo = _fft_convolve_same_len(u_del, np.asarray(htf_unit, dtype=np.float64), n)
    if noise_dbfs > -119.0:
        rng = np.random.default_rng(seed)
        noise_rms = 10.0 ** (noise_dbfs / 20.0)
        noise = rng.standard_normal(n) * noise_rms
    else:
        noise = 0.0
    return np.clip(echo + noise, -0.999, 0.999).astype(np.float32)


def run_live_ssh_calibration(args: argparse.Namespace) -> dict[str, Any]:
    """Run the 30-second daytime ALSA sweep over SSH on a Quack board and write profile + htf.wav."""
    board = validate_board_name(args.board)
    ssh_target = validate_ssh_target(args.ssh)
    safe_opts = validate_ssh_opts(getattr(args, "ssh_opt", None))
    ok, reason = check_daytime_speaker_gate(allow_speaker_audio=args.allow_speaker_audio)
    if not ok:
        raise PermissionError(reason)

    stim, layout = generate_calibration_stimulus()
    boards_root = (REPO_ROOT / "os" / "boards").resolve()
    board_dir = (boards_root / board).resolve()
    if board_dir.parent != boards_root:
        raise ValueError(f"board path escaped os/boards: {board_dir}")
    profile_path = board_dir / "acoustic-profile.json"
    existing = json.loads(profile_path.read_text(encoding="utf-8")) if profile_path.is_file() else None

    with tempfile.TemporaryDirectory(prefix="quack-cal-") as td:
        tmp = Path(td)
        stim_wav = tmp / "stim-48k.wav"
        cap_wav = tmp / "cap-16k-2ch.wav"
        _write_wav_s16_stereo_48k(stim_wav, stim)

        ssh_opts: list[str] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]
        for opt in safe_opts:
            ssh_opts.extend(["-o", opt])
        ssh_base = ["ssh", *ssh_opts, "--", ssh_target]
        scp_base = ["scp", "-q", *ssh_opts, "--"]

        mk = subprocess.run(
            [*ssh_base, "d=$(mktemp -d /tmp/quack-cal.XXXXXX) && chmod 700 \"$d\" && printf '%s\\n' \"$d\""],
            capture_output=True, text=True, check=True, timeout=20,
        )
        remote_dir = mk.stdout.strip().splitlines()[-1].strip() if mk.stdout.strip() else ""
        if not _SAFE_REMOTE_DIR_RE.fullmatch(remote_dir):
            raise ValueError(f"unexpected remote temp directory: {remote_dir!r}")

        remote_cleaned = False
        try:
            subprocess.run([*scp_base, str(stim_wav), f"{ssh_target}:{remote_dir}/stim.wav"], check=True, timeout=30)
            # Re-verify quiet-hours deadline immediately before playback begins.
            ok_now, reason_now = check_daytime_speaker_gate(allow_speaker_audio=args.allow_speaker_audio)
            if not ok_now:
                raise PermissionError(reason_now)

            rec_secs = int(math.ceil(STIMULUS_SECS)) + 2
            cap_rate = int(getattr(args, "capture_rate", PLAYBACK_RATE) or PLAYBACK_RATE)
            remote_script = build_remote_calibration_script(
                remote_dir=remote_dir,
                playback_device=args.playback_device,
                capture_device=args.capture_device,
                mic_channels=int(args.mic_channels),
                cap_rate=cap_rate,
                rec_secs=rec_secs,
            )
            res = subprocess.run([*ssh_base, remote_script], capture_output=True, check=True, timeout=90)
            remote_cleaned = True
        finally:
            if not remote_cleaned:
                subprocess.run([*ssh_base, f"rm -rf {shlex.quote(remote_dir)}"], capture_output=True, timeout=15)

        cap_wav.write_bytes(res.stdout)
        save_cap = getattr(args, "save_capture", None)
        if save_cap is not None:
            save_cap.parent.mkdir(parents=True, exist_ok=True)
            save_cap.write_bytes(res.stdout)
        launch_offset_ms = 150.0
        for line in res.stderr.decode("utf-8", errors="replace").splitlines():
            if line.startswith("QUACK_CAL_LAUNCH_OFFSET_NS="):
                try:
                    launch_offset_ms = int(line.split("=", 1)[1].strip()) / 1_000_000.0
                except ValueError:
                    pass
        cap_ch, cap_sr = _read_wav_f32_channels(cap_wav)

    analyzed = analyze_capture(
        cap_ch,
        cap_sr,
        stim,
        layout,
        board=board,
        existing_profile=existing,
        launch_offset_ms=launch_offset_ms,
    )
    profile_path, htf_path = _atomic_write_calibration(board_dir, analyzed["profile"], analyzed["htf"])
    return {
        "suite": "quack-board-calibrator",
        "mode": "ssh-live",
        "status": "pass",
        "board": board,
        "profile_path": str(profile_path),
        "htf_path": str(htf_path),
        "diagnostics": analyzed["diagnostics"],
    }


def run_self_test() -> dict[str, Any]:
    """0 dB offline self-test proving exact RIR, bulk delay, coupling, and nonlinearity recovery."""
    import numpy as np

    t0 = time.perf_counter()
    gates: list[dict[str, Any]] = []

    # 1. Daytime & 0 dB safety gate negative controls.
    day_ok, _ = check_daytime_speaker_gate(
        allow_speaker_audio=True,
        now_local=datetime(2026, 12, 27, 13, 0),
        env={},
    )
    night_blocked, _ = check_daytime_speaker_gate(
        allow_speaker_audio=True,
        now_local=datetime(2026, 12, 27, 21, 30),
        env={},
    )
    early_blocked, _ = check_daytime_speaker_gate(
        allow_speaker_audio=True,
        now_local=datetime(2026, 12, 27, 7, 30),
        env={},
    )
    no_flag_blocked, _ = check_daytime_speaker_gate(
        allow_speaker_audio=False,
        now_local=datetime(2026, 12, 27, 13, 0),
        env={},
    )
    qa_0db_blocked, _ = check_daytime_speaker_gate(
        allow_speaker_audio=True,
        now_local=datetime(2026, 12, 27, 13, 0),
        env={"QUACK_0DB_QA": "1"},
    )
    safety_ok = day_ok and not night_blocked and not early_blocked and not no_flag_blocked and not qa_0db_blocked
    gates.append(
        {
            "id": "daytime-and-0db-safety-gate",
            "status": "pass" if safety_ok else "fail",
            "details": (
                f"day_ok={day_ok}, night_blocked={not night_blocked}, early_blocked={not early_blocked}, "
                f"no_flag_blocked={not no_flag_blocked}, qa_0db_blocked={not qa_0db_blocked}"
            ),
        }
    )

    # 2. Generate canonical 30 s calibration stimulus.
    stim, layout = generate_calibration_stimulus()

    # Build a synthetic known RIR (direct impulse + early reflections + exponential velvet tail, RT60=250 ms).
    rng = np.random.default_rng(777)
    h_true = np.zeros(HTF_OUTPUT_SAMPLES, dtype=np.float64)
    h_true[0] = 1.0
    for ms, amp in ((2.5, 0.38), (5.5, -0.27), (10.0, 0.21), (16.5, -0.15), (24.0, 0.11)):
        idx = int(round(ms * SAMPLE_RATE / 1000.0))
        h_true[idx] += amp
    t_tail = np.arange(160, 4000, dtype=np.float64) / SAMPLE_RATE
    tail = rng.standard_normal(len(t_tail)) * 0.08 * np.exp(-6.9077554 * t_tail / 0.250)
    h_true[160:4000] += tail
    # Normalize DRR to +2.5 dB and unit L2 energy.
    refl_e = float(np.sum(h_true[1:] ** 2))
    target_refl = 10.0 ** (-2.5 / 10.0)
    h_true[1:] *= math.sqrt(target_refl / refl_e)
    h_true /= math.sqrt(float(np.sum(h_true ** 2)))

    # Case A: Nonlinear board (ThinkSmart-like: delay=70 ms, coupling=-10.0 dB, drive=1.8, noise=-55 dBFS, 2-ch asymmetric)
    true_delay_a = (70 * SAMPLE_RATE) // 1000
    ch0_a = _simulate_virtual_room_python(
        stim, htf_unit=h_true, delay_samples=true_delay_a, coupling_db=-10.0, nonlinear_drive=1.8, noise_dbfs=-55.0, seed=101
    )
    ch1_a = _simulate_virtual_room_python(
        stim, htf_unit=h_true, delay_samples=true_delay_a + 6, coupling_db=-13.5, nonlinear_drive=1.8, noise_dbfs=-55.0, seed=102
    )
    cap_a = np.stack([ch0_a, ch1_a], axis=0)
    res_a = analyze_capture(cap_a, SAMPLE_RATE, stim, layout, board="selftest-nonlinear")
    diag_a = res_a["diagnostics"]
    h_rec_a = res_a["htf"].astype(np.float64)
    cos_a = float(np.dot(h_true, h_rec_a) / (np.linalg.norm(h_true) * np.linalg.norm(h_rec_a) + 1e-12))
    sp_ch1 = res_a["profile"]["speaker_channels"][1]
    case_a_ok = (
        abs(diag_a["bulk_delay_ms_exact"] - 70.0) <= 0.25
        and cos_a >= 0.96
        and abs(diag_a["coupling_db"] - (-10.0)) <= 0.35
        and abs(diag_a["nonlinear_drive"] - 1.8) <= 0.08
        and abs(diag_a["noise_dbfs"] - (-55.0)) <= 1.5
        and abs(sp_ch1["extra_delay_samples"] - 6.0) <= 1.0
        and abs(sp_ch1["coupling_db"] - (-13.5)) <= 0.6
        and diag_a["thd_pct_by_volume"].get("85", 0.0) > diag_a["thd_pct_by_volume"].get("35", 99.0)
    )
    gates.append(
        {
            "id": "selftest-nonlinear-board-recovery",
            "status": "pass" if case_a_ok else "fail",
            "details": (
                f"delay={diag_a['bulk_delay_ms_exact']:.2f}ms (true 70.0), htf_cos={cos_a:.4f}, "
                f"coupling={diag_a['coupling_db']:.2f}dB (true -10.0), drive={diag_a['nonlinear_drive']:.3f} (true 1.800), "
                f"noise={diag_a['noise_dbfs']:.1f}dBFS (true -55.0), ch1_lag={sp_ch1['extra_delay_samples']}samp, "
                f"thd={diag_a['thd_pct_by_volume']}"
            ),
        }
    )

    # Case B: Linear board (qemu-like: delay=42 ms, coupling=-14.0 dB, drive=0.0, noise=-65 dBFS)
    true_delay_b = (42 * SAMPLE_RATE) // 1000
    ch0_b = _simulate_virtual_room_python(
        stim, htf_unit=h_true, delay_samples=true_delay_b, coupling_db=-14.0, nonlinear_drive=0.0, noise_dbfs=-65.0, seed=201
    )
    res_b = analyze_capture(ch0_b[None, :], SAMPLE_RATE, stim, layout, board="selftest-linear")
    diag_b = res_b["diagnostics"]
    h_rec_b = res_b["htf"].astype(np.float64)
    cos_b = float(np.dot(h_true, h_rec_b) / (np.linalg.norm(h_true) * np.linalg.norm(h_rec_b) + 1e-12))
    case_b_ok = (
        abs(diag_b["bulk_delay_ms_exact"] - 42.0) <= 0.25
        and cos_b >= 0.98
        and abs(diag_b["coupling_db"] - (-14.0)) <= 0.25
        and diag_b["nonlinear_drive"] <= 0.08
    )
    gates.append(
        {
            "id": "selftest-linear-board-recovery",
            "status": "pass" if case_b_ok else "fail",
            "details": (
                f"delay={diag_b['bulk_delay_ms_exact']:.2f}ms (true 42.0), htf_cos={cos_b:.4f}, "
                f"coupling={diag_b['coupling_db']:.2f}dB (true -14.0), drive={diag_b['nonlinear_drive']:.3f} (true 0.000)"
            ),
        }
    )

    # Case C: WAV float32 roundtrip + atomic staged write.
    with tempfile.TemporaryDirectory(prefix="quack-cal-rt-") as td:
        tmp = Path(td)
        prof_p, htf_p = _atomic_write_calibration(tmp, res_a["profile"], res_a["htf"])
        loaded_ch, loaded_sr = _read_wav_f32_channels(htf_p)
        rt_err = float(np.max(np.abs(loaded_ch[0] - res_a["htf"])))
        rt_ok = (
            loaded_sr == SAMPLE_RATE
            and loaded_ch.shape == (1, HTF_OUTPUT_SAMPLES)
            and rt_err < 1e-6
            and prof_p.is_file()
        )
    gates.append(
        {
            "id": "selftest-htf-wav-roundtrip",
            "status": "pass" if rt_ok else "fail",
            "details": f"sr={loaded_sr}, shape={list(loaded_ch.shape)}, max_err={rt_err:.2e}",
        }
    )

    # Case D: R1 P1 negative controls (quiet-hours boundary, SSH hardening, board validation, invalid captures).
    boundary_195959_blocked = not check_daytime_speaker_gate(
        allow_speaker_audio=True, now_local=datetime(2026, 12, 27, 19, 59, 59), env={}
    )[0]
    boundary_195930_blocked = not check_daytime_speaker_gate(
        allow_speaker_audio=True, now_local=datetime(2026, 12, 27, 19, 59, 30), env={}
    )[0]
    boundary_195900_ok = check_daytime_speaker_gate(
        allow_speaker_audio=True, now_local=datetime(2026, 12, 27, 19, 59, 0), env={}
    )[0]

    def _rejects(fn: Any) -> bool:
        try:
            fn()
            return False
        except Exception:
            return True

    ssh_lead_dash_rej = _rejects(lambda: validate_ssh_target("-oProxyCommand=id"))
    ssh_proxycmd_rej = _rejects(lambda: validate_ssh_opts(["ProxyCommand=id"]))
    ssh_safe_opt_ok = validate_ssh_opts(["StrictHostKeyChecking=yes", "Port=22"]) == [
        "StrictHostKeyChecking=yes",
        "Port=22",
    ]
    board_trav_rej = _rejects(lambda: validate_board_name("../evil"))
    rscript = build_remote_calibration_script(
        remote_dir="/tmp/quack-cal.abc123",
        playback_device="hw:0,0",
        capture_device="hw:0,1",
        mic_channels=2,
        cap_rate=48_000,
        rec_secs=32,
    )
    trap_before_stop = rscript.index("trap cleanup EXIT INT TERM") < rscript.index("systemctl stop quack")
    reaps_pid = 'kill "$REC_PID"' in rscript and 'wait "$REC_PID"' in rscript
    propagates_restart = "systemctl start quack || rc=$?" in rscript and "|| true" not in rscript.split("systemctl start quack", 1)[1]

    # Pure noise, single NaN, and broken ch1 on 2-ch capture MUST all fail closed (never produce "measured").
    noise_rng = np.random.default_rng(999)
    pure_noise = (noise_rng.standard_normal((2, len(stim))) * 0.001).astype(np.float32)
    noise_rej = _rejects(lambda: analyze_capture(pure_noise, SAMPLE_RATE, stim, layout, board="selftest-bad"))
    nan_cap = ch0_b[None, :].copy()
    nan_cap[0, 1234] = np.nan
    nan_rej = _rejects(lambda: analyze_capture(nan_cap, SAMPLE_RATE, stim, layout, board="selftest-bad"))
    dead_ch1 = np.stack([ch0_b, (noise_rng.standard_normal(len(ch0_b)) * 0.001).astype(np.float32)], axis=0)
    ch1_rej = _rejects(lambda: analyze_capture(dead_ch1, SAMPLE_RATE, stim, layout, board="selftest-bad"))

    neg_ok = all(
        [
            boundary_195959_blocked,
            boundary_195930_blocked,
            boundary_195900_ok,
            ssh_lead_dash_rej,
            ssh_proxycmd_rej,
            ssh_safe_opt_ok,
            board_trav_rej,
            trap_before_stop,
            reaps_pid,
            propagates_restart,
            noise_rej,
            nan_rej,
            ch1_rej,
        ]
    )
    gates.append(
        {
            "id": "selftest-r1-hardening-negative-controls",
            "status": "pass" if neg_ok else "fail",
            "details": (
                f"boundary=(195959_blk={boundary_195959_blocked},195900_ok={boundary_195900_ok}), "
                f"ssh=(dash_rej={ssh_lead_dash_rej},proxycmd_rej={ssh_proxycmd_rej},trap_order={trap_before_stop},"
                f"reap={reaps_pid},restart_err={propagates_restart}), "
                f"board_rej={board_trav_rej}, quality=(noise_rej={noise_rej},nan_rej={nan_rej},ch1_rej={ch1_rej})"
            ),
        }
    )

    failed = sum(1 for g in gates if g["status"] != "pass")
    return {
        "schema_version": 1,
        "suite": "quack-board-calibrator",
        "mode": "self-test",
        "status": "pass" if failed == 0 else "fail",
        "passed": len(gates) - failed,
        "failed": failed,
        "total_ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "gates": gates,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    ap.add_argument("--self-test", action="store_true", help="Run 0 dB offline synthetic recovery self-test")
    ap.add_argument("--from-wav", type=Path, help="Offline 0 dB analysis of an already-captured 2-ch ALSA WAV")
    ap.add_argument("--ssh", metavar="USER@HOST", help="Target Linux/ALSA Quack board SSH destination")
    ap.add_argument("--board", default="thinksmart-view", help="Board directory under os/boards/<board>/")
    ap.add_argument("--playback-device", default="hw:0,0", help="ALSA playback device (default: hw:0,0)")
    ap.add_argument("--capture-device", default="hw:0,1", help="ALSA pre-AEC capture device (default: hw:0,1)")
    ap.add_argument(
        "--capture-rate",
        type=int,
        default=PLAYBACK_RATE,
        help="Preferred ALSA capture rate in Hz before anti-aliased decimation to 16 kHz (falls back to 16000)",
    )
    ap.add_argument("--mic-channels", type=int, default=2, help="ALSA capture channels (default: 2)")
    ap.add_argument(
        "--launch-offset-ms",
        type=float,
        default=0.0,
        help="Known capture-to-playback launch offset (ms) when analyzing offline via --from-wav",
    )
    ap.add_argument(
        "--save-capture",
        type=Path,
        help="Optional local path to archive the raw captured pre-AEC WAV during --ssh calibration",
    )
    ap.add_argument(
        "--ssh-opt",
        action="append",
        default=[],
        metavar="KEY=VALUE",
        help="Repeatable OpenSSH -o option forwarded to ssh/scp (e.g. UserKnownHostsFile=...)",
    )
    ap.add_argument(
        "--allow-speaker-audio",
        action="store_true",
        help="Explicit human daytime opt-in (blocked 20:00-09:00 and whenever QUACK_0DB_QA=1)",
    )
    ap.add_argument("--json", action="store_true", help="Emit strict JSON report to stdout")
    args = ap.parse_args(argv)

    try:
        if args.self_test:
            report = run_self_test()
        elif args.from_wav:
            board = validate_board_name(args.board)
            stim, layout = generate_calibration_stimulus()
            cap_ch, cap_sr = _read_wav_f32_channels(args.from_wav)
            boards_root = (REPO_ROOT / "os" / "boards").resolve()
            board_dir = (boards_root / board).resolve()
            if board_dir.parent != boards_root:
                raise ValueError(f"board path escaped os/boards: {board_dir}")
            profile_path = board_dir / "acoustic-profile.json"
            existing = json.loads(profile_path.read_text(encoding="utf-8")) if profile_path.is_file() else None
            analyzed = analyze_capture(
                cap_ch,
                cap_sr,
                stim,
                layout,
                board=board,
                existing_profile=existing,
                launch_offset_ms=float(args.launch_offset_ms),
            )
            profile_path, htf_path = _atomic_write_calibration(board_dir, analyzed["profile"], analyzed["htf"])
            report = {
                "suite": "quack-board-calibrator",
                "mode": "from-wav",
                "status": "pass",
                "board": board,
                "profile_path": str(profile_path),
                "htf_path": str(htf_path),
                "diagnostics": analyzed["diagnostics"],
            }
        elif args.ssh:
            report = run_live_ssh_calibration(args)
        else:
            ap.error("choose one of --self-test, --from-wav <wav>, or --ssh <user@host> --allow-speaker-audio")
    except Exception as exc:  # noqa: BLE001
        report = {"suite": "quack-board-calibrator", "status": "fail", "error": str(exc)}

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"quack-board-calibrator ({report.get('status', 'unknown').upper()})")
        for g in report.get("gates", []):
            print(f"  [{g['status'].upper()}] {g['id']}: {g['details']}")
        if "diagnostics" in report:
            print("  diagnostics:", json.dumps(report["diagnostics"]))
        if "error" in report:
            print("  error:", report["error"])
    return 0 if report.get("status") == "pass" else 1


if __name__ == "__main__":
    raise SystemExit(main())
