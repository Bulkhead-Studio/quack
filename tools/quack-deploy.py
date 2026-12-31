#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Choose a deployment tier from verified installations. This command never calls a provider."""
import argparse
import json
from pathlib import Path
import runpy
import subprocess
import sys

from lib import deploy_tiers as tiers

ROOT = Path(__file__).resolve().parents[1]
POLICY = runpy.run_path(str(ROOT/"tools/quack-promotion-eval.py"))
EVAL = runpy.run_path(str(ROOT/"tools/quack-eval.py"))


def plan(rows, args):
    if not isinstance(rows, list) or not rows or not all(isinstance(row, dict) for row in rows):
        raise ValueError("expected an array of verified installations")
    names = [row["name"] for row in rows]
    if len(set(names)) != len(names) or not all(names):
        raise ValueError("missing or duplicate unit name")
    head = EVAL["_current_git_sha"]()
    preview = EVAL["_uncommitted"]()
    if preview and args.validate:
        raise ValueError("commit changes before validation, or omit --validate to preview local edits")
    reference = EVAL["load_baseline"](EVAL["DEFAULT_BASELINE_PATH"])["voice_reference"]["git_sha"]
    bases = [tiers.revision(ROOT, r["installed"])[:12] for r in rows]
    level, impacts, replay, errors = tiers.scope(
        ROOT, POLICY, bases, head, reference, 4 if args.full_release else 2 if args.device or args.with_os else 0,
        preview=preview)
    rooms, active = [], set()
    for row, base in zip(rows, bases):
        provider = row["provider"]
        if provider not in tiers.PROVIDERS:
            errors.append(f"{row['name']}: unknown voice provider, review the active route")
        else:
            active.add(tiers.PROVIDERS[provider])
        if 0 < level < 4 and row.get("voice_canary") is not True:
            errors.append(f"{row['name']}: canary not permitted, full qualification required")
        rooms.append(dict(name=row["name"], room=row["room"], provider=provider, installed=base, **impacts[base]))
    models = [m for m in POLICY["D"]["MODELS"] if level == 4 or m in active]
    report = dict(candidate=head, reference=reference, tier=level, rooms=rooms, blocked=errors,
                  models=models if level else [], target=args.voice_target, max_new_turns=0, missing=[],
                  extra=tiers.additional_checks(impacts, level, args.with_os),
                  action="validate" if level else "no device deployment")
    if preview:
        report.update(candidate=None, working_tree_base=head, preview_only=True,
                      action="preview only, review blockers" if errors else "preview only, commit before validation")
        return report
    if not errors and (replay or level == 4):
        evidence = args.voice_evidence or tiers.discover(ROOT, POLICY, models, head, args.voice_target)
        if evidence:
            tiers.use_provenance(evidence)
            report["evidence"] = str(evidence.resolve())
        present, budget, issues = tiers.inspect_pairs(
            POLICY, EVAL["_paired_runs"], evidence, reference, args.voice_target, models, level == 4)
        errors.extend(issues)
        if not issues:
            report["saved_models"] = present
        if budget["missing"] and level < 3:
            errors.append("no compatible saved comparison for the older reference, reconcile it offline")
        if budget["missing"] and not errors:
            report.update(budget)
            report["action"] = "run offline checks before requesting approval"
    if errors:
        report["action"] = "hold"
    return report


def validate(report, args):
    out = args.write_receipt or EVAL["DEFAULT_RECEIPT_PATH"]
    cmd = [sys.executable, "tools/quack-eval.py", "--gate", "release", "--json",
           "--write-receipt", str(out.resolve()), "--deployment-tier", str(report["tier"]),
           "--voice-target", report["target"]]
    for sha in sorted({r["installed"] for r in report["rooms"]}):
        cmd.extend(["--installed-build", sha])
    if report["tier"] != 4:
        cmd.append("--allow-canary")
        for model in report["models"]:
            cmd.extend(["--voice-model", model])
    if report.get("evidence"):
        cmd.extend(["--voice-evidence", report["evidence"]])
    if args.with_os:
        cmd.append("--with-os")
    proc = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    try:
        score = json.loads(proc.stdout)
    except json.JSONDecodeError:
        report.update(action="hold", max_new_turns=0, missing=[])
        report["blocked"].append(f"Offline evaluator exited {proc.returncode} without a valid scorecard")
        return report
    report.update(status=score["status"], validation=score["validation"], receipt=str(out.resolve()),
                  max_new_turns=0, missing=[])
    if proc.returncode or report["tier"] == 4 and score["status"] != "pass":
        if score.get("paid_plan"):
            report.update(score["paid_plan"])
            report["action"] = "approval required before paired trials"
        else:
            report["action"] = "hold"
        report["blocked"].extend(f"{g['id']} · {g['details']}" for g in score["gates"]
                                 if g["status"] not in ("pass", "known", "canary-degraded"))
        report["blocked"].extend(" · ".join(str(h[k]) for k in ("invariant", "gate", "metric", "details") if k in h)
                                 for h in score["hard_failures"])
        if not report["blocked"]:
            report["blocked"].append("full release targets unmet")
    else:
        report["action"] = "ready"
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inventory", required=True, help="JSON array of installed builds and routes, or - for stdin")
    parser.add_argument("--device", action="store_true", help="Include device artifacts even without source changes")
    parser.add_argument("--with-os", action="store_true", help="Include the OS overlay and recovery checks")
    parser.add_argument("--full-release", action="store_true", help="Require all models, both profiles and every target")
    parser.add_argument("--voice-evidence", type=Path, help="Explicit comparison directory, otherwise search local state")
    parser.add_argument("--voice-target", choices=POLICY["D"]["VOICE_TARGETS"], default="maintenance")
    parser.add_argument("--validate", action="store_true",
                        help="Run silent checks on a clean commit. Omit to preview uncommitted edits")
    parser.add_argument("--write-receipt", type=Path)
    args = parser.parse_args()
    try:
        rows = json.loads(sys.stdin.read() if args.inventory == "-" else Path(args.inventory).read_bytes())
        report = plan(rows, args)
        if args.validate and report["tier"] and not report["blocked"]:
            report = validate(report, args)
    except (POLICY["InvalidEvidence"], ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as exc:
        report = dict(action="hold", blocked=[str(exc)], max_new_turns=0)
    print(json.dumps(report, indent=2))
    return int(bool(report["blocked"]))


if __name__ == "__main__":
    sys.exit(main())
