#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Full-path household voice lab: multi-speaker speech + real kitchen room noise -> cold wake ->
real Quack appliance (AEC3, Wake, Bridge, Sound Packs, Music, Timers, UI) -> 0 dB virtual speaker ->
independent local Whisper grading.

Never plays audio on a physical speaker. Never uploads real household recordings; synthetic
holdout audio requires explicit `--allow-holdout-live` before reaching a live cloud provider.
"""

from __future__ import annotations

import argparse
from array import array
from collections import Counter
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import runpy
import shlex
import shutil
import subprocess
import sys
import tempfile
import tomllib
import wave

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SPEC = ROOT / "eval/household-lab.json"
DEFAULT_PACKS = Path.home() / ".local/share/quack/sound-packs-v3.0"
DEFAULT_FLEURS = Path.home() / ".cache/quack-wake-bench/data"
# Speech models and generated voices take several GB. Point this at a large disk.
DEFAULT_VOXCPM_CACHE = Path(os.environ.get("QUACK_VOICE_LAB") or Path.home() / ".cache/quack-voice-lab")
DEFAULT_VOXCPM_VENV = DEFAULT_VOXCPM_CACHE / "venv"
DEFAULT_HF_HOME = Path(os.environ.get("HF_HOME") or DEFAULT_VOXCPM_CACHE / "huggingface")
DIALOGUE_RUNNER = Path(__file__).with_name("quack-dialogue-eval.py")
D = runpy.run_path(str(DIALOGUE_RUNNER))
FORENSICS = runpy.run_path(str(Path(__file__).parent / "lib" / "lab_forensics.py"))

CAPTURE_RATE = 16000
SPEAKER_RATE = 24000
RESPONSE_P50_MS = 1200
RESPONSE_P95_MS = D["RESPONSE_MS"]
INTERRUPT_MAX_MS = 400
ROOM_SECS = 20
TAP_GAP_MS = 400
# A recording that ends this much early was cut off.
CUT_SHORT_MS = 200

# Extend dialogue grader's animal regexes to cover all lab minimal-pair packs cleanly.
SUBJECTS = {
    **{k: v for k, v in D["ANIMALS"].items() if k != "other"},
    "horse": dict(en=r"horses?|pon(?:y|ies)", he=r"סוס(?:ה|ים)?", ru=r"лошад\w*|кон(?:ь|я|ю|ем|е)\w*"),
    "truck": dict(en=r"trucks?|lorr(?:y|ies)", he=r"משאית\w*", ru=r"грузовик\w*"),
    "whale": dict(en=r"whales?", he=r"לוו?יי?תנ?\w*", ru=r"кит(?:а|у|ом|е|ы|ов|енок|енка)?"),
    "goat": dict(en=r"goats?", he=r"עי?ז(?:ה|ים)?", ru=r"коз\w*"),
    "boat": dict(en=r"boats?|ships?", he=r"סיר(?:ה|ות)", ru=r"лодк\w*|катер\w*"),
    "sheep": dict(en=r"sheep|lambs?", he=r"כבש(?:ה|ים)?", ru=r"овц\w*|овечк\w*|баран\w*"),
    "frog": dict(en=r"frogs?", he=r"צפרדע\w*", ru=r"лягуш\w*"),
    "lion": dict(en=r"lions?", he=r"ארי(?:ה|ות)", ru=r"лев|льв\w*"),
    "bear": dict(en=r"bears?", he=r"דוב\w*|דב", ru=r"медвед\w*|мишк\w*"),
    "other": dict(
        en=r"pig|owl|wolf|chicken|rooster|tiger|digit|cup|faucet|diaper|box",
        he=r"חזיר|ינשוף|זאב|תרנגול(?:ת)?|נמר|סי?פרה|כוס|ברז|חיתול|קופס(?:ה|א)|כביסה",
        ru=r"свинья|сова|волк|курица|петух|тигр|цифр[ауы]|коробк\w*|шутк\w*",
    ),
}

HE_TITLES = {**D["HE_TITLES"], **dict(horse="סוס", truck="משאית", whale="לווייתן", goat="עז", boat="סירה",
                                   sheep="כבשה", frog="צפרדע", lion="אריה", bear="דוב")}

LAB_COMPLAINTS = {
    "slow": frozenset(("slow_response",)),
    "misheard": frozenset(("wrong_sound", "wrong_speech_audio")),
    "unannounced": frozenset((
        "unannounced_sound", "voice_sound_overlap", "bad_announcement_audio",
        "sound_withdrawn", "announcement_suppressed", "expected_withdrawal_not_observed",
    )),
    "compound": frozenset(("compound_incomplete",)),
    "clunky": frozenset((
        "missed_wake", "session_dropped", "waited_in_vain", "slow_or_missed_interrupt",
        "false_wake", "unexpected_speaker_audio", "missing_speech", "premature_response",
        "hw_audio_leak", "aec_inactive", "voice_error", "sound_cut_short",
        "tool_speech_blocked",
    )),
    "wrong": frozenset((
        "missing_sound", "unrequested_sound", "wrong_take", "music_not_stopped", "missing_timer",
        "tool_error", "missing_canvas", "wrong_canvas_pack", "wrong_canvas_tier",
        "wrong_canvas_round",
    )),
}

HARD_UX_BLOCKERS = frozenset((
    "hw_audio_leak",
    "voice_sound_overlap",
    "sound_withdrawn",
    "announcement_suppressed",
    "tool_speech_blocked",
    "tool_error",
))


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def load_spec(path: Path) -> dict:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or "scenes" not in data or "voices" not in data:
        raise ValueError(f"invalid lab spec: {path}")
    seen: set[str] = set()
    for sc in data["scenes"]:
        sid = FORENSICS["validate_safe_scene_id"](sc.get("id"))
        if sid in seen:
            raise ValueError(f"duplicate scene id in lab spec {path}: {sid!r}")
        seen.add(sid)
    return data


def read_wav_pcm16(path: Path, expected_rate: int | None = None) -> tuple[array, int]:
    with wave.open(str(path), "rb") as w:
        ch, sw, sr, n = w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()
        if ch != 1 or sw != 2:
            raise ValueError(f"{path}: expected mono 16-bit PCM, got ch={ch} sw={sw}")
        if expected_rate is not None and sr != expected_rate:
            raise ValueError(f"{path}: expected {expected_rate} Hz, got {sr} Hz")
        return array("h", w.readframes(n)), sr


def write_wav_pcm16(path: Path, samples: array, rate: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as w:
        w.setparams((1, 2, rate, len(samples), "NONE", "not compressed"))
        w.writeframes(samples.tobytes())


def decode_any_audio_to_16k(path: Path) -> array:
    res = subprocess.run(
        ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
         "-i", str(path), "-ac", "1", "-ar", str(CAPTURE_RATE), "-f", "s16le", "pipe:1"],
        capture_output=True, check=True, timeout=30,
    )
    return array("h", res.stdout)


def take_lengths(pack: Path) -> list[int]:
    """How long each recording of a pack lasts, in the order the appliance numbers them."""
    takes = tomllib.loads((pack / "pack.toml").read_text(encoding="utf-8"))["takes"]
    return [int(take["duration_ms"]) for take in takes]


def trim_silence(samples: array, rate: int, thresh: int = 240, pad_ms: int = 25) -> array:
    active = [i for i, x in enumerate(samples) if abs(x) > thresh]
    if not active:
        return samples
    pad = rate * pad_ms // 1000
    lo = max(0, active[0] - pad)
    hi = min(len(samples), active[-1] + pad)
    return samples[lo:hi]


def level_rms_dbfs(samples: array, target_dbfs: float, active_percentile: bool = False) -> array:
    if not samples:
        return samples
    if active_percentile and len(samples) >= 320:
        frames = [
            sum(v * v for v in samples[i:i + 320]) / 320.0
            for i in range(0, len(samples) - 319, 320)
        ]
        # True active-speech RMS: average energy over frames above -45 dBFS (or top 50% if quieter).
        thresh = (32768.0 * (10.0 ** (-45.0 / 20.0))) ** 2
        voiced = [e for e in frames if e >= thresh]
        if not voiced:
            frames.sort()
            voiced = frames[len(frames) // 2:]
        rms = math.sqrt(sum(voiced) / len(voiced))
    else:
        rms = math.sqrt(sum(v * v for v in samples) / len(samples))
    peak = max(abs(v) for v in samples)
    if rms <= 1e-6 or peak == 0:
        return samples
    gain = (32768.0 * (10.0 ** (target_dbfs / 20.0))) / rms
    safe = min(gain, 31500.0 / peak)
    return array("h", (max(-32768, min(32767, round(v * safe))) for v in samples))


def say_pcm(voice: str, text: str, rate: int) -> array:
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
        tmp = Path(tf.name)
    try:
        subprocess.run(
            ["say", "-v", voice, "-o", str(tmp), "--file-format", "WAVE",
             f"--data-format=LEI16@{rate}", text],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
        )
        samples, _ = read_wav_pcm16(tmp, rate)
        return trim_silence(samples, rate)
    finally:
        tmp.unlink(missing_ok=True)


def extract_reference_speakers(spec: dict, fleurs_dir: Path, refs_dir: Path) -> dict[str, Path]:
    """Deterministically extract open-licensed reference speaker WAVs from FLEURS / LibriSpeech."""
    refs_dir.mkdir(parents=True, exist_ok=True)
    needed = {
        name: cfg for name, cfg in spec["voices"].items()
        if cfg.get("source") in ("fleurs", "librispeech")
    }
    if not needed:
        return {}
    # Resolve via VoxCPM venv python (has pyarrow + soundfile + numpy).
    venv_py = DEFAULT_VOXCPM_VENV / "bin/python"
    py = str(venv_py) if venv_py.is_file() else sys.executable
    script = r"""
import hashlib, io, json, sys
from pathlib import Path
import numpy as np, pyarrow.parquet as pq, soundfile as sf

needed = json.loads(sys.argv[1])
fleurs_dir = Path(sys.argv[2])
refs_dir = Path(sys.argv[3])

def pitch_and_snr(a, sr):
    d = len(a) / sr
    if not 4.0 <= d <= 11.5:
        return None
    fr = np.sort(np.sqrt((a[:len(a)//400*400].reshape(-1, 400)**2).mean(1)))
    snr = float(20 * np.log10((fr[int(len(fr)*.9)] + 1e-6) / (fr[int(len(fr)*.05)] + 1e-6)))
    ps = []
    for i in range(0, len(a) - 1024, 2048):
        x = a[i:i+1024]
        if np.sqrt((x*x).mean()) < 0.02:
            continue
        x = x - x.mean()
        c = np.correlate(x, x, "full")[1023:]
        lo, hi = sr // 360, sr // 70
        k = lo + int(np.argmax(c[lo:hi]))
        if c[k] > 0.45 * c[0]:
            ps.append(sr / k)
    if len(ps) < 10:
        return None
    return float(np.median(ps)), snr

cache = {}
out = {}
for name, cfg in needed.items():
    key = hashlib.sha256(json.dumps(cfg, sort_keys=True).encode()).hexdigest()[:12]
    target = refs_dir / f"{name}_{key}.wav"
    if target.is_file():
        out[name] = str(target)
        continue
    src = cfg["source"]
    if src == "fleurs":
        pfile = fleurs_dir / f"fleurs_{cfg['lang']}_val.parquet"
        ckey = ("fleurs", cfg["lang"])
        if ckey not in cache:
            rows = []
            pf = pq.ParquetFile(pfile)
            for b in pf.iter_batches(64, columns=["id", "audio", "gender"]):
                for r in b.to_pylist():
                    a, sr = sf.read(io.BytesIO(r["audio"]["bytes"]), dtype="float32")
                    res = pitch_and_snr(a, sr)
                    if res and res[1] >= 28.0:
                        rows.append((res[0], r["gender"], r["id"], a, sr))
            cache[ckey] = rows
        pool = sorted((x for x in cache[ckey] if x[1] == cfg.get("gender", 0)), key=lambda x: x[0])
    else:
        pfile = fleurs_dir / "librispeech_test_other.parquet"
        ckey = ("librispeech",)
        if ckey not in cache:
            rows = []
            pf = pq.ParquetFile(pfile)
            seen = 0
            for b in pf.iter_batches(64, columns=["audio", "speaker_id"]):
                for r in b.to_pylist():
                    seen += 1
                    if seen > 600:
                        break
                    a, sr = sf.read(io.BytesIO(r["audio"]["bytes"]), dtype="float32")
                    res = pitch_and_snr(a, sr)
                    if res and res[1] >= 28.0:
                        rows.append((res[0], r["speaker_id"], seen, a, sr))
                if seen > 600:
                    break
            cache[ckey] = rows
        min_p = cfg.get("min_pitch", 0)
        max_p = cfg.get("max_pitch", 999)
        pool = sorted((x for x in cache[ckey] if min_p <= x[0] <= max_p), key=lambda x: x[0])
    if not pool:
        raise RuntimeError(f"no reference speaker matched {name}: {cfg}")
    idx = min(len(pool) - 1, max(0, int(len(pool) * float(cfg.get("quantile", 0.5)))))
    chosen = pool[idx]
    sf.write(str(target), chosen[3], chosen[4])
    out[name] = str(target)

print(json.dumps(out))
"""
    res = subprocess.run([py, "-c", script, json.dumps(needed), str(fleurs_dir), str(refs_dir)],
                         capture_output=True, text=True, check=True, timeout=180)
    return {k: Path(v) for k, v in json.loads(res.stdout).items()}


def synthesize_voxcpm_batch(jobs: list[dict], voxcpm_venv: Path, hf_home: Path,
                            clip_cache: Path) -> dict[str, Path]:
    """Synthesize all uncached (ref_wav, text, seed) clips in a single VoxCPM2 MPS bfloat16 load."""
    clip_cache.mkdir(parents=True, exist_ok=True)
    paths: dict[str, Path] = {}
    todo: list[dict] = []
    for job in jobs:
        ref_sha = sha256_file(Path(job["ref_wav"])) if job.get("ref_wav") else "none"
        key = sha256_text(json.dumps({
            "engine": "voxcpm2-mps-bf16",
            "ref_sha": ref_sha,
            "text": job["text"],
            "seed": job["seed"],
        }, sort_keys=True))[:24]
        out_path = clip_cache / f"{key}.16k.wav"
        paths[job["id"]] = out_path
        if not out_path.is_file():
            todo.append({**job, "out_path": str(out_path)})
    if not todo:
        return paths

    worker = r"""
import json, os, subprocess, sys, time
from pathlib import Path
import numpy as np, soundfile as sf, torch
from voxcpm import VoxCPM

jobs = json.loads(sys.argv[1])
t0 = time.time()
model = VoxCPM.from_pretrained("openbmb/VoxCPM2", load_denoiser=False, optimize=False,
                               local_files_only=True, device="mps")
sr = model.tts_model.sample_rate
print(f"[voxcpm2] loaded in {time.time()-t0:.1f}s (sr={sr}, jobs={len(jobs)})", file=sys.stderr, flush=True)
for idx, job in enumerate(jobs, 1):
    out_16k = Path(job["out_path"])
    if out_16k.is_file():
        continue
    tmp_48k = out_16k.with_suffix(".48k.tmp.wav")
    tmp_16k = out_16k.with_suffix(".16k.tmp.wav")
    torch.manual_seed(int(job["seed"]))
    t = time.time()
    kw = {"reference_wav_path": job["ref_wav"]} if job.get("ref_wav") else {}
    wav = model.generate(text=job["text"], cfg_value=2.0, inference_timesteps=10, **kw)
    sf.write(str(tmp_48k), wav, sr)
    subprocess.run(
        ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
         "-i", str(tmp_48k), "-ac", "1", "-ar", "16000", "-sample_fmt", "s16", str(tmp_16k)],
        check=True, timeout=30,
    )
    tmp_48k.unlink(missing_ok=True)
    tmp_16k.replace(out_16k)
    print(f"[voxcpm2] {idx}/{len(jobs)} {job['id']}: {len(wav)/sr:.2f}s in {time.time()-t:.1f}s",
          file=sys.stderr, flush=True)
"""
    env = {
        **os.environ,
        "HF_HOME": str(hf_home),
        "VOXCPM_MPS_DTYPE": "bfloat16",
    }
    subprocess.run([str(voxcpm_venv / "bin/python"), "-c", worker, json.dumps(todo)],
                   env=env, stdout=sys.stderr, check=True, timeout=max(300, len(todo) * 90))
    return paths


def crossfade_loop(samples: array, target_len: int, fade: int = 1600) -> array:
    if not samples:
        return array("h", [0]) * target_len
    if len(samples) < fade * 3:
        fade = max(1, len(samples) // 6)
    out = array("h", samples)
    while len(out) < target_len:
        tail = out[-fade:]
        head = samples[:fade]
        blended = array("h", (
            max(-32768, min(32767, round(tail[i] * (1.0 - i / fade) + head[i] * (i / fade))))
            for i in range(fade)
        ))
        out = out[:-fade] + blended + samples[fade:]
    return out[:target_len]


def build_room_wav(name: str, cfg: dict, packs_dir: Path, fleurs_dir: Path, out_path: Path) -> None:
    target_len = CAPTURE_RATE * ROOM_SECS
    acc = [0.0] * target_len
    for src in cfg["sources"]:
        if src == "synthetic_room":
            rng = random.Random(hashlib.sha256(name.encode()).digest())
            state = 0.0
            part = array("h")
            for _ in range(target_len):
                state = 0.88 * state + rng.uniform(-1200.0, 1200.0)
                part.append(max(-32768, min(32767, round(state))))
        elif src.startswith("pack:"):
            pack_id = src.split(":", 1)[1]
            takes = sorted((packs_dir / pack_id / "takes").glob("*"))
            audio_take = next((p for p in takes if p.suffix.lower() in (".wav", ".ogg", ".opus", ".mp3", ".flac")), None)
            if audio_take is None:
                raise FileNotFoundError(f"no audio take in {packs_dir / pack_id / 'takes'}")
            raw = decode_any_audio_to_16k(audio_take)
            part = crossfade_loop(raw, target_len)
        elif src.startswith("fleurs:"):
            _, lang, _ = src.split(":", 2)
            # Extract non-wake validation speech from FLEURS for real kitchen background chatter.
            venv_py = DEFAULT_VOXCPM_VENV / "bin/python"
            py = str(venv_py) if venv_py.is_file() else sys.executable
            code = r"""
import io, sys, wave, array as arr
from pathlib import Path
import numpy as np, pyarrow.parquet as pq, soundfile as sf

pf = pq.ParquetFile(Path(sys.argv[1]))
target = int(sys.argv[2])
out_p = Path(sys.argv[3])
buf = []
total = 0
for b in pf.iter_batches(32, columns=["audio"]):
    for r in b.to_pylist():
        a, sr = sf.read(io.BytesIO(r["audio"]["bytes"]), dtype="float32")
        if sr != 16000:
            continue
        rms = float(np.sqrt(np.mean(a * a)) + 1e-9)
        a = np.clip(a * (0.08 / rms), -0.95, 0.95)
        pcm = np.rint(a * 32767.0).astype(np.int16)
        buf.append(pcm)
        buf.append(np.zeros(4800, dtype=np.int16))
        total += len(pcm) + 4800
        if total >= target:
            break
    if total >= target:
        break
joined = np.concatenate(buf)[:target]
with wave.open(str(out_p), "wb") as w:
    w.setparams((1, 2, 16000, len(joined), "NONE", "not compressed"))
    w.writeframes(joined.tobytes())
"""
            with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
                tmp = Path(tf.name)
            try:
                subprocess.run([py, "-c", code, str(fleurs_dir / f"fleurs_{lang}_val.parquet"),
                                str(target_len), str(tmp)], stdout=sys.stderr, check=True, timeout=60)
                part, _ = read_wav_pcm16(tmp, CAPTURE_RATE)
            finally:
                tmp.unlink(missing_ok=True)
        else:
            raise ValueError(f"unknown room source: {src}")
        part = level_rms_dbfs(part, -24.0)
        for i in range(target_len):
            acc[i] += part[i]
    peak = max((abs(x) for x in acc), default=1.0)
    scale = min(1.0, 30000.0 / peak) if peak > 0 else 1.0
    mixed = array("h", (max(-32768, min(32767, round(x * scale))) for x in acc))
    leveled = level_rms_dbfs(mixed, float(cfg["dbfs"]), active_percentile=False)
    write_wav_pcm16(out_path, leveled, CAPTURE_RATE)


def assistant_say_voice(lang: str) -> str:
    return {"en": "Samantha", "he": "Carmit", "ru": "Milena"}[lang]


def prepare_lab(spec_path: Path, fixtures_dir: Path, *, engine: str,
                packs_dir: Path, fleurs_dir: Path, voxcpm_venv: Path,
                voxcpm_cache: Path, hf_home: Path) -> dict:
    spec = load_spec(spec_path)
    fixtures_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(fixtures_dir, 0o700)

    refs = extract_reference_speakers(spec, fleurs_dir, voxcpm_cache / "refs") if engine == "voxcpm2" else {}

    # 1. Build continuous room noise beds at real Kitchen sound levels.
    room_files: dict[str, str] = {}
    for rname, rcfg in spec.get("rooms", {}).items():
        rfile = f"room-{rname}.wav"
        build_room_wav(rname, rcfg, packs_dir, fleurs_dir, fixtures_dir / rfile)
        room_files[rname] = rfile

    # 2. Collect all unique speech synthesis jobs (wake phrases + request clauses).
    synth_jobs: list[dict] = []
    seen_jobs: set[str] = set()

    def queue_part(voice_name: str, text: str, seed: int) -> str:
        jid = f"{voice_name}__{sha256_text(text)[:12]}"
        if jid not in seen_jobs:
            seen_jobs.add(jid)
            synth_jobs.append(dict(
                id=jid,
                voice=voice_name,
                ref_wav=str(refs[voice_name]) if voice_name in refs else None,
                text=text,
                seed=seed,
            ))
        return jid

    step_parts: dict[tuple[str, str], dict] = {}
    for s_idx, scene in enumerate(spec["scenes"]):
        for t_idx, step in enumerate(scene["steps"]):
            seed = int(step["seed"]) if "seed" in step else (100 + s_idx * 17 + t_idx * 3)
            vname = step["voice"]
            wake_id = queue_part(vname, step["wake"], seed) if step.get("wake") else None
            clauses = step["text"].split("|")
            clause_ids = [queue_part(vname, c.strip(), seed + 1 + c_idx) for c_idx, c in enumerate(clauses)]
            step_parts[(scene["id"], step["id"])] = dict(wake=wake_id, clauses=clause_ids)

    if engine == "voxcpm2":
        raw_clips = synthesize_voxcpm_batch(synth_jobs, voxcpm_venv, hf_home, voxcpm_cache / "clip-cache")
    else:
        raw_clips = {}
        say_dir = fixtures_dir / ".say-tmp"
        say_dir.mkdir(exist_ok=True)
        for job in synth_jobs:
            vcfg = spec["voices"][job["voice"]]
            voice = vcfg.get("fallback_say", "Samantha")
            pcm = say_pcm(voice, job["text"], CAPTURE_RATE)
            p = say_dir / f"{job['id']}.wav"
            write_wav_pcm16(p, pcm, CAPTURE_RATE)
            raw_clips[job["id"]] = p

    # 3. Assemble final step WAVs (wake + gap + clauses) and stand-in 24 kHz reply WAVs.
    files: dict[str, str] = {}
    for rfile in room_files.values():
        files[rfile] = sha256_file(fixtures_dir / rfile)

    plan_scenes: list[dict] = []
    say_cache: dict[tuple[str, str], str] = {}
    for scene in spec["scenes"]:
        plan_steps: list[dict] = []
        for step in scene["steps"]:
            parts = step_parts[(scene["id"], step["id"])]
            db = float(step.get("speech_dbfs", -26.0))
            audio = array("h")
            if parts["wake"]:
                wp, _ = read_wav_pcm16(raw_clips[parts["wake"]], CAPTURE_RATE)
                wp = level_rms_dbfs(trim_silence(wp, CAPTURE_RATE), db, active_percentile=True)
                gap = array("h", [0]) * (CAPTURE_RATE * int(step.get("wake_gap_ms", 140)) // 1000)
                audio.extend(wp)
                audio.extend(gap)
            if step.get("tap"):
                # A hand leaves the screen before the person speaks.
                audio.extend(array("h", [0]) * (CAPTURE_RATE * TAP_GAP_MS // 1000))
            from_ms = len(audio) * 1000 // CAPTURE_RATE
            pause_ms = int(step.get("pause_ms", 0))
            for idx, cid in enumerate(parts["clauses"]):
                if idx > 0 and pause_ms > 0:
                    audio.extend(array("h", [0]) * (CAPTURE_RATE * pause_ms // 1000))
                cp, _ = read_wav_pcm16(raw_clips[cid], CAPTURE_RATE)
                cp = level_rms_dbfs(trim_silence(cp, CAPTURE_RATE), db, active_percentile=True)
                audio.extend(cp)
            until_ms = len(audio) * 1000 // CAPTURE_RATE
            wav_name = f"step-{scene['id']}-{step['id']}.wav"
            write_wav_pcm16(fixtures_dir / wav_name, audio, CAPTURE_RATE)
            files[wav_name] = sha256_file(fixtures_dir / wav_name)

            si = step.get("stand_in") or {}
            reply_obj: dict = {
                "heard": step["text"].replace("|", " "),
                "calls": si.get("calls", []),
                "think_ms": int(si.get("think_ms", 260)),
                "stall_ms": int(si.get("stall_ms", 0)),
                "hang_after_tools": bool(si.get("hang_after_tools", False)),
                "ignore": bool(si.get("ignore", False)),
            }
            if si.get("chunk_delay_ms") is not None:
                reply_obj["chunk_delay_ms"] = int(si["chunk_delay_ms"])
            for part in ("pre_tool_say", "say", "announce"):
                if not si.get(part):
                    continue
                skey = (scene["lang"], si[part])
                if skey not in say_cache:
                    sname = f"reply-{scene['lang']}-{sha256_text(si[part])[:10]}.wav"
                    rp = level_rms_dbfs(say_pcm(assistant_say_voice(scene["lang"]), si[part], SPEAKER_RATE), -20.0)
                    write_wav_pcm16(fixtures_dir / sname, rp, SPEAKER_RATE)
                    files[sname] = sha256_file(fixtures_dir / sname)
                    say_cache[skey] = sname
                reply_obj[part] = {"wav": say_cache[skey], "text": si[part]}

            plan_steps.append(dict(
                id=step["id"],
                wav=wav_name,
                from_ms=from_ms,
                until_ms=until_ms,
                after=step["after"],
                ms=int(step["ms"]),
                patience_ms=int(step["patience_ms"]),
                tap=bool(step.get("tap")),
                after_stage_close=bool(step.get("after_stage_close")),
                reply=reply_obj,
            ))

        plan_scene: dict = dict(
            id=scene["id"],
            room=room_files[scene["room"]] if scene.get("room") else None,
            connect_ms=int(scene.get("connect_ms", 250)),
            steps=plan_steps,
        )
        if scene.get("music_dbfs") is not None:
            plan_scene["music_dbfs"] = float(scene["music_dbfs"])
        if scene.get("wake_preset"):
            plan_scene["wake_preset"] = scene["wake_preset"]
        if scene.get("duration_ms") is not None:
            plan_scene["duration_ms"] = int(scene["duration_ms"])
        plan_scenes.append(plan_scene)

    shutil.rmtree(fixtures_dir / ".say-tmp", ignore_errors=True)
    wanted_sounds = {st.get("expect", {}).get("sound") for s in spec["scenes"] for st in s["steps"]} - {None}
    manifest = dict(
        take_ms={pack: take_lengths(packs_dir / pack) for pack in sorted(wanted_sounds)},
        version=spec["version"],
        profile=spec["profile"],
        engine=engine,
        spec_sha256=sha256_file(spec_path),
        files=files,
        plan_scenes=plan_scenes,
    )
    (fixtures_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True), encoding="utf-8")
    return dict(
        status="ready",
        engine=engine,
        scenes=len(plan_scenes),
        files=len(files),
        manifest_sha256=sha256_file(fixtures_dir / "manifest.json"),
    )


def verify_manifest(spec_path: Path, fixtures_dir: Path) -> tuple[dict, dict]:
    spec = load_spec(spec_path)
    mpath = fixtures_dir / "manifest.json"
    if not mpath.is_file() or mpath.is_symlink():
        raise ValueError("missing fixtures manifest.json")
    manifest = json.loads(mpath.read_text(encoding="utf-8"))
    if manifest.get("spec_sha256") != sha256_file(spec_path):
        raise ValueError("fixtures manifest does not match spec")
    for fname, expected_sha in manifest["files"].items():
        p = fixtures_dir / fname
        if not p.is_file() or p.is_symlink() or sha256_file(p) != expected_sha:
            raise ValueError(f"corrupt or missing fixture file: {fname}")
    return spec, manifest


def slice_wav(src: Path, dst: Path, start_ms: int, end_ms: int) -> bool:
    pcm, rate = read_wav_pcm16(src)
    lo = max(0, min(len(pcm), start_ms * rate // 1000))
    hi = max(lo, min(len(pcm), end_ms * rate // 1000))
    seg = pcm[lo:hi]
    if len(seg) < rate // 20:
        return False
    write_wav_pcm16(dst, seg, rate)
    return True


def audit_inputs(spec_path: Path, fixtures_dir: Path, asr_dir: Path, redact: bool = False) -> dict:
    spec, manifest = verify_manifest(spec_path, fixtures_dir)
    asr = D["check_asr"](asr_dir)
    by_scene = {s["id"]: s for s in manifest["plan_scenes"]}
    rows = []
    stand_in_rows = []
    checked_replies: set[tuple[str, str, str | None]] = set()
    with tempfile.TemporaryDirectory(prefix="quack-lab-audit-") as tmp:
        tmp_wav = Path(tmp) / "seg.wav"
        for scene in spec["scenes"]:
            ps = by_scene[scene["id"]]
            psteps = {st["id"]: st for st in ps["steps"]}
            for step in scene["steps"]:
                pst = psteps[step["id"]]
                wav_path = fixtures_dir / pst["wav"]
                # 1. Audit wake phrase [0, from_ms] if present.
                wake_ok = True
                wake_tokens = None
                if step.get("wake") and pst["from_ms"] > 0:
                    ok_w = slice_wav(wav_path, tmp_wav, 0, pst["from_ms"])
                    wake_tokens = D["decode"](asr, tmp_wav, "en") if ok_w else []
                    wake_ok = "quack" in set(wake_tokens)
                # 2. Transcribe ONLY the request portion [from_ms, until_ms] in the request language.
                ok_slice = slice_wav(wav_path, tmp_wav, max(0, pst["from_ms"] - 80), pst["until_ms"] + 80)
                heard = D["decode"](asr, tmp_wav, scene["lang"]) if ok_slice else []
                expected = D["words"](step["text"].replace("|", " "))
                terms = step.get("intent_terms", [])
                heard_set = set(heard)
                preserved = wake_ok and (all(any(t in heard_set for t in group) for group in terms) if terms else bool(heard))
                row = dict(
                    scene=scene["id"],
                    step=step["id"],
                    lang=scene["lang"],
                    voice=step["voice"] if not redact else "redacted",
                    reference_words=len(expected),
                    heard_words=len(heard),
                    edits=D["distance"](expected, heard),
                    wake_preserved=wake_ok,
                    intent_preserved=preserved,
                )
                if not redact:
                    row["heard_tokens"] = heard
                    if wake_tokens is not None:
                        row["wake_tokens"] = wake_tokens
                rows.append(row)
                # 3. Audit stand-in reply WAV so a mumbled stand-in voice never masquerades as a Quack bug.
                say_obj = (pst.get("reply") or {}).get("say")
                expect = step.get("expect") or {}
                wanted = expect.get("sound") or expect.get("speech_regex") or " / ".join(expect.get("says", []))
                if say_obj and wanted:
                    ckey = (say_obj["wav"], scene["lang"], wanted)
                    if ckey not in checked_replies:
                        checked_replies.add(ckey)
                        rtoks = D["decode"](asr, fixtures_dir / say_obj["wav"], scene["lang"])
                        if expect.get("sound") and expect.get("announced", True):
                            rok = valid_announcement_tokens(expect["sound"], scene["lang"], rtoks)
                        elif expect.get("speech_regex"):
                            rok = bool(re.search(expect["speech_regex"], " ".join(rtoks)))
                        elif expect.get("says"):
                            rok = says_only(expect["says"], scene["lang"], rtoks)
                        else:
                            rok = True
                        srow = dict(scene=scene["id"], step=step["id"], lang=scene["lang"],
                                    wav=say_obj["wav"], ok=rok)
                        if not redact:
                            srow["reply_tokens"] = rtoks
                        stand_in_rows.append(srow)
    passed = sum(1 for r in rows if r["intent_preserved"])
    reply_ok = all(r["ok"] for r in stand_in_rows)
    return dict(
        suite="quack-lab-input-audit",
        status="pass" if (passed == len(rows) and reply_ok) else "fail",
        spec_sha256=manifest["spec_sha256"],
        manifest_sha256=sha256_file(fixtures_dir / "manifest.json"),
        asr_sha256=D["ASR_SHA"],
        passed=passed,
        total=len(rows),
        stand_in_replies_passed=sum(1 for r in stand_in_rows if r["ok"]),
        stand_in_replies_total=len(stand_in_rows),
        turns=rows,
        stand_in_replies=stand_in_rows,
    )


def names_only_subject(subject: str, lang: str, tokens: list[str]) -> bool:
    prefix = "[ולבהכמש]{0,3}" if lang == "he" else ""
    named = {
        kind for kind, forms in SUBJECTS.items() for tok in tokens
        if lang in forms and re.fullmatch(f"{prefix}(?:{forms[lang]})", tok)
    }
    return named == {subject}


def says_only(phrases: list[str], lang: str, tokens: list[str]) -> bool:
    """The reply says one of `phrases`, adds at most three words, and names no animal."""
    named = {kind for kind, forms in SUBJECTS.items() if kind != "other"
             for tok in tokens if re.fullmatch(forms[lang], tok)}
    if named:
        return False

    def close(heard: str, wanted: str) -> bool:
        if lang != "he":
            return heard == wanted
        heard, wanted = D["by_ear"](heard), D["by_ear"](wanted)
        # The recognizer drops or voices a consonant in short Hebrew replies: "ברס פתוח" for "ברז פתוח".
        return heard == wanted or len(wanted) >= 4 and D["distance"](heard, wanted) <= 1

    for phrase in phrases:
        size = len(D["words"](phrase))
        if len(tokens) <= size + 3 and any(
                close(" ".join(tokens[at:at + n]), phrase)
                for n in {size, max(1, size - 1)} for at in range(len(tokens) - n + 1)):
            return True
    return False


def valid_announcement_tokens(subject: str, lang: str, tokens: list[str]) -> bool:
    if not tokens:
        return False
    if not D["sound_intro_audio_valid"](tokens):
        return False
    part = D["presented_part"](lang, tokens)
    if set(part) & D["NOT_AN_INTRO"][lang]:
        return False
    title = HE_TITLES.get(subject) if lang == "he" else None
    return names_only_subject(subject, lang, part) or (
        title is not None and D["sounds_like_here_is"](title, tokens))


def _voice_intervals(events: list[dict], lo_ms: int, hi_ms: int) -> list[tuple[int, int]]:
    """Extract [start_ms, end_ms] intervals where `voice_now` is true within [lo_ms, hi_ms]."""
    active = False
    start = None
    out: list[tuple[int, int]] = []
    for ev in events:
        if ev["kind"] != "voice_now":
            continue
        t = int(ev["ms"])
        val = bool(ev["value"])
        if t < lo_ms:
            active = val
            if active:
                start = lo_ms
            continue
        if t > hi_ms:
            break
        if val and not active:
            active = True
            start = t
        elif not val and active:
            active = False
            if start is not None and t > start:
                out.append((start, t))
            start = None
    if active and start is not None and hi_ms > start:
        out.append((start, hi_ms))
    return out


def _state_at(events: list[dict], kind: str, at_ms: int, default=None):
    val = default
    for ev in events:
        if ev["kind"] == kind and int(ev["ms"]) <= at_ms:
            val = ev["value"]
    return val


def _events_in(events: list[dict], kind: str, lo_ms: int, hi_ms: int) -> list[dict]:
    return [ev for ev in events if ev["kind"] == kind and lo_ms <= int(ev["ms"]) < hi_ms]


def grade_scene(scene_spec: dict, record: dict, speaker_wav: Path | None,
                asr_root: Path | None, *, take_ms: dict | None = None, redact: bool = False) -> dict:
    """Grade one scene purely from what a person in the room heard and saw."""
    events = record.get("events", [])
    said = {s["id"]: s for s in record.get("said", [])}
    end_ms = int(record.get("ticks", 0)) * 20
    scene_issues: list[str] = []

    if int(record.get("hw_nonzero_samples", 0)) != 0:
        scene_issues.append("hw_audio_leak")
    if record.get("aec_active") is False:
        scene_issues.append("aec_inactive")
    if int(record.get("state_overlap_ms", 0)) > 0:
        scene_issues.append("voice_sound_overlap")

    # Grade persisted zero-PII TurnTraces so silent withdrawals, suppressed announcements,
    # leaked tool syntax, and 0 ms tool failures can never pass full-path validation.
    withdraw_expected = any(
        (st.get("expect") or {}).get("withdraw_expected") for st in scene_spec.get("steps", [])
    )
    failed_tools: list[dict] = []
    saw_playing_sound_withdrawal = False
    for trace in record.get("traces", []):
        trace_tools = trace.get("tools", [])
        trace_has_sound = any(str(t.get("tool", "")).startswith("sounds.") for t in trace_tools)
        trace_started_sound = any(
            t.get("tool") in ("sounds.play", "sounds.replay", "sounds.different")
            and t.get("ok") is True
            and t.get("status") in ("playing", "replaying", "playing_alternate")
            for t in trace_tools
        )
        if trace.get("error_kind") == "sound_unannounced":
            if trace_started_sound:
                saw_playing_sound_withdrawal = True
            if not withdraw_expected:
                scene_issues.append("sound_withdrawn")
        # Suppressing post-tool speech after a substantive pre-tool intro is intended deduplication;
        # suppressing it when nothing spoke pre-tool kills the only announcement.
        if (
            trace.get("duplicate_leadin_suppressed") is True
            and trace_has_sound
            and int(trace.get("audio_chunks_pre_tool", 0)) == 0
        ):
            scene_issues.append("announcement_suppressed")
        if trace.get("tool_speech_blocked") is True:
            scene_issues.append("tool_speech_blocked")
        for tool in trace_tools:
            if tool.get("ok") is False and tool.get("status") != "superseded":
                scene_issues.append("tool_error")
                failed_tools.append(dict(
                    tool=tool.get("tool", "unknown"),
                    error_code=tool.get("error_code") or tool.get("status") or "error",
                    duration_ms=int(tool.get("duration_ms", 0)),
                ))
    if withdraw_expected and not saw_playing_sound_withdrawal:
        scene_issues.append("expected_withdrawal_not_observed")

    # False-wake / quiet-kitchen control scene (no spoken steps).
    if scene_spec.get("expect_wake") is False or not scene_spec["steps"]:
        max_wakes = max((int(ev["value"]) for ev in events if ev["kind"] == "wakes"), default=0)
        any_voice = any(ev["kind"] == "voice_now" and ev["value"] is True for ev in events)
        any_sound = any(ev["kind"] == "sound" and ev["value"] is not None for ev in events)
        if max_wakes > 0:
            scene_issues.append("false_wake")
        if any_voice or any_sound:
            scene_issues.append("unexpected_speaker_audio")
        return dict(
            scene=scene_spec["id"],
            lang=scene_spec["lang"],
            category=scene_spec.get("category", "false_wake"),
            status="pass" if not scene_issues else "fail",
            issues=sorted(set(scene_issues)),
            complaints=sorted(k for k, codes in LAB_COMPLAINTS.items() if set(scene_issues) & codes),
            wakes=max_wakes,
            state_overlap_ms=int(record.get("state_overlap_ms", 0)),
            steps=[],
        )

    lang = scene_spec["lang"]
    step_specs = scene_spec["steps"]
    ordered_said = record.get("said", [])
    prev_take: int | None = None
    step_results: list[dict] = []

    with tempfile.TemporaryDirectory(prefix="quack-lab-grade-") as tmp:
        tmp_seg = Path(tmp) / "spk.wav"
        for idx, sspec in enumerate(step_specs):
            sid = sspec["id"]
            expect = sspec.get("expect", {})
            issues: list[str] = list(scene_issues) if idx == 0 else []
            srow = said.get(sid)
            if srow is None:
                issues.append("waited_in_vain")
                missing_row = dict(id=sid, status="fail", issues=sorted(set(issues)), response_ms=None)
                if expect.get("interrupt_max_ms") is not None:
                    missing_row["post_interruption_recovery"] = dict(
                        cutoff_ok=False, context_preserved=False, no_repeat_bleed=False,
                        request_completed=False, recovered_cleanly=False,
                    )
                step_results.append(missing_row)
                continue

            from_ms = int(srow["from_ms"])
            until_ms = int(srow["until_ms"])
            win_hi = int(ordered_said[idx + 1]["from_ms"]) if idx + 1 < len(ordered_said) else end_ms
            if srow.get("waited_in_vain"):
                issues.append("waited_in_vain")

            wakes_before = int(_state_at(events, "wakes", max(0, from_ms - 1200), 0))
            next_has_wake = idx + 1 < len(step_specs) and bool(step_specs[idx + 1].get("wake"))
            wakes_hi = max(until_ms, win_hi - 1400) if next_has_wake else win_hi
            wakes_after = int(_state_at(events, "wakes", wakes_hi, wakes_before))
            if sspec.get("wake") and wakes_after <= wakes_before:
                issues.append("missed_wake")
            if expect.get("no_rewake") and wakes_after > wakes_before:
                issues.append("session_dropped")

            if any(ev["value"] for ev in _events_in(events, "voice_error", from_ms, win_hi)):
                issues.append("voice_error")

            # Interruption cutoff measurement (Complaint #5): require sustained silence (>= 160 ms)
            # so a 20 ms inter-syllable dip in the old reply never masquerades as stopping early.
            interrupt_ms = None
            cutoff_end_ms = None
            if expect.get("interrupt_max_ms") is not None:
                was_talking = bool(_state_at(events, "voice_now", from_ms, False))
                if was_talking:
                    v_evs = _events_in(events, "voice_now", from_ms, win_hi)
                    for i_ev, ev in enumerate(v_evs):
                        if ev["value"] is False:
                            drop_t = int(ev["ms"])
                            next_t = int(v_evs[i_ev + 1]["ms"]) if i_ev + 1 < len(v_evs) else win_hi
                            if next_t - drop_t >= 160:
                                cutoff_end_ms = drop_t
                                interrupt_ms = drop_t - from_ms
                                break
                    if interrupt_ms is None:
                        issues.append("slow_or_missed_interrupt")
                    elif interrupt_ms > int(expect["interrupt_max_ms"]):
                        issues.append("slow_or_missed_interrupt")

            # Sound events in this step (inspect ALL sound events to catch stale/wrong bleed).
            sound_evs = [ev for ev in _events_in(events, "sound", from_ms, win_hi) if ev["value"] is not None]
            take_evs = [ev for ev in _events_in(events, "sound_take", from_ms, win_hi) if ev["value"] is not None]
            played_sound = sound_evs[0]["value"] if sound_evs else None
            sound_start_ms = int(sound_evs[0]["ms"]) if sound_evs else None
            played_take = take_evs[0]["value"] if take_evs else None

            if expect.get("no_sound") and sound_evs:
                issues.append("unrequested_sound")
            if expect.get("sound"):
                want_sound = expect["sound"]
                if not sound_evs:
                    issues.append("missing_sound")
                elif any(ev["value"] != want_sound for ev in sound_evs):
                    issues.append("wrong_sound")
                if expect.get("same_take") and prev_take is not None and played_take is not None and played_take != prev_take:
                    issues.append("wrong_take")
                if expect.get("different_take") and prev_take is not None and played_take is not None and played_take == prev_take:
                    issues.append("wrong_take")
                if played_take is not None:
                    prev_take = played_take
                    lengths = (take_ms or {}).get(played_sound) or []
                    ended = next((int(ev["ms"]) for ev in _events_in(events, "sound", sound_start_ms, win_hi)
                                  if ev["value"] is None), None)
                    if ended is not None and played_take < len(lengths) \
                            and ended - sound_start_ms < lengths[played_take] - CUT_SHORT_MS:
                        issues.append("sound_cut_short")

            # Music state check.
            music_stop_ms = None
            if expect.get("music_stopped"):
                stops = [int(ev["ms"]) for ev in _events_in(events, "music", from_ms, win_hi) if ev["value"] is False]
                final_music = _state_at(events, "music", win_hi, False)
                was_playing = _state_at(events, "music", from_ms, False)
                if was_playing and not stops:
                    issues.append("music_not_stopped")
                elif final_music is True:
                    issues.append("music_not_stopped")
                elif stops:
                    music_stop_ms = stops[0]

            # Timer state check.
            if expect.get("timer_secs") is not None:
                want_dur = int(expect["timer_secs"])
                timers_after = _state_at(events, "timers", win_hi, []) or []
                if want_dur not in timers_after:
                    issues.append("missing_timer")

            # Canvas state check (games, reference boards, and standalone pictures).
            canvas_start_ms = None
            canvas_round_ms = None
            if expect.get("canvas_active") or expect.get("canvas_pack") or expect.get("canvas_tier") or expect.get("canvas_round_index") is not None:
                c_evs = [ev for ev in _events_in(events, "canvas_active", from_ms, win_hi) if ev["value"] is True]
                c_final = bool(_state_at(events, "canvas_active", win_hi, False))
                if c_evs:
                    canvas_start_ms = int(c_evs[0]["ms"])
                elif not c_final:
                    issues.append("missing_canvas")
                if expect.get("canvas_round_index") is not None:
                    want_r = int(expect["canvas_round_index"])
                    r_evs = [ev for ev in _events_in(events, "canvas_round_index", from_ms, win_hi) if ev["value"] == want_r]
                    if r_evs:
                        canvas_round_ms = int(r_evs[0]["ms"])
                    if _state_at(events, "canvas_round_index", win_hi, None) != want_r:
                        issues.append("wrong_canvas_round")
                if expect.get("canvas_pack"):
                    packs_seen = [ev["value"] for ev in _events_in(events, "canvas_pack", from_ms, win_hi) if ev["value"]]
                    final_pack = _state_at(events, "canvas_pack", win_hi, None)
                    if expect["canvas_pack"] not in packs_seen and final_pack != expect["canvas_pack"]:
                        issues.append("wrong_canvas_pack")
                if expect.get("canvas_tier"):
                    tiers_seen = [ev["value"] for ev in _events_in(events, "canvas_tier", from_ms, win_hi) if ev["value"]]
                    final_tier = _state_at(events, "canvas_tier", win_hi, None)
                    tier_ok = expect["canvas_tier"] in tiers_seen or final_tier == expect["canvas_tier"]
                    # In $0 offline stand_in mode without cloud visual keys, canvas.picture starts
                    # in tier="drawing"/render="loading" and can flip to tier="error" (visual_unconfigured)
                    # before the 20 ms witness poll ticks. Accept that transition only when the persisted
                    # TurnTrace proves canvas.show started a picture in loading state and failed solely on
                    # visual_unconfigured.
                    if not tier_ok and expect["canvas_tier"] == "drawing":
                        traces = record.get("traces", [])
                        started_pic = any(
                            isinstance(tr.get("canvas"), dict)
                            and tr["canvas"].get("picture") is True
                            and tr["canvas"].get("render") == "loading"
                            and any(
                                t.get("tool") == "canvas.show" and t.get("ok") is True and t.get("status") == "started"
                                for t in tr.get("tools", [])
                            )
                            for tr in traces
                        )
                        unconfigured_only = all(
                            tr["canvas"].get("picture_failure") in (None, "visual_unconfigured")
                            for tr in traces
                            if isinstance(tr.get("canvas"), dict)
                        )
                        tier_ok = started_pic and unconfigured_only and "error" in tiers_seen
                    if not tier_ok:
                        issues.append("wrong_canvas_tier")

            # Voice intervals for this step (strictly after the interrupted reply fell silent).
            search_lo = (cutoff_end_ms + 80) if cutoff_end_ms is not None else from_ms
            voice_spans = _voice_intervals(events, search_lo, win_hi)
            if expect.get("no_speech"):
                if voice_spans:
                    issues.append("unexpected_speaker_audio")
                next_st = step_specs[idx + 1] if idx + 1 < len(step_specs) else None
                next_lead = 1400 if (next_st and next_st.get("wake")) else (
                    TAP_GAP_MS + 100 if (next_st and next_st.get("tap")) else 0
                )
                mic_hi = max(until_ms, win_hi - next_lead)
                if _state_at(events, "microphone", from_ms, None) == "Stream" or any(
                    ev["value"] == "Stream" for ev in _events_in(events, "microphone", from_ms, mic_hi)
                ):
                    issues.append("unexpected_speaker_audio")

            # Announcement check BEFORE sound + Whisper audit on actual speaker WAV (Complaint #3).
            # Group only the contiguous trailing speech immediately preceding sound onset (ending
            # within 1,200 ms of sound onset, bridging <= 450 ms intra-sentence pauses) so detached
            # pre-tool filler ("Sure!") spoken before the tool call can neither mask a missing
            # intro nor inflate/disguise the introduction latency.
            asr_tokens = None
            announcement_spans: list[tuple[int, int]] = []
            if expect.get("sound") and expect.get("announced", True) and played_sound is not None and sound_start_ms is not None:
                pre_spans = [(a, min(b, sound_start_ms)) for a, b in voice_spans if a < sound_start_ms]
                if pre_spans and sound_start_ms - pre_spans[-1][1] <= 1200:
                    announcement_spans = [pre_spans[-1]]
                    for prev_a, prev_b in reversed(pre_spans[:-1]):
                        if announcement_spans[0][0] - prev_b <= 450:
                            announcement_spans.insert(0, (prev_a, prev_b))
                        else:
                            break
                overlap_spans = [(a, b) for a, b in voice_spans if a < sound_start_ms and b > sound_start_ms + 40]
                if overlap_spans:
                    issues.append("voice_sound_overlap")
                if not announcement_spans:
                    issues.append("unannounced_sound")
                elif asr_root:
                    lo_s, hi_s = announcement_spans[0][0], announcement_spans[-1][1]
                    if speaker_wav and slice_wav(speaker_wav, tmp_seg, max(0, lo_s - 40), min(sound_start_ms, hi_s + 80)):
                        asr_tokens = D["decode"](asr_root, tmp_seg, lang)
                        if not valid_announcement_tokens(expect["sound"], lang, asr_tokens):
                            issues.append("bad_announcement_audio")
                    else:
                        issues.append("unannounced_sound")

            # Non-sound spoken reply verification via Whisper (and WAV presence when ASR is configured).
            if expect.get("speech_regex") or expect.get("says") or expect.get("speech_required"):
                if not voice_spans:
                    issues.append("missing_speech")
                elif asr_root:
                    lo_s, hi_s = voice_spans[0][0], voice_spans[-1][1]
                    if speaker_wav and slice_wav(speaker_wav, tmp_seg, max(0, lo_s - 40), hi_s + 40):
                        if expect.get("speech_regex") or expect.get("says"):
                            asr_tokens = D["decode"](asr_root, tmp_seg, lang)
                            if not (says_only(expect["says"], lang, asr_tokens) if expect.get("says")
                                    else re.search(expect["speech_regex"], " ".join(asr_tokens))):
                                issues.append("wrong_speech_audio")
                    else:
                        issues.append("missing_speech")

            # Caller-side response latency (from end of user speech to first audible useful response).
            # For announced sound turns, anchor voice latency to the actual announcement span so
            # pre-tool filler cannot disguise a slow or unannounced recording.
            useful_candidates = []
            if expect.get("sound") and expect.get("announced", True):
                if announcement_spans:
                    useful_candidates.append(announcement_spans[0][0])
            elif voice_spans:
                useful_candidates.append(voice_spans[0][0])
            if sound_start_ms is not None:
                useful_candidates.append(sound_start_ms)
            if canvas_start_ms is not None and expect.get("canvas_active"):
                useful_candidates.append(canvas_start_ms)
            if canvas_round_ms is not None and expect.get("canvas_round_index") is not None:
                useful_candidates.append(canvas_round_ms)
            if expect.get("silent_ok") and music_stop_ms is not None:
                useful_candidates.append(music_stop_ms)
            response_ms = (min(useful_candidates) - until_ms) if useful_candidates else None
            if response_ms is not None:
                if response_ms < -350:
                    issues.append("premature_response")
                elif response_ms > RESPONSE_P95_MS:
                    issues.append("slow_response")
            elif not expect.get("silent_ok"):
                issues.append("missing_speech")

            if expect.get("compound") and (set(issues) & {"music_not_stopped", "missing_sound", "missing_timer", "unannounced_sound", "wrong_sound"}):
                issues.append("compound_incomplete")

            step_row = dict(
                id=sid,
                status="pass" if not issues else "fail",
                issues=sorted(set(issues)),
                response_ms=response_ms,
                interrupt_ms=interrupt_ms,
                played_sound=played_sound,
                played_take=played_take,
            )
            if expect.get("interrupt_max_ms") is not None:
                prev_expect = step_specs[idx - 1].get("expect", {}) if idx > 0 else {}
                prev_sound = prev_expect.get("sound")
                stale_prev_sound = bool(
                    prev_sound and prev_sound != expect.get("sound")
                    and any(ev["value"] == prev_sound for ev in sound_evs)
                )
                late_pre_cutoff_bleed = bool(
                    cutoff_end_ms is not None
                    and any(ev["value"] is True for ev in _events_in(events, "voice_now", cutoff_end_ms, min(win_hi, cutoff_end_ms + 80)))
                )
                cutoff_ok = interrupt_ms is not None and interrupt_ms <= int(expect["interrupt_max_ms"])
                ctx_ok = not (set(issues) & {"session_dropped", "missed_wake", "waited_in_vain"})
                no_bleed = (
                    not stale_prev_sound
                    and not late_pre_cutoff_bleed
                    and not (set(issues) & {
                        "voice_sound_overlap", "sound_withdrawn", "bad_announcement_audio",
                        "wrong_speech_audio", "wrong_sound", "unrequested_sound",
                        "wrong_canvas_pack", "wrong_canvas_tier", "unexpected_speaker_audio",
                    })
                )
                req_ok = not (set(issues) - {"slow_or_missed_interrupt"}) and not stale_prev_sound
                step_row["post_interruption_recovery"] = dict(
                    cutoff_ok=cutoff_ok,
                    context_preserved=ctx_ok,
                    no_repeat_bleed=no_bleed,
                    request_completed=req_ok,
                    recovered_cleanly=bool(cutoff_ok and ctx_ok and no_bleed and req_ok),
                )
            if not redact and asr_tokens is not None:
                step_row["speaker_tokens"] = asr_tokens
            step_results.append(step_row)

    all_issues = sorted({code for st in step_results for code in st["issues"]} | set(scene_issues))
    scene_row = dict(
        scene=scene_spec["id"],
        lang=lang,
        category=scene_spec.get("category", "general"),
        status="pass" if not all_issues else "fail",
        issues=all_issues,
        complaints=sorted(k for k, codes in LAB_COMPLAINTS.items() if set(all_issues) & codes),
        wakes=max((int(ev["value"]) for ev in events if ev["kind"] == "wakes"), default=0),
        state_overlap_ms=int(record.get("state_overlap_ms", 0)),
        worst_lag_ms=int(record.get("worst_lag_ms", 0)),
        steps=step_results,
    )
    if failed_tools:
        scene_row["failed_tools"] = failed_tools
    return scene_row


def compare_runs(ref_report: dict, cand_report: dict, *, allow_spec_diff: bool = False) -> dict:
    """Compare a full-path candidate lab report against a reference report with hard UX + board gates."""
    return FORENSICS["compare_lab_runs"](
        ref_report, cand_report, hard_ux_blockers=HARD_UX_BLOCKERS, allow_spec_diff=allow_spec_diff,
    )


def grade_run(spec_path: Path, fixtures_dir: Path, out_dir: Path, asr_dir: Path | None,
              *, provider: str = "stand_in", redact: bool = False,
              board_meta: dict | None = None) -> dict:
    try:
        spec, manifest = verify_manifest(spec_path, fixtures_dir)
        asr = D["check_asr"](asr_dir) if asr_dir else None
        raw_record = json.loads((out_dir / "record.json").read_text(encoding="utf-8"))
        if isinstance(raw_record, dict) and isinstance(raw_record.get("records"), list):
            records = raw_record["records"]
            verified_synthetic = raw_record.get("synthetic_lab") is True
            record_redacted = raw_record.get("redacted") is not False
            rec_board_meta = raw_record.get("board_meta") if isinstance(raw_record.get("board_meta"), dict) else None
        elif isinstance(raw_record, list):
            # Legacy/unprovenanced record list: default-deny synthetic forensics export and leave board_meta unbound.
            records = raw_record
            verified_synthetic = False
            record_redacted = False
            rec_board_meta = None
        else:
            raise ValueError(f"invalid record.json payload in {out_dir}")
        effective_redact = (redact is not False) or record_redacted
        # Never synthesize today's board digests onto pre-board legacy records: rely strictly on recorded board_meta.
        bmeta = rec_board_meta if isinstance(rec_board_meta, dict) else (board_meta if isinstance(board_meta, dict) else None)
        spec_by_id = {s["id"]: s for s in spec["scenes"]}
        plan_by_id = {s["id"]: s for s in manifest.get("plan_scenes", [])}
        graded = []
        for r in records:
            sid = FORENSICS["validate_safe_scene_id"](r.get("scene"))
            sspec = spec_by_id[sid]
            spk = out_dir / f"{sid}.speaker.wav"
            row = grade_scene(sspec, r, spk if spk.is_file() else None, asr,
                              take_ms=manifest.get("take_ms"), redact=effective_redact)
            forensics = FORENSICS["export_failing_scene_forensics"](
                out_dir=out_dir, scene_row=row, record=r,
                speaker_wav=spk if spk.is_file() else None,
                plan_scene=plan_by_id.get(sid), fixtures_dir=fixtures_dir,
                redact=effective_redact, synthetic_lab=verified_synthetic,
            )
            if forensics:
                row["forensics"] = forensics
            graded.append(row)

        passed = sum(1 for g in graded if g["status"] == "pass")
        complaints = Counter(c for g in graded for c in g["complaints"])
        latencies = [st["response_ms"] for g in graded for st in g["steps"]
                     if st.get("response_ms") is not None and not set(st["issues"]) - {"slow_response"}]
        interrupts = [st["interrupt_ms"] for g in graded for st in g["steps"]
                      if st.get("interrupt_ms") is not None]
        rec_steps = [st["post_interruption_recovery"] for g in graded for st in g["steps"]
                     if isinstance(st.get("post_interruption_recovery"), dict)]
        recovery_summary = dict(
            attempted=len(rec_steps),
            cutoff_ok=sum(1 for x in rec_steps if x["cutoff_ok"]),
            context_preserved=sum(1 for x in rec_steps if x["context_preserved"]),
            no_repeat_bleed=sum(1 for x in rec_steps if x["no_repeat_bleed"]),
            recovered_cleanly=sum(1 for x in rec_steps if x["recovered_cleanly"]),
            recovery_rate=(round(sum(1 for x in rec_steps if x["recovered_cleanly"]) / len(rec_steps), 4)
                           if rec_steps else None),
        )
        return dict(
            suite="quack-household-lab",
            provider=provider,
            status="pass" if passed == len(graded) and graded else "fail",
            spec_sha256=manifest["spec_sha256"],
            manifest_sha256=sha256_file(fixtures_dir / "manifest.json"),
            grader_sha256=sha256_file(Path(__file__)),
            asr_sha256=D["ASR_SHA"] if asr else None,
            board=bmeta.get("board") if bmeta else None,
            board_preset=bmeta.get("board_preset") if bmeta else None,
            board_profile_sha256=bmeta.get("profile_sha256") if bmeta else None,
            board_htf_sha256=bmeta.get("htf_sha256") if bmeta else None,
            redacted=effective_redact,
            passed=passed,
            total=len(graded),
            complaints=dict(complaints),
            response_ms=D["stats"](latencies),
            interrupt_ms=D["stats"](interrupts),
            post_interruption_recovery=recovery_summary,
            scenes=graded,
        )
    finally:
        FORENSICS["cleanup_all_raw_forensics"](out_dir)


def run_lab(spec_path: Path, fixtures_dir: Path, out_dir: Path, *, provider: str,
            packs_dir: Path, auth_state: Path | None, asr_dir: Path | None,
            scene_filter: list[str] | None, parallel: int, redact: bool,
            allow_holdout_live: bool = False, board: str | None = None,
            board_preset: str | None = None, board_profile: Path | None = None) -> dict:
    if redact and provider != "stand_in" and not allow_holdout_live:
        raise ValueError("refusing to send redacted holdout audio to a live cloud provider without --allow-holdout-live")
    spec, manifest = verify_manifest(spec_path, fixtures_dir)
    if provider != "stand_in":
        if parallel > 1:
            raise ValueError("live provider runs require --parallel 1 to protect single-use OAuth refresh tokens")
        if auth_state is None or not (auth_state / "ai-auth.json").is_file():
            raise ValueError("live provider run requires --auth-state containing ai-auth.json")

    selected_ids = set(scene_filter) if scene_filter else None
    spec_by_id = {s["id"]: s for s in spec["scenes"]}
    plan_scenes = []
    for ps in manifest["plan_scenes"]:
        sspec = spec_by_id[ps["id"]]
        if provider != "stand_in" and sspec.get("stand_in_only"):
            continue
        if selected_ids is not None and ps["id"] not in selected_ids:
            continue
        plan_scenes.append(ps)
    if not plan_scenes:
        raise ValueError("no matching scenes to run")

    binfo = FORENSICS["resolve_lab_board_profile"](
        ROOT, board=board, board_preset=board_preset, board_profile=board_profile
    )
    board_meta = dict(
        board=binfo["board"], board_preset=binfo["board_preset"],
        profile_sha256=binfo["profile_sha256"], htf_sha256=binfo["htf_sha256"],
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    # Always mount the exact resolved board profile directory read-only and pass its file path
    # via QUACK_BOARD_ACOUSTIC_PROFILE so copied/alt profiles inside or outside os/boards/ run verbatim.
    container_board = f"/board-profile/{binfo['profile_path'].name}"
    mounts = [
        f"{fixtures_dir.resolve()}:/lab-plan:ro",
        f"{out_dir.resolve()}:/lab-out",
        f"{packs_dir.resolve()}:/lab-packs:ro",
        f"{binfo['profile_path'].parent}:/board-profile:ro",
    ]
    board_env = (
        f"QUACK_BOARD_PRESET={shlex.quote(str(binfo['board_preset']))} "
        f"QUACK_BOARD_ACOUSTIC_PROFILE={shlex.quote(container_board)} "
    )
    plan_file = fixtures_dir / "plan.json"
    plan_obj: dict = dict(
        provider=provider, parallel=max(1, parallel), scenes=plan_scenes,
        board=container_board, board_preset=binfo["board_preset"],
        redacted=bool(redact), synthetic_lab=True,
    )
    plan_file.write_text(json.dumps(plan_obj, ensure_ascii=False, indent=2), encoding="utf-8")

    auth_env = ""
    if auth_state is not None and provider != "stand_in":
        mounts.append(f"{auth_state.resolve()}:/lab-auth")
        auth_env = "QUACK_LAB_AUTH_STATE=/lab-auth "

    log_lvl = os.environ.get("QUACK_LAB_LOG", "info")
    inner = (
        'trap \'if [[ "${QUACK_CONTAINER_RT:-}" != podman && -r /proc/self/uid_map ]]; then '
        'read -r _ui _uo _ < /proc/self/uid_map || true; '
        '[[ "${_ui:-}" == 0 && "${_uo:-}" == 0 && -n "${OWNER:-}" ]] && chown -R "$OWNER" /lab-out 2>/dev/null || true; fi\' EXIT\n'
        f"export QUACK_0DB_QA=1 QUACK_LAB_PLAN=/lab-plan QUACK_LAB_OUT=/lab-out "
        f"QUACK_LAB_PACKS=/lab-packs {board_env}{auth_env}QUACK_LAB_LOG={shlex.quote(log_lvl)}\n"
        'BIN=$(cargo test --locked -p quack --test quack_voice_closed_loop_eval '
        '--no-default-features --features fbdev,gpu,qa,webrtc-system --no-run 2>&1 '
        '| tee /lab-out/build.log | sed -n "s/.*Executable.*(\\(.*\\))/\\1/p" | tail -1)\n'
        'test -x "$BIN"\n'
        'cd /work/crates/quack && "$BIN" --ignored --exact household_lab::household_lab '
        '--nocapture > /lab-out/run.log 2>&1'
    )
    env = {**os.environ, "QUACK_CARGO_EXTRA_MOUNTS": ",".join(mounts)}
    model = dict(xai_grok="grok-voice-latest", openai_codex="gpt-live-1.2-codex").get(provider)
    try:
        with D["only_conversation"](auth_state, model) if model else contextlib.nullcontext():
            subprocess.run(
                [str(ROOT / "tools/quack-cargo.sh"), "exec", inner],
                cwd=ROOT, env=env, stdout=sys.stderr, check=True,
            )
        rec_path = out_dir / "record.json"
        effective_bmeta = board_meta
        if rec_path.is_file():
            rec_obj = json.loads(rec_path.read_text(encoding="utf-8"))
            if isinstance(rec_obj, list):
                rec_obj = dict(schema_version=2, synthetic_lab=True, redacted=bool(redact), provider=provider, board_meta=board_meta, records=rec_obj)
            elif isinstance(rec_obj, dict):
                if isinstance(rec_obj.get("board_meta"), dict):
                    effective_bmeta = rec_obj["board_meta"]
                else:
                    rec_obj["board_meta"] = board_meta
                rec_obj.setdefault("synthetic_lab", True)
                rec_obj["redacted"] = (redact is not False) or (rec_obj.get("redacted") is not False)
            rec_path.write_text(json.dumps(rec_obj, ensure_ascii=False), encoding="utf-8")
        return grade_run(spec_path, fixtures_dir, out_dir, asr_dir, provider=provider, redact=redact, board_meta=effective_bmeta)
    finally:
        FORENSICS["cleanup_all_raw_forensics"](out_dir)


def self_test() -> dict:
    """Deterministic 0 dB negative & positive control proof for every complaint class."""
    from unittest import TestCase
    tc = TestCase()

    # 1. Verify spec schema integrity and voice/room references.
    spec = load_spec(DEFAULT_SPEC)
    tc.assertGreaterEqual(len(spec["scenes"]), 20)
    langs = {s["lang"] for s in spec["scenes"]}
    tc.assertEqual(langs, {"en", "he", "ru"})
    used_voices = {st["voice"] for s in spec["scenes"] for st in s["steps"]}
    tc.assertTrue(used_voices <= set(spec["voices"]))
    tc.assertGreaterEqual(len(used_voices), 8, "lab must cover diverse speakers across EN/HE/RU")
    for s in spec["scenes"]:
        if s.get("room"):
            tc.assertIn(s["room"], spec["rooms"])

    # 2. Announcement grader: natural phrases pass across new minimal pairs; bad phrases fail.
    for subj, lang, phrase, ok in (
        ("cow", "he", "הנה פרה", True),
        ("horse", "he", "זה הקול של סוס", True),
        ("duck", "he", "הנה ברווז", True),
        ("truck", "en", "Here's a truck", True),
        ("whale", "ru", "Вот кит", True),
        ("cow", "he", "אין לי קול של פרה", False),
        ("cow", "he", "הנה ספרה", False),
        ("duck", "en", "Here's a truck", False),
        ("cow", "en", "Here's a cow. Moo!", False),
        ("cow", "he", "הנה פרה שתיקה", False),
        ("horse", "he", "אינסוס", True),
        ("horse", "he", "הנה כוס", False),
        ("duck", "he", "הנה ברז", False),
        ("violin", "he", "הנה כינור", False),
    ):
        tc.assertEqual(valid_announcement_tokens(subj, lang, D["words"](phrase)), ok, (subj, lang, phrase))
    with tc.assertRaisesRegex(ValueError, "allow-holdout-live"):
        run_lab(DEFAULT_SPEC, Path("/nonexistent"), Path("/nonexistent"), provider="openai_codex",
                packs_dir=DEFAULT_PACKS, auth_state=None, asr_dir=None, scene_filter=None, parallel=1, redact=True)
    for phrases, lang, heard, ok in (
        (["seven", "7"], "en", "Seven. That's it.", True),
        (["seven", "7"], "en", "Here's a cow", False),
        (["שבע", "7"], "he", "שבא", True),
        (["שבע", "7"], "he", "תשובה", False),
        (["שבע", "7"], "he", "הנה פרה שבע", False),
        (["семь", "7"], "ru", "Сейчас", False),
        (["семь", "7"], "ru", "Цифра 7 не издаёт звука, хотите услышать что-то другое?", False),
        (["כוס מים"], "he", "כסמא", True),
        (["ברז פתוח"], "he", "ברס פתוח", True),
        (["ברז פתוח"], "he", "ברווז פתוח", False),
        (["כוס מים"], "he", "סוס מים", False),
    ):
        tc.assertEqual(says_only(phrases, lang, D["words"](heard)), ok, (phrases, heard))
    for s in spec["scenes"]:
        for n, st in enumerate(s["steps"]):
            tc.assertEqual(bool(st.get("wake")) + bool(st.get("tap")), int(n == 0 or bool(st.get("after_stage_close"))), (s["id"], st["id"]))

    # 3. Synthetic person-in-the-room records proving all 5 complaints + neighbors.
    cow_spec = next(s for s in spec["scenes"] if s["id"] == "cow-he")
    clean_cow_rec = dict(
        scene="cow-he", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=700,
        said=[
            dict(id="cow", from_ms=2000, until_ms=3400, waited_in_vain=False),
            dict(id="again", from_ms=9000, until_ms=9800, waited_in_vain=False),
        ],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=4100, kind="voice_now", value=True),
            dict(ms=4900, kind="voice_now", value=False),
            dict(ms=4960, kind="sound", value="cow"),
            dict(ms=4960, kind="sound_take", value=0),
            dict(ms=7800, kind="sound", value=None),
            dict(ms=10400, kind="voice_now", value=True),
            dict(ms=11100, kind="voice_now", value=False),
            dict(ms=11160, kind="sound", value="cow"),
            dict(ms=11160, kind="sound_take", value=0),
            dict(ms=13800, kind="sound", value=None),
        ],
    )
    res_ok = grade_scene(cow_spec, clean_cow_rec, None, None)
    tc.assertEqual((res_ok["status"], res_ok["issues"]), ("pass", []))
    tc.assertEqual(res_ok["steps"][0]["response_ms"], 700)

    # Complaint 1: slow (> 2200 ms)
    slow_rec = json.loads(json.dumps(clean_cow_rec))
    slow_rec["events"][1]["ms"] = 6100
    slow_rec["events"][2]["ms"] = 6900
    slow_rec["events"][3]["ms"] = 6960
    slow_rec["events"][4]["ms"] = 6960
    res_slow = grade_scene(cow_spec, slow_rec, None, None)
    tc.assertIn("slow_response", res_slow["issues"])
    tc.assertIn("slow", res_slow["complaints"])

    # A recording that stops halfway is cut short. One that the evidence cannot time is left alone.
    halves = json.loads(json.dumps(clean_cow_rec))
    halves["events"][5]["ms"] = 6200
    tc.assertEqual(grade_scene(cow_spec, halves, None, None, take_ms={"cow": [2630]})["issues"], ["sound_cut_short"])
    tc.assertEqual(grade_scene(cow_spec, clean_cow_rec, None, None, take_ms={"cow": [2630]})["issues"], [])
    tc.assertEqual(grade_scene(cow_spec, halves, None, None)["issues"], [])

    # Complaint 2: misheard (plays wrong sound or fires sound on digit)
    digit_spec = next(s for s in spec["scenes"] if s["id"] == "digit-he")
    bad_digit = dict(
        scene="digit-he", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=400,
        said=[dict(id="digit", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=3800, kind="voice_now", value=True),
            dict(ms=4400, kind="voice_now", value=False),
            dict(ms=4460, kind="sound", value="cow"),
        ],
    )
    tc.assertIn("unrequested_sound", grade_scene(digit_spec, bad_digit, None, None)["issues"])

    # Complaint 3: unannounced sound (zero voice_now before sound)
    mute_rec = json.loads(json.dumps(clean_cow_rec))
    mute_rec["events"] = [ev for ev in mute_rec["events"] if not (ev["kind"] == "voice_now" and ev["ms"] < 6000)]
    res_mute = grade_scene(cow_spec, mute_rec, None, None)
    tc.assertIn("unannounced_sound", res_mute["issues"])
    tc.assertIn("unannounced", res_mute["complaints"])

    # Complaint 3b: voice overlaps sound
    ov_rec = json.loads(json.dumps(clean_cow_rec))
    ov_rec["state_overlap_ms"] = 120
    tc.assertIn("voice_sound_overlap", grade_scene(cow_spec, ov_rec, None, None)["issues"])

    # Complaint 4: compound stop+cow where cow is dropped (music stops, no cow)
    comp_spec = next(s for s in spec["scenes"] if s["id"] == "stop-and-cow-en")
    dropped_cow = dict(
        scene="stop-and-cow-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=500,
        said=[dict(id="stop_cow", from_ms=3000, until_ms=5200, waited_in_vain=False)],
        events=[
            dict(ms=0, kind="music", value=True),
            dict(ms=3100, kind="wakes", value=1),
            dict(ms=5800, kind="music", value=False),
        ],
    )
    res_comp = grade_scene(comp_spec, dropped_cow, None, None)
    tc.assertIn("missing_sound", res_comp["issues"])
    tc.assertIn("compound_incomplete", res_comp["issues"])
    tc.assertIn("compound", res_comp["complaints"])

    # Complaint 5a: slow interruption (> 400 ms), ignoring a 20 ms inter-syllable dip before real cutoff
    int_spec = next(s for s in spec["scenes"] if s["id"] == "interrupt-en")
    slow_int = dict(
        scene="interrupt-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=700,
        said=[
            dict(id="long_reply", from_ms=2000, until_ms=3600, waited_in_vain=False),
            dict(id="barge_duck", from_ms=5000, until_ms=6400, waited_in_vain=False),
        ],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=4200, kind="voice_now", value=True),
            dict(ms=5200, kind="voice_now", value=False),  # 20 ms consonant dip, NOT cutoff
            dict(ms=5220, kind="voice_now", value=True),
            dict(ms=5650, kind="voice_now", value=False),  # real 650 ms cutoff (> 400 ms)
            dict(ms=7000, kind="voice_now", value=True),
            dict(ms=7600, kind="voice_now", value=False),
            dict(ms=7660, kind="sound", value="duck"),
        ],
    )
    res_int = grade_scene(int_spec, slow_int, None, None)
    tc.assertIn("slow_or_missed_interrupt", res_int["issues"])
    tc.assertNotIn("premature_response", res_int["issues"])
    tc.assertEqual(res_int["steps"][1]["interrupt_ms"], 650)
    tc.assertEqual(res_int["steps"][1]["response_ms"], 600)
    tc.assertIn("clunky", res_int["complaints"])
    tc.assertFalse(res_int["steps"][1]["post_interruption_recovery"]["recovered_cleanly"])
    tc.assertFalse(res_int["steps"][1]["post_interruption_recovery"]["cutoff_ok"])
    fast_int = json.loads(json.dumps(slow_int))
    fast_int["events"][4]["ms"] = 5280
    res_fast_int = grade_scene(int_spec, fast_int, None, None)
    tc.assertEqual(res_fast_int["status"], "pass")
    tc.assertTrue(res_fast_int["steps"][1]["post_interruption_recovery"]["recovered_cleanly"])
    dropped_int = json.loads(json.dumps(fast_int))
    dropped_int["events"].append(dict(ms=5400, kind="wakes", value=2))
    res_drop_int = grade_scene(int_spec, dropped_int, None, None)
    tc.assertFalse(res_drop_int["steps"][1]["post_interruption_recovery"]["context_preserved"])
    tc.assertFalse(res_drop_int["steps"][1]["post_interruption_recovery"]["recovered_cleanly"])

    # Complaint 5b: false wake in loud kitchen chatter
    fw_spec = next(s for s in spec["scenes"] if s["id"] == "false-wake-kitchen")
    tc.assertEqual(grade_scene(fw_spec, dict(scene="false-wake-kitchen", hw_nonzero_samples=0,
                                             state_overlap_ms=0, aec_active=True, ticks=400,
                                             said=[], events=[dict(ms=0, kind="wakes", value=0)]), None, None)["status"], "pass")
    tc.assertIn("false_wake", grade_scene(fw_spec, dict(scene="false-wake-kitchen", hw_nonzero_samples=0,
                                                        state_overlap_ms=0, aec_active=True, ticks=400,
                                                        said=[], events=[dict(ms=3100, kind="wakes", value=1)]), None, None)["issues"])

    # Hard invariant: non-zero hardware audio always fails
    leak = json.loads(json.dumps(clean_cow_rec))
    leak["hw_nonzero_samples"] = 1
    tc.assertIn("hw_audio_leak", grade_scene(cow_spec, leak, None, None)["issues"])

    # Trace-level UX regressions caught even when events look superficially quiet
    withdrawn = json.loads(json.dumps(clean_cow_rec))
    withdrawn["traces"] = [dict(turn_id=1, error_kind="sound_unannounced", tools=[])]
    tc.assertIn("sound_withdrawn", grade_scene(cow_spec, withdrawn, None, None)["issues"])
    never_spec = next(s for s in spec["scenes"] if s["id"] == "appliance-never-announced-he")
    never_rec = dict(
        scene="appliance-never-announced-he", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=400,
        said=[dict(id="never_announced", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[dict(ms=2100, kind="wakes", value=1)],
        traces=[dict(
            turn_id=1,
            error_kind="sound_unannounced",
            tools=[dict(tool="sounds.play", ok=True, status="playing", duration_ms=10)],
        )],
    )
    tc.assertEqual(grade_scene(never_spec, never_rec, None, None)["status"], "pass")
    never_empty = json.loads(json.dumps(never_rec))
    never_empty["traces"] = []
    tc.assertIn("expected_withdrawal_not_observed", grade_scene(never_spec, never_empty, None, None)["issues"])
    never_split = json.loads(json.dumps(never_rec))
    never_split["traces"] = [
        dict(turn_id=1, error_kind="sound_unannounced", tools=[]),
        dict(turn_id=2, tools=[dict(tool="sounds.search", ok=True, status="ok", duration_ms=5)]),
    ]
    tc.assertIn("expected_withdrawal_not_observed", grade_scene(never_spec, never_split, None, None)["issues"])
    never_miss = json.loads(json.dumps(never_rec))
    never_miss["traces"] = [dict(
        turn_id=1,
        error_kind="sound_unannounced",
        tools=[dict(tool="sounds.play", ok=True, status="cache_miss", duration_ms=5)],
    )]
    tc.assertIn("expected_withdrawal_not_observed", grade_scene(never_spec, never_miss, None, None)["issues"])

    # Pre-tool filler alone (or filler + gap + slow real intro) must not mask unannounced/slow latency
    filler_spec = next(s for s in spec["scenes"] if s["id"] == "appliance-pretool-filler-sound-en")
    filler_only = dict(
        scene="appliance-pretool-filler-sound-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=500,
        said=[dict(id="pretool_cow", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=3500, kind="voice_now", value=True),
            dict(ms=3900, kind="voice_now", value=False),
            dict(ms=7500, kind="sound", value="cow"),
        ],
        traces=[dict(turn_id=1, tools=[dict(tool="sounds.play", ok=True, status="playing", duration_ms=10)])],
    )
    filler_res = grade_scene(filler_spec, filler_only, None, None)
    tc.assertIn("unannounced_sound", filler_res["issues"])
    tc.assertGreater(filler_res["steps"][0]["response_ms"], RESPONSE_P95_MS)
    filler_plus_slow_intro = dict(
        scene="appliance-pretool-filler-sound-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=500,
        said=[dict(id="pretool_cow", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=3500, kind="voice_now", value=True),
            dict(ms=4600, kind="voice_now", value=False),
            dict(ms=5620, kind="voice_now", value=True),
            dict(ms=6200, kind="voice_now", value=False),
            dict(ms=6300, kind="sound", value="cow"),
        ],
        traces=[dict(turn_id=1, tools=[dict(tool="sounds.play", ok=True, status="playing", duration_ms=10)])],
    )
    slow_intro_res = grade_scene(filler_spec, filler_plus_slow_intro, None, None)
    tc.assertEqual(slow_intro_res["steps"][0]["response_ms"], 2420)
    tc.assertIn("slow_response", slow_intro_res["issues"])
    # Missing speaker WAV when ASR is configured must fail for both announced sounds and speech_required
    tc.assertIn("unannounced_sound", grade_scene(cow_spec, clean_cow_rec, None, Path("/nonexistent-asr"))["issues"])
    tc.assertIn("missing_speech", grade_scene(int_spec, slow_int, None, Path("/nonexistent-asr"))["issues"])

    suppressed = json.loads(json.dumps(clean_cow_rec))
    suppressed["traces"] = [dict(
        turn_id=1,
        duplicate_leadin_suppressed=True,
        audio_chunks_pre_tool=0,
        tools=[dict(tool="sounds.play", ok=True, status="playing", duration_ms=10)],
    )]
    tc.assertIn("announcement_suppressed", grade_scene(cow_spec, suppressed, None, None)["issues"])
    # Legitimate duplicate suppression after an audible pre-tool intro must NOT fail.
    suppressed_ok = json.loads(json.dumps(clean_cow_rec))
    suppressed_ok["traces"] = [dict(
        turn_id=1,
        duplicate_leadin_suppressed=True,
        audio_chunks_pre_tool=1,
        tools=[dict(tool="sounds.play", ok=True, status="playing", duration_ms=10)],
    )]
    tc.assertNotIn("announcement_suppressed", grade_scene(cow_spec, suppressed_ok, None, None)["issues"])

    tool_err = json.loads(json.dumps(clean_cow_rec))
    tool_err["traces"] = [dict(turn_id=1, tools=[dict(tool="canvas.show", ok=False, status="error", error_code="canvas.conflicting_picture_request", duration_ms=0)])]
    res_tool_err = grade_scene(cow_spec, tool_err, None, None)
    tc.assertIn("tool_error", res_tool_err["issues"])
    tc.assertEqual(res_tool_err["failed_tools"][0]["error_code"], "canvas.conflicting_picture_request")

    # Canvas expectations: positive + negative controls
    canvas_spec = next(s for s in spec["scenes"] if s["id"] == "canvas-game-he")
    canvas_ok = dict(
        scene="canvas-game-he", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=400,
        said=[dict(id="open_quiz", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[
            dict(ms=3700, kind="canvas_active", value=True),
            dict(ms=3700, kind="canvas_pack", value="builtin-guess-sound"),
            dict(ms=3700, kind="canvas_tier", value="builtin_template"),
        ],
        traces=[dict(turn_id=1, tools=[dict(tool="canvas.show", ok=True, status="shown", duration_ms=12)])],
    )
    tc.assertEqual(grade_scene(canvas_spec, canvas_ok, None, None)["status"], "pass")
    canvas_miss = json.loads(json.dumps(canvas_ok))
    canvas_miss["events"] = []
    tc.assertIn("missing_canvas", grade_scene(canvas_spec, canvas_miss, None, None)["issues"])
    # Offline stand_in picture probe: fast (<20ms) drawing->error(visual_unconfigured) transition
    # passes only when TurnTrace proves canvas.show started a loading picture and only visual_unconfigured failed.
    pic_spec = next(s for s in spec["scenes"] if s["id"] == "canvas-picture-null-args-en")
    pic_fast_unconfigured = dict(
        scene="canvas-picture-null-args-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=400,
        said=[dict(id="draw_rocket", from_ms=2000, until_ms=3200, waited_in_vain=False)],
        events=[
            dict(ms=2100, kind="wakes", value=1),
            dict(ms=3700, kind="canvas_active", value=True),
            dict(ms=3700, kind="canvas_tier", value="error"),
        ],
        traces=[
            dict(turn_id=1, canvas=dict(picture=True, render="loading"),
                 tools=[dict(tool="canvas.show", ok=True, status="started", duration_ms=1)]),
            dict(turn_id=1, canvas=dict(picture=True, render="failed", picture_failure="visual_unconfigured"),
                 tools=[]),
        ],
    )
    tc.assertEqual(grade_scene(pic_spec, pic_fast_unconfigured, None, None)["status"], "pass")
    pic_other_err = json.loads(json.dumps(pic_fast_unconfigured))
    pic_other_err["traces"][1]["canvas"]["picture_failure"] = "policy_blocked"
    tc.assertIn("wrong_canvas_tier", grade_scene(pic_spec, pic_other_err, None, None)["issues"])
    pic_not_started = json.loads(json.dumps(pic_fast_unconfigured))
    pic_not_started["traces"][0]["tools"][0].update(ok=False, status="error", error_code="canvas.conflicting_picture_request")
    tc.assertIn("wrong_canvas_tier", grade_scene(pic_spec, pic_not_started, None, None)["issues"])
    # Stage-Led multi-party coaching & round-advance controls (including silent shortcut launch!)
    coach_spec = next(s for s in spec["scenes"] if s["id"] == "game-story-coaching-en")
    coach_ok = dict(
        scene="game-story-coaching-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=1000,
        said=[
            dict(id="open_story", from_ms=2000, until_ms=3400, waited_in_vain=False),
            dict(id="branch_coaching", from_ms=5200, until_ms=7200, waited_in_vain=False),
            dict(id="choose_one", from_ms=16500, until_ms=17800, waited_in_vain=False),
        ],
        events=[
            dict(ms=2100, kind="wakes", value=1), dict(ms=3800, kind="canvas_active", value=True),
            dict(ms=3800, kind="canvas_pack", value="builtin-duck-story"), dict(ms=3800, kind="canvas_round_index", value=0),
            dict(ms=16100, kind="wakes", value=2), dict(ms=18200, kind="canvas_round_index", value=1),
        ],
    )
    tc.assertEqual(grade_scene(coach_spec, coach_ok, None, None)["status"], "pass")
    coach_leak = json.loads(json.dumps(coach_ok))
    coach_leak["events"].extend([dict(ms=7800, kind="voice_now", value=True), dict(ms=8400, kind="voice_now", value=False)])
    tc.assertIn("unexpected_speaker_audio", grade_scene(coach_spec, coach_leak, None, None)["issues"])
    coach_stuck = json.loads(json.dumps(coach_ok))
    coach_stuck["events"] = [ev for ev in coach_stuck["events"] if not (ev["kind"] == "canvas_round_index" and ev["value"] == 1)]
    tc.assertIn("wrong_canvas_round", grade_scene(coach_spec, coach_stuck, None, None)["issues"])
    coach_stream = json.loads(json.dumps(coach_ok))
    coach_stream["events"].append(dict(ms=5600, kind="microphone", value="Stream"))
    tc.assertIn("unexpected_speaker_audio", grade_scene(coach_spec, coach_stream, None, None)["issues"])
    coach_double_adv = json.loads(json.dumps(coach_ok))
    coach_double_adv["events"].append(dict(ms=18500, kind="canvas_round_index", value=2))
    tc.assertIn("wrong_canvas_round", grade_scene(coach_spec, coach_double_adv, None, None)["issues"])

    # Complaint coverage completeness
    all_codes = set().union(*LAB_COMPLAINTS.values())
    tc.assertEqual(sum(len(v) for v in LAB_COMPLAINTS.values()), len(all_codes))

    # Child stdout isolation: chatter written to stdout by quack-cargo.sh must route to stderr
    # so `--run --json` stdout stays strictly parseable JSON.
    with tempfile.TemporaryDirectory(prefix="quack-lab-stdout-") as td:
        tmp_root = Path(td)
        fake_repo = tmp_root / "repo"
        fake_tools = fake_repo / "tools"
        fake_tools.mkdir(parents=True)
        fake_fixtures = tmp_root / "fixtures"
        fake_fixtures.mkdir()
        fake_out = tmp_root / "out"
        fake_packs = tmp_root / "packs"
        fake_packs.mkdir()

        mini_spec_path = tmp_root / "spec.json"
        mini_spec = dict(version=1, profile="selftest", voices=spec["voices"], rooms={}, scenes=[cow_spec])
        mini_spec_path.write_text(json.dumps(mini_spec, ensure_ascii=False), encoding="utf-8")
        mini_manifest = dict(
            version=1,
            profile="selftest",
            engine="selftest",
            spec_sha256=sha256_file(mini_spec_path),
            files={},
            plan_scenes=[dict(id="cow-he", room=None, connect_ms=250, steps=[])],
        )
        (fake_fixtures / "manifest.json").write_text(json.dumps(mini_manifest), encoding="utf-8")

        chatter = "Pruning stale workspace debug artifacts on /target (2048 MiB free < 4096 MiB)..."
        fake_cargo = fake_tools / "quack-cargo.sh"
        fake_cargo.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' {shlex.quote(chatter)}\n"
            f"printf '%s\\n' \"$QUACK_CARGO_EXTRA_MOUNTS\" > {shlex.quote(str(fake_out / 'mounts.txt'))}\n"
            f"cat > {shlex.quote(str(fake_out / 'record.json'))} <<'EOF'\n"
            f"{json.dumps([clean_cow_rec], ensure_ascii=False)}\n"
            "EOF\n",
            encoding="utf-8",
        )
        fake_cargo.chmod(0o755)

        # Copied/alt board profile living INSIDE fake_repo/os/boards/ whose JSON still says "board": "qemu-virt"
        # must mount that exact file at /board-profile/alt.json and bind its own SHA-256 (never QUACK_BOARD=qemu-virt).
        alt_dir = fake_repo / "os" / "boards" / "thinksmart-view"
        alt_dir.mkdir(parents=True)
        alt_prof = alt_dir / "alt.json"
        alt_data = json.loads((ROOT / "os" / "boards" / "qemu-virt" / "acoustic-profile.json").read_text(encoding="utf-8"))
        alt_data["presets"]["linear_clean"]["coupling_db"] = -9.25
        alt_prof.write_text(json.dumps(alt_data), encoding="utf-8")
        driver = (
            "import importlib.util, sys\n"
            "from pathlib import Path\n"
            "sp = importlib.util.spec_from_file_location('quack_lab_eval_probe', sys.argv[1])\n"
            "mod = importlib.util.module_from_spec(sp)\n"
            "sp.loader.exec_module(mod)\n"
            "mod.ROOT = Path(sys.argv[2])\n"
            "sys.argv = [\n"
            "    sys.argv[1], '--run', '--json', '--provider', 'stand_in',\n"
            "    '--spec', sys.argv[3], '--fixtures', sys.argv[4],\n"
            "    '--out', sys.argv[5], '--packs-dir', sys.argv[6],\n"
            "    '--board-profile', sys.argv[7], '--scene', 'cow-he', '--parallel', '1',\n"
            "]\n"
            "raise SystemExit(mod.main())\n"
        )
        probe = subprocess.run(
            [sys.executable, "-c", driver, str(Path(__file__).resolve()),
             str(fake_repo), str(mini_spec_path), str(fake_fixtures),
             str(fake_out), str(fake_packs), str(alt_prof)],
            capture_output=True, text=True, check=True, timeout=30,
        )
        parsed_probe = json.loads(probe.stdout)
        tc.assertEqual(parsed_probe["status"], "pass")
        tc.assertEqual(parsed_probe["board_profile_sha256"], sha256_file(alt_prof))
        tc.assertNotEqual(parsed_probe["board_profile_sha256"], sha256_file(ROOT / "os/boards/qemu-virt/acoustic-profile.json"))
        tc.assertIn(":/board-profile:ro", (fake_out / "mounts.txt").read_text(encoding="utf-8"))
        tc.assertEqual(json.loads((fake_fixtures / "plan.json").read_text(encoding="utf-8"))["board"], "/board-profile/alt.json")
        tc.assertIn(chatter, probe.stderr)
        tc.assertNotIn(chatter, probe.stdout)
        tc.assertFalse((fake_out / "failures" / "cow-he").exists())

        FORENSICS["run_forensics_selftest"](ROOT, HARD_UX_BLOCKERS)
        int_spec = next(s for s in spec["scenes"] if s["id"] == "interrupt-en")
        miss_int = dict(scene="interrupt-en", hw_nonzero_samples=0, state_overlap_ms=0, aec_active=True, ticks=300,
                        said=[dict(id="story", from_ms=1000, until_ms=2000, waited_in_vain=False)], events=[])
        tc.assertFalse(grade_scene(int_spec, miss_int, None, None)["steps"][1]["post_interruption_recovery"]["recovered_cleanly"])
        # Standalone grade_run on legacy list leaves board_meta unbound (never stamps today's digests!),
        # and compare_runs(legacy, new) fires missing:board* unless --allow-spec-diff.
        for label, payload in (
            ("unprov", [dict(clean_cow_rec, events=[])]),
            ("redacted", dict(schema_version=2, synthetic_lab=True, redacted=True, records=[dict(clean_cow_rec, events=[])])),
            ("missing_redact_key", dict(schema_version=2, synthetic_lab=True, records=[dict(clean_cow_rec, events=[])])),
        ):
            d_out = tmp_root / label
            d_out.mkdir()
            (d_out / "record.json").write_text(json.dumps(payload), encoding="utf-8")
            (d_out / ".raw-cow-he.room_mix.wav").write_bytes(b"leak")
            g_res = grade_run(mini_spec_path, fake_fixtures, d_out, None)
            tc.assertEqual(g_res["status"], "fail")
            tc.assertIsNone(g_res["board"])
            tc.assertIsNone(g_res["board_profile_sha256"])
            tc.assertFalse((d_out / "failures" / "cow-he").exists())
            tc.assertFalse((d_out / ".raw-cow-he.room_mix.wav").exists())
            if label == "missing_redact_key":
                tc.assertTrue(g_res["redacted"], "missing redacted key in v2 record must fail closed")
        legacy_cmp = compare_runs(
            dict(parsed_probe, asr_sha256="d", board=None, board_preset=None, board_profile_sha256=None, board_htf_sha256=None),
            dict(parsed_probe, asr_sha256="d"),
        )
        tc.assertEqual(legacy_cmp["status"], "fail")
        tc.assertIn("missing:board_profile_sha256", legacy_cmp["blockers"])
        tc.assertEqual(
            compare_runs(
                dict(parsed_probe, asr_sha256="d", board=None, board_preset=None, board_profile_sha256=None, board_htf_sha256=None),
                dict(parsed_probe, asr_sha256="d"),
                allow_spec_diff=True,
            )["status"],
            "pass",
        )

    return dict(suite="quack-lab-eval-selftest", status="pass", scenes_in_spec=len(spec["scenes"]),
                voices_in_spec=len(spec["voices"]), checks=35)


def main() -> int:
    ap = argparse.ArgumentParser(description="Project Quack realistic full-path household voice lab")
    ap.add_argument("--spec", type=Path, default=DEFAULT_SPEC, help="Lab corpus JSON spec (public or private holdout)")
    ap.add_argument("--fixtures", type=Path, help="Fixture directory (WAVs + manifest.json + plan.json)")
    ap.add_argument("--out", type=Path, help="Lab output directory (record.json + *.speaker.wav)")
    ap.add_argument("--prepare", action="store_true", help="Synthesize multi-speaker voices and kitchen room beds")
    ap.add_argument("--audit-inputs", action="store_true", help="Verify synthesized speech clips with pinned Whisper")
    ap.add_argument("--run", action="store_true", help="Run full-path household_lab in 0 dB container and grade")
    ap.add_argument("--grade", action="store_true", help="Re-grade an existing --out directory offline")
    ap.add_argument("--compare", nargs=2, type=Path, metavar=("REF_JSON", "CAND_JSON"),
                    help="Compare two graded lab reports with hard UX non-regression gates")
    ap.add_argument("--allow-spec-diff", action="store_true",
                    help="Permit comparing lab reports with different spec/manifest digests (diagnostic only)")
    ap.add_argument("--self-test", action="store_true", help="Run deterministic negative & positive control self-tests")
    ap.add_argument("--engine", choices=("voxcpm2", "say"), default="voxcpm2", help="TTS engine for --prepare")
    ap.add_argument("--provider", choices=("stand_in", "xai_grok", "openai_codex"), default="stand_in")
    ap.add_argument("--auth-state", type=Path, help="Private state dir with 0600 ai-auth.json (live runs only)")
    ap.add_argument("--asr-dir", type=Path, help="Directory with whisper-cli and pinned ggml-large-v3-turbo-q5_0.bin")
    ap.add_argument("--packs-dir", type=Path, default=DEFAULT_PACKS)
    ap.add_argument("--fleurs-dir", type=Path, default=DEFAULT_FLEURS)
    ap.add_argument("--voxcpm-venv", type=Path, default=DEFAULT_VOXCPM_VENV)
    ap.add_argument("--voxcpm-cache", type=Path, default=DEFAULT_VOXCPM_CACHE)
    ap.add_argument("--hf-home", type=Path, default=DEFAULT_HF_HOME)
    ap.add_argument("--scene", action="append", help="Restrict --run to specific scene ID(s)")
    ap.add_argument("--board", help="Board acoustic profile under os/boards/<board>/ or path to acoustic-profile.json")
    ap.add_argument("--board-profile", type=Path, default=None, help="Explicit path to acoustic-profile.json (mounted read-only into container)")
    ap.add_argument("--board-preset", help="Optional named preset inside acoustic-profile.json")
    ap.add_argument("--parallel", type=int, default=2, help="Parallel scenes for stand_in (live forces 1)")
    ap.add_argument("--redact-holdout", action="store_true", help="Redact phrases/transcripts/voices for private holdout")
    ap.add_argument("--allow-holdout-live", action="store_true",
                    help="Explicit opt-in required to send synthetic holdout audio to live cloud providers")
    ap.add_argument("--json", action="store_true", help="Emit strict JSON")
    args = ap.parse_args()

    if args.self_test:
        res = self_test()
    elif args.prepare:
        if not args.fixtures:
            ap.error("--prepare requires --fixtures")
        res = prepare_lab(args.spec, args.fixtures, engine=args.engine, packs_dir=args.packs_dir,
                          fleurs_dir=args.fleurs_dir, voxcpm_venv=args.voxcpm_venv,
                          voxcpm_cache=args.voxcpm_cache, hf_home=args.hf_home)
    elif args.audit_inputs:
        if not args.fixtures or not args.asr_dir:
            ap.error("--audit-inputs requires --fixtures and --asr-dir")
        res = audit_inputs(args.spec, args.fixtures, args.asr_dir, redact=args.redact_holdout)
    elif args.run:
        if not args.fixtures or not args.out:
            ap.error("--run requires --fixtures and --out")
        res = run_lab(args.spec, args.fixtures, args.out, provider=args.provider,
                      packs_dir=args.packs_dir, auth_state=args.auth_state, asr_dir=args.asr_dir,
                      scene_filter=args.scene, parallel=args.parallel, redact=args.redact_holdout,
                      allow_holdout_live=args.allow_holdout_live,
                      board=args.board, board_preset=args.board_preset, board_profile=args.board_profile)
    elif args.grade:
        if not args.fixtures or not args.out:
            ap.error("--grade requires --fixtures and --out")
        res = grade_run(args.spec, args.fixtures, args.out, args.asr_dir,
                        provider=args.provider, redact=args.redact_holdout)
    elif args.compare:
        ref_rep = json.loads(args.compare[0].read_text(encoding="utf-8"))
        cand_rep = json.loads(args.compare[1].read_text(encoding="utf-8"))
        res = compare_runs(ref_rep, cand_rep, allow_spec_diff=args.allow_spec_diff)
    else:
        ap.error("choose one of --self-test, --prepare, --audit-inputs, --run, --grade, --compare")
    print(json.dumps(res, ensure_ascii=False, indent=2))
    return 0 if res.get("status") in ("pass", "ready") else 1


if __name__ == "__main__":
    raise SystemExit(main())
