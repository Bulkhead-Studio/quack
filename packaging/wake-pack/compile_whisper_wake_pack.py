#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Compile `QWK1` WhisperWake phrase probes (~15.4 KB) and `QNB1` quantized negative banks (~2 MB).

Bit-accurate counterpart to `crates/wakeword/src/whisper_wake.rs`:
  - Exact 80-bin Whisper Slaney log-mel spectrogram (16 kHz, n_fft=400, hop=160, reflect pad 200)
  - 12 MB MIT `tiny-encoder.int8.onnx` top-2 layer cross-V concatenation (`[cv[3], cv[2]]`, 768 dims)
  - 5-bin temporal pyramid over 1.00 s sliding windows (200 ms hop) -> 3,840-dim L2-normalized vectors
  - L2-regularized logistic regression trained on multi-voice TTS + vocal-tract pitch/speed warp +
    standalone & continuous-speech continuations + auto-generated disjoint phonetic hard negatives
    against a noise-matched clean + reverberant/noisy + pure-pink background negative bank.

Zero user recordings required. Strictly 0 dB silent (file/memory synthesis only).
"""
import argparse
import glob
import io
import os
import struct
import subprocess
import tempfile
import wave
from pathlib import Path

import numpy as np
import onnxruntime as ort

QWAKE_MAGIC = b"QWK1"
QWAKE_VERSION = 1
QNB_MAGIC = b"QNB1"
QNB_VERSION = 1
WIN_MEL_FRAMES = 100
HOP_MEL_FRAMES = 20
N_BINS = 5
HIDDEN_DIMS = 768
EMBED_DIMS = N_BINS * HIDDEN_DIMS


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


def build_whisper_mel_fb(sr: int = 16000, n_fft: int = 400, n_mels: int = 80) -> np.ndarray:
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


MEL_FB = build_whisper_mel_fb()
HANN_400 = np.hanning(401)[:-1].astype(np.float32)


def window_rms_norm(x: np.ndarray, target_rms: float = 0.10, max_gain: float = 16.0) -> np.ndarray:
    rms = float(np.sqrt(np.mean(x * x))) if len(x) else 0.0
    if rms < 1e-4:
        return x.astype(np.float32)
    gain = min(max_gain, max(0.5, target_rms / rms))
    return np.clip(x * gain, -1.0, 1.0).astype(np.float32)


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


def fit_logreg(
    pos: list[np.ndarray],
    neg: list[np.ndarray],
    hard_neg: list[np.ndarray],
    hard_w: float = 8.0,
    lam: float = 20.0,
) -> tuple[np.ndarray, float]:
    xp = np.stack(pos, axis=0).astype(np.float64)
    xn = np.stack(neg, axis=0).astype(np.float64)
    parts = [xp, xn]
    ys = [np.ones(len(xp)), np.zeros(len(xn))]
    ws = [np.full(len(xp), len(xn) / max(1, len(xp))), np.ones(len(xn))]
    if hard_neg:
        xh = np.stack(hard_neg, axis=0).astype(np.float64)
        parts.append(xh)
        ys.append(np.zeros(len(xh)))
        ws.append(np.full(len(xh), hard_w))
    x_mat = np.hstack([np.vstack(parts), np.ones((sum(len(p) for p in parts), 1), dtype=np.float64)])
    y = np.concatenate(ys)
    w_cls = np.concatenate(ws)
    d = x_mat.shape[1]
    reg = lam * np.eye(d)
    reg[-1, -1] = 1e-4
    coef = np.linalg.solve((x_mat * w_cls[:, None]).T @ x_mat + reg, (x_mat * w_cls[:, None]).T @ (2.0 * y - 1.0))
    for _ in range(8):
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
        if sr != 16000:
            raw = raw[:: max(1, round(sr / 16000))]
        return raw / (np.sqrt(np.sum(raw * raw)) + 1e-12)


def make_pink(n: int, rng: np.random.Generator) -> np.ndarray:
    w = rng.standard_normal(n).astype(np.float32)
    f = np.fft.rfft(w)
    freqs = np.fft.rfftfreq(n, d=1.0 / 16000.0)
    shaping = 1.0 / np.maximum(freqs, 80.0) ** 0.5
    shaping[0] = 0.0
    p = np.fft.irfft(f * shaping, n=n).astype(np.float32)
    return p / (np.sqrt(np.mean(p * p)) + 1e-12)


def add_true_snr_noise(x: np.ndarray, snr_db: float, rng: np.random.Generator) -> np.ndarray:
    frame_rms = np.array(
        [np.sqrt(np.mean(x[i : i + 320] ** 2)) for i in range(0, max(320, len(x) - 320), 160)]
    )
    peak_r = float(np.max(frame_rms)) if len(frame_rms) else 0.05
    active = frame_rms[frame_rms >= peak_r * 0.20]
    rms_s = float(np.sqrt(np.mean(active ** 2))) if len(active) else 0.05
    return np.clip(x + make_pink(len(x), rng) * (rms_s / (10.0 ** (snr_db / 20.0))), -1.0, 1.0).astype(
        np.float32
    )


def resample_speed_pitch(x: np.ndarray, factor: float) -> np.ndarray:
    n_out = max(4000, int(round(len(x) / factor)))
    idx = np.linspace(0, len(x) - 1, n_out)
    return np.interp(idx, np.arange(len(x)), x).astype(np.float32)


def trim_silence(x: np.ndarray, thr: float = 0.015) -> np.ndarray:
    idx = np.where(np.abs(x) > thr)[0]
    if len(idx) == 0:
        return x
    return x[max(0, idx[0] - 800) : min(len(x), idx[-1] + 800)]


def load_background_clips(data_dir: Path, target_hours: float = 0.60) -> list[np.ndarray]:
    import pyarrow.parquet as pq
    import soundfile as sf

    clips: list[np.ndarray] = []
    per_ds = target_hours * 3600.0 / 4.0
    for fn in [
        "librispeech_test_other.parquet",
        "fleurs_en_val.parquet",
        "fleurs_he_val.parquet",
        "fleurs_ru_val.parquet",
    ]:
        p = data_dir / fn
        if not p.is_file():
            continue
        t = pq.read_table(p, columns=["audio"])
        ds_s = 0.0
        for row in t.column("audio").to_pylist():
            b = row["bytes"] if isinstance(row, dict) else row
            data, sr = sf.read(io.BytesIO(b), dtype="float32")
            if data.ndim > 1:
                data = data[:, 0]
            if sr != 16000:
                idx = np.linspace(0, len(data) - 1, int(round(len(data) * 16000 / sr)))
                data = np.interp(idx, np.arange(len(data)), data).astype(np.float32)
            if len(data) > 96000:
                data = data[:96000]
            if len(data) < 12000:
                continue
            clips.append(data)
            ds_s += len(data) / 16000.0
            if ds_s >= per_ds:
                break
    return clips


PRESET_SPECS = [
    {
        "id": "hey_quack",
        "phrase": "Hey Quack",
        "lang": "",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": [
            "Hey", "Quack", "Hey Back", "Hey Pack", "Hey Zack", "Hey Rick", "Hey Duck",
            "Hey Black", "Hey Track", "Hey Stack", "Hey Slack", "Hey Rack", "Hey Snack",
            "Hey Crack", "Hey Quick", "Hey Clock", "Hey Block", "Hey Nick", "Hey Mark",
            "Hey Clark", "Hey Jack", "Hey Mack", "Hey Greg", "Pay Back", "Take Back",
        ],
    },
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
        help="Cache directory containing data/*.parquet and rirs/*.wav",
    )
    ap.add_argument("--neg-bank-rows", type=int, default=512, help="Number of quantized rows in neg_bank.qnb1")
    ap.add_argument("--threads", type=int, default=6)
    args = ap.parse_args()

    rng = np.random.default_rng(20261207)
    rirs = [read_rir(p) for p in sorted(glob.glob(str(args.bench_cache / "rirs" / "*.wav")))[:15]]
    if not rirs:
        # Clean synthetic exponential-decay fallback RIR if offline cache has no MIT RIRs.
        t = np.arange(4800, dtype=np.float32) / 16000.0
        r = rng.standard_normal(4800).astype(np.float32) * np.exp(-t * 14.0)
        r[0] = 1.0
        rirs = [r / np.sqrt(np.sum(r * r))]

    so = ort.SessionOptions()
    so.intra_op_num_threads = args.threads
    so.inter_op_num_threads = 1
    enc = ort.InferenceSession(str(args.encoder), sess_options=so, providers=["CPUExecutionProvider"])

    # 1. Build noise-matched background negative corpus (clean + reverberant noisy + pure pink).
    bg_clean = load_background_clips(args.bench_cache / "data", target_hours=0.60)
    if not bg_clean:
        raise SystemExit(f"No parquet background clips found under {args.bench_cache / 'data'}")
    bg_noisy = [
        add_true_snr_noise(
            np.convolve(x, rirs[i % len(rirs)], mode="full")[: len(x)],
            [10.0, 5.0, 0.0][i % 3],
            rng,
        )
        for i, x in enumerate(bg_clean)
    ]
    bg_pure = [make_pink(25600, rng) * 0.1 for _ in range(24)]

    # Split 70% train / 30% calibration-val so threshold calibration uses unseen real negatives!
    tr_bg = [x for i, x in enumerate(bg_clean + bg_noisy + bg_pure) if i % 10 < 7]
    va_bg = [x for i, x in enumerate(bg_clean + bg_noisy + bg_pure) if i % 10 >= 7]

    tr_neg_feats = [e for x in tr_bg for e in extract_pyramid_windows(enc, x)]
    va_neg_clips = [extract_pyramid_windows(enc, x) for x in va_bg]
    print(f"Encoded background bank: train_wins={len(tr_neg_feats)}, val_clips={len(va_neg_clips)}", flush=True)

    # 2. Save stratified 512-row quantized negative bank (`neg_bank.qnb1`) for safe on-device adaptation.
    idx_bank = np.linspace(0, len(tr_neg_feats) - 1, min(args.neg_bank_rows, len(tr_neg_feats))).astype(int)
    bank_arr = np.stack([tr_neg_feats[i] for i in idx_bank], axis=0)
    write_qnb1(args.out_dir / "neg_bank.qnb1", bank_arr)
    print(f"Wrote {args.out_dir / 'neg_bank.qnb1'} ({len(bank_arr)} rows)", flush=True)

    # 3. Compile every preset probe (`.qwake`).
    presets_dir = args.out_dir / "presets"
    presets_dir.mkdir(parents=True, exist_ok=True)
    for spec in PRESET_SPECS:
        pid = spec["id"]
        phrase = spec["phrase"]
        lang = spec["lang"]
        voices = spec["voices"]
        rates = [150, None, 205] if len(voices) > 1 else [145, 165, 185, 205, 225]

        pos_feats: list[np.ndarray] = []
        pos_check: list[list[np.ndarray]] = []
        for vi, v in enumerate(voices):
            for ri, rate in enumerate(rates):
                c = trim_silence(synth_macos_tts(phrase, v, rate, pad_samp=800))
                factors = [0.91, 1.0, 1.11] if len(voices) > 1 else [0.88, 0.94, 1.0, 1.06, 1.13]
                for fi, factor in enumerate(factors):
                    w = resample_speed_pitch(c, factor)
                    pad_l = np.zeros(int(rng.integers(800, 3600)), dtype=np.float32)
                    pad_r = np.zeros(int(rng.integers(800, 4400)), dtype=np.float32)
                    standalone = np.concatenate([pad_l, w, pad_r])
                    tail = bg_clean[(vi * 13 + ri * 7 + fi) % len(bg_clean)][:16000]
                    cont = np.concatenate([np.zeros(1600, dtype=np.float32), w, np.zeros(1200, dtype=np.float32), tail])
                    for sample in (standalone, cont):
                        far = np.convolve(sample, rirs[(vi + ri + fi) % len(rirs)], mode="full")[: len(sample) + 1200].astype(np.float32)
                        noisy = add_true_snr_noise(far, [10.0, 5.0, 0.0][(vi + ri + fi) % 3], rng)
                        for aug in (sample, far, noisy):
                            fs = extract_pyramid_windows(enc, aug)[:3]
                            pos_feats.extend(fs)
                            if aug is far:
                                pos_check.append(fs)

        hard_feats: list[np.ndarray] = []
        # Include both this preset's phonetic confusers AND cross-preset phrases (prevents
        # cross-language bleed such as English "-ack" words firing Russian "Привет Квак").
        cross_phrases = [
            (other["phrase"], other["voices"][0])
            for other in PRESET_SPECS
            if other["id"] != pid
        ]
        for hi, hn in enumerate(spec["hard_neg"]):
            for v in voices[: min(3, len(voices))]:
                hc = synth_macos_tts(hn, v, pad_samp=1600)
                hard_feats.extend(extract_pyramid_windows(enc, hc))
                if hi % 2 == 0:
                    hard_feats.extend(extract_pyramid_windows(enc, add_true_snr_noise(hc, 5.0, rng)))
        for cp_txt, cp_voice in cross_phrases:
            hc = synth_macos_tts(cp_txt, cp_voice, pad_samp=1600)
            hard_feats.extend(extract_pyramid_windows(enc, hc))

        w_vec, bias = fit_logreg(pos_feats, tr_neg_feats, hard_feats, hard_w=8.0, lam=20.0)
        # Calibrate threshold strictly above held-out validation negatives (+0.25 safety margin,
        # floor +1.10 when positives have generous separation so cross-language confusers stay
        # rejected while unseen speakers still trigger cleanly).
        va_max = max(float(max(e @ w_vec + bias for e in fs)) for fs in va_neg_clips if fs)
        bank_max = float(np.max(bank_arr @ w_vec + bias))
        neg_ceil = max(va_max, bank_max)
        pos_scores = [float(max(e @ w_vec + bias for e in fs)) for fs in pos_check if fs]
        pos_med = float(np.median(pos_scores))
        pos_p10 = float(np.percentile(pos_scores, 10))
        thr = max(neg_ceil + 0.25, min(1.10, pos_p10 - 0.50))
        thr = min(thr, max(neg_ceil + 0.18, pos_p10 - 0.35))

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
        print(
            f"Compiled {out_p.name:20s} | va_max={va_max:+.3f} bank_max={bank_max:+.3f} "
            f"thr={thr:+.3f} | pos_p10={pos_p10:+.3f} pos_med={pos_med:+.3f}",
            flush=True,
        )


if __name__ == "__main__":
    main()
