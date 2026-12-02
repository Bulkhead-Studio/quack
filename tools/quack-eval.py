#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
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
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SIM_OUT = Path("/tmp/quack-sim-e2e")
DEFAULT_VOICE_LIVE_OUT = Path("/tmp/quack-voice-live-eval")
DEFAULT_VOICE_CORPUS_DIR = Path.home() / ".cache" / "quack-voice-eval" / "corpus"
DOCKER_VOICE_REPRO = (
    'CONTAINER_RT=$(command -v container || command -v docker); '
    '"$CONTAINER_RT" run --rm --platform linux/arm64 -v "$PWD:/work:ro" '
    '-v "$HOME/.cache/quack-target:/target:ro" -w /work '
    'quack-gate2-builder:trixie /target/release/quackctl eval'
)
VOICE_LIVE_REPRO = (
    "QUACK_VOICE_LIVE_EVAL=1 python3 tools/quack-eval.py --scope voice-live --json"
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


def _container_runtime() -> str | None:
    if platform.system() == "Darwin":
        for d in ("/opt/homebrew/bin", "/usr/local/bin"):
            if d not in os.environ.get("PATH", "").split(os.pathsep) and os.path.isdir(d):
                os.environ["PATH"] = f"{d}{os.pathsep}{os.environ.get('PATH', '')}"
    requested = os.environ.get("QUACK_CONTAINER_RUNTIME", "").strip()
    if requested in ("docker", "container"):
        return requested if shutil.which(requested) else None
    order = ("container", "docker") if platform.system() == "Darwin" else ("docker", "container")
    for cand in order:
        if shutil.which(cand):
            return cand
    return None


def _container_image_present(image: str) -> bool:
    rt = _container_runtime()
    if not rt:
        return False
    res = subprocess.run(
        [rt, "image", "inspect", image],
        capture_output=True,
        check=False,
    )
    return res.returncode == 0


def _ensure_apple_volumes() -> None:
    for vol, size in (
        (os.environ.get("QUACK_CARGO_VOL") or "quack-cargo", "4G"),
        (os.environ.get("QUACK_TARGET_VOL") or "quack-target", "16G"),
        (os.environ.get("QUACK_SCCACHE_VOL") or "quack-sccache", "4G"),
        (os.environ.get("QUACK_WEBRTC_VOL") or "quack-webrtc", "512M"),
    ):
        chk = subprocess.run(["container", "volume", "inspect", vol], capture_output=True, check=False)
        if chk.returncode != 0:
            subprocess.run(["container", "volume", "create", "--size", size, vol], capture_output=True, check=False)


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

    qemu_image = os.environ.get("QUACK_QEMU_IMAGE") or "quack-thinksmart-qemu:trixie"
    if not shutil.which("qemu-system-aarch64") and not _container_image_present(qemu_image):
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

    if not _container_image_present("quack-gate2-builder:trixie"):
        return GateResult(
            id="gpu-gles3",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="builder image quack-gate2-builder:trixie not available",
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
    bin_cache = Path(os.environ.get("QUACK_BIN_CACHE") or (Path.home() / ".cache" / "quack-bin"))
    candidates = [
        bin_cache / "quackctl",
        target_cache / "release-canary" / "quackctl",
        target_cache / "release" / "quackctl",
        REPO_ROOT / "target" / "release-canary" / "quackctl",
        REPO_ROOT / "target" / "release" / "quackctl",
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return None


def run_voice_bakeoff_selftest_gate() -> GateResult:
    cmd = [sys.executable, "tools/quack-voice-bakeoff.py", "--self-test", "--json"]
    repro_cmd = "python3 tools/quack-voice-bakeoff.py --self-test --json"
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
            id="voice-bakeoff-selftest",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from quack-voice-bakeoff.py --self-test (rc={res.returncode}): {err_detail}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )

    passed = int(scorecard.get("passed", 0))
    skipped = int(scorecard.get("skipped", 0))
    failed = int(scorecard.get("failed", 0))
    subchecks = scorecard.get("gates", [])
    status = "pass" if res.returncode == 0 and failed == 0 else "fail"
    details = f"{passed} passed, {skipped} skipped, {failed} failed"
    return GateResult(
        id="voice-bakeoff-selftest",
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def run_voice_gate(require_runnable: bool = False) -> GateResult:
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    rt = _container_runtime()
    quackctl = _locate_quackctl()
    if quackctl is None and not (rt == "container" and _container_image_present("quack-gate2-builder:trixie")):
        return GateResult(
            id="voice-eval",
            status=unavailable_status,
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="quackctl not found on PATH or in release target cache",
            repro_cmd=DOCKER_VOICE_REPRO,
        )

    use_container = False
    if quackctl is None:
        use_container = True
    else:
        bin_machine = _elf_machine(quackctl)
        host_machine = _host_elf_machine()
        if (platform.system() != "Linux") or (
            bin_machine is not None and host_machine is not None and bin_machine != host_machine
        ):
            if rt and _container_image_present("quack-gate2-builder:trixie"):
                use_container = True
            else:
                return GateResult(
                    id="voice-eval",
                    status=unavailable_status,
                    duration_ms=(time.perf_counter() - t0) * 1000.0,
                    details=(
                        f"quackctl at {quackctl} is ELF machine {bin_machine}, "
                        f"incompatible with host arch {platform.machine()}"
                    ),
                    repro_cmd=DOCKER_VOICE_REPRO,
                )

    try:
        if use_container:
            assert rt is not None
            builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or "quack-gate2-builder:trixie"
            run_cmd = [rt, "run", "--rm", "--platform", "linux/arm64", "-v", f"{REPO_ROOT}:/work:ro", "-w", "/work"]
            if rt == "container":
                _ensure_apple_volumes()
                run_cmd.extend([
                    "-c", "4", "-m", "2G",
                    "-v", f"{os.environ.get('QUACK_TARGET_VOL') or 'quack-target'}:/target:ro",
                    "-v", f"{os.environ.get('QUACK_WEBRTC_VOL') or 'quack-webrtc'}:/webrtc-cache:ro",
                ])
                q_path = "/target/release-canary/quackctl"
                inner = f"LD_LIBRARY_PATH=/webrtc-cache/prefix/lib {q_path} eval"
                run_cmd.extend([builder_image, "bash", "-c", inner])
            else:
                target_cache = Path(os.environ.get("QUACK_TARGET_CACHE") or (Path.home() / ".cache" / "quack-target"))
                webrtc_cache = Path(os.environ.get("QUACK_WEBRTC_CACHE") or (Path.home() / ".cache" / "quack-webrtc-aarch64"))
                run_cmd.extend(["-v", f"{target_cache}:/target:ro"])
                if webrtc_cache.is_dir():
                    run_cmd.extend(["-v", f"{webrtc_cache}:/webrtc-cache:ro"])
                assert quackctl is not None
                rel_q = "/target/release-canary/quackctl" if (target_cache / "release-canary" / "quackctl").is_file() else "/target/release/quackctl"
                run_cmd.extend([builder_image, "bash", "-c", f"LD_LIBRARY_PATH=/webrtc-cache/prefix/lib {rel_q} eval"])
            res = subprocess.run(
                run_cmd,
                cwd=REPO_ROOT,
                capture_output=True,
                text=True,
                check=False,
            )
            repro_cmd = f"./tools/quack-cargo.sh exec '/target/release-canary/quackctl eval'"
        else:
            assert quackctl is not None
            res = subprocess.run(
                [str(quackctl), "eval"],
                cwd=REPO_ROOT,
                capture_output=True,
                text=True,
                check=False,
            )
            repro_cmd = f"{quackctl} eval"
    except OSError as exc:
        return GateResult(
            id="voice-eval",
            status=unavailable_status,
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
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=f"quackctl incompatible with host runtime: {_tail_line(combined)}",
            repro_cmd=DOCKER_VOICE_REPRO,
        )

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


def _load_gemini_api_key_silent() -> str | None:
    """Read GEMINI_API_KEY from env or ~/.config/quack/secrets.env without logging it."""
    for env_name in ("GEMINI_API_KEY", "GOOGLE_API_KEY"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    secrets_file = Path.home() / ".config" / "quack" / "secrets.env"
    if not secrets_file.is_file():
        return None
    try:
        for raw_line in secrets_file.read_text(encoding="utf-8").splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            if line.startswith("export "):
                line = line[len("export ") :].strip()
            if "=" not in line:
                continue
            key, val = line.split("=", 1)
            if key.strip() in ("GEMINI_API_KEY", "GOOGLE_API_KEY"):
                cleaned = val.strip().strip('"').strip("'").strip()
                if cleaned:
                    return cleaned
    except OSError:
        return None
    return None


def _locate_wakeword_third_party() -> Path | None:
    """Return local or primary-worktree crates/wakeword/third_party when tflite-micro is cached."""
    local_dir = REPO_ROOT / "crates" / "wakeword" / "third_party"
    if (local_dir / "tflite-micro").is_dir():
        return None  # Already inside REPO_ROOT mount.
    res = subprocess.run(
        ["git", "rev-parse", "--git-common-dir"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    common = Path(res.stdout.strip())
    if not common.is_absolute():
        common = (REPO_ROOT / common).resolve()
    primary_tp = common.parent / "crates" / "wakeword" / "third_party"
    if (primary_tp / "tflite-micro").is_dir():
        return primary_tp
    return None


def _redact_secret(text: str, secret: str | None) -> str:
    if not secret:
        return text
    return text.replace(secret, "[REDACTED]")


def run_voice_live_gates(out_dir_override: str | None = None) -> list[GateResult]:
    """Run live Layer B closed-loop harness and pipe turns.json into Layer C1 --score-dir."""
    out_dir = Path(
        out_dir_override or os.environ.get("QUACK_VOICE_LIVE_OUT") or DEFAULT_VOICE_LIVE_OUT
    ).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    corpus_dir = Path(
        os.environ.get("QUACK_VOICE_CORPUS_DIR") or DEFAULT_VOICE_CORPUS_DIR
    ).resolve()
    score_repro = f"python3 tools/quack-voice-bakeoff.py --score-dir {shlex.quote(str(out_dir))} --json"

    t0 = time.perf_counter()
    api_key = _load_gemini_api_key_silent()
    if not api_key:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return [
            GateResult(
                id="voice-live-closed-loop",
                status="fail",
                duration_ms=elapsed_ms,
                details="[BLOCKED: billing/auth] GEMINI_API_KEY not found in environment or ~/.config/quack/secrets.env",
                repro_cmd=VOICE_LIVE_REPRO,
            ),
            GateResult(
                id="voice-live-c1-score",
                status="fail",
                duration_ms=0.0,
                details="blocked: Layer B closed-loop harness did not run (missing GEMINI_API_KEY)",
                repro_cmd=score_repro,
            ),
        ]

    cargo_test_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "quack",
        "--test",
        "quack_voice_closed_loop_eval",
        "--no-default-features",
        "--features",
        "fbdev,gpu,qa,webrtc-system",
        "--",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]
    layer_b_res: subprocess.CompletedProcess[str] | None = None
    tmp_env_path: Path | None = None
    tmp_target_dir: Path | None = None
    builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or "quack-gate2-builder:trixie"
    try:
        if shutil.which("cargo"):
            env = os.environ.copy()
            env["GEMINI_API_KEY"] = api_key
            env["QUACK_VOICE_LIVE_EVAL"] = "1"
            env["QUACK_VOICE_LIVE_OUT"] = str(out_dir)
            env["QUACK_VOICE_CORPUS_DIR"] = str(corpus_dir)
            layer_b_res = subprocess.run(
                cargo_test_args,
                cwd=REPO_ROOT,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
        elif _container_image_present(builder_image):
            fd, env_file = tempfile.mkstemp(prefix="quack-voice-live-", suffix=".env")
            tmp_env_path = Path(env_file)
            os.chmod(tmp_env_path, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(f"GEMINI_API_KEY={api_key}\n")

            rt = _container_runtime()
            assert rt is not None
            build_jobs = os.environ.get("CARGO_BUILD_JOBS") or ("6" if rt == "container" else "8")
            if rt == "container":
                _ensure_apple_volumes()
                docker_cmd = [
                    "container",
                    "run",
                    "--rm",
                    "--platform",
                    "linux/arm64",
                    "-c",
                    os.environ.get("QUACK_CONTAINER_CPUS") or "8",
                    "-m",
                    os.environ.get("QUACK_CONTAINER_MEM") or "6G",
                    "--env-file",
                    str(tmp_env_path),
                    "-v",
                    f"{REPO_ROOT}:/work:ro",
                    "-v",
                    f"{os.environ.get('QUACK_CARGO_VOL') or 'quack-cargo'}:/cargo",
                    "-v",
                    f"{os.environ.get('QUACK_TARGET_VOL') or 'quack-target'}:/target",
                    "-v",
                    f"{os.environ.get('QUACK_SCCACHE_VOL') or 'quack-sccache'}:/sccache",
                    "-v",
                    f"{os.environ.get('QUACK_WEBRTC_VOL') or 'quack-webrtc'}:/webrtc-cache:ro",
                    "-v",
                    f"{out_dir}:/live-out",
                    "-w",
                    "/work",
                    "-e",
                    "CARGO_HOME=/cargo",
                    "-e",
                    "CARGO_TARGET_DIR=/target",
                    "-e",
                    "SCCACHE_DIR=/sccache",
                    "-e",
                    f"CARGO_BUILD_JOBS={build_jobs}",
                    "-e",
                    f"CARGO_INCREMENTAL={os.environ.get('CARGO_INCREMENTAL', '0')}",
                    "-e",
                    f"QUACK_NO_SCCACHE={os.environ.get('QUACK_NO_SCCACHE', '0')}",
                    "-e",
                    "QUACK_VOICE_LIVE_EVAL=1",
                    "-e",
                    "QUACK_VOICE_LIVE_OUT=/live-out",
                    "-e",
                    "QUACK_VOICE_CORPUS_DIR=/corpus",
                    "-e",
                    "PKG_CONFIG_PATH=/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig",
                    "-e",
                    "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib",
                    "-e",
                    "CXXFLAGS=-I/webrtc-cache/prefix/include",
                    "-e",
                    "BINDGEN_EXTRA_CLANG_ARGS=-I/webrtc-cache/prefix/include",
                ]
                cleanup_cmd = ""
            else:
                custom_target = os.environ.get("QUACK_VOICE_LIVE_TARGET_DIR") or os.environ.get("QUACK_TARGET_CACHE")
                default_target = Path.home() / ".cache" / "quack-target"
                if custom_target:
                    target_dir = Path(custom_target).resolve()
                    target_dir.mkdir(parents=True, exist_ok=True)
                    cleanup_cmd = ""
                elif default_target.is_dir():
                    target_dir = default_target
                    cleanup_cmd = ""
                else:
                    tmp_target_dir = Path(tempfile.mkdtemp(prefix="quack-target-voice-live-"))
                    target_dir = tmp_target_dir
                    cleanup_cmd = "; rc=$?; rm -rf /target/* /target/.[!.]* /target/..?* 2>/dev/null || true; exit $rc"

                cargo_cache = Path(os.environ.get("QUACK_CARGO_CACHE") or (Path.home() / ".cache" / "quack-cargo"))
                sccache_cache = Path(os.environ.get("QUACK_SCCACHE_CACHE") or (Path.home() / ".cache" / "quack-sccache"))
                sccache_cache.mkdir(parents=True, exist_ok=True)
                webrtc_cache = Path(os.environ.get("QUACK_WEBRTC_CACHE") or (Path.home() / ".cache" / "quack-webrtc-aarch64"))
                docker_cmd = [
                    "docker",
                    "run",
                    "--rm",
                    "--platform",
                    "linux/arm64",
                    "--env-file",
                    str(tmp_env_path),
                    "-v",
                    f"{REPO_ROOT}:/work:ro",
                    "-v",
                    f"{cargo_cache}:/cargo",
                    "-v",
                    f"{target_dir}:/target",
                    "-v",
                    f"{sccache_cache}:/sccache",
                    "-v",
                    f"{out_dir}:/live-out",
                    "-w",
                    "/work",
                    "-e",
                    "CARGO_HOME=/cargo",
                    "-e",
                    "CARGO_TARGET_DIR=/target",
                    "-e",
                    "SCCACHE_DIR=/sccache",
                    "-e",
                    f"CARGO_BUILD_JOBS={build_jobs}",
                    "-e",
                    f"QUACK_NO_SCCACHE={os.environ.get('QUACK_NO_SCCACHE', '0')}",
                    "-e",
                    "QUACK_VOICE_LIVE_EVAL=1",
                    "-e",
                    "QUACK_VOICE_LIVE_OUT=/live-out",
                    "-e",
                    "QUACK_VOICE_CORPUS_DIR=/corpus",
                ]
                if webrtc_cache.is_dir():
                    docker_cmd.extend(
                        [
                            "-v",
                            f"{webrtc_cache}:/webrtc-cache:ro",
                            "-e",
                            "PKG_CONFIG_PATH=/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig",
                            "-e",
                            "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib",
                            "-e",
                            "CXXFLAGS=-I/webrtc-cache/prefix/include",
                            "-e",
                            "BINDGEN_EXTRA_CLANG_ARGS=-I/webrtc-cache/prefix/include",
                        ]
                    )
            if os.environ.get("QUACK_VOICE_LIVE_CONCURRENCY"):
                docker_cmd.extend(
                    ["-e", f"QUACK_VOICE_LIVE_CONCURRENCY={os.environ['QUACK_VOICE_LIVE_CONCURRENCY']}"]
                )
            shared_wake_tp = _locate_wakeword_third_party()
            if shared_wake_tp is not None:
                local_tp = REPO_ROOT / "crates" / "wakeword" / "third_party"
                local_tp.mkdir(parents=True, exist_ok=True)
                docker_cmd.extend(
                    ["-v", f"{shared_wake_tp}:/work/crates/wakeword/third_party:ro"]
                )
            if corpus_dir.is_dir():
                docker_cmd.extend(["-v", f"{corpus_dir}:/corpus:ro"])
            if os.environ.get("QUACK_VOICE_LIVE_MODEL"):
                docker_cmd.extend(
                    ["-e", f"QUACK_VOICE_LIVE_MODEL={os.environ['QUACK_VOICE_LIVE_MODEL']}"]
                )
            inner_env = (
                'if [[ "${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then export RUSTC_WRAPPER=sccache; fi; '
                'if command -v mold >/dev/null; then export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"; '
                'elif command -v ld.lld >/dev/null; then export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"; fi; '
            )
            docker_cmd.extend(
                [
                    builder_image,
                    "bash",
                    "-c",
                    f"{inner_env}{' '.join(shlex.quote(a) for a in cargo_test_args)}{cleanup_cmd}",
                ]
            )
            layer_b_res = subprocess.run(
                docker_cmd,
                cwd=REPO_ROOT,
                capture_output=True,
                text=True,
                check=False,
            )
        else:
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            return [
                GateResult(
                    id="voice-live-closed-loop",
                    status="fail",
                    duration_ms=elapsed_ms,
                    details="neither host cargo nor docker image quack-gate2-builder:trixie is available",
                    repro_cmd=VOICE_LIVE_REPRO,
                ),
                GateResult(
                    id="voice-live-c1-score",
                    status="fail",
                    duration_ms=0.0,
                    details="blocked: Layer B closed-loop harness could not start",
                    repro_cmd=score_repro,
                ),
            ]
    finally:
        if tmp_env_path is not None:
            try:
                tmp_env_path.unlink(missing_ok=True)
            except OSError:
                pass
        if tmp_target_dir is not None:
            shutil.rmtree(tmp_target_dir, ignore_errors=True)

    layer_b_ms = (time.perf_counter() - t0) * 1000.0
    combined_b = _redact_secret(
        (layer_b_res.stdout or "") + ("\n" + layer_b_res.stderr if layer_b_res.stderr else ""),
        api_key,
    )
    report_path = out_dir / "layer-b-report.json"
    turns_path = out_dir / "turns.json"
    noisy_kitchen_path = out_dir / "noisy-kitchen-eos.json"
    layer_b_artifacts = [
        str(p) for p in (report_path, turns_path, noisy_kitchen_path) if p.is_file()
    ]
    tail_b = _tail_line(combined_b, f"exit {layer_b_res.returncode}")
    layer_b_details = tail_b
    if report_path.is_file():
        try:
            rep = json.loads(report_path.read_text(encoding="utf-8"))
            if rep.get("status") == "blocked" and rep.get("blocked_reason"):
                layer_b_details = f"[BLOCKED: {_redact_secret(str(rep['blocked_reason']), api_key)}]"
            elif rep.get("status") == "pass":
                layer_b_details = (
                    f"status=pass, turns={rep.get('turn_count', 0)}, "
                    f"model={rep.get('model')}, voice={rep.get('voice')}"
                )
                if layer_b_res.returncode != 0:
                    layer_b_details = f"{layer_b_details}; {tail_b}"
            elif rep.get("failures"):
                layer_b_details = _redact_secret("; ".join(map(str, rep["failures"])), api_key)
                if layer_b_res.returncode != 0 and tail_b not in layer_b_details:
                    layer_b_details = f"{layer_b_details}; {tail_b}"
        except (OSError, json.JSONDecodeError):
            pass

    noisy_kitchen_ok = True
    if noisy_kitchen_path.is_file():
        try:
            nk = json.loads(noisy_kitchen_path.read_text(encoding="utf-8"))
            max_eos = nk.get("max_end_of_speech_ms")
            nk_pass = bool(nk.get("pass"))
            if max_eos is not None:
                layer_b_details = f"{layer_b_details}, noisy_kitchen_eos_ms={max_eos}"
            if not nk_pass:
                noisy_kitchen_ok = False
        except (OSError, json.JSONDecodeError):
            noisy_kitchen_ok = False

    layer_b_passed = layer_b_res.returncode == 0 and noisy_kitchen_ok
    layer_b_gate = GateResult(
        id="voice-live-closed-loop",
        status="pass" if layer_b_passed else "fail",
        duration_ms=layer_b_ms,
        details=layer_b_details if layer_b_passed else f"rc={layer_b_res.returncode}: {layer_b_details}",
        repro_cmd=VOICE_LIVE_REPRO,
        artifacts=layer_b_artifacts,
    )

    if not turns_path.is_file():
        return [
            layer_b_gate,
            GateResult(
                id="voice-live-c1-score",
                status="fail",
                duration_ms=0.0,
                details=f"blocked: Layer B did not produce {turns_path}",
                repro_cmd=score_repro,
                artifacts=layer_b_artifacts,
            ),
        ]

    t1 = time.perf_counter()
    c1_env = os.environ.copy()
    c1_env["GEMINI_API_KEY"] = api_key
    c1_res = subprocess.run(
        [sys.executable, "tools/quack-voice-bakeoff.py", "--score-dir", str(out_dir), "--json"],
        cwd=REPO_ROOT,
        env=c1_env,
        capture_output=True,
        text=True,
        check=False,
    )
    c1_ms = (time.perf_counter() - t1) * 1000.0
    c1_artifacts = [str(p) for p in (out_dir / "c1-scores.json", turns_path) if p.is_file()]
    try:
        c1_scorecard = json.loads(c1_res.stdout)
        c1_passed = int(c1_scorecard.get("passed", 0))
        c1_skipped = int(c1_scorecard.get("skipped", 0))
        c1_failed = int(c1_scorecard.get("failed", 0))
        c1_gate = GateResult(
            id="voice-live-c1-score",
            status="pass" if c1_res.returncode == 0 and c1_failed == 0 else "fail",
            duration_ms=c1_ms,
            details=f"{c1_passed} passed, {c1_skipped} skipped, {c1_failed} failed",
            repro_cmd=score_repro,
            artifacts=c1_artifacts,
            subchecks=c1_scorecard.get("gates", []),
        )
    except json.JSONDecodeError as exc:
        err_detail = _redact_secret(_tail_line(c1_res.stderr or c1_res.stdout, str(exc)), api_key)
        c1_gate = GateResult(
            id="voice-live-c1-score",
            status="fail",
            duration_ms=c1_ms,
            details=f"invalid JSON from quack-voice-bakeoff.py --score-dir (rc={c1_res.returncode}): {err_detail}",
            repro_cmd=score_repro,
            artifacts=c1_artifacts,
            subchecks=[],
        )

    return [layer_b_gate, c1_gate]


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
        choices=["hygiene", "docs", "os", "gpu", "voice", "voice-live", "ui", "all"],
        default="os",
        help="Evaluation scope to execute (default: os; voice-live runs Layer B + C1 live 0 dB voice pipeline)",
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
    parser.add_argument(
        "--out",
        metavar="DIR",
        default=None,
        help="Output directory override for --scope voice-live artifacts",
    )
    args = parser.parse_args()

    t_start = time.perf_counter()
    gates: list[GateResult] = []

    if args.scope in ("hygiene", "docs", "os", "all"):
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
        gates.append(run_voice_bakeoff_selftest_gate())
        gates.append(run_voice_gate(require_runnable=args.scope == "voice"))

    if args.scope == "voice-live":
        gates.extend(run_voice_live_gates(args.out))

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
