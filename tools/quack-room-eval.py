#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Offline comparison of speech candidates on public room sounds and synthetic speech.

Use an extracted ESC-50 snapshot 33c8ce9eb2cf0b1c2f8bcf322eb349b6be34dbb6
(https://github.com/karolpiczak/ESC-50, CC BY-NC, see original clip credits).
No recordings are bundled or uploaded. This measures individual VAD decisions
and optional synchronous wake scores, not end-to-end false activations.
"""
import argparse
from array import array
from collections import Counter, defaultdict
import csv
import hashlib
import json
import math
from pathlib import Path
import struct
import subprocess
import sys
import wave

ROOMS = frozenset("crying_baby coughing laughing sneezing vacuum_cleaner washing_machine "
                  "can_opening pouring_water drinking_sipping clock_alarm water_drops clapping".split())
META = "ca660da60191a97de289983a05821c9382d852a38a2ba8428980816b68cf6246"
AUDIO = "cf52d3c7e3603f419a261474a652ed392551165743eb281c0e25e2c326ec438d"
SPEC = Path(__file__).resolve().parents[1] / "eval/dialogue.json"
PRESETS = ("hey_quack", "shalom_quack", "privet_kvak")


def require(cond, message):
    if not cond:
        raise ValueError(message)


def digest(path):
    require(path.is_file() and not path.is_symlink(), "file required")
    return hashlib.sha256(path.read_bytes()).hexdigest()


def corpus(root, fixtures):
    meta = root / "meta/esc50.csv"
    require(digest(meta) == META, "unexpected metadata")
    bank = []
    with meta.open() as f:
        for row in csv.DictReader(f):
            if row["category"] in ROOMS:
                bank.append((row["category"], root/"audio"/row["filename"]))
    hashes = sorted((p.name, digest(p)) for _, p in bank)
    result = hashlib.sha256("".join(f"{k}\t{v}\n" for k, v in hashes).encode()).hexdigest()
    require(result == AUDIO, "missing or modified audio")
    yield from bank
    manifest = json.loads((fixtures/"manifest.json").read_text())
    require(manifest["spec"] == digest(SPEC), "stale speech")
    spec = json.loads(SPEC.read_text())
    for turns in {**spec["scenes"], **spec["challenges"]}.values():
        for turn in turns:
            if "text" not in turn or turn["reply"] == "ignore":
                continue
            for lang in spec["languages"]:
                path = fixtures / f"{lang}-{turn['id']}.wav"
                require(digest(path) == manifest["files"][path.name], "stale prompt")
                yield "prompt_" + lang, path


def decode(path):
    # Only file bytes into a WAV demuxer, signed mono PCM to a pipe. No sound card.
    with wave.open(str(path), "rb") as stream:
        require(stream.getsampwidth() == 2 and stream.getnchannels() == 1 and
                0 < stream.getnframes() <= 30 * stream.getframerate(), "bad input format")
        if stream.getframerate() == 16000:
            return array("h", stream.readframes(stream.getnframes()))
    res = subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "wav",
                          "-i", "pipe:0", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"],
                         input=path.read_bytes(), capture_output=True, check=True, timeout=15)
    return array("h", res.stdout)


def level(pcm, db):
    # Match 90th percentile active frame RMS, limiting gain to preserve headroom.
    energy = sorted(sum(v*v for v in pcm[i:i+320])/320 for i in range(0, len(pcm), 320))
    ref = math.sqrt(energy[math.ceil(.90 * len(energy)) - 1])
    peak = max(map(abs, pcm))
    if ref == 0 or peak == 0:
        return pcm, True
    gain = 32768 * 10**(db/20) / ref
    safe = min(gain, 32000/peak)
    return array("h", (round(v*safe) for v in pcm)), safe < gain


def send(probe, pcm):
    probe.stdin.write(struct.pack("<I", len(pcm)) + pcm.tobytes())
    probe.stdin.flush()
    data = json.loads(probe.stdout.readline(2048))
    for key in ("barge_ms", "follow_ms", "media_ms", "voiced_ms", "windows", "wake_gate_ms", "streak_ms"):
        require((key in ("barge_ms", "media_ms", "follow_ms") and data[key] is None)
                or type(data[key]) is int and 0 <= data[key] <= 31000, "bad result")
    hits = data["wake_hits"]
    require((hits is None and not data["windows"]) or
            (isinstance(hits, list) and len(hits) == 3 and all(type(x) is bool for x in hits)
             and data["windows"] > 0), "bad score")
    return data


def summarize(rows):
    def times(kind):
        vals = sorted(r[kind] for r in rows if r[kind] is not None)
        return {"hits":len(vals), "p50_ms":vals[(len(vals)-1)//2] if vals else None}
    return {
        "clips": len(rows),
        "headroom_limited": sum(r["limited"] for r in rows),
        "speaking": times("barge_ms"), "media": times("media_ms"), "followup": times("follow_ms"),
        "any_wake_gate": sum(r["wake_gate_ms"] > 0 for r in rows),
        "wake_windows": sum(r["windows"] for r in rows),
        "wake_hits": None if rows[0]["wake_hits"] is None else {
            p: sum(r["wake_hits"][i] for r in rows) for i,p in enumerate(PRESETS)},
    }


def run(args):
    flags = [args.probe.resolve()]
    if args.wake_pack:
        flags.extend([args.wake_pack.resolve(), args.ort_lib.resolve()])
    groups = defaultdict(list)
    controls = Counter()
    with subprocess.Popen(flags, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as probe:
        try:
            control = send(probe, array("h", [0])*16000)
            require(not any(control[k] for k in ("barge_ms","follow_ms","media_ms","wake_gate_ms"))
                    and not any(control["wake_hits"] or []), "silence fired")
            if args.wake_pack:
                for i, preset in enumerate(PRESETS):
                    for wav in sorted(args.positives.glob(f"pos__{preset}__*.wav")):
                        result = send(probe, decode(wav))
                        controls[preset + "_total"] += 1
                        controls[preset + "_hit"] += int(result["wake_hits"][i])
                require(sum(v for k, v in controls.items() if k.endswith("_hit")) > 0,
                        "no positive wake control detected")
            for category, path in corpus(args.esc, args.fixtures):
                samples, capped = level(decode(path), args.level)
                res = send(probe, samples)
                require(bool(res["windows"]) == bool(args.wake_pack), "missing wake results")
                groups[category].append(dict(res, limited=capped))
            probe.stdin.close()
            require(probe.wait(timeout=5) == 0, "probe failed")
        finally:
            if probe.poll() is None:
                probe.kill()
    require(all(len(groups[name]) == 40 for name in ROOMS), "incomplete classes")
    negatives = [r for name, rows in groups.items() if name in ROOMS for r in rows]
    positives = [r for name, rows in groups.items() if name.startswith("prompt_") for r in rows]
    require(positives and any(r["barge_ms"] is not None for r in positives), "no speech control")
    return dict(suite="room-candidates", version=1, esc_digest=AUDIO,
                prompt_digest=digest(args.fixtures/"manifest.json"), probe_digest=digest(args.probe),
                frame_p90_dbfs=args.level, silence_ok=True, wake_controls=dict(controls),
                environment=summarize(negatives), prompts=summarize(positives),
                groups={name:summarize(rows) for name,rows in sorted(groups.items())})


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for arg in ("probe", "esc", "fixtures", "wake-pack", "ort-lib", "positives"):
        parser.add_argument("--" + arg, type=Path)
    parser.add_argument("--level", type=int, choices=range(-40,-15), default=-24)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        pcm = array("h", [256, -256])*1600
        quiet, capped = level(pcm, -30)
        require(not capped and max(quiet)==1036 and sum(quiet)==0, "gain")
        pcm[0]=32767
        hot, capped = level(pcm, -20)
        require(capped and max(hot)==32000,"clip")
        raw = dict(barge_ms=None, media_ms=None, follow_ms=310, limited=False, windows=0,
                   wake_gate_ms=120, wake_hits=None)
        result=summarize([raw,dict(raw,barge_ms=460)])
        require(result["speaking"]["hits"]==1 and result["any_wake_gate"]==2
                and result["wake_hits"] is None,"gate is not wake")
        print('{"status":"pass"}')
        return
    if not all((args.esc,args.fixtures,args.probe)) or sum(map(bool,[args.wake_pack,args.ort_lib,args.positives])) not in (0,3):
        parser.error("specify --probe, --esc, --fixtures and optionally all three wake inputs")
    print(json.dumps(run(args)))


if __name__ == "__main__":
    try:
        require(sys.byteorder=="little","requires little-endian PCM")
        main()
    except (OSError, ValueError, KeyError, TypeError, EOFError, wave.Error, subprocess.SubprocessError):
        print('{"status":"invalid_audio_or_probe"}')
        raise SystemExit(2)
