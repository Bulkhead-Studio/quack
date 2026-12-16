#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.11"
# dependencies = ["numpy>=1.26", "pyarrow>=15.0", "soundfile>=0.12"]
# ///
"""Offline comparison of speech candidates on public room sounds and speech.

Use an extracted ESC-50 snapshot 33c8ce9eb2cf0b1c2f8bcf322eb349b6be34dbb6
(https://github.com/karolpiczak/ESC-50, CC BY-NC, see original clip credits).
Use --fleurs PATH instead for validation speech from the WhisperWake cache.
Only the FLEURS mode needs the optional Python dependencies. No recordings are
bundled or uploaded. Metrics cover VAD decisions and synchronous wake scores.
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
    require(data.get("detector") in ("earshot", "silero_v6_3") and
            data["detector"] == data.get("media_detector"), "inconsistent detector")
    times = ("barge_ms", "follow_ms", "media_ms", "conversation_ms", "post_media_ms")
    for key in (*times, "voiced_ms", "windows", "wake_gate_ms", "streak_ms"):
        require((key in times and data[key] is None)
                or type(data[key]) is int and 0 <= data[key] <= 31000, "bad result")
    for kind in ("conversation", "post_media"):
        trigger, trim = data[kind + "_ms"], data[kind + "_trim_ms"]
        require((trigger is None and trim is None) or (
            type(trim) is int and type(trigger) is int and 0 <= trim <= max(0, trigger - 560)),
            "invalid retained audio")
    hits = data["wake_hits"]
    require((hits is None and not data["windows"]) or
            (isinstance(hits, list) and len(hits) == 3 and all(type(x) is bool for x in hits)
             and data["windows"] > 0), "bad score")
    return data


def summarize(rows):
    def times(kind):
        vals = sorted(r[kind] for r in rows if r[kind] is not None)
        result = {"hits":len(vals), "p50_ms":vals[(len(vals)-1)//2] if vals else None,
                  "p95_ms":vals[math.ceil(.95*len(vals))-1] if vals else None,
                  "within_560_ms":sum(v <= 560 for v in vals)}
        if kind in ("conversation_ms", "post_media_ms"):
            trim = kind.removesuffix("_ms") + "_trim_ms"
            result["retained_clip_start"] = sum(r[trim] == 0 for r in rows)
        return result
    return {
        "clips": len(rows),
        "headroom_limited": sum(r["limited"] for r in rows),
        "speaking": times("barge_ms"), "media": times("media_ms"), "extension": times("follow_ms"),
        "conversation": times("conversation_ms"), "post_media": times("post_media_ms"),
        "any_wake_gate": sum(r["wake_gate_ms"] > 0 for r in rows),
        "wake_windows": sum(r["windows"] for r in rows),
        "wake_hits": None if rows[0]["wake_hits"] is None else {
            p: sum(r["wake_hits"][i] for r in rows) for i,p in enumerate(PRESETS)},
    }


def held_out_speech(root):
    # Fixed tail of each public validation split. Limit leading silence and
    # duration so a late hit halfway through a long sentence cannot pass.
    import io
    import numpy as np
    import pyarrow.parquet as pq
    import soundfile as sf
    for lang in ("en", "he", "ru"):
        parquet = pq.ParquetFile(root / f"fleurs_{lang}_val.parquet")
        require(parquet.metadata.num_rows >= 64, "incomplete validation split")
        skip = parquet.metadata.num_rows - 64
        for batch in parquet.iter_batches(batch_size=64, columns=["audio"]):
            if skip >= len(batch):
                skip -= len(batch)
                continue
            for rec in batch.column(0).slice(skip).to_pylist():
                with sf.SoundFile(io.BytesIO(rec["bytes"])) as audio:
                    require(audio.samplerate == 16000 and audio.channels == 1, "invalid audio")
                    pcm = audio.read(80000, dtype="float32")
                require(len(pcm) and np.isfinite(pcm).all(), "invalid samples")
                rms = np.sqrt(np.mean(np.pad(pcm, (0, -len(pcm) % 320)).reshape(-1, 320)**2, axis=1))
                active = np.flatnonzero(rms >= max(np.percentile(rms, 90)*.2, 1e-4))
                require(len(active), "empty speech")
                x = pcm[max(active[0]-3, 0)*320:][:48000]
                require(len(x) >= 8000, "short sample")
                energy = np.sqrt(np.mean(np.pad(x, (0, -len(x) % 320)).reshape(-1, 320)**2, axis=1))
                for db in (-24, -30, -36):
                    gain = 32768*10**(db/20)/max(np.quantile(energy, .90), .00001)
                    safe = min(32000/max(np.max(np.abs(x)), .01), gain)
                    yield lang, db, np.rint(x*safe).astype(np.int16), bool(safe < gain)
            skip = 0


def measure_speech(probe, args, detector):
    by_language = defaultdict(list)
    sha = hashlib.sha256()
    for lang, db, pcm, limited in held_out_speech(args.fleurs):
        sha.update(struct.pack("<2sbI", lang.encode(), db, len(pcm)))
        sha.update(pcm.tobytes())
        result = send(probe, pcm)
        require(result["detector"] == detector and not result["windows"], "invalid detector")
        by_language[f"{lang}{db}"].append(dict(result, limited=limited))
    require(len(by_language) == 9 and all(len(rows) == 64 for rows in by_language.values()),
            "incomplete validation speech")
    return dict(suite="room-speech", version=2, detector=detector, silence_ok=True,
                probe_digest=digest(args.probe), pcm_digest=sha.hexdigest(),
                groups={k: summarize(v) for k, v in sorted(by_language.items())})


def run(args):
    flags = [args.probe.resolve()]
    if args.earshot:
        flags.append("--earshot")
    if args.wake_pack:
        flags.extend([args.wake_pack.resolve(), args.ort_lib.resolve()])
    groups = defaultdict(list)
    controls = Counter()
    with subprocess.Popen(flags, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as probe:
        try:
            control = send(probe, array("h", [0])*16000)
            if args.require_silero:
                require(control["detector"] == "silero_v6_3", "recurrent detector unavailable")
            if args.earshot:
                require(control["detector"] == "earshot", "invalid baseline")
            require(not any(control[k] for k in ("barge_ms","follow_ms","media_ms","wake_gate_ms",
                                                "conversation_ms","post_media_ms"))
                    and not any(control["wake_hits"] or []), "silence fired")
            if args.wake_pack:
                for i, preset in enumerate(PRESETS):
                    for wav in sorted(args.positives.glob(f"pos__{preset}__*.wav")):
                        result = send(probe, decode(wav))
                        controls[preset + "_total"] += 1
                        controls[preset + "_hit"] += int(result["wake_hits"][i])
                require(sum(v for k, v in controls.items() if k.endswith("_hit")) > 0,
                        "no positive wake control detected")
            if args.fleurs:
                speech = measure_speech(probe, args, control["detector"])
            else:
                check = {}
                for category, path in corpus(args.esc, args.fixtures):
                    clip = decode(path)
                    if category.startswith("prompt_") and category not in check:
                        # Score a known audible-level positive independently of
                        # the experiment. All quiet samples may legitimately miss.
                        ref = send(probe, level(clip, -20)[0])
                        require(ref["detector"] == control["detector"], "reference detector changed")
                        check[category] = ref["barge_ms"] is not None
                    samples, capped = level(clip, args.level)
                    res = send(probe, samples)
                    require(res["detector"] == control["detector"], "detector changed during evaluation")
                    require(bool(res["windows"]) == bool(args.wake_pack), "missing wake results")
                    groups[category].append(dict(res, limited=capped))
            probe.stdin.close()
            require(probe.wait(timeout=5) == 0, "probe failed")
        finally:
            if probe.poll() is None:
                probe.kill()
    if args.fleurs:
        return speech
    require(all(len(groups[name]) == 40 for name in ROOMS), "incomplete classes")
    negatives = [r for name, rows in groups.items() if name in ROOMS for r in rows]
    positives = [r for name, rows in groups.items() if name.startswith("prompt_") for r in rows]
    require(positives and len(check) == 3 and any(check.values()), "no speech control")
    return dict(suite="room-candidates", version=2, esc_digest=AUDIO, detector=control["detector"],
                prompt_digest=digest(args.fixtures/"manifest.json"), probe_digest=digest(args.probe),
                frame_p90_dbfs=args.level, silence_ok=True, wake_controls=dict(controls),
                speech_controls_at_minus20=check,
                environment=summarize(negatives), prompts=summarize(positives),
                groups={name:summarize(rows) for name,rows in sorted(groups.items())})


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for arg in ("probe", "esc", "fixtures", "wake-pack", "ort-lib", "positives", "fleurs"):
        parser.add_argument("--" + arg, type=Path)
    parser.add_argument("--level", type=int, choices=range(-40,-15))
    parser.add_argument("--self-test", action="store_true")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--require-silero", action="store_true", help="Fail on unavailability or fallback")
    mode.add_argument("--earshot", action="store_true", help="Score first-stage detector alone")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        pcm = array("h", [256, -256])*1600
        quiet, capped = level(pcm, -30)
        require(not capped and max(quiet)==1036 and sum(quiet)==0, "gain")
        pcm[0]=32767
        hot, capped = level(pcm, -20)
        require(capped and max(hot)==32000,"clip")
        raw = dict(barge_ms=None, media_ms=None, follow_ms=320, conversation_ms=140, post_media_ms=280, limited=False, windows=0,
                   wake_gate_ms=120, wake_hits=None)
        raw.update(conversation_trim_ms=0, post_media_trim_ms=0)
        result=summarize([raw,dict(raw,barge_ms=460,post_media_ms=800)])
        require(result["speaking"]["hits"]==1 and result["any_wake_gate"]==2
                and result["post_media"]["p95_ms"]==800 and result["conversation"]["p50_ms"]==140
                and result["post_media"]["within_560_ms"]==1 and result["post_media"]["retained_clip_start"]==2
                and result["wake_hits"] is None,"gate is not wake")
        print('{"status":"pass"}')
        return
    if args.fleurs:
        if not args.probe or args.level is not None or any((args.esc, args.fixtures, args.wake_pack, args.ort_lib, args.positives)):
            parser.error("--fleurs requires only --probe and uses fixed levels")
    elif not all((args.esc,args.fixtures,args.probe)) or sum(map(bool,[args.wake_pack,args.ort_lib,args.positives])) not in (0,3):
        parser.error("specify --probe, --esc, --fixtures and optionally all three wake inputs")
    if args.level is None:
        args.level = -24
    print(json.dumps(run(args)))


if __name__ == "__main__":
    try:
        require(sys.byteorder=="little","requires little-endian PCM")
        main()
    except (OSError, ValueError, KeyError, TypeError, EOFError, RuntimeError, ImportError, wave.Error, subprocess.SubprocessError):
        print('{"status":"invalid_audio_or_probe"}')
        raise SystemExit(2)
