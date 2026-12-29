#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Compare independent full dialogue runs on identical synthetic audio, entirely offline.

One --family JSON report per run in each directory. Include the default household
profile in both directories to additionally guard the wider conversation benchmark.

`status` is the finished standard. `canary` says what got better than the build the
household already runs, and what stops it from shipping. Totals and speeds count as
different only when every trial of one build lies outside every trial of the other.
A single case looks lost when most of its trials are. Runs of that scene alone, under
retry/ in each directory, confirm or clear it.
"""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import runpy
from statistics import median
import subprocess
import sys

RUNNER = Path(__file__).with_name("quack-dialogue-eval.py")
D = runpy.run_path(str(RUNNER))
PROFILES = {"family": "FAMILY", "household": "SPEC"}
P50_MS, P95_MS = 1200, D["RESPONSE_MS"]
# The agreed finish line. Announcements and unrequested actions have no allowance.
DONE = dict(simple=.98, compound=.95, announced=1.0)
MARGIN_MS = 200
# WHY: if every turn fails at random 3% of the time, three trials wrongly block two good builds in ten, five
# block one in fifty.
TRIALS = 5
# WHY: today's build passes some cases about half the time. In random splits of its own runs, one evaluation in
# four "lost" a case that had not changed. Ten more runs of that case on both builds settle it.
RETRIES, RETRIES_LOST = 10, 3

COMPLAINTS = D["COMPLAINTS"]
LATE = COMPLAINTS["slow"]
CODES = frozenset().union(*COMPLAINTS.values())
LABELS = (*COMPLAINTS, "compound")
# The session never happened, so the family heard nothing. Account problems invalidate the run instead.
DROPPED = ("timeout", "connection_failed", "missing_turn")

# A paired run executes quackctl: this crate and the lockfile, with simulated tool effects. It never
# runs the appliance or these backends. check-invariants.py proves that no voice session names them.
UNREPLAYED = ("character_pipeline", "cloud_media", "cameras_providers", "companion", "device_log", "eval",
              "home_keel", "mcp_server", "memory_eval", "sound_source", "stock_packs")
REPLAYED = re.compile(rf"crates/quack-agent/(?!src/(?:{'|'.join(UNREPLAYED)})(?:/|\.rs$))"
                      r"|Cargo\.(?:toml|lock)$|\.cargo/|rust-toolchain")
LAB = ("crates/quack-agent/src/voice_replay.rs", "crates/quack-agent/src/voice_replay")
# INVARIANT: list only what the voice code never imports. An unlisted path counts as voice, so a new file
# is gated until someone lists it here. A single module of the appliance is never safe to list: the bridge
# uses health.rs to discard speech as echo, and ui/sensors.rs reads the microphone switch.
NOT_VOICE = re.compile(r"""(?x)
    [^/]+\.md$ | LICENSE$ | \.(?:agents|claude|github)/ | \.git(?:ignore|attributes)$ | \.private-patterns$
  | (?:brand|eval|ios|os|packs|qa|web)/ | tools/(?!speaker/)
  | packaging/(?!speaker/|wake-pack/|quack\.(?:toml|service|nft))
  | third_party/(?:README\.md$|femtovg|i-slint-backend-linuxkms)
  | crates/(?:quack-ui|spike-ui|quack-boot-splash|quack-fw-loader|quack-init|quack-mobile-ffi|webview-proto)/
  | crates/quack-agent/src/(?:companion_web/|voice_replay(?:/|\.rs$))
  | crates/(?:.+/)?(?:tests(?:/|\.rs$)|benches/|household_replay\.rs$)
""")
# Stops at the first unindented brace, so an odd module leaves test text behind and counts as voice.
TEST_MODULE = re.compile(r"^#\[cfg\((?:test|all\(test\b[^\n]*\))\)\]\n(?:#\[[^\n]*\]\n)*"
                         r"(?:pub(?:\([^)\n]*\))? )?mod \w+ \{\n.*?^\}\n", re.M | re.S)


class InvalidEvidence(Exception):
    """Only fixed error codes may reach the scorecard."""


def require(ok, code):
    if not ok:
        raise InvalidEvidence(code)


def hex_id(value, length):
    return isinstance(value, str) and re.fullmatch(f"[a-f0-9]{{{length}}}", value)


def voice_changes(repo, base, head=None):
    """Files that could change what Quack hears, decides or says since `base`. No head means the working tree."""
    def git(*args, ok=(0,)):
        done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True)
        require(done.returncode in ok, "unknown_revision")
        return done.stdout

    def shipped(rev, name):
        if rev is None:
            path = Path(repo) / name
            raw = path.read_bytes() if path.is_file() else b""
        else:
            raw = git("show", f"{rev}:{name}", ok=(0, 128))
        return TEST_MODULE.sub("", raw.decode(errors="replace")) if name.endswith(".rs") else raw

    require(all(re.fullmatch("[a-f0-9]{7,40}", rev or base) for rev in (base, head)), "unknown_revision")
    git("cat-file", "-e", base + "^{commit}")
    names = git("diff", "--name-only", "--no-renames", "-z", base, *([head] if head else []))
    if head is None:
        names += git("ls-files", "--others", "--exclude-standard", "-z")
    return [name for name in sorted(set(names.decode().split("\0")) - {""})
            if not NOT_VOICE.match(name) and shipped(base, name) != shipped(head, name)]


FUNCTION = re.compile(r"^([ \t]*)(?:pub(?:\([^)\n]*\))? )?(?:async )?fn (\w+)\b(?:[^\n]*(?:\{[^\n]*\}|;)$|.*?^\1\}$)", re.M | re.S)
CONST_ITEM = re.compile(r"^([ \t]*)(?:pub(?:\([^)\n]*\))? )?(?:const|static) ([A-Z][A-Z0-9_]*)\b[^;]*;", re.M | re.S)


def edited_proofs(repo, base, tests):
    """Known-failing tests whose own code, or a test helper/constant they reach, changed since `base`.

    WHY: a fix is proven by the replay that failed before it. Relaxing that replay in the same change
    would prove nothing.
    """
    def git(*args):
        done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
        require(done.returncode in (0, 1), "unknown_revision")
        return done.stdout

    def helpers(rev):
        """Test functions and constants by file, then by name."""
        spec = ["--", "crates/quack", "crates/quack-agent"]
        found = git("grep", "-lE", r"#\[(cfg\(test|cfg\(all\(test|test|tokio::test)", *([rev] if rev else []), *spec)
        names = sorted({line.split(":", 1)[-1] for line in found.splitlines() if line.endswith(".rs")}
                       | {name for name in git("ls-tree", "-r", "--name-only", rev or "HEAD", *spec).splitlines()
                          if name.endswith("household_replay.rs")})
        files = {}
        for name in names:
            path = Path(repo) / name
            text = git("show", f"{rev}:{name}") if rev else path.read_text() if path.is_file() else ""
            if not NOT_VOICE.match(name):
                text = "".join(TEST_MODULE.findall(text))
            functions = files.setdefault(name, {})
            for match in FUNCTION.finditer(text):
                functions[match[2]] = functions.get(match[2], "") + match[0]
                # A module's own functions are nested one level down.
                for inner in FUNCTION.finditer(match[0][len(match[1]) + 1:]):
                    functions.setdefault(inner[2], inner[0])
            for match in CONST_ITEM.finditer(text):
                functions[match[2]] = functions.get(match[2], "") + match[0]
        return files

    def proof(files, test):
        """Follow calls and constants inside the file first, then in one other file of its crate."""
        name = test.rsplit("::", 1)[-1]
        queue = [(path, name) for path, functions in files.items() if name in functions]
        seen = {}
        while queue:
            path, called = queue.pop()
            if (path, called) in seen:
                continue
            seen[path, called] = body = files[path][called]
            refs = set(re.findall(r"\b([a-z_]\w*)\s*\(", body)) | set(re.findall(r"\b([A-Z][A-Z0-9_]{1,})\b", body))
            for word in refs - {called}:
                homes = [path] if word in files[path] else [
                    p for p, functions in files.items() if word in functions and p.split("/")[1] == path.split("/")[1]]
                if len(homes) == 1:
                    queue.append((homes[0], word))
        return seen

    old, new = helpers(base), helpers(None)
    return sorted(test for test in tests if not proof(old, test) or proof(old, test) != proof(new, test))


def same_lab(repo, one, other):
    """Two clients are comparable only when the same instrument measured both."""
    return subprocess.run(["git", "-C", str(repo), "diff", "--quiet", one, other, "--", *LAB],
                          capture_output=True).returncode == 0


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


def verify_effects(case, turn, late=False):
    """A correct family row must retain the evidence behind its verdict, even when it was late."""
    for phase in ("music_before", "music_after"):
        require(turn.get("projected_" + phase) is case.get(phase, False), "wrong_music_state")
    recognition = turn["recognition"]
    if "contrast" in case:
        require(recognition.get("contrast") == case["contrast"], "wrong_recognition")
    if case.get("compound"):
        require(recognition.get("stop_before_cow") is True, "missing_clause")
    actions = turn["actions"]
    require(type(turn["done_ms"]) is int and (late or turn["done_ms"] <= P95_MS + turn["output_ms"]),
            "slow_completion")
    if actions:
        require(type(turn["tool_ms"]) is int and -400 <= turn["tool_ms"]
                and (late or turn["tool_ms"] <= P95_MS), "slow_action")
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


def unrequested(case, turn):
    """The household got something nobody asked for. Doing nothing is a failure, not a wrong action."""
    if turn["status"] in DROPPED:
        return False
    wanted = {case.get("call"): case.get("action"), **case.get("also_allow", {})}
    if case.get("compound"):
        wanted.update(music=["stop", "pause"], media_stop=None)
    if case["reply"] == "ignore":
        wanted["conversation_end"] = None
    alike = ({"play", "replay", "different"}, {"stop", "pause"})  # The take and the track are judged separately.
    for action in turn["actions"]:
        name, verb = action["name"], action.get("applied_action", action.get("action"))
        if (any(action.get(k) for k in ("withdrawn", "blocked_game", "blocked_retry", "blocked_story", "deduplicated"))
                or name in ("clock_now", "weather", "web_search") or verb in ("search", "discover", "list", "get")):
            continue
        verbs = wanted.get(name)
        if name not in wanted or verbs and not any(verb == v or {verb, v} <= group for v in verbs for group in alike):
            return True
        if name == "sounds" and action.get("sound_match") is False and action.get("take") in ("initial", "same", "changed"):
            return True
        if name == "music" and action.get("selection") in ("wrong_title", "wrong_artist", "wrong_version"):
            return True
    return bool({"unexpected_timer_change", "wrong_duration_secs"} & set(turn["projected_issues"]))


def observe(profile, cases, turns):
    """Reduce one validated run to the facts the verdict needs. Lateness is kept apart from behavior."""
    run = dict(right=set(), harmed=set(), late=set(), dropped=set(), answer_ms={}, wait_ms={"spoken": {}, "silent": {}},
               failing=Counter(), done=Counter(), due=Counter())
    for ((scene, name, _), case), turn in zip(cases.items(), turns):
        key = f"{profile}/{scene}/{name}"
        dropped = turn["status"] in DROPPED
        if dropped:
            run["dropped"].add(key)
        codes = {"transport_error"} if dropped else set(turn["issues"]) | set(turn["projected_issues"])
        if "no_speech" in codes:
            # Silence has no playout, length or language. Count it once, as unannounced.
            codes -= {"unverified_playout", "reply_length", "reply_language",
                      "wrong_spoken_content", "model_phrase_mismatch"}
        right, late = not codes - LATE, bool(codes & LATE)
        run["failing"].update(label for label, known in COMPLAINTS.items() if codes & known)
        if case.get("compound") and not right:
            run["failing"]["compound"] += 1
        # A late two-part request is unfinished. Late simple requests are judged by the percentiles.
        kind, finished = ("compound", right and not late) if case.get("compound") else ("simple", right)
        run["due"][kind] += 1
        run["done"][kind] += finished
        if case.get("call") == "sounds" and case["reply"] == "speech":
            run["due"]["announced"] += 1
            # A dropped/timed-out sound turn never announced anything and cannot beat a silent one.
            if dropped:
                run["failing"]["unannounced"] += 1
            else:
                run["done"]["announced"] += not codes & COMPLAINTS["unannounced"]
        for label, found in (("right", right), ("late", right and late), ("harmed", unrequested(case, turn))):
            if found:
                run[label].add(key)
        # A fast wrong answer is not a speed improvement.
        if right and kind == "simple" and case["reply"] in ("speech", "silent"):
            waits = [turn["projected_response_ms"]]
            if profile == "family":
                waits += [turn["tool_ms"], turn["done_ms"] - turn["output_ms"]]
            medium = "spoken" if case["reply"] == "speech" else "silent"
            run["wait_ms"][medium][key] = max(ms for ms in waits if ms is not None)
            if medium == "spoken":
                run["answer_ms"][key] = turn["projected_response_ms"]
    return run


def beats(new, old, margin=0):
    """Every new trial is lower than every old one. Five trials each give a same-build fluke 1 chance in 252."""
    return bool(new and old) and max(new) + margin < min(old)


def took_turns(old, new):
    """The provider's speed drifts through the day. Measuring one build after the other compares two hours."""
    old, new = sorted(old), sorted(new)
    return all(a < b for a, b in zip(old, new[1:])) and all(a < b for a, b in zip(new, old[1:]))


def score(reference, candidate, model, client, git_sha, retries=((), ())):
    require(model in D["MODELS"] and hex_id(git_sha, 12), "invalid_candidate_identity")
    fixtures, seen = {}, set()
    grader = D["digest"](RUNNER)
    suites = {name: benchmark(name) for name in PROFILES}

    def examine(report, expected, whole=True):
        """Validate one report. Returns its profile, identity, target, scene results and observed facts."""
        profile = report["profile"]
        require(profile in suites and report["suite"] == "quack-dialogue", "wrong_suite")
        spec_sha, version, cases = suites[profile]
        identity = report["client_sha256"], report["git_sha"]
        require(hex_id(identity[0], 64) and hex_id(identity[1], 12)
                and (expected is None or identity == expected), "wrong_build")
        # An unoptimized client is slower and drops audio. It measures the compiler, not the change.
        require(report["optimized"] is True, "unoptimized_client")
        require(report["model"] == model, "wrong_model")
        require(report["spec_sha256"] == spec_sha and report["version"] == version
                and report["grader_sha256"] == grader, "stale_grader_or_cases")
        digest = report["fixture_digest"]
        require(hex_id(digest, 64) and fixtures.setdefault(profile, digest) == digest, "fixture_mismatch")
        require(report["audio_check_model"] == D["ASR_SHA"], "missing_audio_audit")
        run = report["run_id"]
        require(hex_id(run, 32) and run not in seen, "duplicate_or_missing_run")
        seen.add(run)
        require(type(report["started_at"]) is int and report["started_at"] > 0, "missing_start_time")
        turns = report["turns"]
        if not whole:
            chosen = {t["scene"] for t in turns}
            cases = {key: case for key, case in cases.items() if key[0] in chosen}
        require(cases and [(t["scene"], t["id"], t["lang"]) for t in turns] == list(cases),
                "incomplete_scenes")
        counts = Counter(t["status"] for t in turns)
        require(counts.keys() <= {"passed", "failed", *DROPPED} and report["counts"] == dict(counts)
                and all(type(n) is int for n in report["counts"].values())
                and report["status"] == ("fail" if counts.keys() - {"passed"} else "pass"), "incomplete_run")
        for ((_, _, lang), case), turn in zip(cases.items(), turns):
            if turn["status"] in DROPPED:
                continue
            spoken, ok = case["reply"] == "speech", turn["status"] == "passed"
            require(all(isinstance(turn[k], list) for k in ("issues", "projected_issues"))
                    and D["turn_status"](turn) == turn["status"], "conflicting_verdict")
            codes = set(turn["issues"]) | set(turn["projected_issues"])
            require(codes <= CODES, "unclassified_issue")
            right = not codes - LATE
            if right:
                verify_delivery(case, turn, lang)
                if profile == "family":
                    verify_effects(case, turn, late=not ok)
            if spoken and (profile == "family" or D["spoken_target"](case, lang, []) != "unscored"):
                observed = turn.get("audio_check")
                require(observed == "target_heard" or (not right and observed in (
                    "target_not_heard", "bad_sound_intro_audio", "no_audio", "no_recognition")),
                    "unverified_speech")
            if case["reply"] != "ignore":
                raw, projected = turn["response_ms"], turn["projected_response_ms"]
                require(all((not right and ms is None) or type(ms) is int and -30200 <= ms <= 90000
                            for ms in (raw, projected)), "missing_timing")
                if right:
                    require(-400 <= raw <= projected and (projected <= P95_MS or not ok), "inconsistent_timing")
        return profile, identity, cases, observe(profile, cases, turns)

    def batch(runs, expected=None):
        identities, trials, passed, scene_passes = set(), {}, Counter(), Counter()
        targets, started, all_turns = set(), {}, {}
        for report in runs:
            profile, identity, cases, facts = examine(report, expected)
            identities.add(identity)
            started.setdefault(profile, []).append(report["started_at"])
            targets.add(report["voice_target"])
            all_turns.setdefault(profile, []).extend(report["turns"])
            scenes = {}
            for (scene, name, _), turn in zip(cases, report["turns"]):
                key = f"{profile}/{scene}"
                passed[f"{key}/{name}"] += turn["status"] == "passed"
                scenes[key] = scenes.get(key, True) and turn["status"] == "passed"
            scene_passes.update(scenes)
            trials.setdefault(profile, []).append(facts)
        k = len(trials.get("family", ()))
        require(k >= TRIALS and all(len(runs) == k for runs in trials.values()), "insufficient_trials")
        require(len(identities) == 1, "mixed_builds")
        require(len(targets) == 1 and targets <= {None, *D["VOICE_TARGETS"]}, "mixed_targets")
        identity = identities.pop()

        def share(runs, kind):
            due = sum(run["due"][kind] for run in runs)
            return sum(run["done"][kind] for run in runs) / due if due else None

        def pooled(runs, medium):
            return D["stats"](ms for run in runs for ms in run["wait_ms"][medium].values())

        summary = dict(client_sha256=identity[0], git_sha=identity[1], trials=k, profiles=sorted(trials),
                       voice_target=targets.pop(), started_at=started,
                       passed=sum(passed.values()), total=k * len(passed), scenes=len(scene_passes),
                       failures={key: k - n for key, n in passed.items() if n < k},
                       pass_pow_k=sum(n == k for n in scene_passes.values()) / len(scene_passes),
                       completion={p: {kind: share(runs, kind) for kind in DONE} for p, runs in trials.items()},
                       unrequested=sum(len(run["harmed"]) for runs in trials.values() for run in runs),
                       answer_ms={p: D["stats"](ms for run in runs for ms in run["answer_ms"].values())
                                  for p, runs in trials.items()},
                       wait_ms={p: {medium: pooled(runs, medium) for medium in ("spoken", "silent")}
                                for p, runs in trials.items()},
                       complaints={p: {label: [run["failing"][label] for run in runs]
                                       for label in LABELS} for p, runs in trials.items()},
                       failure_summary={p: D["summarize_failures"](rows) for p, rows in all_turns.items()})
        return summary, trials, identity

    ref, before, ref_id = batch(reference)
    cand, after, cand_id = batch(candidate, (client, git_sha))
    k = ref["trials"]
    require(k == cand["trials"] and before.keys() == after.keys(), "unpaired_runs")
    require(all(took_turns(ref["started_at"][name], cand["started_at"][name]) for name in before), "builds_did_not_alternate")

    improved, blockers, lost, flaky, harmed, slower = set(), set(), [], [], [], []
    for profile in before:
        old, new = before[profile], after[profile]

        def tally(runs, label):
            return Counter(key for run in runs for key in run[label])

        was, now = tally(old, "right"), tally(new, "right")
        # One dropped trial is within reach of chance. Losing most of them is a lost case.
        lost += [key for key in was if was[key] - now[key] > k / 2]
        flaky += [key for key in was if 0 < was[key] - now[key] <= k / 2]
        harmed += (tally(new, "harmed").keys() - tally(old, "harmed").keys())
        if beats([len(run["right"]) for run in new], [len(run["right"]) for run in old]):
            blockers.add("fewer_correct_turns")
        improved |= {label for label in LABELS if label != "slow" and beats(
            [run["failing"][label] for run in new], [run["failing"][label] for run in old])}
        # Compare speed on turns both builds always get right. Newly working turns have no fair reference.
        shared = set.intersection(*(run["right"] & run["answer_ms"].keys() for run in old + new))
        always = set.intersection(*(run["right"] for run in old + new))
        speeds = [[median(run["answer_ms"][key] for key in shared) for run in runs] if shared else []
                  for runs in (old, new)]
        overdue = [[len(run["late"] & always) for run in runs] for runs in (old, new)]
        if beats(speeds[1], speeds[0], MARGIN_MS) or beats(overdue[1], overdue[0]):
            improved.add("slow")
        if beats(speeds[0], speeds[1], MARGIN_MS) or beats(overdue[0], overdue[1]):
            blockers.add("slower")
        slower += [key for key in shared if beats([run["answer_ms"][key] for run in old],
                                                  [run["answer_ms"][key] for run in new], MARGIN_MS)]
    # Later runs of one scene decide whether a case that looks lost really is. They never add one,
    # never clear a loss via dropped reference runs, and still block on new unrequested actions.
    again, asked_at, retry_harmed = {}, {}, set()
    for side, runs in zip(("old", "new"), retries):
        for report in runs:
            require(report["voice_target"] == cand["voice_target"], "retry_wrong_target")
            profile, _, cases, facts = examine(report, ref_id if side == "old" else cand_id, whole=False)
            for scene, name, _ in cases:
                key = f"{profile}/{scene}/{name}"
                again.setdefault(key, {"old": [], "new": []})[side].append(
                    (key in facts["right"], key in facts["dropped"]))
                asked_at.setdefault(key, {"old": [], "new": []})[side].append(report["started_at"])
                if side == "new" and key in facts["harmed"]:
                    if key not in harmed:
                        harmed.append(key)
                    retry_harmed.add(key)
                    cand["unrequested"] += 1
    cleared = []
    for key in list(lost):
        tries = again.get(key)
        if tries is None:
            continue
        require(len(tries["old"]) == len(tries["new"]) >= RETRIES, "insufficient_retries")
        require(took_turns(asked_at[key]["old"], asked_at[key]["new"]), "retries_did_not_alternate")
        old_valid = [ok for ok, dropped in tries["old"] if not dropped]
        if (key not in retry_harmed and len(old_valid) >= RETRIES
                and (sum(old_valid) / len(old_valid)
                     - sum(ok for ok, _ in tries["new"]) / len(tries["new"])) < RETRIES_LOST / RETRIES):
            lost.remove(key)
            cleared.append(key)
    if lost:
        blockers.add("lost_case")
    if harmed:
        blockers.add("new_unrequested_action")

    issues = set(blockers)
    done_gaps = {}
    # The family corpus has no timer, weather or conversation turns.
    if "household" not in before:
        issues.add("missing_household_profile")
        done_gaps["missing_household_profile"] = True
    if cand["unrequested"]:
        issues.add("unrequested_action")
        done_gaps["unrequested"] = dict(actual=cand["unrequested"], target=0)
    for profile, shares in cand["completion"].items():
        for kind, floor in DONE.items():
            actual = shares[kind]
            if actual is not None and actual < floor:
                key = f"{profile}_{kind}_completion"
                issues.add(key)
                done_gaps[key] = dict(actual=round(actual, 4), target=floor, gap=round(floor - actual, 4))
        # An empty sample is a missing result, never a fast one.
        for name, value, limit in (("p50", cand["answer_ms"][profile]["p50"], P50_MS),
                                   ("p95", cand["wait_ms"][profile]["spoken"]["p95"], P95_MS),
                                   ("silent_p95", cand["wait_ms"][profile]["silent"]["p95"], P95_MS)):
            if value is None or value > limit:
                key = f"{profile}_slow_{name}"
                issues.add(key)
                done_gaps[key] = dict(actual_ms=value, target_ms=limit,
                                      excess_ms=(None if value is None else value - limit))
    done_met = not issues
    return dict(status="pass" if done_met else "fail", done_met=done_met, done_gaps=done_gaps,
                issues=sorted(issues), model=model, fixtures=fixtures,
                canary=dict(improved=sorted(improved), blockers=sorted(blockers)),
                comparison="A/A" if ref_id == cand_id else "A/B", reference=ref, candidate=cand,
                lost=sorted(lost), cleared=sorted(cleared), flaky=sorted(flaky), harmed=sorted(harmed),
                slower=sorted(slower),
                targets=dict(DONE, p50_ms=P50_MS, p95_ms=P95_MS, unrequested=0))


def voice_evidence_has_failure(voice_evidence):
    """Return True if any voice_evidence subcheck or its embedded comparison failed."""
    if not isinstance(voice_evidence, (list, tuple)):
        return False
    for sub in voice_evidence:
        if not isinstance(sub, dict):
            return True
        if sub.get("status") != "pass":
            return True
        comp = sub.get("comparison")
        if isinstance(comp, dict) and (comp.get("status") == "fail" or comp.get("done_met") is False):
            return True
    return False


def extract_promotion_evidence(gates):
    """Validate uniqueness of `voice-promotion` gate and return `(subchecks, has_failure)`.

    Shared single-source-of-truth validator across scorecard aggregation and receipt serialization.
    Rejects duplicate `voice-promotion` gates instead of silently taking the first one.
    """
    promo_gates = []
    for g in gates or ():
        gid = g.get("id") if isinstance(g, dict) else getattr(g, "id", None)
        if gid == "voice-promotion":
            promo_gates.append(g)
    if len(promo_gates) > 1:
        raise ValueError(f"Duplicate voice-promotion gate ({len(promo_gates)} found)")
    if not promo_gates:
        return None, False
    g0 = promo_gates[0]
    subs = g0.get("subchecks") if isinstance(g0, dict) else getattr(g0, "subchecks", None)
    return subs, voice_evidence_has_failure(subs)


def pair_subcheck_status(comparison, *, invalid=(), changed=True):
    """Per-model voice-promotion subcheck status.

    INVARIANT: `"pass"` is strictly reserved for models whose paired comparison met every
    agreed `DONE` target (`status == "pass"` and `done_met` is not False). When canary
    non-regression holds (`blockers == []`) while `DONE` targets remain unmet, emit
    `"canary-degraded"` — never `"pass"`.
    """
    if invalid or (changed and comparison.get("canary", {}).get("blockers")):
        return "fail"
    if comparison.get("status") == "pass" and comparison.get("done_met", True) is True:
        return "pass"
    return "canary-degraded"


def promotion_verdict_status(*, earned_tier, done_met, unmeasured_models, problems=(), missing=False, voice_evidence=()):
    """Top-level voice-promotion gate status.

    INVARIANT: `"pass"` is strictly reserved for `earned_tier == "release"` with `done_met is True`,
    empty `unmeasured_models`, zero failing `voice_evidence` comparisons, and zero `problems`.
    Unmet `DONE` targets or unmeasured models under canary non-regression (including `--voice-target maintenance`)
    emit `"canary-degraded"` and can never stamp `"pass"`.
    """
    if problems or earned_tier is None:
        return "blocked" if missing and len(problems) == 1 else "fail"
    if earned_tier == "release" and done_met is True and not unmeasured_models and not voice_evidence_has_failure(voice_evidence):
        return "pass"
    if earned_tier == "canary":
        return "canary-degraded"
    return "fail"


def self_test():
    from copy import deepcopy
    import tempfile
    from unittest import TestCase

    check = TestCase()
    model, client, sha = D["MODELS"][0], "1" * 64, "a" * 12
    emitted = set(re.findall(r'(?:issues|errors|projected)\.append\("([a-z_]+)"\)', RUNNER.read_text()))
    check.assertEqual(emitted | {"wrong_duration_secs", "wrong_reason"}, CODES)
    check.assertEqual(sum(map(len, COMPLAINTS.values())), len(CODES))

    def graded_turn(case, lang, fault):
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
        raw.update(fault)
        check.assertTrue(D["valid_turn"](raw))
        result = D["grade"](case, raw, lang, model)
        status = D["turn_status"](result)
        check.assertEqual(status, "failed" if fault else "passed")
        return dict(result, audio_check=raw["checked_audio"], status=status)

    def samples(profile, first, *faults, build=(client, sha), start=2, target="slow"):
        """Graded runs, two ticks apart. A fault names a scene or case, its trials and the change.

        A change that is a string drops the turn with that status, as a lost connection does.
        """
        digest, version, cases = benchmark(profile)
        runs = []
        for trial in range(TRIALS):
            rows = []
            for (scene, name, lang), case in cases.items():
                hits = [change for where, trials, change in faults
                        if where in (scene, name, f"{scene}/{name}") and trial in trials]
                lost = next((change for change in hits if isinstance(change, str)), None)
                turn = dict(status=lost) if lost else graded_turn(case, lang, {k: v for hit in hits for k, v in hit.items()})
                rows.append(dict(turn, scene=scene, id=name, lang=lang))
            counts = dict(Counter(row["status"] for row in rows))
            runs.append(dict(profile=profile, model=model, client_sha256=build[0], git_sha=build[1],
                             suite="quack-dialogue", run_id=f"{first * TRIALS + trial:032x}", version=version,
                             optimized=True,
                             spec_sha256=digest, fixture_digest="e"*64, grader_sha256=D["digest"](RUNNER),
                             audio_check_model=D["ASR_SHA"], status="fail" if set(counts) - {"passed"} else "pass",
                             counts=counts, turns=rows, started_at=start + 2 * trial, voice_target=target))
        return runs

    every, once, twice = range(TRIALS), (1,), (1, 3)
    slow = dict(grant_ms=4401)
    deaf = dict(recognition={"contrast":"neither"})
    mute = dict(first_audio_ms=None, first_voiced_ms=None, last_audio_ms=None, playout_until_ms=None,
                output_ms=0, voiced_ms=0, output_words=0, peak=0, checked_audio="no_audio")
    half = dict(calls=[dict(name="media_stop", arguments={})])
    stall = dict(playout_until_ms=4000)
    stray = dict(calls=[dict(name="sounds", arguments={"action":"play"}, take="initial", sound_match=True)],
                 first_tool_ms=2650)
    shy = dict(calls=[dict(name="sounds", arguments={"action":"play"}, take="unknown", sound_match=False)])
    old_build = ("2"*64, "b"*12)
    reference, candidate = samples("family", 1, start=1), samples("family", 4)
    wide = samples("household", 31, build=old_build, start=1), samples("household", 34)

    def compare(runs, base=reference):
        return score(base, runs, model, client, sha)

    def against(old, *new):
        return compare(samples("family", 24, *new) + wide[1],
                       samples("family", 21, *old, build=old_build, start=1) + wide[0])

    # Today's build answers every sound request late.
    today = [(name, every, slow) for name in ("cow", "corrected_cow", "noisy_cow")]
    steady = against(today, *today)
    check.assertEqual((steady["status"], steady["done_met"], steady["canary"]),
                      ("fail", False, dict(improved=[], blockers=[])))
    check.assertIn("family_slow_p95", steady["done_gaps"])
    # Negative control (1): unmet DONE targets under maintenance/canary can NEVER produce "pass".
    check.assertEqual(pair_subcheck_status(steady, invalid=(), changed=True), "canary-degraded")
    check.assertEqual(promotion_verdict_status(earned_tier="canary", done_met=False, unmeasured_models=[], problems=[]),
                      "canary-degraded")
    check.assertEqual(promotion_verdict_status(earned_tier="release", done_met=False, unmeasured_models=[], problems=[]),
                      "fail")
    # Negative control (2): non-empty unmeasured_models or failing voice_evidence can NEVER produce "pass".
    check.assertEqual(promotion_verdict_status(earned_tier="canary", done_met=False,
                                               unmeasured_models=["gpt-live-1.2-codex"], problems=[]),
                      "canary-degraded")
    check.assertEqual(promotion_verdict_status(earned_tier="release", done_met=True,
                                               unmeasured_models=["gpt-live-1.2-codex"], problems=[]),
                      "fail")
    failing_ev = [dict(id=model, status="canary-degraded", comparison=steady)]
    check.assertTrue(voice_evidence_has_failure(failing_ev))
    check.assertEqual(promotion_verdict_status(earned_tier="release", done_met=True, unmeasured_models=[],
                                               problems=[], voice_evidence=failing_ev), "fail")
    check.assertEqual(promotion_verdict_status(earned_tier="canary", done_met=False, unmeasured_models=[],
                                               problems=[], voice_evidence=failing_ev), "canary-degraded")
    full_done = against(today)
    check.assertEqual((full_done["status"], full_done["done_met"], full_done["done_gaps"]), ("pass", True, {}))
    check.assertEqual(pair_subcheck_status(full_done, invalid=(), changed=True), "pass")
    check.assertEqual(promotion_verdict_status(earned_tier="release", done_met=True, unmeasured_models=[], problems=[]),
                      "pass")
    partial = today[1:]
    gain = against(today, *partial)
    check.assertEqual((gain["status"], gain["done_met"], gain["canary"]),
                      ("fail", False, dict(improved=["slow"], blockers=[])))
    check.assertEqual(pair_subcheck_status(gain, invalid=(), changed=True), "canary-degraded")
    # The same gain cannot pay for a lost case or an unrequested action. One flaky trial does not cancel it.
    lost = against(today, *partial, ("digit-he", every, deaf))
    check.assertIn("lost_case", lost["canary"]["blockers"])
    check.assertEqual((lost["lost"], lost["canary"]["improved"]), (["family/digit-he/digit"], ["slow"]))
    shaky = against(today, *partial, ("digit-he", once, deaf))
    check.assertEqual((shaky["canary"], shaky["flaky"]), (gain["canary"], ["family/digit-he/digit"]))
    harm = against(today, *partial, ("digit-ru", once, stray))
    check.assertEqual((harm["canary"]["blockers"], harm["harmed"]),
                      (["new_unrequested_action"], ["family/digit-ru/digit"]))
    check.assertEqual(against(today, *partial, ("cow-ru", once, shy))["harmed"], [])
    # Answering quickly but wrongly is a loss, never a speed gain.
    rushed = against(today, *((name, every, deaf) for name, _, _ in today))
    check.assertEqual(rushed["canary"], dict(improved=[], blockers=["fewer_correct_turns", "lost_case"]))
    check.assertEqual((steady["reference"]["voice_target"], steady["comparison"]), ("slow", "A/B"))
    check.assertEqual((steady["candidate"]["answer_ms"]["family"]["n"],
                       rushed["candidate"]["answer_ms"]["family"]["n"]), (15 * TRIALS, 6 * TRIALS))
    # A case that looks lost is tried again on both builds. Three fewer out of ten confirm the loss.
    def retried(old_right, new_right, tries=RETRIES, start=1):
        """Runs of one scene alone, where the first few get the digit right."""
        def side(first, right, build, start):
            _digest, _version, cases = benchmark("family")
            cases = {key: case for key, case in cases.items() if key[0] == "digit-he"}
            runs = []
            for trial in range(tries):
                rows = [dict(graded_turn(case, lang, {} if trial < right else deaf), scene=scene, id=name, lang=lang)
                        for (scene, name, lang), case in cases.items()]
                counts = dict(Counter(row["status"] for row in rows))
                runs.append(dict(candidate[0], client_sha256=build[0], git_sha=build[1], turns=rows, counts=counts,
                                 run_id=f"{first + trial:032x}", started_at=start + 2 * trial,
                                 status="fail" if set(counts) - {"passed"} else "pass"))
            return runs
        return side(9_000, old_right, old_build, 1), side(9_100, new_right, (client, sha), start + 1)

    def again(tries, *new):
        return score(samples("family", 21, *today, build=old_build, start=1) + wide[0],
                     samples("family", 24, *new) + wide[1], model, client, sha, tries)

    shaken = [*partial, ("digit-he", every, deaf)]
    for old_right, new_right, verdict in ((9, 7, "cleared"), (5, 5, "cleared"), (9, 6, "lost"), (10, 0, "lost")):
        settled = again(retried(old_right, new_right), *shaken)
        check.assertEqual(settled[verdict], ["family/digit-he/digit"], (old_right, new_right))
        check.assertEqual("lost_case" in settled["canary"]["blockers"], verdict == "lost")
    # Retries of a healthy case prove nothing, and too few, lopsided, wrong-target, dropped, or harmful retries clear nothing.
    check.assertEqual(again(retried(10, 0), *partial)["lost"], [])
    for tries, error in ((retried(9, 9, tries=9), "insufficient_retries"), (retried(9, 9, start=99), "did_not_alternate")):
        with check.assertRaisesRegex(InvalidEvidence, error):
            again(tries, *shaken)
    wrong_target_old, wrong_target_new = retried(9, 9)
    with check.assertRaisesRegex(InvalidEvidence, "retry_wrong_target"):
        again((wrong_target_old, [dict(wrong_target_new[0], voice_target="maintenance"), *wrong_target_new[1:]]), *shaken)
    # Timeouts on reference cannot clear a lost case, and an unrequested action in retries blocks the canary.
    dropped_old, failed_new = retried(2, 0)
    for run in dropped_old[2:]:
        run["turns"][0] = dict(scene="digit-he", id="digit", lang="he", status="timeout")
        run["counts"], run["status"] = {"timeout": 1}, "fail"
    settled_drop = again((dropped_old, failed_new), *shaken)
    check.assertEqual(settled_drop["lost"], ["family/digit-he/digit"])
    check.assertIn("lost_case", settled_drop["canary"]["blockers"])
    harm_old, harm_new = retried(9, 9)
    harm_case = benchmark("family")[2][("digit-he", "digit", "he")]
    harm_new[-1]["turns"][0] = dict(graded_turn(harm_case, "he", stray), scene="digit-he", id="digit", lang="he")
    harm_new[-1]["counts"], harm_new[-1]["status"] = {"failed": 1}, "fail"
    settled_harm = again((harm_old, harm_new), *shaken)
    check.assertEqual(settled_harm["lost"], ["family/digit-he/digit"])
    check.assertEqual(settled_harm["harmed"], ["family/digit-he/digit"])
    check.assertTrue({"lost_case", "new_unrequested_action"} <= set(settled_harm["canary"]["blockers"]))
    # Replacing silent cow turns with timeouts is never an announcement improvement.
    timed_out_cow = against([("cow-he", every, mute)], ("cow-he", every, "timeout"))
    check.assertNotIn("unannounced", timed_out_cow["canary"]["improved"])
    check.assertLess(timed_out_cow["candidate"]["completion"]["family"]["announced"], 1.0)
    # A first late announcement is progress over silence.
    check.assertEqual(against([("cow", every, mute)], ("cow", every, slow))["canary"],
                      dict(improved=["unannounced"], blockers=[]))
    # Spread thin across cases, a decline still shows in every trial.
    thin = [(scene, (n,), deaf) for n, scene in enumerate(("cow-he", "digit-en", "correction-ru", "cow-en", "digit-he"))]
    check.assertEqual(len(thin), TRIALS)
    check.assertEqual(against([], *thin)["canary"]["blockers"], ["fewer_correct_turns"])

    # A dropped session is a failure the family would notice, on either build. It is not a void run.
    for status in DROPPED:
        gone = against(today, *partial, ("digit-he", every, status))
        check.assertEqual((gone["lost"], gone["candidate"]["failures"]["family/digit-he/digit"]),
                          (["family/digit-he/digit"], TRIALS))
        check.assertEqual(against([*today, ("cow-en", once, status)], *partial)["canary"], gain["canary"])
    check.assertIn("clunky", against([("cow", every, "timeout")])["canary"]["improved"])
    for status in ("skipped_depleted", "rate_limited", "missing_credentials"):
        with check.assertRaisesRegex(InvalidEvidence, "incomplete_run"):
            against([], ("cow-en", once, status))
    # The opposite of a request is unrequested, even through the right tool.
    halt = next(case for case in benchmark("family")[2].values() if case["id"] == "stop_only")
    timer = dict(call="timer", action=["set"], reply="speech")
    for case, action, expected in (
        (halt, dict(name="music", action="stop"), False), (halt, dict(name="music", action="play"), True),
        (halt, dict(name="media_stop"), False), (halt, dict(name="music", action="play", withdrawn=True), False),
        (timer, dict(name="timer", action="cancel"), True), (timer, dict(name="timer", action="list"), False),
        (dict(call="music", action=["pause"], reply="silent"), dict(name="music", action="stop"), False),
        (dict(call="sounds", action=["different"], reply="speech"), dict(name="sounds", action="play"), False),
        (dict(reply="ignore"), dict(name="conversation_end", reason="not_addressed"), False),
        (dict(reply="speech"), dict(name="weather", action="get"), False),
        (dict(reply="speech"), dict(name="device_control"), True)):
        turn = dict(status="failed", actions=[action], projected_issues=[])
        check.assertEqual(unrequested(case, turn), expected, (case.get("call"), action))
    # Runs must alternate and declare one target before they start.
    for change, error in ((dict(start=9), "builds_did_not_alternate"), (dict(target="PRIVATE"), "mixed_targets")):
        with check.assertRaisesRegex(InvalidEvidence, error):
            compare(samples("family", 4, **change))
    with check.assertRaisesRegex(InvalidEvidence, "mixed_targets"):
        compare([*candidate[:-1], dict(candidate[-1], voice_target="clunky")])
    check.assertEqual(compare(candidate)["issues"], ["missing_household_profile"])

    refused = {}
    for complaint, scene, name, fault in (
        ("slow", "cow-he", "cow", slow), ("misheard", "cow-he", "cow", deaf),
        ("unannounced", "cow-he", "cow", mute), ("compound", "paused-he", "paused_stop_and_cow", half),
        ("clunky", "cow-he", "cow", stall)):
        broken = [(f"{scene}/{name}", every, fault)]
        # Fixing the complaint is credited. Introducing it in one language blocks both tiers.
        check.assertIn(complaint, against(broken)["canary"]["improved"])
        worse = against([], *broken)
        check.assertEqual((worse["status"], worse["canary"]["improved"]), ("fail", []))
        check.assertTrue(worse["canary"]["blockers"], complaint)
        refused[complaint] = worse["canary"]["blockers"]

    # The finish line keeps the agreed allowances and no others.
    for faults, issues in (
        ([("digit-en", twice, deaf), ("digit-ru", once, deaf)], []),
        ([("digit-en", twice, deaf), ("digit-ru", once, deaf), ("cow-ru", once, stall)], ["family_simple_completion"]),
        ([("compound-he/stop_and_cow", twice, half)], []),
        ([("stop_and_cow", once, half)], ["family_compound_completion"]),
        ([("stop_and_cow", once, slow)], ["family_compound_completion"]),
        ([("cow-he", once, mute)], ["family_announced_completion"]),
        ([("digit-ru", once, stray)], ["new_unrequested_action", "unrequested_action"]),
        ([("cow", twice, slow)], ["family_slow_p95"])):
        check.assertEqual(against([], *faults)["issues"], issues, faults)

    both = compare(candidate + samples("household", 7), reference + samples("household", 10, start=1))
    check.assertEqual((both["status"], both["comparison"], both["candidate"]["pass_pow_k"]), ("pass", "A/A", 1))
    check.assertEqual((both["reference"]["client_sha256"], both["candidate"]["git_sha"]), (client, sha))
    for override, error in [
        (dict(status="skip"), "incomplete_run"), (dict(turns=[]), "incomplete_scenes"),
        (dict(run_id=reference[0]["run_id"]), "duplicate_or_missing_run"),
        (dict(spec_sha256="f"*64), "stale_grader_or_cases"), (dict(fixture_digest="f"*64), "fixture_mismatch"),
        (dict(client_sha256="f"*64), "wrong_build"), (dict(git_sha="b"*12), "wrong_build"),
        (dict(model="PRIVATE"), "wrong_model"), (dict(audio_check_model=None), "missing_audio_audit"),
        (dict(optimized=False), "unoptimized_client")
    ]:
        with check.assertRaisesRegex(InvalidEvidence, error):
            compare([dict(candidate[0], **override), *candidate[1:]])
    with check.assertRaisesRegex(InvalidEvidence, "insufficient_trials"):
        compare(candidate[:-1])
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
    # A late turn still has to prove what was heard, played and spoken.
    for override in (dict(audio_check="unscored"), dict(actions=[], calls=0), dict(peak=0),
                     dict(recognition={"contrast":"digit"}), dict(done_ms=None)):
        broken = samples("family", 4, *today)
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
    drift = deepcopy(candidate)
    for trial in drift:
        next(t for t in trial["turns"] if t["scene"] == "cow-he").update(projected_response_ms=1000)
    one_case = compare(drift)
    check.assertEqual((one_case["canary"]["blockers"], one_case["slower"]), ([], ["family/cow-he/cow"]))
    early = deepcopy(reference)
    next(t for t in early[0]["turns"] if t["scene"] == "paused-he" and t["id"] == "paused_stop_and_cow").update(
        status="failed", issues=["response_before_input_finished"], response_ms=-790)
    early[0].update(status="fail", counts={"failed":1, "passed":len(early[0]["turns"])-1})
    check.assertEqual(compare(candidate, early)["canary"]["blockers"], [])
    for trial in drift:
        for row in trial["turns"]:
            row.update(projected_response_ms=1201)
    mixed = compare(drift + samples("household", 7), reference + samples("household", 10, start=1))
    check.assertEqual(mixed["issues"], ["family_slow_p50", "slower"])

    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)

        def git(*args):
            return subprocess.run(["git", "-C", tmp, "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                                   "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args],
                                  check=True, capture_output=True, text=True).stdout.strip()

        def write(name, text):
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).write_text(text)

        def commit():
            git("add", "-A")
            git("commit", "-q", "--allow-empty", "-m", "t")
            return git("rev-parse", "--short=12", "HEAD")

        voice = "fn f() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\nfn g() {}\n"
        bridge, agent = "crates/quack/src/quack_bridge/voice.rs", "crates/quack-agent/src/voice.rs"
        git("init", "-q")
        for name in (bridge, agent):
            write(name, voice)
        base = commit()
        quiet = ("README.md", "ios/App.swift", "crates/quack-ui/ui/dial.slint", "crates/quack/tests/a.rs", "tools/x.py",
                 "crates/quack-agent/src/voice_replay/catalog.rs", "os/kernel.config", "packaging/99-quack.rules")
        for name in quiet:
            write(name, "changed")
        write(bridge, voice.replace("fn t() {}", "fn t() { assert!(true) }"))
        check.assertEqual(voice_changes(repo, base), [])
        neutral = commit()
        check.assertEqual(voice_changes(repo, base, neutral), [])
        check.assertFalse(same_lab(repo, base, neutral))
        check.assertTrue(same_lab(repo, neutral, neutral))
        # Code after a test module still ships. Unknown, renamed and untracked files are gated.
        write(bridge, voice.replace("fn g() {}", "fn g() { f() }"))
        check.assertEqual(voice_changes(repo, base), [bridge])
        (repo / agent).rename(repo / "crates/quack-agent/src/speech.rs")
        for name in ("wakewords/en/a.tflite", "packaging/quack.toml.in", "crates/new/src/lib.rs"):
            write(name, "new")
        changed = voice_changes(repo, base)
        check.assertEqual(changed, sorted([bridge, agent, "crates/quack-agent/src/speech.rs", "crates/new/src/lib.rs",
                                           "wakewords/en/a.tflite", "packaging/quack.toml.in"]))
        check.assertEqual([name for name in changed if REPLAYED.match(name)],
                          ["crates/quack-agent/src/speech.rs", agent])
        # Modules that look harmless, and are not. The bridge hears through health.rs and ui/sensors.rs.
        for name, voice, replay in (
            ("crates/quack-agent/src/health.rs", True, True), ("crates/quack/src/ui/sensors.rs", True, False),
            ("crates/quack-agent/src/screensaver.rs", True, True), ("crates/quack-agent/src/stock_packs.rs", True, False),
            ("crates/quack-agent/src/cloud_media/xai.rs", True, False), ("Cargo.lock", True, True),
            ("packaging/quack.nft", True, False), ("crates/spike-ui/ui/a.slint", False, False)):
            check.assertEqual((not NOT_VOICE.match(name), bool(REPLAYED.match(name))), (voice, replay), name)
        for revision in ("0" * 12, "HEAD", "--output=x"):
            with check.assertRaisesRegex(InvalidEvidence, "unknown_revision"):
                voice_changes(repo, revision)

        # A replay proves a fix only if nobody relaxed it, or a helper it calls, in the same change.
        suite, lib = "crates/quack/tests/loop.rs", "crates/quack/src/quack_bridge/media.rs"
        replay = ("const WAIT_MS: u64 = 4_000;\n#[test]\nfn announces_first() {\n    let app = boot();\n    assert!(spoken(&app) && WAIT_MS > 0);\n}\n"
                  "fn spoken(app: &App) -> bool {\n    app.heard > 3\n}\n#[test]\nfn other() {\n    boot();\n}\n")
        unit = ("fn play() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn stops() {\n        check_silence();\n    }\n"
                "    fn check_silence() {\n        assert!(quiet());\n    }\n}\n")
        boot = "pub fn boot() -> App {\n    App::new()\n}\n#[test]\nfn harness() {\n    boot();\n}\n"
        proofs = ["announces_first", "media::tests::stops"]
        # Another crate's test code is never compiled into these tests, whatever its names are.
        stranger = "crates/quack-agent/src/wire.rs"
        wire = "#[cfg(test)]\nmod tests {\n    fn quiet() -> bool {\n        true\n    }\n}\n"
        for name, text in ((suite, replay), (lib, unit), ("crates/quack/tests/common.rs", boot), (stranger, wire)):
            write(name, text)
        recorded = commit()
        check.assertEqual(edited_proofs(repo, recorded, proofs), [])
        for name, text, edited in (
            (suite, replay.replace("app.heard > 3", "true"), proofs[:1]),
            (suite, replay.replace("4_000", "40_000"), proofs[:1]),
            (suite, replay.replace("    let app = boot();\n", "    return;\n    let app = boot();\n"), proofs[:1]),
            (suite, replay.replace("fn announces_first", "fn announces"), proofs[:1]),
            ("crates/quack/tests/common.rs", boot.replace("App::new()", "App::quiet()"), proofs[:1]),
            (lib, unit.replace("assert!(quiet())", ""), proofs[1:]),
            (lib, unit.replace("fn play() {}", "fn play() { announce() }"), []),
            (stranger, wire.replace("true", "false"), []),
            (suite, replay.replace("    boot();\n}\n", "    boot();\n    more();\n}\n") + "#[test]\nfn new_one() {}\n", [])):
            before = (repo / name).read_text()
            write(name, text)
            check.assertEqual(edited_proofs(repo, recorded, proofs), edited, text)
            write(name, before)
        check.assertEqual(edited_proofs(repo, recorded, ["never_existed"]), ["never_existed"])
        # Shared promotion-gate validator rejects duplicate voice-promotion gates.
        with check.assertRaisesRegex(ValueError, "Duplicate voice-promotion"):
            extract_promotion_evidence([{"id": "voice-promotion", "subchecks": []}, {"id": "voice-promotion", "subchecks": []}])
    return dict(status="pass", issues=[], family_cases=len(benchmark("family")[2]),
                refused_regressions=refused, codes_classified=len(CODES))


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
            retries = [list(read_runs(side / "retry")) if (side / "retry").exists() else []
                       for side in (args.reference, args.candidate)]
            result = score(read_runs(args.reference), read_runs(args.candidate), args.model, digest, args.git_sha,
                           retries)
    except InvalidEvidence as exc:
        result = dict(status="fail", issues=[str(exc)])
    except (KeyError, TypeError, ValueError, OSError, RecursionError, AttributeError, OverflowError):
        result = dict(status="fail", issues=["invalid_promotion_evidence"])
    print(json.dumps(result, allow_nan=False))
    return int(result["status"] != "pass")


if __name__ == "__main__":
    sys.exit(main())
