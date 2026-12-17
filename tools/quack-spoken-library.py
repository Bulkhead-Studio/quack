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
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile

LIBRARY = Path(__file__).resolve().parents[1] / "crates/quack-agent/assets/spoken"
LANGS = ("en", "he", "ru")
SCENES = ("quiz", "ear", "memory", "story", "pond", "meadow", "ending", "victory")


def verify(index, data):
    pos = 0
    keys = set()
    for entry in index:
        length = entry["size"]
        tag = (entry["kind"], entry["lang"], entry["name"])
        if (tag in keys or tag[1] not in LANGS or tag[0] not in ("game", "timer", "sound")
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
    if pos != len(data) or not required.issubset(keys):
        raise ValueError("incomplete library")


def grade(recognizer, index, data):
    voice = runpy.run_path(str(Path(__file__).with_name("quack-dialogue-eval.py")))
    root = voice["check_asr"](recognizer)
    missed = Counter()
    with tempfile.TemporaryDirectory() as d:
        target = Path(d) / "prompt.wav"
        for entry in index:
            start = entry["start"]
            audio = data[start:start + entry["size"]]
            subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", "pipe:0",
                            "-ar", "24000", "-ac", "1", "-y", str(target)], input=audio,
                           check=True, timeout=12)
            lang = entry["lang"]
            observed = voice["decode"](root, target, lang)
            receipt = entry.get("receipt", entry["text"])
            variants = (entry["text"], receipt, receipt.replace("־", ""),
                        receipt.replace("cancelled", "canceled"))
            if not any(voice["words"](version) == observed for version in variants):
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
    missed = grade(args.asr_dir, index, data) if args.asr_dir else None
    print(json.dumps(dict(clips=len(index), bytes=len(data), sha256=hashlib.sha256(data).hexdigest(),
                          recognition_misses=missed)))
    return int(bool(missed))


if __name__ == "__main__":
    raise SystemExit(main())
