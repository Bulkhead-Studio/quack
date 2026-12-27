#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Compile hardware-agnostic `QTR1` (`.qturn` end-of-turn pause probe, ~45 KB) and
`QCM1` (`.qcmd` context-armed EN/HE/RU reflex command bank, ~216 KB) over Quack's
existing 12 MB MIT `tiny-encoder.int8.onnx` backbone (zero extra encoder RAM).

Bit-accurate counterpart to `crates/wakeword/src/whisper_probes.rs`:
  - Reuses the exact `compile_whisper_wake_pack.py` frontend (`window_rms_norm`,
    80-bin Slaney `whisper_mel`, `[cv[3], cv[2]]` 5-bin L2-normalized 3,840-dim pyramid).
  - `.qturn` (`QTR1`): 3-class linear head (`Incomplete`, `Complete`, `Noise`) evaluated
    on the LAST `1.00 s` (`50` encoder frames) window ending at the `100 ms` local VAD
    pause boundary. Calibrates `(hold_prob_threshold, hold_margin)` on speaker-disjoint
    validation to bound false holds on complete utterances (`<= 10%`) so normal turns add
    `0 ms` latency while mid-thought pauses hold cleanly.
  - `.qcmd` (`QCM1`): 14 focused per-language linear probes across `Stop`, `Snooze`,
    `VolUp`, and `VolDown` (EN / HE / RU), trained with two-stage hard-negative mining
    (`fit_logreg`) and calibrated against held-out multi-hour multilingual negatives
    (`FAPH <= target_faph` and `threshold >= bank_max + 0.55`).

Zero user recordings required. Strictly 0 dB silent (file/memory synthesis only).
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import struct
import sys
import tempfile
from pathlib import Path

import numpy as np

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import compile_whisper_wake_pack as base_pack  # noqa: E402

QTURN_MAGIC = b"QTR1"
QTURN_VERSION = 1
QTURN_NUM_CLASSES = 3
QTURN_DEFAULT_MAX_HOLD_MS = 700

QCMD_MAGIC = b"QCM1"
QCMD_VERSION = 1

CMD_STOP = 1
CMD_VOL_UP = 2
CMD_VOL_DOWN = 3
CMD_SNOOZE = 4

CMD_NAMES = {
    CMD_STOP: "stop",
    CMD_VOL_UP: "vol_up",
    CMD_VOL_DOWN: "vol_down",
    CMD_SNOOZE: "snooze",
}

SAMPLE_RATE = base_pack.SAMPLE_RATE
EMBED_DIMS = base_pack.EMBED_DIMS
N_BINS = base_pack.N_BINS
WIN_MEL_FRAMES = base_pack.WIN_MEL_FRAMES


def write_qturn(
    path: Path,
    *,
    weights: np.ndarray,
    biases: np.ndarray,
    hold_prob_threshold: float,
    hold_margin: float,
    max_hold_ms: int = QTURN_DEFAULT_MAX_HOLD_MS,
) -> None:
    w = np.asarray(weights, dtype=np.float32)
    b = np.asarray(biases, dtype=np.float32)
    if w.shape != (QTURN_NUM_CLASSES, EMBED_DIMS) or not np.all(np.isfinite(w)):
        raise ValueError(f"invalid qturn weights shape/finiteness: {w.shape}")
    if b.shape != (QTURN_NUM_CLASSES,) or not np.all(np.isfinite(b)):
        raise ValueError(f"invalid qturn biases shape/finiteness: {b.shape}")
    if not (math.isfinite(hold_prob_threshold) and 0.0 < hold_prob_threshold < 1.0):
        raise ValueError(f"invalid qturn hold_prob_threshold: {hold_prob_threshold}")
    if not (math.isfinite(hold_margin) and 0.0 <= hold_margin <= 1.0):
        raise ValueError(f"invalid qturn hold_margin: {hold_margin}")
    if not (200 <= int(max_hold_ms) <= 900):
        raise ValueError(f"invalid qturn max_hold_ms: {max_hold_ms}")
    header = struct.pack(
        "<4sIIIIIffIfff",
        QTURN_MAGIC,
        QTURN_VERSION,
        EMBED_DIMS,
        N_BINS,
        WIN_MEL_FRAMES,
        QTURN_NUM_CLASSES,
        float(hold_prob_threshold),
        float(hold_margin),
        int(max_hold_ms),
        float(b[0]),
        float(b[1]),
        float(b[2]),
    )
    body = header + w.astype("<f4").tobytes()
    csum = struct.pack("<Q", base_pack.fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_bytes(body + csum)
    tmp.replace(path)


def read_qturn(path: Path) -> dict[str, object]:
    raw = path.read_bytes()
    if len(raw) < 56 or raw[:4] != QTURN_MAGIC:
        raise ValueError("invalid qturn header")
    body, csum_b = raw[:-8], raw[-8:]
    if struct.unpack("<Q", csum_b)[0] != base_pack.fnv1a_64(body):
        raise ValueError("qturn checksum mismatch")
    (
        _magic,
        ver,
        dims,
        n_bins,
        win_mel,
        n_cls,
        hold_thr,
        hold_margin,
        max_hold_ms,
        b0,
        b1,
        b2,
    ) = struct.unpack_from("<4sIIIIIffIfff", body, 0)
    if ver != QTURN_VERSION or n_cls != QTURN_NUM_CLASSES:
        raise ValueError(f"unsupported qturn version/classes: {ver}/{n_cls}")
    if not (1 <= dims <= 16_384 and 1 <= n_bins <= 16 and win_mel >= 20):
        raise ValueError(f"invalid qturn geometry: dims={dims} bins={n_bins} win={win_mel}")
    if not (math.isfinite(hold_thr) and 0.0 < hold_thr < 1.0):
        raise ValueError(f"invalid qturn hold_prob_threshold: {hold_thr}")
    if not (math.isfinite(hold_margin) and 0.0 <= hold_margin <= 1.0):
        raise ValueError(f"invalid qturn hold_margin: {hold_margin}")
    if not (200 <= int(max_hold_ms) <= 900):
        raise ValueError(f"invalid qturn max_hold_ms: {max_hold_ms}")
    biases = np.array([b0, b1, b2], dtype=np.float32)
    if not np.all(np.isfinite(biases)):
        raise ValueError("non-finite bias in qturn")
    expected_len = 48 + n_cls * dims * 4
    if len(body) != expected_len:
        raise ValueError(f"qturn body len mismatch {len(body)} != {expected_len}")
    weights = np.frombuffer(body, dtype="<f4", offset=48).reshape(n_cls, dims).copy()
    if not np.all(np.isfinite(weights)):
        raise ValueError("non-finite weight in qturn")
    return {
        "version": ver,
        "dims": dims,
        "n_bins": n_bins,
        "win_mel_frames": win_mel,
        "hold_prob_threshold": float(hold_thr),
        "hold_margin": float(hold_margin),
        "max_hold_ms": int(max_hold_ms),
        "biases": biases,
        "weights": weights,
    }


def write_qcmd(path: Path, entries: list[dict[str, object]]) -> None:
    if not entries or len(entries) > 64:
        raise ValueError(f"invalid qcmd entry count {len(entries)}")
    parts = [
        struct.pack(
            "<4sIIIII",
            QCMD_MAGIC,
            QCMD_VERSION,
            EMBED_DIMS,
            N_BINS,
            WIN_MEL_FRAMES,
            len(entries),
        )
    ]
    for e in entries:
        cmd_kind = int(e["command_kind"])
        if cmd_kind not in CMD_NAMES:
            raise ValueError(f"invalid qcmd command_kind {cmd_kind}")
        id_b = str(e["id"]).encode("utf-8")
        lang_b = str(e.get("language_hint", "")).encode("utf-8")
        if not (1 <= len(id_b) <= 64) or len(lang_b) > 16:
            raise ValueError(f"invalid qcmd metadata lengths id={len(id_b)} lang={len(lang_b)}")
        thr = float(e["threshold"])
        m_delta = float(e["media_delta"])
        s_delta = float(e["sens_delta"])
        bias = float(e["bias"])
        if not all(math.isfinite(v) for v in (thr, m_delta, s_delta, bias)):
            raise ValueError(f"non-finite scalar in qcmd entry {e['id']}")
        w = np.asarray(e["weights"], dtype=np.float32)
        if w.shape != (EMBED_DIMS,) or not np.all(np.isfinite(w)):
            raise ValueError(f"invalid qcmd weights shape/finiteness for {e['id']}: {w.shape}")
        parts.append(
            struct.pack(
                "<BBHHHffff",
                cmd_kind,
                0,
                len(id_b),
                len(lang_b),
                0,
                thr,
                m_delta,
                s_delta,
                bias,
            )
        )
        parts.append(id_b)
        parts.append(lang_b)
        parts.append(w.astype("<f4").tobytes())
    body = b"".join(parts)
    csum = struct.pack("<Q", base_pack.fnv1a_64(body))
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_bytes(body + csum)
    tmp.replace(path)


def read_qcmd(path: Path) -> list[dict[str, object]]:
    raw = path.read_bytes()
    if len(raw) < 32 or raw[:4] != QCMD_MAGIC:
        raise ValueError("invalid qcmd header")
    body, csum_b = raw[:-8], raw[-8:]
    if struct.unpack("<Q", csum_b)[0] != base_pack.fnv1a_64(body):
        raise ValueError("qcmd checksum mismatch")
    _magic, ver, dims, n_bins, win_mel, n_entries = struct.unpack_from("<4sIIIII", body, 0)
    if ver != QCMD_VERSION:
        raise ValueError(f"unsupported qcmd version {ver}")
    if not (1 <= dims <= 16_384 and 1 <= n_bins <= 16 and win_mel >= 20 and 1 <= n_entries <= 64):
        raise ValueError(f"invalid qcmd geometry: dims={dims} bins={n_bins} win={win_mel} n={n_entries}")
    off = 24
    out: list[dict[str, object]] = []
    for _ in range(n_entries):
        if off + 24 > len(body):
            raise ValueError("truncated qcmd entry header")
        cmd_kind, _r0, id_len, lang_len, _r1, thr, m_delta, s_delta, bias = struct.unpack_from(
            "<BBHHHffff", body, off
        )
        off += 24
        if cmd_kind not in CMD_NAMES:
            raise ValueError(f"invalid qcmd command_kind {cmd_kind}")
        if not (1 <= id_len <= 64) or lang_len > 16:
            raise ValueError(f"invalid qcmd metadata lengths id={id_len} lang={lang_len}")
        if not all(math.isfinite(v) for v in (thr, m_delta, s_delta, bias)):
            raise ValueError("non-finite scalar in qcmd")
        if off + id_len + lang_len + dims * 4 > len(body):
            raise ValueError("truncated qcmd entry payload")
        pid = body[off : off + id_len].decode("utf-8")
        off += id_len
        lang = body[off : off + lang_len].decode("utf-8")
        off += lang_len
        w = np.frombuffer(body, dtype="<f4", count=dims, offset=off).copy()
        if not np.all(np.isfinite(w)):
            raise ValueError("non-finite weight in qcmd")
        off += dims * 4
        out.append(
            {
                "command_kind": cmd_kind,
                "id": pid,
                "language_hint": lang,
                "threshold": float(thr),
                "media_delta": float(m_delta),
                "sens_delta": float(s_delta),
                "bias": float(bias),
                "weights": w,
            }
        )
    if off != len(body):
        raise ValueError(f"qcmd trailing bytes ({off} != {len(body)})")
    return out


def softmax_rows(logits: np.ndarray) -> np.ndarray:
    z = logits.astype(np.float64)
    z = z - np.max(z, axis=1, keepdims=True)
    ex = np.exp(z)
    return ex / np.sum(ex, axis=1, keepdims=True)


def fit_multiclass_logreg(
    x_mat: np.ndarray,
    y: np.ndarray,
    sample_weights: np.ndarray,
    n_classes: int = 3,
    lam: float = 12.0,
    max_iters: int = 60,
) -> tuple[np.ndarray, np.ndarray]:
    """L2-regularized multinomial logistic regression solved cleanly via L-BFGS / Newton-CG."""
    from scipy.optimize import minimize

    n, d = x_mat.shape
    x64 = x_mat.astype(np.float64)
    sw = sample_weights.astype(np.float64)
    y_oh = np.zeros((n, n_classes), dtype=np.float64)
    y_oh[np.arange(n), y] = 1.0

    def loss_and_grad(theta: np.ndarray) -> tuple[float, np.ndarray]:
        mat = theta.reshape(n_classes, d + 1)
        w = mat[:, :d]
        b = mat[:, d]
        logits = x64 @ w.T + b[None, :]
        logits -= np.max(logits, axis=1, keepdims=True)
        log_sum = np.log(np.sum(np.exp(logits), axis=1, keepdims=True))
        log_p = logits - log_sum
        p = np.exp(log_p)
        nll = -float(np.sum(sw[:, None] * y_oh * log_p))
        reg = 0.5 * lam * float(np.sum(w * w)) + 0.5 * 1e-3 * float(np.sum(b * b))
        diff = sw[:, None] * (p - y_oh)  # [N, C]
        gw = diff.T @ x64 + lam * w
        gb = np.sum(diff, axis=0) + 1e-3 * b
        grad = np.hstack([gw, gb[:, None]]).ravel()
        return nll + reg, grad

    init = np.zeros(n_classes * (d + 1), dtype=np.float64)
    res = minimize(
        loss_and_grad,
        init,
        method="L-BFGS-B",
        jac=True,
        options={"maxiter": max_iters, "ftol": 1e-9},
    )
    mat = res.x.reshape(n_classes, d + 1)
    return mat[:, :d].astype(np.float32), mat[:, d].astype(np.float32)


def extract_last_turn_embedding(enc, x: np.ndarray) -> np.ndarray | None:
    """Bit-exact counterpart to Rust `WhisperWakeGroup::evaluate_turn_probe`:
    takes the trailing 1.20 s ring slice (`19,200` samples) and extracts the LAST
    `1.00 s` (`50` encoder frames) 5-bin temporal-pyramid embedding."""
    if len(x) > 19_200:
        x = x[-19_200:]
    if len(x) < 11_200:
        x = np.pad(x, (11_200 - len(x), 0))
    wins = base_pack.extract_pyramid_windows(enc, x)
    return wins[-1] if wins else None


QCMD_SPECS: list[dict[str, object]] = [
    # --- Stop (EN / HE / RU) ---
    {
        "id": "stop_en",
        "command_kind": CMD_STOP,
        "phrase": "Stop",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": [
            "Top", "Shop", "Drop", "Pop", "Stock", "Step", "Start", "Story",
            "Stop by later", "Bus stop", "Coffee shop", "Don't drop it",
        ],
    },
    {
        "id": "stop_he_atzor",
        "command_kind": CMD_STOP,
        "phrase": "תעצור",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": ["אזור", "חזור", "לעזור", "תעזור לי", "האור", "ארוחת ערב", "תשמיע פרה"],
    },
    {
        "id": "stop_he_tafsik",
        "command_kind": CMD_STOP,
        "phrase": "תפסיק",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": ["מספיק מים", "להספיק", "תדליק", "תכבה", "תיק", "תבדוק", "שים טיימר"],
    },
    {
        "id": "stop_ru_stop",
        "command_kind": CMD_STOP,
        "phrase": "Стоп",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": ["Стол", "Стул", "Сколько", "Стойка", "Стоит", "Топ", "Включи свет"],
    },
    {
        "id": "stop_ru_ostanovi",
        "command_kind": CMD_STOP,
        "phrase": "Останови",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": ["Остальные", "Оставь", "Установи", "Поставь таймер", "Остановка"],
    },
    # --- Snooze (EN / HE / RU) ---
    {
        "id": "snooze_en",
        "command_kind": CMD_SNOOZE,
        "phrase": "Snooze",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": ["News", "Shoes", "Choose", "Cruise", "Smooth", "Snow", "Soup", "Soon"],
    },
    {
        "id": "snooze_he",
        "command_kind": CMD_SNOOZE,
        "phrase": "נודניק",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": ["נדנדה", "תדליק", "מוזיקה", "נקניק", "ניקוי", "נוח"],
    },
    {
        "id": "snooze_ru",
        "command_kind": CMD_SNOOZE,
        "phrase": "Отложи",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": ["Положи", "Открой", "Отлично", "Тоже", "Покажи", "Скажи"],
    },
    # --- Volume Up (EN / HE / RU) ---
    {
        "id": "vol_up_en",
        "command_kind": CMD_VOL_UP,
        "phrase": "Louder",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": ["Powder", "Ladder", "Water", "Later", "Order", "Lower", "Quieter", "Flower"],
    },
    {
        "id": "vol_up_he",
        "command_kind": CMD_VOL_UP,
        "phrase": "תגביר",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": ["תסביר", "תעביר", "תזכיר", "תנמיך", "תכיר", "שיר", "אוויר"],
    },
    {
        "id": "vol_up_ru",
        "command_kind": CMD_VOL_UP,
        "phrase": "Громче",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": ["Короче", "Гром", "Очень", "Тише", "Проще", "Дольше"],
    },
    # --- Volume Down (EN / HE / RU) ---
    {
        "id": "vol_down_en",
        "command_kind": CMD_VOL_DOWN,
        "phrase": "Quieter",
        "lang": "en",
        "voices": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
        "hard_neg": ["Quiet room", "Quarter", "Water", "Writer", "Louder", "Lighter", "Quicker"],
    },
    {
        "id": "vol_down_he",
        "command_kind": CMD_VOL_DOWN,
        "phrase": "תנמיך",
        "lang": "he",
        "voices": ["Carmit"],
        "hard_neg": ["תמשיך", "תגביר", "תדליק", "תזמין", "נמוך", "תכין"],
    },
    {
        "id": "vol_down_ru",
        "command_kind": CMD_VOL_DOWN,
        "phrase": "Тише",
        "lang": "ru",
        "voices": ["Milena"],
        "hard_neg": ["Выше", "Пишет", "Ближе", "Громче", "Лишнее", "Дышит"],
    },
]

# Complete standalone EN/HE/RU utterances (terminal falling prosody).
TURN_COMPLETE_PHRASES: list[tuple[str, str]] = [
    ("en", "What sound does a cow make?"),
    ("en", "Play a cow sound."),
    ("en", "Set a five minute timer."),
    ("en", "What time is it?"),
    ("en", "Turn off the kitchen light."),
    ("en", "Turn on the living room lamp."),
    ("en", "How is the weather today?"),
    ("en", "Show me the front door camera."),
    ("en", "Play some jazz music."),
    ("en", "Say the digit seven."),
    ("en", "What sound does a duck make?"),
    ("en", "Cancel the pasta timer."),
    ("en", "Turn up the volume."),
    ("en", "Dim the bedroom light."),
    ("en", "Stop the music."),
    ("en", "Again please."),
    ("en", "Is the kitchen light on?"),
    ("en", "How much time is left?"),
    ("he", "איך עושה פרה?"),
    ("he", "תשמיע לי קול של פרה."),
    ("he", "שים טיימר לחמש דקות."),
    ("he", "מה השעה עכשיו?"),
    ("he", "תכבה את האור במטבח."),
    ("he", "תדליק את האור בסלון."),
    ("he", "מה מזג האוויר היום?"),
    ("he", "תראה לי את המצלמה בכניסה."),
    ("he", "תנגן קצת מוזיקת ג'אז."),
    ("he", "תגיד הספרה שבע."),
    ("he", "איזה קול עושה ברווז?"),
    ("he", "תבטל את הטיימר."),
    ("he", "תגביר את הווליום."),
    ("he", "תעמעם את האור בחדר."),
    ("he", "תפסיק את המוזיקה."),
    ("he", "עוד פעם בבקשה."),
    ("he", "כמה זמן נשאר?"),
    ("he", "האם האור במטבח דולק?"),
    ("ru", "Как говорит корова?"),
    ("ru", "Включи звук коровы."),
    ("ru", "Поставь таймер на пять минут."),
    ("ru", "Который сейчас час?"),
    ("ru", "Выключи свет на кухне."),
    ("ru", "Включи свет в гостиной."),
    ("ru", "Какая сегодня погода?"),
    ("ru", "Покажи камеру у входа."),
    ("ru", "Включи спокойную музыку."),
    ("ru", "Скажи цифра семь."),
    ("ru", "Как звучит утка?"),
    ("ru", "Отмени таймер."),
    ("ru", "Сделай погромче."),
    ("ru", "Приглуши свет в спальне."),
    ("ru", "Останови музыку."),
    ("ru", "Ещё раз пожалуйста."),
    ("ru", "Сколько времени осталось?"),
    ("ru", "Свет на кухне включён?"),
]

# Explicit trailing-conjunction / mid-thought hesitation phrases (EN/HE/RU).
TURN_INCOMPLETE_PHRASES: list[tuple[str, str]] = [
    ("en", "Stop the music and"),
    ("en", "Stop the music then"),
    ("en", "Please pause that song and"),
    ("en", "Turn off the"),
    ("en", "Set a timer for"),
    ("en", "Can you play"),
    ("en", "What sound does a"),
    ("en", "Show me the camera in"),
    ("en", "Wait actually I want"),
    ("en", "Hey turn on the light in"),
    ("en", "Play a song by"),
    ("en", "How is the weather in"),
    ("en", "Dim the lights in"),
    ("en", "Remind me in about"),
    ("en", "Actually no switch to"),
    ("en", "Put on something from"),
    ("he", "תפסיק את המוזיקה ו"),
    ("he", "תפסיק את המוזיקה ואז"),
    ("he", "תעצור את השיר ואז"),
    ("he", "תכבה את האור ב"),
    ("he", "שים טיימר ל"),
    ("he", "תשמיע לי קול של"),
    ("he", "תפתח את המצלמה של"),
    ("he", "רגע בעצם אני רוצה"),
    ("he", "תנגן את השיר"),
    ("he", "מה מזג האוויר ב"),
    ("he", "תדליק בבקשה את"),
    ("he", "תעמעם את האור ב"),
    ("he", "תזכיר לי בעוד"),
    ("he", "בעצם לא תעביר ל"),
    ("he", "אפשר לשים"),
    ("he", "תראה לי את"),
    ("ru", "Останови музыку и"),
    ("ru", "Выключи песню и потом"),
    ("ru", "Выруби эту песню и"),
    ("ru", "Выключи свет в"),
    ("ru", "Поставь таймер на"),
    ("ru", "Включи звук"),
    ("ru", "Покажи камеру в"),
    ("ru", "Подожди я хочу"),
    ("ru", "Включи песню"),
    ("ru", "Какая погода в"),
    ("ru", "Сделай пожалуйста"),
    ("ru", "Приглуши свет в"),
    ("ru", "Засеки примерно"),
    ("ru", "Ой нет переключи на"),
    ("ru", "Можно включить"),
    ("ru", "Открой пожалуйста"),
]

# Full two-clause utterances sliced right before clause 2 to capture genuine continuation prosody.
TURN_COMPOUND_CLAUSES: list[tuple[str, str]] = [
    ("en", "Stop the music, and play a cow sound."),
    ("en", "Pause the song, then set a three minute timer."),
    ("en", "Turn off the kitchen light, and dim the hallway."),
    ("en", "Cancel the timer, and tell me the weather."),
    ("he", "תפסיק את המוזיקה, ותשמיע לי קול של פרה."),
    ("he", "תעצור את השיר, ושים טיימר לשלוש דקות."),
    ("he", "תכבה את האור במטבח, ותדליק במסדרון."),
    ("he", "תבטל את הטיימר, ותגיד מה מזג האוויר."),
    ("ru", "Останови музыку, и включи звук коровы."),
    ("ru", "Выключи песню, и поставь таймер на три минуты."),
    ("ru", "Выключи свет на кухне, и включи в коридоре."),
    ("ru", "Отмени таймер, и скажи какая погода."),
]

TURN_VOICES = {
    "en": ["Daniel", "Samantha", "Karen", "Moira", "Tessa"],
    "he": ["Carmit"],
    "ru": ["Milena"],
}


def calibrate_qturn_thresholds(
    probs_val: np.ndarray,
    y_val: np.ndarray,
    max_complete_false_hold: float = 0.08,
) -> dict[str, float]:
    """Choose `(hold_prob_threshold, hold_margin)` maximizing Incomplete recall
    subject to `complete_false_hold_rate <= max_complete_false_hold`."""
    inc_mask = y_val == 0
    comp_mask = y_val == 1
    noise_mask = y_val == 2

    best = None
    for thr in np.linspace(0.45, 0.85, 41):
        for margin in np.linspace(0.05, 0.45, 21):
            hold = (
                (probs_val[:, 0] >= thr)
                & ((probs_val[:, 0] - probs_val[:, 1]) >= margin)
                & (probs_val[:, 0] >= probs_val[:, 2])
            )
            inc_rec = float(np.mean(hold[inc_mask])) if np.any(inc_mask) else 0.0
            comp_fh = float(np.mean(hold[comp_mask])) if np.any(comp_mask) else 0.0
            noise_fh = float(np.mean(hold[noise_mask])) if np.any(noise_mask) else 0.0
            if comp_fh <= max_complete_false_hold + 1e-9 and noise_fh <= 0.05 + 1e-9:
                cand = (inc_rec, -comp_fh, -noise_fh, float(thr), float(margin))
                if best is None or cand > best:
                    best = cand

    if best is None:
        raise RuntimeError(
            f"No feasible .qturn operating point satisfies complete_false_hold <= {max_complete_false_hold:.3f} "
            f"and noise_false_hold <= 0.050; refusing to emit unsafe turn.qturn"
        )
    inc_rec, neg_comp, neg_noise, thr, margin = best
    comp_fh, noise_fh = -neg_comp, -neg_noise
    if comp_fh > max_complete_false_hold + 1e-9 or noise_fh > 0.05 + 1e-9:
        raise RuntimeError(
            f"Calibrated .qturn exceeded false-hold limits (comp={comp_fh:.3f}, noise={noise_fh:.3f})"
        )

    preds = np.argmax(probs_val, axis=1)
    acc3 = float(np.mean(preds == y_val))
    sp_mask = y_val != 2
    sp_acc = float(np.mean(preds[sp_mask] == y_val[sp_mask])) if np.any(sp_mask) else 0.0
    return {
        "hold_prob_threshold": round(float(thr), 4),
        "hold_margin": round(float(margin), 4),
        "val_3way_acc": round(acc3, 4),
        "val_speech_turn_acc": round(sp_acc, 4),
        "val_incomplete_hold_recall": round(float(inc_rec), 4),
        "val_complete_false_hold_rate": round(float(comp_fh), 4),
        "val_noise_false_hold_rate": round(float(noise_fh), 4),
    }


def run_self_test() -> dict[str, object]:
    rng = np.random.default_rng(20261227)
    with tempfile.TemporaryDirectory(prefix="quack-qprobes-selftest-") as td:
        root = Path(td)
        # 1. QTR1 round-trip & checksum corruption test
        w_t = rng.normal(0.0, 0.25, size=(QTURN_NUM_CLASSES, EMBED_DIMS)).astype(np.float32)
        b_t = np.array([-0.1, 0.2, -0.3], dtype=np.float32)
        qturn_p = root / "turn.qturn"
        write_qturn(qturn_p, weights=w_t, biases=b_t, hold_prob_threshold=0.68, hold_margin=0.22, max_hold_ms=700)
        parsed_t = read_qturn(qturn_p)
        assert np.allclose(parsed_t["weights"], w_t)
        assert np.allclose(parsed_t["biases"], b_t)
        assert abs(float(parsed_t["hold_prob_threshold"]) - 0.68) < 1e-6
        assert abs(float(parsed_t["hold_margin"]) - 0.22) < 1e-6
        assert int(parsed_t["max_hold_ms"]) == 700
        # Flip one byte -> must fail checksum
        bad = bytearray(qturn_p.read_bytes())
        bad[60] ^= 0x55
        bad_p = root / "turn_bad.qturn"
        bad_p.write_bytes(bytes(bad))
        try:
            read_qturn(bad_p)
            raise AssertionError("corrupt qturn should have failed checksum")
        except ValueError as e:
            assert "checksum" in str(e)

        # 2. QCM1 round-trip & checksum corruption test
        entries = []
        for idx, (kind, pid, lang) in enumerate([
            (CMD_STOP, "stop_en", "en"),
            (CMD_SNOOZE, "snooze_he", "he"),
            (CMD_VOL_UP, "vol_up_ru", "ru"),
            (CMD_VOL_DOWN, "vol_down_en", "en"),
        ]):
            entries.append({
                "command_kind": kind,
                "id": pid,
                "language_hint": lang,
                "threshold": 1.25 + 0.1 * idx,
                "media_delta": 0.05,
                "sens_delta": 0.20,
                "bias": -0.5 - 0.1 * idx,
                "weights": rng.normal(0.0, 0.2, size=(EMBED_DIMS,)).astype(np.float32),
            })
        qcmd_p = root / "reflex.qcmd"
        write_qcmd(qcmd_p, entries)
        parsed_c = read_qcmd(qcmd_p)
        assert len(parsed_c) == 4
        for orig, got in zip(entries, parsed_c):
            assert orig["command_kind"] == got["command_kind"]
            assert orig["id"] == got["id"]
            assert orig["language_hint"] == got["language_hint"]
            assert abs(float(orig["threshold"]) - float(got["threshold"])) < 1e-6
            assert np.allclose(orig["weights"], got["weights"])
        bad_c = bytearray(qcmd_p.read_bytes())
        bad_c[-12] ^= 0xFF
        bad_cp = root / "reflex_bad.qcmd"
        bad_cp.write_bytes(bytes(bad_c))
        try:
            read_qcmd(bad_cp)
            raise AssertionError("corrupt qcmd should have failed checksum")
        except ValueError as e:
            assert "checksum" in str(e)

        # 3. Threshold calibration sanity on synthetic separable probabilities + fail-closed infeasible check
        probs = np.array([
            [0.85, 0.10, 0.05],
            [0.78, 0.17, 0.05],
            [0.10, 0.85, 0.05],
            [0.20, 0.75, 0.05],
            [0.05, 0.05, 0.90],
        ], dtype=np.float64)
        y = np.array([0, 0, 1, 1, 2])
        cal = calibrate_qturn_thresholds(probs, y, max_complete_false_hold=0.05)
        assert cal["val_incomplete_hold_recall"] == 1.0
        assert cal["val_complete_false_hold_rate"] == 0.0
        assert cal["val_noise_false_hold_rate"] == 0.0

        bad_probs = np.array([[1.0, 0.0, 0.0], [0.99, 0.01, 0.0], [0.0, 0.0, 1.0]], dtype=np.float64)
        try:
            calibrate_qturn_thresholds(bad_probs, np.array([0, 1, 2]), max_complete_false_hold=0.08)
            raise AssertionError("infeasible false-hold rate must fail closed")
        except RuntimeError:
            pass

        # 4. Non-finite scalar/weight rejection mirrors Rust codecs
        try:
            write_qturn(root / "nan.qturn", weights=w_t, biases=np.array([np.nan, 0.0, 0.0], np.float32), hold_prob_threshold=0.6, hold_margin=0.1)
            raise AssertionError("NaN turn bias must be rejected")
        except ValueError:
            pass
        bad_entry = dict(entries[0])
        bad_entry["threshold"] = float("inf")
        try:
            write_qcmd(root / "inf.qcmd", [bad_entry])
            raise AssertionError("Inf command threshold must be rejected")
        except ValueError:
            pass

    return {"ok": True, "qturn_bytes": 48 + QTURN_NUM_CLASSES * EMBED_DIMS * 4 + 8, "qcmd_checked": 4}


def main() -> None:
    ap = argparse.ArgumentParser(description="Compile WhisperWake QTR1 (.qturn) and QCM1 (.qcmd) probes")
    ap.add_argument("--self-test", action="store_true", help="Run 0 dB codec/calibration self-test")
    ap.add_argument("--encoder", type=Path, help="Path to tiny-encoder.int8.onnx")
    ap.add_argument("--out-dir", type=Path, help="Output WhisperWake pack directory (writes probes/*.qturn & *.qcmd)")
    ap.add_argument(
        "--bench-cache",
        type=Path,
        default=Path.home() / ".cache" / "quack-wake-bench",
        help="Cache directory containing data/*.parquet|wav|flac and rirs/*.wav",
    )
    ap.add_argument("--extra-neg-dirs", type=Path, nargs="*", default=[])
    ap.add_argument("--max-neg-hours", type=float, default=1.2, help="Cap on clean source negative hours (0 = all)")
    ap.add_argument("--target-faph", type=float, default=0.5, help="Max allowed FAPH for each .qcmd probe")
    ap.add_argument("--max-complete-false-hold", type=float, default=0.08, help="Max false-hold rate on complete turns")
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--summary-json", type=Path, default=None)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    if args.self_test:
        res = run_self_test()
        print(json.dumps(res, indent=2), flush=True)
        return

    if not args.encoder or not args.out_dir:
        raise SystemExit("--encoder and --out-dir are required unless --self-test is passed")

    import onnxruntime as ort

    def log(msg: str) -> None:
        if not args.json:
            print(msg, flush=True)

    rng = np.random.default_rng(20261227)
    rirs = [base_pack.read_rir(p) for p in sorted(glob.glob(str(args.bench_cache / "rirs" / "*.wav")))[:24]]
    if not rirs:
        t = np.arange(4800, dtype=np.float32) / SAMPLE_RATE
        for decay in (12.0, 18.0, 26.0):
            r = rng.standard_normal(4800).astype(np.float32) * np.exp(-t * decay)
            r[0] = 1.0
            rirs.append(r / np.sqrt(np.sum(r * r)))

    so = ort.SessionOptions()
    so.intra_op_num_threads = args.threads
    so.inter_op_num_threads = 1
    enc = ort.InferenceSession(str(args.encoder), sess_options=so, providers=["CPUExecutionProvider"])

    # 1. Load leak-free grouped multilingual negative speech/ambient clips.
    neg_dirs = [args.bench_cache / "data", *args.extra_neg_dirs]
    bg_grouped = base_pack.load_background_clips(neg_dirs, max_neg_hours=args.max_neg_hours)
    if not bg_grouped:
        raise SystemExit(f"No negative audio clips found under {[str(d) for d in neg_dirs]}")

    group_order: dict[str, int] = {}
    for gid, _ in bg_grouped:
        group_order.setdefault(gid, len(group_order))
    if len(group_order) < 2:
        raise SystemExit(
            f"Need at least 2 independent negative background groups for disjoint train/val split, got {len(group_order)}"
        )
    tr_clean: list[np.ndarray] = []
    va_clean: list[np.ndarray] = []
    n_groups = len(group_order)
    val_group_cutoff = max(1, (n_groups * 6) // 10)
    if val_group_cutoff >= n_groups:
        val_group_cutoff = n_groups - 1
    for gid, clip in bg_grouped:
        gidx = group_order[gid]
        if (gidx % 10 < 6 and n_groups >= 10) or (n_groups < 10 and gidx < val_group_cutoff):
            tr_clean.append(clip)
        else:
            va_clean.append(clip)
    assert tr_clean and va_clean, "disjoint group split must produce non-empty train and val sets"

    tr_rir_kitchen = [
        base_pack.add_true_snr_noise(
            np.convolve(x, rirs[i % len(rirs)], mode="full")[: len(x)],
            [10.0, 5.0, 0.0][i % 3],
            rng,
            noise_kind="kitchen" if i % 2 == 0 else "pink",
        )
        for i, x in enumerate(tr_clean)
    ]
    tr_tv = [
        base_pack.make_tv_babble(tr_clean, base_pack.MAX_CLIP_SAMPLES, rirs, rng)
        for _ in range(max(16, min(160, len(tr_clean) // 6)))
    ]
    tr_ambient = [base_pack.make_kitchen_noise(32000, rng) * float(rng.uniform(0.03, 0.14)) for _ in range(24)] + [
        base_pack.make_quiet_room_hum(32000, rng) for _ in range(24)
    ]
    tr_bg = tr_clean + tr_rir_kitchen + tr_tv + tr_ambient

    va_rir_kitchen = [
        base_pack.add_true_snr_noise(
            np.convolve(x, rirs[(i + 5) % len(rirs)], mode="full")[: len(x)],
            [10.0, 5.0, 0.0][i % 3],
            rng,
            noise_kind="kitchen" if i % 2 == 0 else "pink",
        )
        for i, x in enumerate(va_clean)
    ]
    va_tv = [
        base_pack.make_tv_babble(va_clean, base_pack.MAX_CLIP_SAMPLES, rirs, rng)
        for _ in range(max(24, min(220, len(va_clean) // 4)))
    ]
    va_ambient = [base_pack.make_kitchen_noise(32000, rng) * float(rng.uniform(0.03, 0.14)) for _ in range(32)] + [
        base_pack.make_quiet_room_hum(32000, rng) for _ in range(24)
    ]
    va_bg = va_clean + va_rir_kitchen + va_tv + va_ambient
    va_neg_hours = sum(len(c) for c in va_bg) / (SAMPLE_RATE * 3600.0)

    tr_neg_feats = [e for x in tr_bg for e in base_pack.extract_pyramid_windows(enc, x)]
    va_neg_mats: list[np.ndarray] = []
    for x in va_bg:
        fs = base_pack.extract_pyramid_windows(enc, x)
        if fs:
            va_neg_mats.append(np.stack(fs, axis=0))

    idx_bank = np.linspace(0, len(tr_neg_feats) - 1, min(512, len(tr_neg_feats))).astype(int)
    bank_arr = np.stack([tr_neg_feats[i] for i in idx_bank], axis=0)
    log(
        f"Encoded background corpus: train={len(tr_neg_feats)} wins, "
        f"val={va_neg_hours:.2f}h ({len(va_neg_mats)} clips)"
    )

    probes_dir = args.out_dir / "probes"
    probes_dir.mkdir(parents=True, exist_ok=True)

    # =========================================================================
    # 2. Compile `.qturn` (`QTR1` — Trilingual End-of-Turn Pause Probe)
    # =========================================================================
    log("\n=== Compiling probes/turn.qturn (QTR1, 45 KB) ===")
    x_tr_turn: list[np.ndarray] = []
    y_tr_turn: list[int] = []
    x_va_turn: list[np.ndarray] = []
    y_va_turn: list[int] = []

    def add_turn_clip(clip: np.ndarray, label: int, is_val: bool, idx: int) -> None:
        tail_sil = np.zeros(int(0.14 * SAMPLE_RATE), dtype=np.float32)  # matches 100-140 ms local VAD EOS
        clean = np.concatenate([clip, tail_sil])
        far = np.convolve(clean, rirs[idx % len(rirs)], mode="full")[: len(clean)].astype(np.float32)
        noisy = base_pack.add_true_snr_noise(
            far,
            [12.0, 8.0, 5.0][idx % 3],
            rng,
            noise_kind="kitchen" if idx % 2 == 0 else "pink",
        )
        dst_x = x_va_turn if is_val else x_tr_turn
        dst_y = y_va_turn if is_val else y_tr_turn
        for aug in (clean, noisy):
            emb = extract_last_turn_embedding(enc, aug)
            if emb is not None:
                dst_x.append(emb)
                dst_y.append(label)

    for pi, (lang, phrase) in enumerate(TURN_COMPLETE_PHRASES):
        voices = TURN_VOICES[lang]
        # Disjoint voice/phrase split for validation: Tessa (EN) or every 4th phrase + distinct warp
        rates = [165, None, 200] if len(voices) > 1 else [150, 175, 200]
        for vi, v in enumerate(voices):
            is_val = (len(voices) > 1 and vi == len(voices) - 1) or (len(voices) == 1 and pi % 4 == 0)
            for ri, rate in enumerate(rates if not is_val else [None]):
                raw = base_pack.trim_silence(base_pack.synth_macos_tts(phrase, v, rate, pad_samp=400))
                factors = [0.90, 1.0, 1.12] if not is_val else [0.94, 1.06]
                for fi, fac in enumerate(factors):
                    w = base_pack.resample_speed_pitch(raw, fac)
                    add_turn_clip(w, 1, is_val, pi + vi + ri + fi)
                    # Hard mid-utterance cut (42-62%): captures abrupt pause/unfinished word prosody
                    if len(w) > int(0.95 * SAMPLE_RATE):
                        cut_frac = 0.52 if is_val else float(rng.uniform(0.42, 0.62))
                        add_turn_clip(w[: int(len(w) * cut_frac)], 0, is_val, pi + vi + fi + 7)

    for pi, (lang, phrase) in enumerate(TURN_INCOMPLETE_PHRASES):
        voices = TURN_VOICES[lang]
        rates = [165, None, 200] if len(voices) > 1 else [150, 175, 200]
        for vi, v in enumerate(voices):
            is_val = (len(voices) > 1 and vi == len(voices) - 1) or (len(voices) == 1 and pi % 4 == 0)
            for ri, rate in enumerate(rates if not is_val else [None]):
                raw = base_pack.trim_silence(base_pack.synth_macos_tts(phrase, v, rate, pad_samp=400))
                factors = [0.90, 1.0, 1.12] if not is_val else [0.94, 1.06]
                for fi, fac in enumerate(factors):
                    w = base_pack.resample_speed_pitch(raw, fac)
                    add_turn_clip(w, 0, is_val, pi + vi + ri + fi + 3)

    # Natural continuation prosody: synthesize full 2-clause sentence & slice at comma boundary (~42-50%)
    for pi, (lang, phrase) in enumerate(TURN_COMPOUND_CLAUSES):
        voices = TURN_VOICES[lang]
        for vi, v in enumerate(voices):
            is_val = (len(voices) > 1 and vi == len(voices) - 1) or (len(voices) == 1 and pi % 3 == 0)
            raw = base_pack.trim_silence(base_pack.synth_macos_tts(phrase, v, None, pad_samp=400))
            for fi, fac in enumerate([0.92, 1.0, 1.09] if not is_val else [0.96, 1.05]):
                w = base_pack.resample_speed_pitch(raw, fac)
                if len(w) > int(1.2 * SAMPLE_RATE):
                    # Slice near the natural comma pause energy dip in [35%..58%] of the clip
                    lo, hi = int(len(w) * 0.35), int(len(w) * 0.58)
                    step = 320
                    energies = [float(np.mean(w[s : s + step] ** 2)) for s in range(lo, hi - step, step)]
                    if energies:
                        cut = lo + int(np.argmin(energies)) * step + step // 2
                        add_turn_clip(w[:cut], 0, is_val, pi + vi + fi + 11)

    # Class 2 (Noise): real background embeddings (strictly disjoint train vs val!)
    n_tr_noise = min(len(tr_neg_feats), max(400, len(y_tr_turn) // 2))
    for i in np.linspace(0, len(tr_neg_feats) - 1, n_tr_noise).astype(int):
        x_tr_turn.append(tr_neg_feats[int(i)])
        y_tr_turn.append(2)
    va_noise_pool = [row for mat in va_neg_mats for row in mat]
    n_va_noise = min(len(va_noise_pool), max(300, len(y_va_turn) // 2))
    for i in np.linspace(0, len(va_noise_pool) - 1, n_va_noise).astype(int):
        x_va_turn.append(va_noise_pool[int(i)])
        y_va_turn.append(2)

    x_tr_t = np.stack(x_tr_turn, axis=0)
    y_tr_t = np.array(y_tr_turn, dtype=np.int64)
    x_va_t = np.stack(x_va_turn, axis=0)
    y_va_t = np.array(y_va_turn, dtype=np.int64)

    # Balanced class weights so Incomplete / Complete / Noise get equal mass
    counts = np.bincount(y_tr_t, minlength=QTURN_NUM_CLASSES).astype(np.float64)
    cls_w = len(y_tr_t) / (QTURN_NUM_CLASSES * np.maximum(counts, 1.0))
    sw_t = cls_w[y_tr_t]

    w_turn, b_turn = fit_multiclass_logreg(x_tr_t, y_tr_t, sw_t, n_classes=QTURN_NUM_CLASSES, lam=12.0)
    va_logits = x_va_t.astype(np.float64) @ w_turn.astype(np.float64).T + b_turn.astype(np.float64)[None, :]
    va_probs = softmax_rows(va_logits)
    turn_cal = calibrate_qturn_thresholds(va_probs, y_va_t, max_complete_false_hold=args.max_complete_false_hold)

    qturn_path = probes_dir / "turn.qturn"
    write_qturn(
        qturn_path,
        weights=w_turn,
        biases=b_turn,
        hold_prob_threshold=turn_cal["hold_prob_threshold"],
        hold_margin=turn_cal["hold_margin"],
        max_hold_ms=QTURN_DEFAULT_MAX_HOLD_MS,
    )
    # Re-validate the exact serialized QTR1 artifact against the false-hold contract.
    parsed_qturn = read_qturn(qturn_path)
    ser_logits = (
        x_va_t.astype(np.float64) @ parsed_qturn["weights"].astype(np.float64).T
        + parsed_qturn["biases"].astype(np.float64)[None, :]
    )
    ser_probs = softmax_rows(ser_logits)
    ser_hold = (
        (ser_probs[:, 0] >= float(parsed_qturn["hold_prob_threshold"]))
        & ((ser_probs[:, 0] - ser_probs[:, 1]) >= float(parsed_qturn["hold_margin"]))
        & (ser_probs[:, 0] >= ser_probs[:, 2])
    )
    ser_comp_fh = float(np.mean(ser_hold[y_va_t == 1]))
    if ser_comp_fh > args.max_complete_false_hold + 1e-9:
        qturn_path.unlink(missing_ok=True)
        raise SystemExit(
            f"Serialized turn.qturn violated max_complete_false_hold ({ser_comp_fh:.3f} > {args.max_complete_false_hold:.3f})"
        )
    log(
        f"Compiled {qturn_path.name} ({qturn_path.stat().st_size} B) | "
        f"3way={turn_cal['val_3way_acc']*100:.1f}% speech_turn={turn_cal['val_speech_turn_acc']*100:.1f}% "
        f"inc_hold_rec={turn_cal['val_incomplete_hold_recall']*100:.1f}% "
        f"comp_false_hold={turn_cal['val_complete_false_hold_rate']*100:.1f}% "
        f"noise_false_hold={turn_cal['val_noise_false_hold_rate']*100:.1f}% | "
        f"thr={turn_cal['hold_prob_threshold']:.2f} margin={turn_cal['hold_margin']:.2f}"
    )

    # =========================================================================
    # 3. Compile `.qcmd` (`QCM1` — 14 Per-Language Reflex Command Probes)
    # =========================================================================
    log("\n=== Compiling probes/reflex.qcmd (QCM1, 14 EN/HE/RU probes) ===")
    qcmd_entries: list[dict[str, object]] = []
    qcmd_reports: list[dict[str, object]] = []

    for spec in QCMD_SPECS:
        pid = str(spec["id"])
        cmd_kind = int(spec["command_kind"])
        phrase = str(spec["phrase"])
        lang = str(spec["lang"])
        voices = list(spec["voices"])
        rates = [150, None, 205] if len(voices) > 1 else [145, 165, 185, 205, 225]

        pos_tr: list[np.ndarray] = []
        pos_va: list[np.ndarray] = []
        for vi, v in enumerate(voices):
            for ri, rate in enumerate(rates):
                c = base_pack.trim_silence(base_pack.synth_macos_tts(phrase, v, rate, pad_samp=600))
                factors = [0.90, 1.0, 1.11] if len(voices) > 1 else [0.87, 0.94, 1.0, 1.07, 1.14]
                for fi, fac in enumerate(factors):
                    w = base_pack.resample_speed_pitch(c, fac)
                    pad_l = np.zeros(int(rng.integers(800, 3200)), dtype=np.float32)
                    pad_r = np.zeros(int(rng.integers(800, 4000)), dtype=np.float32)
                    standalone = np.concatenate([pad_l, w, pad_r])
                    is_val = (len(voices) > 1 and vi == len(voices) - 1) or (
                        len(voices) == 1 and (ri + fi) % 4 == 0
                    )
                    far = np.convolve(standalone, rirs[(vi + ri + fi) % len(rirs)], mode="full")[
                        : len(standalone) + 1200
                    ].astype(np.float32)
                    noisy = base_pack.add_true_snr_noise(
                        far,
                        [10.0, 5.0, 0.0][(vi + ri + fi) % 3],
                        rng,
                        noise_kind="kitchen" if (vi + ri) % 2 == 0 else "pink",
                    )
                    for aug in (standalone, far, noisy):
                        fs = base_pack.extract_pyramid_windows(enc, aug)[:3]
                        if not fs:
                            continue
                        if is_val:
                            pos_va.append(np.stack(fs, axis=0))
                        else:
                            pos_tr.extend(fs)

        hard_tr: list[np.ndarray] = []
        va_conf_mats: list[np.ndarray] = []
        # Own phonetic confusers + every OTHER reflex command (prevents VolUp <-> VolDown / Stop bleed)
        for hi, hn in enumerate(spec["hard_neg"]):
            for vi, v in enumerate(voices[: min(3, len(voices))]):
                hc = base_pack.synth_macos_tts(str(hn), v, pad_samp=1200)
                hard_tr.extend(base_pack.extract_pyramid_windows(enc, hc))
                hc_rir = np.convolve(hc, rirs[(hi + vi + 1) % len(rirs)], mode="full")[
                    : len(hc) + 800
                ].astype(np.float32)
                hard_tr.extend(base_pack.extract_pyramid_windows(enc, hc_rir))
                if vi == 0:
                    hc_val = base_pack.add_true_snr_noise(
                        np.convolve(
                            base_pack.resample_speed_pitch(hc, 0.93 if hi % 2 == 0 else 1.07),
                            rirs[hi % len(rirs)],
                            mode="full",
                        )[: len(hc) + 800].astype(np.float32),
                        5.0,
                        rng,
                        noise_kind="kitchen",
                    )
                    fs = base_pack.extract_pyramid_windows(enc, hc_val)
                    if fs:
                        va_conf_mats.append(np.stack(fs, axis=0))

        for ci, other in enumerate(QCMD_SPECS):
            if int(other["command_kind"]) == cmd_kind:
                continue
            ov = str(other["voices"][0])
            hc = base_pack.synth_macos_tts(str(other["phrase"]), ov, pad_samp=1200)
            hard_tr.extend(base_pack.extract_pyramid_windows(enc, hc))
            hc_val = np.convolve(
                base_pack.resample_speed_pitch(hc, 0.95), rirs[ci % len(rirs)], mode="full"
            )[: len(hc) + 800].astype(np.float32)
            fs = base_pack.extract_pyramid_windows(enc, hc_val)
            if fs:
                va_conf_mats.append(np.stack(fs, axis=0))

        w_vec, bias = base_pack.fit_logreg(pos_tr, tr_neg_feats, hard_tr, hard_w=8.0, lam=20.0)
        bank_max = float(np.max(bank_arr @ w_vec + bias))
        va_neg_scores = [mat @ w_vec + bias for mat in va_neg_mats]
        va_conf_peaks = np.array(
            [float(np.max(mat @ w_vec + bias)) for mat in va_conf_mats], dtype=np.float64
        )
        va_pos_peaks = np.array(
            [float(np.max(mat @ w_vec + bias)) for mat in pos_va], dtype=np.float64
        )
        cal = base_pack.calibrate_threshold(
            va_neg_scores=va_neg_scores,
            va_neg_hours=va_neg_hours,
            va_confuser_peaks=va_conf_peaks,
            va_pos_peaks=va_pos_peaks,
            bank_max=bank_max,
            target_faph=args.target_faph,
        )
        # Floor calibrated logit strictly above 0.0 (P > 0.51) so negative logits never leak
        # across reflex commands on unseen speakers.
        thr = max(float(cal["threshold"]), 0.05)
        cal["threshold"] = thr
        cal["confuser_fa"] = int(np.sum(va_conf_peaks >= thr)) if len(va_conf_peaks) else 0
        cal["val_pos_misses"] = int(np.sum(va_pos_peaks < thr)) if len(va_pos_peaks) else 0
        cal["frr"] = float(cal["val_pos_misses"]) / max(1, len(va_pos_peaks))
        qcmd_entries.append({
            "command_kind": cmd_kind,
            "id": pid,
            "language_hint": lang,
            "threshold": thr,
            "media_delta": 0.05,
            "sens_delta": 0.20,
            "bias": bias,
            "weights": w_vec,
        })
        qcmd_reports.append({
            "id": pid,
            "command": CMD_NAMES[cmd_kind],
            "phrase": phrase,
            "language_hint": lang,
            **cal,
        })
        log(
            f"Compiled {pid:18s} ({CMD_NAMES[cmd_kind]:8s}/{lang}) | "
            f"FAPH={cal['faph']:.3f}/h ({cal['va_fa']}/{cal['va_hours']:.2f}h) "
            f"FRR={cal['frr']*100:.1f}% ({cal['val_pos_misses']}/{cal['val_pos_total']}) "
            f"conf_fa={cal['confuser_fa']}/{cal['confuser_total']} | thr={thr:+.3f} pos_p10={cal['pos_p10']:+.3f}"
        )

    qcmd_path = probes_dir / "reflex.qcmd"
    write_qcmd(qcmd_path, qcmd_entries)
    log(f"Wrote {qcmd_path} ({qcmd_path.stat().st_size} B, {len(qcmd_entries)} probes)")

    summary = {
        "qturn": {
            "artifact": "probes/turn.qturn",
            "bytes": qturn_path.stat().st_size,
            "train_samples": int(len(y_tr_t)),
            "val_samples": int(len(y_va_t)),
            **turn_cal,
        },
        "qcmd": {
            "artifact": "probes/reflex.qcmd",
            "bytes": qcmd_path.stat().st_size,
            "target_faph": float(args.target_faph),
            "val_neg_hours": round(float(va_neg_hours), 4),
            "probes": qcmd_reports,
        },
    }
    summary_path = args.summary_json or (args.out_dir / "probes_calibration_summary.json")
    summary_path.parent.mkdir(parents=True, exist_ok=True)
    summary_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if args.json:
        print(json.dumps(summary, indent=2, ensure_ascii=False), flush=True)
    else:
        print("PROBES_CALIBRATION_SUMMARY_JSON: " + json.dumps(summary, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
