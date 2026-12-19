#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Verify the local, synthetic speech library without using a microphone, speaker or network.

Run without arguments to check coverage and digests. Pass --asr-dir with the
same pinned recognizer as quack-dialogue-eval to grade the final Opus clips.
No transcript or text is printed. Use --rebuild with a local BlueV3 bundle
and --out-dir to regenerate candidates in a new directory.
"""

import argparse
from collections import Counter
import hashlib
import itertools
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import wave

LIBRARY = Path(__file__).resolve().parents[1] / "crates/quack-agent/assets/spoken"
LANGS = ("en", "he", "ru")
SCENES = ("quiz", "ear", "memory", "story", "pond", "meadow", "ending", "victory")


def verify(index, data):
    pos = 0
    keys = set()
    for entry in index:
        length = entry["size"]
        tag = (entry["kind"], entry["lang"], entry["name"])
        if (tag in keys or tag[1] not in LANGS or tag[0] not in ("game", "timer", "sound", "reading")
                or not entry["text"].strip() or entry["start"] != pos or not 0 < length <= 64 * 1024):
            raise ValueError("invalid prompt index")
        clip = data[pos:pos + length]
        if (len(clip) != length or not clip.startswith(b"OggS")
                or hashlib.sha256(clip).hexdigest() != entry["sha256"]):
            raise ValueError("invalid prompt bytes")
        pos += length
        keys.add(tag)
    required = {("game", lang, role) for role in SCENES for lang in LANGS}
    required.update(("sound", lang, "generic") for lang in LANGS)
    for lang in LANGS:
        for parts in clock_phrases(lang):
            required.update(("reading", lang, key) for key in parts)
        required.update(("reading", lang, f"celsius{t}") for t in range(-15, 46))
    if pos != len(data) or not required.issubset(keys):
        raise ValueError("incomplete library")


def clock_phrases(lang):
    """Exercise every recorded part in a complete, intelligible time."""
    for hour in range(24):
        yield (f"exact{hour}",)
    for minute in range(1, 60):
        for suffix in (("am", "pm") if lang == "en" else ("",)):
            hour = minute % (12 if lang == "en" else 24)
            yield f"hour{hour}", f"minute{minute}{suffix}"
    if lang == "ru":
        # The recognizer lost the final four only after this longer hour.
        yield "hour18", "minute34"


def phrases(index):
    readings = {}
    for entry in index:
        if entry["kind"] == "reading" and not entry["name"].startswith("celsius"):
            readings[entry["lang"], entry["name"]] = entry
        else:
            yield (entry,)
    for lang in LANGS:
        for keys in clock_phrases(lang):
            yield tuple(readings[lang, key] for key in keys)


def matches(voice, parts, observed):
    def tokens(s):
        if parts[0]["kind"] == "reading":
            # Tokenization normally drops signs. Keep the distinction between
            # minus four and four, and between morning and afternoon.
            minus = {"he": "מינוס ", "ru": "минус ", "en": "minus "}[parts[0]["lang"]]
            s = re.sub(r"(?<!\w)[−–-]\s*(?=\d)", minus, s)
            s = re.sub(r"\b([ap])\.\s*m\.?", r"\1m", s.lower().replace("ay em", "am"))
            s = re.sub(r"ו(?=\d)", "ו ", s)
        return voice["words"](s)

    def variants(entry):
        receipt = entry.get("receipt", entry["text"])
        yield entry["text"]
        yield receipt
        if entry["kind"] == "reading" and entry["lang"] == "en" and entry["name"].startswith("exact"):
            yield re.sub(r"(\d+) ", r"\1:00 ", receipt)
        if entry["kind"] == "reading" and entry["lang"] == "ru" and entry["name"].startswith("minute"):
            # A two-word minute can be transcribed as two numbers. Require
            # both the exact tens and units, including the spoken zero.
            tens, units = divmod(int(entry["name"][6:]), 10)
            if tens != 1 and units:
                yield f"{10 * tens} {units}"
        yield receipt.replace("־", "")
        yield receipt.replace("cancelled", "canceled")

    actual = tokens(observed)
    if len(parts) == 2 and parts[0]["lang"] == "he":
        # The recognizer may write a joined clock value instead of the
        # spoken conjunction. Both components must still match exactly.
        hour = int(parts[0]["name"].removeprefix("hour"))
        minute = int(parts[1]["name"].removeprefix("minute"))
        if actual == tokens(f"השעה {hour}:{minute:02}"):
            return True
    return any(tokens(" ".join(group)) == actual for group in itertools.product(*map(variants, parts)))


def check_grader(voice, index):
    """A lost minus sign, digit or half-day must fail even when ASR writes numerals."""
    lookup = {(e["lang"], e["name"]): e for e in index if e["kind"] == "reading"}
    for lang, labels, good, bad in (
        ("en", ("hour0", "minute5am"), "It's 12:05 AM", "It's 12:05 PM"),
        ("he", ("hour20", "minute44"), "השעה 20:44", "השעה 20:04"),
        ("ru", ("hour10", "minute3"), "Сейчас 10:03", "Сейчас 10:30"),
        ("ru", ("hour10", "minute34"), "Сейчас 10, 30, 4", "Сейчас 10, 30, 5"),
        ("en", ("celsius-2",), "It's - 2 degrees Celsius", "It's 2 degrees Celsius"),
        ("he", ("celsius3",), "בחוץ 3 מעלות", "בחוץ − 3 מעלות"),
        ("ru", ("celsius-3",), "На улице –3 градуса", "На улице 3 градуса"),
    ):
        parts = [lookup[lang, name] for name in labels]
        if not matches(voice, parts, good) or matches(voice, parts, bad):
            raise ValueError(f"invalid reading grade for {lang} {labels}")


def grade(voice, recognizer, index, data):
    root = voice["check_asr"](recognizer)
    missed = Counter()
    with tempfile.TemporaryDirectory() as d:
        target = Path(d) / "prompt.wav"
        for parts in phrases(index):
            with wave.open(str(target), "wb") as wav:
                wav.setparams((1, 2, 24000, 0, "NONE", "not compressed"))
                for entry in parts:
                    start = entry["start"]
                    audio = data[start:start + entry["size"]]
                    pcm = subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", "pipe:0",
                                          "-ar", "24000", "-ac", "1", "-f", "s16le", "pipe:1"],
                                         input=audio, stdout=subprocess.PIPE, check=True, timeout=12)
                    wav.writeframes(pcm.stdout)
            lang = parts[0]["lang"]
            if not matches(voice, parts, voice["transcribe"](root, target, lang)):
                missed[lang] += 1
    return dict(missed)


def render(source, index, out):
    import numpy as np
    import soundfile as sf

    os.environ.update(HF_HUB_OFFLINE="1", BLUE_G2P_NOLEX="1", BLUE_ONNX_PRECISION="fp32",
                      POLYG2P_DATA=str(source / "frontend/polyg2p_data_nolex"))
    import blue_onnx

    engine = blue_onnx.BlueTTS(
        onnx_dir=str(source / "onnx"), style_json=str(source / "voices/noa.json"),
        config_path=str(source / "onnx/tts.json"), renikud_path=str(source / "frontend/renikud/model.onnx"),
        providers=["CPUExecutionProvider"], precision="fp32")
    out.mkdir(parents=True, exist_ok=False)
    payload = bytearray()
    with tempfile.TemporaryDirectory() as d:
        path = Path(d) / "prompt.wav"
        for entry in index:
            np.random.seed(entry["seed"])
            raw, sr = engine.synthesize(entry["text"], lang=entry["lang"])
            proc = subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-f", "f32le",
                                   "-ar", str(sr), "-ac", "1", "-i", "pipe:0", "-af", "highpass=f=70",
                                   "-ar", "24000", "-ac", "1", "-f", "f32le", "pipe:1"],
                                  input=np.asarray(raw).ravel().astype("<f4").tobytes(),
                                  capture_output=True, check=True, timeout=12)
            samples = np.frombuffer(proc.stdout, dtype="<f4").copy()
            frames = samples[:len(samples) // 240 * 240].reshape((-1, 240))
            rms = np.mean(frames**2, axis=1)**.5
            active = np.flatnonzero(rms > max(.001, np.max(rms) * .035))
            if len(active) < 14 or not np.isfinite(samples).all():
                raise ValueError("invalid synthetic audio")
            wave = samples[max(0, (active[0]-4)*240):(active[-1]+8)*240]
            wave *= min(.65/max(abs(wave)), .11/np.sqrt(np.mean(wave**2)))
            wave[:96] *= np.linspace(0, 1, 96)
            wave[-240:] *= np.linspace(1, 0, 240)
            sf.write(path, wave, 24000, format="WAV", subtype="PCM_16")
            clip = path.with_suffix(".ogg")
            subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", str(path),
                            "-fflags", "+bitexact", "-flags:a", "+bitexact", "-map_metadata", "-1",
                            "-ac", "1", "-c:a", "libopus", "-b:a", "40k", "-application", "audio",
                            "-ar", "24000", "-f", "ogg", "-y", str(clip)], check=True, timeout=12)
            buf = clip.read_bytes()
            entry.update(start=len(payload), size=len(buf), sha256=hashlib.sha256(buf).hexdigest())
            payload.extend(buf)
    verify(index, payload)
    (out / "clips.bin").write_bytes(payload)
    lines = [json.dumps(r, ensure_ascii=False, separators=(",", ":")) for r in index]
    (out / "manifest.json").write_text("[\n  " + ",\n  ".join(lines) + "\n]\n", encoding="utf-8")
    return payload


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--asr-dir", type=Path)
    ap.add_argument("--rebuild", type=Path, help="local BlueV3 model directory")
    ap.add_argument("--out-dir", type=Path, help="fresh directory for candidate audio")
    args = ap.parse_args()
    if bool(args.rebuild) != bool(args.out_dir):
        ap.error("--rebuild requires --out-dir and vice versa")
    data = (LIBRARY / "clips.bin").read_bytes()
    index = json.loads((LIBRARY / "manifest.json").read_bytes())
    verify(index, data)
    if args.rebuild:
        data = render(args.rebuild.resolve(), index, args.out_dir)
    voice = runpy.run_path(str(Path(__file__).with_name("quack-dialogue-eval.py")))
    check_grader(voice, index)
    missed = grade(voice, args.asr_dir, index, data) if args.asr_dir else None
    print(json.dumps(dict(clips=len(index), bytes=len(data), sha256=hashlib.sha256(data).hexdigest(),
                          recognition_misses=missed)))
    return int(bool(missed))


if __name__ == "__main__":
    raise SystemExit(main())
