#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Score identical synthetic voice conversations against the deployed voice transports.

Prepare once on macOS with --prepare --fixtures DIR. Reuse that immutable directory
for both providers. Only --live connects. Tool effects are simulated and no audio is played.
"""

from __future__ import annotations

import argparse
from array import array
import hashlib
import json
import math
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import wave

ROOT = Path(__file__).resolve().parents[1]
SPEC = ROOT / "eval/dialogue.json"
MODELS = ("grok-voice-latest", "gpt-live-1.1-codex")
RATE = 16000


def self_test():
    from unittest import TestCase
    check = TestCase()
    case = dict(call="timer", action=["set"], duration_secs=180, reply="speech")
    good = dict(input_ms=2000, preroll_ms=200, eos_ms=2600, first_audio_ms=3210,
                first_tool_ms=2930, input_class="en", output_class="en", output_ms=800,
                peak=1900, completions=1, premature=0, complete=True, quiet=False,
                output_words=4, error=None, calls=[dict(name="timer", arguments={"action":"set","duration_secs":180})])
    check.assertEqual(grade(case, good, "en")["issues"], [])
    for key, wrong in (("calls", []), ("calls", good["calls"] * 2),
                       ("calls", [dict(name="timer", arguments={"action":"set","duration_secs":60})]),
                       ("first_tool_ms", 600), ("output_class", "he"), ("peak", 0),
                       ("complete", False), ("first_audio_ms", 7000),
                       ("premature", 1), ("completions", 2), ("error", "provider_error")):
        check.assertTrue(grade(case, dict(good, **{key:wrong}), "en")["issues"], key)
    quiet = dict(good, input_class="empty", output_class="empty", peak=0, calls=[],
                 first_audio_ms=None, first_tool_ms=None, output_words=0, output_ms=0, eos_ms=None,
                 completions=0, quiet=True, complete=False)
    check.assertEqual(grade(dict(reply="ignore"), quiet, "ru")["issues"], [])
    for bad in [dict(quiet, quiet=False), dict(quiet, error="timeout"), good,
                dict(quiet, calls=[dict(name="music", arguments={"action":"play"})])]:
        check.assertTrue(grade(dict(reply="ignore"), bad, "ru")["issues"])
    play = dict(quiet, complete=True, quiet=False, input_class="en", completions=1, first_tool_ms=2800,
                calls=[dict(name="music", arguments={"action":"play"}, query_match=False)])
    song = dict(reply="silent", call="music", action=["play"], query="test song")
    check.assertIn("wrong_target", grade(song, play, "en")["issues"])
    play["calls"][0]["query_match"] = True
    check.assertEqual(grade(song, play, "en")["issues"], [])
    print(json.dumps(dict(status="pass", negative_controls=16)))
    return 0


def grade(case, result, lang):
    issues = []
    calls = result["calls"]
    ignore = case["reply"] == "ignore"
    spoken = result["output_ms"] > 0 and result["peak"] > 0
    if result.get("error"):
        issues.append("transport_error")
    if not result["complete"] and not (ignore and result["quiet"]):
        issues.append("incomplete")
    if result["premature"] or result["completions"] > 1:
        issues.append("extra_completion")
    expected = case.get("call")
    if ignore:
        if any(c["name"] != "conversation_end" or c["arguments"].get("reason") != "not_addressed" for c in calls):
            issues.append("unrequested_tool")
        if len(calls) > 1:
            issues.append("repeated_tool")
    elif [c["name"] for c in calls] != ([expected] if expected else []):
        issues.append("wrong_tool_sequence")
    elif expected:
        args = calls[0]["arguments"]
        if case.get("action") and args.get("action") not in case["action"]:
            issues.append("wrong_action")
        for key in ("duration_secs", "reason"):
            if key in case and args.get(key) != case[key]:
                issues.append("wrong_" + key)
        if "query" in case and calls[0].get("query_match") is not True:
            issues.append("wrong_target")
    if case["reply"] == "speech":
        if not spoken or result["first_audio_ms"] is None:
            issues.append("no_speech")
        if result["output_class"] != lang:
            issues.append("reply_language")
        if not 0 < result["output_words"] <= case.get("limit", 32):
            issues.append("reply_length")
    elif result["output_ms"] or result["output_words"]:
        issues.append("unexpected_speech")
    start = result["input_ms"] + result["preroll_ms"]
    events = [t for t in (result["first_audio_ms"], result["first_tool_ms"]) if t is not None]
    if events and min(events) < start - 400 and not ignore:
        issues.append("response_before_input_finished")
    end = result["eos_ms"]
    first = result["first_audio_ms"] if case["reply"] == "speech" else result["first_tool_ms"]
    latency = first - start if first is not None and not ignore else None
    if latency is not None and latency > 2200:
        issues.append("slow_response")
    return dict(issues=issues, input_class=result["input_class"], output_class=result["output_class"],
                words=result["output_words"], calls=len(calls), response_ms=latency,
                endpoint_ms=end - start if end is not None else None,
                audio_after_endpoint_ms=result["first_audio_ms"] - end
                if result["first_audio_ms"] is not None and end is not None else None)


def catalogue(spec):
    languages = spec["languages"]
    for scene, cases in spec["scenes"].items():
        for n, primary in enumerate(languages if scene != "quiet" else ["none"]):
            turns = []
            for case in cases:
                k = (n + case.get("switch", 0)) % len(languages)
                lang = languages[k] if "text" in case else "none"
                turns.append((case, lang, case["text"][k] if "text" in case else ""))
            yield f"{scene}-{primary}", turns


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def mix_noise(samples):
    # Seeded, entirely synthetic irregular impacts on a low fan noise floor.
    rng = random.Random(42)
    fan, ring = 0.0, 0.0
    for i, value in enumerate(samples):
        fan = .85 * fan + rng.uniform(-245, 245)
        if i in (2530, 7872, 8345, 25667, 34001, 34250, 47888):
            ring = 1900.0
        ring *= .9987
        y = value + fan + ring * (math.sin(i * .93) + math.sin(i * 1.78))
        samples[i] = max(-32768, min(32767, round(y)))


def render(case, lang, text, path):
    if text:
        # Apple system TTS, always file output. Never route QA to an audio device.
        voice = {"en":"Samantha", "he":"Carmit", "ru":"Milena"}[lang]
        subprocess.run(["say", "-v", voice, "-o", str(path), "--file-format", "WAVE",
                        "--data-format", "LEI16@16000", text],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        with wave.open(str(path), "rb") as wav:
            if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (RATE, 1, 2):
                raise ValueError("unexpected TTS format")
            samples = array("h", wav.readframes(wav.getnframes()))
        voiced = [i for i, sample in enumerate(samples) if abs(sample) > 160]
        if not voiced:
            raise ValueError("no speech synthesized")
        samples = samples[max(0, voiced[0]-800):voiced[-1]+801]
        factor = 16384 / max(abs(x) for x in samples)
        samples = array("h", (round(x * factor) for x in samples))
    else:
        samples = array("h", [0]) * (3 * RATE)
    if case.get("noise") or case.get("synth") == "kitchen":
        mix_noise(samples)
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, RATE, len(samples), "NONE", "none"))
        out.writeframes(samples.tobytes())


def prepare(spec, directory):
    directory.mkdir(parents=True, exist_ok=False, mode=0o700)
    files = {}
    for _, turns in catalogue(spec):
        for case, lang, text in turns:
            name = f"{lang}-{case['id']}.wav"
            render(case, lang, text, directory / name)
            files[name] = digest(directory / name)
    (directory / "manifest.json").write_text(json.dumps(
        dict(spec=digest(SPEC), files=files), sort_keys=True, indent=2))
    print(json.dumps(dict(status="ready", fixtures=len(files), digest=digest(directory/"manifest.json"))))


def run_scene(bundle, files, model, cli, state, turns):
    """A fresh session per scene. Reuse the same session for every turn inside it."""
    with tempfile.TemporaryDirectory(prefix="quack-dialogue-") as tmp:
        directory = Path(tmp)
        feed = []
        for case, lang, _ in turns:
            name = f"{lang}-{case['id']}.wav"
            audio = bundle / name
            if audio.is_symlink() or digest(audio) != files[name]:
                raise ValueError("fixture hash mismatch")
            (directory / name).write_bytes(audio.read_bytes())
            feed.append(dict(wav=name, expected_query=case.get("query")))
        path = directory / "feed.json"
        path.write_text(json.dumps(feed))
        env = {"PATH":"/usr/local/bin:/usr/bin:/bin", "QUACK_0DB_QA":"1", "TMPDIR":tmp}
        try:
            result = subprocess.run([cli, "voice-replay", "--state-dir", state, "--model", model,
                                     "--out-dir", directory/"result", "--cases", path],
                                    env=env, capture_output=True, stdin=subprocess.DEVNULL, cwd=tmp,
                                    timeout=40+len(turns)*51)
            report = json.loads(result.stdout)
        except subprocess.TimeoutExpired:
            return {"error":"timeout"}
        except (OSError, ValueError):
            return {"error":"unavailable"}
        if not isinstance(report, dict):
            return {"error":"invalid_report"}
        error = str(report.get("error", ""))
        if "quota_exhausted" in error:
            return {"error":"skipped_depleted"}
        if "missing_credentials" in error:
            return {"error":"missing_credentials"}
        if result.returncode or error:
            return {"error":"connection_failed"}
        if report.get("model") != model or report.get("closed") is not True:
            return {"error":"invalid_report"}
        return report


def stats(values):
    seq = sorted(t for t in values if t is not None)
    return {"n":len(seq), **{k:seq[math.ceil(p * len(seq))-1] if seq else None
                              for k, p in (("p50", .50), ("p95", .95), ("max", 1.0))}}


def evaluate(args, spec):
    bundle = args.fixtures.resolve()
    manifest = json.loads((bundle/"manifest.json").read_bytes())
    if manifest["spec"] != digest(SPEC):
        raise ValueError("stale fixtures")
    available = dict(catalogue(spec))
    selected = args.scene or list(available)
    if not set(selected) <= set(available) or len(set(selected)) != len(selected):
        raise ValueError("unknown or duplicate scene")
    records, cold = [], []
    unavailable = None
    strikes = 0
    for scene in selected:
        turns = available[scene]
        if not unavailable:
            raw = run_scene(bundle, manifest["files"], args.model, args.quackctl.resolve(),
                            args.state_dir.resolve(), turns)
            if not raw.get("error"):
                cold.append(raw["connect_ms"])
                strikes = 0
            else:
                strikes += 1
                if raw["error"] in ("missing_credentials", "skipped_depleted") or strikes >= 2:
                    unavailable = raw["error"]
        else:
            raw = {"error":unavailable}
        reported = raw.get("turns", [])
        for i, (case, lang, _) in enumerate(turns):
            status = raw.get("error")
            if not status and i < len(reported):
                turn = reported[i]
                if turn.get("error") == "skipped_depleted":
                    status = unavailable = "skipped_depleted"
                else:
                    outcome = grade(case, turn, lang)
                    status = "failed" if outcome["issues"] else "passed"
            else:
                status = status or unavailable or "missing_turn"
            record = dict(scene=scene, id=case["id"], lang=lang, status=status)
            if status in ("passed", "failed"):
                record.update(outcome)
            records.append(record)
        print(scene, ",".join(t["status"] for t in records[-len(turns):]), file=sys.stderr, flush=True)
    counts = {s:sum(row["status"] == s for row in records) for s in sorted({r["status"] for r in records})}
    other = set(counts) - {"passed", "skipped_depleted"}
    status = "fail" if other else "skip" if counts.get("skipped_depleted") else "pass"
    print(json.dumps(dict(suite="quack-dialogue", version=spec["version"], model=args.model,
                          status=status, counts=counts, fixture_digest=digest(bundle/"manifest.json"),
                          client_sha256=digest(args.quackctl), connect_ms=stats(cold),
                          response_ms=stats(row.get("response_ms") for row in records),
                          turns=records), ensure_ascii=True))
    return int(status == "fail")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", action="store_true", help="Generate synthetic speech with macOS say -o")
    mode.add_argument("--self-test", action="store_true", help="Offline grading with negative controls")
    mode.add_argument("--live", action="store_true", help="Use the specified signed-in test model only")
    parser.add_argument("--model", choices=MODELS)
    parser.add_argument("--state-dir", type=Path)
    parser.add_argument("--quackctl", type=Path)
    parser.add_argument("--fixtures", type=Path)
    parser.add_argument("--scene", action="append", help="Limit to this scene, e.g. music-he (repeatable)")
    parser.add_argument("--json", action="store_true", help="Output is always JSON")
    args = parser.parse_args()
    spec = json.loads(SPEC.read_bytes())
    if args.self_test:
        return self_test()
    if not args.fixtures:
        parser.error("--fixtures is required")
    if args.prepare:
        prepare(spec, args.fixtures)
        return 0
    if not (args.model and args.quackctl and args.state_dir):
        parser.error("--live requires --model, --state-dir and --quackctl")
    try:
        return evaluate(args, spec)
    except (ValueError, OSError, KeyError, TypeError, AttributeError, OverflowError):
        print('{"status":"fail","error":"invalid_fixture_or_report"}')
        return 2


if __name__ == "__main__":
    sys.exit(main())
