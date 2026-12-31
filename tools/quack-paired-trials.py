#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Preview a bounded voice comparison offline. Only --approve DIGEST plus the exact
--max-new-turns N can spend quota. Use a fresh preflight for each authorization.
Keep the candidate release client at EVIDENCE/quackctl. Never invoke a login.
"""

import argparse
from datetime import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
BASELINE = ROOT / "eval/baseline.json"
LEDGER = Path.home() / ".local/state/quack/paired-approvals"
POLICY = runpy.run_path(str(ROOT / "tools/quack-promotion-eval.py"))
D = POLICY["D"]
TRIALS = POLICY["TRIALS"]
SIDES = ("reference", "candidate")


class Blocked(Exception):
    """Only operator-safe reasons may leave the local controller."""


def require(condition, reason):
    if not condition:
        raise Blocked(reason)


def load(path):
    return D["decode_report"](path.read_bytes())


def digest(obj):
    return hashlib.sha256(json.dumps(obj, sort_keys=True, allow_nan=False).encode()).hexdigest()


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, stderr=subprocess.DEVNULL, text=True).strip()


def clean_head():
    require(not git("status", "--porcelain"), "uncommitted_changes")
    return git("rev-parse", "HEAD")


def revision(sha):
    require(re.fullmatch("[0-9a-f]{7,40}", sha), "invalid_revision")
    return git("rev-parse", "--verify", sha + "^{commit}")[:12]


def preflight(receipt, head):
    base = load(BASELINE)
    datetime.strptime(receipt["timestamp_utc"], "%Y-%m-%dT%H:%M:%SZ")
    require(receipt["schema_version"] == 4 and receipt["gate"] == "release"
            and receipt["mode"] == "offline" and receipt["status"] == "blocked"
            and receipt["hard_failures"] == [] and receipt["git_sha"] == head[:12]
            and receipt["baseline_file_sha256"] == D["digest"](BASELINE)
            and receipt["baseline_sha"] == base["baseline_sha"],
            "offline_preflight_required")
    checks = receipt["checks"].copy()
    require(isinstance(checks, dict) and set(checks) == set(base["release_checks"])
            and checks.pop("voice-promotion") == "blocked"
            and set(checks.values()) <= {"pass", "known"}, "other_checks_incomplete")
    voice = receipt["voice"]
    models = voice["models"]
    require(voice["reference"] == base["voice_reference"]["git_sha"]
            and voice["target"] in D["VOICE_TARGETS"] and isinstance(models, list) and models
            and len(models) == len(set(models))
            and set(models) <= set(D["MODELS"]), "wrong_voice_scope")
    plan = receipt["paid_plan"]
    missing = {(item["model"], item["profile"]) for item in plan["missing"]}
    require(missing and len(missing) == len(plan["missing"]) and all(
        model in models and profile in POLICY["PROFILES"] for model, profile in missing), "bad_missing_pairs")
    tier = receipt["validation"]["tier"]
    require(type(tier) is int and (
        tier == 3 and voice["replayed"] is True and all(profile == "family" for _, profile in missing)
        or tier == 4 and set(models) == set(D["MODELS"])), "wrong_validation_tier")
    return missing


def fixtures(args, profile):
    path = getattr(args, profile + "_fixtures")
    require(path, "missing_fixture_directory")
    source = D[POLICY["PROFILES"][profile]]
    spec = load(source)
    manifest = load(path / "manifest.json")
    stamp = D["digest"](path / "manifest.json")
    names = [f"{lang}-{case['id']}.wav" for _, turns in D["catalogue"](spec) for case, lang, _ in turns]
    require(manifest["spec"] == D["digest"](source) and set(names) == set(manifest["files"])
            and all(not (path / name).is_symlink() and D["digest"](path / name) == manifest["files"][name]
                    for name in names), "invalid_fixtures")
    if profile == "family":
        require(D["verified_family_inputs"](load(path / "input-audit.json"), spec, stamp), "input_audit_failed")
    return stamp, len(names)


def clients(args):
    return {"reference": args.reference_client, "candidate": args.evidence / "quackctl"}


def compare(root, model, scope):
    """Validate retained evidence with exactly the same comparator as promotion."""
    sides = [root / model / side for side in SIDES]
    retries = [list(POLICY["read_runs"](p / "retry")) if (p / "retry").exists() else [] for p in sides]
    result = POLICY["score"](*(POLICY["read_runs"](p) for p in sides), model,
                             scope["clients"]["candidate"], scope["candidate"], retries)
    ref = result["reference"]
    require(ref["git_sha"] == scope["reference"] and ref["client_sha256"] == scope["clients"]["reference"]
            and ref["voice_target"] == result["candidate"]["voice_target"] == scope["target"],
            "existing_client_or_target_mismatch")
    require(not result["canary"]["blockers"], "measured_regression")
    if scope["tier"] == 4:
        require(set(result["issues"]) <= {"missing_household_profile"}, "full_qualification_failed")
    return result


def preview(args):
    head = clean_head()
    receipt = load(args.preflight)
    missing = preflight(receipt, head)
    voice = receipt["voice"]
    ref, cand = revision(args.reference_sha or voice["reference"]), revision(args.candidate_sha or head)
    require(not POLICY["voice_changes"](ROOT, voice["reference"], ref)
            and not any(POLICY["REPLAYED"].match(f) for f in POLICY["voice_changes"](ROOT, cand, head))
            and POLICY["same_lab"](ROOT, ref, cand) and POLICY["same_lab"](ROOT, cand, head),
            "different_replay_code")
    require(not args.evidence.resolve().is_relative_to(ROOT), "use_private_evidence_outside_checkout")
    scope = dict(head=head, preflight=digest(receipt), tier=receipt["validation"]["tier"],
                 target=voice["target"], models=voice["models"],
                 reference=ref, candidate=cand, clients={}, fixtures={}, missing=[], max_new_turns=0,
                 grader=D["digest"](POLICY["RUNNER"]), state=digest(str(args.state_dir.resolve())))
    for side, client in clients(args).items():
        require(client.is_file() and not client.is_symlink() and os.access(client, os.X_OK)
                and scope[side].encode() in client.read_bytes(), "missing_or_wrong_release_client")
        scope["clients"][side] = D["digest"](client)
    D["check_asr"](args.asr_dir)
    recognizer = args.asr_dir / "whisper-cli"
    require(os.access(recognizer, os.X_OK), "missing_recognizer")
    scope["recognizer"] = D["digest"](recognizer)
    for profile in POLICY["PROFILES"]:
        models = [model for model in voice["models"] if (model, profile) in missing]
        if models:
            stamp, count = fixtures(args, profile)
            scope["fixtures"][profile] = stamp
            for model in models:
                scope["missing"].append(dict(model=model, profile=profile, turns_per_run=count))
                scope["max_new_turns"] += count * TRIALS * 2
    cap = receipt["paid_plan"]["max_new_turns"]
    require(type(cap) is int and cap == scope["max_new_turns"], "inconsistent_budget")

    # A missing household profile may extend five existing family pairs. Never
    # resume a partial run, drop a failure, or mix identities across providers.
    profiles = set(POLICY["PROFILES"]) if scope["tier"] == 4 else set()
    for model in voice["models"]:
        pending = {p for m, p in missing if model == m}
        root = args.evidence / model
        require(not root.is_symlink() and not any((root / side).is_symlink() for side in SIDES),
                "unsafe_evidence_path")
        for profile in pending:
            require(not any(root.glob(f"*/{profile}-*.log")), "existing_attempt")
        if "family" in pending:
            require(not any(root.rglob("*.json")), "existing_attempt")
        else:
            result = compare(args.evidence, model, scope)
            require(not pending.intersection(result["fixtures"]) and
                    (not pending or result["reference"]["trials"] == TRIALS), "existing_attempt")
            for profile, stamp in result["fixtures"].items():
                require(scope["fixtures"].setdefault(profile, stamp) == stamp, "mixed_fixture_sets")
            pending.update(result["fixtures"])
        require(not profiles or profiles == pending, "inconsistent_profiles")
        profiles = pending
    return scope


def check_run(report, scope, job, side):
    counts = report["counts"]
    require(set(counts) <= {"passed", "failed", *POLICY["DROPPED"]}
            and (counts.get("passed") or counts.get("failed")), "provider_unavailable")
    require(report["git_sha"] == scope[side] and report["client_sha256"] == scope["clients"][side]
            and report["optimized"] is True and report["model"] == job["model"]
            and report["profile"] == job["profile"] and report["voice_target"] == scope["target"]
            and report["fixture_digest"] == scope["fixtures"][job["profile"]], "wrong_trial_identity")
    # A single good report clears the production validator up to the minimum-pair check.
    try:
        POLICY["score"]([report], [], job["model"], scope["clients"]["candidate"], scope["candidate"])
    except POLICY["InvalidEvidence"] as exc:
        require(str(exc) == "insufficient_trials", "invalid_trial")
    else:
        raise Blocked("unexpected_trial_verdict")


def trial(args, scope, job, side, number, lock):
    model, profile = job["model"], job["profile"]
    path = args.evidence / model / side
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    out = path / f"{profile}-{number:02}.json"
    client = clients(args)[side]
    require(clean_head() == scope["head"] and D["digest"](client) == scope["clients"][side]
            and D["digest"](POLICY["RUNNER"]) == scope["grader"]
            and D["digest"](args.asr_dir / "whisper-cli") == scope["recognizer"]
            and fixtures(args, profile) == (scope["fixtures"][profile], job["turns_per_run"]),
            "inputs_changed")
    cmd = [sys.executable, str(POLICY["RUNNER"]), "--live", "--json", "--voice-target", scope["target"],
           "--model", model, "--quackctl", client, "--fixtures", getattr(args, profile + "_fixtures"),
           "--state-dir", args.state_dir, "--asr-dir", args.asr_dir]
    if profile == "family":
        cmd.append("--family")
    print(f"{model} {profile} {side} {number}/{TRIALS}", file=sys.stderr, flush=True)
    with out.open("xb") as report, out.with_suffix(".log").open("xb") as log:
        # Keep the controller lock held if the parent exits during a live run.
        result = subprocess.run(cmd, env={"PATH": "/usr/local/bin:/usr/bin:/bin", "QUACK_0DB_QA": "1"},
                                pass_fds=(lock.fileno(),), stdin=subprocess.DEVNULL, stdout=report, stderr=log)
        report.flush()
        os.fsync(report.fileno())
    require(result.returncode in (0, 1), "grader_failed")
    data = load(out)
    check_run(data, scope, job, side)
    return data["run_id"]


def execute(args, scope):
    require(args.approve == digest(scope) and args.max_new_turns == scope["max_new_turns"],
            "explicit_approval_and_exact_budget_required")
    LEDGER.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (LEDGER / "controller.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require(preview(args) == scope, "approval_scope_changed")
        require((args.state_dir / "ai-auth.json").is_file(), "missing_lab_login")
        # Reserve the entire cap before the first call, even if interrupted or
        # authentication fails. Copying the preflight to a new folder cannot retry it.
        claim = LEDGER / (scope["preflight"] + ".json")
        with claim.open("x") as f:
            json.dump(scope, f, sort_keys=True)
            f.flush()
            os.fsync(f.fileno())
        remaining, seen = args.max_new_turns, set()
        for job in scope["missing"]:
            for number in range(1, TRIALS + 1):
                for side in SIDES:
                    remaining -= job["turns_per_run"]
                    require(remaining >= 0, "budget_exhausted")
                    run = trial(args, scope, job, side, number, lock)
                    require(run not in seen, "duplicate_run")
                    seen.add(run)
            compare(args.evidence, job["model"], scope)
        require(remaining == 0, "incomplete_plan")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for arg in ("preflight", "evidence", "reference-client", "state-dir", "asr-dir"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument("--reference-sha", help="Comparison commit with the installed voice code and shared lab")
    parser.add_argument("--candidate-sha", help="Previously measured candidate with unchanged replay code")
    parser.add_argument("--family-fixtures", type=Path)
    parser.add_argument("--household-fixtures", type=Path)
    parser.add_argument("--json", action="store_true", help="Output is always JSON")
    parser.add_argument("--approve", help="Exact scope digest from the offline preview, only after explicit approval")
    parser.add_argument("--max-new-turns", type=int, help="Approved cap for the entire rollout, including both builds")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        scope = preview(args)
        if args.approve is None and args.max_new_turns is None:
            require(not (LEDGER / (scope["preflight"] + ".json")).exists(), "preflight_already_used")
            result = dict(status="approval_required", scope=scope, digest=digest(scope), spent=0)
        else:
            execute(args, scope)
            result = dict(status="measured", approved_turns=args.max_new_turns)
    except Blocked as exc:
        result = dict(status="blocked", reason=str(exc))
    except BlockingIOError:
        result = dict(status="blocked", reason="controller_busy")
    except FileExistsError:
        result = dict(status="blocked", reason="preflight_or_attempt_already_used")
    except (OSError, TypeError, ValueError, KeyError, AttributeError, subprocess.SubprocessError,
            POLICY["InvalidEvidence"]):
        result = dict(status="blocked", reason="invalid_inputs_or_evidence")
    print(json.dumps(result, allow_nan=False))
    return int(result["status"] == "blocked")


if __name__ == "__main__":
    sys.exit(main())
