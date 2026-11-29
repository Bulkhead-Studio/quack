#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
"""Unified agent-facing evaluation entrypoint for Project Quack."""

from __future__ import annotations

import argparse
import glob
import json
import os
import platform
import shlex
import shutil
import struct
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SIM_OUT = Path("/tmp/quack-sim-e2e")
DOCKER_VOICE_REPRO = (
    'docker run --rm --platform linux/arm64 -v "$PWD:/work:ro" '
    '-v "$HOME/.cache/quack-target:/target:ro" -w /work '
    'quack-gate2-builder:trixie /target/release/quackctl eval'
)


@dataclass
class GateResult:
    id: str
    status: str  # pass | skip | fail
    duration_ms: float
    details: str
    repro_cmd: str
    artifacts: list[str] = field(default_factory=list)
    subchecks: list[dict] | None = None

    def to_dict(self) -> dict:
        data = {
            "id": self.id,
            "status": self.status,
            "duration_ms": round(self.duration_ms, 2),
            "details": self.details,
            "repro_cmd": self.repro_cmd,
            "artifacts": self.artifacts,
        }
        if self.subchecks is not None:
            data["subchecks"] = self.subchecks
        return data


def _tail_line(text: str, fallback: str = "") -> str:
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    return lines[-1] if lines else fallback


def run_simple_gate(gate_id: str, cmd: list[str], repro_cmd: str) -> GateResult:
    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id=gate_id,
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id=gate_id,
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def run_hygiene_gates() -> list[GateResult]:
    return [
        run_simple_gate(
            "docs-check",
            ["./tools/check-docs.sh"],
            "./tools/check-docs.sh",
        ),
        run_simple_gate(
            "spdx-check",
            ["./tools/check-spdx.sh"],
            "./tools/check-spdx.sh",
        ),
        run_simple_gate(
            "private-check",
            ["./tools/check-private.sh"],
            "./tools/check-private.sh",
        ),
        run_simple_gate(
            "brand-assets-check",
            [sys.executable, "./tools/sync-brand-assets.py", "--check"],
            "./tools/sync-brand-assets.py --check",
        ),
        run_simple_gate(
            "knowledge-stack",
            [sys.executable, "./tools/test-knowledge-stack.py"],
            "./tools/test-knowledge-stack.py",
        ),
    ]


def run_quackos_offline_gate(case_substr: str | None) -> GateResult:
    cmd = [sys.executable, "tools/test-quackos-offline.py", "--json"]
    repro_cmd = "python3 tools/test-quackos-offline.py"
    if case_substr:
        cmd.extend(["--case", case_substr])
        repro_cmd += f" --case {shlex.quote(case_substr)}"

    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    try:
        scorecard = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        err_detail = _tail_line(res.stderr or res.stdout, str(exc))
        return GateResult(
            id="quackos-offline",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from test-quackos-offline.py (rc={res.returncode}): {err_detail}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )

    passed = int(scorecard.get("passed", 0))
    skipped = int(scorecard.get("skipped", 0))
    failed = int(scorecard.get("failed", 0))
    subchecks = scorecard.get("checks", [])
    status = "pass" if res.returncode == 0 and failed == 0 else "fail"
    details = f"{passed} passed, {skipped} skipped, {failed} failed"
    return GateResult(
        id="quackos-offline",
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def _locate_quack_init() -> Path | None:
    target_cache = Path(
        os.environ.get("QUACK_TARGET_CACHE") or (Path.home() / ".cache" / "quack-target")
    )
    candidates = [
        target_cache / "release" / "quack-init",
        REPO_ROOT / "target" / "release" / "quack-init",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def _locate_arm64_kernel() -> Path | None:
    env_kernel = os.environ.get("QUACK_QEMU_KERNEL")
    if env_kernel:
        kp = Path(env_kernel)
        if kp.is_file() and os.access(kp, os.R_OK):
            return kp
        return None

    for pattern in ("/boot/vmlinuz-*-arm64", "/boot/vmlinuz*", "/boot/Image"):
        for match in sorted(glob.glob(pattern)):
            kp = Path(match)
            if kp.is_file() and os.access(kp, os.R_OK):
                return kp
    return None


def _docker_image_present(image: str) -> bool:
    if not shutil.which("docker"):
        return False
    res = subprocess.run(
        ["docker", "image", "inspect", image],
        capture_output=True,
        check=False,
    )
    return res.returncode == 0


def run_quack_init_qemu_gate() -> GateResult:
    repro_cmd = "./tools/test-quack-init-qemu.sh"
    t0 = time.perf_counter()

    init_bin = _locate_quack_init()
    if init_bin is None:
        return GateResult(
            id="quack-init-qemu",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="quack-init binary not found in release target cache",
            repro_cmd=repro_cmd,
        )

    kernel_path = _locate_arm64_kernel()
    if kernel_path is None:
        return GateResult(
            id="quack-init-qemu",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="readable ARM64 kernel not found ($QUACK_QEMU_KERNEL or /boot)",
            repro_cmd=repro_cmd,
        )

    qemu_image = os.environ.get("QUACK_QEMU_IMAGE") or "quack-ops-thinksmart-qemu:trixie"
    if not shutil.which("qemu-system-aarch64") and not _docker_image_present(qemu_image):
        return GateResult(
            id="quack-init-qemu",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"neither qemu-system-aarch64 nor docker image {qemu_image} is available",
            repro_cmd=repro_cmd,
        )

    res = subprocess.run(
        ["./tools/test-quack-init-qemu.sh", "--init-bin", str(init_bin)],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id="quack-init-qemu",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id="quack-init-qemu",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def run_gpu_gles3_gate() -> GateResult:
    repro_cmd = "./tools/test-gpu-gles3.sh"
    t0 = time.perf_counter()

    if not _docker_image_present("quack-gate2-builder:trixie"):
        return GateResult(
            id="gpu-gles3",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="docker image quack-gate2-builder:trixie not available",
            repro_cmd=repro_cmd,
        )

    env = os.environ.copy()
    env.setdefault(
        "QUACK_GLES3_TARGET_CACHE",
        str(Path.home() / ".cache" / "quack-target-gles3"),
    )
    env.setdefault("QUACK_GLES3_KEEP_TARGET", "1")

    res = subprocess.run(
        ["./tools/test-gpu-gles3.sh"],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id="gpu-gles3",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id="gpu-gles3",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def _elf_machine(path: Path) -> int | None:
    try:
        with path.open("rb") as fh:
            hdr = fh.read(20)
        if len(hdr) < 20 or hdr[:4] != b"\x7fELF":
            return None
        endian = "<" if hdr[5] == 1 else ">"
        return struct.unpack(f"{endian}H", hdr[18:20])[0]
    except OSError:
        return None


def _host_elf_machine() -> int | None:
    arch = platform.machine().lower()
    return {
        "aarch64": 183,
        "arm64": 183,
        "x86_64": 62,
        "amd64": 62,
    }.get(arch)


def _locate_quackctl() -> Path | None:
    on_path = shutil.which("quackctl")
    if on_path:
        return Path(on_path)

    target_cache = Path(
        os.environ.get("QUACK_TARGET_CACHE") or (Path.home() / ".cache" / "quack-target")
    )
    candidates = [
        target_cache / "release" / "quackctl",
        REPO_ROOT / "target" / "release" / "quackctl",
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def run_voice_gate() -> GateResult:
    t0 = time.perf_counter()
    quackctl = _locate_quackctl()
    if quackctl is None:
        return GateResult(
            id="voice-eval",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="quackctl not found on PATH or in release target cache",
            repro_cmd=DOCKER_VOICE_REPRO,
        )

    bin_machine = _elf_machine(quackctl)
    host_machine = _host_elf_machine()
    if bin_machine is not None and host_machine is not None and bin_machine != host_machine:
        return GateResult(
            id="voice-eval",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=(
                f"quackctl at {quackctl} is ELF machine {bin_machine}, "
                f"incompatible with host arch {platform.machine()}"
            ),
            repro_cmd=DOCKER_VOICE_REPRO,
        )

    try:
        res = subprocess.run(
            [str(quackctl), "eval"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as exc:
        return GateResult(
            id="voice-eval",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"quackctl not runnable on host ({exc})",
            repro_cmd=DOCKER_VOICE_REPRO,
        )

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    if res.returncode != 0 and any(
        marker in combined
        for marker in ("Exec format error", "cannot execute binary file", "version 'GLIBC_")
    ):
        return GateResult(
            id="voice-eval",
            status="skip",
            duration_ms=elapsed_ms,
            details=f"quackctl incompatible with host runtime: {_tail_line(combined)}",
            repro_cmd=DOCKER_VOICE_REPRO,
        )

    repro_cmd = f"{quackctl} eval"
    details = _tail_line(combined, f"exit {res.returncode}")
    try:
        voice_data = json.loads(res.stdout)
        if isinstance(voice_data, dict) and "total" in voice_data:
            v_passed = voice_data.get("passed", 0)
            v_total = voice_data.get("total", 0)
            v_failed = voice_data.get("failed", 0)
            v_p95 = voice_data.get("p95_latency_ms")
            p95_part = f", p95={v_p95}ms" if v_p95 is not None else ""
            details = f"{v_passed}/{v_total} passed, {v_failed} failed{p95_part}"
    except json.JSONDecodeError:
        pass
    if res.returncode == 0:
        return GateResult(
            id="voice-eval",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id="voice-eval",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def run_ui_gate() -> GateResult:
    out_dir = Path(os.environ.get("QUACK_SIM_OUT") or DEFAULT_SIM_OUT)
    cmd = ["./tools/quack-sim.sh", "e2e", "--out", str(out_dir)]
    repro_cmd = "./tools/quack-sim.sh e2e"

    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    artifacts: list[str] = []
    for fname in ("workflow-contact-sheet.png", "motion-proof.mp4", "report.json"):
        fpath = out_dir / fname
        if fpath.is_file():
            artifacts.append(str(fpath))

    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id="ui-sim-e2e",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
            artifacts=artifacts,
        )
    return GateResult(
        id="ui-sim-e2e",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
        artifacts=artifacts,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--scope",
        choices=["hygiene", "os", "gpu", "voice", "ui", "all"],
        default="os",
        help="Evaluation scope to execute (default: os)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print ONLY a single valid JSON scorecard to stdout",
    )
    parser.add_argument(
        "--case",
        metavar="SUBSTR",
        default=None,
        help="Forwarded to test-quackos-offline.py when running os/all",
    )
    args = parser.parse_args()

    t_start = time.perf_counter()
    gates: list[GateResult] = []

    if args.scope in ("hygiene", "os", "all"):
        gates.extend(run_hygiene_gates())

    if args.scope in ("os", "all"):
        gates.append(run_quackos_offline_gate(args.case))
        gates.append(
            run_simple_gate(
                "qemu-virt-dry-run",
                ["./os/boards/qemu-virt/run-qemu-test.sh", "--dry-run"],
                "./os/boards/qemu-virt/run-qemu-test.sh --dry-run",
            )
        )
        gates.append(run_quack_init_qemu_gate())

    if args.scope in ("gpu", "all"):
        gates.append(run_gpu_gles3_gate())

    if args.scope in ("voice", "all"):
        gates.append(run_voice_gate())

    if args.scope in ("ui", "all"):
        gates.append(run_ui_gate())

    total_ms = round((time.perf_counter() - t_start) * 1000.0, 2)
    passed = sum(1 for g in gates if g.status == "pass")
    skipped = sum(1 for g in gates if g.status == "skip")
    failed = sum(1 for g in gates if g.status == "fail")

    if args.json:
        scorecard = {
            "schema_version": 1,
            "suite": "quack-eval",
            "scope": args.scope,
            "passed": passed,
            "skipped": skipped,
            "failed": failed,
            "total_ms": total_ms,
            "gates": [g.to_dict() for g in gates],
        }
        print(json.dumps(scorecard, indent=2))
    else:
        print(f"\nQuack Unified Evaluation (scope={args.scope})")
        print("=" * 96)
        print(f"{'Gate':<24} {'Status':<8} {'Time':>9}  Details")
        print("-" * 96)
        for g in gates:
            print(f"{g.id:<24} {g.status.upper():<8} {g.duration_ms:>7.1f}ms  {g.details}")
            if g.artifacts:
                print(f"  artifacts: {', '.join(g.artifacts)}")
            if g.subchecks:
                for sc in g.subchecks:
                    if sc.get("status") != "pass":
                        print(
                            f"  subcheck [{sc.get('status', '?').upper()}] "
                            f"{sc.get('name', sc.get('id'))}: {sc.get('details', '')}"
                        )
        print("=" * 96)
        print(
            f"Total ({total_ms:.1f}ms): {passed} passed, {skipped} skipped, {failed} failed"
        )

    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
