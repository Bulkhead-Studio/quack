# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Subprocess gate and harness self-test invariant runners for `tools/check-invariants.py`.

Owns: running eval/QA harness `--self-test` checks.
Excludes: static Rust/Slint/systemd/brand checks (remain in `tools/check-invariants.py`).
"""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys


def check_eval_harnesses_selftest(root: pathlib.Path) -> list[str]:
    """Verify `tools/quack-eval.py --self-test` and `tools/quack-qa.py --self-test` stay green."""
    errs: list[str] = []
    if os.environ.get("QUACK_SKIP_HARNESS_SELFTEST", "").strip() == "1":
        return errs
    eval_py = root / "tools" / "quack-eval.py"
    if eval_py.is_file():
        res = subprocess.run(
            [sys.executable, str(eval_py), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-eval.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    qa_py = root / "tools" / "quack-qa.py"
    if qa_py.is_file():
        res = subprocess.run(
            [sys.executable, str(qa_py), "--self-test", "--json"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-qa.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
        else:
            try:
                sc = json.loads(res.stdout)
                if not isinstance(sc, dict) or int(sc.get("failed", 1)) != 0:
                    errs.append(
                        f"tools/quack-qa.py --self-test reported failed={sc.get('failed') if isinstance(sc, dict) else 'invalid'}"
                    )
            except json.JSONDecodeError as exc:
                errs.append(f"tools/quack-qa.py --self-test returned invalid JSON: {exc}")
    judge_py = root / "tools" / "quack-audio-judge.py"
    if judge_py.is_file():
        res = subprocess.run(
            [sys.executable, str(judge_py), "--self-test", "--json"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-audio-judge.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
        else:
            try:
                sc = json.loads(res.stdout)
                if not isinstance(sc, dict) or int(sc.get("failed", 1)) != 0:
                    errs.append(
                        f"tools/quack-audio-judge.py --self-test reported failed={sc.get('failed') if isinstance(sc, dict) else 'invalid'}"
                    )
            except json.JSONDecodeError as exc:
                errs.append(f"tools/quack-audio-judge.py --self-test returned invalid JSON: {exc}")
    audit_py = root / "tools" / "quack-pack-builder" / "audit_packs.py"
    if audit_py.is_file():
        res = subprocess.run(
            [sys.executable, str(audit_py), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-pack-builder/audit_packs.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    for tool_name in ("quack-promotion-eval.py", "quack-dialogue-eval.py", "quack-lab-eval.py"):
        tool_py = root / "tools" / tool_name
        if tool_py.is_file():
            res = subprocess.run(
                [sys.executable, str(tool_py), "--self-test", "--json"],
                cwd=root,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if res.returncode != 0:
                tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
                errs.append(
                    f"tools/{tool_name} --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
                )
    cargo_sh = root / "tools" / "quack-cargo.sh"
    if cargo_sh.is_file():
        res = subprocess.run(
            ["bash", str(cargo_sh), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-cargo.sh --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    return errs
