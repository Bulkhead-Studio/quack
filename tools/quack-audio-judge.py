#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "audiobox_aesthetics>=0.0.4",
#   "numpy>=1.26",
#   "requests>=2.31",
#   "soundfile>=0.12",
#   "torch>=2.3",
#   "torchaudio>=2.3",
#   "transformers>=4.46",
# ]
# ///
"""Unattended, local, strictly 0 dB multi-layer audio judge for Project Quack.

Scores Sound Packs (`packs`) and real household / wake recordings (`classify`) with
zero speaker output and zero cloud egress by fusing four orthogonal acoustic layers:
1. Deterministic DSP + 2" speaker-band audibility (220-8000 Hz) + global PCM/URL dedup.
2. Reference-free perceptual quality via Meta Audiobox Aesthetics (PQ / PC / CE / CU).
3. Unprimed 527-class AudioSet tagging (`MIT/ast-finetuned-audioset-10-10-0.4593`).
4. Open-vocabulary contrastive retrieval margin + near-duplicate embeddings (`laion/larger_clap_general`).
"""

from __future__ import annotations

import argparse
import cmath
import collections
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
from typing import Any
import wave

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CATALOG_PATH = REPO_ROOT / "packs" / "packs-catalog.toml"
DEFAULT_PACKS_DIR = (
    Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local" / "share"))
    / "quack"
    / "sound-packs-v3.0"
)
DEFAULT_CACHE_DIR = Path.home() / ".cache" / "quack-audio-judge"
DEFAULT_DEV_WAKE_ARCHIVE_DIR = (
    Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local" / "share"))
    / "quack-dev"
    / "wake-samples"
)

AST_MODEL_ID = "MIT/ast-finetuned-audioset-10-10-0.4593"
CLAP_MODEL_ID = "laion/larger_clap_general"
AESTHETICS_MODEL_ID = "facebook/audiobox-aesthetics"
FEATURE_CACHE_VERSION = "v1"

# Unified Nest-grade Sound Pack duration bounds (2.0-5.2 s mastering target + Opus framing tolerance,
# safely under the 6.0 s runtime cap so natural phrases finish without mid-note chops).
PACK_MIN_DURATION_MS = 1950
PACK_MAX_DURATION_MS = 5500
# Clips whose final 180 ms still sit >= 0.50x body RMS were abruptly chopped mid-phrase/mid-note.
PACK_ABRUPT_END_MIN_MS = 1950
PACK_ABRUPT_END_MAX_RATIO = 0.50
# Pre-fade cutoff thresholds catching mid-phrase chops hidden behind a short 420 ms fade-out:
# - high pre-fade energy (-600..-200 ms >= 0.70x overall RMS) with short quiet tail (< 170 ms)
# - late transient burst (-600..-180 ms 100 ms peak >= 1.25x overall RMS) with short quiet tail (< 170 ms)
# - unfaded/barely-faded active end (-400..-200 ms >= 0.55x AND -200..0 ms >= 0.30x with quiet tail < 100 ms)
PACK_PREFADE_MAX_RATIO = 0.70
PACK_LATE_SPIKE_MAX_RATIO = 1.25
PACK_QUIET_TAIL_MIN_MS = 170
PACK_UNFADED_MID_RATIO = 0.55
PACK_UNFADED_END_RATIO = 0.30
PACK_UNFADED_QUIET_TAIL_MS = 100

# Packs whose authentic sound is legitimately broadband/steady noise or low drone.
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

# Packs where pure broadband noise / rain / wind naturally scores ~4.2-4.5 PQ in Audiobox Aesthetics.
SLEEP_NOISE_AESTHETICS_EXEMPT_IDS = frozenset(
    {
        "white_noise",
        "pink_noise",
        "brown_noise",
        "baby_shusher",
        "rain",
        "heavy_rain",
        "waterfall",
        "ocean",
        "river",
        "babbling_brook",
        "wind",
        "blizzard",
        "volcano",
        "oscillating_fan",
    }
)

# Authentic acoustic neighbors for ambient/nature scenes where CLAP matches a dominant sound inside the scene.
AMBIENT_CLAP_NEIGHBORS: dict[str, frozenset[str]] = {
    "forest": frozenset({"robin", "sparrow", "nightingale", "cardinal", "blue_jay", "woodpecker", "owl", "crow", "cuckoo", "rain", "wind"}),
    "country_night": frozenset({"frog", "toad", "bullfrog", "cricket", "cicada", "owl", "wolf", "coyote"}),
    "wind": frozenset({"blizzard", "yeti", "storm", "thunder", "ocean", "white_noise", "pink_noise"}),
    "white_noise": frozenset({"pink_noise", "brown_noise", "blizzard", "waterfall", "rain", "heavy_rain", "ocean", "wind"}),
    "pink_noise": frozenset({"white_noise", "brown_noise", "blizzard", "waterfall", "rain", "heavy_rain", "ocean", "wind"}),
    "brown_noise": frozenset({"white_noise", "pink_noise", "waterfall", "ocean", "thunder", "wind"}),
    "baby_shusher": frozenset({"snake", "white_noise", "pink_noise", "wind", "steam_train"}),
}

# Packs where low-frequency bass energy (<220 Hz) is acoustically authentic.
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

# Packs where human vocalizations / speech-like sounds are expected.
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

# Packs where musical tones / melodies / bells are expected outside `category == "instruments"`.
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
        "unicorn",
        "fairy",
        "magic",
        "wizard",
    }
)

# Cross-domain AudioSet AST contradiction allowlists (catch semantic mismatches like
# `robot` -> Chainsaw/Blender, `beluga_whale` -> Moo, `orca` -> Wolf Howl, `sailboat` -> Tick-tock).
POWER_TOOL_AST_LABELS = frozenset({"Chainsaw", "Power tool", "Sawing", "Drill", "Lawn mower", "Blender"})
POWER_TOOL_EXEMPT_IDS = frozenset(
    {
        "chainsaw", "drill", "saw", "lawnmower", "blender", "wood_chipper",
        "vacuum_cleaner", "hair_dryer", "dishwasher", "washing_machine",
        "oscillating_fan", "coffee_maker", "bulldozer", "tractor",
    }
)
EXPLOSION_AST_LABELS = frozenset({"Explosion", "Gunshot, gunfire", "Machine gun", "Artillery fire", "Eruption"})
EXPLOSION_EXEMPT_IDS = frozenset(
    {
        "fireworks", "thunder", "volcano", "rocket", "dragon", "cannon",
        "drums", "timpani", "gong", "cymbal", "t_rex", "dinosaur", "monster",
        "spaceship", "alien", "door_slam", "snare_drum",
    }
)
BOVINE_AST_LABELS = frozenset({"Moo", "Cattle, bovinae"})
BOVINE_EXEMPT_IDS = frozenset(
    {
        "cow", "bull", "calf", "ox", "buffalo", "water_buffalo", "yak", "bison",
        "moose", "elk", "deer", "reindeer", "camel", "hippopotamus", "rhinoceros",
        "dinosaur", "t_rex", "triceratops", "stegosaurus", "mammoth", "monster",
        "bullfrog", "polar_bear", "bear", "alligator", "crocodile", "lion", "tiger",
    }
)
CANID_AST_LABELS = frozenset({"Dog", "Bark", "Bow-wow", "Canidae, dogs, wolves", "Howl"})
CANID_EXEMPT_IDS = frozenset(
    {
        "dog", "puppy", "wolf", "coyote", "fox", "jackal", "hyena", "dingo",
        "seal", "sea_lion", "walrus", "prairie_dog", "baboon", "monkey",
        "bear", "polar_bear", "wind", "blizzard", "ghost", "haunted_house",
        "yeti", "country_night", "humpback_whale", "whale",
    }
)
EQUID_AST_LABELS = frozenset({"Neigh, whinny", "Horse"})
EQUID_EXEMPT_IDS = frozenset({"horse", "pony", "donkey", "mule", "zebra", "unicorn"})
HAIR_DRYER_VACUUM_AST_LABELS = frozenset({"Hair dryer", "Vacuum cleaner"})
HAIR_DRYER_VACUUM_EXEMPT_IDS = frozenset(
    {
        "hair_dryer", "vacuum_cleaner", "blender", "oscillating_fan",
        "white_noise", "pink_noise", "brown_noise", "wind", "blizzard",
        "waterfall", "jet", "airplane", "rocket", "dishwasher", "washing_machine",
        "rain", "heavy_rain", "ocean_waves", "river", "steam_train", "kettle",
    }
)
CLOCK_AST_LABELS = frozenset({"Tick-tock", "Alarm clock"})
CLOCK_EXEMPT_IDS = frozenset(
    {"ticking_clock", "alarm_clock", "cuckoo_clock", "clock", "grandfather_clock", "metronome"}
)
ROAD_VEHICLE_AST_LABELS = frozenset(
    {"Car", "Car passing by", "Truck", "Motorcycle", "Traffic noise, roadway noise"}
)
SONGBIRD_PACK_IDS = frozenset(
    {"robin", "sparrow", "blue_jay", "cardinal", "nightingale", "canary", "budgie", "cockatiel", "bird"}
)

# AudioSet 527-class groupings shared across Sound Pack QA and Household/Wake triage.
AUDIOSET_GROUPS: dict[str, frozenset[str]] = {
    "adult_speech": frozenset(
        {
            "Speech",
            "Male speech, man speaking",
            "Female speech, woman speaking",
            "Conversation",
            "Narration, monologue",
            "Whispering",
            "Speech synthesizer",
            "Shout",
            "Yell",
            "Screaming",
            "Bellow",
        }
    ),
    "baby_vocal": frozenset(
        {
            "Baby cry, infant cry",
            "Babbling",
            "Baby laughter",
            "Crying, sobbing",
            "Whimper",
            "Wail, moan",
        }
    ),
    "child_speech": frozenset(
        {
            "Child speech, kid speaking",
            "Children shouting",
            "Children playing",
            "Giggle",
            "Chuckle, chortle",
            "Snicker",
        }
    ),
    "kitchen_appliance": frozenset(
        {
            "Mechanical fan",
            "Blender",
            "Microwave oven",
            "Vacuum cleaner",
            "Hair dryer",
            "Boiling",
            "Frying (food)",
            "Air conditioning",
            "Sizzle",
            "Steam",
            "Hiss",
            "Electric shaver, electric razor",
            "Power tool",
            "Motor",
            "Hum",
        }
    ),
    "kitchen_water_dishes": frozenset(
        {
            "Dishes, pots, and pans",
            "Cutlery, silverware",
            "Water tap, faucet",
            "Sink (filling or washing)",
            "Liquid",
            "Pour",
            "Splash, splatter",
            "Chink, clink",
            "Trickle, dribble",
            "Bathtub (filling or washing)",
            "Water",
            "Drip",
            "Gurgling",
        }
    ),
    "media_tv_music": frozenset(
        {
            "Music",
            "Television",
            "Radio",
            "Singing",
            "Musical instrument",
            "Pop music",
            "Rock music",
            "Classical music",
            "Electronic music",
            "Hip hop music",
            "Jazz",
            "Drum",
            "Drum kit",
            "Drum machine",
            "Synthesizer",
            "Organ",
            "Piano",
            "Guitar",
            "Lullaby",
            "Choir",
        }
    ),
    "bird_vocal": frozenset(
        {
            "Bird",
            "Bird vocalization, bird call, bird song",
            "Chirp, tweet",
            "Squawk",
            "Pigeon, dove",
            "Coo",
            "Crow",
            "Caw",
            "Owl",
            "Hoot",
            "Duck",
            "Quack",
            "Goose",
            "Honk",
            "Chicken, rooster",
            "Cluck",
            "Crowing, cock-a-doodle-doo",
            "Turkey",
            "Gobble",
            "Fowl",
        }
    ),
    "animal_pet": frozenset(
        {
            "Dog",
            "Bark",
            "Yip",
            "Howl",
            "Bow-wow",
            "Growling",
            "Cat",
            "Purr",
            "Meow",
            "Domestic animals, pets",
            "Animal",
        }
    ),
    "impact_household": frozenset(
        {
            "Door",
            "Knock",
            "Slam",
            "Doorbell",
            "Walk, footsteps",
            "Applause",
            "Clapping",
            "Cough",
            "Sneeze",
            "Throat clearing",
            "Laughter",
            "Snoring",
            "Yawn",
            "Alarm clock",
            "Telephone",
            "Bell",
            "Chime",
            "Wind chime",
        }
    ),
    "noise_static": frozenset(
        {
            "White noise",
            "Pink noise",
            "Static",
            "Noise",
            "Environmental noise",
            "Mains hum",
            "Buzz",
            "Cacophony",
        }
    ),
    "silence_ambient": frozenset(
        {
            "Silence",
            "Inside, small room",
            "Inside, large room or hall",
            "Inside, public space",
        }
    ),
}

# Explicit negative defect foils competing against every pack in unprimed CLAP retrieval.
CLAP_DEFECT_FOILS: dict[str, str] = {
    "foil_white_noise": "static white noise hiss and harsh broadband static",
    "foil_speech": "a human person talking speaking voice narration",
    "foil_human_imitation": "a human person vocally imitating or mimicking an animal sound with their mouth or voice",
    "foil_music": "background music song melody with drums and beat",
    "foil_horror_synth": "eerie dissonant sci-fi horror synthesizer organ drone",
    "foil_cartoon_blip": "silly cartoon retro video game synth boing blip",
    "foil_muffled_hum": "faint low muffled room ventilation hum drone",
    "foil_bird": "a bird squawking chirping cawing or honking",
    "foil_explosion_clip": "harsh blown-out distorted explosion static burst",
}

# Household & wake acoustic scene zero-shot prompts (for `classify`).
HOUSEHOLD_CLAP_PROMPTS: dict[str, list[str]] = {
    "adult_speech": [
        "an adult human speaking a voice command clearly",
        "adult conversation human talking speech",
    ],
    "baby_vocal": [
        "a baby crying wailing or infant cry",
        "a baby babbling cooing or infant giggling",
    ],
    "child_speech": [
        "a young child speaking or kid talking excitedly",
        "children laughing giggling and talking",
    ],
    "kitchen_appliance": [
        "kitchen range hood exhaust fan or blender appliance motor humming",
        "microwave oven vacuum cleaner or frying sizzling in a kitchen",
    ],
    "kitchen_water_dishes": [
        "running kitchen faucet water and dishes pots pans clattering",
        "washing dishes silverware clinking in a kitchen sink",
    ],
    "media_tv_music": [
        "television broadcast or radio talking with background music",
        "music song singing playing on speakers",
    ],
    "animal_pet": [
        "a pet dog barking or cat meowing inside a home",
    ],
    "impact_household": [
        "door knocking slamming footsteps coughing or clapping",
    ],
    "silence_ambient": [
        "quiet empty room ambient silence with no sound",
    ],
}

AUDIO_EXTENSIONS = frozenset({".wav", ".ogg", ".oga", ".opus", ".flac", ".mp3", ".m4a"})


# ---------------------------------------------------------------------------
# Layer 1: Deterministic DSP, 2" Speaker-Band Physics & Pure-Python FFT
# ---------------------------------------------------------------------------


def decode_audio_pcm16(path: Path, sample_rate: int = 16000) -> bytes:
    """Decode any audio container to mono PCM16 via ffmpeg (strictly 0 dB)."""
    res = subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(path),
            "-ac",
            "1",
            "-ar",
            str(sample_rate),
            "-f",
            "s16le",
            "-",
        ],
        capture_output=True,
        check=True,
    )
    return res.stdout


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


def compute_spectral_features(
    samples: tuple[int, ...] | list[int], sample_rate: int = 16000
) -> dict[str, float]:
    """Compute spectral flatness (SFM), centroid, and 220-8000 Hz speaker-band ratio."""
    n = len(samples)
    win = 512
    if n < win:
        return {
            "spectral_flatness_med": 0.0,
            "spectral_flatness_p90": 0.0,
            "spectral_centroid_hz": 0.0,
            "speaker_band_ratio": 0.0,
        }

    # Use numpy FFT when installed (100x faster on 1,000+ takes), fall back to stdlib FFT.
    try:
        import numpy as np  # type: ignore[import-not-found]

        arr = np.asarray(samples, dtype=np.float64) / 32768.0
        hann = np.hanning(win)
        step = max(win // 2, (n - win) // 24)
        starts = range(0, max(1, n - win + 1), step)
        freqs = np.fft.rfftfreq(win, 1.0 / sample_rate)
        valid_mask = freqs >= 20.0
        spk_mask = (freqs >= 220.0) & (freqs <= 16000.0)

        sfms: list[float] = []
        cents: list[float] = []
        spk_e = 0.0
        tot_e = 0.0
        for s in starts:
            frame = arr[s : s + win] * hann
            rms = float(np.sqrt(np.mean(frame * frame)))
            if rms < 0.008:
                continue
            p = np.abs(np.fft.rfft(frame)) ** 2
            pv = p[valid_mask] + 1e-18
            gm = float(np.exp(np.mean(np.log(pv))))
            am = float(np.mean(pv))
            sfms.append(gm / am)
            cents.append(float(np.sum(freqs[valid_mask] * pv) / np.sum(pv)))
            spk_e += float(np.sum(p[spk_mask]))
            tot_e += float(np.sum(p[valid_mask]))
    except ImportError:
        hann_py = [0.5 * (1.0 - math.cos(2.0 * math.pi * i / (win - 1))) for i in range(win)]
        step = max(win // 2, (n - win) // 20)
        sfms = []
        cents = []
        spk_e = 0.0
        tot_e = 0.0
        bin_hz = sample_rate / float(win)
        for s in range(0, max(1, n - win + 1), step):
            frame_f = [(samples[s + i] / 32768.0) * hann_py[i] for i in range(win)]
            rms = math.sqrt(sum(v * v for v in frame_f) / win)
            if rms < 0.008:
                continue
            spec = _radix2_fft([complex(v, 0.0) for v in frame_f])[: (win // 2) + 1]
            mags2 = [abs(z) ** 2 for z in spec]
            pv = [mags2[k] + 1e-18 for k in range(1, len(mags2)) if k * bin_hz >= 20.0]
            f_v = [k * bin_hz for k in range(1, len(mags2)) if k * bin_hz >= 20.0]
            if not pv:
                continue
            gm = math.exp(sum(math.log(x) for x in pv) / len(pv))
            am = sum(pv) / len(pv)
            sfms.append(gm / am)
            cents.append(sum(f * x for f, x in zip(f_v, pv)) / sum(pv))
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


def analyze_pcm16_dsp(
    pcm16: bytes,
    sample_rate: int = 16000,
    *,
    enforce_pack_bounds: bool = True,
    pack_id: str = "",
) -> dict[str, Any]:
    """Deterministic DSP analysis on mono PCM16 bytes (zero external deps required)."""
    n = len(pcm16) // 2
    pcm_sha = hashlib.sha256(pcm16).hexdigest()
    if n == 0:
        return {
            "pcm_sha256": pcm_sha,
            "duration_ms": 0,
            "first_2ms_peak": 0,
            "peak": 0,
            "clipped_samples": 0,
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

    samples = struct.unpack(f"<{n}h", pcm16[: n * 2])
    first_2ms_n = max(1, min(n, int(sample_rate * 0.002)))
    first_2ms_peak = max(abs(s) for s in samples[:first_2ms_n])
    peak = max(abs(s) for s in samples)
    clipped_samples = sum(1 for s in samples if abs(s) >= 32700)
    rms = math.sqrt(sum(s * s for s in samples) / n)
    rms_dbfs = round(20.0 * math.log10(rms / 32768.0), 2) if rms > 0 else -120.0
    duration_ms = int(round(n * 1000.0 / sample_rate))

    hop = max(1, sample_rate // 20)  # 50 ms
    frame_rms: list[float] = []
    active_frames = 0
    for i in range(0, n, hop):
        chunk = samples[i : i + hop]
        if len(chunk) < hop // 2:
            continue
        fr = math.sqrt(sum(s * s for s in chunk) / len(chunk))
        frame_rms.append(fr)
        if fr >= 412.0:
            active_frames += 1
    active_ratio = round(active_frames / len(frame_rms), 3) if frame_rms else 0.0
    if frame_rms:
        mr = sum(frame_rms) / len(frame_rms)
        env_cv = round(
            math.sqrt(sum((x - mr) ** 2 for x in frame_rms) / len(frame_rms)) / max(mr, 1e-9),
            3,
        )
    else:
        env_cv = 0.0

    spec = compute_spectral_features(samples, sample_rate=sample_rate)

    # Measure ending smoothness: final 180 ms RMS relative to body RMS (20%-80% span),
    # plus pre-fade cutoff metrics (-600..-200 ms, late 100 ms spike in -600..-180 ms,
    # -400..-200 ms / -200..0 ms active tail, and 10 ms quiet-tail duration < 0.15x overall RMS).
    body_start = int(n * 0.20)
    body_end = max(body_start + 1, int(n * 0.80))
    body_slice = samples[body_start:body_end]
    body_rms = math.sqrt(sum(s * s for s in body_slice) / max(len(body_slice), 1))
    end_180_n = max(1, min(n, int(sample_rate * 0.18)))
    end_slice = samples[n - end_180_n :]
    end_180_rms = math.sqrt(sum(s * s for s in end_slice) / max(len(end_slice), 1))
    end_180ms_ratio = round(end_180_rms / max(body_rms, 1.0), 3) if body_rms > 0 else 0.0

    def _tail_window_ratio(start_before_end_s: float, end_before_end_s: float) -> float:
        if rms <= 1.0:
            return 0.0
        lo = max(0, n - int(round(sample_rate * start_before_end_s)))
        hi = max(lo + 1, n - int(round(sample_rate * end_before_end_s)))
        seg = samples[lo:hi]
        seg_rms = math.sqrt(sum(s * s for s in seg) / max(len(seg), 1))
        return round(seg_rms / rms, 3)

    prefade_ratio = _tail_window_ratio(0.60, 0.20)
    end_400_200_ratio = _tail_window_ratio(0.40, 0.20)
    end_200_ratio = _tail_window_ratio(0.20, 0.00)

    late_spike_ratio = 0.0
    if rms > 1.0:
        win_100 = max(1, int(round(sample_rate * 0.10)))
        for off_ms in range(600, 80, -20):
            lo = max(0, n - int(round(sample_rate * off_ms / 1000.0)))
            hi = min(n, lo + win_100)
            if hi > lo:
                seg = samples[lo:hi]
                r = math.sqrt(sum(s * s for s in seg) / len(seg)) / rms
                if r > late_spike_ratio:
                    late_spike_ratio = r
    late_spike_ratio = round(late_spike_ratio, 3)

    step_10ms = max(1, int(round(sample_rate * 0.01)))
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
        win_20 = max(1, int(round(sample_rate * 0.02)))
        tail_lo = max(0, n - int(round(sample_rate * 0.20)))
        for lo in range(tail_lo, max(tail_lo + 1, n - win_20 + 1), max(1, win_20 // 2)):
            hi = min(n, lo + win_20)
            seg = samples[lo:hi]
            r = math.sqrt(sum(s * s for s in seg) / len(seg)) / rms
            if r > tail_200_max_20ms_ratio:
                tail_200_max_20ms_ratio = r
    tail_200_max_20ms_ratio = round(tail_200_max_20ms_ratio, 3)

    issues: list[str] = []
    if enforce_pack_bounds:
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
            issues.append(f"start_click (first_2ms_peak={first_2ms_peak} >= 300)")
        if duration_ms < PACK_MIN_DURATION_MS or duration_ms > PACK_MAX_DURATION_MS:
            issues.append(
                f"duration_out_of_bounds ({duration_ms} ms not in {PACK_MIN_DURATION_MS}..{PACK_MAX_DURATION_MS})"
            )
        if duration_ms >= PACK_ABRUPT_END_MIN_MS and end_180ms_ratio >= PACK_ABRUPT_END_MAX_RATIO:
            issues.append(
                f"abrupt_ending_cut (end_180ms_ratio={end_180ms_ratio:.2f} >= {PACK_ABRUPT_END_MAX_RATIO:.2f} at {duration_ms} ms)"
            )
        if duration_ms >= PACK_MIN_DURATION_MS and rms > 1.0 and not smooth_ambient_fade:
            if quiet_tail_ms < PACK_QUIET_TAIL_MIN_MS and prefade_ratio >= PACK_PREFADE_MAX_RATIO:
                issues.append(
                    f"abrupt_prefade_cut (prefade_ratio={prefade_ratio:.2f} >= {PACK_PREFADE_MAX_RATIO:.2f}, "
                    f"quiet_tail={quiet_tail_ms} ms < {PACK_QUIET_TAIL_MIN_MS} ms)"
                )
            elif quiet_tail_ms < PACK_QUIET_TAIL_MIN_MS and late_spike_ratio >= PACK_LATE_SPIKE_MAX_RATIO:
                issues.append(
                    f"abrupt_prefade_cut (late_spike_ratio={late_spike_ratio:.2f} >= {PACK_LATE_SPIKE_MAX_RATIO:.2f}, "
                    f"quiet_tail={quiet_tail_ms} ms < {PACK_QUIET_TAIL_MIN_MS} ms)"
                )
            elif (
                quiet_tail_ms < PACK_UNFADED_QUIET_TAIL_MS
                and end_400_200_ratio >= PACK_UNFADED_MID_RATIO
                and end_200_ratio >= PACK_UNFADED_END_RATIO
            ):
                issues.append(
                    f"abrupt_prefade_cut (end_400_200={end_400_200_ratio:.2f}, "
                    f"end_200={end_200_ratio:.2f}, quiet_tail={quiet_tail_ms} ms < {PACK_UNFADED_QUIET_TAIL_MS} ms)"
                )
        if active_ratio < 0.35:
            issues.append(f"mostly_silent (active_ratio={active_ratio:.2f} < 0.35)")
        if peak < 1800 or rms_dbfs < -42.0:
            issues.append(f"too_quiet (peak={peak}, rms={rms_dbfs} dBFS)")
        if peak > 31800:
            issues.append(f"hard_clipping (peak={peak} > 31800)")
        if cid and cid not in SUB_BASS_EXEMPT_IDS and spec["speaker_band_ratio"] < 0.20:
            issues.append(
                f"sub_bass_inaudible_on_small_speaker "
                f"(220Hz+ ratio={spec['speaker_band_ratio']:.2f}, centroid={spec['spectral_centroid_hz']:.0f}Hz)"
            )
        if cid and cid not in AMBIENT_NOISE_EXEMPT_IDS:
            sfm_med = spec["spectral_flatness_med"]
            sfm_p90 = spec["spectral_flatness_p90"]
            if sfm_med >= 0.14 or (sfm_med >= 0.08 and env_cv < 0.25) or (sfm_p90 >= 0.28 and sfm_med >= 0.06):
                issues.append(
                    f"broadband_noise_hiss (sfm_med={sfm_med:.3f}, sfm_p90={sfm_p90:.3f}, env_cv={env_cv:.3f})"
                )

    return {
        "pcm_sha256": pcm_sha,
        "duration_ms": duration_ms,
        "first_2ms_peak": first_2ms_peak,
        "peak": peak,
        "clipped_samples": clipped_samples,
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


def analyze_file_dsp(path: Path, *, enforce_pack_bounds: bool = True, pack_id: str = "") -> dict[str, Any]:
    """Decode audio file at 48 kHz for click/clip parity and 16 kHz for canonical PCM hash."""
    pcm48 = decode_audio_pcm16(path, sample_rate=48000)
    pcm16 = decode_audio_pcm16(path, sample_rate=16000)
    stats = analyze_pcm16_dsp(pcm48, sample_rate=48000, enforce_pack_bounds=enforce_pack_bounds, pack_id=pack_id)
    stats["pcm16_sha256"] = hashlib.sha256(pcm16).hexdigest()
    return stats


# ---------------------------------------------------------------------------
# Calibration Math (Cohen's Kappa)
# ---------------------------------------------------------------------------


def _parse_binary_verdict(raw: Any, label: str) -> bool:
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, (int, float)) and raw in (0, 1):
        return bool(raw)
    if isinstance(raw, str):
        s = raw.strip().lower()
        if s in ("pass", "true", "yes", "1", "good", "ok"):
            return True
        if s in ("fail", "reject", "false", "no", "0", "bad"):
            return False
    raise ValueError(f"invalid binary verdict for {label}: {raw!r}")


def compute_cohen_kappa(
    records: list[dict[str, Any]], *, min_kappa: float = 0.80
) -> dict[str, Any]:
    """Compute binary pass/fail calibration confusion matrix and Cohen's kappa."""
    if not records:
        raise ValueError("gold calibration set is empty")
    tp = tn = fp = fn = 0
    for idx, rec in enumerate(records):
        human = _parse_binary_verdict(rec.get("human_pass"), f"records[{idx}].human_pass")
        pred = _parse_binary_verdict(rec.get("judge_pass"), f"records[{idx}].judge_pass")
        if human and pred:
            tp += 1
        elif (not human) and (not pred):
            tn += 1
        elif (not human) and pred:
            fp += 1
        else:
            fn += 1
    n = tp + tn + fp + fn
    p_o = (tp + tn) / n
    p_yes = ((tp + fn) / n) * ((tp + fp) / n)
    p_no = ((tn + fp) / n) * ((tn + fn) / n)
    p_e = p_yes + p_no
    degenerate = (tp + fn == 0) or (tn + fp == 0) or (1.0 - p_e <= 1e-12)
    kappa = 0.0 if degenerate else (p_o - p_e) / (1.0 - p_e)
    precision = tp / max(1, tp + fp)
    recall = tp / max(1, tp + fn)
    false_pass_rate = fp / max(1, tn + fp)
    return {
        "n": n,
        "tp": tp,
        "tn": tn,
        "fp": fp,
        "fn": fn,
        "accuracy": round(p_o, 4),
        "precision": round(precision, 4),
        "recall": round(recall, 4),
        "false_pass_rate": round(false_pass_rate, 4),
        "cohen_kappa": round(kappa, 4),
        "min_kappa": min_kappa,
        "degenerate_single_class": degenerate,
        "passed": (not degenerate) and (kappa >= min_kappa),
    }


# ---------------------------------------------------------------------------
# Household Acoustic Group Aggregation (Pure Python, Testable Offline)
# ---------------------------------------------------------------------------


def aggregate_audioset_groups(label_probs: dict[str, float]) -> dict[str, float]:
    """Collapse 527 AudioSet sigmoid probabilities into canonical household & QA groups."""
    out: dict[str, float] = {}
    for grp, labels in AUDIOSET_GROUPS.items():
        # Probabilistic noisy-OR capped by top-2 contributors avoids inflating broad groups.
        vals = sorted((float(label_probs.get(lbl, 0.0)) for lbl in labels), reverse=True)
        top = vals[:2]
        if not top:
            out[grp] = 0.0
        elif len(top) == 1:
            out[grp] = round(top[0], 4)
        else:
            out[grp] = round(1.0 - (1.0 - top[0]) * (1.0 - 0.5 * top[1]), 4)
    return out


def classify_household_scores(
    ast_groups: dict[str, float],
    clap_group_sims: dict[str, float],
    rms_dbfs: float,
) -> dict[str, Any]:
    """Fuse AudioSet group probabilities + CLAP household similarities + RMS into triage verdict."""
    if rms_dbfs < -45.0:
        return {
            "primary_class": "silence_ambient",
            "active_classes": ["silence_ambient"],
            "fused_scores": {"silence_ambient": 1.0},
            "likely_directed_speech": False,
            "false_wake_suspect": True,
            "noise_overlap": False,
            "triage_reason": f"near-silent audio (rms={rms_dbfs:.1f} dBFS)",
        }

    classes = (
        "adult_speech",
        "baby_vocal",
        "child_speech",
        "kitchen_appliance",
        "kitchen_water_dishes",
        "media_tv_music",
        "animal_pet",
        "impact_household",
        "silence_ambient",
    )
    # AST carries strong calibrated speech/baby/kitchen discrimination; CLAP complements open-set scenes.
    fused: dict[str, float] = {}
    for cls in classes:
        a = float(ast_groups.get(cls, 0.0))
        c = max(0.0, float(clap_group_sims.get(cls, 0.0)))
        if cls == "adult_speech":
            # Guard against CLAP speech confusion (spoken animal words can lower CLAP speech prompt sim).
            score = 0.80 * a + 0.20 * min(1.0, c * 2.2)
        elif cls == "baby_vocal":
            score = 0.65 * a + 0.35 * min(1.0, c * 2.5)
        elif cls == "silence_ambient":
            score = 0.60 * a + (0.35 if rms_dbfs < -38.0 else 0.0)
        else:
            score = 0.65 * a + 0.35 * min(1.0, c * 2.4)
        fused[cls] = round(min(1.0, score), 4)

    ranked = sorted(fused.items(), key=lambda kv: kv[1], reverse=True)
    primary_class, primary_score = ranked[0]
    active_classes = [cls for cls, sc in ranked if sc >= 0.22]
    if not active_classes:
        active_classes = [primary_class]

    speech_score = max(fused["adult_speech"], fused["child_speech"])
    baby_score = fused["baby_vocal"]
    kitchen_score = max(fused["kitchen_appliance"], fused["kitchen_water_dishes"])
    media_score = fused["media_tv_music"]

    likely_directed_speech = (
        speech_score >= 0.28
        and primary_class in ("adult_speech", "child_speech")
        and baby_score < speech_score * 0.90
    ) or (fused["adult_speech"] >= 0.45 and baby_score < 0.35)

    non_speech_dominant = primary_class in (
        "baby_vocal",
        "kitchen_appliance",
        "kitchen_water_dishes",
        "media_tv_music",
        "animal_pet",
        "impact_household",
        "silence_ambient",
    )
    false_wake_suspect = (not likely_directed_speech) and (
        non_speech_dominant or baby_score >= 0.25 or kitchen_score >= 0.25 or media_score >= 0.28
    )
    noise_overlap = likely_directed_speech and (
        kitchen_score >= 0.22 or baby_score >= 0.22 or media_score >= 0.25
    )

    if likely_directed_speech and noise_overlap:
        reason = f"speech present alongside background ({', '.join(c for c in active_classes if c != primary_class)})"
    elif likely_directed_speech:
        reason = f"clear {primary_class} detected (score={primary_score:.2f})"
    elif baby_score >= 0.25 and baby_score >= speech_score:
        reason = f"baby vocalization detected (baby={baby_score:.2f} vs speech={speech_score:.2f})"
    elif kitchen_score >= 0.22:
        reason = f"kitchen noise detected (kitchen={kitchen_score:.2f} vs speech={speech_score:.2f})"
    else:
        reason = f"non-speech primary={primary_class} (score={primary_score:.2f})"

    return {
        "primary_class": primary_class,
        "active_classes": active_classes,
        "fused_scores": fused,
        "likely_directed_speech": likely_directed_speech,
        "false_wake_suspect": false_wake_suspect,
        "noise_overlap": noise_overlap,
        "triage_reason": reason,
    }


# ---------------------------------------------------------------------------
# Neural Acoustic Engine (AST + CLAP + Meta Audiobox Aesthetics on MPS/CUDA/CPU)
# ---------------------------------------------------------------------------


def _select_torch_device():
    import torch

    if torch.cuda.is_available():
        return torch.device("cuda")
    if torch.backends.mps.is_available():
        return torch.device("mps")
    return torch.device("cpu")


class LocalAcousticEngine:
    """Lazy-loading, MPS-accelerated AST + CLAP + Audiobox Aesthetics engine with disk cache."""

    def __init__(
        self,
        cache_dir: Path = DEFAULT_CACHE_DIR,
        *,
        use_aesthetics: bool = True,
        batch_size: int = 16,
    ) -> None:
        self.cache_dir = cache_dir / f"features-{FEATURE_CACHE_VERSION}"
        self.cache_dir.mkdir(parents=True, exist_ok=True)
        self.use_aesthetics = use_aesthetics
        self.batch_size = max(1, batch_size)
        self.device = _select_torch_device()
        self._ast_fe = None
        self._ast_model = None
        self._clap_proc = None
        self._clap_model = None
        self._abx = None

    def _ensure_ast(self) -> None:
        if self._ast_model is not None:
            return
        from transformers import ASTForAudioClassification, AutoFeatureExtractor

        self._ast_fe = AutoFeatureExtractor.from_pretrained(AST_MODEL_ID)
        self._ast_model = ASTForAudioClassification.from_pretrained(AST_MODEL_ID).to(self.device).eval()

    def _ensure_clap(self) -> None:
        if self._clap_model is not None:
            return
        from transformers import AutoProcessor, ClapModel

        self._clap_proc = AutoProcessor.from_pretrained(CLAP_MODEL_ID)
        self._clap_model = ClapModel.from_pretrained(CLAP_MODEL_ID).to(self.device).eval()

    def _ensure_aesthetics(self) -> None:
        if not self.use_aesthetics or self._abx is not None:
            return
        from audiobox_aesthetics.infer import initialize_predictor

        self._abx = initialize_predictor()

    def _release_device_cache(self) -> None:
        import gc
        import torch

        gc.collect()
        if self.device.type == "mps" and hasattr(torch, "mps"):
            torch.mps.empty_cache()
        elif self.device.type == "cuda" and torch.cuda.is_available():
            torch.cuda.empty_cache()

    def _unload_ast(self) -> None:
        self._ast_model = None
        self._ast_fe = None
        self._release_device_cache()

    def _unload_clap(self) -> None:
        self._clap_model = None
        self._clap_proc = None
        self._release_device_cache()

    def _unload_aesthetics(self) -> None:
        self._abx = None
        self._release_device_cache()

    def _cache_path(self, key_sha: str) -> Path:
        return self.cache_dir / key_sha[:2] / f"{key_sha}.json"

    def _write_cache_entry(self, sha: str, entry: dict[str, Any]) -> None:
        cp = self._cache_path(sha)
        cp.parent.mkdir(parents=True, exist_ok=True)
        tmp = cp.with_suffix(".tmp")
        tmp.write_text(json.dumps(entry, separators=(",", ":")), encoding="utf-8")
        tmp.replace(cp)

    def encode_texts_clap(self, texts: list[str]) -> Any:
        import numpy as np
        import torch

        tkey = hashlib.sha256(
            (CLAP_MODEL_ID + "\n" + "\n".join(texts)).encode("utf-8")
        ).hexdigest()
        tcache = self.cache_dir / "clap-text" / f"{tkey}.npy"
        if tcache.is_file():
            try:
                arr = np.load(tcache)
                if arr.shape[0] == len(texts):
                    return arr.astype(np.float32)
            except Exception:
                pass

        self._ensure_clap()
        embs = []
        with torch.no_grad():
            for i in range(0, len(texts), 64):
                chunk = texts[i : i + 64]
                inp = self._clap_proc(text=chunk, return_tensors="pt", padding=True)
                inp = {k: v.to(self.device) for k, v in inp.items()}
                feats = self._clap_model.get_text_features(**inp)
                if not isinstance(feats, torch.Tensor):
                    feats = feats.pooler_output
                feats = torch.nn.functional.normalize(feats, dim=-1)
                embs.append(feats.cpu().numpy().astype(np.float32))
        mat = np.vstack(embs)
        tcache.parent.mkdir(parents=True, exist_ok=True)
        tmp = tcache.with_suffix(".tmp.npy")
        np.save(tmp, mat)
        tmp.replace(tcache)
        self._unload_clap()
        return mat

    def extract_waveform_features(
        self,
        items: list[tuple[str, bytes, bytes]],
    ) -> dict[str, dict[str, Any]]:
        """Extract/cache AST top-10 + group probs, CLAP 512d embedding, and Audiobox Aesthetics.

        Runs one model at a time and unloads between stages so 16 GB Apple Silicon unified RAM
        never swaps, checkpointing every completed clip incrementally to disk.
        """
        import numpy as np
        import torch

        results: dict[str, dict[str, Any]] = {}
        need_ast: dict[str, bytes] = {}
        need_clap: dict[str, bytes] = {}
        need_abx: dict[str, bytes] = {}

        for sha, p16, p48 in items:
            if sha in results:
                continue
            cached: dict[str, Any] = {}
            cp = self._cache_path(sha)
            if cp.is_file():
                try:
                    cached = json.loads(cp.read_text(encoding="utf-8"))
                except Exception:
                    cached = {}
            results[sha] = cached
            if "ast" not in cached or cached["ast"] is None:
                need_ast[sha] = p16
            if "clap_embed" not in cached or cached["clap_embed"] is None:
                need_clap[sha] = p48
            if self.use_aesthetics and ("aesthetics" not in cached or cached["aesthetics"] is None):
                need_abx[sha] = p16

        # Stage 1: AST batched inference (16 kHz)
        if need_ast:
            t0 = time.perf_counter()
            shas = list(need_ast.keys())
            wavs16 = [np.frombuffer(need_ast[s], dtype=np.int16).astype(np.float32) / 32768.0 for s in shas]
            self._ensure_ast()
            id2label = self._ast_model.config.id2label
            with torch.no_grad():
                for i in range(0, len(wavs16), self.batch_size):
                    chunk = wavs16[i : i + self.batch_size]
                    inp = self._ast_fe(chunk, sampling_rate=16000, return_tensors="pt")
                    inp = {k: v.to(self.device) for k, v in inp.items()}
                    probs_batch = torch.sigmoid(self._ast_model(**inp).logits).cpu().numpy()
                    for off, probs in enumerate(probs_batch):
                        label_map = {id2label[int(j)]: float(probs[j]) for j in range(len(probs))}
                        top_idx = np.argsort(probs)[::-1][:10]
                        top_tags = [
                            {"label": id2label[int(j)], "prob": round(float(probs[j]), 4)}
                            for j in top_idx
                        ]
                        sha = shas[i + off]
                        results[sha]["ast"] = {
                            "top_tags": top_tags,
                            "groups": aggregate_audioset_groups(label_map),
                        }
                        self._write_cache_entry(sha, results[sha])
            print(
                f"[quack-audio-judge] AST done: {len(shas)} clips in {time.perf_counter()-t0:.1f}s ({self.device})",
                file=sys.stderr,
                flush=True,
            )
            self._unload_ast()

        # Stage 2: CLAP batched audio embeddings (48 kHz)
        if need_clap:
            t0 = time.perf_counter()
            shas = list(need_clap.keys())
            wavs48 = [np.frombuffer(need_clap[s], dtype=np.int16).astype(np.float32) / 32768.0 for s in shas]
            self._ensure_clap()
            with torch.no_grad():
                for i in range(0, len(wavs48), self.batch_size):
                    chunk = wavs48[i : i + self.batch_size]
                    inp = self._clap_proc(audio=chunk, sampling_rate=48000, return_tensors="pt")
                    inp = {k: v.to(self.device) for k, v in inp.items()}
                    feats = self._clap_model.get_audio_features(**inp)
                    if not isinstance(feats, torch.Tensor):
                        feats = feats.pooler_output
                    feats = torch.nn.functional.normalize(feats, dim=-1).cpu().numpy()
                    for off, row in enumerate(feats):
                        sha = shas[i + off]
                        results[sha]["clap_embed"] = [round(float(x), 5) for x in row]
                        self._write_cache_entry(sha, results[sha])
            print(
                f"[quack-audio-judge] CLAP done: {len(shas)} clips in {time.perf_counter()-t0:.1f}s ({self.device})",
                file=sys.stderr,
                flush=True,
            )
            self._unload_clap()

        # Stage 3: Meta Audiobox Aesthetics batched inference (16 kHz direct, bs=8 on MPS -> ~105 ms/clip)
        if need_abx:
            t0 = time.perf_counter()
            shas = list(need_abx.keys())
            wavs16 = [np.frombuffer(need_abx[s], dtype=np.int16).astype(np.float32) / 32768.0 for s in shas]
            self._ensure_aesthetics()
            abx_bs = min(self.batch_size, 8)
            for i in range(0, len(wavs16), abx_bs):
                chunk = wavs16[i : i + abx_bs]
                batch = [{"path": torch.from_numpy(w).unsqueeze(0), "sample_rate": 16000} for w in chunk]
                preds = self._abx.forward(batch)
                for off, pred in enumerate(preds):
                    sha = shas[i + off]
                    results[sha]["aesthetics"] = {k: round(float(v), 3) for k, v in pred.items()}
                    self._write_cache_entry(sha, results[sha])
                if (i // abx_bs) % 8 == 7:
                    self._release_device_cache()
                if len(shas) >= 64 and ((i + len(chunk)) % 128 == 0 or i + len(chunk) == len(shas)):
                    print(
                        f"[quack-audio-judge] Aesthetics {i + len(chunk)}/{len(shas)} ({time.perf_counter()-t0:.1f}s)",
                        file=sys.stderr,
                        flush=True,
                    )
            self._unload_aesthetics()

        return results


# ---------------------------------------------------------------------------
# Subcommand 1: `packs` — Sound Pack Library 0 dB Audit
# ---------------------------------------------------------------------------


def _load_catalog_prompts(catalog_path: Path) -> dict[str, dict[str, Any]]:
    data = tomllib.loads(catalog_path.read_text(encoding="utf-8"))
    by_id: dict[str, dict[str, Any]] = {}
    for p in data.get("packs", []):
        cid = str(p["canonical_id"])
        title_en = str((p.get("titles") or {}).get("en") or cid.replace("_", " "))
        queries = [str(q).strip() for q in (p.get("audio_queries") or []) if str(q).strip()]
        prompts = list(dict.fromkeys([f"sound of {title_en}", *queries]))
        by_id[cid] = {
            "canonical_id": cid,
            "title_en": title_en,
            "category": str(p.get("category") or "general").strip().lower(),
            "tags": [str(t).strip().lower() for t in (p.get("tags") or [])],
            "prompts": prompts,
        }
    return by_id


def _is_bird_exempt(cid: str, cat_entry: dict[str, Any]) -> bool:
    """Packs where AudioSet bird/chirp classes are acoustically authentic (birds, outdoor nature, chirping critters)."""
    cat = str(cat_entry.get("category") or "").lower()
    tags = set(cat_entry.get("tags") or [])
    if cat in ("nature", "scenes") or "birds" in tags or "reptiles_insects" in tags:
        return True
    return cid in {
        "duck", "chicken", "rooster", "chick", "goose", "turkey", "owl", "eagle", "hawk", "falcon",
        "vulture", "crow", "raven", "parrot", "peacock", "flamingo", "penguin", "ostrich", "seagull",
        "swan", "pigeon", "sparrow", "woodpecker", "cuckoo", "nightingale", "kookaburra", "dove",
        "cardinal", "blue_jay", "hummingbird", "robin", "toucan", "pelican", "cockatiel", "budgie",
        "canary", "cuckoo_clock", "squirrel", "chipmunk", "guinea_pig", "hamster", "chinchilla",
        "mouse", "rat", "bat", "dolphin", "beluga_whale", "orca", "manatee", "otter", "ferret",
        "prairie_dog", "meerkat", "monkey", "gibbon",
    }


def _is_music_pack(cid: str, cat_entry: dict[str, Any]) -> bool:
    return cat_entry.get("category") == "instruments" or cid in MUSIC_TONAL_EXEMPT_IDS


def evaluate_semantic_rules(
    *,
    cid: str,
    cat_entry: dict[str, Any],
    ast: dict[str, Any],
    target_sim: float,
    target_rank: int,
    catalog_size: int,
    best_match_id: str,
    best_match_sim: float,
    best_match_category: str,
    best_foil: str,
    best_foil_sim: float,
    foil_margin: float,
) -> tuple[list[str], list[str]]:
    """Shared Layer 3 (AudioSet AST + cross-domain contradictions) + Layer 4 (CLAP) rules.

    Single source of truth used by both `audit_sound_packs` and `LocalPackAudioJudge`
    so live builder QA and offline library audits enforce identical precision gates.
    """
    reject_reasons: list[str] = []
    warn_reasons: list[str] = []

    own_cat = str(cat_entry.get("category") or "").strip().lower()
    is_ambient = cid in AMBIENT_NOISE_EXEMPT_IDS
    is_bird = _is_bird_exempt(cid, cat_entry)
    is_music = _is_music_pack(cid, cat_entry)
    is_human_vocal = cid in HUMAN_VOCAL_EXEMPT_IDS

    ast_groups = ast.get("groups") or {}
    top_tags = ast.get("top_tags") or []
    top_ast_label = str(top_tags[0]["label"]) if top_tags else ""
    top_ast_prob = float(top_tags[0]["prob"]) if top_tags else 0.0
    top_probs = {str(t.get("label") or ""): float(t.get("prob") or 0.0) for t in top_tags}

    # --- Layer 3a: Closed-set contamination (speech, burp, music, bird, static) ---
    speech_p = max(ast_groups.get("adult_speech", 0.0), ast_groups.get("child_speech", 0.0))
    music_p = ast_groups.get("media_tv_music", 0.0)
    bird_p = ast_groups.get("bird_vocal", 0.0)
    noise_p = ast_groups.get("noise_static", 0.0)

    if (not is_human_vocal) and speech_p >= 0.40:
        reject_reasons.append(f"audioset_unwanted_speech (p={speech_p:.2f}, top={top_ast_label})")
    elif (not is_human_vocal) and speech_p >= 0.25:
        warn_reasons.append(f"audioset_possible_speech (p={speech_p:.2f})")

    burp_p = top_probs.get("Burping, eructation", 0.0)
    if (not is_human_vocal) and burp_p >= 0.25:
        reject_reasons.append(f"audioset_human_imitation_burp (p={burp_p:.2f}, top={top_ast_label})")

    if (not is_music) and music_p >= 0.35:
        reject_reasons.append(f"audioset_unwanted_music_or_synth (p={music_p:.2f}, top={top_ast_label})")
    elif (not is_music) and music_p >= 0.22:
        warn_reasons.append(f"audioset_possible_music_or_synth (p={music_p:.2f})")

    if (not is_bird) and (
        bird_p >= 0.35 or (top_ast_label in AUDIOSET_GROUPS["bird_vocal"] and top_ast_prob >= 0.07)
    ):
        reject_reasons.append(f"audioset_bird_mismatch (bird_p={bird_p:.2f}, top={top_ast_label})")

    if (not is_ambient) and noise_p >= 0.28:
        reject_reasons.append(f"audioset_noise_static (p={noise_p:.2f}, top={top_ast_label})")

    # --- Layer 3b: Cross-domain AudioSet AST contradictions ---
    power_tool_p = max((top_probs.get(lbl, 0.0) for lbl in POWER_TOOL_AST_LABELS), default=0.0)
    if (
        cid not in POWER_TOOL_EXEMPT_IDS
        and own_cat != "vehicles"
        and (power_tool_p >= 0.30 or (power_tool_p >= 0.16 and target_rank > 5))
    ):
        reject_reasons.append(
            f"audioset_power_tool_mismatch (p={power_tool_p:.2f}, top={top_ast_label})"
        )

    explosion_p = max((top_probs.get(lbl, 0.0) for lbl in EXPLOSION_AST_LABELS), default=0.0)
    if cid not in EXPLOSION_EXEMPT_IDS and explosion_p >= 0.35:
        reject_reasons.append(
            f"audioset_explosion_mismatch (p={explosion_p:.2f}, top={top_ast_label})"
        )

    bovine_p = max((top_probs.get(lbl, 0.0) for lbl in BOVINE_AST_LABELS), default=0.0)
    if cid not in BOVINE_EXEMPT_IDS and bovine_p >= 0.55:
        reject_reasons.append(
            f"audioset_bovine_mismatch (p={bovine_p:.2f}, top={top_ast_label})"
        )

    canid_p = max((top_probs.get(lbl, 0.0) for lbl in CANID_AST_LABELS), default=0.0)
    if cid not in CANID_EXEMPT_IDS and ("dog" not in cid) and canid_p >= 0.50:
        reject_reasons.append(
            f"audioset_canid_mismatch (p={canid_p:.2f}, top={top_ast_label})"
        )

    equid_p = max((top_probs.get(lbl, 0.0) for lbl in EQUID_AST_LABELS), default=0.0)
    if cid not in EQUID_EXEMPT_IDS and equid_p >= 0.55:
        reject_reasons.append(
            f"audioset_equid_mismatch (p={equid_p:.2f}, top={top_ast_label})"
        )

    hd_vac_p = max((top_probs.get(lbl, 0.0) for lbl in HAIR_DRYER_VACUUM_AST_LABELS), default=0.0)
    if cid not in HAIR_DRYER_VACUUM_EXEMPT_IDS and own_cat != "vehicles" and hd_vac_p >= 0.45:
        reject_reasons.append(
            f"audioset_hair_dryer_vacuum_mismatch (p={hd_vac_p:.2f}, top={top_ast_label})"
        )

    clock_p = max((top_probs.get(lbl, 0.0) for lbl in CLOCK_AST_LABELS), default=0.0)
    if cid not in CLOCK_EXEMPT_IDS and clock_p >= 0.18 and target_rank > 5:
        reject_reasons.append(
            f"audioset_clock_mismatch (p={clock_p:.2f}, top={top_ast_label})"
        )

    road_veh_p = max((top_probs.get(lbl, 0.0) for lbl in ROAD_VEHICLE_AST_LABELS), default=0.0)
    if own_cat in ("nature", "animals", "instruments", "fantasy") and road_veh_p >= 0.35:
        reject_reasons.append(
            f"audioset_road_vehicle_mismatch (p={road_veh_p:.2f}, top={top_ast_label})"
        )

    if (
        cid in ("bat", "rain", "heavy_rain")
        and bird_p >= 0.30
        and best_match_id in SONGBIRD_PACK_IDS
    ):
        reject_reasons.append(
            f"audioset_bird_intrusion (bird_p={bird_p:.2f}, clap={best_match_id})"
        )

    # --- Layer 4: Unprimed CLAP retrieval + cross-category + foil margin ---
    # Fantasy creature roars/vocalizations (dinosaur/monster/dragon/yeti) share the exact acoustic
    # manifold of real mammal roars (bear/elephant/deer/buffalo); do not treat creature<->animal
    # overlap as a hard cross-category mismatch (severe rank>25 mismatches still trip below).
    fantasy_creature_ids = frozenset(
        {"dinosaur", "t_rex", "velociraptor", "monster", "dragon", "yeti", "mammoth", "unicorn"}
    )
    adjacent_creature_overlap = (
        (own_cat == "animals" and best_match_id in fantasy_creature_ids)
        or (cid in fantasy_creature_ids and best_match_category == "animals")
    )
    ambient_neighbor_ok = (
        best_match_id in AMBIENT_CLAP_NEIGHBORS.get(cid, frozenset()) and target_sim >= 0.14
    )
    sim_gap = best_match_sim - target_sim
    cross_cat = (
        bool(best_match_category)
        and bool(own_cat)
        and (best_match_category != own_cat)
        and not adjacent_creature_overlap
    )
    # Never let raw target_sim bypass a severe rank collapse (>30) with large margin gap.
    strong_absolute_match = (
        (target_sim >= 0.38 and foil_margin >= 0.15 and not (target_rank > 30 and sim_gap >= 0.10))
        or ambient_neighbor_ok
    )

    if target_sim < 0.12:
        reject_reasons.append(
            f"clap_very_low_subject_match (sim={target_sim:.3f}, best={best_match_id}:{best_match_sim:.3f})"
        )
    elif (not ambient_neighbor_ok) and cross_cat and target_rank > 15 and sim_gap >= 0.10:
        reject_reasons.append(
            f"clap_cross_category_mismatch (rank={target_rank}/{catalog_size}, sim={target_sim:.3f} vs best={best_match_id}[{best_match_category}]:{best_match_sim:.3f})"
        )
    elif (not strong_absolute_match) and target_rank > 25 and sim_gap >= 0.08:
        reject_reasons.append(
            f"clap_wrong_subject (rank={target_rank}/{catalog_size}, sim={target_sim:.3f} vs best={best_match_id}:{best_match_sim:.3f})"
        )
    elif (not strong_absolute_match) and target_rank > 10 and sim_gap >= 0.05:
        warn_reasons.append(
            f"clap_weak_rank (rank={target_rank}/{catalog_size}, sim={target_sim:.3f} vs best={best_match_id}:{best_match_sim:.3f})"
        )

    if foil_margin <= -0.04 and best_foil_sim >= 0.14:
        reject_reasons.append(
            f"clap_defect_foil_wins ({best_foil}={best_foil_sim:.3f} > target={target_sim:.3f})"
        )
    elif foil_margin <= 0.0 and best_foil_sim >= 0.14:
        warn_reasons.append(
            f"clap_defect_foil_close ({best_foil}={best_foil_sim:.3f} vs target={target_sim:.3f})"
        )

    return reject_reasons, warn_reasons


def audit_sound_packs(
    packs_dir: Path,
    catalog_path: Path,
    *,
    only_ids: list[str] | None = None,
    cache_dir: Path = DEFAULT_CACHE_DIR,
    use_aesthetics: bool = True,
    batch_size: int = 16,
    near_dup_threshold: float = 0.92,
) -> dict[str, Any]:
    """Run all 4 local 0 dB acoustic layers across installed Sound Packs."""
    import numpy as np

    t_start = time.perf_counter()
    catalog_map = _load_catalog_prompts(catalog_path)

    all_pack_dirs = sorted(p.parent for p in packs_dir.glob("*/pack.toml"))
    selected_dirs = [d for d in all_pack_dirs if (not only_ids) or d.name in set(only_ids)]
    if not selected_dirs:
        raise RuntimeError(f"No sound packs found under {packs_dir}")

    # Step 1: Decode audio + Layer 1 DSP in parallel (fast CPU workers, 0 dB)
    take_records: list[dict[str, Any]] = []
    pack_meta_by_id: dict[str, dict[str, Any]] = {}

    def _decode_one(cid: str, tk_idx: int, tk: dict[str, Any], fpath: Path) -> dict[str, Any]:
        pcm48 = decode_audio_pcm16(fpath, sample_rate=48000)
        pcm16 = decode_audio_pcm16(fpath, sample_rate=16000)
        dsp = analyze_pcm16_dsp(pcm48, sample_rate=48000, enforce_pack_bounds=True, pack_id=cid)
        pcm16_sha = hashlib.sha256(pcm16).hexdigest()
        dsp["pcm16_sha256"] = pcm16_sha
        return {
            "pack_id": cid,
            "index": tk_idx,
            "file": str(tk.get("file") or ""),
            "path": str(fpath),
            "source": str(tk.get("source") or ""),
            "source_url": str(tk.get("source_url") or ""),
            "existing_label": str((tk.get("labels") or {}).get("en") or ""),
            "dsp": dsp,
            "_pcm16": pcm16,
            "_pcm48": pcm48,
            "_pcm16_sha": pcm16_sha,
        }

    jobs: list[tuple[str, int, dict[str, Any], Path]] = []
    for pdir in selected_dirs:
        manifest = tomllib.loads((pdir / "pack.toml").read_text(encoding="utf-8"))
        cid = str(manifest.get("canonical_id") or pdir.name)
        titles = manifest.get("titles") or {}
        pack_meta_by_id[cid] = {
            "canonical_id": cid,
            "subject_en": str(titles.get("en") or cid.replace("_", " ")),
            "category": str(manifest.get("category") or catalog_map.get(cid, {}).get("category", "general")),
            "pack_dir": str(pdir),
            "photos_count": len(manifest.get("photos") or []),
            "missing_takes": [],
        }
        for idx, tk in enumerate(manifest.get("takes") or [], start=1):
            rel = str(tk.get("file") or "")
            fp = pdir / rel
            if not rel or not fp.is_file():
                pack_meta_by_id[cid]["missing_takes"].append(
                    {
                        "index": idx,
                        "file": rel or "<missing>",
                        "verdict": "reject",
                        "reasons": [f"missing_audio_file:{rel}"],
                    }
                )
                continue
            jobs.append((cid, idx, tk, fp))

    with ThreadPoolExecutor(max_workers=min(8, os.cpu_count() or 4)) as pool:
        take_records = list(pool.map(lambda j: _decode_one(*j), jobs))

    # Global exact-PCM and source_url duplicate indexes
    by_pcm_sha: dict[str, list[str]] = collections.defaultdict(list)
    by_source_url: dict[str, list[str]] = collections.defaultdict(list)
    for rec in take_records:
        ref = f"{rec['pack_id']}/{rec['file']}"
        by_pcm_sha[rec["_pcm16_sha"]].append(ref)
        url = rec["source_url"].strip()
        if url and not url.startswith("generated:"):
            by_source_url[url].append(ref)

    # Step 2: Neural feature extraction (AST + CLAP + Audiobox Aesthetics)
    engine = LocalAcousticEngine(cache_dir=cache_dir, use_aesthetics=use_aesthetics, batch_size=batch_size)
    feat_map = engine.extract_waveform_features(
        [(r["_pcm16_sha"], r["_pcm16"], r["_pcm48"]) for r in take_records]
    )

    # Step 3: Encode ALL catalog pack text prompts + defect foils with CLAP
    # Every pack competes against ALL 287 catalog subjects (even when `--only` is passed!) so
    # zero-shot retrieval ranking is identical and strictly unprimed.
    all_cids = sorted(catalog_map.keys())
    for cid in pack_meta_by_id:
        if cid not in catalog_map:
            catalog_map[cid] = {
                "canonical_id": cid,
                "title_en": pack_meta_by_id[cid]["subject_en"],
                "category": pack_meta_by_id[cid]["category"],
                "tags": [],
                "prompts": [f"sound of {pack_meta_by_id[cid]['subject_en']}"],
            }
            all_cids.append(cid)
    all_cids = sorted(set(all_cids))

    flat_texts: list[str] = []
    cid_prompt_slices: dict[str, tuple[int, int]] = {}
    for cid in all_cids:
        ps = catalog_map[cid]["prompts"]
        start = len(flat_texts)
        flat_texts.extend(ps)
        cid_prompt_slices[cid] = (start, len(flat_texts))
    foil_keys = list(CLAP_DEFECT_FOILS.keys())
    foil_start = len(flat_texts)
    flat_texts.extend(CLAP_DEFECT_FOILS[k] for k in foil_keys)

    text_embs = engine.encode_texts_clap(flat_texts)
    # Build per-pack normalized centroid embedding AND keep individual query embeddings for max-sim.
    pack_centroid_embs = []
    for cid in all_cids:
        s, e = cid_prompt_slices[cid]
        mean_v = np.mean(text_embs[s:e], axis=0)
        norm = float(np.linalg.norm(mean_v)) or 1.0
        pack_centroid_embs.append(mean_v / norm)
    pack_centroid_mat = np.vstack(pack_centroid_embs).astype(np.float32)  # (N_packs, 512)
    foil_mat = text_embs[foil_start:].astype(np.float32)  # (N_foils, 512)
    cid_to_col = {cid: i for i, cid in enumerate(all_cids)}

    # Step 4: Pairwise audio-to-audio cosine similarity matrix across all takes
    audio_mat = np.vstack(
        [np.asarray(feat_map[r["_pcm16_sha"]]["clap_embed"], dtype=np.float32) for r in take_records]
    )
    pair_sims = audio_mat @ audio_mat.T
    pack_sims_mat = audio_mat @ pack_centroid_mat.T
    foil_sims_mat = audio_mat @ foil_mat.T

    # Step 5: Score every take across all 4 orthogonal layers
    packs_out_map: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
    cross_pack_near_dups: list[dict[str, Any]] = []
    seen_near_pairs: set[tuple[int, int]] = set()

    for idx_rec, rec in enumerate(take_records):
        cid = rec["pack_id"]
        cat_entry = catalog_map[cid]
        ref = f"{cid}/{rec['file']}"
        dsp = rec["dsp"]
        feats = feat_map[rec["_pcm16_sha"]]
        ast = feats["ast"]
        ast_groups = ast["groups"]
        abx = feats.get("aesthetics")

        is_ambient = cid in AMBIENT_NOISE_EXEMPT_IDS
        is_bird = _is_bird_exempt(cid, cat_entry)
        is_music = _is_music_pack(cid, cat_entry)
        is_human_vocal = cid in HUMAN_VOCAL_EXEMPT_IDS

        # Exact duplicates
        exact_pcm_peers = [p for p in by_pcm_sha[rec["_pcm16_sha"]] if p != ref]
        exact_url_peers = [p for p in by_source_url.get(rec["source_url"].strip(), []) if p != ref]
        cross_exact = [p for p in dict.fromkeys(exact_pcm_peers + exact_url_peers) if not p.startswith(f"{cid}/")]
        within_exact = [p for p in dict.fromkeys(exact_pcm_peers + exact_url_peers) if p.startswith(f"{cid}/")]

        # Near duplicates via CLAP audio embeddings
        near_cross: list[dict[str, Any]] = []
        near_within: list[dict[str, Any]] = []
        row_sims = pair_sims[idx_rec]
        cand_js = np.where(row_sims >= near_dup_threshold)[0]
        for j in cand_js:
            j = int(j)
            if j == idx_rec:
                continue
            other = take_records[j]
            other_ref = f"{other['pack_id']}/{other['file']}"
            if other_ref in exact_pcm_peers or other_ref in exact_url_peers:
                continue
            sim_val = round(float(row_sims[j]), 4)
            if other["pack_id"] != cid:
                near_cross.append({"take": other_ref, "cosine": sim_val})
                pair_key = (min(idx_rec, j), max(idx_rec, j))
                if pair_key not in seen_near_pairs:
                    seen_near_pairs.add(pair_key)
                    cross_pack_near_dups.append({"a": ref, "b": other_ref, "cosine": sim_val})
            elif sim_val >= 0.96:
                near_within.append({"take": other_ref, "cosine": sim_val})

        # Unprimed CLAP retrieval scores
        p_sims = pack_sims_mat[idx_rec]
        own_col = cid_to_col[cid]
        # Use max(centroid_sim, max individual query sim) for own pack, centroid for full catalog ranking
        s_q, e_q = cid_prompt_slices[cid]
        own_query_max = float(np.max(audio_mat[idx_rec] @ text_embs[s_q:e_q].T))
        target_sim = round(max(float(p_sims[own_col]), own_query_max), 4)
        order = np.argsort(p_sims)[::-1]
        target_rank = int(np.where(order == own_col)[0][0]) + 1
        top3_matches = [
            {"pack_id": all_cids[int(k)], "sim": round(float(p_sims[int(k)]), 4)}
            for k in order[:3]
        ]
        best_match_id = top3_matches[0]["pack_id"]
        best_match_sim = top3_matches[0]["sim"]

        # Applicable negative defect foils
        f_sims = foil_sims_mat[idx_rec]
        applicable_foils: list[tuple[str, float]] = []
        for fi, fkey in enumerate(foil_keys):
            if fkey in ("foil_white_noise", "foil_muffled_hum", "foil_explosion_clip") and is_ambient:
                continue
            if fkey == "foil_bird" and is_bird:
                continue
            if fkey in ("foil_music", "foil_horror_synth") and is_music:
                continue
            if fkey in ("foil_speech", "foil_human_imitation") and is_human_vocal:
                continue
            if fkey == "foil_horror_synth" and cid in ("ghost", "haunted_house", "alien"):
                continue
            applicable_foils.append((fkey, float(f_sims[fi])))
        applicable_foils.sort(key=lambda kv: kv[1], reverse=True)
        best_foil, best_foil_sim = applicable_foils[0] if applicable_foils else ("none", -1.0)
        foil_margin = round(target_sim - best_foil_sim, 4)

        # Evaluate orthogonal pass/warn/reject rules
        reject_reasons: list[str] = []
        warn_reasons: list[str] = []

        # Layer 1 rules
        if not dsp["dsp_ok"]:
            for di in dsp["dsp_issues"]:
                if di.startswith("sub_bass_inaudible_on_small_speaker") or di.startswith("broadband_noise_hiss"):
                    reject_reasons.append(f"dsp:{di}")
                else:
                    reject_reasons.append(f"dsp:{di}")
        if cross_exact:
            reject_reasons.append(f"cross_pack_exact_duplicate:{cross_exact[:3]}")
        if within_exact:
            reject_reasons.append(f"within_pack_exact_duplicate:{within_exact[:3]}")
        if near_cross:
            warn_reasons.append(f"cross_pack_near_duplicate:{near_cross[:2]}")
        if near_within:
            warn_reasons.append(f"within_pack_near_duplicate:{near_within[:2]}")

        # Layer 2 rules (Meta Audiobox Aesthetics — gate primarily on technical PQ so jarring
        # yet authentic sounds like sirens/alarms aren't penalized solely for low enjoyment/CU;
        # pure broadband sleep/nature noise loops naturally score ~4.2-4.5 PQ).
        if abx is not None:
            pq = abx.get("PQ", 10.0)
            cu = abx.get("CU", 10.0)
            ce = abx.get("CE", 10.0)
            if cid in SLEEP_NOISE_AESTHETICS_EXEMPT_IDS:
                if pq < 3.80:
                    reject_reasons.append(f"aesthetics_low_fidelity (PQ={pq:.2f}, CU={cu:.2f}, CE={ce:.2f})")
            elif pq < 4.50 or (pq < 4.80 and cu < 3.50):
                reject_reasons.append(f"aesthetics_low_fidelity (PQ={pq:.2f}, CU={cu:.2f}, CE={ce:.2f})")
            elif pq < 4.75 or (pq < 5.05 and cu < 4.30):
                warn_reasons.append(f"aesthetics_borderline (PQ={pq:.2f}, CU={cu:.2f}, CE={ce:.2f})")

        # Layer 3 + Layer 4 rules (shared single-source semantic & cross-domain validator)
        best_match_category = str(catalog_map.get(best_match_id, {}).get("category") or "").strip().lower()
        sem_rejs, sem_warns = evaluate_semantic_rules(
            cid=cid,
            cat_entry=cat_entry,
            ast=ast,
            target_sim=target_sim,
            target_rank=target_rank,
            catalog_size=len(all_cids),
            best_match_id=best_match_id,
            best_match_sim=best_match_sim,
            best_match_category=best_match_category,
            best_foil=best_foil,
            best_foil_sim=best_foil_sim,
            foil_margin=foil_margin,
        )
        reject_reasons.extend(sem_rejs)
        warn_reasons.extend(sem_warns)

        if reject_reasons:
            verdict = "reject"
        elif warn_reasons:
            verdict = "warn"
        else:
            verdict = "pass"

        packs_out_map[cid].append(
            {
                "index": rec["index"],
                "file": rec["file"],
                "source": rec["source"],
                "source_url": rec["source_url"],
                "existing_label": rec["existing_label"],
                "verdict": verdict,
                "dsp_ok": dsp["dsp_ok"],
                "issues": reject_reasons + warn_reasons,
                "reject_reasons": reject_reasons,
                "warn_reasons": warn_reasons,
                "dsp": {
                    "duration_ms": dsp["duration_ms"],
                    "rms_dbfs": dsp["rms_dbfs"],
                    "peak": dsp["peak"],
                    "first_2ms_peak": dsp["first_2ms_peak"],
                    "active_ratio": dsp["active_ratio"],
                    "env_cv": dsp["env_cv"],
                    "end_180ms_ratio": dsp["end_180ms_ratio"],
                    "prefade_ratio": dsp["prefade_ratio"],
                    "late_spike_ratio": dsp["late_spike_ratio"],
                    "quiet_tail_ms": dsp["quiet_tail_ms"],
                    "spectral_flatness_med": dsp["spectral_flatness_med"],
                    "spectral_flatness_p90": dsp["spectral_flatness_p90"],
                    "spectral_centroid_hz": dsp["spectral_centroid_hz"],
                    "speaker_band_ratio": dsp["speaker_band_ratio"],
                    "pcm16_sha256": rec["_pcm16_sha"][:16],
                },
                "aesthetics": abx,
                "audioset_top5": ast["top_tags"][:5],
                "audioset_groups": {
                    k: v
                    for k, v in ast_groups.items()
                    if v >= 0.05
                },
                "clap": {
                    "target_sim": target_sim,
                    "target_rank": target_rank,
                    "catalog_size": len(all_cids),
                    "top3_catalog": top3_matches,
                    "best_foil": best_foil,
                    "best_foil_sim": round(best_foil_sim, 4),
                    "foil_margin": foil_margin,
                },
                "duplicates": {
                    "cross_pack_exact": cross_exact,
                    "within_pack_exact": within_exact,
                    "cross_pack_near": near_cross,
                    "within_pack_near": near_within,
                },
            }
        )

    packs_report: list[dict[str, Any]] = []
    take_counts = {"pass": 0, "warn": 0, "reject": 0}
    pack_counts = {"clean": 0, "warn": 0, "has_reject": 0}
    reason_histogram: collections.Counter[str] = collections.Counter()

    for cid in sorted(pack_meta_by_id.keys()):
        meta = pack_meta_by_id[cid]
        takes = sorted(packs_out_map.get(cid, []) + meta["missing_takes"], key=lambda t: t["index"])
        verdicts = [t["verdict"] for t in takes]
        for v in verdicts:
            take_counts[v] = take_counts.get(v, 0) + 1
        for t in takes:
            for r in t.get("reject_reasons", []):
                reason_histogram[r.split("(", 1)[0].split(":", 1)[0].strip()] += 1
        if "reject" in verdicts or not takes:
            pack_counts["has_reject"] += 1
            pack_status = "has_reject"
        elif "warn" in verdicts:
            pack_counts["warn"] += 1
            pack_status = "warn"
        else:
            pack_counts["clean"] += 1
            pack_status = "clean"
        packs_report.append(
            {
                "canonical_id": cid,
                "subject_en": meta["subject_en"],
                "category": meta["category"],
                "pack_dir": meta["pack_dir"],
                "status": pack_status,
                "takes": takes,
            }
        )

    exact_dup_groups = [
        {"pcm16_sha256": sha[:16], "takes": refs}
        for sha, refs in by_pcm_sha.items()
        if len({r.split("/", 1)[0] for r in refs}) > 1
    ]

    elapsed_s = round(time.perf_counter() - t_start, 2)
    return {
        "schema_version": 1,
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "mode": "packs",
        "device": str(engine.device),
        "models": {
            "audioset": AST_MODEL_ID,
            "clap": CLAP_MODEL_ID,
            "aesthetics": AESTHETICS_MODEL_ID if use_aesthetics else None,
        },
        "elapsed_s": elapsed_s,
        "packs_audited": len(packs_report),
        "takes_audited": sum(take_counts.values()),
        "pack_summary": pack_counts,
        "take_summary": take_counts,
        "reject_reason_histogram": dict(reason_histogram.most_common()),
        "cross_pack_exact_duplicate_groups": exact_dup_groups,
        "cross_pack_near_duplicate_pairs": cross_pack_near_dups,
        "packs": packs_report,
    }


class LocalPackAudioJudge:
    """Thread-safe local 0 dB acoustic judge drop-in for `build_packs.py --local-audio-qa`.

    Uses the exact same calibrated 4-layer rules as `audit_sound_packs` (DSP + AudioSet AST
    + unprimed 287-way CLAP retrieval/foils + Meta Audiobox Aesthetics on survivors), avoiding
    LLM non-speech audio hallucinations at $0 API cost.
    """

    def __init__(
        self,
        catalog_path: Path = DEFAULT_CATALOG_PATH,
        cache_dir: Path = DEFAULT_CACHE_DIR,
        *,
        use_aesthetics: bool = True,
        batch_size: int = 16,
    ) -> None:
        import threading
        import numpy as np

        self._lock = threading.Lock()
        self._catalog_map = _load_catalog_prompts(catalog_path)
        self._all_cids = sorted(self._catalog_map.keys())
        self._cid_to_col = {cid: i for i, cid in enumerate(self._all_cids)}
        self._use_aesthetics = use_aesthetics
        self._engine = LocalAcousticEngine(
            cache_dir=cache_dir, use_aesthetics=use_aesthetics, batch_size=batch_size
        )

        flat_texts: list[str] = []
        self._cid_prompt_slices: dict[str, tuple[int, int]] = {}
        for cid in self._all_cids:
            ps = self._catalog_map[cid]["prompts"]
            start = len(flat_texts)
            flat_texts.extend(ps)
            self._cid_prompt_slices[cid] = (start, len(flat_texts))
        self._foil_keys = list(CLAP_DEFECT_FOILS.keys())
        foil_start = len(flat_texts)
        flat_texts.extend(CLAP_DEFECT_FOILS[k] for k in self._foil_keys)

        text_embs = self._engine.encode_texts_clap(flat_texts)
        centroids = []
        for cid in self._all_cids:
            s, e = self._cid_prompt_slices[cid]
            mean_v = np.mean(text_embs[s:e], axis=0)
            norm = float(np.linalg.norm(mean_v)) or 1.0
            centroids.append(mean_v / norm)
        self._text_embs = text_embs.astype(np.float32)
        self._pack_centroid_mat = np.vstack(centroids).astype(np.float32)
        self._foil_mat = text_embs[foil_start:].astype(np.float32)

    @staticmethod
    def analyze_audio_dsp(path: Path, pack_id: str = "") -> dict[str, Any]:
        return analyze_file_dsp(path, enforce_pack_bounds=True, pack_id=pack_id)

    def judge_pack_audio(
        self,
        subject_en: str,
        category: str,
        audio_paths: list[Path],
        api_key: str | None = None,
        model: str = "",
        cache_dir: Path | None = None,
        pack_id: str = "",
    ) -> dict[str, Any]:
        del api_key, model, cache_dir
        import numpy as np

        if not audio_paths:
            return {"best_take_index": 0, "takes": []}

        cid = (pack_id or subject_en).strip().lower().replace(" ", "_")
        cat_entry = self._catalog_map.get(
            cid,
            {
                "canonical_id": cid,
                "title_en": subject_en,
                "category": category.strip().lower(),
                "tags": [],
                "prompts": [f"sound of {subject_en}"],
            },
        )
        is_ambient = cid in AMBIENT_NOISE_EXEMPT_IDS
        is_bird = _is_bird_exempt(cid, cat_entry)
        is_music = _is_music_pack(cid, cat_entry)
        is_human_vocal = cid in HUMAN_VOCAL_EXEMPT_IDS

        decoded: list[tuple[int, Path, bytes, bytes, str, dict[str, Any]]] = []
        for idx, fp in enumerate(audio_paths, start=1):
            pcm48 = decode_audio_pcm16(fp, sample_rate=48000)
            pcm16 = decode_audio_pcm16(fp, sample_rate=16000)
            dsp = analyze_pcm16_dsp(pcm48, sample_rate=48000, enforce_pack_bounds=True, pack_id=cid)
            sha = hashlib.sha256(pcm16).hexdigest()
            dsp["pcm16_sha256"] = sha
            decoded.append((idx, fp, pcm16, pcm48, sha, dsp))

        with self._lock:
            # Stage A: fast AST + CLAP first (skip Aesthetics on obvious rejects)
            prev_abx = self._engine.use_aesthetics
            self._engine.use_aesthetics = False
            try:
                feat_map = self._engine.extract_waveform_features(
                    [(sha, pcm16, pcm48) for _, _, pcm16, pcm48, sha, _ in decoded]
                )
            finally:
                self._engine.use_aesthetics = prev_abx

        prelim: list[dict[str, Any]] = []
        abx_candidates: list[tuple[str, bytes, bytes]] = []
        seen_shas_in_batch: set[str] = set()
        accepted_embeds: list[Any] = []

        for idx, _fp, pcm16, pcm48, sha, dsp in decoded:
            feats = feat_map[sha]
            ast = feats["ast"]
            ast_groups = ast["groups"]
            emb = np.asarray(feats["clap_embed"], dtype=np.float32)

            reject_reasons: list[str] = []
            warn_reasons: list[str] = []
            if not dsp["dsp_ok"]:
                reject_reasons.extend(f"dsp:{di}" for di in dsp["dsp_issues"])
            if sha in seen_shas_in_batch:
                reject_reasons.append("within_batch_exact_duplicate")
            seen_shas_in_batch.add(sha)

            top_ast_label = ast["top_tags"][0]["label"] if ast["top_tags"] else ""

            p_sims = emb @ self._pack_centroid_mat.T
            own_col = self._cid_to_col.get(cid)
            if own_col is not None:
                s_q, e_q = self._cid_prompt_slices[cid]
                own_query_max = float(np.max(emb @ self._text_embs[s_q:e_q].T))
                target_sim = round(max(float(p_sims[own_col]), own_query_max), 4)
                order = np.argsort(p_sims)[::-1]
                target_rank = int(np.where(order == own_col)[0][0]) + 1
            else:
                target_sim = 0.25
                order = np.argsort(p_sims)[::-1]
                target_rank = 1
            best_match_id = self._all_cids[int(order[0])]
            best_match_sim = round(float(p_sims[int(order[0])]), 4)
            best_match_category = str(self._catalog_map.get(best_match_id, {}).get("category") or "").strip().lower()

            f_sims = emb @ self._foil_mat.T
            applicable_foils: list[tuple[str, float]] = []
            for fi, fkey in enumerate(self._foil_keys):
                if fkey in ("foil_white_noise", "foil_muffled_hum", "foil_explosion_clip") and is_ambient:
                    continue
                if fkey == "foil_bird" and is_bird:
                    continue
                if fkey in ("foil_music", "foil_horror_synth") and is_music:
                    continue
                if fkey in ("foil_speech", "foil_human_imitation") and is_human_vocal:
                    continue
                if fkey == "foil_horror_synth" and cid in ("ghost", "haunted_house", "alien"):
                    continue
                applicable_foils.append((fkey, float(f_sims[fi])))
            applicable_foils.sort(key=lambda kv: kv[1], reverse=True)
            best_foil, best_foil_sim = applicable_foils[0] if applicable_foils else ("none", -1.0)
            foil_margin = round(target_sim - best_foil_sim, 4)

            sem_rejs, sem_warns = evaluate_semantic_rules(
                cid=cid,
                cat_entry=cat_entry,
                ast=ast,
                target_sim=target_sim,
                target_rank=target_rank,
                catalog_size=len(self._all_cids),
                best_match_id=best_match_id,
                best_match_sim=best_match_sim,
                best_match_category=best_match_category,
                best_foil=best_foil,
                best_foil_sim=best_foil_sim,
                foil_margin=foil_margin,
            )
            reject_reasons.extend(sem_rejs)
            warn_reasons.extend(sem_warns)

            if not reject_reasons and self._use_aesthetics:
                abx_candidates.append((sha, pcm16, pcm48))

            prelim.append(
                {
                    "index": idx,
                    "sha": sha,
                    "emb": emb,
                    "reject_reasons": reject_reasons,
                    "warn_reasons": warn_reasons,
                    "target_sim": target_sim,
                    "target_rank": target_rank,
                    "foil_margin": foil_margin,
                    "top_ast_label": top_ast_label,
                }
            )

        # Stage B: run Meta Audiobox Aesthetics ONLY on DSP+AST+CLAP survivors
        if abx_candidates and self._use_aesthetics:
            with self._lock:
                abx_map = self._engine.extract_waveform_features(abx_candidates)
                feat_map.update(abx_map)

        takes_out: list[dict[str, Any]] = []
        for item in prelim:
            sha = item["sha"]
            reject_reasons = list(item["reject_reasons"])
            warn_reasons = list(item["warn_reasons"])
            abx = feat_map[sha].get("aesthetics") if self._use_aesthetics else None
            pq = float(abx.get("PQ", 6.0)) if isinstance(abx, dict) else 6.0
            cu = float(abx.get("CU", 5.0)) if isinstance(abx, dict) else 5.0
            if isinstance(abx, dict):
                if cid in SLEEP_NOISE_AESTHETICS_EXEMPT_IDS:
                    if pq < 3.80:
                        reject_reasons.append(f"aesthetics_low_fidelity (PQ={pq:.2f})")
                elif pq < 4.50 or (pq < 4.80 and cu < 3.50):
                    reject_reasons.append(f"aesthetics_low_fidelity (PQ={pq:.2f}, CU={cu:.2f})")
                elif pq < 4.75 or (pq < 5.05 and cu < 4.30):
                    warn_reasons.append(f"aesthetics_borderline (PQ={pq:.2f}, CU={cu:.2f})")

            # Admit clean takes; allow mild Aesthetics borderline `warn` when zero reject_reasons
            # and zero speech/music/foil/weak-rank (>15) contamination.
            hard_warn = any(
                w.startswith(("audioset_possible_speech", "audioset_possible_music", "clap_defect_foil_close"))
                for w in warn_reasons
            ) or (item["target_rank"] > 15 and any(w.startswith("clap_weak_rank") for w in warn_reasons))
            if reject_reasons:
                verdict = "reject"
            elif hard_warn:
                verdict = "warn"
            else:
                verdict = "pass"

            emb = item["emb"]
            is_distinct = True
            if verdict == "pass":
                if any(float(emb @ prev) >= 0.94 for prev in accepted_embeds):
                    is_distinct = False
                else:
                    accepted_embeds.append(emb)

            subject_match = 5 if (item["target_rank"] <= 3 or item["target_sim"] >= 0.42) else (4 if item["target_rank"] <= 15 else 3)
            cleanliness = 5 if pq >= 6.0 else (4 if pq >= 5.0 else 3)
            note = item["top_ast_label"] or subject_en
            takes_out.append(
                {
                    "index": item["index"],
                    "verdict": verdict,
                    "subject_match": subject_match,
                    "cleanliness": cleanliness,
                    "distinct": is_distinct,
                    "variation_note": note,
                    "issues": reject_reasons + warn_reasons,
                }
            )

        passing = [t for t in takes_out if t["verdict"] == "pass"]
        best_idx = 0
        if passing:
            passing.sort(key=lambda t: (t["distinct"], t["subject_match"] + t["cleanliness"]), reverse=True)
            best_idx = passing[0]["index"]
        return {"best_take_index": best_idx, "takes": takes_out}


# ---------------------------------------------------------------------------
# Subcommand 2: `classify` — Real Conversations, Baby vs Speech vs Kitchen Noise
# ---------------------------------------------------------------------------


def _iter_audio_files(paths: list[Path]) -> list[Path]:
    found: list[Path] = []
    for p in paths:
        if p.is_file() and p.suffix.lower() in AUDIO_EXTENSIONS:
            found.append(p)
        elif p.is_dir():
            for f in sorted(p.rglob("*")):
                if f.is_file() and f.suffix.lower() in AUDIO_EXTENSIONS:
                    found.append(f)
    return found


def classify_household_audio(
    paths: list[Path],
    *,
    window_s: float = 3.0,
    hop_s: float = 1.5,
    cache_dir: Path = DEFAULT_CACHE_DIR,
    use_aesthetics: bool = True,
    batch_size: int = 16,
) -> dict[str, Any]:
    """Classify household/wake/conversation audio into baby vs speech vs kitchen scenes (0 dB)."""
    import numpy as np

    t_start = time.perf_counter()
    files = _iter_audio_files(paths)
    if not files:
        raise RuntimeError("No audio files found for classification")

    # Build sliding windows across all files
    windows: list[dict[str, Any]] = []
    file_dsp: dict[str, dict[str, Any]] = {}
    for fp in files:
        pcm16 = decode_audio_pcm16(fp, sample_rate=16000)
        pcm48 = decode_audio_pcm16(fp, sample_rate=48000)
        dsp = analyze_pcm16_dsp(pcm16, sample_rate=16000, enforce_pack_bounds=False)
        file_dsp[str(fp)] = dsp
        dur_s = dsp["duration_ms"] / 1000.0
        n16 = len(pcm16) // 2
        n48 = len(pcm48) // 2

        if dur_s <= window_s + 1.0 or n16 == 0:
            sha = hashlib.sha256(pcm16).hexdigest()
            windows.append(
                {
                    "file": str(fp),
                    "start_s": 0.0,
                    "end_s": round(dur_s, 2),
                    "rms_dbfs": dsp["rms_dbfs"],
                    "_sha": sha,
                    "_p16": pcm16,
                    "_p48": pcm48,
                }
            )
        else:
            win16 = int(round(window_s * 16000))
            hop16 = max(1600, int(round(hop_s * 16000)))
            starts = list(range(0, max(1, n16 - win16 + 1), hop16))
            if starts[-1] + win16 < n16 - 4000:
                starts.append(max(0, n16 - win16))
            for st16 in starts:
                en16 = min(n16, st16 + win16)
                st48 = min(n48, st16 * 3)
                en48 = min(n48, en16 * 3)
                seg16 = pcm16[st16 * 2 : en16 * 2]
                seg48 = pcm48[st48 * 2 : en48 * 2]
                seg_dsp = analyze_pcm16_dsp(seg16, sample_rate=16000, enforce_pack_bounds=False)
                windows.append(
                    {
                        "file": str(fp),
                        "start_s": round(st16 / 16000.0, 2),
                        "end_s": round(en16 / 16000.0, 2),
                        "rms_dbfs": seg_dsp["rms_dbfs"],
                        "_sha": hashlib.sha256(seg16).hexdigest(),
                        "_p16": seg16,
                        "_p48": seg48,
                    }
                )

    engine = LocalAcousticEngine(cache_dir=cache_dir, use_aesthetics=use_aesthetics, batch_size=batch_size)
    feat_map = engine.extract_waveform_features([(w["_sha"], w["_p16"], w["_p48"]) for w in windows])

    # Encode household CLAP prompts
    h_classes = list(HOUSEHOLD_CLAP_PROMPTS.keys())
    flat_h: list[str] = []
    h_slices: dict[str, tuple[int, int]] = {}
    for hc in h_classes:
        s = len(flat_h)
        flat_h.extend(HOUSEHOLD_CLAP_PROMPTS[hc])
        h_slices[hc] = (s, len(flat_h))
    h_text_embs = engine.encode_texts_clap(flat_h)

    per_file_windows: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
    for w in windows:
        feats = feat_map[w["_sha"]]
        a_vec = np.asarray(feats["clap_embed"], dtype=np.float32)
        sims = a_vec @ h_text_embs.T
        clap_grp = {
            hc: round(float(np.max(sims[h_slices[hc][0] : h_slices[hc][1]])), 4)
            for hc in h_classes
        }
        triage = classify_household_scores(feats["ast"]["groups"], clap_grp, w["rms_dbfs"])
        per_file_windows[w["file"]].append(
            {
                "start_s": w["start_s"],
                "end_s": w["end_s"],
                "rms_dbfs": w["rms_dbfs"],
                "primary_class": triage["primary_class"],
                "active_classes": triage["active_classes"],
                "fused_scores": triage["fused_scores"],
                "likely_directed_speech": triage["likely_directed_speech"],
                "false_wake_suspect": triage["false_wake_suspect"],
                "noise_overlap": triage["noise_overlap"],
                "triage_reason": triage["triage_reason"],
                "audioset_top5": feats["ast"]["top_tags"][:5],
                "clap_household": clap_grp,
                "aesthetics": feats.get("aesthetics"),
            }
        )

    out_files: list[dict[str, Any]] = []
    class_counts: collections.Counter[str] = collections.Counter()
    for fp in files:
        key = str(fp)
        wlist = per_file_windows[key]
        # File-level summary: max fused score across windows (so brief speech or baby cry is never diluted)
        all_cls = sorted({c for w in wlist for c in w["fused_scores"].keys()})
        max_fused = {c: round(max(w["fused_scores"].get(c, 0.0) for w in wlist), 4) for c in all_cls}
        # Re-run file-level triage using peak AST + CLAP across windows
        peak_ast = {
            g: max(
                (t["prob"] for w in wlist for t in w["audioset_top5"] if t["label"] in AUDIOSET_GROUPS.get(g, set())),
                default=0.0,
            )
            for g in AUDIOSET_GROUPS
        }
        peak_clap = {c: max(w["clap_household"].get(c, 0.0) for w in wlist) for c in h_classes}
        if len(wlist) == 1:
            summary = {
                "primary_class": wlist[0]["primary_class"],
                "active_classes": wlist[0]["active_classes"],
                "fused_scores": wlist[0]["fused_scores"],
                "likely_directed_speech": wlist[0]["likely_directed_speech"],
                "false_wake_suspect": wlist[0]["false_wake_suspect"],
                "noise_overlap": wlist[0]["noise_overlap"],
                "triage_reason": wlist[0]["triage_reason"],
            }
        else:
            # Prefer peak window scores when aggregating multi-window recordings
            ranked = sorted(max_fused.items(), key=lambda kv: kv[1], reverse=True)
            primary = ranked[0][0]
            any_speech = any(w["likely_directed_speech"] for w in wlist)
            any_overlap = any(w["noise_overlap"] for w in wlist) or (
                any_speech
                and any(
                    max(
                        w["fused_scores"].get("kitchen_appliance", 0.0),
                        w["fused_scores"].get("kitchen_water_dishes", 0.0),
                        w["fused_scores"].get("baby_vocal", 0.0),
                        w["fused_scores"].get("media_tv_music", 0.0),
                    )
                    >= 0.22
                    for w in wlist
                )
            )
            summary = {
                "primary_class": primary,
                "active_classes": [c for c, sc in ranked if sc >= 0.22] or [primary],
                "fused_scores": max_fused,
                "likely_directed_speech": any_speech,
                "false_wake_suspect": not any_speech,
                "noise_overlap": any_overlap,
                "triage_reason": f"peak_class={primary} across {len(wlist)} window(s)",
            }
        class_counts[summary["primary_class"]] += 1
        abx_vals = [w["aesthetics"] for w in wlist if w.get("aesthetics")]
        mean_abx = (
            {
                k: round(sum(a[k] for a in abx_vals) / len(abx_vals), 3)
                for k in abx_vals[0].keys()
            }
            if abx_vals
            else None
        )
        out_files.append(
            {
                "file": key,
                "name": fp.name,
                "dsp": {
                    "duration_ms": file_dsp[key]["duration_ms"],
                    "rms_dbfs": file_dsp[key]["rms_dbfs"],
                    "peak": file_dsp[key]["peak"],
                    "clipped_samples": file_dsp[key]["clipped_samples"],
                    "speaker_band_ratio": file_dsp[key]["speaker_band_ratio"],
                },
                "aesthetics": mean_abx,
                **summary,
                "peak_audioset_top5": wlist[0]["audioset_top5"] if len(wlist) == 1 else sorted(
                    {t["label"]: t["prob"] for w in wlist for t in w["audioset_top5"]}.items(),
                    key=lambda kv: kv[1],
                    reverse=True,
                )[:5],
                "timeline": wlist,
                "_peak_ast": peak_ast,
                "_peak_clap": peak_clap,
            }
        )
        out_files[-1].pop("_peak_ast", None)
        out_files[-1].pop("_peak_clap", None)

    return {
        "schema_version": 1,
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "mode": "classify",
        "device": str(engine.device),
        "elapsed_s": round(time.perf_counter() - t_start, 2),
        "files_classified": len(out_files),
        "class_histogram": dict(class_counts.most_common()),
        "files": out_files,
    }


# ---------------------------------------------------------------------------
# Subcommand 2b: `ingest` — Dev-Only Pull -> Local 0 dB Classify -> FLAC/Opus Compact -> Prune
# ---------------------------------------------------------------------------


def enforce_archive_budget_bytes(archive_dir: Path, max_bytes: int) -> dict[str, int]:
    """Prune oldest archived audio+sidecar bundles until total audio bytes <= max_bytes."""
    if max_bytes <= 0 or not archive_dir.is_dir():
        return {"pruned_files": 0, "remaining_bytes": 0}
    audio_files = [
        p
        for p in archive_dir.rglob("*")
        if p.is_file() and p.suffix.lower() in {".flac", ".ogg", ".opus", ".wav"}
    ]
    entries: list[tuple[float, str, Path, int]] = []
    for p in audio_files:
        st = p.stat()
        sidecar = p.with_suffix(".json")
        sz = st.st_size + (sidecar.stat().st_size if sidecar.is_file() else 0)
        entries.append((st.st_mtime, p.name, p, sz))
    entries.sort(key=lambda e: (e[0], e[1]))
    total = sum(e[3] for e in entries)
    pruned = 0
    for _, _, p, sz in entries:
        if total <= max_bytes:
            break
        p.unlink(missing_ok=True)
        p.with_suffix(".json").unlink(missing_ok=True)
        total = max(0, total - sz)
        pruned += 1
    return {"pruned_files": pruned, "remaining_bytes": total}


def _transcode_dev_clip(src: Path, dst_stem: Path, codec: str) -> Path:
    dst_stem.parent.mkdir(parents=True, exist_ok=True)
    if codec == "opus":
        out = dst_stem.with_suffix(".ogg")
        cmd = [
            "ffmpeg", "-y", "-v", "error", "-i", str(src),
            "-ac", "1", "-ar", "16000", "-c:a", "libopus", "-b:a", "24k",
            "-application", "voip", "-map_metadata", "-1", str(out),
        ]
    else:
        out = dst_stem.with_suffix(".flac")
        cmd = [
            "ffmpeg", "-y", "-v", "error", "-i", str(src),
            "-ac", "1", "-ar", "16000", "-c:a", "flac", "-compression_level", "8",
            "-map_metadata", "-1", str(out),
        ]
    subprocess.run(cmd, capture_output=True, check=True)
    return out


def ingest_dev_wake_clips(
    *,
    from_ssh: str | None = None,
    remote_dir: str = "/run/quack/dev-wake",
    from_dir: Path | None = None,
    archive_dir: Path = DEFAULT_DEV_WAKE_ARCHIVE_DIR,
    codec: str = "flac",
    keep_mode: str = "hard-cases",
    max_mb: float = 50.0,
    wipe_source: bool = True,
    window_s: float = 3.0,
    hop_s: float = 1.5,
    cache_dir: Path = DEFAULT_CACHE_DIR,
    use_aesthetics: bool = True,
    batch_size: int = 16,
) -> dict[str, Any]:
    """Pull dev wake WAVs from device tmpfs or local dir, classify at 0 dB, compact, and cap storage."""
    import shutil

    if bool(from_ssh) == bool(from_dir):
        raise ValueError("specify exactly one of --from-ssh or --from-dir")

    archive_dir.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(archive_dir, 0o700)
    except OSError:
        pass

    with tempfile.TemporaryDirectory(prefix="quack-wake-ingest-") as td:
        stage_dir = Path(td)
        if from_ssh:
            rdir = remote_dir.rstrip("/") + "/"
            cmd = ["rsync", "-az"]
            if wipe_source:
                cmd.append("--remove-source-files")
            cmd.extend(["--include=*.wav", "--include=*.json", "--exclude=*", f"{from_ssh}:{rdir}", f"{stage_dir}/"])
            res = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if res.returncode != 0:
                raise RuntimeError(f"rsync from {from_ssh}:{rdir} failed (rc={res.returncode}): {res.stderr.strip()}")
        else:
            assert from_dir is not None
            if from_dir.is_dir():
                for f in sorted(from_dir.iterdir()):
                    if f.is_file() and f.suffix.lower() in {".wav", ".json"}:
                        shutil.copy2(f, stage_dir / f.name)

        staged_wavs = sorted(p for p in stage_dir.iterdir() if p.is_file() and p.suffix.lower() == ".wav")
        if not staged_wavs:
            budget = enforce_archive_budget_bytes(archive_dir, int(max_mb * 1024 * 1024))
            return {
                "mode": "ingest",
                "pulled_clips": 0,
                "retained_clips": 0,
                "discarded_clips": 0,
                "archive_dir": str(archive_dir),
                "codec": codec,
                **budget,
            }

        report = classify_household_audio(
            staged_wavs,
            window_s=window_s,
            hop_s=hop_s,
            cache_dir=cache_dir,
            use_aesthetics=use_aesthetics,
            batch_size=batch_size,
        )

        jsonl_path = archive_dir / "triage.jsonl"
        retained = 0
        discarded = 0
        retained_bytes = 0
        class_counts: collections.Counter[str] = collections.Counter()

        with jsonl_path.open("a", encoding="utf-8") as jf:
            for item in report["files"]:
                src_wav = Path(item["file"])
                sidecar_src = src_wav.with_suffix(".json")
                sidecar_doc: dict[str, Any] = {}
                if sidecar_src.is_file():
                    try:
                        sidecar_doc = json.loads(sidecar_src.read_text(encoding="utf-8"))
                    except Exception:
                        sidecar_doc = {}

                primary = str(item["primary_class"])
                class_counts[primary] += 1
                is_hard_case = (
                    bool(item["false_wake_suspect"])
                    or bool(item["noise_overlap"])
                    or bool(sidecar_doc.get("is_false_wake"))
                )
                keep_audio = (keep_mode == "all") or (keep_mode == "hard-cases" and is_hard_case)
                archived_rel = None
                if keep_audio:
                    bucket_dir = archive_dir / primary
                    out_audio = _transcode_dev_clip(src_wav, bucket_dir / src_wav.stem, codec)
                    archived_rel = out_audio.relative_to(archive_dir).as_posix()
                    retained += 1
                    retained_bytes += out_audio.stat().st_size
                    if sidecar_doc:
                        out_meta = out_audio.with_suffix(".json")
                        out_meta.write_text(json.dumps(sidecar_doc, indent=2), encoding="utf-8")
                        retained_bytes += out_meta.stat().st_size
                else:
                    discarded += 1

                row = {
                    "ingested_at_utc": datetime.now(timezone.utc).isoformat(),
                    "name": src_wav.name,
                    "primary_class": primary,
                    "active_classes": item["active_classes"],
                    "likely_directed_speech": item["likely_directed_speech"],
                    "false_wake_suspect": item["false_wake_suspect"],
                    "noise_overlap": item["noise_overlap"],
                    "dsp": item["dsp"],
                    "aesthetics": item["aesthetics"],
                    "wake_sidecar": sidecar_doc or None,
                    "archived_audio": archived_rel,
                }
                jf.write(json.dumps(row, ensure_ascii=False) + "\n")

        if from_dir is not None and wipe_source and from_dir.is_dir():
            for src_wav in staged_wavs:
                orig = from_dir / src_wav.name
                orig.unlink(missing_ok=True)
                orig.with_suffix(".json").unlink(missing_ok=True)

        budget = enforce_archive_budget_bytes(archive_dir, int(max_mb * 1024 * 1024))
        return {
            "mode": "ingest",
            "pulled_clips": len(staged_wavs),
            "retained_clips": retained,
            "discarded_clips": discarded,
            "retained_bytes_this_run": retained_bytes,
            "class_histogram": dict(class_counts.most_common()),
            "archive_dir": str(archive_dir),
            "triage_log": str(jsonl_path),
            "codec": codec,
            "keep_mode": keep_mode,
            "max_mb": max_mb,
            **budget,
        }


# ---------------------------------------------------------------------------
# Subcommand 3: `--self-test` (Offline Negative-Control Falsification)
# ---------------------------------------------------------------------------


def _synth_pcm16(samples_f: list[float]) -> bytes:
    ints = [max(-32767, min(32767, int(round(x * 32767.0)))) for x in samples_f]
    return struct.pack(f"<{len(ints)}h", *ints)


def run_self_test() -> dict[str, Any]:
    """Deterministic offline negative-control suite proving every Layer 1 & triage gate fails loudly."""
    t0 = time.perf_counter()
    sr = 16000
    n = int(sr * 2.5)
    rng = random.Random(42)
    checks: list[dict[str, Any]] = []

    def _fade(vals: list[float], fade_out_s: float = 0.75, power: float = 2.5) -> list[float]:
        out = list(vals)
        fi = int(sr * 0.03)
        fo = int(sr * fade_out_s)
        for i in range(min(fi, len(out))):
            out[i] *= (i / fi) ** 3
        for i in range(min(fo, len(out))):
            t = i / max(fo, 1)
            out[len(out) - 1 - i] *= math.sin(0.5 * math.pi * t) ** power
        return out

    # 1. Negative control: pure white noise must fail broadband_noise_hiss on non-ambient pack
    white = _fade([rng.uniform(-0.35, 0.35) for _ in range(n)])
    st_white = analyze_pcm16_dsp(_synth_pcm16(white), sample_rate=sr, enforce_pack_bounds=True, pack_id="spaceship")
    checks.append(
        {
            "id": "neg_white_noise_rejected_on_spaceship",
            "passed": (not st_white["dsp_ok"]) and any("broadband_noise_hiss" in x for x in st_white["dsp_issues"]),
            "details": f"sfm={st_white['spectral_flatness_med']}, issues={st_white['dsp_issues']}",
        }
    )

    # 2. Control: same broadband noise MUST be allowed on `rain` (ambient exempt)
    st_rain = analyze_pcm16_dsp(_synth_pcm16(white), sample_rate=sr, enforce_pack_bounds=True, pack_id="rain")
    checks.append(
        {
            "id": "pos_broadband_allowed_on_rain",
            "passed": st_rain["dsp_ok"],
            "details": f"sfm={st_rain['spectral_flatness_med']}, issues={st_rain['dsp_issues']}",
        }
    )

    # 3. Negative control: 55 Hz sub-bass drone must fail speaker_band_ratio on non-exempt pack
    sub55 = _fade([0.35 * math.sin(2.0 * math.pi * 55.0 * i / sr) for i in range(n)])
    st_sub = analyze_pcm16_dsp(_synth_pcm16(sub55), sample_rate=sr, enforce_pack_bounds=True, pack_id="spaceship")
    checks.append(
        {
            "id": "neg_55hz_subbass_rejected",
            "passed": (not st_sub["dsp_ok"]) and any("sub_bass_inaudible_on_small_speaker" in x for x in st_sub["dsp_issues"]),
            "details": f"spk_ratio={st_sub['speaker_band_ratio']}, issues={st_sub['dsp_issues']}",
        }
    )

    # 4. Positive control: clean dynamic 600 Hz + 1200 Hz harmonic chirp passes Layer 1 DSP
    clean = _fade(
        [
            (0.3 + 0.2 * math.sin(2.0 * math.pi * 2.5 * i / sr))
            * (0.6 * math.sin(2.0 * math.pi * 600.0 * i / sr) + 0.4 * math.sin(2.0 * math.pi * 1200.0 * i / sr))
            for i in range(n)
        ]
    )
    st_clean = analyze_pcm16_dsp(_synth_pcm16(clean), sample_rate=sr, enforce_pack_bounds=True, pack_id="duck")
    checks.append(
        {
            "id": "pos_clean_midband_passes",
            "passed": st_clean["dsp_ok"] and st_clean["speaker_band_ratio"] > 0.90,
            "details": f"spk_ratio={st_clean['speaker_band_ratio']}, issues={st_clean['dsp_issues']}",
        }
    )

    # 5. Negative control: start click rejected
    click = [0.5 if i < 16 else 0.25 * math.sin(2.0 * math.pi * 500.0 * i / sr) for i in range(n)]
    st_click = analyze_pcm16_dsp(_synth_pcm16(click), sample_rate=sr, enforce_pack_bounds=True, pack_id="duck")
    checks.append(
        {
            "id": "neg_start_click_rejected",
            "passed": (not st_click["dsp_ok"]) and any("start_click" in x for x in st_click["dsp_issues"]),
            "details": f"first_2ms_peak={st_click['first_2ms_peak']}",
        }
    )

    # 6. Negative control: hard clipping rejected
    clipped = _fade([1.0 if (i // 10) % 2 == 0 else -1.0 for i in range(n)])
    st_clip = analyze_pcm16_dsp(_synth_pcm16(clipped), sample_rate=sr, enforce_pack_bounds=True, pack_id="duck")
    checks.append(
        {
            "id": "neg_hard_clipping_rejected",
            "passed": (not st_clip["dsp_ok"]) and any("hard_clipping" in x for x in st_clip["dsp_issues"]),
            "details": f"peak={st_clip['peak']}",
        }
    )

    # 7. Household triage: baby cry vs adult speech vs overlapping kitchen blender
    baby_t = classify_household_scores(
        aggregate_audioset_groups({"Baby cry, infant cry": 0.62, "Speech": 0.08}),
        {"baby_vocal": 0.30, "adult_speech": 0.05},
        rms_dbfs=-18.0,
    )
    speech_t = classify_household_scores(
        aggregate_audioset_groups({"Speech": 0.85, "Male speech, man speaking": 0.35}),
        {"adult_speech": 0.25, "baby_vocal": 0.02},
        rms_dbfs=-18.0,
    )
    overlap_t = classify_household_scores(
        aggregate_audioset_groups({"Speech": 0.72, "Blender": 0.55, "Water tap, faucet": 0.35}),
        {"adult_speech": 0.22, "kitchen_appliance": 0.28},
        rms_dbfs=-16.0,
    )
    checks.append(
        {
            "id": "household_baby_vs_speech_vs_kitchen_overlap",
            "passed": (
                baby_t["primary_class"] == "baby_vocal"
                and baby_t["false_wake_suspect"]
                and (not baby_t["likely_directed_speech"])
                and speech_t["primary_class"] == "adult_speech"
                and speech_t["likely_directed_speech"]
                and (not speech_t["false_wake_suspect"])
                and overlap_t["likely_directed_speech"]
                and overlap_t["noise_overlap"]
            ),
            "details": f"baby={baby_t['primary_class']}, speech={speech_t['primary_class']}, overlap={overlap_t['noise_overlap']}",
        }
    )

    # 8. Cohen's kappa calibration math + degenerate single-class rejection
    good_k = compute_cohen_kappa(
        [{"human_pass": True, "judge_pass": True}] * 10 + [{"human_pass": False, "judge_pass": False}] * 10
    )
    bad_k = compute_cohen_kappa(
        [{"human_pass": True, "judge_pass": True}] * 5
        + [{"human_pass": False, "judge_pass": True}] * 5
    )
    checks.append(
        {
            "id": "calibration_kappa_and_degenerate_rejection",
            "passed": good_k["passed"] and good_k["cohen_kappa"] == 1.0 and (not bad_k["passed"]),
            "details": f"good_k={good_k['cohen_kappa']}, bad_k={bad_k['cohen_kappa']}",
        }
    )

    # 9. Storage-bounded archive pruner strictly enforces byte ceiling
    with tempfile.TemporaryDirectory(prefix="quack-archive-budget-") as td:
        ad = Path(td)
        (ad / "baby_vocal").mkdir()
        for i in range(4):
            fp = ad / "baby_vocal" / f"20261210-10000{i}-dead_air-hey_quack.flac"
            fp.write_bytes(b"\x00" * 4096)
            os.utime(fp, (1_700_000_000 + i * 10, 1_700_000_000 + i * 10))
        res_b = enforce_archive_budget_bytes(ad, max_bytes=9000)
        left = sorted(p.name for p in (ad / "baby_vocal").glob("*.flac"))
        checks.append(
            {
                "id": "archive_budget_enforces_max_bytes_oldest_first",
                "passed": res_b["pruned_files"] == 2
                and res_b["remaining_bytes"] == 8192
                and left == ["20261210-100002-dead_air-hey_quack.flac", "20261210-100003-dead_air-hey_quack.flac"],
                "details": f"pruned={res_b['pruned_files']}, remaining_bytes={res_b['remaining_bytes']}, left={left}",
            }
        )

    # 10. Unified duration bounds: <1950 ms and >5500 ms rejected; 4.8 s natural clip passes
    short_tone = _fade([0.3 * math.sin(2.0 * math.pi * 600.0 * i / sr) for i in range(int(sr * 1.2))], fade_out_s=0.35)
    st_short = analyze_pcm16_dsp(_synth_pcm16(short_tone), sample_rate=sr, enforce_pack_bounds=True, pack_id="triangle")
    ok_long_tone = _fade([0.3 * math.sin(2.0 * math.pi * 600.0 * i / sr) for i in range(int(sr * 4.8))], fade_out_s=0.78, power=2.5)
    st_ok_long = analyze_pcm16_dsp(_synth_pcm16(ok_long_tone), sample_rate=sr, enforce_pack_bounds=True, pack_id="piano")
    over_long_tone = _fade([0.3 * math.sin(2.0 * math.pi * 600.0 * i / sr) for i in range(int(sr * 5.8))], fade_out_s=0.78, power=2.5)
    st_over_long = analyze_pcm16_dsp(_synth_pcm16(over_long_tone), sample_rate=sr, enforce_pack_bounds=True, pack_id="piano")
    checks.append(
        {
            "id": "neg_non_unified_durations_rejected",
            "passed": (not st_short["dsp_ok"])
            and any("duration_out_of_bounds" in x for x in st_short["dsp_issues"])
            and st_ok_long["dsp_ok"]
            and (not st_over_long["dsp_ok"])
            and any("duration_out_of_bounds" in x for x in st_over_long["dsp_issues"]),
            "details": f"short={st_short['dsp_issues']}, ok_4800={st_ok_long['dsp_ok']}, over={st_over_long['dsp_issues']}",
        }
    )

    # 11. Pre-fade cutoff detector catches cow/guitar/drums/dog abrupt chops even behind 420 ms fade,
    #     while passing natural quiet-tail endings (dog/take_3) and smooth 780 ms musical fades.
    raw_36 = [0.3 * math.sin(2.0 * math.pi * 660.0 * i / sr) for i in range(int(sr * 3.6))]
    st_abrupt_60 = analyze_pcm16_dsp(
        _synth_pcm16(_fade(raw_36, fade_out_s=0.06, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="violin"
    )
    # Guitar/take_2 & drums/take_1 pattern: continuous sound chopped at 3.6 s behind 420 ms Hann fade
    st_guitar_chop = analyze_pcm16_dsp(
        _synth_pcm16(_fade(raw_36, fade_out_s=0.42, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="guitar"
    )
    # Drums/take_1 pattern: strong beat burst at -600..-400 ms followed by 420 ms Hann fade
    drums_raw = [
        (0.45 if (i % int(sr * 0.50)) < int(sr * 0.22) else 0.14) * math.sin(2.0 * math.pi * 320.0 * i / sr)
        for i in range(int(sr * 3.6))
    ]
    st_drums_chop = analyze_pcm16_dsp(
        _synth_pcm16(_fade(drums_raw, fade_out_s=0.42, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="drums"
    )
    # Cow/take_1 pattern: 2.62 s moo with brief dip at -600..-400 ms (prefade < 0.70) then rising end with 20 ms quiet tail
    cow_raw = [
        (0.45 if i < int(sr * 1.70) else (0.14 if i < int(sr * 2.22) else 0.25))
        * math.sin(2.0 * math.pi * 280.0 * i / sr)
        for i in range(int(sr * 2.62))
    ]
    st_cow_chop = analyze_pcm16_dsp(
        _synth_pcm16(_fade(cow_raw, fade_out_s=0.06, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="cow"
    )
    # Dog/take_1 pattern: quiet gap then late bark spike in -500..-200 ms chopped behind 420 ms fade
    dog_chop_raw = [0.004 * math.sin(2.0 * math.pi * 400.0 * i / sr) for _ in range(int(sr * 3.8))]
    for start_s, end_s in ((0.2, 0.65), (1.1, 1.55), (2.0, 2.45), (3.30, 3.72)):
        for i in range(int(sr * start_s), min(len(dog_chop_raw), int(sr * end_s))):
            dog_chop_raw[i] = 0.45 * math.sin(2.0 * math.pi * 520.0 * i / sr)
    st_dog_chop = analyze_pcm16_dsp(
        _synth_pcm16(_fade(dog_chop_raw, fade_out_s=0.42, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="dog"
    )
    # Positive control 1: Dog/take_3 natural ending with 420 ms quiet tail after final bark
    dog_nat_raw = [0.002 * math.sin(2.0 * math.pi * 400.0 * i / sr) for _ in range(int(sr * 3.05))]
    for start_s, end_s in ((0.15, 0.65), (1.05, 1.55), (2.10, 2.60)):
        for i in range(int(sr * start_s), min(len(dog_nat_raw), int(sr * end_s))):
            dog_nat_raw[i] = 0.45 * math.sin(2.0 * math.pi * 520.0 * i / sr)
    st_dog_nat = analyze_pcm16_dsp(
        _synth_pcm16(_fade(dog_nat_raw, fade_out_s=0.14, power=2.0)), sample_rate=sr, enforce_pack_bounds=True, pack_id="dog"
    )
    # Positive control 2: Continuous musical phrase with smooth 780 ms cos^2.5 fade at 5.0 s
    raw_50 = [0.3 * math.sin(2.0 * math.pi * 660.0 * i / sr) for i in range(int(sr * 5.0))]
    st_smooth_long = analyze_pcm16_dsp(
        _synth_pcm16(_fade(raw_50, fade_out_s=0.78, power=2.5)), sample_rate=sr, enforce_pack_bounds=True, pack_id="guitar"
    )
    # Negative control 5 (regression): 2.0 s clip with 1.2 s steady + 0.7 s silence + 0.1 s hard-cut burst at EOF
    short_eof_burst = [
        (0.35 if (i < int(sr * 1.20) or i >= int(sr * 1.90)) else 0.0) * math.sin(2.0 * math.pi * 520.0 * i / sr)
        for i in range(int(sr * 2.00))
    ]
    st_short_eof_burst = analyze_pcm16_dsp(
        _synth_pcm16(_fade(short_eof_burst, fade_out_s=0.0, power=2.0)),
        sample_rate=sr,
        enforce_pack_bounds=True,
        pack_id="dog",
    )
    # Positive control 3 + Negative control 6: steady rain with smooth 420 ms fade passes; hard-cut rain fails
    rain_rng = random.Random(42)
    rain_36 = [0.22 * rain_rng.uniform(-1.0, 1.0) for _ in range(int(sr * 3.6))]
    st_rain_smooth = analyze_pcm16_dsp(
        _synth_pcm16(_fade(rain_36, fade_out_s=0.42, power=2.0)),
        sample_rate=sr,
        enforce_pack_bounds=True,
        pack_id="rain",
    )
    st_rain_chop = analyze_pcm16_dsp(
        _synth_pcm16(_fade(rain_36, fade_out_s=0.0, power=2.0)),
        sample_rate=sr,
        enforce_pack_bounds=True,
        pack_id="rain",
    )
    # Negative control 7: steady rain cliff + 80 ms silence + 20 ms full-level restart burst + 100 ms silence
    rain_restart = list(rain_36[: int(sr * 3.40)])
    rain_restart.extend([0.0] * int(sr * 0.08))
    rain_restart.extend(rain_36[int(sr * 3.48) : int(sr * 3.50)])
    rain_restart.extend([0.0] * int(sr * 0.10))
    st_rain_restart = analyze_pcm16_dsp(
        _synth_pcm16(_fade(rain_restart, fade_out_s=0.0, power=2.0)),
        sample_rate=sr,
        enforce_pack_bounds=True,
        pack_id="rain",
    )
    checks.append(
        {
            "id": "abrupt_prefade_cut_rejects_chops_and_passes_natural_and_long_fades",
            "passed": (not st_abrupt_60["dsp_ok"])
            and any("abrupt_ending_cut" in x for x in st_abrupt_60["dsp_issues"])
            and (not st_guitar_chop["dsp_ok"])
            and any("abrupt_prefade_cut" in x for x in st_guitar_chop["dsp_issues"])
            and (not st_drums_chop["dsp_ok"])
            and any("abrupt_prefade_cut" in x for x in st_drums_chop["dsp_issues"])
            and (not st_cow_chop["dsp_ok"])
            and any("abrupt_prefade_cut" in x for x in st_cow_chop["dsp_issues"])
            and (not st_dog_chop["dsp_ok"])
            and any("abrupt_prefade_cut" in x for x in st_dog_chop["dsp_issues"])
            and (not st_short_eof_burst["dsp_ok"])
            and any("abrupt_ending_cut" in x for x in st_short_eof_burst["dsp_issues"])
            and st_short_eof_burst["late_spike_ratio"] >= 1.20
            and st_dog_nat["dsp_ok"]
            and st_smooth_long["dsp_ok"]
            and st_rain_smooth["dsp_ok"]
            and (not st_rain_chop["dsp_ok"])
            and (not st_rain_restart["dsp_ok"])
            and any("abrupt_prefade_cut" in x for x in st_rain_restart["dsp_issues"]),
            "details": (
                f"guitar_pf={st_guitar_chop['prefade_ratio']}/qt={st_guitar_chop['quiet_tail_ms']}, "
                f"drums_lpk={st_drums_chop['late_spike_ratio']}/qt={st_drums_chop['quiet_tail_ms']}, "
                f"cow_r42={st_cow_chop['end_400_200_ratio']}/r20={st_cow_chop['end_200_ratio']}/qt={st_cow_chop['quiet_tail_ms']}, "
                f"dog_chop_lpk={st_dog_chop['late_spike_ratio']}/qt={st_dog_chop['quiet_tail_ms']}, "
                f"short_eof_end180={st_short_eof_burst['end_180ms_ratio']}/lpk={st_short_eof_burst['late_spike_ratio']}, "
                f"dog_nat_ok={st_dog_nat['dsp_ok']}/qt={st_dog_nat['quiet_tail_ms']}, "
                f"smooth_long_ok={st_smooth_long['dsp_ok']}/pf={st_smooth_long['prefade_ratio']}/qt={st_smooth_long['quiet_tail_ms']}, "
                f"rain_smooth_ok={st_rain_smooth['dsp_ok']}, rain_chop_ok={st_rain_chop['dsp_ok']}, rain_restart_ok={st_rain_restart['dsp_ok']}"
            ),
        }
    )

    # 12. Cross-domain AST + CLAP semantic contradictions catch robot=chainsaw & beluga=cow
    rej_robot, _ = evaluate_semantic_rules(
        cid="robot",
        cat_entry={"category": "fantasy", "tags": ["mythical"]},
        ast={"groups": {}, "top_tags": [{"label": "Chainsaw", "prob": 0.45}, {"label": "Power tool", "prob": 0.08}]},
        target_sim=0.27,
        target_rank=20,
        catalog_size=287,
        best_match_id="blender",
        best_match_sim=0.41,
        best_match_category="everyday",
        best_foil="foil_explosion_clip",
        best_foil_sim=0.09,
        foil_margin=0.18,
    )
    rej_beluga, _ = evaluate_semantic_rules(
        cid="beluga_whale",
        cat_entry={"category": "animals", "tags": ["ocean"]},
        ast={"groups": {}, "top_tags": [{"label": "Cattle, bovinae", "prob": 0.91}, {"label": "Moo", "prob": 0.89}]},
        target_sim=0.40,
        target_rank=56,
        catalog_size=287,
        best_match_id="dinosaur",
        best_match_sim=0.52,
        best_match_category="fantasy",
        best_foil="foil_speech",
        best_foil_sim=0.10,
        foil_margin=0.30,
    )
    checks.append(
        {
            "id": "neg_cross_domain_ast_and_clap_catch_robot_chainsaw_and_beluga_moo",
            "passed": any("audioset_power_tool_mismatch" in r for r in rej_robot)
            and any("clap_cross_category_mismatch" in r for r in rej_robot)
            and any("audioset_bovine_mismatch" in r for r in rej_beluga),
            "details": f"robot={rej_robot}, beluga={rej_beluga}",
        }
    )

    passed = sum(1 for c in checks if c["passed"])
    return {
        "mode": "self-test",
        "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
        "total": len(checks),
        "passed": passed,
        "failed": len(checks) - passed,
        "checks": checks,
    }


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Local 0 dB acoustic judge for Quack Sound Packs and household/wake audio."
    )
    ap.add_argument("--self-test", action="store_true", help="Run offline deterministic negative-control self-test")
    ap.add_argument("--json", action="store_true", help="Print JSON summary to stdout")
    sub = ap.add_subparsers(dest="cmd")

    p_packs = sub.add_parser("packs", help="Audit Sound Pack library with 4 local 0 dB layers")
    p_packs.add_argument("--packs-dir", type=Path, default=DEFAULT_PACKS_DIR)
    p_packs.add_argument("--catalog", type=Path, default=DEFAULT_CATALOG_PATH)
    p_packs.add_argument("--only", nargs="*", default=None, help="Audit only specific canonical IDs")
    p_packs.add_argument("--out", type=Path, default=None, help="Write full JSON report to this path")
    p_packs.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE_DIR)
    p_packs.add_argument("--no-aesthetics", action="store_true", help="Skip Meta Audiobox Aesthetics layer")
    p_packs.add_argument("--batch-size", type=int, default=16)
    p_packs.add_argument("--near-dup-threshold", type=float, default=0.92)
    p_packs.add_argument("--json", action="store_true", help="Print JSON summary to stdout")

    p_cls = sub.add_parser("classify", help="Classify real conversation / wake / household audio at 0 dB")
    p_cls.add_argument("paths", nargs="+", type=Path, help="Audio files or directories to classify")
    p_cls.add_argument("--window-s", type=float, default=3.0)
    p_cls.add_argument("--hop-s", type=float, default=1.5)
    p_cls.add_argument("--out", type=Path, default=None)
    p_cls.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE_DIR)
    p_cls.add_argument("--no-aesthetics", action="store_true")
    p_cls.add_argument("--batch-size", type=int, default=16)
    p_cls.add_argument("--json", action="store_true")

    p_cal = sub.add_parser("calibrate", help="Compute Cohen's kappa against a human-labeled gold set")
    p_cal.add_argument("--gold", type=Path, required=True, help="JSON list of {pack_id, file, human_pass}")
    p_cal.add_argument("--report", type=Path, required=True, help="JSON report produced by `packs`")
    p_cal.add_argument("--min-kappa", type=float, default=0.80)
    p_cal.add_argument("--json", action="store_true")

    p_ing = sub.add_parser(
        "ingest",
        help="Dev-only local pull from device /run/quack/dev-wake (or dir) -> 0 dB classify -> FLAC/Opus compact -> budget prune",
    )
    p_ing.add_argument("--from-ssh", type=str, default=None, help="SSH target (e.g. root@192.0.2.10) to pull from")
    p_ing.add_argument("--remote-dir", type=str, default="/run/quack/dev-wake", help="Remote tmpfs capture dir")
    p_ing.add_argument("--from-dir", type=Path, default=None, help="Local directory of captured WAVs to ingest")
    p_ing.add_argument("--archive-dir", type=Path, default=DEFAULT_DEV_WAKE_ARCHIVE_DIR)
    p_ing.add_argument("--codec", choices=("flac", "opus"), default="flac")
    p_ing.add_argument("--keep-mode", choices=("hard-cases", "all", "telemetry-only"), default="hard-cases")
    p_ing.add_argument("--max-mb", type=float, default=50.0, help="Hard byte ceiling in MiB for archive_dir")
    p_ing.add_argument("--no-wipe-source", action="store_true", help="Keep source clips after ingest")
    p_ing.add_argument("--window-s", type=float, default=3.0)
    p_ing.add_argument("--hop-s", type=float, default=1.5)
    p_ing.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE_DIR)
    p_ing.add_argument("--no-aesthetics", action="store_true")
    p_ing.add_argument("--batch-size", type=int, default=16)
    p_ing.add_argument("--json", action="store_true")

    args = ap.parse_args()

    if args.self_test:
        res = run_self_test()
        if args.json:
            print(json.dumps(res, indent=2))
        else:
            for c in res["checks"]:
                tag = "PASS" if c["passed"] else "FAIL"
                print(f"[{tag}] {c['id']}: {c['details']}")
            print(f"\nquack-audio-judge self-test: {res['passed']}/{res['total']} passed ({res['duration_ms']} ms)")
        return 0 if res["failed"] == 0 else 1

    if args.cmd == "packs":
        report = audit_sound_packs(
            args.packs_dir,
            args.catalog,
            only_ids=args.only,
            cache_dir=args.cache_dir,
            use_aesthetics=not args.no_aesthetics,
            batch_size=args.batch_size,
            near_dup_threshold=args.near_dup_threshold,
        )
        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
        summary = {
            k: report[k]
            for k in (
                "mode",
                "device",
                "elapsed_s",
                "packs_audited",
                "takes_audited",
                "pack_summary",
                "take_summary",
                "reject_reason_histogram",
            )
        }
        summary["cross_pack_exact_dup_groups"] = len(report["cross_pack_exact_duplicate_groups"])
        summary["cross_pack_near_dup_pairs"] = len(report["cross_pack_near_duplicate_pairs"])
        if args.out is not None:
            summary["report"] = str(args.out)
        if getattr(args, "json", False):
            print(json.dumps(summary, indent=2))
        else:
            print(
                f"Audited {report['packs_audited']} packs ({report['takes_audited']} takes) "
                f"in {report['elapsed_s']}s on {report['device']}: "
                f"pass={report['take_summary']['pass']} warn={report['take_summary']['warn']} "
                f"reject={report['take_summary']['reject']} "
                f"exact_cross_dups={len(report['cross_pack_exact_duplicate_groups'])} "
                f"near_cross_dups={len(report['cross_pack_near_duplicate_pairs'])}"
            )
            for p in report["packs"]:
                bad = [t for t in p["takes"] if t["verdict"] != "pass"]
                if bad:
                    print(f"  {p['canonical_id']}: " + "; ".join(f"{t['file']}[{t['verdict']}]: {t['issues'][:2]}" for t in bad))
        return 0 if report["take_summary"].get("reject", 0) == 0 else 1

    if args.cmd == "classify":
        report = classify_household_audio(
            args.paths,
            window_s=args.window_s,
            hop_s=args.hop_s,
            cache_dir=args.cache_dir,
            use_aesthetics=not args.no_aesthetics,
            batch_size=args.batch_size,
        )
        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
        if getattr(args, "json", False):
            print(json.dumps(report, indent=2, ensure_ascii=False))
        else:
            for item in report["files"]:
                flag = "SPEECH" if item["likely_directed_speech"] else "NON-SPEECH"
                ov = " +OVERLAP" if item["noise_overlap"] else ""
                print(
                    f"[{flag}{ov}] {item['name']:36s} -> {item['primary_class']:20s} "
                    f"| {item['triage_reason']}"
                )
        return 0

    if args.cmd == "calibrate":
        gold = json.loads(args.gold.read_text(encoding="utf-8"))
        rep = json.loads(args.report.read_text(encoding="utf-8"))
        lookup: dict[tuple[str, str], dict[str, Any]] = {}
        for p in rep.get("packs", []):
            cid = p["canonical_id"]
            for t in p.get("takes", []):
                lookup[(cid, t["file"])] = t
        paired: list[dict[str, Any]] = []
        missing_refs: list[str] = []
        for g in gold:
            key = (g["pack_id"], g["file"])
            t = lookup.get(key)
            if t is None:
                missing_refs.append(f"{key[0]}/{key[1]}")
                continue
            paired.append(
                {
                    "ref": f"{key[0]}/{key[1]}",
                    "human_pass": bool(g["human_pass"]),
                    "judge_pass": t["verdict"] == "pass",
                    "verdict": t["verdict"],
                    "issues": t.get("issues", []),
                }
            )
        if missing_refs:
            print(f"ERROR: gold items missing from report: {missing_refs}", file=sys.stderr)
            return 2
        cal = compute_cohen_kappa(paired, min_kappa=args.min_kappa)
        cal["disagreements"] = [r for r in paired if r["human_pass"] != r["judge_pass"]]
        print(json.dumps(cal, indent=2))
        return 0 if cal["passed"] else 1

    if args.cmd == "ingest":
        res = ingest_dev_wake_clips(
            from_ssh=args.from_ssh,
            remote_dir=args.remote_dir,
            from_dir=args.from_dir,
            archive_dir=args.archive_dir,
            codec=args.codec,
            keep_mode=args.keep_mode,
            max_mb=args.max_mb,
            wipe_source=not args.no_wipe_source,
            window_s=args.window_s,
            hop_s=args.hop_s,
            cache_dir=args.cache_dir,
            use_aesthetics=not args.no_aesthetics,
            batch_size=args.batch_size,
        )
        print(json.dumps(res, indent=2))
        return 0

    ap.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
