#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Prepare and run the silent ARM64 deployment probe on LibriSpeech dev-clean."""

import argparse
from array import array
import hashlib
import io
import itertools
import json
import math
from pathlib import Path
import resource
import shutil
import subprocess
import sys
import wave

from bench import inference, summary

RATE = 16000
READERS = 8
SOURCE = "https://www.openslr.org/12/"
CREDITS = "LibriSpeech (c) 2014 by Vassil Panayotov, CC BY 4.0"
CHANGES = "Decoded, cropped, gain-scaled, mixed and spliced; source clip IDs are in the manifest."


def write_json(path, value):
    with path.open("x") as output:
        json.dump(value, output, indent=2)


def decode(path, seconds):
    wav = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-t", str(seconds),
         "-ac", "1", "-ar", str(RATE), "-c:a", "pcm_s16le", "-f", "wav", "-"],
        check=True, capture_output=True, timeout=10,
    ).stdout
    with wave.open(io.BytesIO(wav)) as stream:
        return stream.readframes(seconds * RATE)


def clips(root):
    for reader in sorted(path for path in root.iterdir() if path.is_dir()):
        chapters = [sorted(p.glob("*.flac")) for p in sorted(reader.iterdir()) if p.is_dir()]
        chosen = []
        for utterance in filter(None, itertools.chain.from_iterable(itertools.zip_longest(*chapters))):
            seconds = 4 if len(chosen) < 3 else 6
            data = decode(utterance, seconds)
            if len(data) == 2 * RATE * seconds:
                chosen.append((utterance.stem, data))
            if len(chosen) == 5:
                yield reader.name, chosen
                break


def mix(left, right, snr_db, delay_samples):
    a = array("h", left)
    b = array("h", [0]) * delay_samples
    b.extend(array("h", right)[:len(a) - delay_samples])
    power_a = sum(x * x for x in a)
    power_b = sum(y * y for y in b)
    gain_b = math.sqrt(power_a / power_b) * 10 ** (-snr_db / 20)
    combined = [x + y * gain_b for x, y in zip(a, b, strict=True)]
    gain = min(1, 30000 / max(abs(value) for value in combined))
    return array("h", (round(value * gain) for value in combined)).tobytes()


def prepare(root, output):
    readers = list(itertools.islice(clips(root), READERS))
    if root.name != "dev-clean" or len(readers) != READERS:
        raise ValueError("Expected at least eight complete LibriSpeech dev-clean readers")
    output.mkdir()
    cases = []

    def add(pcm, kind, sources, speakers, **extra):
        name = f"{len(cases):03}.pcm"
        (output / name).write_bytes(pcm)
        cases.append(dict(file=name, sha256=hashlib.sha256(pcm).hexdigest(), kind=kind,
                          sources=sources, speakers=speakers, **extra))

    for speaker, utterances in readers:
        for name, pcm in utterances:
            add(pcm, "clean", [name], [speaker], chapter=name.split("-")[1])

    # Fixed permutation and gain conditions, chosen independently of the worker's output.
    for index, (a_id, utterances) in enumerate(readers):
        b_id, b_utterances = readers[(index + 3) % len(readers)]
        a_name, a_full = utterances[3]
        b_name, b_full = b_utterances[4]
        a = a_full[:8 * RATE]
        b = b_full[:8 * RATE]
        sources, speakers = [a_name, b_name], [a_id, b_id]
        add(mix(a, b, 0, 0), "equal_level", sources, speakers, snr_db=0)
        add(mix(a, b, 18, RATE // 5), "quieter_second_speaker", sources, speakers, snr_db=18)
        add(mix(a, b, 22, 0), "quieter_second_speaker", sources, speakers, snr_db=22)
        add(a[:4 * RATE] + b[4 * RATE:], "speaker_switch", sources, speakers)

    add(bytes(8 * RATE), "silence", [], [])
    add(bytes(2 * RATE), "too_short", [], [])
    add(bytes(12 * RATE + 2), "too_long", [], [])
    add(b"\xff\x7f" * 4 * RATE, "clipping", [], [])
    write_json(output / "manifest.json", dict(source=SOURCE, split="dev-clean",
               attribution=CREDITS, changes=CHANGES, cases=cases))
    shutil.copyfile(root.parent / "LICENSE.TXT", output / "LICENSE-LibriSpeech.txt")


def run(args):
    fixture = json.loads((args.fixture / "manifest.json").read_text())
    clean, mixed, controls = {}, [], {}
    wall, cpu = [], []
    clean_total = 0
    for case in fixture["cases"]:
        name = case["file"]
        if name != Path(name).name or not name.endswith(".pcm"):
            raise ValueError("Invalid fixture filename")
        pcm = (args.fixture / name).read_bytes()
        if len(pcm) > 12 * RATE + 2 or hashlib.sha256(pcm).hexdigest() != case["sha256"]:
            raise ValueError(f"Fixture integrity failure for {name}")
        value, wall_ms, cpu_ms = inference(args.worker.resolve(), pcm)
        kind = case["kind"]
        if kind == "clean":
            clean_total += 1
            speaker, = case["speakers"]
            clean.setdefault(speaker, []).append(dict(chapter=case["chapter"], embedding=value))
            if value is not None:
                wall.append(wall_ms)
                cpu.append(cpu_ms)
        elif case["speakers"]:
            mixed.append(dict(scenario=kind, speakers=case["speakers"], embedding=value))
        else:
            controls[kind] = value is None

    latency = summary(wall)
    peak_rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    gates = dict(
        basic_controls=bool(controls) and all(controls.values()),
        mixed_rejection=bool(mixed) and all(row["embedding"] is None for row in mixed),
        minimum_clean=clean_total > 0 and len(wall) / clean_total >= args.min_clean,
        p95_wall=bool(wall) and latency["p95"] <= args.max_p95_ms,
        peak_rss=peak_rss <= args.max_rss_kib,
    )
    if args.vectors:
        args.vectors.mkdir()
        write_json(args.vectors / "clean.json",
                   [dict(speaker=speaker, clips=utterances) for speaker, utterances in clean.items()])
        write_json(args.vectors / "mixed.json", mixed)

    print(json.dumps(dict(status="pass" if all(gates.values()) else "fail", gates=gates,
                         basic_controls=controls, split=fixture["split"],
                         clean_total=clean_total, clean_accepted=len(wall),
                         mixed_total=len(mixed), mixed_accepted=[
                             {k: row[k] for k in ("scenario", "speakers")}
                             for row in mixed if row["embedding"] is not None
                         ], clean_wall_ms=latency, clean_cpu_ms=summary(cpu),
                         peak_rss_kib=peak_rss), indent=2))
    return 0 if all(gates.values()) else 1


def main():
    if sys.byteorder != "little":
        raise SystemExit("The deployment probe requires a little-endian host.")
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="mode", required=True)
    create = commands.add_parser("prepare", help="Generate PCM and provenance from dev-clean")
    create.add_argument("dev_clean", type=Path)
    create.add_argument("output", type=Path)
    check = commands.add_parser("run", help="Run the PCM fixture using the installed worker")
    check.add_argument("worker", type=Path)
    check.add_argument("fixture", type=Path)
    check.add_argument("--vectors", type=Path)
    check.add_argument("--min-clean", type=float, default=0.80)
    check.add_argument("--max-p95-ms", type=float, default=10000)
    check.add_argument("--max-rss-kib", type=int, default=100000)
    args = parser.parse_args()
    if args.mode == "prepare":
        prepare(args.dev_clean, args.output)
        return 0
    if not 0 < args.min_clean <= 1 or not args.max_p95_ms > 0 or args.max_rss_kib <= 0:
        parser.error("invalid deployment gate threshold")
    return run(args)


if __name__ == "__main__":
    raise SystemExit(main())
