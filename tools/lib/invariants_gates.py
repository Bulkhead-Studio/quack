# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Subprocess gate and harness self-test invariant runners for `tools/check-invariants.py`.

Owns: running eval/QA harness `--self-test` checks and the canonical Agent OS dead-code gate
(`tools/check-dead-code.sh`), plus their negative/positive self-test helpers.
Excludes: static Rust/Slint/systemd/brand checks (remain in `tools/check-invariants.py`).
"""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys

try:
    import tomllib
except ImportError:  # pragma: no cover
    tomllib = None  # type: ignore[assignment]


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


def _dead_code_enabled_in_contract(root: pathlib.Path) -> bool:
    contract = root / ".agents" / "contract.toml"
    if not contract.is_file() or tomllib is None:
        return False
    try:
        data = tomllib.loads(contract.read_text(encoding="utf-8"))
    except Exception:
        return False
    dc = data.get("dead_code")
    return isinstance(dc, dict) and bool(dc.get("enabled", False))


def check_dead_code_gate(root: pathlib.Path) -> list[str]:
    """Run canonical Agent OS dead-code gate (`tools/check-dead-code.sh`) and enforce presence when enabled."""
    gate = root / "tools" / "check-dead-code.sh"
    if not gate.is_file():
        if _dead_code_enabled_in_contract(root):
            return ["tools/check-dead-code.sh: missing canonical dead-code gate (run `aos gates sync`)"]
        return []
    res = subprocess.run(
        ["bash", str(gate), "--root", str(root)],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if res.returncode != 0:
        tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
        return [f"tools/check-dead-code.sh failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"]
    return []


def run_dead_code_gate_selftest(repo_root: pathlib.Path) -> list[str]:
    """Run `tools/check-dead-code.sh --self-test` against the repo's canonical dead-code gate."""
    gate = repo_root / "tools" / "check-dead-code.sh"
    if not gate.is_file():
        return ["tools/check-dead-code.sh: missing canonical dead-code gate"]
    res = subprocess.run(
        ["bash", str(gate), "--self-test"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if res.returncode != 0:
        tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
        return [f"tools/check-dead-code.sh --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"]
    return []
