#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""
Train, quantize, and export Project Quack microWakeWord v2 streaming INT8 stopword models
(`stop.tflite`, `basta.tflite`, and `snooze.tflite`) compatible with `crates/wakeword/src/mww_shim.cc`.

Pipeline (3 decoupled stages so PyTorch GPU training and TF/TFLite INT8 export can each
use their own Python environment cleanly):
  1. `corpus`:   Generate multi-accent EN/HE/RU + child-voice positives and hard negatives
                 (phonetic near-neighbors, multilingual chatter, baby babbles, kitchen noise,
                 alarm bells) with strictly disjoint train vs held-out eval voices, and
                 extract exact `pymicro-features` 40-bin int8/float feature banks.
  2. `train`:    Train a causal 5-layer StreamingMixedNet (BatchNorm + SpecAugment +
                 asymmetric focal + hard-negative peak mining) in PyTorch (CUDA or CPU),
                 fold BatchNorm into Conv/DWConv weights, and save `weights.npz`.
  3. `export`:   Load `weights.npz` into an identical TensorFlow `tf.Module` with
                 `tf.Variable` ring buffers, verify <1e-4 float parity, export a full-INT8
                 streaming `.tflite` (`int8` input [1,3,40] scale=26/255 zp=-128, `uint8`
                 output [1,1], <=60 KiB, zero unsupported ops), sweep operating point on
                 validation features, and emit the microWakeWord v2 `.json` manifest.

All generated model artifacts are licensed CC0-1.0 / Apache-2.0 clean and contain zero
private household data.
"""

from __future__ import annotations

import argparse
import asyncio
import concurrent.futures
import io
import json
import math
import os
import subprocess
import sys
import urllib.request
from pathlib import Path

import numpy as np

SAMPLE_RATE = 16_000
N_FEATURES = 40
STRIDE = 3
STEP_SAMPLES = 160  # 10 ms at 16 kHz
FEATURE_SCALE_MAX = 26.0

# Exact op set registered in crates/wakeword/src/mww_shim.cc
MWW_ALLOWED_OPS = {
    "CALL_ONCE",
    "VAR_HANDLE",
    "RESHAPE",
    "READ_VARIABLE",
    "STRIDED_SLICE",
    "CONCATENATION",
    "ASSIGN_VARIABLE",
    "CONV_2D",
    "MUL",
    "ADD",
    "MEAN",
    "FULLY_CONNECTED",
    "LOGISTIC",
    "QUANTIZE",
    "DEPTHWISE_CONV_2D",
    "AVERAGE_POOL_2D",
    "MAX_POOL_2D",
    "PAD",
    "PACK",
    "SPLIT_V",
    "DELEGATE",
}

# Architecture constants (matched to stop.tflite's proven <=55 KiB / <=28 KiB arena envelope)
ARCH = dict(stride=STRIDE, n_feat=N_FEATURES, c0=36, c1=64, c2=64, c3=64, head_steps=8)

# ---------------------------------------------------------------------------
# Strictly disjoint speaker splits (zero voice overlap between train & eval!)
# ---------------------------------------------------------------------------

KOKORO_TRAIN_VOICES = [
    "af_alloy", "af_aoede", "af_bella", "af_heart", "af_jadzia", "af_jessica",
    "af_kore", "af_nicole", "af_nova", "af_river", "af_sarah", "af_sky",
    "am_adam", "am_echo", "am_eric", "am_fenrir", "am_liam", "am_michael",
    "am_onyx", "am_puck", "am_santa",
    "bf_alice", "bf_emma", "bf_isabella",
    "bm_daniel", "bm_fable", "bm_george",
    "ef_dora", "em_alex", "ff_siwis",
    "hf_alpha", "hf_beta", "hm_omega", "hm_psi",
    "if_sara", "im_nicola",
    "jf_alpha", "jm_kumo",
    "pf_dora", "pm_alex",
    "zf_xiaobei", "zm_yunjian",
]

KOKORO_EVAL_VOICES = [
    "af_v0bella", "am_v0adam", "bf_lily", "bm_lewis",
]

EDGE_TRAIN_EN_VOICES = [
    "en-US-AvaNeural", "en-US-AndrewNeural", "en-US-EmmaNeural", "en-US-BrianNeural",
    "en-US-AriaNeural", "en-US-ChristopherNeural", "en-US-EricNeural", "en-US-JennyNeural",
    "en-US-GuyNeural", "en-US-MichelleNeural", "en-US-RogerNeural", "en-US-SteffanNeural",
    "en-US-AndrewMultilingualNeural", "en-US-EmmaMultilingualNeural",
    "en-GB-LibbyNeural", "en-GB-RyanNeural", "en-GB-SoniaNeural",
    "en-AU-NatashaNeural", "en-AU-WilliamMultilingualNeural",
    "en-IN-NeerjaNeural", "en-IN-NeerjaExpressiveNeural", "en-IN-PrabhatNeural",
    "en-CA-ClaraNeural", "en-CA-LiamNeural",
    "en-IE-ConnorNeural", "en-IE-EmilyNeural",
    "en-ZA-LeahNeural", "en-ZA-LukeNeural",
    "en-SG-LunaNeural", "en-SG-WayneNeural",
    "en-HK-YanNeural", "en-HK-SamNeural",
    "en-PH-JamesNeural", "en-PH-RosaNeural",
    "en-NG-AbeoNeural", "en-NG-EzinneNeural",
    "en-KE-AsiliaNeural", "en-KE-ChilembaNeural",
]

EDGE_TRAIN_CHILD_VOICES = ["en-US-AnaNeural"]
EDGE_TRAIN_HE_VOICES = [
    "he-IL-HilaNeural",
    "en-US-AndrewMultilingualNeural",
    "en-US-EmmaMultilingualNeural",
    "en-AU-WilliamMultilingualNeural",
    "it-IT-GiuseppeMultilingualNeural",
    "ko-KR-HyunsuMultilingualNeural",
    "pt-BR-ThalitaMultilingualNeural",
]
EDGE_TRAIN_RU_VOICES = [
    "ru-RU-SvetlanaNeural",
    "en-US-AndrewMultilingualNeural",
    "en-US-EmmaMultilingualNeural",
    "en-AU-WilliamMultilingualNeural",
    "it-IT-GiuseppeMultilingualNeural",
    "ko-KR-HyunsuMultilingualNeural",
    "pt-BR-ThalitaMultilingualNeural",
]

EDGE_EVAL_EN_VOICES = [
    "en-US-AvaMultilingualNeural",
    "en-US-BrianMultilingualNeural",
    "en-GB-ThomasNeural",
    "en-NZ-MollyNeural",
    "en-NZ-MitchellNeural",
]
EDGE_EVAL_CHILD_VOICES = ["en-GB-MaisieNeural"]
EDGE_EVAL_HE_VOICES = ["he-IL-AvriNeural"]
EDGE_EVAL_RU_VOICES = ["ru-RU-DmitryNeural"]

# Positive utterance variants
POS_PHRASES = {
    "hey_quack": {
        "en": ["Hey Quack", "Hey, Quack!", "Hey Quack?", "Hey quack.", "Hey... Quack"],
        "he": ["היי קוואק", "היי, קוואק!", "היי קואק", "Hey Quack", "היי קוואק?"],
        "ru": ["Хей Квак", "Хей, Квак!", "Эй Квак", "Hey Quack", "Хей квак?"],
    },
    "snooze": {
        "en": ["Snooze", "Snooze!", "Snooze.", "Snooze?"],
        "he": ["Snooze", "סנוז", "סנוז!"],
        "ru": ["Snooze", "Снуз", "Снуз!"],
    },
}

# Hard negative phrases (strictly partitioned into TRAIN vs EVAL!)
NEG_PHRASES_EN_TRAIN = [
    # Phonetic near-neighbors for "Hey Quack"
    "hey guys", "hey back", "hey jack", "hey max", "hey mac", "hey black",
    "hey track", "hey pack", "hey stack", "hey zach", "hey mark", "hey mom",
    "hey dad", "hey look", "hey what", "hey there", "hey wait", "hey quick",
    "hey clock", "hey cook", "hey duck", "hey clark", "hey alfred", "hey google",
    "hey siri", "hey alexa", "okay cool", "okay quick", "okay back", "okay alfred",
    "what's that", "quack", "quack quack", "the duck says quack", "hey",
    "crack", "snack", "track", "quick", "take back", "pay back", "way back",
    "say what", "a quick snack", "wake up", "make coffee", "check the clock",
    "black cat", "backpack", "hey can you pass the salt", "hey where are my keys",
    "hey kids dinner is ready", "hey turn down the volume",
    "hey craig", "hey greg", "hey chris", "hey kate", "hey kurt", "hey carl",
    "hey grab that", "hey grab a snack", "hey crack open the window", "hey pack up",
    "hey check this out", "hey wake up", "hey make some tea", "hey take a look",
    "hey walk over here", "hey talk to me", "hey lock the door", "hey knock first",
    "hey block that", "hey rock on", "hey shock", "hey clap", "hey glad",
    "hey quiet down", "hey quite nice", "hey question", "hey quarter",
    "okay cool", "okay cool thanks", "okay cool let's start", "okay call him",
    "okay cold water", "okay come here", "okay clock is set", "okay good job",
    "okay go ahead", "okay clean up", "okay close it", "okay class",
    # Phonetic near-neighbors for "Snooze"
    "news", "the news", "good news", "shoes", "new shoes", "choose", "lose",
    "blues", "cruise", "bruise", "smooth", "smoothie", "move", "noon", "soon",
    "too soon", "spoon", "soup", "sneeze", "squeeze", "snow", "slow", "close",
    "those", "nose", "use", "whose", "excuse", "excuse me", "stop", "pause",
    "cancel", "dismiss", "mute", "quiet", "turn off", "music", "timer", "alarm",
    "five minutes", "ten minutes", "snore", "noodles", "scoop", "school", "cool",
    "pool", "zoo", "two", "new", "stew", "sooner", "snoop", "loose", "goose",
    "noose", "moose", "juice", "truce", "spruce", "fuse", "amuse", "confuse",
    "refuse", "ooze", "booze", "schmooze", "snug", "snakes", "snout", "snew",
    "moon", "tune", "june", "dune", "soon enough", "smooth jazz", "blue shoes",
    "choose wisely", "don't lose it", "the noon train", "snow storm", "slow down",
    "close the door", "blow your nose", "fresh juice", "ice cubes",
    # General kitchen & household English conversation
    "can you pass me the olive oil please",
    "did we run out of milk this morning",
    "the pasta water is boiling over right now",
    "what time does school start tomorrow morning",
    "please put the plates in the dishwasher",
    "i think it might rain later this afternoon",
    "let me check the oven for five more minutes",
    "we should buy apples bread and coffee today",
    "do not forget to lock the front door tonight",
    "the soup tastes great with a little pepper",
    "how long has the laundry been running",
    "let's play some music while we cook dinner",
    "where did you put the wooden cutting board",
    "could you turn on the kitchen light please",
    "good morning everyone how did you sleep",
    "good night sweet dreams see you tomorrow",
    "the kettle is whistling on the stove",
    "remember to feed the dog before leaving",
    "let us wash the strawberries and grapes",
    "who left their backpack near the kitchen counter",
]

NEG_PHRASES_EN_EVAL = [
    # Completely unseen phonetic near-neighbors & kitchen sentences
    "hey guys what's for dinner", "okay cool let's go", "hey back up a little",
    "what's that noise in the kitchen", "quack goes the little rubber duck",
    "hey grab a quick snack before leaving", "hey clark did you see my jacket",
    "breaking news on the radio", "put on your running shoes please",
    "which movie should we choose tonight", "we might lose track of time",
    "bless you that was a loud sneeze", "squeeze some fresh lemon on the salad",
    "close the window it is getting cold", "pass me a spoon for the soup",
    "the smoothie is ready on the counter", "stop the timer right now",
    "cancel the morning alarm please", "excuse me can I get past you",
    "did you hear the oven beep just now",
    "please wipe the table before we eat lunch",
    "I left my backpack next to the staircase",
    "wake up early so we don't miss the train",
    "make a fresh pot of coffee for everyone",
]

NEG_PHRASES_HE_TRAIN = [
    "היי מה קורה", "איזה קול", "נסעתי", "היי אבא", "היי אמא", "היי כולם",
    "היי תראה רגע", "קוואק", "היי", "מה נשמע בבית", "בוא לאכול ארוחת ערב",
    "תודה רבה לך", "שנייה אחת אני כבר בא", "כמה זמן נשאר לטיימר",
    "תכבה את האור במטבח", "איזה יום יפה היום", "אל תשכח לקחת מים",
    "סגרתי את החלון", "נראה לי שזה מוכן", "איפה השלט של המזגן",
    "עצור את השעון", "בסדר גמור הבנתי", "רגע רגע חכה לי", "סגור את הדלת",
]

NEG_PHRASES_HE_EVAL = [
    "היי מה קורה איתך היום", "איזה קול חזק יש לזה", "נסעתי בבוקר לעבודה",
    "קוואק של ברווז באמבטיה", "היי בוא רגע למטבח", "תכבה בבקשה את האזעקה",
    "עוד חמש דקות האוכל מוכן", "בוקר טוב לכולם מה שותים היום",
    "שכחתי איפה שמתי את המפתחות", "בוא נשים קצת מוזיקה ברקע",
]

NEG_PHRASES_RU_TRAIN = [
    "привет как дела", "эй подожди минуту", "какой классный день",
    "квас на столе", "квартира готова", "квак", "хей", "так так так",
    "иди кушать ужин готов", "подожди секунду я сейчас", "хорошо ладно спасибо",
    "сколько времени осталось", "выключи свет на кухне", "снизу лежит книга",
    "сразу после обеда", "нужно купить молоко", "что ты там делаешь",
    "давай посмотрим вместе", "хватит уже шуметь", "закрой пожалуйста окно",
]

NEG_PHRASES_RU_EVAL = [
    "привет как дела на кухне", "эй посмотри сюда скорее", "квас холодный в холодильнике",
    "квак говорит утёнок", "снизу стоит кастрюля с супом", "сразу выключи будильник",
    "доброе утро всем пора вставать", "где лежат ключи от машины",
    "подожди пять минут чайник закипит", "спасибо большое за вкусный обед",
]

NEG_BABBLES_TRAIN = [
    "aga", "agu", "gaga", "baba", "mama", "dada", "goo goo ga ga",
    "kaka", "kwa", "ahaha", "waaah", "uh oh", "bubu", "papa", "nana",
    "aga agu gaga", "ba ba ba ma ma", "da da goo goo", "kwa kwa ba",
]

NEG_BABBLES_EVAL = [
    "aga agu", "gaga baba", "mama dada goo", "kwa ba agu", "uh oh ahaha", "bubu gaga",
]


# ---------------------------------------------------------------------------
# Audio utilities (16 kHz mono float32 in [-1, 1] / int16)
# ---------------------------------------------------------------------------


def decode_audio_bytes_to_16k(raw_bytes: bytes, fmt: str = "wav") -> np.ndarray:
    """Decode WAV/MP3 bytes to mono 16 kHz float32 ndarray in [-1, 1]."""
    import struct
    from scipy.signal import resample_poly

    if fmt == "wav":
        # Pure-Python thread-safe PCM16 WAV parser (handles streaming 0xFFFFFFFF RIFF headers).
        if len(raw_bytes) < 44 or raw_bytes[:4] != b"RIFF" or raw_bytes[8:12] != b"WAVE":
            raise ValueError(f"invalid WAV header ({len(raw_bytes)} B)")
        pos = 12
        sr = 24_000
        ch = 1
        pcm_bytes = None
        while pos + 8 <= len(raw_bytes):
            cid = raw_bytes[pos : pos + 4]
            csize = struct.unpack_from("<I", raw_bytes, pos + 4)[0]
            pos += 8
            if cid == b"fmt " and pos + 16 <= len(raw_bytes):
                _, ch, sr = struct.unpack_from("<HHI", raw_bytes, pos)
                pos += csize + (csize & 1)
            elif cid == b"data":
                end = len(raw_bytes) if csize == 0xFFFFFFFF else min(len(raw_bytes), pos + csize)
                pcm_bytes = raw_bytes[pos:end]
                break
            else:
                if csize == 0xFFFFFFFF:
                    break
                pos += csize + (csize & 1)
        if not pcm_bytes:
            raise ValueError("WAV missing data chunk")
        n_bytes = len(pcm_bytes) - (len(pcm_bytes) % (2 * ch))
        audio = np.frombuffer(pcm_bytes[:n_bytes], dtype="<i2").astype(np.float32) / 32768.0
        if ch > 1:
            audio = audio.reshape(-1, ch).mean(axis=1)
    else:
        import soundfile as sf

        audio, sr = sf.read(io.BytesIO(raw_bytes), dtype="float32")
        if audio.ndim > 1:
            audio = audio.mean(axis=1)

    if sr != SAMPLE_RATE:
        g = math.gcd(sr, SAMPLE_RATE)
        audio = resample_poly(audio, SAMPLE_RATE // g, sr // g).astype(np.float32)
    return np.clip(audio, -1.0, 1.0).astype(np.float32)


def trim_silence(audio: np.ndarray, pad_samples: int = 800, thresh_rel: float = 0.03) -> tuple[np.ndarray, int]:
    """Trim leading/trailing silence and return `(trimmed_audio, speech_end_sample)`."""
    if len(audio) < 320:
        return audio, len(audio)
    peak = float(np.max(np.abs(audio)))
    if peak < 1e-4:
        return audio, len(audio)
    win = 160
    n_frames = len(audio) // win
    rms = np.sqrt(np.mean(audio[: n_frames * win].reshape(n_frames, win) ** 2, axis=1))
    active = np.where(rms > peak * thresh_rel)[0]
    if len(active) == 0:
        return audio, len(audio)
    start = max(0, int(active[0]) * win - pad_samples)
    speech_end = min(len(audio), (int(active[-1]) + 1) * win)
    end = min(len(audio), speech_end + pad_samples)
    return audio[start:end].copy(), int(speech_end - start)


def kokoro_tts(text: str, voice: str, speed: float = 1.0, url: str = "http://127.0.0.1:8880/v1/audio/speech") -> np.ndarray:
    payload = json.dumps({
        "model": "kokoro",
        "input": text,
        "voice": voice,
        "response_format": "wav",
        "speed": float(speed),
    }).encode("utf-8")
    req = urllib.request.Request(url, data=payload, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        return decode_audio_bytes_to_16k(resp.read(), fmt="wav")


async def edge_tts_async(text: str, voice: str, rate: str = "+0%", pitch: str = "+0Hz") -> np.ndarray:
    import edge_tts

    comm = edge_tts.Communicate(text, voice, rate=rate, pitch=pitch)
    chunks = []
    async for chunk in comm.stream():
        if chunk["type"] == "audio":
            chunks.append(chunk["data"])
    if not chunks:
        raise RuntimeError(f"edge_tts returned empty audio for {voice!r} / {text!r}")
    return decode_audio_bytes_to_16k(b"".join(chunks), fmt="mp3")


def pitch_shift_resample(audio: np.ndarray, semitones: float) -> np.ndarray:
    """Fast formant+pitch shift (models child/high-pitch or deep voices cleanly)."""
    from scipy.signal import resample_poly

    factor = 2.0 ** (semitones / 12.0)
    up = int(round(100))
    down = max(25, int(round(100 * factor)))
    g = math.gcd(up, down)
    shifted = resample_poly(audio, up // g, down // g).astype(np.float32)
    return np.clip(shifted, -1.0, 1.0)


def speed_warp(audio: np.ndarray, speed: float) -> np.ndarray:
    if abs(speed - 1.0) < 1e-3 or len(audio) < 64:
        return audio
    n_out = max(64, int(round(len(audio) / speed)))
    xs = np.linspace(0.0, len(audio) - 1, n_out, dtype=np.float32)
    return np.interp(xs, np.arange(len(audio), dtype=np.float32), audio).astype(np.float32)


def make_synthetic_rir(rng: np.random.Generator, rt60: float, drr_db: float) -> np.ndarray:
    """Synthetic kitchen/living-room multi-tap RIR (0.5 m .. 4.0 m distance)."""
    n = max(400, int(SAMPLE_RATE * min(rt60, 0.55)))
    t = np.arange(n, dtype=np.float32) / SAMPLE_RATE
    decay = np.exp(-6.9078 * t / max(rt60, 0.08))
    tail = rng.standard_normal(n).astype(np.float32) * decay
    # Early reflections (5..45 ms)
    rir = tail * 0.25
    for _ in range(rng.integers(4, 10)):
        idx = int(rng.integers(80, min(n - 1, 720)))
        rir[idx] += float(rng.uniform(-0.45, 0.45)) * float(decay[idx])
    # Direct path scaled for desired direct-to-reverberant ratio
    reverb_energy = float(np.sum(rir ** 2)) + 1e-9
    direct_amp = math.sqrt(reverb_energy * (10.0 ** (drr_db / 10.0)))
    rir[0] = direct_amp
    rir /= math.sqrt(float(np.sum(rir ** 2)) + 1e-9)
    return rir


def apply_room_and_eq(audio: np.ndarray, rng: np.random.Generator) -> np.ndarray:
    from scipy.signal import fftconvolve, butter, lfilter

    out = audio.copy()
    if rng.random() < 0.78:
        rt60 = float(rng.uniform(0.12, 0.50))
        drr_db = float(rng.uniform(-2.0, 14.0))
        rir = make_synthetic_rir(rng, rt60, drr_db)
        out = fftconvolve(out, rir, mode="full")[: len(out)].astype(np.float32)
    # Mild microphone high-pass / tilt EQ
    if rng.random() < 0.55:
        hp = float(rng.uniform(70.0, 220.0))
        b, a = butter(2, hp / (SAMPLE_RATE * 0.5), btype="high")
        out = lfilter(b, a, out).astype(np.float32)
    if rng.random() < 0.45:
        lp = float(rng.uniform(4200.0, 7400.0))
        b, a = butter(2, lp / (SAMPLE_RATE * 0.5), btype="low")
        out = lfilter(b, a, out).astype(np.float32)
    return np.clip(out, -1.0, 1.0)


# Exact 48 kHz -> 16 kHz 15-tap FIR from crates/audio/src/apm.rs (`FIR3_TAPS`).
FIR3_TAPS = np.array(
    [
        -0.0029, -0.0091, -0.0111, 0.0046, 0.0493, 0.1235, 0.1972, 0.2286,
        0.1972, 0.1235, 0.0493, 0.0046, -0.0111, -0.0091, -0.0029,
    ],
    dtype=np.float32,
)


def apply_agc2_pump(
    audio: np.ndarray,
    target_dbfs: float = -18.0,
    max_gain_db: float = 42.0,
    initial_gain_db: float = 15.0,
    max_rise_db_per_s: float = 6.0,
) -> np.ndarray:
    """WebRTC GainController2 AdaptiveDigital-style 10 ms adaptive digital gain pumper.

    Models ThinkSmart View hardware capture (`agc=true`), where quiet `-55..-40 dBFS` room
    floors are boosted up toward `-22..-15 dBFS` and rapidly clamped on louder transients/speech.
    """
    n = len(audio)
    frame = STEP_SAMPLES  # 10 ms at 16 kHz
    n_frames = n // frame
    if n_frames == 0:
        return audio.copy()
    out = audio.copy()
    gain_db = float(initial_gain_db)
    target_rms = 10.0 ** (target_dbfs / 20.0)
    rise_step = max_rise_db_per_s / 100.0  # per 10 ms frame
    env_rms = max(1e-4, math.sqrt(float(np.mean(audio[: min(n, 1600)] ** 2)) + 1e-10))
    for fi in range(n_frames):
        s0 = fi * frame
        s1 = s0 + frame
        seg = audio[s0:s1]
        rms = math.sqrt(float(np.mean(seg ** 2)) + 1e-10)
        alpha = 0.28 if rms > env_rms else 0.03
        env_rms = (1.0 - alpha) * env_rms + alpha * rms
        desired_db = 20.0 * math.log10(target_rms / max(env_rms, 1e-5))
        desired_db = max(0.0, min(max_gain_db, desired_db))
        delta = desired_db - gain_db
        if delta > rise_step:
            delta = rise_step
        elif delta < -0.35:
            delta = -0.35
        gain_db += delta
        y = seg * (10.0 ** (gain_db / 20.0))
        out[s0:s1] = np.tanh(y * 1.1) / 1.1
    return np.clip(out, -0.98, 0.98).astype(np.float32)


def synth_ultrasonic_aliasing(n_16k: int, rng: np.random.Generator) -> np.ndarray:
    """Simulate 48 kHz 19–20 kHz ultrasonic presence carrier + room Doppler decimated through FIR3_TAPS."""
    n_48k = n_16k * 3
    t48 = np.arange(n_48k, dtype=np.float32) / 48_000.0
    f1 = float(rng.uniform(18_800.0, 19_600.0))
    f2 = float(rng.uniform(19_600.0, 20_400.0))
    am = 1.0 + float(rng.uniform(0.15, 0.45)) * np.sin(2 * np.pi * float(rng.uniform(0.5, 4.0)) * t48)
    fm = float(rng.uniform(15.0, 65.0)) * np.sin(2 * np.pi * float(rng.uniform(0.3, 2.2)) * t48)
    ph1 = np.cumsum(2 * np.pi * (f1 + fm) / 48_000.0)
    ph2 = np.cumsum(2 * np.pi * (f2 - 0.6 * fm) / 48_000.0)
    sig48 = 0.09 * am * np.sin(ph1) + 0.06 * np.sin(ph2)
    sig48 = np.tanh(sig48 * float(rng.uniform(1.2, 2.2))) / 1.5
    filt = np.convolve(sig48.astype(np.float32), FIR3_TAPS, mode="same")
    return filt[::3][:n_16k].astype(np.float32)


def synth_noise_clip(kind: str, duration_s: float, rng: np.random.Generator) -> np.ndarray:
    """Generate realistic room/office/kitchen/ultrasonic/alarm-bell background & hard-negative clips."""
    from scipy.signal import butter, lfilter

    n = int(SAMPLE_RATE * duration_s)
    t = np.arange(n, dtype=np.float32) / SAMPLE_RATE
    white = rng.standard_normal(n).astype(np.float32)

    if kind == "room_pink":
        b1, a1 = butter(1, 350 / 8000, btype="low")
        b2, a2 = butter(1, 1800 / 8000, btype="low")
        x = 0.55 * lfilter(b1, a1, white) + 0.35 * lfilter(b2, a2, white) + 0.10 * white
        x /= math.sqrt(float(np.mean(x ** 2)) + 1e-9)
        target = 10.0 ** (float(rng.uniform(-45.0, -14.0)) / 20.0)
        mod = 0.75 + 0.25 * np.sin(2 * np.pi * float(rng.uniform(0.15, 1.4)) * t)
        return np.clip(x * target * mod, -0.95, 0.95).astype(np.float32)
    if kind == "room_brown":
        b, a = butter(2, float(rng.uniform(180.0, 420.0)) / 8000, btype="low")
        x = lfilter(b, a, white)
        x /= math.sqrt(float(np.mean(x ** 2)) + 1e-9)
        target = 10.0 ** (float(rng.uniform(-45.0, -14.0)) / 20.0)
        return np.clip(x * target, -0.95, 0.95).astype(np.float32)
    if kind == "room_white":
        target = 10.0 ** (float(rng.uniform(-45.0, -16.0)) / 20.0)
        return np.clip(white * target, -0.95, 0.95).astype(np.float32)
    if kind == "hvac_fridge":
        b, a = butter(2, float(rng.uniform(320.0, 950.0)) / 8000, btype="low")
        x = lfilter(b, a, white)
        x /= math.sqrt(float(np.mean(x ** 2)) + 1e-9)
        f0 = float(rng.choice([50.0, 60.0, 100.0, 120.0]))
        hum = 0.45 * np.sin(2 * np.pi * f0 * t) + 0.25 * np.sin(2 * np.pi * 2 * f0 * t) + 0.12 * np.sin(2 * np.pi * 3 * f0 * t)
        y = 0.65 * x + 0.35 * hum
        # Occasional compressor relay click
        if rng.random() < 0.45 and n > 1200:
            p = int(rng.integers(200, n - 400))
            tt = np.arange(240, dtype=np.float32) / SAMPLE_RATE
            y[p : p + 240] += np.exp(-tt / 0.003) * rng.standard_normal(240).astype(np.float32) * 2.5
        target = 10.0 ** (float(rng.uniform(-42.0, -14.0)) / 20.0)
        return np.clip(y * target, -0.95, 0.95).astype(np.float32)
    if kind == "ultrasonic_alias":
        b, a = butter(1, 700 / 8000, btype="low")
        room = lfilter(b, a, white) * float(rng.uniform(0.005, 0.06))
        us = synth_ultrasonic_aliasing(n, rng) * float(rng.uniform(0.15, 2.5))
        return np.clip(room + us, -0.95, 0.95).astype(np.float32)
    if kind == "keyboard_mouse":
        b, a = butter(1, 800 / 8000, btype="low")
        x = lfilter(b, a, white) * float(rng.uniform(0.01, 0.08))
        t_s = float(rng.uniform(0.05, 0.35))
        while t_s < duration_s - 0.08:
            n_keys = int(rng.integers(3, 12))
            for _ in range(n_keys):
                pos = int(t_s * SAMPLE_RATE)
                if pos + 520 >= n:
                    break
                dur = int(rng.integers(100, 480))
                tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
                env = np.exp(-tt / float(rng.uniform(0.0018, 0.012)))
                click = (
                    0.7 * rng.standard_normal(dur).astype(np.float32)
                    + 0.4 * np.sin(2 * np.pi * float(rng.uniform(1100, 5200)) * tt)
                ) * env
                x[pos : pos + dur] += click * float(rng.uniform(0.08, 0.45))
                t_s += float(rng.uniform(0.055, 0.22))
            t_s += float(rng.uniform(0.20, 1.1))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "chair_creak":
        b, a = butter(1, 700 / 8000, btype="low")
        x = lfilter(b, a, white) * float(rng.uniform(0.01, 0.07))
        for _ in range(max(1, int(duration_s * rng.uniform(0.4, 1.4)))):
            dur = min(n - 100, int(rng.integers(1400, 5200)))
            if dur <= 200:
                break
            pos = int(rng.integers(0, max(1, n - dur)))
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            f0 = float(rng.uniform(140.0, 520.0))
            f_curve = f0 * (1.0 + float(rng.uniform(0.15, 0.45)) * np.sin(2 * np.pi * float(rng.uniform(2.0, 10.0)) * tt))
            ph = np.cumsum(2 * np.pi * f_curve / SAMPLE_RATE)
            env = np.sin(np.pi * tt / (dur / SAMPLE_RATE)) ** 0.7
            creak = (0.5 * np.sin(ph) + 0.3 * np.sin(2.04 * ph) + 0.2 * np.sin(3.15 * ph)) * env
            x[pos : pos + dur] += creak * float(rng.uniform(0.10, 0.45))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "cough_throat":
        b0, a0 = butter(1, 800 / 8000, btype="low")
        x = lfilter(b0, a0, white) * float(rng.uniform(0.01, 0.07))
        for _ in range(max(1, int(duration_s * rng.uniform(0.4, 1.3)))):
            dur = min(n - 100, int(rng.integers(2000, 6800)))
            if dur <= 200:
                break
            pos = int(rng.integers(0, max(1, n - dur)))
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            w = rng.standard_normal(dur).astype(np.float32)
            b, a = butter(2, [float(rng.uniform(180, 420)) / 8000, float(rng.uniform(1800, 3800)) / 8000], btype="band")
            y = lfilter(b, a, w)
            env = (np.sin(np.pi * tt / (dur / SAMPLE_RATE)) ** 1.1) * (
                0.55 + 0.45 * np.sin(2 * np.pi * float(rng.uniform(5.0, 16.0)) * tt)
            )
            x[pos : pos + dur] += (y * env) * float(rng.uniform(0.18, 0.65))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "footsteps_thuds":
        b0, a0 = butter(1, 700 / 8000, btype="low")
        x = lfilter(b0, a0, white) * float(rng.uniform(0.01, 0.07))
        t_s = float(rng.uniform(0.1, 0.45))
        while t_s < duration_s - 0.15:
            pos = int(t_s * SAMPLE_RATE)
            dur = min(n - pos, int(rng.integers(700, 2400)))
            if dur <= 100:
                break
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            env = np.exp(-tt / float(rng.uniform(0.012, 0.048)))
            f0 = float(rng.uniform(50.0, 180.0))
            thump = (np.sin(2 * np.pi * f0 * tt) + 0.35 * rng.standard_normal(dur).astype(np.float32)) * env
            x[pos : pos + dur] += thump * float(rng.uniform(0.12, 0.55))
            t_s += float(rng.uniform(0.32, 0.95))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "cloth_rustle":
        b0, a0 = butter(1, 800 / 8000, btype="low")
        x = lfilter(b0, a0, white) * float(rng.uniform(0.01, 0.06))
        for _ in range(max(1, int(duration_s * rng.uniform(0.5, 1.5)))):
            dur = min(n - 100, int(rng.integers(2000, 8000)))
            if dur <= 200:
                break
            pos = int(rng.integers(0, max(1, n - dur)))
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            b, a = butter(2, [float(rng.uniform(600, 1500)) / 8000, float(rng.uniform(4200, 7200)) / 8000], btype="band")
            y = lfilter(b, a, rng.standard_normal(dur).astype(np.float32))
            env = np.sin(np.pi * tt / (dur / SAMPLE_RATE)) ** 0.75
            x[pos : pos + dur] += (y * env) * float(rng.uniform(0.10, 0.42))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "modulated_hiss":
        b1, a1 = butter(1, float(rng.uniform(400.0, 2600.0)) / 8000, btype="low")
        x = 0.65 * lfilter(b1, a1, white) + 0.35 * white
        x /= math.sqrt(float(np.mean(x ** 2)) + 1e-9)
        f_mod = float(rng.uniform(0.6, 5.5))
        mod = 0.25 + 0.75 * np.maximum(0.0, np.sin(2 * np.pi * f_mod * t + float(rng.uniform(0, 6.28))))
        target = 10.0 ** (float(rng.uniform(-38.0, -12.0)) / 20.0)
        return np.clip(x * mod * target, -0.95, 0.95).astype(np.float32)
    if kind == "broadband_bursts":
        b0, a0 = butter(1, 900 / 8000, btype="low")
        x = lfilter(b0, a0, white) * float(rng.uniform(0.015, 0.09))
        t_s = float(rng.uniform(0.15, 0.6))
        while t_s < duration_s - 0.2:
            pos = int(t_s * SAMPLE_RATE)
            dur = min(n - pos, int(rng.integers(int(0.08 * SAMPLE_RATE), int(0.60 * SAMPLE_RATE))))
            if dur <= 200:
                break
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            f_lo = float(rng.uniform(160.0, 1400.0))
            f_hi = min(7400.0, f_lo + float(rng.uniform(700.0, 4800.0)))
            b, a = butter(2, [f_lo / 8000, f_hi / 8000], btype="band")
            burst = lfilter(b, a, rng.standard_normal(dur).astype(np.float32))
            burst /= math.sqrt(float(np.mean(burst ** 2)) + 1e-9)
            env = np.sin(np.pi * tt / (dur / SAMPLE_RATE)) ** float(rng.uniform(0.5, 1.4))
            target = 10.0 ** (float(rng.uniform(-30.0, -12.0)) / 20.0)
            x[pos : pos + dur] += burst * env * target
            t_s += dur / SAMPLE_RATE + float(rng.uniform(0.18, 0.9))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "swept_hiss_and_bursts":
        # Combined swept-AM pink+white hiss (0.5..55 Hz breathing, syllabic flutter, & motor/fan buzz)
        # + single & 2/3-pulse broadband (1-pole LP, pink, white, & bandpass) bursts on a quiet floor.
        # Directly teaches the network that non-harmonic broadband burst trains are NEVER speech/wakewords!
        b1, a1 = butter(1, 500 / 8000, btype="low")
        b2, a2 = butter(1, 2000 / 8000, btype="low")
        x = 0.50 * lfilter(b1, a1, white) + 0.30 * lfilter(b2, a2, white) + 0.20 * white
        x /= math.sqrt(float(np.mean(x ** 2)) + 1e-9)
        f_base = float(10.0 ** rng.uniform(math.log10(0.5), math.log10(45.0)))
        f_inst = f_base * (1.0 + float(rng.uniform(0.2, 0.7)) * np.sin(2 * np.pi * float(rng.uniform(0.08, 0.45)) * t))
        am_ph = np.cumsum(2 * np.pi * f_inst / SAMPLE_RATE)
        mod = 0.25 + 0.75 * np.maximum(0.0, np.sin(am_ph))
        x = (x * mod * float(rng.uniform(0.002, 0.025))).astype(np.float32)
        t_s = float(rng.uniform(0.1, 0.5))
        while t_s < duration_s - 0.2:
            # Emit 1..3 syllable-like broadband bursts separated by 60..320 ms
            n_pulses = int(rng.choice([1, 1, 2, 2, 3]))
            for _ in range(n_pulses):
                pos = int(t_s * SAMPLE_RATE)
                dur = min(n - pos, int(rng.integers(int(0.08 * SAMPLE_RATE), int(0.60 * SAMPLE_RATE))))
                if dur <= 200:
                    break
                tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
                w_b = rng.standard_normal(dur).astype(np.float32)
                spec_mode = rng.random()
                if spec_mode < 0.40:
                    # 1-pole broadband lowpass burst (rich full-band energy 125..7500 Hz)
                    alpha_lp = float(rng.uniform(0.25, 0.80))
                    burst = lfilter([alpha_lp], [1.0, -(1.0 - alpha_lp)], w_b).astype(np.float32)
                elif spec_mode < 0.75:
                    # 2-pole bandpass burst
                    f_lo = float(rng.uniform(160.0, 1800.0))
                    f_hi = min(7500.0, f_lo + float(rng.uniform(700.0, 5200.0)))
                    b, a = butter(2, [f_lo / 8000, f_hi / 8000], btype="band")
                    burst = lfilter(b, a, w_b).astype(np.float32)
                else:
                    # Pure white/pink unvoiced noise burst
                    burst = w_b
                burst /= math.sqrt(float(np.mean(burst ** 2)) + 1e-9)
                env = np.sin(np.pi * tt / (dur / SAMPLE_RATE)) ** float(rng.uniform(0.6, 1.5))
                x[pos : pos + dur] += burst * env * float(rng.uniform(0.02, 0.20))
                t_s += dur / SAMPLE_RATE + float(rng.uniform(0.06, 0.32))
            t_s += float(rng.uniform(0.35, 1.6))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "water":
        b, a = butter(2, [350 / 8000, 5200 / 8000], btype="band")
        x = lfilter(b, a, white)
        surge = 0.7 + 0.3 * np.sin(2 * np.pi * float(rng.uniform(0.4, 1.5)) * t)
        return (x * surge * 0.18).astype(np.float32)
    if kind == "fan":
        b, a = butter(2, 650 / 8000, btype="low")
        x = lfilter(b, a, white) * 0.25
        f0 = float(rng.choice([50.0, 60.0, 100.0, 120.0]))
        hum = 0.08 * np.sin(2 * np.pi * f0 * t) + 0.04 * np.sin(2 * np.pi * 2 * f0 * t)
        return (x + hum).astype(np.float32)
    if kind == "dishes":
        x = white * 0.015
        for _ in range(int(duration_s * rng.uniform(1.5, 4.0))):
            pos = int(rng.integers(0, max(1, n - 2400)))
            dur = int(rng.integers(600, 2200))
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            env = np.exp(-tt / float(rng.uniform(0.008, 0.04)))
            f1 = float(rng.uniform(1800, 4800))
            f2 = float(rng.uniform(3200, 6800))
            clink = env * (0.5 * np.sin(2 * np.pi * f1 * tt) + 0.35 * np.sin(2 * np.pi * f2 * tt))
            x[pos : pos + dur] += clink * float(rng.uniform(0.2, 0.6))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "alarm_bell":
        # Periodic digital/chime timer bell (exact ringing-timer environment for Snooze!)
        x = np.zeros(n, dtype=np.float32)
        base_f = float(rng.choice([784.0, 880.0, 987.8, 1046.5, 1174.7, 1318.5, 2000.0]))
        period = float(rng.uniform(0.45, 1.1))
        for start_s in np.arange(float(rng.uniform(0.0, 0.25)), duration_s, period):
            p = int(start_s * SAMPLE_RATE)
            dur = min(n - p, int(SAMPLE_RATE * float(rng.uniform(0.18, 0.42))))
            if dur <= 0:
                continue
            tt = np.arange(dur, dtype=np.float32) / SAMPLE_RATE
            env = (1.0 - np.exp(-tt / 0.004)) * np.exp(-tt / float(rng.uniform(0.07, 0.22)))
            tone = (
                0.55 * np.sin(2 * np.pi * base_f * tt)
                + 0.28 * np.sin(2 * np.pi * (base_f * 2.0) * tt)
                + 0.14 * np.sin(2 * np.pi * (base_f * 3.01) * tt)
            )
            x[p : p + dur] += env * tone * float(rng.uniform(0.25, 0.65))
        return np.clip(x, -0.95, 0.95).astype(np.float32)
    if kind == "music":
        # Rich harmonic chord progression + percussion pulses
        x = np.zeros(n, dtype=np.float32)
        chords = [(261.6, 329.6, 392.0), (220.0, 261.6, 329.6), (174.6, 220.0, 261.6), (196.0, 246.9, 293.7)]
        step_n = max(1, n // 4)
        for ci in range(4):
            s0 = ci * step_n
            s1 = min(n, (ci + 1) * step_n)
            tt = t[s0:s1]
            c = chords[(ci + int(rng.integers(0, 4))) % len(chords)]
            for f in c:
                x[s0:s1] += 0.14 * np.sin(2 * np.pi * f * tt) + 0.07 * np.sin(2 * np.pi * 2 * f * tt)
        beat = 0.5 + 0.5 * np.maximum(0.0, np.sin(2 * np.pi * float(rng.uniform(1.5, 2.8)) * t))
        return np.clip(x * beat + white * 0.02, -0.95, 0.95).astype(np.float32)
    if kind == "baby_coo":
        # High-F0 infant vocalization / babble (F0 ~ 350..620 Hz, gliding formants)
        f0 = float(rng.uniform(360, 560)) + float(rng.uniform(40, 120)) * np.sin(2 * np.pi * float(rng.uniform(1.2, 3.2)) * t)
        ph = np.cumsum(2 * np.pi * f0 / SAMPLE_RATE)
        f1 = 900.0 + 350.0 * np.sin(2 * np.pi * 2.4 * t)
        f2 = 2400.0 + 600.0 * np.cos(2 * np.pi * 1.9 * t)
        ph1 = np.cumsum(2 * np.pi * f1 / SAMPLE_RATE)
        ph2 = np.cumsum(2 * np.pi * f2 / SAMPLE_RATE)
        syl = np.maximum(0.0, np.sin(2 * np.pi * float(rng.uniform(2.5, 5.5)) * t)) ** 0.7
        x = (0.35 * np.sin(ph) + 0.30 * np.sin(ph1) + 0.18 * np.sin(ph2)) * syl * 0.40
        return np.clip(x + white * 0.01, -0.95, 0.95).astype(np.float32)
    # Default: pink-ish ambient room floor
    b, a = butter(1, 900 / 8000, btype="low")
    return (lfilter(b, a, white) * float(rng.uniform(0.005, 0.08))).astype(np.float32)


def extract_mww_features(audio_f32: np.ndarray) -> np.ndarray:
    """Extract exact `[T, 40]` float32 microfrontend features in `[0.0, 26.0]` matching `mww_shim.cc`."""
    from pymicro_features import MicroFrontend

    pcm = np.clip(np.round(audio_f32 * 32767.0), -32768, 32767).astype(np.int16)
    rem = len(pcm) % STEP_SAMPLES
    if rem != 0:
        pcm = np.pad(pcm, (0, STEP_SAMPLES - rem))
    mf = MicroFrontend()
    raw = pcm.tobytes()
    feats = []
    idx = 0
    n_bytes = len(raw)
    step_bytes = STEP_SAMPLES * 2
    while idx + step_bytes <= n_bytes:
        res = mf.process_samples(raw[idx : idx + step_bytes])
        idx += res.samples_read * 2
        if res.features:
            feats.append(res.features)
    if not feats:
        return np.zeros((0, N_FEATURES), dtype=np.float32)
    return np.asarray(feats, dtype=np.float32)


# ---------------------------------------------------------------------------
# Stage 1: Corpus generation & feature bank compilation
# ---------------------------------------------------------------------------


def _save_wav(path: Path, audio: np.ndarray) -> None:
    import soundfile as sf

    path.parent.mkdir(parents=True, exist_ok=True)
    pcm = np.clip(np.round(audio * 32767.0), -32768, 32767).astype(np.int16)
    sf.write(str(path), pcm, SAMPLE_RATE, subtype="PCM_16")


def _load_wav(path: Path) -> np.ndarray:
    import soundfile as sf

    audio, sr = sf.read(str(path), dtype="float32")
    assert sr == SAMPLE_RATE, f"expected 16kHz, got {sr} for {path}"
    if audio.ndim > 1:
        audio = audio[:, 0]
    return audio


def generate_raw_tts_corpus(corpus_dir: Path, kokoro_url: str) -> None:
    """Synthesize base positive & negative clips via Kokoro GPU + Edge TTS (cached on disk)."""
    wav_root = corpus_dir / "wavs"
    wav_root.mkdir(parents=True, exist_ok=True)

    # 1. Kokoro GPU synthesis (optional — probed once with 1.5s timeout; falls back cleanly to Edge TTS)
    kokoro_up = False
    if kokoro_url:
        try:
            probe_url = kokoro_url.rsplit("/", 1)[0] + "/voices"
            with urllib.request.urlopen(probe_url, timeout=1.5) as resp:
                kokoro_up = resp.status == 200
        except Exception:
            kokoro_up = False
        if not kokoro_up:
            print(f"[corpus] Kokoro not reachable at {kokoro_url}; continuing with full Edge TTS voice grid.", flush=True)

    kokoro_jobs: list[tuple[Path, str, str, float]] = []
    if kokoro_up:
        for target in ("hey_quack", "snooze"):
            for split, voices, speeds in [
                ("train", KOKORO_TRAIN_VOICES, [0.88, 1.0, 1.14]),
                ("eval", KOKORO_EVAL_VOICES, [0.92, 1.0, 1.10]),
            ]:
                phrases = POS_PHRASES[target]["en"]
                for vi, voice in enumerate(voices):
                    for si, spd in enumerate(speeds):
                        phrase = phrases[(vi + si) % len(phrases)]
                        out_p = wav_root / "pos" / target / split / f"kokoro_{voice}_s{si}.wav"
                        if not out_p.is_file():
                            kokoro_jobs.append((out_p, phrase, voice, spd))

        # Kokoro hard negatives (train & eval — cover ALL 42 train voices!)
        for split, voices, phrases in [
            ("train", KOKORO_TRAIN_VOICES, NEG_PHRASES_EN_TRAIN),
            ("eval", KOKORO_EVAL_VOICES, NEG_PHRASES_EN_EVAL),
        ]:
            for pi, phrase in enumerate(phrases):
                for k in range(3 if split == "train" else 2):
                    voice = voices[(pi * 3 + k * 11) % len(voices)]
                    spd = [0.92, 1.0, 1.10][k % 3]
                    out_p = wav_root / "neg_en" / split / f"kokoro_{pi:03d}_{k}_{voice}.wav"
                    if not out_p.is_file():
                        kokoro_jobs.append((out_p, phrase, voice, spd))

    if kokoro_jobs:
        print(f"[corpus] Synthesizing {len(kokoro_jobs)} clips via Kokoro GPU ({kokoro_url})...", flush=True)
        done = 0
        failed = 0

        def _run_kokoro(job: tuple[Path, str, str, float]) -> bool:
            out_p, text, voice, spd = job
            try:
                audio = kokoro_tts(text, voice, spd, url=kokoro_url)
                _save_wav(out_p, audio)
                return True
            except Exception as exc:
                print(f"  [warn] kokoro {voice} failed: {exc}", file=sys.stderr)
                return False

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
            for ok in ex.map(_run_kokoro, kokoro_jobs):
                done += int(ok)
                failed += int(not ok)
        print(f"[corpus] Kokoro done: {done} ok, {failed} failed.", flush=True)

    # 2. Edge TTS synthesis (EN international accents, Child Ana/Maisie, Hebrew, Russian!)
    edge_jobs: list[tuple[Path, str, str, str, str]] = []
    for target in ("hey_quack", "snooze"):
        # Train EN + Child + HE + RU
        for vi, voice in enumerate(EDGE_TRAIN_EN_VOICES):
            for ri, rate in enumerate(["-8%", "+0%", "+10%"]):
                phrase = POS_PHRASES[target]["en"][(vi + ri) % len(POS_PHRASES[target]["en"])]
                out_p = wav_root / "pos" / target / "train" / f"edge_{voice}_r{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, rate, "+0Hz"))
        for voice in EDGE_TRAIN_CHILD_VOICES:
            for ri, (rate, pitch) in enumerate([("-8%", "+0Hz"), ("+0%", "+0Hz"), ("+10%", "+0Hz"), ("+0%", "+15Hz"), ("-5%", "-10Hz"), ("+8%", "+20Hz")]):
                phrase = POS_PHRASES[target]["en"][ri % len(POS_PHRASES[target]["en"])]
                out_p = wav_root / "pos" / target / "train" / f"edge_child_{voice}_{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, rate, pitch))
        for lang, voices in [("he", EDGE_TRAIN_HE_VOICES), ("ru", EDGE_TRAIN_RU_VOICES)]:
            for vi, voice in enumerate(voices):
                # Native voice gets full rate/pitch grid (including fast/normal/slow deep male pitch
                # via native SSML pitch so speaking speed is preserved without resampling slowdown!);
                # multilingual male/female voices get 5 rates covering slow..fast natural delivery.
                grid = (
                    [
                        ("-10%", "+0Hz"), ("+0%", "+0Hz"), ("+12%", "+0Hz"),
                        ("-5%", "-35Hz"), ("+0%", "-55Hz"), ("+8%", "-45Hz"), ("+0%", "+30Hz"),
                        ("-5%", "-70Hz"), ("+0%", "-75Hz"), ("+12%", "-65Hz"), ("+18%", "-55Hz"),
                    ]
                    if vi == 0
                    else [("-8%", "+0Hz"), ("+0%", "+0Hz"), ("+10%", "+0Hz"), ("+16%", "+0Hz"), ("+0%", "-20Hz")]
                )
                for pi, phrase in enumerate(POS_PHRASES[target][lang][:4]):
                    for ri, (rate, pitch) in enumerate(grid):
                        out_p = wav_root / "pos" / target / "train" / f"edge_{lang}_{voice}_p{pi}_r{ri}.wav"
                        if not out_p.is_file():
                            edge_jobs.append((out_p, phrase, voice, rate, pitch))
        # Eval UNSEEN voices (EN + Child + HE + RU)
        for vi, voice in enumerate(EDGE_EVAL_EN_VOICES):
            for ri, rate in enumerate(["-6%", "+0%", "+8%"]):
                phrase = POS_PHRASES[target]["en"][(vi + ri) % len(POS_PHRASES[target]["en"])]
                out_p = wav_root / "pos" / target / "eval" / f"edge_{voice}_r{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, rate, "+0Hz"))
        for voice in EDGE_EVAL_CHILD_VOICES:
            for ri, rate in enumerate(["-6%", "+0%", "+8%"]):
                phrase = POS_PHRASES[target]["en"][ri % len(POS_PHRASES[target]["en"])]
                out_p = wav_root / "pos" / target / "eval" / f"edge_child_{voice}_r{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, rate, "+0Hz"))
        for lang, voices in [("he", EDGE_EVAL_HE_VOICES), ("ru", EDGE_EVAL_RU_VOICES)]:
            for voice in voices:
                for pi, phrase in enumerate(POS_PHRASES[target][lang][:3]):
                    for ri, rate in enumerate(["-5%", "+0%", "+8%"]):
                        out_p = wav_root / "pos" / target / "eval" / f"edge_{lang}_{voice}_p{pi}_r{ri}.wav"
                        if not out_p.is_file():
                            edge_jobs.append((out_p, phrase, voice, rate, "+0Hz"))

    # Edge TTS hard negatives: HE, RU, EN accents, and child baby babbles!
    for split, he_v, he_p, ru_v, ru_p, ch_v, ch_p in [
        ("train", EDGE_TRAIN_HE_VOICES, NEG_PHRASES_HE_TRAIN, EDGE_TRAIN_RU_VOICES, NEG_PHRASES_RU_TRAIN, EDGE_TRAIN_CHILD_VOICES, NEG_BABBLES_TRAIN),
        ("eval", EDGE_EVAL_HE_VOICES, NEG_PHRASES_HE_EVAL, EDGE_EVAL_RU_VOICES, NEG_PHRASES_RU_EVAL, EDGE_EVAL_CHILD_VOICES, NEG_BABBLES_EVAL),
    ]:
        for pi, phrase in enumerate(he_p):
            for ri, (voice, pitch) in enumerate(
                [(he_v[0], "+0Hz"), (he_v[0], "-25Hz"), (he_v[0], "-50Hz"), (he_v[1 + (pi % (len(he_v) - 1))], "+0Hz")]
                if split == "train" and len(he_v) > 1
                else [(he_v[0], "+0Hz")]
            ):
                out_p = wav_root / "neg_he" / split / f"edge_he_{pi:03d}_{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, "+0%", pitch))
        for pi, phrase in enumerate(ru_p):
            for ri, (voice, pitch) in enumerate(
                [(ru_v[0], "+0Hz"), (ru_v[0], "-25Hz"), (ru_v[0], "-50Hz"), (ru_v[1 + (pi % (len(ru_v) - 1))], "+0Hz")]
                if split == "train" and len(ru_v) > 1
                else [(ru_v[0], "+0Hz")]
            ):
                out_p = wav_root / "neg_ru" / split / f"edge_ru_{pi:03d}_{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, "+0%", pitch))
        for pi, phrase in enumerate(ch_p):
            for ri, pitch in enumerate(["+0Hz", "+25Hz"] if split == "train" else ["+0Hz"]):
                out_p = wav_root / "neg_babble" / split / f"edge_babble_{pi:03d}_{ri}.wav"
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, ch_v[0], "+0%", pitch))

    # Full Edge EN accented negatives (3 distinct voices for the top 85 phonetic near-neighbors!)
    for split, voices, phrases in [
        ("train", EDGE_TRAIN_EN_VOICES, NEG_PHRASES_EN_TRAIN),
        ("eval", EDGE_EVAL_EN_VOICES, NEG_PHRASES_EN_EVAL),
    ]:
        for pi, phrase in enumerate(phrases):
            reps = 3 if (split == "train" and pi < 85) else 1
            for k in range(reps):
                voice = voices[(pi + k * 11) % len(voices)]
                suffix = f"edge_{pi:03d}_{voice}.wav" if k == 0 else f"edge_{pi:03d}_v{k}_{voice}.wav"
                out_p = wav_root / "neg_en" / split / suffix
                if not out_p.is_file():
                    edge_jobs.append((out_p, phrase, voice, "+0%", "+0Hz"))

    if edge_jobs:
        print(f"[corpus] Synthesizing {len(edge_jobs)} clips via Edge TTS...", flush=True)

        async def _run_all_edge() -> tuple[int, int]:
            sem = asyncio.Semaphore(5)
            ok_cnt = 0
            fail_cnt = 0

            async def _one(job: tuple[Path, str, str, str, str]) -> None:
                nonlocal ok_cnt, fail_cnt
                out_p, text, voice, rate, pitch = job
                async with sem:
                    for attempt in range(5):
                        try:
                            audio = await edge_tts_async(text, voice, rate=rate, pitch=pitch)
                            _save_wav(out_p, audio)
                            ok_cnt += 1
                            return
                        except Exception as exc:
                            if attempt == 4:
                                fail_cnt += 1
                                print(f"  [warn] edge {voice} {text!r}: {exc}", file=sys.stderr)
                            else:
                                await asyncio.sleep(0.8 * (attempt + 1))

            await asyncio.gather(*(_one(j) for j in edge_jobs))
            return ok_cnt, fail_cnt

        ok_cnt, fail_cnt = asyncio.run(_run_all_edge())
        print(f"[corpus] Edge TTS done: {ok_cnt} ok, {fail_cnt} failed.", flush=True)


def build_feature_dataset(
    corpus_dir: Path,
    target: str,
    repo_root: Path,
    n_train_pos: int,
    n_train_neg: int,
    n_val_pos: int,
    n_val_neg: int,
    seed: int,
) -> Path:
    """Compile augmented 2.4s (`240` frames = `80` strides) positive & hard-negative feature banks."""
    rng = np.random.default_rng(seed)
    wav_root = corpus_dir / "wavs"
    other_target = "snooze" if target == "hey_quack" else "hey_quack"

    def load_dir_wavs_named(p: Path) -> list[tuple[str, np.ndarray]]:
        if not p.is_dir():
            return []
        return [(f.name, _load_wav(f)) for f in sorted(p.glob("*.wav"))]

    def load_dir_wavs(p: Path) -> list[np.ndarray]:
        return [a for _, a in load_dir_wavs_named(p)]

    pos_train_named = load_dir_wavs_named(wav_root / "pos" / target / "train")
    pos_eval_named = load_dir_wavs_named(wav_root / "pos" / target / "eval")
    assert len(pos_train_named) >= 40, f"too few train positives: {len(pos_train_named)}"
    assert len(pos_eval_named) >= 15, f"too few eval positives: {len(pos_eval_named)}"

    def partition_pos_strata(named: list[tuple[str, np.ndarray]]) -> dict[str, list[np.ndarray]]:
        strata: dict[str, list[np.ndarray]] = {"en": [], "he": [], "ru": [], "child": []}
        for name, audio in named:
            if name.startswith("edge_he_"):
                strata["he"].append(audio)
            elif name.startswith("edge_ru_"):
                strata["ru"].append(audio)
            elif name.startswith("edge_child_"):
                strata["child"].append(audio)
            else:
                strata["en"].append(audio)
        return strata

    pos_train_strata = partition_pos_strata(pos_train_named)
    pos_eval_strata = partition_pos_strata(pos_eval_named)

    neg_train_speech = (
        load_dir_wavs(wav_root / "neg_en" / "train")
        + load_dir_wavs(wav_root / "neg_he" / "train")
        + load_dir_wavs(wav_root / "neg_ru" / "train")
        + load_dir_wavs(wav_root / "neg_babble" / "train")
        + load_dir_wavs(wav_root / "pos" / other_target / "train")
    )
    # Also include repo's existing Italian/English negative & unrelated wake fixtures as train negatives
    for fix_dir in [repo_root / "crates/wakeword/fixtures/negatives", repo_root / "crates/wakeword/fixtures/alfred"]:
        if fix_dir.is_dir():
            for f in sorted(fix_dir.glob("*.wav")):
                neg_train_speech.append(_load_wav(f))

    neg_eval_speech = (
        load_dir_wavs(wav_root / "neg_en" / "eval")
        + load_dir_wavs(wav_root / "neg_he" / "eval")
        + load_dir_wavs(wav_root / "neg_ru" / "eval")
        + load_dir_wavs(wav_root / "neg_babble" / "eval")
        + load_dir_wavs(wav_root / "pos" / other_target / "eval")
    )

    clip_frames = 270  # 2.70 s = 90 strides of 30 ms (supports window=8..10 with ample post-phrase plateau!)
    clip_samples = clip_frames * STEP_SAMPLES + 320  # extra 20 ms for 30 ms frontend window
    preroll_frames = 120  # 1.20 s PCAN settling pre-roll so training features match continuous live streaming!
    preroll_samples = preroll_frames * STEP_SAMPLES
    n_steps = clip_frames // STRIDE  # 90
    room_floor_kinds = ["room_pink", "room_brown", "room_white", "hvac_fridge", "ultrasonic_alias", "fan", "room"]
    torture_noise_kinds = [
        "room_pink", "room_brown", "room_white", "hvac_fridge", "ultrasonic_alias",
        "keyboard_mouse", "chair_creak", "cough_throat", "footsteps_thuds", "cloth_rustle",
        "modulated_hiss", "broadband_bursts", "swept_hiss_and_bursts", "swept_hiss_and_bursts",
        "swept_hiss_and_bursts", "water", "fan", "dishes", "alarm_bell", "music", "baby_coo", "room",
    ]

    def make_bg(duration_s: float, local_rng: np.random.Generator, prefer_bell: bool = False, room_only: bool = False) -> np.ndarray:
        if prefer_bell and local_rng.random() < 0.42:
            kind = "alarm_bell"
        elif room_only:
            kind = str(local_rng.choice(room_floor_kinds))
        else:
            kind = str(local_rng.choice(torture_noise_kinds))
        return synth_noise_clip(kind, duration_s, local_rng)

    def mix_at_snr(fg: np.ndarray, bg: np.ndarray, snr_db: float) -> np.ndarray:
        fg_rms = math.sqrt(float(np.mean(fg ** 2)) + 1e-9)
        bg_rms = math.sqrt(float(np.mean(bg ** 2)) + 1e-9)
        if bg_rms < 1e-6 or fg_rms < 1e-6:
            return fg
        target_bg_rms = fg_rms / (10.0 ** (snr_db / 20.0))
        return np.clip(fg + bg * (target_bg_rms / bg_rms), -0.98, 0.98).astype(np.float32)

    def maybe_agc2(buf: np.ndarray, local_rng: np.random.Generator, prob: float) -> np.ndarray:
        if local_rng.random() >= prob:
            return buf
        return apply_agc2_pump(
            buf,
            target_dbfs=float(local_rng.uniform(-24.0, -14.0)),
            max_gain_db=float(local_rng.uniform(24.0, 46.0)),
            initial_gain_db=float(local_rng.uniform(6.0, 28.0)),
            max_rise_db_per_s=float(local_rng.uniform(4.0, 12.0)),
        )

    def synthesize_positive(strata: dict[str, list[np.ndarray]], neg_pool: list[np.ndarray], local_rng: np.random.Generator, is_train: bool) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
        # Balanced multi-accent & child strata: 48% EN/intl, 22% HE, 16% RU, 14% Child
        u = local_rng.random()
        if u < 0.48:
            bucket = "en"
        elif u < 0.70 and strata["he"]:
            bucket = "he"
        elif u < 0.86 and strata["ru"]:
            bucket = "ru"
        elif strata["child"]:
            bucket = "child"
        else:
            bucket = "en"
        pool = strata[bucket]
        src = pool[int(local_rng.integers(0, len(pool)))]

        if is_train:
            # Keep resample pitch shift moderate (±3.5 st; native Edge SSML -75Hz handles deep male
            # HE/RU voices at full natural speaking speed without stretching duration!)
            p_mode = local_rng.random()
            if p_mode < 0.18:
                src = pitch_shift_resample(src, float(local_rng.uniform(2.0, 4.5)))
            elif p_mode < 0.45:
                src = pitch_shift_resample(src, float(local_rng.uniform(-3.5, 2.0)))
            if local_rng.random() < 0.55:
                src = speed_warp(src, float(local_rng.uniform(0.86, 1.18)))
        else:
            if local_rng.random() < 0.25:
                src = speed_warp(src, float(local_rng.uniform(0.92, 1.08)))

        trimmed, speech_end = trim_silence(src, pad_samples=480)
        # Keep phrase <= 1.48 s so leading + trailing 14-step plateau fits cleanly in 2.70 s
        max_len = int(SAMPLE_RATE * 1.48)
        if len(trimmed) > max_len:
            trimmed = trimmed[:max_len]
            speech_end = min(speech_end, max_len)

        trimmed = apply_room_and_eq(trimmed, local_rng)
        # Normalize phrase RMS to realistic mic distance (-28 dBFS .. -7 dBFS before AGC2)
        rms = math.sqrt(float(np.mean(trimmed ** 2)) + 1e-9)
        target_rms = 10.0 ** (float(local_rng.uniform(-28.0, -7.0)) / 20.0)
        trimmed = np.clip(trimmed * (target_rms / rms), -0.95, 0.95)

        # Embed inside 2.7s buffer with random offset leaving >= 0.55s trailing plateau
        min_off = int(SAMPLE_RATE * 0.35)
        max_off = max(min_off + 160, clip_samples - len(trimmed) - int(SAMPLE_RATE * 0.55))
        offset = int(local_rng.integers(min_off, max_off))
        buf = np.zeros(clip_samples, dtype=np.float32)
        buf[offset : offset + len(trimmed)] = trimmed

        # Optionally prepend distant unrelated speech well BEFORE the wake phrase (models mid-conversation wake!)
        if local_rng.random() < 0.22 and offset > int(SAMPLE_RATE * 0.55):
            pre = neg_pool[int(local_rng.integers(0, len(neg_pool)))]
            pre_len = min(len(pre), offset - int(SAMPLE_RATE * 0.15))
            if pre_len > 1600:
                pre_seg = pre[:pre_len]
                p_rms = math.sqrt(float(np.mean(pre_seg ** 2)) + 1e-9)
                buf[offset - int(SAMPLE_RATE * 0.15) - pre_len : offset - int(SAMPLE_RATE * 0.15)] += (
                    pre_seg * (target_rms * float(local_rng.uniform(0.3, 0.8)) / p_rms)
                )

        # Mix realistic ambient/room/kitchen/ultrasonic floor (82% noisy/AGC2 with 1.2s PCAN-settled
        # pre-roll, 18% true digital-silence clean with 1.2s zero pre-roll) so BOTH clean studio/sim
        # clips AND continuous PCAN-settled AGC2-pumped hardware streams hit >=95% recall!
        prefer_bell = target == "snooze"
        u_bg = local_rng.random()
        full_len = preroll_samples + clip_samples
        full_buf = np.zeros(full_len, dtype=np.float32)
        full_buf[preroll_samples:] = buf
        if u_bg < 0.82:
            bg = make_bg(full_len / SAMPLE_RATE, local_rng, prefer_bell=prefer_bell, room_only=(local_rng.random() < 0.45))[:full_len]
            snr = float(local_rng.uniform(3.0, 26.0)) if not prefer_bell else float(local_rng.uniform(0.0, 22.0))
            fg_rms = math.sqrt(float(np.mean(buf ** 2)) + 1e-9)
            bg_rms = math.sqrt(float(np.mean(bg ** 2)) + 1e-9)
            if bg_rms >= 1e-6 and fg_rms >= 1e-6:
                target_bg_rms = fg_rms / (10.0 ** (snr / 20.0))
                full_buf = np.clip(full_buf + bg * (target_bg_rms / bg_rms), -0.98, 0.98).astype(np.float32)
            full_buf = maybe_agc2(full_buf, local_rng, prob=0.65)
            use_preroll = local_rng.random() < 0.75
        else:
            # True digital-silence clean utterance (matches clean near-field & simulator fixtures!)
            use_preroll = True

        if use_preroll:
            feats = extract_mww_features(full_buf)[preroll_frames : preroll_frames + clip_frames]
        else:
            feats = extract_mww_features(full_buf[preroll_samples:])[:clip_frames]
        if len(feats) < clip_frames:
            feats = np.pad(feats, ((0, clip_frames - len(feats)), (0, 0)))

        # Compute exact step index of acoustic end of phrase
        end_frame = (offset + speech_end) // STEP_SAMPLES
        end_step = int(np.clip(end_frame // STRIDE, 8, n_steps - 14))
        labels = np.zeros(n_steps, dtype=np.float32)
        mask = np.ones(n_steps, dtype=np.float32)
        # Positive window: 14 consecutive steps (~420 ms) right after phrase completion -> satisfies window=10 cleanly!
        p_lo = max(0, end_step - 2)
        p_hi = min(n_steps, end_step + 12)
        labels[p_lo:p_hi] = 1.0
        # Transition don't-care zones so boundaries stay sharp without confusing gradients
        mask[max(0, p_lo - 6) : p_lo] = 0.0
        mask[p_hi : min(n_steps, p_hi + 8)] = 0.0
        return feats, labels, mask

    def synthesize_negative(neg_pool: list[np.ndarray], local_rng: np.random.Generator) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
        mode = local_rng.random()
        buf = np.zeros(clip_samples, dtype=np.float32)
        if mode < 0.28:
            # Isolated negative utterance embedded in realistic AGC2-pumped room floor
            src = neg_pool[int(local_rng.integers(0, len(neg_pool)))]
            if local_rng.random() < 0.35:
                src = pitch_shift_resample(src, float(local_rng.uniform(-5.5, 5.5)))
            if local_rng.random() < 0.45:
                src = speed_warp(src, float(local_rng.uniform(0.86, 1.16)))
            src, _ = trim_silence(src, pad_samples=480)
            max_len = int(SAMPLE_RATE * 1.55)
            src = src[:max_len]
            src = apply_room_and_eq(src, local_rng)
            rms = math.sqrt(float(np.mean(src ** 2)) + 1e-9)
            t_rms = 10.0 ** (float(local_rng.uniform(-28.0, -6.0)) / 20.0)
            src = np.clip(src * (t_rms / rms), -0.95, 0.95)
            min_off = int(SAMPLE_RATE * 0.35)
            max_off = max(min_off + 160, clip_samples - len(src) - int(SAMPLE_RATE * 0.25))
            offset = int(local_rng.integers(min_off, max_off))
            buf[offset : offset + len(src)] = src
            if local_rng.random() < 0.80:
                bg = make_bg(clip_samples / SAMPLE_RATE, local_rng, prefer_bell=(target == "snooze"))
                buf = mix_at_snr(buf, bg[:clip_samples], float(local_rng.uniform(2.0, 28.0)))
            buf = maybe_agc2(buf, local_rng, prob=0.65)
        elif mode < 0.52:
            # Continuous 2-3 utterance hard-negative speech / phonetic-neighbor / babble stream + AGC2
            cursor = int(local_rng.integers(0, int(SAMPLE_RATE * 0.40)))
            for _ in range(int(local_rng.integers(2, 4))):
                src = neg_pool[int(local_rng.integers(0, len(neg_pool)))]
                if local_rng.random() < 0.30:
                    src = pitch_shift_resample(src, float(local_rng.uniform(-4.5, 5.0)))
                if local_rng.random() < 0.40:
                    src = speed_warp(src, float(local_rng.uniform(0.88, 1.15)))
                src, _ = trim_silence(src, pad_samples=320)
                src = apply_room_and_eq(src, local_rng)
                rms = math.sqrt(float(np.mean(src ** 2)) + 1e-9)
                t_rms = 10.0 ** (float(local_rng.uniform(-28.0, -6.0)) / 20.0)
                src = np.clip(src * (t_rms / rms), -0.95, 0.95)
                avail = clip_samples - cursor
                if avail < 1600:
                    break
                seg = src[:avail]
                buf[cursor : cursor + len(seg)] += seg
                cursor += len(seg) + int(local_rng.integers(800, 4800))
            if local_rng.random() < 0.75:
                bg = make_bg(clip_samples / SAMPLE_RATE, local_rng, prefer_bell=(target == "snooze"))
                buf = mix_at_snr(buf, bg[:clip_samples], float(local_rng.uniform(0.0, 26.0)))
            buf = maybe_agc2(buf, local_rng, prob=0.65)
        elif mode < 0.86:
            # Heavy AGC2-pumped room/office/kitchen/ultrasonic/transient/modulated-hiss torture clips (-45..-12 dBFS)!
            prefer_bell = target == "snooze"
            buf = make_bg(clip_samples / SAMPLE_RATE, local_rng, prefer_bell=prefer_bell)[:clip_samples]
            # Mix a second layer 45% of the time (e.g. HVAC hum + keyboard clicks or ultrasonic + chair creak)
            if local_rng.random() < 0.45:
                bg2 = make_bg(clip_samples / SAMPLE_RATE, local_rng, room_only=True)[:clip_samples]
                buf = np.clip(buf + bg2 * float(local_rng.uniform(0.2, 0.8)), -0.95, 0.95)
            rms = math.sqrt(float(np.mean(buf ** 2)) + 1e-9)
            t_rms = 10.0 ** (float(local_rng.uniform(-45.0, -12.0)) / 20.0)
            buf = np.clip(buf * (t_rms / rms), -0.95, 0.95).astype(np.float32)
            buf = maybe_agc2(buf, local_rng, prob=0.75)
        elif mode < 0.96:
            # Settled room floor followed by sudden transient burst (keyboard/creak/cough/dishes/burst) + AGC2!
            floor = make_bg(clip_samples / SAMPLE_RATE, local_rng, room_only=True)[:clip_samples]
            f_rms = math.sqrt(float(np.mean(floor ** 2)) + 1e-9)
            floor_target = 10.0 ** (float(local_rng.uniform(-52.0, -34.0)) / 20.0)
            buf = (floor * (floor_target / f_rms)).astype(np.float32)
            burst_kind = str(local_rng.choice(["keyboard_mouse", "chair_creak", "cough_throat", "footsteps_thuds", "cloth_rustle", "dishes", "broadband_bursts"]))
            burst = synth_noise_clip(burst_kind, float(local_rng.uniform(0.4, 1.2)), local_rng)
            pos = int(local_rng.integers(int(SAMPLE_RATE * 0.7), max(int(SAMPLE_RATE * 0.8), clip_samples - len(burst))))
            seg = burst[: clip_samples - pos]
            buf[pos : pos + len(seg)] += seg * float(local_rng.uniform(0.15, 0.85))
            buf = np.clip(buf, -0.95, 0.95).astype(np.float32)
            buf = maybe_agc2(buf, local_rng, prob=0.85)
        else:
            # Near silence / mic self-noise (+ occasional AGC2 boost on ultra-low hiss)
            buf = (local_rng.standard_normal(clip_samples).astype(np.float32)) * float(local_rng.uniform(1e-5, 4e-3))
            buf = maybe_agc2(buf, local_rng, prob=0.50)

        # Extract features with 1.2s PCAN-settling pre-roll 75% of the time (symmetric with positives!)
        if local_rng.random() < 0.75:
            lead_n = preroll_samples
            if mode < 0.28 and local_rng.random() < 0.30:
                # Digital-silence pre-roll matching clean isolated positives
                lead_sig = np.zeros(lead_n, dtype=np.float32)
            else:
                # Continuity pre-roll from the tail of the noise/room buffer
                lead_sig = np.resize(buf[: min(len(buf), lead_n)], lead_n).astype(np.float32)
            feats = extract_mww_features(np.concatenate([lead_sig, buf]))[preroll_frames : preroll_frames + clip_frames]
        else:
            feats = extract_mww_features(buf)[:clip_frames]
        if len(feats) < clip_frames:
            feats = np.pad(feats, ((0, clip_frames - len(feats)), (0, 0)))
        labels = np.zeros(n_steps, dtype=np.float32)
        mask = np.ones(n_steps, dtype=np.float32)
        return feats, labels, mask

    def quantize_feat_u8(f: np.ndarray) -> np.ndarray:
        return np.clip(np.round(f * (255.0 / FEATURE_SCALE_MAX)), 0, 255).astype(np.uint8)

    def build_split(n_pos: int, n_neg: int, pos_strata: dict[str, list[np.ndarray]], neg_pool: list[np.ndarray], split_seed: int, is_train: bool):
        total = n_pos + n_neg
        xs = np.empty((total, clip_frames, N_FEATURES), dtype=np.uint8)
        ys = np.empty((total, n_steps), dtype=np.float32)
        ms = np.empty((total, n_steps), dtype=np.float32)
        is_pos = np.zeros(total, dtype=np.uint8)

        def _worker(args: tuple[int, bool, int]):
            idx, pos_flag, s = args
            lrng = np.random.default_rng(s)
            if pos_flag:
                f, y, m = synthesize_positive(pos_strata, neg_pool, lrng, is_train=is_train)
            else:
                f, y, m = synthesize_negative(neg_pool, lrng)
            return idx, pos_flag, quantize_feat_u8(f), y, m

        tasks = [(i, True, split_seed + i * 17) for i in range(n_pos)] + [
            (n_pos + j, False, split_seed + 1_000_000 + j * 31) for j in range(n_neg)
        ]
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
            for idx, pos_flag, qf, y, m in ex.map(_worker, tasks):
                xs[idx] = qf
                ys[idx] = y
                ms[idx] = m
                is_pos[idx] = 1 if pos_flag else 0
        return xs, ys, ms, is_pos

    print(f"[corpus:{target}] Building train ({n_train_pos} pos + {n_train_neg} neg) & val ({n_val_pos} pos + {n_val_neg} neg)...", flush=True)
    tr_x, tr_y, tr_m, tr_p = build_split(n_train_pos, n_train_neg, pos_train_strata, neg_train_speech, seed, is_train=True)
    va_x, va_y, va_m, va_p = build_split(n_val_pos, n_val_neg, pos_eval_strata, neg_eval_speech, seed + 500_000, is_train=False)

    out_npz = corpus_dir / f"dataset_{target}.npz"
    np.savez(
        out_npz,
        tr_x=tr_x, tr_y=tr_y, tr_m=tr_m, tr_p=tr_p,
        va_x=va_x, va_y=va_y, va_m=va_m, va_p=va_p,
    )
    print(f"[corpus:{target}] Saved {out_npz} ({out_npz.stat().st_size / (1024*1024):.1f} MiB)", flush=True)

    # Also build a deterministic held-out WAV evaluation suite for the REAL Rust/C++ TFLM verifier!
    eval_wav_dir = corpus_dir / f"heldout_eval_{target}"
    pos_out_dir = eval_wav_dir / "positives"
    neg_out_dir = eval_wav_dir / "negatives"
    pos_out_dir.mkdir(parents=True, exist_ok=True)
    neg_out_dir.mkdir(parents=True, exist_ok=True)
    eval_rng = np.random.default_rng(seed + 999_999)

    # Emit every unseen eval voice at 4 conditions: clean (0.5m), room RIR +16 dB (2m),
    # room RIR +9 dB (3m / alarm bell for Snooze), and AGC2-pumped room (2m RIR + quiet room hiss -> AGC2).
    eval_files = sorted((wav_root / "pos" / target / "eval").glob("*.wav"))
    pos_count = 0
    for ef in eval_files:
        raw = _load_wav(ef)
        trimmed, _ = trim_silence(raw, pad_samples=640)
        for cond, do_rir, snr, do_agc2 in [
            ("clean", False, None, False),
            ("room16db", True, 16.0, False),
            ("far9db", True, 9.0, False),
            ("agc2room", True, 18.0, True),
        ]:
            sig = trimmed.copy()
            if do_rir:
                sig = apply_room_and_eq(sig, eval_rng)
            rms = math.sqrt(float(np.mean(sig ** 2)) + 1e-9)
            t_rms = 10.0 ** ((-12.0 if not do_rir else -20.0) / 20.0)
            sig = np.clip(sig * (t_rms / rms), -0.95, 0.95)
            # Pad with 1.2s leading silence (clears 1.0s startup cooloff!) + 0.9s trailing context
            lead = np.zeros(int(SAMPLE_RATE * 1.2), dtype=np.float32)
            trail = np.zeros(int(SAMPLE_RATE * 0.9), dtype=np.float32)
            clip = np.concatenate([lead, sig, trail])
            if snr is not None:
                bg = make_bg(len(clip) / SAMPLE_RATE, eval_rng, prefer_bell=(target == "snooze"), room_only=do_agc2)
                clip = mix_at_snr(clip, bg[: len(clip)], snr)
            if do_agc2:
                clip = apply_agc2_pump(clip, target_dbfs=-18.0, max_gain_db=40.0)
            _save_wav(pos_out_dir / f"{ef.stem}_{cond}.wav", clip)
            pos_count += 1

    # Build multi-minute continuous held-out hard-negative WAVs (EN, HE, RU, babble, kitchen, AGC2 room torture)
    neg_streams: dict[str, tuple[list[np.ndarray], bool]] = {
        "en_neighbors_and_chatter": (load_dir_wavs(wav_root / "neg_en" / "eval"), True),
        "he_chatter_and_neighbors": (load_dir_wavs(wav_root / "neg_he" / "eval"), True),
        "ru_chatter_and_neighbors": (load_dir_wavs(wav_root / "neg_ru" / "eval"), True),
        "baby_coos_and_babbles": (
            load_dir_wavs(wav_root / "neg_babble" / "eval")
            + [synth_noise_clip("baby_coo", 2.5, eval_rng) for _ in range(8)],
            True,
        ),
        "cross_phrase": (load_dir_wavs(wav_root / "pos" / other_target / "eval"), True),
        "kitchen_water_dishes_music_bells": (
            [synth_noise_clip(k, 10.0, eval_rng) for k in ("water", "fan", "dishes", "alarm_bell", "alarm_bell", "music", "hvac_fridge")],
            False,
        ),
        "agc2_office_room_torture": (
            [
                synth_noise_clip(k, 15.0, eval_rng)
                for k in (
                    "room_pink", "room_brown", "hvac_fridge", "ultrasonic_alias",
                    "keyboard_mouse", "chair_creak", "cough_throat", "footsteps_thuds",
                    "cloth_rustle", "modulated_hiss", "broadband_bursts",
                )
            ],
            False,
        ),
    }
    neg_total_s = 0.0
    for name, (segs, is_speech) in neg_streams.items():
        if not segs:
            continue
        parts = [synth_noise_clip("room_pink", 1.2, eval_rng) * 0.1]
        for seg in segs:
            s = apply_room_and_eq(seg, eval_rng) if is_speech else seg
            parts.append(s)
            parts.append(synth_noise_clip("room_pink", 0.35, eval_rng) * 0.1)
        stream = np.concatenate(parts)
        stream = apply_agc2_pump(stream, target_dbfs=-18.0, max_gain_db=40.0)
        _save_wav(neg_out_dir / f"neg_{name}.wav", stream)
        neg_total_s += len(stream) / SAMPLE_RATE
    print(f"[corpus:{target}] Held-out Rust eval WAVs: {pos_count} positives, {neg_total_s:.1f}s hard negatives in {eval_wav_dir}", flush=True)
    return out_npz


# ---------------------------------------------------------------------------
# Stage 2: PyTorch GPU Causal MixedNet Training & BatchNorm Folding
# ---------------------------------------------------------------------------


def build_training_only_continuous_negative_features(corpus_dir: Path, target: str, seed: int) -> list[np.ndarray]:
    """Build ~25 minutes of long continuous PCAN-settled AGC2-pumped negative feature streams
    strictly from TRAIN-only audio (zero overlap with eval voices/phrases) for multi-round
    online hard-negative peak mining."""
    rng = np.random.default_rng(seed + 77_777)
    wav_root = corpus_dir / "wavs"
    other_target = "snooze" if target == "hey_quack" else "hey_quack"

    def load_wavs(p: Path) -> list[np.ndarray]:
        return [_load_wav(f) for f in sorted(p.glob("*.wav"))] if p.is_dir() else []

    speech_groups: list[tuple[str, list[np.ndarray]]] = [
        ("en_train", load_wavs(wav_root / "neg_en" / "train")),
        ("he_train", load_wavs(wav_root / "neg_he" / "train")),
        ("ru_train", load_wavs(wav_root / "neg_ru" / "train")),
        ("babble_train", load_wavs(wav_root / "neg_babble" / "train") + [synth_noise_clip("baby_coo", 2.5, rng) for _ in range(12)]),
        ("cross_train", load_wavs(wav_root / "pos" / other_target / "train")),
    ]
    streams: list[np.ndarray] = []
    for _name, segs in speech_groups:
        if not segs:
            continue
        order = rng.permutation(len(segs))
        # Chunk ALL train speech clips into ~140s continuous AGC2 streams so no phonetic
        # near-neighbor is truncated out of Stage-B hard-negative peak mining!
        chunks: list[list[np.ndarray]] = []
        parts: list[np.ndarray] = [synth_noise_clip("room_pink", 1.8, rng) * 0.05]
        total_s = 0.0
        for idx in order:
            s = segs[int(idx)]
            if rng.random() < 0.30:
                s = pitch_shift_resample(s, float(rng.uniform(-3.5, 4.0)))
            if rng.random() < 0.65:
                s = apply_room_and_eq(s, rng)
            rms = math.sqrt(float(np.mean(s ** 2)) + 1e-9)
            s = s * (10.0 ** (float(rng.uniform(-28.0, -14.0)) / 20.0) / rms)
            parts.append(s)
            # Realistic 0.8..2.6s quiet-room pause so AGC2 pumps up between phonetic neighbors!
            gap_s = float(rng.uniform(0.80, 2.60))
            parts.append(synth_noise_clip("room_pink", gap_s, rng) * 0.04)
            total_s += len(s) / SAMPLE_RATE + gap_s
            if total_s >= 140.0:
                chunks.append(parts)
                parts = [synth_noise_clip("room_pink", 1.8, rng) * 0.05]
                total_s = 0.0
        if total_s > 4.0:
            chunks.append(parts)
        for ci, chunk_parts in enumerate(chunks):
            audio = np.concatenate(chunk_parts)
            target_db = -18.0 if (ci % 2 == 0) else -24.0
            pumped = apply_agc2_pump(audio, target_dbfs=target_db, max_gain_db=44.0)
            feats = extract_mww_features(pumped)
            if len(feats) >= 270:
                streams.append(np.clip(np.round(feats * (255.0 / FEATURE_SCALE_MAX)), 0, 255).astype(np.uint8))

    # Dedicated continuous PCAN-settled AGC2-pumped non-speech room/office/kitchen/ultrasonic torture streams
    # balanced ~50/50 against speech streams so Stage-B mining never starves acoustic room patterns!
    acoustic_recipes = [
        ("quiet_room_hvac_ultrasonic", ["room_pink", "room_brown", "room_white", "hvac_fridge", "ultrasonic_alias"]),
        ("office_keyboard_creaks_a", ["keyboard_mouse", "chair_creak", "room_pink", "cloth_rustle", "keyboard_mouse"]),
        ("office_keyboard_creaks_b", ["chair_creak", "keyboard_mouse", "ultrasonic_alias", "keyboard_mouse", "room_brown"]),
        ("kitchen_dishes_water_bells", ["hvac_fridge", "dishes", "water", "alarm_bell", "fan", "dishes"]),
        ("coughs_footsteps_rustles_a", ["cough_throat", "footsteps_thuds", "cloth_rustle", "music", "cough_throat"]),
        ("coughs_footsteps_rustles_b", ["footsteps_thuds", "cough_throat", "chair_creak", "cloth_rustle", "cough_throat"]),
        ("modulated_hiss_bursts_a", ["swept_hiss_and_bursts", "swept_hiss_and_bursts", "broadband_bursts", "swept_hiss_and_bursts", "modulated_hiss"]),
        ("modulated_hiss_bursts_b", ["swept_hiss_and_bursts", "modulated_hiss", "swept_hiss_and_bursts", "broadband_bursts", "swept_hiss_and_bursts"]),
        ("modulated_hiss_bursts_c", ["modulated_hiss", "broadband_bursts", "swept_hiss_and_bursts", "modulated_hiss", "broadband_bursts"]),
        ("modulated_hiss_bursts_d", ["swept_hiss_and_bursts", "cough_throat", "broadband_bursts", "keyboard_mouse", "swept_hiss_and_bursts"]),
    ]
    for _rname, kinds in acoustic_recipes:
        segs = []
        for _rep in range(3):
            for k in kinds:
                segs.append(synth_noise_clip(k, 10.0, rng))
        raw = np.concatenate(segs)
        # Realistic quiet-room floor (-55..-36 dBFS) + bursts so AGC2 pumps hard between events!
        for target_db, max_g, init_g in [(-28.0, 14.0, 8.0), (-22.0, 38.0, 15.0), (-16.0, 46.0, 18.0)]:
            scaled = raw * (0.25 if target_db <= -26.0 else 0.35)
            pumped = apply_agc2_pump(scaled, target_dbfs=target_db, max_gain_db=max_g, initial_gain_db=init_g)
            feats = extract_mww_features(pumped)
            if len(feats) >= 270:
                streams.append(np.clip(np.round(feats * (255.0 / FEATURE_SCALE_MAX)), 0, 255).astype(np.uint8))

    # Dedicated high-density quiet-floor (-52 dBFS) phonetic-neighbor AGC2 pumping stream (single short
    # near-neighbor words spaced 1.5..3.5s apart so AGC2 pumps to max gain right before each word!)
    short_negs = [s for s in load_wavs(wav_root / "neg_en" / "train") if len(s) <= int(SAMPLE_RATE * 1.4)]
    short_negs += [s for s in load_wavs(wav_root / "neg_he" / "train") if len(s) <= int(SAMPLE_RATE * 1.6)]
    short_negs += [s for s in load_wavs(wav_root / "neg_ru" / "train") if len(s) <= int(SAMPLE_RATE * 1.6)]
    if short_negs:
        order = rng.permutation(len(short_negs))
        parts = [synth_noise_clip("room_pink", 2.0, rng) * 0.03]
        total_s = 0.0
        for idx in order:
            s = short_negs[int(idx)]
            rms = math.sqrt(float(np.mean(s ** 2)) + 1e-9)
            s = s * (10.0 ** (float(rng.uniform(-28.0, -14.0)) / 20.0) / rms)
            parts.append(s)
            gap_s = float(rng.uniform(1.2, 3.2))
            parts.append(synth_noise_clip("room_pink", gap_s, rng) * 0.03)
            total_s += len(s) / SAMPLE_RATE + gap_s
            if total_s >= 220.0:
                break
        audio = np.concatenate(parts)
        for target_db, max_g in [(-26.0, 14.0), (-18.0, 44.0)]:
            pumped = apply_agc2_pump(audio, target_dbfs=target_db, max_gain_db=max_g, initial_gain_db=15.0)
            feats = extract_mww_features(pumped)
            if len(feats) >= 270:
                streams.append(np.clip(np.round(feats * (255.0 / FEATURE_SCALE_MAX)), 0, 255).astype(np.uint8))
    return streams


def train_pytorch(
    dataset_npz: Path,
    weights_out: Path,
    epochs: int,
    batch_size: int,
    lr: float,
    seed: int,
    mine_streams_npz: Path | None = None,
    window_size: int = 10,
    pos_weight: float = 5.4,
) -> None:
    import torch
    import torch.nn as nn
    import torch.nn.functional as F

    torch.set_num_threads(4)
    torch.manual_seed(seed)
    np.random.seed(seed)
    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    print(f"[train] PyTorch {torch.__version__} on {device} (dataset={dataset_npz.name}, epochs={epochs}, window={window_size})", flush=True)

    data = np.load(dataset_npz)
    tr_x = torch.from_numpy(data["tr_x"])  # [N, 240, 40] uint8
    tr_y = torch.from_numpy(data["tr_y"])  # [N, 80] float32
    tr_m = torch.from_numpy(data["tr_m"])  # [N, 80] float32
    tr_p = data["tr_p"]
    va_x = torch.from_numpy(data["va_x"]).float() * (FEATURE_SCALE_MAX / 255.0)
    va_y = torch.from_numpy(data["va_y"])
    va_m = torch.from_numpy(data["va_m"])
    va_p = data["va_p"]

    class CausalMixedNet(nn.Module):
        def __init__(self):
            super().__init__()
            c0, c1, c2, c3, hs = ARCH["c0"], ARCH["c1"], ARCH["c2"], ARCH["c3"], ARCH["head_steps"]
            self.conv0 = nn.Conv1d(N_FEATURES, c0, kernel_size=5, stride=STRIDE, bias=True)
            self.bn0 = nn.BatchNorm1d(c0)

            self.dw1 = nn.Conv1d(c0, c0, kernel_size=5, groups=c0, bias=True)
            self.bn_dw1 = nn.BatchNorm1d(c0)
            self.pw1 = nn.Conv1d(c0, c1, kernel_size=1, bias=True)
            self.bn_pw1 = nn.BatchNorm1d(c1)

            self.dw2a = nn.Conv1d(c1 // 2, c1 // 2, kernel_size=7, groups=c1 // 2, bias=True)
            self.bn_dw2a = nn.BatchNorm1d(c1 // 2)
            self.dw2b = nn.Conv1d(c1 // 2, c1 // 2, kernel_size=9, groups=c1 // 2, bias=True)
            self.bn_dw2b = nn.BatchNorm1d(c1 // 2)
            self.pw2 = nn.Conv1d(c1, c2, kernel_size=1, bias=True)
            self.bn_pw2 = nn.BatchNorm1d(c2)

            self.dw3a = nn.Conv1d(c2 // 2, c2 // 2, kernel_size=11, groups=c2 // 2, bias=True)
            self.bn_dw3a = nn.BatchNorm1d(c2 // 2)
            self.dw3b = nn.Conv1d(c2 // 2, c2 // 2, kernel_size=15, groups=c2 // 2, bias=True)
            self.bn_dw3b = nn.BatchNorm1d(c2 // 2)
            self.pw3 = nn.Conv1d(c2, c3, kernel_size=1, bias=True)
            self.bn_pw3 = nn.BatchNorm1d(c3)

            self.drop2 = nn.Dropout1d(0.05)
            self.drop3 = nn.Dropout1d(0.05)
            self.drop = nn.Dropout(0.15)
            # Temporal head conv1d(kernel=head_steps) is algebraically identical to ring-buffer concat + Flatten + FC!
            self.head = nn.Conv1d(c3, 1, kernel_size=hs, bias=True)

        def forward(self, x_btf: torch.Tensor) -> torch.Tensor:
            # x_btf: [B, T, 40] -> [B, 40, T]
            x = x_btf.transpose(1, 2)
            # Layer 0: left-pad 2 frames so first output uses [0, 0, f0, f1, f2]
            h = F.relu(self.bn0(self.conv0(F.pad(x, (2, 0)))))
            # Layer 1: causal DW(5) + PW(1)
            h = self.bn_dw1(self.dw1(F.pad(h, (4, 0))))
            h = F.relu(self.bn_pw1(self.pw1(h)))
            # Layer 2: MixConv(7, 9) + PW(1)
            h2a, h2b = torch.chunk(h, 2, dim=1)
            h2a = self.bn_dw2a(self.dw2a(F.pad(h2a, (6, 0))))
            h2b = self.bn_dw2b(self.dw2b(F.pad(h2b, (8, 0))))
            h = self.drop2(F.relu(self.bn_pw2(self.pw2(torch.cat([h2a, h2b], dim=1)))))
            # Layer 3: MixConv(11, 15) + PW(1)
            h3a, h3b = torch.chunk(h, 2, dim=1)
            h3a = self.bn_dw3a(self.dw3a(F.pad(h3a, (10, 0))))
            h3b = self.bn_dw3b(self.dw3b(F.pad(h3b, (14, 0))))
            h = self.drop3(F.relu(self.bn_pw3(self.pw3(torch.cat([h3a, h3b], dim=1)))))
            h = self.drop(h)
            # Layer 4: causal temporal head (kernel=head_steps -> left-pad head_steps-1)
            logits = self.head(F.pad(h, (ARCH["head_steps"] - 1, 0))).squeeze(1)  # [B, S]
            return logits

    model = CausalMixedNet().to(device)
    opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=8e-4)
    sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=epochs, eta_min=lr * 0.02)

    def spec_augment(xb: torch.Tensor) -> torch.Tensor:
        # xb: [B, T, 40] float32 in [0, 26]
        B, T, Fdim = xb.shape
        out = xb.clone()
        # Mild gain/offset jitter in log-mel domain
        out = out + torch.empty((B, 1, 1), device=xb.device).uniform_(-1.0, 1.0)
        out = out + torch.randn_like(out) * 0.25
        # Frequency masking (1..5 bins)
        for _ in range(2):
            f0 = torch.randint(0, Fdim - 5, (B,), device=xb.device)
            fw = torch.randint(1, 6, (B,), device=xb.device)
            ar = torch.arange(Fdim, device=xb.device)[None, :]
            m = (ar >= f0[:, None]) & (ar < (f0 + fw)[:, None])
            out = out.masked_fill(m[:, None, :], 0.0)
        # Time masking (1..6 frames)
        if torch.rand(1).item() < 0.75:
            t0 = torch.randint(0, T - 7, (B,), device=xb.device)
            tw = torch.randint(1, 7, (B,), device=xb.device)
            ar = torch.arange(T, device=xb.device)[None, :]
            m = (ar >= t0[:, None]) & (ar < (t0 + tw)[:, None])
            out = out.masked_fill(m[:, :, None], 0.0)
        return out.clamp(0.0, FEATURE_SCALE_MAX)

    def compute_loss(logits: torch.Tensor, y: torch.Tensor, m: torch.Tensor) -> torch.Tensor:
        probs = torch.sigmoid(logits)
        # Mild positive label smoothing (0.985) prevents overconfident logits & improves INT8 calibration
        y_smooth = torch.where(y > 0.5, torch.full_like(y, 0.985), torch.zeros_like(y))
        bce = F.binary_cross_entropy_with_logits(logits, y_smooth, reduction="none")
        pt = torch.where(y > 0.5, probs, 1.0 - probs)
        focal = ((1.0 - pt).clamp(min=1e-4) ** 2.0) * bce
        pos_w = torch.where(y > 0.5, float(pos_weight), 1.0)
        base_loss = (focal * pos_w * m).sum() / m.sum().clamp(min=1.0)

        # Online Hard-Negative Peak Mining (top-6 negative frames) + exact `window_size`-step
        # sliding-window suppression on pure-negative clips!
        neg_mask = (y < 0.5) & (m > 0.5)
        neg_logits = logits.masked_fill(~neg_mask, -20.0)
        topk_neg, _ = torch.topk(neg_logits, k=6, dim=1)
        hard_neg_loss = F.binary_cross_entropy_with_logits(topk_neg, torch.zeros_like(topk_neg))

        # Direct `window_size`-step sliding-window losses (symmetric for positives & negatives — matches ESPHome SlidingWindow!)
        win_all = F.avg_pool1d(probs.unsqueeze(1), kernel_size=window_size, stride=1).squeeze(1)
        is_pure_neg = (y.max(dim=1).values < 0.5)
        if is_pure_neg.any():
            win_neg = win_all[is_pure_neg]
            win_neg_pen = ((win_neg - 0.015).clamp(min=0.0) ** 2).max(dim=1).values.mean()
            win_neg_topk = torch.topk(win_neg, k=min(6, win_neg.shape[1]), dim=1).values
            win_neg_pen = win_neg_pen + 0.65 * ((win_neg_topk - 0.015).clamp(min=0.0) ** 2).mean()
        else:
            win_neg_pen = torch.tensor(0.0, device=logits.device)

        is_pos_clip = ~is_pure_neg
        if is_pos_clip.any():
            # Reward peak `window_size`-step sliding window on every positive clip to reach >= 0.97!
            pos_region = (y[is_pos_clip] > 0.5) | (m[is_pos_clip] < 0.5)
            pos_reg_w = F.max_pool1d(pos_region.float().unsqueeze(1), kernel_size=window_size, stride=1).squeeze(1) > 0.5
            win_pos = win_all[is_pos_clip].masked_fill(~pos_reg_w, 0.0)
            peak_pos_win = win_pos.max(dim=1).values.clamp(min=1e-4, max=0.9999)
            win_pos_loss = F.binary_cross_entropy(peak_pos_win, torch.full_like(peak_pos_win, 0.985))
        else:
            win_pos_loss = torch.tensor(0.0, device=logits.device)

        return base_loss + 1.35 * hard_neg_loss + 6.2 * win_neg_pen + 1.35 * win_pos_loss

    def eval_window_metrics() -> tuple[float, float, float, float]:
        model.eval()
        with torch.no_grad():
            all_probs = []
            for i in range(0, len(va_x), 256):
                xb = va_x[i : i + 256].to(device)
                all_probs.append(torch.sigmoid(model(xb)).cpu().numpy())
            probs = np.concatenate(all_probs, axis=0)
        # Exact runtime `window_size`-step sliding window mean!
        kernel = np.ones(window_size, dtype=np.float32) / float(window_size)
        win_max = np.array([np.convolve(p, kernel, mode="valid").max() for p in probs])
        pos_scores = win_max[va_p == 1]
        neg_scores = win_max[va_p == 0]
        max_neg = float(neg_scores.max())
        # Recall at cutoff strictly above max_neg + 0.12 (zero val FPs with strong margin!)
        safe_cut = min(0.96, max(0.88, max_neg + 0.12))
        recall_zero_fp = float(np.mean(pos_scores > safe_cut))
        recall_at_90 = float(np.mean(pos_scores > 0.90))
        fp_at_90 = int(np.sum(neg_scores > 0.90))
        return recall_zero_fp, recall_at_90, max_neg, float(fp_at_90)

    n_train = len(tr_x)
    best_score = -1.0
    best_state = None

    for ep in range(1, epochs + 1):
        model.train()
        perm = torch.randperm(n_train)
        loss_sum = 0.0
        steps = 0
        for i in range(0, n_train, batch_size):
            idx = perm[i : i + batch_size]
            xb = tr_x[idx].to(device, non_blocking=True).float() * (FEATURE_SCALE_MAX / 255.0)
            xb = spec_augment(xb)
            yb = tr_y[idx].to(device, non_blocking=True)
            mb = tr_m[idx].to(device, non_blocking=True)
            opt.zero_grad(set_to_none=True)
            logits = model(xb)
            loss = compute_loss(logits, yb, mb)
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
            opt.step()
            loss_sum += float(loss.item())
            steps += 1
        sched.step()

        if ep % 5 == 0 or ep == epochs:
            rec_z, rec90, max_neg, fp90 = eval_window_metrics()
            # Composite score favors 100% zero-FP recall + wide margin over max_neg
            score = rec_z + 0.35 * (1.0 - max_neg) - 0.05 * fp90
            if score > best_score:
                best_score = score
                best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
            print(
                f"  epoch {ep:3d}/{epochs}: loss={loss_sum/steps:.4f} "
                f"val_rec@0FP={rec_z*100:.1f}% val_rec@0.90={rec90*100:.1f}% "
                f"val_fp@0.90={int(fp90)} max_neg={max_neg:.3f}",
                flush=True,
            )

    assert best_state is not None
    model.load_state_dict(best_state)

    # Optional Stage-B: Online Hard-Negative Mining on continuous TRAIN-only streams!
    # Eliminates PCAN-settled silence->speech onset and continuous-chatter false triggers
    # without ever peeking at held-out eval voices or phrases.
    if mine_streams_npz is not None and mine_streams_npz.is_file():
        print(f"[train] Stage-B: Mining continuous TRAIN-only hard-negative streams from {mine_streams_npz.name}...", flush=True)
        st_npz = np.load(mine_streams_npz)
        cont_streams = [st_npz[k] for k in sorted(st_npz.files)]
        clip_frames = tr_x.shape[1]
        n_steps = tr_y.shape[1]

        def mine_windows(max_windows: int = 3200, score_floor: float = 0.05) -> torch.Tensor:
            model.eval()
            peaks: list[tuple[float, np.ndarray]] = []
            bg_samples: list[np.ndarray] = []
            win_kernel = np.ones(window_size, dtype=np.float32) / float(window_size)
            with torch.no_grad():
                for st in cont_streams:
                    # Run full continuous stream through causal Conv1d in one GPU pass!
                    seq_len = (len(st) // STRIDE) * STRIDE
                    if seq_len < clip_frames:
                        continue
                    x_f = torch.from_numpy(st[:seq_len]).to(device).float().unsqueeze(0) * (FEATURE_SCALE_MAX / 255.0)
                    probs = torch.sigmoid(model(x_f))[0].cpu().numpy()
                    win_s = np.convolve(probs, win_kernel, mode="valid")
                    step_idx = 10
                    while step_idx < len(win_s):
                        if win_s[step_idx] >= score_floor:
                            end_step = step_idx + window_size - 1
                            end_frame = min(seq_len, (end_step + 12) * STRIDE)
                            start_frame = max(0, end_frame - clip_frames)
                            if end_frame - start_frame == clip_frames:
                                peaks.append((float(win_s[step_idx]), st[start_frame:end_frame].copy()))
                            step_idx += 12  # 360 ms stride between mined peaks
                        else:
                            step_idx += 1
                    # Sample settled background windows uniformly (capped so they never drown mined peaks!)
                    for start_f in range(0, seq_len - clip_frames, clip_frames * 4):
                        bg_samples.append(st[start_f : start_f + clip_frames].copy())
            peaks.sort(key=lambda t: t[0], reverse=True)
            chosen: list[np.ndarray] = []
            # Oversample true hard peaks (3x for >=0.15, 2x for >=0.05) so mining focuses tightly on failure modes!
            for sc, arr in peaks[:max_windows]:
                reps = 3 if sc >= 0.15 else 2
                for _ in range(reps):
                    chosen.append(arr)
            # Keep a compact settled-background anchor (<= 450 windows across speech + acoustic)
            if bg_samples:
                step_bg = max(1, len(bg_samples) // 450)
                chosen.extend(bg_samples[::step_bg][:450])
            chosen = chosen[:max_windows]
            peak_s = peaks[0][0] if peaks else 0.0
            print(
                f"  mined {len(chosen)} windows ({len(peaks)} peaks, peak_win{window_size}={peak_s:.3f}, "
                f">0.50={sum(s > 0.50 for s, _ in peaks)}, >0.20={sum(s > 0.20 for s, _ in peaks)})",
                flush=True,
            )
            return torch.from_numpy(np.stack(chosen, axis=0)) if chosen else torch.empty((0, clip_frames, N_FEATURES), dtype=torch.uint8)

        # 3-round cumulative hard-negative peak mining so earlier hard negatives are never forgotten!
        accum_mined: list[torch.Tensor] = []
        round_lrs = [lr * 0.35, lr * 0.20, lr * 0.12]
        round_epochs = [28, 25, 22]
        for m_round in range(3):
            mined_x = mine_windows(max_windows=3200, score_floor=0.05)
            if len(mined_x) == 0:
                break
            accum_mined.append(mined_x)
            all_mined = torch.cat(accum_mined, dim=0)
            if len(all_mined) > 6400:
                all_mined = all_mined[-6400:]
            aug_x = torch.cat([tr_x, all_mined], dim=0)
            aug_y = torch.cat([tr_y, torch.zeros((len(all_mined), n_steps), dtype=torch.float32)], dim=0)
            aug_m = torch.cat([tr_m, torch.ones((len(all_mined), n_steps), dtype=torch.float32)], dim=0)
            ft_epochs = round_epochs[m_round]
            ft_opt = torch.optim.AdamW(model.parameters(), lr=round_lrs[m_round], weight_decay=1e-3)
            ft_sched = torch.optim.lr_scheduler.CosineAnnealingLR(ft_opt, T_max=ft_epochs, eta_min=lr * 0.02)
            round_best_score = -1.0
            round_best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
            for ep in range(1, ft_epochs + 1):
                model.train()
                perm = torch.randperm(len(aug_x))
                loss_sum = 0.0
                steps = 0
                for i in range(0, len(aug_x), batch_size):
                    idx = perm[i : i + batch_size]
                    xb = aug_x[idx].to(device, non_blocking=True).float() * (FEATURE_SCALE_MAX / 255.0)
                    xb = spec_augment(xb)
                    yb = aug_y[idx].to(device, non_blocking=True)
                    mb = aug_m[idx].to(device, non_blocking=True)
                    ft_opt.zero_grad(set_to_none=True)
                    logits = model(xb)
                    loss = compute_loss(logits, yb, mb)
                    loss.backward()
                    torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
                    ft_opt.step()
                    loss_sum += float(loss.item())
                    steps += 1
                ft_sched.step()
                if ep % 5 == 0 or ep == ft_epochs:
                    rec_z, rec90, max_neg, fp90 = eval_window_metrics()
                    score = rec_z + 0.60 * (1.0 - max_neg) - 0.15 * fp90
                    if score > round_best_score:
                        round_best_score = score
                        round_best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
                    print(
                        f"  [mine r{m_round+1}] ep {ep:2d}/{ft_epochs}: loss={loss_sum/steps:.4f} "
                        f"val_rec@0FP={rec_z*100:.1f}% val_rec@0.90={rec90*100:.1f}% "
                        f"val_fp@0.90={int(fp90)} max_neg={max_neg:.3f}",
                        flush=True,
                    )
            model.load_state_dict(round_best_state)

    model.eval().cpu()

    # Fold BatchNorm into Conv1d weights/biases cleanly!
    def fold_conv_bn(conv: nn.Conv1d, bn: nn.BatchNorm1d) -> tuple[np.ndarray, np.ndarray]:
        w = conv.weight.detach().numpy()  # [C_out, C_in_per_group, K]
        b = conv.bias.detach().numpy() if conv.bias is not None else np.zeros(w.shape[0], dtype=np.float32)
        gamma = bn.weight.detach().numpy()
        beta = bn.bias.detach().numpy()
        mean = bn.running_mean.detach().numpy()
        var = bn.running_var.detach().numpy()
        scale = gamma / np.sqrt(var + bn.eps)
        w_f = w * scale[:, None, None]
        b_f = (b - mean) * scale + beta
        return w_f.astype(np.float32), b_f.astype(np.float32)

    w0, b0 = fold_conv_bn(model.conv0, model.bn0)
    dw1, db1 = fold_conv_bn(model.dw1, model.bn_dw1)
    pw1, pb1 = fold_conv_bn(model.pw1, model.bn_pw1)
    dw2a, db2a = fold_conv_bn(model.dw2a, model.bn_dw2a)
    dw2b, db2b = fold_conv_bn(model.dw2b, model.bn_dw2b)
    pw2, pb2 = fold_conv_bn(model.pw2, model.bn_pw2)
    dw3a, db3a = fold_conv_bn(model.dw3a, model.bn_dw3a)
    dw3b, db3b = fold_conv_bn(model.dw3b, model.bn_dw3b)
    pw3, pb3 = fold_conv_bn(model.pw3, model.bn_pw3)
    head_w = model.head.weight.detach().numpy().astype(np.float32)  # [1, c3, head_steps]
    head_b = model.head.bias.detach().numpy().astype(np.float32)   # [1]

    # Save a small validation probe (first 4 clips) to assert <1e-4 float parity in TF export!
    with torch.no_grad():
        probe_x = va_x[:4].numpy().astype(np.float32)
        probe_probs = torch.sigmoid(model(va_x[:4])).numpy().astype(np.float32)

    weights_out.parent.mkdir(parents=True, exist_ok=True)
    np.savez(
        weights_out,
        w0=w0, b0=b0,
        dw1=dw1, db1=db1, pw1=pw1, pb1=pb1,
        dw2a=dw2a, db2a=db2a, dw2b=dw2b, db2b=db2b, pw2=pw2, pb2=pb2,
        dw3a=dw3a, db3a=db3a, dw3b=dw3b, db3b=db3b, pw3=pw3, pb3=pb3,
        head_w=head_w, head_b=head_b,
        probe_x=probe_x, probe_probs=probe_probs,
    )
    print(f"[train] Saved folded weights to {weights_out}", flush=True)


# ---------------------------------------------------------------------------
# Stage 3: TensorFlow Streaming Module + INT8 TFLite Export + Calibration
# ---------------------------------------------------------------------------


def export_streaming_tflite(
    weights_npz: Path,
    dataset_npz: Path,
    tflite_out: Path,
    manifest_out: Path,
    wake_word_phrase: str,
    trained_languages: list[str],
    sliding_window_size: int = 10,
    min_cutoff: float = 0.90,
    cutoff_override: float | None = None,
) -> None:
    import tensorflow as tf

    os.environ.setdefault("OMP_NUM_THREADS", "4")
    os.environ.setdefault("TF_NUM_INTRAOP_THREADS", "4")
    w = np.load(weights_npz)
    data = np.load(dataset_npz)

    # Convert PyTorch Conv1d weights to TensorFlow Conv2d/DepthwiseConv2d NHWC layout:
    # PyTorch Conv1d: [C_out, C_in, K] -> TF Conv2d: [K, 1, C_in, C_out]
    def pt_conv_to_tf(arr: np.ndarray) -> np.ndarray:
        return np.transpose(arr, (2, 1, 0))[:, None, :, :].astype(np.float32)

    # PyTorch DWConv1d (groups=C): [C, 1, K] -> TF DepthwiseConv2d: [K, 1, C, 1]
    def pt_dw_to_tf(arr: np.ndarray) -> np.ndarray:
        return np.transpose(arr, (2, 0, 1))[:, None, :, :].astype(np.float32)

    # PyTorch head Conv1d: [1, C3, hs] -> TF Flatten([1, hs, 1, C3]) + MatMul([hs*C3, 1])
    # Flatten order is [t=0,c=0..C3-1, t=1,c=0..C3-1, ...] => transpose(2, 1, 0).reshape(hs*C3, 1)
    fc_w = np.transpose(w["head_w"], (2, 1, 0)).reshape(-1, 1).astype(np.float32)
    fc_b = w["head_b"].astype(np.float32)

    c0, c1, c2, c3, hs = ARCH["c0"], ARCH["c1"], ARCH["c2"], ARCH["c3"], ARCH["head_steps"]

    class StreamingMixedNetTF(tf.Module):
        def __init__(self):
            super().__init__()
            self.s0 = tf.Variable(tf.zeros([1, 2, 1, N_FEATURES], dtype=tf.float32), trainable=False, name="s0")
            self.s1 = tf.Variable(tf.zeros([1, 4, 1, c0], dtype=tf.float32), trainable=False, name="s1")
            self.s2 = tf.Variable(tf.zeros([1, 8, 1, c1], dtype=tf.float32), trainable=False, name="s2")
            self.s3 = tf.Variable(tf.zeros([1, 14, 1, c2], dtype=tf.float32), trainable=False, name="s3")
            self.s4 = tf.Variable(tf.zeros([1, hs - 1, 1, c3], dtype=tf.float32), trainable=False, name="s4")

            self.w0, self.b0 = tf.constant(pt_conv_to_tf(w["w0"])), tf.constant(w["b0"])
            self.dw1, self.db1 = tf.constant(pt_dw_to_tf(w["dw1"])), tf.constant(w["db1"])
            self.pw1, self.pb1 = tf.constant(pt_conv_to_tf(w["pw1"])), tf.constant(w["pb1"])
            self.dw2a, self.db2a = tf.constant(pt_dw_to_tf(w["dw2a"])), tf.constant(w["db2a"])
            self.dw2b, self.db2b = tf.constant(pt_dw_to_tf(w["dw2b"])), tf.constant(w["db2b"])
            self.pw2, self.pb2 = tf.constant(pt_conv_to_tf(w["pw2"])), tf.constant(w["pb2"])
            self.dw3a, self.db3a = tf.constant(pt_dw_to_tf(w["dw3a"])), tf.constant(w["db3a"])
            self.dw3b, self.db3b = tf.constant(pt_dw_to_tf(w["dw3b"])), tf.constant(w["db3b"])
            self.pw3, self.pb3 = tf.constant(pt_conv_to_tf(w["pw3"])), tf.constant(w["pb3"])
            self.fc_w, self.fc_b = tf.constant(fc_w), tf.constant(fc_b)

        def reset_states(self):
            for s in (self.s0, self.s1, self.s2, self.s3, self.s4):
                s.assign(tf.zeros_like(s))

        @tf.function(input_signature=[tf.TensorSpec(shape=[1, STRIDE, N_FEATURES], dtype=tf.float32, name="input_audio")])
        def __call__(self, x):
            x = tf.reshape(x, [1, STRIDE, 1, N_FEATURES])

            cat0 = tf.concat([self.s0, x], axis=1)
            self.s0.assign(cat0[:, -2:, :, :])
            h = tf.nn.relu(tf.nn.conv2d(cat0, self.w0, strides=[1, STRIDE, 1, 1], padding="VALID") + self.b0)

            cat1 = tf.concat([self.s1, h], axis=1)
            self.s1.assign(cat1[:, -4:, :, :])
            h = tf.nn.depthwise_conv2d(cat1, self.dw1, strides=[1, 1, 1, 1], padding="VALID") + self.db1
            h = tf.nn.relu(tf.nn.conv2d(h, self.pw1, strides=[1, 1, 1, 1], padding="VALID") + self.pb1)

            cat2 = tf.concat([self.s2, h], axis=1)
            self.s2.assign(cat2[:, -8:, :, :])
            b2a, b2b = tf.split(cat2, [c1 // 2, c1 // 2], axis=-1)
            h2a = tf.nn.depthwise_conv2d(b2a[:, -7:, :, :], self.dw2a, strides=[1, 1, 1, 1], padding="VALID") + self.db2a
            h2b = tf.nn.depthwise_conv2d(b2b, self.dw2b, strides=[1, 1, 1, 1], padding="VALID") + self.db2b
            h = tf.concat([h2a, h2b], axis=-1)
            h = tf.nn.relu(tf.nn.conv2d(h, self.pw2, strides=[1, 1, 1, 1], padding="VALID") + self.pb2)

            cat3 = tf.concat([self.s3, h], axis=1)
            self.s3.assign(cat3[:, -14:, :, :])
            b3a, b3b = tf.split(cat3, [c2 // 2, c2 // 2], axis=-1)
            h3a = tf.nn.depthwise_conv2d(b3a[:, -11:, :, :], self.dw3a, strides=[1, 1, 1, 1], padding="VALID") + self.db3a
            h3b = tf.nn.depthwise_conv2d(b3b, self.dw3b, strides=[1, 1, 1, 1], padding="VALID") + self.db3b
            h = tf.concat([h3a, h3b], axis=-1)
            h = tf.nn.relu(tf.nn.conv2d(h, self.pw3, strides=[1, 1, 1, 1], padding="VALID") + self.pb3)

            cat4 = tf.concat([self.s4, h], axis=1)
            self.s4.assign(cat4[:, -(hs - 1) :, :, :])
            flat = tf.reshape(cat4, [1, hs * c3])
            logits = tf.matmul(flat, self.fc_w) + self.fc_b
            return tf.math.sigmoid(logits)

    tf_mod = StreamingMixedNetTF()

    # 1. Verify exact numerical parity between PyTorch causal forward pass and TF streaming steps!
    probe_x = w["probe_x"]
    probe_probs = w["probe_probs"]
    max_diff = 0.0
    for bi in range(len(probe_x)):
        tf_mod.reset_states()
        for step in range(probe_x.shape[1] // STRIDE):
            chunk = probe_x[bi, step * STRIDE : (step + 1) * STRIDE, :][None, :, :]
            p = float(tf_mod(tf.constant(chunk)).numpy()[0, 0])
            max_diff = max(max_diff, abs(p - float(probe_probs[bi, step])))
    print(f"[export] PyTorch <-> TF streaming float parity max_diff={max_diff:.2e}", flush=True)
    assert max_diff < 1e-4, f"streaming parity mismatch: {max_diff}"

    # 2. Convert to full-INT8 streaming TFLite with real microfrontend representative dataset!
    tf_mod.reset_states()
    concrete = tf_mod.__call__.get_concrete_function()
    conv = tf.lite.TFLiteConverter.from_concrete_functions([concrete], tf_mod)
    conv.optimizations = [tf.lite.Optimize.DEFAULT]
    conv.target_spec.supported_ops = [tf.lite.OpsSet.TFLITE_BUILTINS_INT8]
    conv.inference_input_type = tf.int8
    conv.inference_output_type = tf.uint8
    conv.experimental_enable_resource_variables = True
    conv._experimental_variable_quantization = True

    tr_x_u8 = data["tr_x"]
    tr_p = data["tr_p"]
    pos_indices = np.where(tr_p == 1)[0][:24]
    neg_indices = np.where(tr_p == 0)[0][:24]
    rep_indices = np.concatenate([pos_indices, neg_indices])

    def rep_dataset():
        # Include real positive & AGC2-pumped negative streams + exact [0.0, 26.0] range endpoints
        # so TFLite always quantizes input to scale=26/255, zp=-128 cleanly!
        for idx in rep_indices:
            seq = tr_x_u8[idx].astype(np.float32) * (FEATURE_SCALE_MAX / 255.0)
            for step in range(seq.shape[0] // STRIDE):
                yield [seq[step * STRIDE : (step + 1) * STRIDE, :][None, :, :]]
        bounds = np.zeros((1, STRIDE, N_FEATURES), dtype=np.float32)
        bounds[0, 0, :] = 0.0
        bounds[0, 1, :] = FEATURE_SCALE_MAX
        yield [bounds]

    conv.representative_dataset = rep_dataset
    tflite_bytes = conv.convert()

    # 3. Verify TFLite binary contract (ops, input/output shapes & quant params, file size <= 60 KiB)
    interp = tf.lite.Interpreter(model_content=tflite_bytes)
    interp.allocate_tensors()
    in_d = interp.get_input_details()[0]
    out_d = interp.get_output_details()[0]
    in_scale = float(in_d["quantization_parameters"]["scales"][0])
    in_zp = int(in_d["quantization_parameters"]["zero_points"][0])
    out_scale = float(out_d["quantization_parameters"]["scales"][0])
    out_zp = int(out_d["quantization_parameters"]["zero_points"][0])
    ops = {o["op_name"] for o in interp._get_ops_details()}
    unsupported = ops - MWW_ALLOWED_OPS
    print(
        f"[export] TFLite size={len(tflite_bytes)} B ({len(tflite_bytes)/1024:.1f} KiB), "
        f"in={in_d['shape'].tolist()} {in_d['dtype'].__name__} scale={in_scale:.6f} zp={in_zp}, "
        f"out={out_d['shape'].tolist()} {out_d['dtype'].__name__} scale={out_scale:.6f} zp={out_zp}, "
        f"unsupported_ops={unsupported}",
        flush=True,
    )
    assert not unsupported, f"unsupported TFLM ops: {unsupported}"
    assert len(tflite_bytes) <= 61_440, f"model too large: {len(tflite_bytes)} > 61440 B"
    assert in_d["shape"].tolist() == [1, STRIDE, N_FEATURES] and in_d["dtype"] == np.int8
    assert abs(in_scale - FEATURE_SCALE_MAX / 255.0) < 1e-3 and in_zp == -128
    assert out_d["dtype"] == np.uint8 and abs(out_scale - 1.0 / 256.0) < 1e-4 and out_zp == 0

    # 4. Calibrate probability_cutoff on INT8 quantized streaming inference over validation set!
    va_x_u8 = data["va_x"]
    va_p = data["va_p"]
    val_win_max = np.zeros(len(va_x_u8), dtype=np.float32)
    for bi in range(len(va_x_u8)):
        interp.reset_all_variables()
        seq_i8 = (va_x_u8[bi].astype(np.int16) - 128).astype(np.int8)
        probs = []
        for step in range(seq_i8.shape[0] // STRIDE):
            interp.set_tensor(in_d["index"], seq_i8[step * STRIDE : (step + 1) * STRIDE, :][None, :, :])
            interp.invoke()
            probs.append(int(interp.get_tensor(out_d["index"])[0, 0]))
        # Exact ESPHome SlidingWindow sum comparison
        arr = np.asarray(probs, dtype=np.int32)
        win_sums = np.convolve(arr, np.ones(sliding_window_size, dtype=np.int32), mode="valid")
        val_win_max[bi] = float(win_sums.max()) / (sliding_window_size * 255.0)

    pos_scores = val_win_max[va_p == 1]
    neg_scores = val_win_max[va_p == 0]
    max_neg = float(neg_scores.max())
    p05_pos = float(np.percentile(pos_scores, 5.0))
    # Enforce strict floor (`min_cutoff`, e.g. 0.90 for hey_quack, 0.88 for snooze) AND >=0.12 margin over max_neg!
    if cutoff_override is not None:
        cutoff = round(float(cutoff_override), 2)
    else:
        cutoff = round(float(np.clip(max(max_neg + 0.14, min_cutoff), min_cutoff, 0.96)), 2)
    rec = float(np.mean(pos_scores > cutoff))
    fps = int(np.sum(neg_scores > cutoff))
    print(
        f"[export] INT8 val calibration (window={sliding_window_size}): "
        f"pos_p05={p05_pos:.3f}, max_neg={max_neg:.3f}, margin={cutoff - max_neg:+.3f} -> cutoff={cutoff:.2f} "
        f"(val_recall={rec*100:.1f}%, val_fps={fps}/{len(neg_scores)})",
        flush=True,
    )

    tflite_out.parent.mkdir(parents=True, exist_ok=True)
    tflite_out.write_bytes(tflite_bytes)
    manifest = {
        "type": "micro",
        "wake_word": wake_word_phrase,
        "author": "Project Quack",
        "website": "https://github.com/Guydada/quack",
        "model": tflite_out.name,
        "trained_languages": trained_languages,
        "version": 2,
        "micro": {
            "probability_cutoff": cutoff,
            "feature_step_size": 10,
            "sliding_window_size": sliding_window_size,
            "tensor_arena_size": 24576,
            "minimum_esphome_version": "2024.7.0",
        },
    }
    manifest_out.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"[export] Wrote {tflite_out} and {manifest_out}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="Project Quack microWakeWord v2 trainer & INT8 exporter")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_corp = sub.add_parser("corpus", help="Generate multi-accent TTS corpus & feature banks")
    p_corp.add_argument("--corpus-dir", type=Path, required=True)
    p_corp.add_argument("--target", choices=["hey_quack", "snooze", "all"], default="all")
    p_corp.add_argument("--kokoro-url", default="http://127.0.0.1:8880/v1/audio/speech")
    p_corp.add_argument("--train-pos", type=int, default=3600)
    p_corp.add_argument("--train-neg", type=int, default=7200)
    p_corp.add_argument("--val-pos", type=int, default=360)
    p_corp.add_argument("--val-neg", type=int, default=720)
    p_corp.add_argument("--seed", type=int, default=2026)

    p_ms = sub.add_parser("mine-streams", help="Pre-extract continuous TRAIN-only negative streams for Stage-B mining")
    p_ms.add_argument("--corpus-dir", type=Path, required=True)
    p_ms.add_argument("--target", choices=["hey_quack", "snooze"], required=True)
    p_ms.add_argument("--out", type=Path, required=True)
    p_ms.add_argument("--seed", type=int, default=2026)

    p_tr = sub.add_parser("train", help="Train causal MixedNet in PyTorch (CUDA/CPU)")
    p_tr.add_argument("--dataset", type=Path, required=True)
    p_tr.add_argument("--weights-out", type=Path, required=True)
    p_tr.add_argument("--epochs", type=int, default=90)
    p_tr.add_argument("--batch-size", type=int, default=128)
    p_tr.add_argument("--lr", type=float, default=2.5e-3)
    p_tr.add_argument("--seed", type=int, default=2026)
    p_tr.add_argument("--mine-streams", type=Path, default=None)
    p_tr.add_argument("--window", type=int, default=10)
    p_tr.add_argument("--pos-weight", type=float, default=5.4)

    p_ex = sub.add_parser("export", help="Export folded weights to streaming INT8 TFLite + v2 manifest")
    p_ex.add_argument("--weights", type=Path, required=True)
    p_ex.add_argument("--dataset", type=Path, required=True)
    p_ex.add_argument("--tflite-out", type=Path, required=True)
    p_ex.add_argument("--manifest-out", type=Path, required=True)
    p_ex.add_argument("--phrase", required=True)
    p_ex.add_argument("--languages", nargs="+", default=["en", "he", "ru"])
    p_ex.add_argument("--window", type=int, default=10)
    p_ex.add_argument("--min-cutoff", type=float, default=0.90)
    p_ex.add_argument("--cutoff", type=float, default=None)

    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parent.parent

    if args.cmd == "corpus":
        generate_raw_tts_corpus(args.corpus_dir, args.kokoro_url)
        targets = ["hey_quack", "snooze"] if args.target == "all" else [args.target]
        for idx, t in enumerate(targets):
            build_feature_dataset(
                args.corpus_dir, t, repo_root,
                args.train_pos, args.train_neg, args.val_pos, args.val_neg,
                seed=args.seed + idx * 1000,
            )
    elif args.cmd == "mine-streams":
        streams = build_training_only_continuous_negative_features(args.corpus_dir, args.target, args.seed)
        np.savez(args.out, **{f"s{i:02d}": s for i, s in enumerate(streams)})
        print(f"[mine-streams:{args.target}] Saved {len(streams)} continuous TRAIN-only streams ({sum(len(s) for s in streams)/100:.1f}s) to {args.out}", flush=True)
    elif args.cmd == "train":
        train_pytorch(
            args.dataset, args.weights_out, args.epochs, args.batch_size, args.lr, args.seed,
            mine_streams_npz=args.mine_streams,
            window_size=args.window,
            pos_weight=args.pos_weight,
        )
    elif args.cmd == "export":
        export_streaming_tflite(
            args.weights, args.dataset, args.tflite_out, args.manifest_out,
            args.phrase, args.languages, args.window, args.min_cutoff, args.cutoff,
        )


if __name__ == "__main__":
    main()
