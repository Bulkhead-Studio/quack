#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Compare independent full dialogue runs on identical synthetic audio, entirely offline.

One --family JSON report per run in each directory. Include the default household
profile in both directories to additionally guard the wider conversation benchmark.
"""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import runpy
import sys

RUNNER = Path(__file__).with_name("quack-dialogue-eval.py")
D = runpy.run_path(str(RUNNER))
PROFILES = {"family": "FAMILY", "household": "SPEC"}
P50_MS, P95_MS = 1200, D["RESPONSE_MS"]


class InvalidEvidence(Exception):
    """Only fixed error codes may reach the scorecard."""


def require(ok, code):
    if not ok:
        raise InvalidEvidence(code)


def hex_id(value, length):
    return isinstance(value, str) and re.fullmatch(f"[a-f0-9]{{{length}}}", value)


def benchmark(profile):
    source = D[PROFILES[profile]]
    spec = D["decode_report"](source.read_bytes())
    cases = {(scene, case["id"], lang): case for scene, turns in D["catalogue"](spec)
             for case, lang, _ in turns}
    return D["digest"](source), spec["version"], cases


def read_runs(directory):
    require(directory.is_dir(), "missing_directory")
    for path in sorted(directory.glob("*.json")):
        require(path.is_file() and not path.is_symlink() and path.stat().st_size <= 4_000_000,
                "invalid_report_file")
        yield D["decode_report"](path.read_bytes())


def verify_delivery(case, turn, lang):
    """A reported pass cannot contradict the replay telemetry."""
    require(turn["error"] is None and turn["sound_intro_reject_reason"] is None
            and all(turn[k] is False for k in ("device_prompt", "sound_intro_rejected",
                                                "pre_play_speech_suppressed"))
            and (case["reply"] == "ignore" or turn["held_back"] is False), "blocked_delivery")
    metrics = ("output_ms", "voiced_ms", "peak", "words", "clipped_samples")
    require(all(type(turn[k]) is int for k in metrics), "invalid_audio")
    if case["reply"] == "speech":
        require(60 <= turn["voiced_ms"] <= turn["output_ms"] <= 30000
                and 0 < turn["peak"] <= 32768 and 0 < turn["words"] <= case.get("limit", 32)
                and 0 <= turn["clipped_samples"] <= turn["output_ms"] * 24 * .001
                and turn["output_class"] == lang, "missing_voice")
        require(type(turn["packet_ms"]) is int and type(turn["response_ms"]) is int
                and -400 <= turn["packet_ms"] <= turn["response_ms"], "missing_timing")
    else:
        require(not any(turn[k] for k in metrics), "unexpected_speech")
    actions = turn["actions"]
    require(isinstance(actions, list) and type(turn["calls"]) is int
            and turn["calls"] == len(actions), "missing_actions")
    for action in actions:
        require(all(action.get(k, False) is False for k in ("withdrawn", "timer_conflict")),
                "blocked_action")
        # A queryless music stop can precede the requested cow sound.
        if action["name"] == case.get("call") and case.get("query"):
            require(action.get("effective_query_match", True) is True, "wrong_target")


def verify_effects(case, turn):
    """A passing family row must retain the evidence behind its verdict."""
    for phase in ("music_before", "music_after"):
        require(turn.get("projected_" + phase) is case.get(phase, False), "wrong_music_state")
    recognition = turn["recognition"]
    if "contrast" in case:
        require(recognition.get("contrast") == case["contrast"], "wrong_recognition")
    if case.get("compound"):
        require(recognition.get("stop_before_cow") is True, "missing_clause")
    actions = turn["actions"]
    require(type(turn["done_ms"]) is int and turn["done_ms"] <= P95_MS + turn["output_ms"],
            "slow_completion")
    if actions:
        require(type(turn["tool_ms"]) is int and -400 <= turn["tool_ms"] <= P95_MS, "slow_action")
    if case["reply"] == "speech":
        require(type(turn["playout_ms"]) is int and turn["response_ms"] <= turn["playout_ms"]
                and 0 <= turn["playout_ms"] - turn["packet_ms"] - turn["output_ms"] <= D["FAMILY_GAP_MS"]
                and turn["output_ms"] <= D["FAMILY_AUDIO_MS"], "bad_playout")
    for action in actions:
        require(all(action.get(k, False) is False for k in ("blocked_game", "blocked_retry",
                                                           "blocked_story", "deduplicated"))
                and action.get("applied_action", action.get("action")) == action.get("action"),
                "blocked_action")
    if not case.get("call"):
        require(not actions, "unexpected_action")
    elif case["call"] == "sounds":
        require(len(actions) in ((1, 2) if case.get("compound") else (1,))
                and actions[-1]["name"] == "sounds" and actions[-1].get("action") == "play"
                and actions[-1].get("sound_match") is True
                and actions[-1].get("take") in ("initial", "same", "changed"), "missing_sound")
    elif case["call"] == "music":
        require(len(actions) == 1 and actions[0]["name"] == "music"
                and actions[0].get("action") == "play" and turn["selection"] == "requested", "missing_music")
    elif case["call"] == "media_stop":
        require(len(actions) == 1 and recognition.get("heard_stop") is True
                and recognition.get("contrast") == "neither", "missing_stop")
    else:
        raise InvalidEvidence("unknown_family_effect")
    if len(actions) == 2 or case.get("call") == "media_stop":
        require(actions[0]["name"] == "media_stop" or (actions[0]["name"] == "music"
                and actions[0].get("action") == "stop"), "wrong_stop")


def score(reference, candidate, model, client, git_sha):
    require(model in D["MODELS"] and hex_id(git_sha, 12), "invalid_candidate_identity")
    fixtures, seen = {}, set()
    grader = D["digest"](RUNNER)
    suites = {name: benchmark(name) for name in PROFILES}

    def batch(runs, expected=None):
        identities, trials, successes, scene_passes, latencies = set(), Counter(), Counter(), Counter(), {}
        timings = {}
        for report in runs:
            profile = report["profile"]
            require(profile in suites and report["suite"] == "quack-dialogue", "wrong_suite")
            spec_sha, version, cases = suites[profile]
            identity = report["client_sha256"], report["git_sha"]
            require(hex_id(identity[0], 64) and hex_id(identity[1], 12)
                    and (expected is None or identity == expected), "wrong_build")
            identities.add(identity)
            require(report["model"] == model, "wrong_model")
            require(report["spec_sha256"] == spec_sha and report["version"] == version
                    and report["grader_sha256"] == grader, "stale_grader_or_cases")
            digest = report["fixture_digest"]
            require(hex_id(digest, 64) and fixtures.setdefault(profile, digest) == digest, "fixture_mismatch")
            require(report["audio_check_model"] == D["ASR_SHA"], "missing_audio_audit")
            run = report["run_id"]
            require(hex_id(run, 32) and run not in seen, "duplicate_or_missing_run")
            seen.add(run)
            trials[profile] += 1
            turns = report["turns"]
            require(cases and [(t["scene"], t["id"], t["lang"]) for t in turns] == list(cases),
                    "incomplete_scenes")
            counts = Counter(t["status"] for t in turns)
            require(counts.keys() <= {"passed", "failed"} and report["counts"] == dict(counts)
                    and all(type(n) is int for n in report["counts"].values())
                    and report["status"] == ("fail" if counts["failed"] else "pass"), "incomplete_run")
            scenes = {}
            for ((scene, name, lang), case), turn in zip(cases.items(), turns):
                spoken = case["reply"] == "speech"
                passed = turn["status"] == "passed"
                require(all(isinstance(turn[k], list) for k in ("issues", "projected_issues"))
                        and D["turn_status"](turn) == turn["status"], "conflicting_verdict")
                if passed:
                    verify_delivery(case, turn, lang)
                    if profile == "family":
                        verify_effects(case, turn)
                if spoken and (profile == "family" or D["spoken_target"](case, lang, []) != "unscored"):
                    observed = turn.get("audio_check")
                    require(observed == "target_heard" or (not passed and observed in (
                        "target_not_heard", "bad_sound_intro_audio", "no_audio", "no_recognition")),
                        "unverified_speech")
                if case["reply"] != "ignore":
                    raw, projected = turn["response_ms"], turn["projected_response_ms"]
                    require(all((not passed and ms is None) or type(ms) is int and -30200 <= ms <= 90000
                                for ms in (raw, projected)), "missing_timing")
                    if passed:
                        require(-400 <= raw <= projected <= P95_MS, "inconsistent_timing")
                        timings.setdefault(f"{profile}/{scene}/{name}", []).append(projected)
                    # A fast wrong answer is not a speed improvement.
                    if (spoken and not case.get("compound") and projected is not None
                            and not (set(turn["issues"] + turn["projected_issues"]) - {"slow_response"})):
                        latencies.setdefault(profile, []).append(projected)
                key = f"{profile}/{scene}"
                successes[f"{key}/{name}"] += int(passed)
                scenes[key] = scenes.get(key, True) and passed
            scene_passes.update(scenes)
        k = trials["family"]
        require(k >= 3 and all(n == k for n in trials.values()), "insufficient_trials")
        require(len(identities) == 1, "mixed_builds")
        identity = identities.pop()
        return (dict(client_sha256=identity[0], git_sha=identity[1],
                     trials=k, profiles=sorted(trials), passed=sum(successes.values()),
                     total=k * len(successes), scenes=len(scene_passes),
                     failures={key:k-n for key, n in successes.items() if n < k},
                     pass_pow_k=sum(n == k for n in scene_passes.values()) / len(scene_passes),
                     simple_speech_ms={p:D["stats"](latencies.get(p, [])) for p in trials}),
                successes, identity, timings)

    ref, before, ref_id, old_times = batch(reference)
    cand, after, cand_id, new_times = batch(candidate, (client, git_sha))
    require(ref["trials"] == cand["trials"] and before.keys() == after.keys(), "unpaired_runs")
    regressions = sorted(key for key in before if before[key] > after[key])
    issues = []
    if regressions:
        issues.append("lost_case")
    # Compare identical turns. One slow trial is noisy, disjoint repeated samples are actionable.
    slower = sorted(key for key in old_times.keys() & new_times.keys()
                    if len(old_times[key]) == len(new_times[key]) == ref["trials"]
                    and min(new_times[key]) > max(old_times[key]) + 200)
    if slower:
        issues.append("consistently_slower")
    if cand["passed"] < cand["total"]:
        issues.append("failed_turn")
    deltas = dict(passed=cand["passed"] - ref["passed"], pass_pow_k=cand["pass_pow_k"] - ref["pass_pow_k"])
    # A faster optional profile must never mask a failed family budget.
    for profile in cand["profiles"]:
        deltas[profile] = {}
        for percentile, limit in (("p50", P50_MS), ("p95", P95_MS)):
            a = ref["simple_speech_ms"][profile][percentile]
            b = cand["simple_speech_ms"][profile][percentile]
            deltas[profile][percentile + "_ms"] = None if None in (a, b) else b - a
            if b is None or b > limit:
                issues.append(profile + "_slow_" + percentile)
    return dict(status="fail" if issues else "pass", issues=issues, model=model, fixtures=fixtures,
                comparison="A/A" if ref_id == cand_id else "A/B", reference=ref, candidate=cand,
                deltas=deltas, regressions=regressions, slower=slower, targets_ms={"p50": P50_MS, "p95": P95_MS})


def self_test():
    from copy import deepcopy
    from unittest import TestCase

    check = TestCase()
    model, client, sha = D["MODELS"][0], "1" * 64, "a" * 12

    def graded_turn(case, lang, fault=None):
        """Drive the real dialogue grader with synthetic replay telemetry."""
        calls = []
        if case.get("compound"):
            # The expected cow subject does not match this queryless stop.
            calls.append(dict(name="music", arguments={"action":"stop"}, effective_query_match=False))
        if case.get("call"):
            args = {k:case[k] for k in ("reason", "duration_secs") if k in case}
            if case.get("action"):
                args["action"] = case["action"][0]
            take = {"replay":"same", "different":"changed"}.get(args.get("action"), "initial")
            calls.append(dict(name=case["call"], arguments=args, sound_match=True, take=take,
                              query_match=True, effective_query_match=True,
                              raw_selection="requested", selection="requested"))
        spoken = case["reply"] == "speech"
        script = lang if lang != "none" else "empty"
        raw = dict(calls=calls, timer_changed=case.get("call") == "timer", timer_ok=True,
                   timer_state="running", complete=True, quiet=False, held_back=False,
                   tool_speech=False, device_prompt=False, completions=1, premature=0,
                   recognition=dict(contrast=case.get("contrast", "neither"), heard_stop=True, stop_before_cow=True),
                   projected_music_before=case.get("music_before", False),
                   projected_music_after=case.get("music_after", False), error=None,
                   input_class=script, output_class=script if spoken else "empty",
                   checked_audio="target_heard" if spoken else "unscored", reply_match=True,
                   output_ms=300 if spoken else 0, voiced_ms=300 if spoken else 0,
                   peak=8000 if spoken else 0, clipped_samples=0, output_words=int(spoken),
                   input_ms=2000, preroll_ms=200, speech_start_ms=300, first_input_text_ms=1500,
                   final_input_text_ms=2400, grant_ms=2900, admission="heard", eos_ms=2300,
                   first_tool_ms=2650 if calls else None, turn_done_ms=3300,
                   first_audio_ms=2840 if spoken else None, first_voiced_ms=2850 if spoken else None,
                   last_audio_ms=3150 if spoken else None, playout_until_ms=3170 if spoken else None)
        if fault:
            raw.update(fault)
        check.assertTrue(D["valid_turn"](raw))
        result = D["grade"](case, raw, lang, model)
        status = D["turn_status"](result)
        check.assertEqual(status, "failed" if fault else "passed")
        return dict(result, audio_check=raw["checked_audio"], status=status)

    def samples(profile, first):
        digest, version, cases = benchmark(profile)
        rows = [dict(graded_turn(case, lang), scene=scene, id=name, lang=lang)
                for (scene, name, lang), case in cases.items()]
        return [dict(profile=profile, model=model, client_sha256=client, git_sha=sha, suite="quack-dialogue",
                     run_id=f"{number:032x}", version=version, spec_sha256=digest, fixture_digest="e"*64,
                     grader_sha256=D["digest"](RUNNER), audio_check_model=D["ASR_SHA"], status="pass",
                     counts={"passed":len(rows)}, turns=deepcopy(rows)) for number in range(first, first+3)]

    reference, candidate = samples("family", 1), samples("family", 4)

    def compare(runs, base=reference):
        return score(base, runs, model, client, sha)

    # Each injected loss in a single Hebrew trial must independently reject the entire candidate.
    blocked = {}
    cases = benchmark("family")[2]
    for issue, scene, name, fault in (
        ("slow_response", "cow-he", "cow", dict(grant_ms=4401)),
        ("recognition_mismatch", "cow-he", "cow", dict(recognition={"contrast":"digit"})),
        ("no_speech", "cow-he", "cow", dict(first_audio_ms=None, first_voiced_ms=None, last_audio_ms=None,
                                             playout_until_ms=None, output_ms=0, voiced_ms=0, output_words=0,
                                             peak=0, checked_audio="no_audio")),
        ("wrong_tool_sequence", "paused-he", "paused_stop_and_cow",
         dict(calls=[dict(name="media_stop", arguments={})])),
        ("audio_gap", "cow-he", "cow", dict(playout_until_ms=4000)),
    ):
        broken = deepcopy(candidate)
        row = next(t for t in broken[0]["turns"] if t["scene"] == scene and t["id"] == name)
        row.update(graded_turn(cases[scene, name, "he"], "he", fault))
        check.assertIn(issue, row["projected_issues"])
        broken[0].update(status="fail", counts={"failed":1, "passed":len(cases)-1})
        result = compare(broken)
        check.assertEqual(result["status"], "fail")
        check.assertEqual(result["regressions"], [f"family/{scene}/{name}"])
        blocked[issue] = result["candidate"]["passed"]

    both = compare(candidate + samples("household", 7), reference + samples("household", 10))
    check.assertEqual((both["status"], both["comparison"], both["candidate"]["pass_pow_k"]), ("pass", "A/A", 1))
    check.assertEqual((both["reference"]["client_sha256"], both["candidate"]["git_sha"]), (client, sha))
    for override, error in [
        (dict(status="skip"), "incomplete_run"), (dict(turns=[]), "incomplete_scenes"),
        (dict(run_id=reference[0]["run_id"]), "duplicate_or_missing_run"),
        (dict(spec_sha256="f"*64), "stale_grader_or_cases"), (dict(fixture_digest="f"*64), "fixture_mismatch"),
        (dict(client_sha256="f"*64), "wrong_build"), (dict(git_sha="b"*12), "wrong_build"),
        (dict(model="PRIVATE"), "wrong_model"), (dict(audio_check_model=None), "missing_audio_audit")
    ]:
        with check.assertRaisesRegex(InvalidEvidence, error):
            compare([dict(candidate[0], **override), *candidate[1:]])
    with check.assertRaisesRegex(InvalidEvidence, "insufficient_trials"):
        compare(candidate[:2])
    for override in (dict(audio_check="unscored"), dict(voiced_ms=0), dict(response_ms=None),
                     dict(recognition={"contrast":"digit"}), dict(actions=[], calls=0),
                     dict(output_ms=0), dict(peak=0), dict(words=0), dict(error="response_timeout"),
                     dict(held_back=True), dict(device_prompt=True), dict(sound_intro_rejected=True),
                     dict(pre_play_speech_suppressed=True), dict(clipped_samples=9999),
                     dict(playout_ms=None), dict(playout_ms=1500), dict(tool_ms=2201), dict(done_ms=2501),
                     dict(projected_music_after=True), dict(projected_response_ms=True), dict(issues=["PRIVATE"])):
        broken = deepcopy(candidate)
        next(row for row in broken[0]["turns"] if row["scene"] == "cow-he").update(override)
        with check.assertRaises(InvalidEvidence):
            compare(broken)
    for override in (dict(withdrawn=True), dict(effective_query_match=False),
                     dict(applied_action="replay"), dict(blocked_retry=True)):
        broken = deepcopy(candidate)
        row = next(t for t in broken[0]["turns"] if t["scene"] == "cow-he")
        row["actions"][-1].update(override)
        with check.assertRaises(InvalidEvidence):
            compare(broken)
    slow = deepcopy(candidate)
    for trial in slow:
        next(t for t in trial["turns"] if t["scene"] == "cow-he").update(projected_response_ms=1000)
    check.assertEqual(compare(slow)["slower"], ["family/cow-he/cow"])
    early = deepcopy(reference)
    next(t for t in early[0]["turns"] if t["scene"] == "paused-he" and t["id"] == "paused_stop_and_cow").update(
        status="failed", issues=["response_before_input_finished"], response_ms=-790)
    early[0].update(status="fail", counts={"failed":1, "passed":len(early[0]["turns"])-1})
    check.assertEqual(compare(candidate, early)["status"], "pass")
    for trial in slow:
        for row in trial["turns"]:
            row.update(projected_response_ms=1201)
    mixed = compare(slow + samples("household", 7), reference + samples("household", 10))
    check.assertIn("family_slow_p50", mixed["issues"])
    for trial in slow:
        for row in trial["turns"]:
            row.update(status="failed", projected_response_ms=2201, projected_issues=["slow_response"])
        trial.update(status="fail", counts={"failed":len(trial["turns"])})
    check.assertIn("family_slow_p95", compare(slow)["issues"])

    # More total successes must never conceal a newly broken language or request.
    left, right = deepcopy(reference), deepcopy(candidate)
    for trial, scene in ((left[0], "cow-en"), (left[1], "cow-en"), (right[0], "cow-he")):
        row = next(t for t in trial["turns"] if t["scene"] == scene)
        row.update(status="failed", issues=["wrong_sound"], audio_check="target_not_heard")
        trial.update(status="fail", counts={"failed":1, "passed":len(trial["turns"])-1})
    result = compare(right, left)
    check.assertEqual(result["deltas"]["passed"], 1)
    check.assertIn("lost_case", result["issues"])
    check.assertLess(result["candidate"]["pass_pow_k"], 1)
    check.assertEqual(compare(candidate, left)["status"], "pass")
    return dict(status="pass", issues=[], family_cases=len(candidate[0]["turns"]),
                clean_passes=compare(candidate)["candidate"]["passed"], rejected_candidates=blocked)


class Parser(argparse.ArgumentParser):
    def error(self, message):
        raise InvalidEvidence("invalid_arguments")


def main():
    parser = Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--json", action="store_true", help="always emit JSON")
    parser.add_argument("--model", help="expected wire model ID")
    parser.add_argument("--git-sha", help="expected 12-digit candidate build ID")
    for name in ("candidate", "reference", "client"):
        parser.add_argument("--" + name, type=Path)
    try:
        args = parser.parse_args()
        inputs = (args.reference, args.candidate, args.client, args.model, args.git_sha)
        if args.self_test:
            require(not any(v is not None for v in inputs), "mixed_modes")
            result = self_test()
        else:
            require(all(inputs), "missing_promotion_inputs")
            require(args.client.is_file() and args.client.stat().st_size, "missing_client")
            with args.client.open("rb") as binary:
                digest = hashlib.file_digest(binary, "sha256").hexdigest()
            result = score(read_runs(args.reference), read_runs(args.candidate), args.model, digest, args.git_sha)
    except InvalidEvidence as exc:
        result = dict(status="fail", issues=[str(exc)])
    except (KeyError, TypeError, ValueError, OSError, RecursionError, AttributeError, OverflowError):
        result = dict(status="fail", issues=["invalid_promotion_evidence"])
    print(json.dumps(result, allow_nan=False))
    return int(result["status"] != "pass")


if __name__ == "__main__":
    sys.exit(main())
