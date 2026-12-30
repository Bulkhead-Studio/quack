#!/usr/bin/env -S uv run --script
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["numpy==2.3.5", "scipy==1.16.3", "soundfile==0.13.1", "pyarrow==27.0.0", "onnx==1.20.0", "onnxruntime==1.23.2", "piper-tts==1.9.2", "pyroomacoustics==0.9.0"]
# ///
"""Train "Hey Quack" (`hey_quack.qwake`) on 900+ open-licensed speakers, many ways to say it and 260 rooms.

WHY: the first model knew five native English voices in one synthetic room. On real household calls it cleared
its limit by half of what those five voices did, and used non-commercial voices. This recipe uses exclusively
open-licensed voices (CC0 / Public Domain / CC BY 4.0) and open-licensed background sound (FLEURS, LibriSpeech,
MUSAN FreeSound/SoundBible/RFM — Public Domain / CC BY 3.0 / CC BY 4.0).

    train_hey_quack.py --work DIR [--jobs 4]     every open-licensed training stage (macOS or Linux)
    train_hey_quack.py --work DIR --test-voices CACHE     optional external eval speakers for quack-wake-bench.py

Stages: fetch (pinned by hey_quack.sources.json), speech, sound, rooms, windows, fit. Silent: files only.
Cross-platform (Linux and macOS, zero Apple voices); needs about 15 GB of disk and ~25 minutes.
INVARIANT: the model sees exactly what a display computes: the last 1.2 s of sound, one look per run.
INVARIANT: `optional_eval_voices` are never downloaded or used during training, validation splits never reach
the fit, `limit` sound does nothing but set the limit, and nothing here looks at quack-wake-bench.py's cache.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import random
import struct
import subprocess
import sys
import wave
from concurrent.futures import ProcessPoolExecutor
from math import gcd
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
SOURCES = json.loads((HERE / "hey_quack.sources.json").read_text())
SR, LOOK, DIMS = 16_000, 19_200, 3_840
LIMIT = 0.5429228378295898  # The limit and score scale of the first model: other rules count in them.
PARTS, SOUND_PARTS = 12, 3  # Fixed, so a run can stop and go on with another number of --jobs.
CALLS, LOOKALIKES = {"train": 3400, "val": 400, "test": 420}, {"train": 2000, "val": 400, "test": 300}

# --- What people say -----------------------------------------------------------------------------

REQUESTS = ["play some music", "what's the weather today", "what time is it", "set a timer for ten minutes", "stop", "turn on the lights", "play the duck song", "make a cow sound", "who are you", "how are you today", "tell me a story", "what does a lion say", "call mom", "show me the photos", "turn it off", "can you hear me", "good morning", "louder please", "next song", "where is the cat", "what is two plus two", "I want a story", "play a lullaby", "turn off the kitchen light", "how do you say hello in Russian", "sing a song", "let's play a game", "what's this", "pause", "open the camera"]
BEFORE = ["Okay.", "Um,", "No.", "Wait,", "Come on.", "One second.", "Look.", "So,", "Mommy,", "Yes."]
WORDS = ["Hey Jack", "Hey Zack", "Hey Mac", "Hey Rick", "Hey Nick", "Hey Mark", "Hey back", "Hey pack", "Hey what", "Hey black", "Hey crack", "Hey duck", "Hey quick", "Hey quit", "Hey Quinn", "Hey Craig", "Hey Greg", "Hey clock", "Hey there", "Hey you", "Hey that", "Hey Dad", "Hey Mom", "Hey kid", "Hey cat", "Hey Kate", "Hey Google", "Hey Siri", "Hey", "Quack", "Quack quack", "Quack, quack, quack", "Say quack", "A quack", "The quack", "Day back", "Way back", "Pay back", "Stay back", "Play back", "Play that", "Okay", "Okay back", "Great", "Break", "Snack", "Hey, wait", "Hey, quiet", "Hey, come here", "Hey, crackers", "They pack", "Make a pack", "They went back"]
LINES = ["Hey, can you pass me the salt?", "Hey, what are you doing?", "Hey, come back here right now.", "Hey, quit it, that hurts.", "Hey, that's mine, give it back.", "They went back to the car.", "I need to pack a snack for school.", "The clock on the wall is black.", "It's a quarter past eight.", "Mother duck said quack, quack, quack, quack.", "But only four little ducks came back.", "Five little ducks went out one day, over the hill and far away.", "With a quack quack here and a quack quack there, here a quack, there a quack, everywhere a quack quack.", "Old MacDonald had a farm, and on that farm he had a duck.", "The duck says quack and the cow says moo.", "What does the duck say? The duck says quack.", "Hey, the crackers are on the table.", "Today we can walk back.", "I'd say quite a lot.", "Hey, kwick, close the door!", "You have to crack the egg first.", "Hey guys, dinner is ready.", "Wait, go back, I missed it.", "Did you pay back the money?", "Is it okay if I take that?", "Hey buddy, brush your teeth.", "Hey, look at that aquarium.", "The baby quacked like a duck.", "He is a quack doctor.", "Hey, where's my backpack?", "Day after day they came back.", "It may crack if you drop it."]
RUSSIAN_CALLS = ["Хей, Квак", "Хей квак", "Хэй, Квак", "Эй, Квак", "Хей Квэк", "Хей Куак"]
RUSSIAN_CLOSE = ["Квак", "Ква-ква", "Эй", "Хей", "Эй, как", "Эй, так", "Эй, брат", "Хей, вот так", "Привет", "Привет, как дела", "Эй, кто там", "Эй, квас", "Да как так", "Ей как раз", "Ну и как", "Лягушка говорит ква-ква", "Утка говорит кря-кря", "Эй, куда ты", "Скажи ему так", "Дай как есть", "Они пошли назад", "Мне так не надо", "Хей, рак", "Хей, ках", "Хей, ма", "Эй, кват", "Эй, хак", "Хей, хаке", "Хей, тэкэф", "Хей, катан", "Хей, бэк", "Хей, лак", "Эй, таак", "Хей, кэт", "Хей, кэк", "Кват", "Хак", "Ках"]


def native_or_accented(r: random.Random) -> str:
    """The phrase in English voices, in phonemes: 42% textbook, the rest as people from elsewhere say it."""
    if r.random() < 0.42:
        return "hˈeɪ kwˈæk"
    pick = lambda options: r.choices([o for o, _ in options], [w for _, w in options])[0]  # noqa: E731
    hey = pick([("h", 92), ("", 8)]) + r.choice(["ˈ", "ˈ", ""]) + pick([("eɪ", 52), ("e", 16), ("ɛ", 10), ("ej", 10), ("eː", 6), ("ɛɪ", 6)])
    quack = pick([("kw", 82), ("kv", 12), ("kʰw", 6)]) + r.choice(["ˈ", "ˈ", "ˌ"]) + pick([("æ", 50), ("a", 24), ("ɛ", 10), ("ɑ", 8), ("æː", 4), ("ʌ", 4)]) + "k"
    return hey + r.choice([" ", " ", " ", "", " , "]) + quack


# --- Speech --------------------------------------------------------------------------------------


def to_16k(x: np.ndarray, rate: float) -> np.ndarray:
    from scipy.signal import resample_poly

    rate = 50 * round(rate / 50)  # Odd ratios need filters of half a million taps.
    g = gcd(SR, rate)
    return resample_poly(x, SR // g, rate // g).astype(np.float32)


def speech(work: Path, split: str, kind: str, part: int) -> None:
    """Clips with the exact place of the call: [voice][speaker] says the phrase or something close to it."""
    out = work / f"speech_{split}_{kind}_{part}"
    if out.with_suffix(".json").exists():
        return
    import onnxruntime as ort
    from piper_tts import PiperVoice
    from piper_tts.config import PiperConfig, SynthesisConfig

    count = (CALLS if kind == "call" else LOOKALIKES)[split]
    voice_table = SOURCES["optional_eval_voices"] if split == "test" else SOURCES["voices"]
    voices = {n: v for n, v in voice_table.items() if split in v["speakers"]}
    choose = lambda i: random.Random(f"{split}{kind}{i}")  # noqa: E731
    names, weights = list(voices), [v["weight"] for v in voices.values()]
    jobs = sorted((choose(i).choices(names, weights)[0], i) for i in range(count))
    jobs = jobs[part * count // PARTS : (part + 1) * count // PARTS]
    clips, notes, voice, loaded = [], [], None, None
    for name, i in jobs:  # Sorted, so one voice is in memory at a time.
        if name != loaded:
            options = ort.SessionOptions()
            options.intra_op_num_threads, options.enable_cpu_mem_arena = 1, False
            session = ort.InferenceSession(str(work / f"{name}.aligned.onnx"), options, providers=["CPUExecutionProvider"])
            settings = PiperConfig.from_dict(json.loads((work / f"{name}.onnx.json").read_text()))
            voice, loaded = PiperVoice(session=session, config=settings), name
        r, cfg = choose(i), voice.config
        r.random()
        first, last = voices[name]["speakers"][split]
        small_head = r.random() < 0.38  # Played faster, pitch and formants rise together, like a child's.
        pitch = r.uniform(1.14, 1.45) if small_head else r.uniform(0.87, 1.13)
        pace = r.uniform(0.82, 1.7) if kind == "call" else r.uniform(0.78, 1.5)
        style = SynthesisConfig(speaker_id=r.randrange(first, last) if cfg.num_speakers > 1 else None, length_scale=pace * pitch * (cfg.length_scale or 1.0), noise_scale=r.uniform(0.45, 0.9), noise_w_scale=r.uniform(0.4, 1.1), normalize_audio=True)
        sounds = lambda text: [p for sentence in voice.phonemize(text) for p in sentence]  # noqa: E731
        english = name.startswith("en_")
        close = WORDS if english else RUSSIAN_CLOSE
        before, after = [], list(r.choice([".", "!", "?", ","]))
        if kind == "call":
            core = list(native_or_accented(r)) if english else sounds(r.choice(RUSSIAN_CALLS))
            style_of_call = r.choices(["alone", "request", "after a word"], [38, 48, 14])[0]
            if style_of_call == "after a word" and english:
                before = [*sounds(r.choice(BEFORE)), " "]
            if style_of_call == "request" or r.random() < 0.07:
                after = [*r.choice([", ", " ", ",", ". "]), *sounds(r.choice(REQUESTS if english else close))]
        else:
            core = sounds(r.choice(LINES) if english and r.random() < 0.38 else r.choice(close))
        while core and core[-1] in ".!?, ":
            core.pop()
        def known(seq: list[str]) -> list[str]:
            missing = [p for p in seq if p not in cfg.phoneme_id_map]
            if missing:
                raise ValueError(f"{name}: unsupported phoneme(s) {missing!r} in {seq!r}")
            return seq
        before, core, after = known(before), known(core), known(after)
        audio, spans = voice.phoneme_ids_to_audio(voice.phonemes_to_ids(before + core + after), style, include_alignments=True)
        ends = np.concatenate([[0.0], np.cumsum(np.asarray(spans, float))]) / cfg.sample_rate / pitch
        start, end = ends[2 + 2 * len(before)], ends[min(2 + 2 * (len(before) + len(core)) - 1, len(ends) - 1)]
        x = to_16k(np.asarray(audio, np.float32), cfg.sample_rate * pitch)
        peak = np.abs(x).max()
        if peak < 0.02 or (kind == "call" and not 0.28 < end - start < 1.8):
            continue
        clips.append((x / peak * 0.7 * 32767).astype(np.int16))
        notes.append({"voice": name, "speaker": style.speaker_id, "child": small_head, "start": float(start), "end": float(end), "n": len(x)})
    np.save(out.with_suffix(".npy"), np.concatenate(clips))
    out.with_suffix(".json").write_text(json.dumps(notes))


def load_speech(work: Path, split: str, kind: str) -> list[tuple[np.ndarray, dict]]:
    out = []
    for f in sorted(work.glob(f"speech_{split}_{kind}_*.json")):
        audio, at = np.load(f.with_suffix(".npy"), mmap_mode="r"), 0
        for note in json.loads(f.read_text()):
            out.append((audio[at : at + note["n"]], note))
            at += note["n"]
    return out


# --- Everyday sound and rooms --------------------------------------------------------------------


def sound(work: Path, name: str) -> None:
    """Decodes one open-licensed corpus and hashes every recording so the leakage audit knows it again.
    Of a `fit` corpus 70% trains and 30% validates, by recording. A `limit` corpus does nothing but set the limit."""
    if (work / f"sound_{name}.json").exists():
        return
    import io
    import pyarrow.parquet as pq
    import soundfile as sf

    spec = importlib.util.spec_from_file_location("wake_bench_eval", HERE.parents[1] / "tools/lib/wake_bench_eval.py")
    bench = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bench)
    cfg = SOURCES["sound"][name]
    use, allowed = cfg["use"], set(cfg.get("allowed_sources") or ())
    max_chunks = int(cfg.get("max_chunks_per_clip", 1))
    stride_rows = bool(cfg.get("stride", False))
    extra_fit = bool(cfg.get("extra_fit", False))
    cap = 800 if use == "limit" else 1100
    extra_cap = 1200 if extra_fit else 0
    total_cap = cap + extra_cap
    audio, notes, hashes = [], [], set()
    pf = pq.ParquetFile(work / f"{name}.parquet")
    total_rows = int(pf.metadata.num_rows)
    # Coarse row stride when a shard has >2x cap rows; single-shard AMI (`3975` rows vs `cap=1100`)
    # evaluates `row_stride = 1` today — switch to per-meeting quotas on the next full retrain.
    row_stride = max(1, total_rows // (cap * 2)) if stride_rows else 1
    cols = ["audio", "source"] if (allowed and "source" in pf.schema_arrow.names) else ["audio"]
    clip_idx = 0
    row_idx = 0
    limit_count = 0
    extra_count = 0
    for batch in pf.iter_batches(batch_size=32, columns=cols):
        rows = batch.column("audio").to_pylist()
        srcs = batch.column("source").to_pylist() if "source" in cols else [None] * len(rows)
        for row, src in zip(rows, srcs):
            cur_row = row_idx
            row_idx += 1
            if stride_rows and (cur_row % row_stride) != 0:
                continue
            if allowed and src not in allowed:
                continue
            raw_b = row["bytes"] if isinstance(row, dict) else row
            if not raw_b:
                continue
            try:
                full, sr = sf.read(io.BytesIO(raw_b), dtype="float32")
            except Exception:
                continue
            if full.ndim > 1:
                full = full[:, 0]
            if int(sr) != SR and len(full) > 1:
                full = bench.resample_bandlimited_f32(full, int(sr), SR)
            full = np.asarray(full, dtype=np.float32)
            if len(full) < int(1.5 * SR):
                continue
            for h in bench.clip_pcm_hashes(full):
                hashes.add(bytes.fromhex(h))
            if use == "limit":
                if limit_count < cap:
                    split = "limit"
                    limit_count += 1
                elif extra_fit and extra_count < extra_cap:
                    split = "val" if extra_count % 10 >= 7 else "train"
                    extra_count += 1
                else:
                    break
            else:
                split = "val" if clip_idx % 10 >= 7 else "train"
            clip_idx += 1
            step = 10 * SR if max_chunks > 1 else 12 * SR
            for seg_i in range(max_chunks):
                seg = full[seg_i * step : seg_i * step + step]
                if len(seg) < int(1.5 * SR):
                    break
                if np.sqrt(np.mean(seg * seg)) < 0.0015:
                    continue
                hashes.add(bytes.fromhex(bench.pcm_content_sha256(seg)))
                notes.append({"n": len(seg), "split": split})
                audio.append((seg / max(1e-3, np.abs(seg).max()) * 0.9 * 32767).astype(np.int16))
                if len(notes) >= total_cap:
                    break
            if len(notes) >= total_cap:
                break
        if len(notes) >= total_cap:
            break
    np.save(work / f"sound_{name}.npy", np.concatenate(audio))
    (work / f"sound_{name}.sha256").write_bytes(b"".join(sorted(hashes)))
    (work / f"sound_{name}.json").write_text(json.dumps(notes))


def recordings(work: Path, name: str, split: str) -> list[np.ndarray]:
    audio, at, out = np.load(work / f"sound_{name}.npy", mmap_mode="r"), 0, []
    for note in json.loads((work / f"sound_{name}.json").read_text()):
        if note["split"] == split:
            out.append(audio[at : at + note["n"]])
        at += note["n"]
    return out


def rooms(work: Path, split: str) -> None:
    """Kitchens, living rooms and offices with a display on a counter near a wall and a person 0.4 to 5.5 m away."""
    if (work / f"rooms_{split}.npy").exists():
        return
    import pyroomacoustics as pra

    r, n, out = np.random.default_rng({"train": 1, "val": 2}[split]), int(0.7 * SR), []
    while len(out) < {"train": 260, "val": 70}[split]:
        size = np.array([r.uniform(2.4, 7.5), r.uniform(2.2, 6), r.uniform(2.3, 3.1)])
        reverb, away = r.uniform(0.14, 0.75), float(np.exp(r.uniform(np.log(0.4), np.log(5.5))))
        display = np.array([r.uniform(0.4, size[0] - 0.4), r.uniform(0.08, 0.45), r.uniform(0.85, 1.25)])
        angle = r.uniform(np.radians(12), np.radians(168))
        person = np.array([display[0] + away * np.cos(angle), display[1] + away * np.sin(angle), r.uniform(0.75, 1.85)])
        if not ((person > 0.25).all() and (person < size - 0.25).all()):
            continue
        try:
            absorbs = pra.inverse_sabine(reverb, size)[0]
        except ValueError:
            absorbs = 0.65
        walls = np.clip(np.clip(absorbs, 0.05, 0.95) * r.uniform(0.5, 1.6, 6), 0.03, 0.97)
        names = ("east", "west", "north", "south", "ceiling", "floor")
        room = pra.ShoeBox(size, fs=SR, materials={k: pra.Material(float(w)) for k, w in zip(names, walls)}, max_order=9, air_absorption=True)
        room.add_source(person)
        room.add_microphone(display)
        room.compute_rir()
        h = np.asarray(room.rir[0][0], float)
        h = np.pad(h[max(0, int(np.argmax(np.abs(h))) - 16) :], (0, n))[:n]
        t = np.arange(n) / SR  # The reflections the image method stops at go on as a decaying tail.
        level = np.sqrt(np.mean(h[int(0.03 * SR) : int(0.05 * SR)] ** 2)) / np.exp(-6.91 * 0.04 / reverb)
        tail = 0.8 * r.standard_normal(n) * level * np.exp(-6.91 * t / reverb) * np.clip((t - 0.03) / 0.03, 0, 1)
        h += np.convolve(tail, [0.25, 0.5, 0.25], "same")  # The highs of an echo die first.
        out.append((h / np.sqrt(np.sum(h[:80] ** 2) + 1e-12) * 0.5).astype(np.float32))
    np.save(work / f"rooms_{split}.npy", np.stack(out))


def pack():
    """The pack builder next door, for the display's sound arithmetic and the file format."""
    sys.path.insert(0, str(HERE)) if str(HERE) not in sys.path else None
    import compile_whisper_wake_pack

    return compile_whisper_wake_pack


# --- What the display hears ----------------------------------------------------------------------


class Encoder:
    """The display's own arithmetic (`whisper_wake.rs`): 1.2 s of sound to two windows of 3,840 numbers."""

    def __init__(self, work: Path):
        import onnxruntime as ort

        options = ort.SessionOptions()
        options.intra_op_num_threads, options.inter_op_num_threads, options.enable_cpu_mem_arena = 1, 1, False
        options.add_session_config_entry("mlas.disable_kleidiai", "1")  # Displays have no such processor.
        self.session = ort.InferenceSession(str(work / "tiny-encoder.int8.onnx"), options, providers=["CPUExecutionProvider"])

    def __call__(self, look: np.ndarray) -> np.ndarray:
        """INVARIANT: one look per run. The INT8 encoder sets its number range per run, so looks that share one
        change each other, and a display never has a second one."""
        (cross,) = self.session.run(["n_layer_cross_v"], {"mel": pack().whisper_mel(pack().window_rms_norm(look))})
        h = np.concatenate([cross[-1, 0], cross[-2, 0]], -1)
        v = np.stack([h[at : at + 50].reshape(5, 10, -1).mean(1).ravel() for at in (0, len(h) - 50)])
        return (v / (np.linalg.norm(v, axis=1, keepdims=True) + 1e-8)).astype(np.float32)


def loudness(x: np.ndarray) -> float:
    energy = np.sqrt((x[: len(x) // 320 * 320].reshape(-1, 320) ** 2).mean(1) + 1e-12)
    return float(np.sqrt(np.mean(energy[energy > energy.max() * 0.12] ** 2)))


class Kitchen:
    """Places a clip in a room, among other sounds, at a microphone."""

    def __init__(self, work: Path, split: str):
        self.rooms = np.load(work / f"rooms_{split}.npy")
        pools: dict[bool, list[np.ndarray]] = {True: [], False: []}
        self.music: list[np.ndarray] = []
        for name, spec in SOURCES["sound"].items():
            recs = recordings(work, name, split)
            pools[spec["speech"]] += recs
            if "music" in name:
                self.music += recs
        self.people, self.household = pools[True], pools[False]

    def cut(self, pool: list[np.ndarray], r: np.random.Generator, n: int) -> np.ndarray:
        x = pool[int(r.integers(len(pool)))]
        at = int(r.integers(len(x) - n)) if len(x) > n else 0
        return np.asarray(x[at : at + n], np.float32) / 32768

    def reverb(self, x: np.ndarray, r: np.random.Generator) -> np.ndarray:
        from scipy.signal import fftconvolve

        return fftconvolve(x, self.rooms[int(r.integers(len(self.rooms)))])[: len(x)].astype(np.float32)

    def colour(self, x: np.ndarray, r: np.random.Generator) -> np.ndarray:
        from scipy.signal import iirpeak, lfilter

        y = x + r.uniform(-0.32, 0.32) * np.concatenate([[0], x[:-1]])
        for _ in range(int(r.integers(0, 3))):
            f, q = float(np.exp(r.uniform(np.log(200), np.log(6500)))), float(r.uniform(0.7, 3))
            b, a = iirpeak(f, max(q, f / 6000), fs=SR)  # A wider peak than that is unstable.
            y = y + r.uniform(-0.65, 0.9) * lfilter(b, a, y)
        return y.astype(np.float32)

    def noise(self, n: int, r: np.random.Generator, level: float, clatter: bool = False, music_bed: bool = False) -> np.ndarray:
        """The microphones' own hiss and, most of the time, something else in the room."""
        out, u = r.standard_normal(n).astype(np.float32) * 10 ** (r.uniform(-66, -56) / 20), r.random()
        if music_bed and self.music:  # Playing music / AEC3 residual bed around a real call (+0..+12 dB SNR).
            bed = self.reverb(np.resize(self.cut(self.music, r, n), n), r)
            out += bed / (loudness(bed) + 1e-6) * 10 ** ((level - r.uniform(0, 12)) / 20)
        elif clatter:  # A hood and running water with clinking dishes, or a plain rush.
            steady = pack().make_kitchen_noise(n, r) if u < 0.5 else pack().make_pink(n, r)
            out += steady * 10 ** ((level - r.uniform(2, 16)) / 20)
        elif u < 0.55:
            bed = self.reverb(np.resize(self.cut(self.household if r.random() < 0.78 else self.people, r, n), n), r)
            out += bed / (loudness(bed) + 1e-6) * 10 ** ((level - r.uniform(1, 24)) / 20)
        elif u < 0.63:  # A deep rumble, like a hood or a fridge.
            rumble = np.cumsum(r.standard_normal(n))
            rumble -= np.convolve(rumble, np.ones(400) / 400, "same")
            out += (rumble / (rumble.std() + 1e-9) * 10 ** ((level - r.uniform(8, 26)) / 20)).astype(np.float32)
        return out

    def place(self, x: np.ndarray, r: np.random.Generator, start: float, tail_free: bool, clatter: bool = False, music_bed: bool = False) -> tuple[np.ndarray, float]:
        lead = int(r.uniform(1.15, 1.5) * SR)
        y, other, u, own = np.zeros(lead + len(x) + int(0.75 * SR), np.float32), None, r.random(), loudness(x)
        y[lead : lead + len(x)] = x
        if u < 0.2:  # People were already talking.
            end = lead + int(start * SR) - int(r.uniform(0.05, 0.6) * SR)
            talk = self.cut(self.people, r, int(r.uniform(0.7, 1.3) * SR))[-end:]
            other = np.zeros_like(y)
            other[end - len(talk) : end] = talk / (loudness(talk) + 1e-6) * own * 10 ** (r.uniform(-8, 4) / 20)
        elif u < 0.42 and tail_free:  # The request follows in another language.
            at = lead + len(x) + int(r.uniform(-0.02, 0.35) * SR)
            if len(y) - at > 1600:
                talk = self.cut(self.people, r, len(y) - at)
                y[at : at + len(talk)] += talk / (loudness(talk) + 1e-6) * own
        y = self.reverb(y, r) if r.random() < 0.9 else y
        y = y if other is None else y + self.reverb(other, r)
        y, level = self.colour(y, r), float(r.uniform(-47, -17))
        y = y / (loudness(y) + 1e-9) * 10 ** (level / 20) + self.noise(len(y), r, level, clatter, music_bed)
        return as_captured(y), lead / SR


def as_captured(y: np.ndarray) -> np.ndarray:
    return (np.round(np.clip(y, -1, 1) * 32767) / 32768).astype(np.float32)


def holds_call(end: float, start: float, stop: float) -> list[int]:
    """For both windows of a look that ends at `end`: 1 when it holds the call, -1 when it cuts it off."""
    out = []
    for a in (end - 1.2, end - 1.0):
        out.append(1 if min(a + 1.0, stop - 0.03) - max(a, start) >= min(stop - start - 0.03, 0.97) - 0.045 else -1)
    return out


def display_rhythm(n: int) -> list[int]:
    """When a display looks at `n` samples of talk (`whisper_dispatch.rs`): every 200 ms, after 2.5 s every 400 ms."""
    return [*range(LOOK, min(n + 1, LOOK + 40_000), 3_200), *range(LOOK + 40_000, n + 1, 6_400)]


def windows(work: Path, split: str, what: str, part: int) -> None:
    """Stores what the wake model sees: of the spoken clips (`what` is "speech") or of one corpus of everyday sound.
    Notes per look: kind (0 call, 1 lookalike, 2 people, 3 household), clip, time, labels of both windows, child."""
    out = work / f"windows_{split}_{what}_{part}"
    if out.with_suffix(".npy").exists():
        return
    kitchen, encode = Kitchen(work, "train" if split == "train" else "val"), Encoder(work)
    file, notes = open(out.with_suffix(".f16"), "wb"), []

    def look(y: np.ndarray, end: int, *note: float) -> None:
        if LOOK <= end <= len(y) and np.sqrt(np.mean(y[end - LOOK : end] ** 2)) > 0.0008:
            file.write(encode(y[end - LOOK : end]).astype(np.float16).tobytes())
            notes.append(note)

    seed = [{"train": 1, "val": 2, "test": 3, "limit": 4}[split], *what.encode()]
    if what == "speech":
        calls, close = load_speech(work, split, "call"), load_speech(work, split, "lookalike")
        jobs = [(0, k) for k in range(len(calls)) for _ in range(3)] + [(1, k) for k in range(len(close))]
        for number in range(part, len(jobs), PARTS):
            kind, k = jobs[number]
            r = np.random.default_rng([*seed, number])
            audio, note = calls[k] if kind == 0 else close[k]
            tail_free = kind == 1 or note["n"] / SR - note["end"] < 0.25
            # Expose training calls to playing-music (~18%) and broadband kitchen/pink noise (~6%)
            # so calls survive range hoods, running water, and music/AEC3 residuals without
            # sacrificing quiet-room or short-burst false-alarm rejection.
            bed_u = r.random()
            music_bed = split == "train" and kind == 0 and bed_u < 0.18
            clatter = split == "train" and kind == 0 and 0.18 <= bed_u < 0.24
            y, lead = kitchen.place(np.asarray(audio, np.float32) / 32768, r, note["start"] if kind == 0 else 0.0, tail_free, clatter, music_bed)
            if kind == 1:
                for end in range(int((lead + 0.35) * SR) + int(r.integers(1600)), len(y), int(0.3 * SR)):
                    look(y, end, 1, number, end / SR, 0, 0, 0)
                continue
            start, stop = lead + note["start"], lead + note["end"]
            for after in (r.uniform(-0.02, 0.2), r.uniform(0.2, 0.45)) if split == "train" else (0.08, 0.23, 0.38):
                labels = holds_call(stop + after, start, stop)
                if max(labels) == 1:
                    look(y, int((stop + after) * SR), 0, number, after, *labels, note["child"])
    else:
        kind, first = 2 if SOURCES["sound"][what]["speech"] else 3, 500_000 * (1 + list(SOURCES["sound"]).index(what))
        is_ami = 1.0 if what.startswith("ami-") else 0.0
        # In the fit people talk once close and dry, once across a room with something else going on. For the limit
        # every other one does. Household sound comes as it is. Already far-field AMI sdm skips synthetic double-reverb.
        both = kind == 2 and split == "train" and not is_ami
        takes = [(k, x, q) for k, x in enumerate(recordings(work, what, split)) for q in ((0, 1) if both else (k % 2 if split == "limit" and kind == 2 and not is_ami else 0,))]
        fade = np.linspace(0.0, np.pi, 240, dtype=np.float32)
        fade_in, fade_out = 0.5 * (1.0 - np.cos(fade)), 0.5 * (1.0 + np.cos(fade))
        for k, x, across in takes[part::SOUND_PARTS]:
            r = np.random.default_rng([*seed, k, across])
            x_raw = np.asarray(x, np.float32) / 32768
            level = float(r.uniform(-44, -16))
            x_proc = kitchen.colour(kitchen.reverb(x_raw, r) if across or (kind == 3 and r.random() < 0.35) else x_raw, r)
            x_proc = x_proc / (loudness(x_proc) + 1e-9) * 10 ** (level / 20)
            y = as_captured(x_proc + (kitchen.noise(len(x_proc), r, level) if across else r.standard_normal(len(x_proc)) * 9e-4))
            for end in display_rhythm(len(y)) if split == "limit" else range(LOOK + int(r.integers(3200)), len(y) + 1, int(0.4 * SR)):
                look(y, end, kind, first + 2 * k + across, end / SR, 0, 0, 0)
            # Synthesize isolated silence-bracketed short speech bursts (0.35-0.90 s in quiet room)
            # matching the temporal envelope of standalone calls so the probe cannot learn a
            # silence->burst shortcut, while keeping musan-music purely continuous.
            n_bursts = (2 if split == "train" else 1) if kind == 2 else 0
            for bi in range(n_bursts):
                dur = int(r.uniform(0.35, 0.90) * SR)
                if len(x_raw) < dur + 480:
                    continue
                st = int(r.integers(0, len(x_raw) - dur))
                snip = x_raw[st : st + dur].copy()
                snip[:240] *= fade_in
                snip[-240:] *= fade_out
                b_lvl = float(r.uniform(-44, -18))
                if not is_ami and (across or r.random() < 0.5):
                    snip = kitchen.reverb(snip, r)
                snip = kitchen.colour(snip, r)
                snip = snip / (loudness(snip) + 1e-9) * 10 ** (b_lvl / 20)
                lead = int(r.uniform(1.15, 1.45) * SR)
                trail = int(0.55 * SR)
                yb = r.standard_normal(lead + dur + trail).astype(np.float32) * 10 ** (float(r.uniform(-64, -50)) / 20)
                yb[lead : lead + dur] += snip
                yb = as_captured(yb)
                after_s = float(r.uniform(0.02, 0.35))
                b_end = min(len(yb), lead + dur + int(after_s * SR))
                look(yb, b_end, kind, first + 250_000 + 4 * k + 2 * across + bi, b_end / SR, 0, 0, 1)
    file.close()
    np.save(out.with_suffix(".npy"), np.array(notes, np.float32).reshape(-1, 6))  # Last: marks the part as complete.


# --- Fit -----------------------------------------------------------------------------------------
CALL, LOOKALIKE, EVERYDAY, BURST, BANK = 0, 1, 2, 3, 4
WEIGHT = {CALL: 1.35, LOOKALIKE: 0.35, EVERYDAY: 0.55, BURST: 0.45, BANK: 0.08}
EXTRA = {LOOKALIKE: 0.18, EVERYDAY: 0.165, BURST: 0.135, BANK: 0.16}  # Shared by the few of each kind it still gets most wrong.
CALL_HARD_EXTRA = 0.12  # Mild hard-positive emphasis on borderline calls (noisy/music/far-field, skipping bottom 1% outliers).
CALL_HARD_PCT = 0.05
RIDGE = 0.015
AMI_WEIGHT_BOOST = 3.0
FALSE_WAKES_PER_HOUR = 0.50  # Calibrated on the active EN/HE/RU + AMI sdm speech subset of `limit`; non-speech MUSAN noise/music checked separately.
BURST_FALSE_WAKES_PER_HOUR = 1.00  # Isolated short-burst ceiling matching `quack-wake-bench.py` (`short_burst.faph <= 1.0/h`).
SPREAD = 1.73  # How far 90% of everyday sound stayed under the first model's limit.


def ami_clip_mask(clips: np.ndarray) -> np.ndarray:
    """Identify AMI sdm clips from their deterministic `500_000 * (1 + corpus_idx)` clip-ID block."""
    ami_blocks = [1 + idx for idx, name in enumerate(SOURCES["sound"]) if name.startswith("ami-")]
    return np.isin(clips.astype(np.int64) // 500_000, ami_blocks)


class Windows:
    """All stored looks of one split. Read in long sequential blocks: they are larger than the memory of most hosts."""

    def __init__(self, work: Path, split: str):
        self.files = [f.with_suffix(".f16") for f in sorted(work.glob(f"windows_{split}_*.npy"))]
        self.all = np.concatenate([np.load(f.with_suffix(".npy")) for f in self.files])

    def blocks(self):
        at = 0
        for path in self.files:
            with open(path, "rb") as f:
                while len(x := np.fromfile(f, np.float16, 4096 * 2 * DIMS)):
                    x = x.reshape(-1, 2, DIMS)
                    yield at, x
                    at += len(x)

    def score(self, w: np.ndarray, b: float) -> np.ndarray:
        return np.concatenate([x.astype(np.float32) @ w + b for _, x in self.blocks()])


def pieces(rows: Path, size: int = 8192):
    """The rows of the fit with a constant 1 at the end, block by block."""
    with open(rows, "rb") as f:
        while len(x := np.fromfile(f, np.float16, size * DIMS)):
            x = x.reshape(-1, DIMS).astype(np.float32)
            yield np.hstack([x, np.ones((len(x), 1), np.float32)])


def solve(rows: Path, y: np.ndarray, weight: np.ndarray, start: np.ndarray, curve=None):
    """Weighted ridge logistic regression. The curvature is measured once, then every step needs only the slope."""
    from scipy.linalg import cho_factor, cho_solve

    ridge = np.full(DIMS + 1, RIDGE)
    ridge[-1] = 1e-6

    def loss_and_slope(c):
        slope, loss, z, i = np.zeros(DIMS + 1), 0.0, np.empty(len(y), np.float32), 0
        for x in pieces(rows):
            j = slice(i, i := i + len(x))
            z[j] = s = x @ c.astype(np.float32)
            slope += x.T @ (weight[j] * (1 / (1 + np.exp(-np.clip(s, -25, 25))) - y[j]))
            loss += float((weight[j] * np.logaddexp(0, np.where(y[j] > 0, -s, s))).sum())
        return loss + 0.5 * float((ridge * c * c).sum()), slope + ridge * c, z

    if curve is None:
        h, i = np.zeros((DIMS + 1, DIMS + 1), np.float32), 0
        for x in pieces(rows):
            x, u, i = x[::4], weight[i : i + len(x) : 4], i + len(x)
            p = 1 / (1 + np.exp(-np.clip(x @ start.astype(np.float32), -25, 25)))
            x *= np.sqrt(4 * u * np.maximum(p * (1 - p), 0.02))[:, None]
            h += x.T @ x
        curve = cho_factor(h.astype(float) + np.diag(ridge))
    c, past = start, []
    loss, slope, z = loss_and_slope(c)
    for _ in range(40):
        q, undo = slope.copy(), []
        for ds, dg in reversed(past):
            undo.append((ds @ q) / (dg @ ds))
            q -= undo[-1] * dg
        q = cho_solve(curve, q)
        for (ds, dg), a in zip(past, reversed(undo)):
            q += ds * (a - (dg @ q) / (dg @ ds))
        step = 1.0
        while True:
            c2 = c - step * q
            loss2, slope2, z2 = loss_and_slope(c2)
            if loss2 <= loss - 1e-4 * step * (slope @ q) or step < 0.05:
                break
            step /= 2
        past, gain = [*past, (c2 - c, slope2 - slope)][-8:], loss - loss2
        c, loss, slope, z = c2, loss2, slope2, z2
        if gain < 2e-5 * loss:
            break
    return c, z, curve


def read_bank(path: Path) -> np.ndarray:
    raw, at = path.read_bytes(), 16
    _, _, rows, dims = struct.unpack_from("<4sIII", raw)
    out = np.empty((rows, dims), np.float32)
    for i in range(rows):
        out[i] = np.frombuffer(raw, np.int8, dims, at + 4).astype(np.float32) * struct.unpack_from("<f", raw, at)[0]
        at += 4 + dims
    return out


def fit(work: Path, bank: np.ndarray) -> np.ndarray:
    data, r = Windows(work, "train"), np.random.default_rng(3)
    kind, labels, clip = data.all[:, 0], data.all[:, 3:5], data.all[:, 1]
    is_burst = data.all[:, 5] > 0.5
    is_ami = ami_clip_mask(clip)
    calls, close = np.nonzero((kind == 0)[:, None] & (labels == 1)), np.nonzero((kind == 1)[:, None] & (labels == 0))
    everyday = np.stack(np.nonzero(((kind >= 2) & (~is_burst))[:, None] & (labels == 0)), 1)
    bursts = np.stack(np.nonzero(((kind == 2) & is_burst)[:, None] & (labels == 0)), 1)
    model = np.zeros(DIMS + 1)
    for lap in range(3):  # Each lap studies the hardest continuous sound AND isolated short bursts, plus a sample of the rest.
        if lap == 0:
            hard_c, easy_c = everyday[:0], everyday[r.permutation(len(everyday))[:32_000]]
            hard_b, easy_b = bursts[:0], bursts[r.permutation(len(bursts))[:16_000]]
        else:
            all_scores = data.score(model[:-1].astype(np.float32), model[-1])
            sc = all_scores[everyday[:, 0], everyday[:, 1]]
            oc, mc = np.argsort(-sc), min(20_000, len(sc) // 2)
            hard_c, rest_c = everyday[oc[:mc]], everyday[oc[mc:]]
            easy_c = rest_c[r.permutation(len(rest_c))[:16_000]]

            sb = all_scores[bursts[:, 0], bursts[:, 1]]
            ob, mb = np.argsort(-sb), min(12_000, len(sb) // 2)
            hard_b, rest_b = bursts[ob[:mb]], bursts[ob[mb:]]
            easy_b = rest_b[r.permutation(len(rest_b))[:10_000]]
        look = np.concatenate([calls[0], close[0], hard_c[:, 0], easy_c[:, 0], hard_b[:, 0], easy_b[:, 0]])
        window = np.concatenate([calls[1], close[1], hard_c[:, 1], easy_c[:, 1], hard_b[:, 1], easy_b[:, 1]])
        what = np.repeat(
            [CALL, LOOKALIKE, EVERYDAY, BURST],
            [len(calls[0]), len(close[0]), len(hard_c) + len(easy_c), len(hard_b) + len(easy_b)],
        )
        weight = np.ones(len(look), np.float32)
        _, same, count = np.unique(clip[calls[0]], return_inverse=True, return_counts=True)
        weight[what == CALL] = 1 / count[same]  # Every call counts once, however many windows hold it.
        c_easy_start = len(calls[0]) + len(close[0]) + len(hard_c)
        c_end = c_easy_start + len(easy_c)
        b_easy_start = c_end + len(hard_b)
        weight[c_easy_start:c_end] = (len(everyday) - len(hard_c)) / len(easy_c)
        weight[b_easy_start:] = (len(bursts) - len(hard_b)) / len(easy_b)
        ami_sel = is_ami[look]
        weight[(what == EVERYDAY) & ami_sel] *= AMI_WEIGHT_BOOST
        weight[(what == BURST) & ami_sel] *= AMI_WEIGHT_BOOST
        order = np.argsort(look, kind="stable")  # As they lie on disk.
        look, window = look[order], window[order]
        what, weight = np.append(what[order], np.full(len(bank), BANK)), np.append(weight[order], np.ones(len(bank), np.float32))
        with open(work / "fit.f16", "wb") as f:
            for at, x in data.blocks():
                j = slice(*np.searchsorted(look, (at, at + len(x))))
                x[look[j] - at, window[j]].tofile(f)
            bank.astype(np.float16).tofile(f)
        for k, share in WEIGHT.items():
            weight[what == k] *= share / weight[what == k].sum()
        y = (what == CALL).astype(np.float32)
        model, z, curve = solve(work / "fit.f16", y, weight, model)
        for _ in range(2):
            more = weight.copy()
            for k, share in EXTRA.items():
                j = np.flatnonzero(what == k)
                j = j[np.argsort(-z[j])[: 6 if k == BANK else max(64, len(j) * 12 // 1000)]]
                more[j] += share / len(j)
            jc = np.flatnonzero(what == CALL)
            ord_c = np.argsort(z[jc])
            lo = max(1, int(len(jc) * 0.01))
            hi = max(lo + 64, int(len(jc) * (0.01 + CALL_HARD_PCT)))
            hard_pos = jc[ord_c[lo:hi]]
            more[hard_pos] += CALL_HARD_EXTRA / len(hard_pos)
            model, z, _ = solve(work / "fit.f16", y, more, model, curve)
        print(
            f"lap {lap + 1}: {len(calls[0])} call windows, {len(close[0])} lookalikes, "
            f"{len(hard_c)}+{len(easy_c)} of {len(everyday)} continuous, {len(hard_b)}+{len(easy_b)} of {len(bursts)} bursts",
            flush=True,
        )
    (work / "fit.f16").unlink()
    return model


# --- Limit, report, file -------------------------------------------------------------------------


def events(score: np.ndarray, notes: np.ndarray) -> np.ndarray:
    """The loudest answer per 1.8 s of a recording, as a display wakes at most once in that time."""
    best: dict[tuple[float, int], float] = {}
    for s, clip, t in zip(score, notes[:, 1], notes[:, 2]):
        key = (clip, int(t / 1.8))
        best[key] = max(best.get(key, -99.0), float(s))
    return np.sort(np.array(list(best.values())))[::-1]


def limit_for(score: np.ndarray, notes: np.ndarray, hours: float, per_hour: float, top_k: int = 40) -> float:
    """A handful of false wakes is a poor ruler, so the limit follows the exponential tail of the closest calls."""
    top = events(score, notes)[:top_k]
    return float(top[-1] + (top - top[-1]).mean() * np.log(len(top) / (hours * per_hour)))


def report(name: str, data: Windows, w: np.ndarray, b: float, limit: float) -> None:
    s, notes = data.score(w, b).max(1) - limit, data.all
    line = []
    for kind, label in ((0, "calls heard"), (1, "lookalikes accepted")):
        mine = notes[:, 0] == kind
        clips, at = np.unique(notes[mine, 1], return_inverse=True)
        best = np.full(len(clips), -99.0)
        np.maximum.at(best, at, s[mine])
        line.append(f"{label} {np.mean(best >= 0) * 100:.1f}% of {len(best)}")
        if kind == 0:
            child = np.zeros(len(clips))
            np.maximum.at(child, at, notes[mine, 5])
            line.append(f"(adult {np.mean(best[child == 0] >= 0) * 100:.0f}, child-like {np.mean(best[child > 0] >= 0) * 100:.0f}), margin p10 {np.percentile(best, 10):+.2f} p25 {np.percentile(best, 25):+.2f} median {np.median(best):+.2f}")
    everyday = notes[:, 0] >= 2
    if everyday.any():
        line.append(f"false wakes {np.sum(events(s[everyday], notes[everyday]) >= 0)} in {everyday.sum() * 0.4 / 3600:.1f} h")
    print(f"{name}: " + ", ".join(line), flush=True)


def write(out: Path, w: np.ndarray, b: float, limit: float, scale: float) -> None:
    pack().write_qwake(out, phrase_id="hey_quack", phrase="Hey Quack", language_hint="", threshold=LIMIT, media_delta=0.10, sens_delta=0.25, bias=float((b - limit) * scale + LIMIT), weights=(w * scale).astype(np.float32))


def fetch(work: Path, tests_only: bool) -> None:
    """Downloads what is missing, refuses anything that is not the pinned file."""
    def get(url: str, path: Path, sha: str) -> None:
        if not path.exists():
            part = path.with_suffix(path.suffix + ".part")
            subprocess.run(["curl", "-fsSL", "--proto", "=https", "--retry", "3", "-o", str(part), url], check=True)
            part.rename(path)
        with open(path, "rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != sha:
                raise SystemExit(f"{path} is not the pinned file")

    voice_table = SOURCES["optional_eval_voices"] if tests_only else SOURCES["voices"]
    for name, v in voice_table.items():
        get(v["url"], work / f"{name}.onnx", v["sha256"])
        get(v["url"] + ".json", work / f"{name}.onnx.json", v["config_sha256"])
        aligned = work / f"{name}.aligned.onnx"
        if not aligned.exists():  # Also report where each sound starts and ends.
            part = work / f"{name}.part.onnx"
            part.write_bytes((work / f"{name}.onnx").read_bytes())
            subprocess.run([sys.executable, "-m", "piper_tts.patch_voice_with_alignment", str(part)], check=True, capture_output=True)
            part.rename(aligned)
    if not tests_only:
        get(SOURCES["encoder"]["url"], work / "tiny-encoder.int8.onnx", SOURCES["encoder"]["sha256"])
        for name, s in SOURCES["sound"].items():
            get(s["url"], work / f"{name}.parquet", s["sha256"])


def save_wav(path: Path, x: np.ndarray) -> None:
    with wave.open(str(path), "wb") as f:
        f.setnchannels(1)
        f.setsampwidth(2)
        f.setframerate(SR)
        f.writeframes(x.astype("<i2").tobytes())


def export_test_voices(work: Path, cache: Path) -> None:
    """Sixty calls by speakers no model trained on, at most three each, and twelve rooms, for quack-wake-bench.py."""
    out, used, count = cache / "unseen-voices", {}, 0
    out.mkdir(parents=True, exist_ok=True)
    for i, h in enumerate(np.load(work / "rooms_val.npy")[:12]):
        save_wav(out / f"room_{i:02d}.wav", h / np.abs(h).max() * 30000)
    for audio, note in load_speech(work, "test", "call"):
        who = (note["voice"], note["speaker"])
        if count == 60 or used.get(who, 0) == 3 or not 0.4 < note["end"] - note["start"] < 1.0:
            continue
        used[who], count = used.get(who, 0) + 1, count + 1
        cut = audio[max(0, int((note["start"] - 0.05) * SR)) : int((note["end"] + 0.12) * SR)]
        save_wav(out / f"hey_quack__{who[0]}_{who[1]}_{used[who]}{'_child' if note['child'] else ''}.wav", cut)
    print(f"{count} calls by {len(used)} unseen speakers in {out}")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--work", type=Path, required=True)
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--bank", type=Path, default=Path.home() / ".cache/quack-wake-pack/neg_bank.qnb1", help="The pack's stored everyday sound: displays only keep learning while it stays 0.55 under the limit")
    ap.add_argument("--test-voices", type=Path, metavar="CACHE")
    args = ap.parse_args()
    work = args.work
    work.mkdir(parents=True, exist_ok=True)
    fetch(work, tests_only=bool(args.test_voices))
    splits = ("test",) if args.test_voices else ("train", "val")
    with ProcessPoolExecutor(args.jobs) as pool:
        def each(run, *jobs) -> None:
            for done in [pool.submit(run, work, *job) for job in jobs]:
                done.result()

        each(speech, *((s, k, p) for s in splits for k in ("call", "lookalike") for p in range(PARTS)))
        each(rooms, ("train",), ("val",))
        if args.test_voices:
            return export_test_voices(work, args.test_voices)
        each(sound, *((name,) for name in SOURCES["sound"]))
        each(windows, *((s, "speech", p) for s in splits for p in range(PARTS)))
        uses = {
            n: (("train", "val", "limit") if c.get("extra_fit") else (("train", "val") if c["use"] == "fit" else ("limit",)))
            for n, c in SOURCES["sound"].items()
        }
        each(windows, *((s, n, p) for n in uses for s in uses[n] for p in range(SOUND_PARTS)))
    bank = read_bank(args.bank)
    model = fit(work, bank)
    w, b, val, everyday = model[:-1].astype(np.float32), float(model[-1]), Windows(work, "val"), Windows(work, "limit")
    s = everyday.score(w, b).max(1)
    # Calibrate limit on BOTH continuous active multilingual/far-field speech AND isolated short
    # speech bursts (`note[:, 5] == 1`), while anchoring SPREAD p90 strictly on the baseline FLEURS
    # continuous speech subset (`~is_ami & ~is_burst`) so runtime margin constants stay invariant.
    is_ami = ami_clip_mask(everyday.all[:, 1])
    is_burst = everyday.all[:, 5] > 0.5
    speech_cont_mask = (everyday.all[:, 0] == 2) & (~is_burst)
    base_speech_mask = speech_cont_mask & (~is_ami)
    burst_mask = (everyday.all[:, 0] == 2) & is_burst
    speech_hours = sum(
        n["n"]
        for name, cfg in SOURCES["sound"].items()
        if cfg["speech"]
        for n in json.loads((work / f"sound_{name}.json").read_text())
        if n["split"] == "limit"
    ) / SR / 3600
    # Each short-burst clip spans ~2.35 s of silence-bracketed conversational turn time.
    burst_hours = max(float(np.sum(burst_mask)) * 2.35 / 3600.0, 0.25)
    limit_cont = limit_for(s[speech_cont_mask], everyday.all[speech_cont_mask], speech_hours, FALSE_WAKES_PER_HOUR)
    limit_burst = limit_for(s[burst_mask], everyday.all[burst_mask], burst_hours, BURST_FALSE_WAKES_PER_HOUR) if burst_mask.any() else limit_cont
    limit = max(limit_cont, limit_burst)
    scale = SPREAD / (limit - float(np.percentile(s[base_speech_mask], 90)))
    closest = float(((bank @ w + b).max() - limit) * scale)
    nonspeech_cont_mask = (everyday.all[:, 0] != 2) & (~is_burst)
    nonspeech_fa = int(np.sum(events(s[nonspeech_cont_mask], everyday.all[nonspeech_cont_mask]) >= limit)) if nonspeech_cont_mask.any() else 0
    burst_fa = int(np.sum(events(s[burst_mask], everyday.all[burst_mask]) >= limit)) if burst_mask.any() else 0
    print(
        f"limit set on {speech_hours:.1f} h speech (lim={limit_cont:.3f}) + {burst_hours:.2f} h short bursts (lim={limit_burst:.3f}) -> lim={limit:.3f}: "
        f"{np.sum(events(s[speech_cont_mask], everyday.all[speech_cont_mask]) >= limit)} speech FAs, {burst_fa} burst FAs, {nonspeech_fa} non-speech FAs"
    )
    report("validation", val, w, b, limit)
    print(f"stored everyday sound comes within {closest:+.2f} of the limit (must stay under -0.55)")
    if closest > -0.55:
        raise SystemExit("the displays' learning guard would refuse every update")
    write(HERE / "hey_quack.qwake", w, b, limit, scale)
    (HERE / "hey_quack.trained-on.sha256").write_bytes(b"".join((work / f"sound_{name}.sha256").read_bytes() for name in SOURCES["sound"]))
    print(f"wrote {HERE / 'hey_quack.qwake'}")


if __name__ == "__main__":
    main()
