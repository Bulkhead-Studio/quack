#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow"]
# ///
"""Offline QuackOS simulation & verification suite (`os/boards/`, `os/migrations/`).

The staged Linux shell scripts need Bash 4.4+, GNU coreutils and flock. On macOS,
install the Homebrew formulae bash, coreutils and flock, and prepend
`$(brew --prefix coreutils)/libexec/gnubin` to PATH.

Runs entirely offline without Unit 01 hardware:
  1. Generates boot splash assets via tools/build-boot-splash.py --previews,
     verifies SHA256SUMS, and validates round-trip RLE24 <-> BGRX32 pixel parity.
  2. Simulates packaging/quack-boot-splash against synthetic BMA253 IIO sysfs
     (portrait live override, landscape live, flat-table fallback) + fake /dev/fb0.
  3. Simulates packaging/quack-splash-sync against a 1 MiB factory-structured
     partition image (0x0000..0x0fff preservation, SPLASH!! at 0x1000,
     idempotent skip, portrait switch, factory restore) and allowlist validation.
  4. Benchmarks quack-fw-loader --no-mount on 160 synthetic blobs (calibrated
     budget via process_speed_percent, floor 100 ms) when available.
  5. Validates packaging systemd units (systemd-analyze verify + structural
     checks) and 99-quack-appliance.conf sysctl drop-in.
  6. Exercises quack-os-migrate ordering/75-defer/idempotency/--first-install
     and build-quackos.sh --dry-run across boards.
  7. Verifies duck.ascii, quackfetch (plain/24-bit/256-color), and SSH MOTD guard.
  8. Replays real migrations against staged QUACK_TARGET_ROOT, tests
     flock/filename/symlink/stdin-isolation safety, and checks root EUID guard.
  9. Scans os/ and packaging/quack-* for unsafe heredoc expansions, verifies
     thinksmart-view vs qemu-virt overlay divergence, and runs shellcheck.
 10. Exercises quack-boot-splash hardware/sysfs failure matrix and qemu-virt
     1280x800 fb0-only payload delivery.
 11. Exercises turbo OS stack (quack-perf-tune, quack-wifi-tune, quack-bench --json)
     against synthetic sysfs/zoneinfo fixtures and verifies EUID==0 root safety.
 12. Verifies Wave 2 boot deferral (defer-boot.conf + 0008 migration), lean iwd +
     systemd-networkd profile, and benchmarks native Rust quack-boot-splash when compiled.
"""

from __future__ import annotations

import argparse
import configparser
import fcntl
import gzip
import hashlib
import json
import os
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from PIL import Image

REPO_ROOT = Path(__file__).resolve().parent.parent
PANEL_W = 800
PANEL_H = 1280
FB0_BYTES = PANEL_W * PANEL_H * 4
SPLASH_MAGIC = b"SPLASH!!"
SPLASH_HDR_SIZE = 512
SPLASH_TYPE_RLE24 = 1


@dataclass
class CheckResult:
    id: str
    name: str
    status: str  # pass | skip | fail
    elapsed_ms: float
    detail: str
    repro_cmd: str


def decode_rle24_to_rgb(blob: bytes) -> bytes:
    if len(blob) < SPLASH_HDR_SIZE:
        raise AssertionError(f"splash blob too short: {len(blob)}")
    if blob[:8] != SPLASH_MAGIC:
        raise AssertionError(f"bad splash magic: {blob[:8]!r}")
    w, h, typ, blocks = struct.unpack("<4I", blob[8:24])
    if (w, h, typ) != (PANEL_W, PANEL_H, SPLASH_TYPE_RLE24):
        raise AssertionError(f"unexpected header: w={w}, h={h}, type={typ}")
    expected_len = SPLASH_HDR_SIZE + blocks * 512
    if len(blob) != expected_len:
        raise AssertionError(f"payload size {len(blob)} != header expected {expected_len}")

    rle = blob[SPLASH_HDR_SIZE:]
    bgr = bytearray()
    target = w * h * 3
    idx = 0
    while idx < len(rle) and len(bgr) < target:
        ctrl = rle[idx]
        idx += 1
        pixels = (ctrl & 0x7F) + 1
        if (len(bgr) // 3) % w + pixels > w:
            raise AssertionError("RLE24 run crosses a scanline")
        if ctrl & 0x80:
            run = (ctrl & 0x7F) + 1
            bgr.extend(rle[idx : idx + 3] * run)
            idx += 3
        else:
            lit = ctrl + 1
            bgr.extend(rle[idx : idx + lit * 3])
            idx += lit * 3
    if len(bgr) != target:
        raise AssertionError(f"decoded {len(bgr)} BGR bytes != expected {target}")

    rgb = bytearray(target)
    rgb[0::3] = bgr[2::3]
    rgb[1::3] = bgr[1::3]
    rgb[2::3] = bgr[0::3]
    return bytes(rgb)


def bgrx_to_rgb(bgrx: bytes) -> bytes:
    if len(bgrx) != FB0_BYTES:
        raise AssertionError(f"fb0 size {len(bgrx)} != expected {FB0_BYTES}")
    if any(bgrx[3::4]):
        raise AssertionError("BGRX padding byte (X) must be zero")
    rgb = bytearray(PANEL_W * PANEL_H * 3)
    rgb[0::3] = bgrx[2::4]
    rgb[1::3] = bgrx[1::4]
    rgb[2::3] = bgrx[0::4]
    return bytes(rgb)


def check_boot_splash_build(tmp: Path) -> str:
    boot_dir = tmp / "boot"
    cmd = [
        sys.executable,
        str(REPO_ROOT / "tools" / "build-boot-splash.py"),
        "--out",
        str(boot_dir),
        "--previews",
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise AssertionError(f"build-boot-splash.py failed ({res.returncode}): {res.stderr}")

    sums_path = boot_dir / "SHA256SUMS"
    if not sums_path.is_file():
        raise AssertionError("SHA256SUMS missing")

    recorded: dict[str, str] = {}
    for line in sums_path.read_text().splitlines():
        if not line.strip():
            continue
        digest, fname = line.split(None, 1)
        recorded[fname.strip()] = digest.strip()

    expected_files = {
        "splash-landscape.bin",
        "fb0-landscape.bgrx.gz",
        "splash-portrait.bin",
        "fb0-portrait.bgrx.gz",
    }
    if set(recorded.keys()) != expected_files:
        raise AssertionError(f"SHA256SUMS entries mismatch: {set(recorded.keys())}")

    for fname, want_digest in recorded.items():
        actual = hashlib.sha256((boot_dir / fname).read_bytes()).hexdigest()
        if actual != want_digest:
            raise AssertionError(f"SHA256 mismatch for {fname}: {actual} != {want_digest}")

    for orient, expected_size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
        splash_blob = (boot_dir / f"splash-{orient}.bin").read_bytes()
        rle_rgb = decode_rle24_to_rgb(splash_blob)
        fb0_bgrx = gzip.decompress((boot_dir / f"fb0-{orient}.bgrx.gz").read_bytes())
        fb0_rgb = bgrx_to_rgb(fb0_bgrx)
        if rle_rgb != fb0_rgb:
            raise AssertionError(f"RLE24 vs BGRX pixel mismatch for {orient}")

        preview_path = boot_dir / f"preview-{orient}.png"
        with Image.open(preview_path) as im:
            if im.size != expected_size:
                raise AssertionError(
                    f"preview-{orient}.png size {im.size} != {expected_size}"
                )
            extrema = im.convert("RGB").getextrema()
            # Pure OLED black background (0) and Warm Ivory #efe9df peak (0xef, 0xe9, 0xdf)
            if extrema[0][0] != 0 or extrema[0][1] < 0xE0:
                raise AssertionError(f"unexpected preview-{orient}.png pixel range: {extrema}")

    # Also verify landscape-native fb0-only mode (e.g. qemu-virt 1280x800, rot=0)
    fb0_only_dir = tmp / "boot-fb0-only"
    cmd_fb0 = [
        sys.executable,
        str(REPO_ROOT / "tools" / "build-boot-splash.py"),
        "--out",
        str(fb0_only_dir),
        "--panel-w",
        "1280",
        "--panel-h",
        "800",
        "--landscape-rot",
        "0",
        "--splash-format",
        "fb0-only",
        "--previews",
    ]
    res_fb0 = subprocess.run(cmd_fb0, capture_output=True, text=True, check=False)
    if res_fb0.returncode != 0:
        raise AssertionError(
            f"build-boot-splash.py fb0-only failed ({res_fb0.returncode}): {res_fb0.stderr}"
        )
    if (fb0_only_dir / "splash-landscape.bin").exists() or (
        fb0_only_dir / "splash-portrait.bin"
    ).exists():
        raise AssertionError("fb0-only mode must not emit splash-*.bin payloads")
    fb0_land = gzip.decompress((fb0_only_dir / "fb0-landscape.bgrx.gz").read_bytes())
    if len(fb0_land) != 1280 * 800 * 4:
        raise AssertionError(f"unexpected fb0-only landscape size: {len(fb0_land)}")
    with Image.open(fb0_only_dir / "preview-landscape.png") as im:
        if im.size != (1280, 800):
            raise AssertionError(f"fb0-only preview-landscape.png size {im.size} != (1280, 800)")

    return "SHA256SUMS + RLE24<->BGRX parity + fb0-only 1280x800 verified"


def run_boot_splash_helper(
    boot_dir: Path,
    iio_dir: Path,
    fb_dev: Path,
    state_file: Path,
    accel: tuple[int, int],
    saved_state: str | None,
) -> bytes:
    # Dummy non-accel iio:device0 tests scanning loop robustness
    (iio_dir / "iio:device0").mkdir(parents=True, exist_ok=True)
    dev1 = iio_dir / "iio:device1"
    dev1.mkdir(parents=True, exist_ok=True)
    (dev1 / "in_accel_x_raw").write_text(f"{accel[0]}\n")
    (dev1 / "in_accel_y_raw").write_text(f"{accel[1]}\n")

    if saved_state is None:
        state_file.unlink(missing_ok=True)
    else:
        state_file.parent.mkdir(parents=True, exist_ok=True)
        state_file.write_text(f"{saved_state}\n")

    fb_dev.write_bytes(b"")
    env = os.environ.copy()
    env.update(
        {
            "QUACK_BOOT_DIR": str(boot_dir),
            "QUACK_IIO_DIR": str(iio_dir),
            "QUACK_FB_DEV": str(fb_dev),
            "QUACK_ORIENT_STATE": str(state_file),
        }
    )
    res = subprocess.run(
        ["/bin/sh", str(REPO_ROOT / "packaging" / "quack-boot-splash")],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        raise AssertionError(f"quack-boot-splash exited {res.returncode}: {res.stderr}")
    return fb_dev.read_bytes()


def check_boot_splash_iio_simulation(tmp: Path) -> str:
    boot_dir = tmp / "boot"
    sim_dir = tmp / "fb0-sim"
    iio_dir = sim_dir / "iio"
    fb_dev = sim_dir / "fb0"
    state_file = sim_dir / "last-orientation"
    sim_dir.mkdir(parents=True, exist_ok=True)

    want_landscape = gzip.decompress((boot_dir / "fb0-landscape.bgrx.gz").read_bytes())
    want_portrait = gzip.decompress((boot_dir / "fb0-portrait.bgrx.gz").read_bytes())
    assert len(want_landscape) == FB0_BYTES and len(want_portrait) == FB0_BYTES

    # 1. Portrait live override (0, -480) even when saved state says landscape
    got = run_boot_splash_helper(boot_dir, iio_dir, fb_dev, state_file, (0, -480), "landscape")
    if got != want_portrait:
        raise AssertionError("portrait live override (0, -480) did not match fb0-portrait.bgrx")

    # 2. Landscape live (478, -7) even when saved state says portrait
    got = run_boot_splash_helper(boot_dir, iio_dir, fb_dev, state_file, (478, -7), "portrait")
    if got != want_landscape:
        raise AssertionError("landscape live (478, -7) did not match fb0-landscape.bgrx")

    # 3. Flat-table fallback (10, -12) uses saved portrait state, else landscape default
    got = run_boot_splash_helper(boot_dir, iio_dir, fb_dev, state_file, (10, -12), "portrait")
    if got != want_portrait:
        raise AssertionError("flat-table fallback (10, -12) did not use saved portrait state")

    got = run_boot_splash_helper(boot_dir, iio_dir, fb_dev, state_file, (10, -12), None)
    if got != want_landscape:
        raise AssertionError("flat-table fallback (10, -12) without state did not default to landscape")

    return "portrait (0,-480), landscape (478,-7), flat fallback (10,-12) -> exact 4,096,000 B"


def check_splash_sync_simulation(tmp: Path) -> str:
    src_script = REPO_ROOT / "packaging" / "quack-splash-sync"
    script_text = src_script.read_text()

    # Verify upstream root & block-device security guards are intact
    if '[ "$(id -u)" -eq 0 ]' not in script_text:
        raise AssertionError("quack-splash-sync missing root UID guard")
    if '[ -b "$SPLASH_DEV" ]' not in script_text:
        raise AssertionError("quack-splash-sync missing block device guard")

    # Create offline simulation harness replacing only the two kernel/UID checks
    sim_script = tmp / "quack-splash-sync-sim"
    patched = script_text.replace('[ "$(id -u)" -eq 0 ]', "true").replace(
        '[ -b "$SPLASH_DEV" ]', '[ -f "$SPLASH_DEV" ]'
    )
    sim_script.write_text(patched)
    sim_script.chmod(0o755)

    boot_dir = tmp / "boot"
    state_dir = tmp / "splash-state"
    splash_dev = tmp / "splash-part-1m.img"

    # Build a 1 MiB synthetic factory-structured partition image:
    # - 0x0000..0x0fff: deterministic non-zero factory header bytes (must never change)
    # - 0x1000..: synthetic factory SPLASH!! payload
    header_prefix = bytes((i * 37 + 11) & 0xFF for i in range(4096))
    assert any(header_prefix), "prefix must be non-zero"
    factory_payload = SPLASH_MAGIC + b"FACTORY_LENOVO_SPLASH" + b"\xaa" * (4096 - 29)
    factory_img = bytearray(1024 * 1024)
    factory_img[0:4096] = header_prefix
    factory_img[4096 : 4096 + len(factory_payload)] = factory_payload
    factory_bytes = bytes(factory_img)
    splash_dev.write_bytes(factory_bytes)

    env = os.environ.copy()
    env.update(
        {
            "QUACK_BOOT_DIR": str(boot_dir),
            "QUACK_BOOT_STATE_DIR": str(state_dir),
            "QUACK_SPLASH_DEV": str(splash_dev),
        }
    )

    def run_sync(arg: str) -> str:
        res = subprocess.run(
            ["/bin/sh", str(sim_script), arg],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise AssertionError(f"quack-splash-sync {arg} failed ({res.returncode}): {res.stderr}")
        return res.stdout.strip()

    # 1. Status before any write
    out_status = run_sync("status")
    if "magic=SPLASH!!" not in out_status or "factory_backup=missing" not in out_status:
        raise AssertionError(f"unexpected initial status: {out_status}")

    # 2. Write landscape
    landscape_bin = (boot_dir / "splash-landscape.bin").read_bytes()
    out_land = run_sync("landscape")
    if "Updated" not in out_land:
        raise AssertionError(f"expected update on first landscape sync: {out_land}")

    cur_img = splash_dev.read_bytes()
    if len(cur_img) != len(factory_bytes):
        raise AssertionError("partition image size changed!")
    if cur_img[:4096] != header_prefix:
        raise AssertionError("bytes 0x0000..0x0fff were modified!")
    if cur_img[4096 : 4096 + len(landscape_bin)] != landscape_bin:
        raise AssertionError("landscape SPLASH!! payload mismatch at 0x1000")
    if (state_dir / "factory-splash-1m.bin").read_bytes() != factory_bytes:
        raise AssertionError("factory backup mismatch")
    if (state_dir / "last-orientation").read_text() != "landscape\n":
        raise AssertionError("last-orientation state mismatch")

    # 3. Idempotent skip when landscape requested again
    mtime_before = splash_dev.stat().st_mtime_ns
    out_skip = run_sync("landscape")
    if "already matches landscape" not in out_skip:
        raise AssertionError(f"expected idempotent skip: {out_skip}")
    if splash_dev.stat().st_mtime_ns != mtime_before:
        raise AssertionError("partition file mtime changed on idempotent skip!")

    # 4. Switch to portrait
    portrait_bin = (boot_dir / "splash-portrait.bin").read_bytes()
    out_port = run_sync("portrait")
    if "Updated" not in out_port:
        raise AssertionError(f"expected update on portrait switch: {out_port}")
    cur_img = splash_dev.read_bytes()
    if cur_img[:4096] != header_prefix:
        raise AssertionError("bytes 0x0000..0x0fff modified on portrait switch!")
    if cur_img[4096 : 4096 + len(portrait_bin)] != portrait_bin:
        raise AssertionError("portrait SPLASH!! payload mismatch at 0x1000")
    if (state_dir / "last-orientation").read_text() != "portrait\n":
        raise AssertionError("last-orientation not updated to portrait")

    # 5. Factory restore
    out_restore = run_sync("restore")
    if "Restored factory splash" not in out_restore:
        raise AssertionError(f"unexpected restore output: {out_restore}")
    if splash_dev.read_bytes() != factory_bytes:
        raise AssertionError("restored partition image differs from factory backup")
    if (state_dir / "last-orientation").exists():
        raise AssertionError("last-orientation should be removed after restore")

    # 6. Validate quack-splash-sync.service inline allowlist rejects untrusted input
    svc_text = (REPO_ROOT / "packaging" / "quack-splash-sync.service").read_text()
    m = re.search(r"^ExecStart=/bin/sh -c '(.+)'$", svc_text, re.MULTILINE)
    if not m:
        raise AssertionError("quack-splash-sync.service missing inline /bin/sh -c ExecStart")
    exec_cmd = m.group(1)
    if "case \"$o\" in landscape|portrait)" not in exec_cmd:
        raise AssertionError("quack-splash-sync.service missing strict landscape|portrait case guard")

    # Execute the exact allowlist case snippet in isolation against benign & malicious inputs
    probe_file = tmp / "settled-probe"
    for content, expected in (
        ("portrait\n", "EXEC:portrait"),
        ("landscape\n", "EXEC:landscape"),
        ("landscape; rm -rf /\n", "IGNORED"),
        ("$(id)\n", "IGNORED"),
        ("", "IGNORED"),
    ):
        probe_file.write_text(content)
        snippet = (
            f'o=$(head -n 1 {shlex.quote(str(probe_file))} 2>/dev/null | tr -d " \\t\\r\\n"); '
            'case "$o" in landscape|portrait) echo "EXEC:$o" ;; *) echo "IGNORED" ;; esac'
        )
        r = subprocess.run(["/bin/sh", "-c", snippet], capture_output=True, text=True, check=True)
        if r.stdout.strip() != expected:
            raise AssertionError(f"allowlist probe {content!r} -> {r.stdout.strip()!r} != {expected!r}")

    return "0x0000..0x0fff preserved, landscape/skip/portrait/restore + allowlist ok"


def find_fw_loader() -> list[str] | None:
    candidates = [
        REPO_ROOT / "target" / "debug" / "quack-fw-loader",
        REPO_ROOT / "target" / "release" / "quack-fw-loader",
        Path.home() / ".cache" / "quack-target" / "debug" / "quack-fw-loader",
        Path.home() / ".cache" / "quack-target" / "release" / "quack-fw-loader",
    ]
    for bin_path in candidates:
        if bin_path.is_file() and os.access(bin_path, os.X_OK):
            return [str(bin_path)]
    if (REPO_ROOT / "crates" / "quack-fw-loader" / "Cargo.toml").is_file() and shutil.which("cargo"):
        return ["cargo", "run", "-q", "-p", "quack-fw-loader", "--"]
    return None


def check_fw_loader_bench(tmp: Path, required: bool) -> CheckResult:
    check_id = "fw-loader-bench"
    check_name = "4. quack-fw-loader 160-blob bench"
    repro_cmd = f"uv run --script tools/test-quackos-offline.py --case {check_id}"
    t0 = time.perf_counter()
    cmd_prefix = find_fw_loader()
    if cmd_prefix is None:
        if required:
            return CheckResult(
                check_id,
                check_name,
                "fail",
                (time.perf_counter() - t0) * 1000,
                "--with-fw-loader specified, but quack-fw-loader binary/crate not found",
                repro_cmd,
            )
        return CheckResult(
            check_id,
            check_name,
            "skip",
            (time.perf_counter() - t0) * 1000,
            "quack-fw-loader binary/crate not present (auto-skipped)",
            repro_cmd,
        )

    fw_root = tmp / "fw-bench"
    base = fw_root / "base"
    apnhlos_img = base / "mnt" / "apnhlos" / "image"
    persist_dir = base / "mnt" / "persist"
    target_dir = base / "target"
    sys_block = fw_root / "sys-block"
    cmdline = fw_root / "cmdline"
    param_path = fw_root / "fw-path"

    apnhlos_img.mkdir(parents=True, exist_ok=True)
    persist_dir.mkdir(parents=True, exist_ok=True)
    target_dir.mkdir(parents=True, exist_ok=True)
    sys_block.mkdir(parents=True, exist_ok=True)
    cmdline.write_text("console=tty0\n")
    param_path.write_text("")

    for i in range(160):
        (apnhlos_img / f"blob_{i:03d}.b00").write_bytes(b"\x7fELF" + bytes([i & 0xFF]) * 60)
    (apnhlos_img / "venus.mdt").write_bytes(b"VENUS")
    (persist_dir / "WCNSS_qcom_wlan_nv.bin").write_bytes(b"WLAN_NV")

    env = os.environ.copy()
    env.update(
        {
            "QUACK_FW_BASEDIR": str(base),
            "QUACK_FW_PROC_CMDLINE": str(cmdline),
            "QUACK_FW_SYS_BLOCK": str(sys_block),
            "QUACK_FW_PARAM_PATH": str(param_path),
        }
    )
    args = cmd_prefix + ["--no-mount"]

    # Omarchy-style process_speed_percent calibration: time 100 runs of /usr/bin/true
    # against a 25 ms reference and scale the 100 ms budget proportionally (floor 100 ms).
    true_bin = "/usr/bin/true" if os.path.exists("/usr/bin/true") else (shutil.which("true") or "true")
    cal_t0 = time.perf_counter()
    for _ in range(100):
        subprocess.run(
            [true_bin],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
    cal_ms = max((time.perf_counter() - cal_t0) * 1000.0, 0.1)
    process_speed_percent = (25.0 / cal_ms) * 100.0
    budget_ms = max(100.0, 100.0 * (100.0 / process_speed_percent))

    b0 = time.perf_counter()
    res = subprocess.run(args, env=env, capture_output=True, text=True, check=False)
    elapsed_ms = (time.perf_counter() - b0) * 1000.0
    if res.returncode != 0:
        raise AssertionError(f"quack-fw-loader exited {res.returncode}: {res.stderr}")
    linked = list(target_dir.rglob("*"))
    if len(linked) < 160:
        raise AssertionError(f"expected >= 160 target entries, found {len(linked)}")
    if param_path.read_text().strip() != str(target_dir):
        raise AssertionError(
            f"firmware_class path {param_path.read_text().strip()!r} != {str(target_dir)!r}"
        )
    if elapsed_ms >= budget_ms:
        raise AssertionError(
            f"quack-fw-loader took {elapsed_ms:.1f} ms (>= {budget_ms:.0f} ms scaled budget, "
            f"speed={process_speed_percent:.0f}%)"
        )
    return CheckResult(
        check_id,
        check_name,
        "pass",
        elapsed_ms,
        f"160+ blobs ({len(linked)} entries) linked in {elapsed_ms:.1f} ms "
        f"(< {budget_ms:.0f} ms scaled budget, speed={process_speed_percent:.0f}%)",
        repro_cmd,
    )


def check_systemd_and_sysctl() -> str:
    # 1. Structural & security directive checks
    required_units = [
        REPO_ROOT / "packaging" / "quack-splash-sync.path",
        REPO_ROOT / "packaging" / "quack-splash-sync.service",
        REPO_ROOT / "packaging" / "quack-zram.service",
        REPO_ROOT / "packaging" / "quack-boot-splash.service",
        REPO_ROOT / "packaging" / "quack-perf-tune.service",
    ]
    for unit_path in required_units:
        if not unit_path.is_file():
            raise AssertionError(f"missing unit file: {unit_path}")
        cp = configparser.ConfigParser(interpolation=None, strict=False)
        cp.optionxform = str  # preserve case
        cp.read(unit_path)
        if not cp.has_section("Unit"):
            raise AssertionError(f"{unit_path.name} missing [Unit] section")

    sync_path = configparser.ConfigParser(interpolation=None)
    sync_path.optionxform = str
    sync_path.read(REPO_ROOT / "packaging" / "quack-splash-sync.path")
    assert sync_path.get("Path", "PathChanged") == "/var/lib/quack/settled-orientation"
    assert sync_path.get("Path", "Unit") == "quack-splash-sync.service"
    assert not sync_path.has_section("Install")

    sync_svc = configparser.ConfigParser(interpolation=None)
    sync_svc.optionxform = str
    sync_svc.read(REPO_ROOT / "packaging" / "quack-splash-sync.service")
    assert sync_svc.get("Service", "Type") == "oneshot"
    for directive, expected in (
        ("ProtectHome", "yes"),
        ("PrivateTmp", "yes"),
        ("PrivateNetwork", "yes"),
        ("LockPersonality", "yes"),
        ("SystemCallArchitectures", "native"),
    ):
        assert sync_svc.get("Service", directive) == expected, (
            f"quack-splash-sync.service {directive} != {expected}"
        )

    zram_svc = configparser.ConfigParser(interpolation=None)
    zram_svc.optionxform = str
    zram_svc.read(REPO_ROOT / "packaging" / "quack-zram.service")
    assert zram_svc.get("Service", "Type") == "oneshot"
    assert zram_svc.get("Service", "RemainAfterExit") == "yes"
    assert "local-fs.target" in zram_svc.get("Unit", "After")
    assert zram_svc.get("Install", "WantedBy") == "multi-user.target"
    zram_start = zram_svc.get("Service", "ExecStart")
    for token in ("zstd", "lz4", "536870912", "mkswap /dev/zram0", "swapon -p 100 /dev/zram0"):
        assert token in zram_start, f"quack-zram.service ExecStart missing {token!r}"
    assert "swapoff /dev/zram0" in zram_svc.get("Service", "ExecStop")

    perf_svc = configparser.ConfigParser(interpolation=None)
    perf_svc.optionxform = str
    perf_svc.read(REPO_ROOT / "packaging" / "quack-perf-tune.service")
    assert perf_svc.get("Service", "Type") == "oneshot"
    assert perf_svc.get("Service", "RemainAfterExit") == "yes"
    assert perf_svc.get("Service", "ExecStart") == "/usr/local/sbin/quack-perf-tune"
    assert "local-fs.target" in perf_svc.get("Unit", "After")
    assert "systemd-udev-trigger.service" in perf_svc.get("Unit", "After")
    assert "quack.service" in perf_svc.get("Unit", "Before")
    assert perf_svc.get("Install", "WantedBy") == "multi-user.target"

    # 1b. quack.service + quack-web.service aliases + quack-turbo.conf parity
    turbo_dropin = REPO_ROOT / "packaging" / "quack-turbo.conf"
    quack_svc = REPO_ROOT / "packaging" / "quack.service"
    quack_web_svc = REPO_ROOT / "packaging" / "quack-web.service"
    for path in (turbo_dropin, quack_svc):
        if not path.is_file():
            raise AssertionError(f"missing service/drop-in file: {path}")
        text = path.read_text(encoding="utf-8")
        for expected_line in (
            "Environment=XDG_CACHE_HOME=/var/cache/quack",
            "Environment=MESA_SHADER_CACHE_DIR=/var/cache/quack/mesa_shader_cache",
            "Environment=MESA_SHADER_CACHE_MAX_SIZE=32M",
            "Environment=MESA_NO_ERROR=1",
            "Nice=-10",
            "CPUWeight=1000",
            "IOWeight=1000",
            "IOSchedulingClass=best-effort",
            "IOSchedulingPriority=0",
            "MemoryLow=160M",
            "OOMScoreAdjust=-900",
            "LimitRTPRIO=20",
        ):
            if expected_line not in text:
                raise AssertionError(f"{path.name} missing directive {expected_line!r}")
    quack_svc_text = quack_svc.read_text(encoding="utf-8")
    if "/sys/class/devfreq/*/governor" not in quack_svc_text:
        raise AssertionError("quack.service ExecStartPre missing /sys/class/devfreq/*/governor")
    if "Alias=home-companion.service" not in quack_svc_text:
        raise AssertionError("quack.service missing Alias=home-companion.service")
    if "Alias=home-companion-web.service" not in quack_web_svc.read_text(encoding="utf-8"):
        raise AssertionError("quack-web.service missing Alias=home-companion-web.service")

    # 2. Sysctl drop-in check
    sysctl_path = REPO_ROOT / "packaging" / "99-quack-appliance.conf"
    if not sysctl_path.is_file():
        raise AssertionError("missing packaging/99-quack-appliance.conf")
    kv: dict[str, str] = {}
    for line in sysctl_path.read_text().splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        k, sep, v = stripped.partition("=")
        if not sep:
            raise AssertionError(f"invalid sysctl line: {line!r}")
        kv[k.strip()] = v.strip()
    expected_sysctl = {
        "kernel.panic": "5",
        "kernel.panic_on_oops": "1",
        "kernel.sched_autogroup_enabled": "0",
        "vm.swappiness": "1",
        "vm.page-cluster": "0",
        "vm.watermark_boost_factor": "0",
        "vm.watermark_scale_factor": "125",
        "vm.vfs_cache_pressure": "50",
        "vm.dirty_background_bytes": "67108864",
        "vm.dirty_bytes": "268435456",
        "vm.dirty_writeback_centisecs": "1500",
        "net.core.default_qdisc": "fq",
        "net.core.rmem_max": "4194304",
        "net.core.wmem_max": "4194304",
        "net.ipv4.tcp_congestion_control": "bbr",
        "net.ipv4.tcp_fastopen": "3",
        "net.ipv4.tcp_slow_start_after_idle": "0",
        "net.ipv4.tcp_notsent_lowat": "16384",
        "net.ipv4.tcp_rmem": "4096 131072 4194304",
        "net.ipv4.tcp_wmem": "4096 65536 4194304",
        "net.ipv4.tcp_mtu_probing": "1",
        "net.ipv4.conf.all.arp_ignore": "1",
        "net.ipv4.conf.all.arp_announce": "2",
    }
    if kv != expected_sysctl:
        raise AssertionError(f"99-quack-appliance.conf mismatch: {kv} != {expected_sysctl}")

    # 3. Verify udev rules when udevadm is available
    udev_rules = [
        str(REPO_ROOT / "os" / "common" / "udev" / "60-quack-io-scheduler.rules"),
        str(REPO_ROOT / "os" / "common" / "udev" / "60-quack-hw-perms.rules"),
        str(REPO_ROOT / "os" / "common" / "udev" / "99-quack-wifi-lowlatency.rules"),
    ]
    if shutil.which("udevadm"):
        r_udev = subprocess.run(
            ["udevadm", "verify", "--resolve-names=never", *udev_rules],
            capture_output=True,
            text=True,
            check=False,
        )
        if r_udev.returncode != 0:
            raise AssertionError(f"udevadm verify failed: {r_udev.stderr or r_udev.stdout}")

    # 4. systemd-analyze verify on the host-compatible units when available
    verify_units = [
        str(REPO_ROOT / "packaging" / "quack-splash-sync.path"),
        str(REPO_ROOT / "packaging" / "quack-splash-sync.service"),
        str(REPO_ROOT / "packaging" / "quack-zram.service"),
    ]
    if shutil.which("systemd-analyze"):
        res = subprocess.run(
            ["systemd-analyze", "verify", *verify_units],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise AssertionError(f"systemd-analyze verify failed: {res.stderr or res.stdout}")
        return "units, turbo drop-in, udev rules, and 99-quack-appliance.conf verified"

    return "syntax-checked 5 units + turbo drop-in + 99-quack-appliance.conf (systemd-analyze unavailable)"


def _has_migration_marker(state_dir: Path, prefix: str) -> bool:
    if not state_dir.is_dir():
        return False
    return any(p.is_file() and p.name.startswith(prefix) for p in state_dir.iterdir())


def check_quackos_migrate_and_boards(tmp: Path) -> CheckResult:
    check_id = "migrate-and-boards"
    check_name = "6. QuackOS migrate + board dry-run"
    repro_cmd = f"uv run --script tools/test-quackos-offline.py --case {check_id}"
    t0 = time.perf_counter()
    migrate_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-os-migrate"
    build_script = REPO_ROOT / "os" / "build-quackos.sh"
    if not migrate_bin.is_file() or not build_script.is_file():
        return CheckResult(
            check_id,
            check_name,
            "skip",
            (time.perf_counter() - t0) * 1000,
            "os/common/bin/quack-os-migrate or os/build-quackos.sh not present (auto-skipped)",
            repro_cmd,
        )

    migrate_text = migrate_bin.read_text()
    mig_root = tmp / "migrate-sim"
    mig_dir = mig_root / "migrations"
    state_dir = mig_root / "state"
    first_state_dir = mig_root / "state-first-install"
    run_log = mig_root / "run.log"
    mig_dir.mkdir(parents=True, exist_ok=True)

    s1 = mig_dir / "0001-ok.sh"
    s2 = mig_dir / "0002-defer.sh"
    s1.write_text(f"#!/bin/sh\nset -eu\nprintf '0001\\n' >> {shlex.quote(str(run_log))}\n")
    s2.write_text(f"#!/bin/sh\nset -eu\nprintf '0002\\n' >> {shlex.quote(str(run_log))}\nexit 75\n")
    s1.chmod(0o755)
    s2.chmod(0o755)

    def run_migrate(target_state_dir: Path, extra_args: list[str] | None = None) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        for var in ("QUACK_MIGRATIONS_DIR", "QUACK_MIGRATE_DIR", "MIGRATIONS_DIR"):
            if var in migrate_text:
                env[var] = str(mig_dir)
        for var in (
            "QUACK_MIGRATE_STATE_DIR",
            "QUACK_MIGRATIONS_STATE_DIR",
            "QUACK_STATE_DIR",
            "STATE_DIR",
        ):
            if var in migrate_text:
                env[var] = str(target_state_dir)
        env.setdefault("QUACK_MIGRATIONS_DIR", str(mig_dir))
        env.setdefault("QUACK_MIGRATE_STATE_DIR", str(target_state_dir))

        cmd = [str(migrate_bin)]
        if "--migrations-dir" in migrate_text:
            cmd.extend(["--migrations-dir", str(mig_dir)])
        if "--state-dir" in migrate_text:
            cmd.extend(["--state-dir", str(target_state_dir)])
        if "--lock-file" in migrate_text:
            cmd.extend(["--lock-file", str(mig_root / "migrate.lock")])
        if extra_args:
            cmd.extend(extra_args)
        return subprocess.run(cmd, env=env, capture_output=True, text=True, check=False)

    # 1. Ordered execution: 0001 succeeds + marker, 0002 returns EX_TEMPFAIL (75) without marker.
    r1 = run_migrate(state_dir)
    if r1.returncode != 75:
        raise AssertionError(f"expected quack-os-migrate exit 75 on defer, got {r1.returncode}: {r1.stderr}")
    if not _has_migration_marker(state_dir, "0001-ok"):
        raise AssertionError("0001-ok marker missing after first run")
    if _has_migration_marker(state_dir, "0002-defer"):
        raise AssertionError("0002-defer marker must not be written on exit 75")
    if run_log.read_text().splitlines() != ["0001", "0002"]:
        raise AssertionError(f"unexpected first-run execution order: {run_log.read_text()!r}")

    # 2. Flip 0002 to return 0 and re-run: 0001 must NOT re-run (idempotent) and 0002 completes.
    s2.write_text(f"#!/bin/sh\nset -eu\nprintf '0002\\n' >> {shlex.quote(str(run_log))}\nexit 0\n")
    s2.chmod(0o755)
    r2 = run_migrate(state_dir)
    if r2.returncode != 0:
        raise AssertionError(f"expected quack-os-migrate exit 0 on retry, got {r2.returncode}: {r2.stderr}")
    if not _has_migration_marker(state_dir, "0002-defer"):
        raise AssertionError("0002-defer marker missing after successful retry")
    if run_log.read_text().splitlines() != ["0001", "0002", "0002"]:
        raise AssertionError(f"0001 re-executed or wrong retry log: {run_log.read_text()!r}")

    # 3. --first-install seeds markers without executing scripts.
    log_before = run_log.read_text()
    r3 = run_migrate(first_state_dir, ["--first-install"])
    if r3.returncode != 0:
        raise AssertionError(f"--first-install failed ({r3.returncode}): {r3.stderr}")
    if run_log.read_text() != log_before:
        raise AssertionError("--first-install executed migration scripts instead of seeding markers only")
    if not (_has_migration_marker(first_state_dir, "0001-ok") and _has_migration_marker(first_state_dir, "0002-defer")):
        raise AssertionError("--first-install did not seed markers for 0001-ok and 0002-defer")

    # 4. Verify only listed artifacts. A recursive scan of a live root races /proc.
    build_tools = mig_root / "build-tools"
    build_tools.mkdir()
    blocked_find = build_tools / "find"
    blocked_find.write_text("#!/bin/sh\necho 'unexpected root scan' >&2\nexit 17\n")
    blocked_find.chmod(0o755)
    build_env = dict(os.environ, PATH=f"{build_tools}{os.pathsep}{os.environ['PATH']}")
    for board in ("thinksmart-view", "qemu-virt"):
        cmd = ["bash", str(build_script), "--board", board, "--dry-run"]
        rb = subprocess.run(cmd, env=build_env, capture_output=True, text=True, check=False)
        if rb.returncode != 0:
            raise AssertionError(
                f"build-quackos.sh --board {board} --dry-run failed ({rb.returncode}): "
                f"{rb.stderr or rb.stdout}"
            )

    return CheckResult(
        check_id,
        check_name,
        "pass",
        (time.perf_counter() - t0) * 1000,
        "migrate ordered/75-defer/idempotent/--first-install + thinksmart-view/qemu-virt dry-run ok",
        repro_cmd,
    )


def check_quackfetch_and_ssh_motd(tmp: Path) -> str:
    duck_path = REPO_ROOT / "os" / "common" / "brand" / "duck.ascii"
    quackfetch_bin = REPO_ROOT / "os" / "common" / "bin" / "quackfetch"
    motd_script = REPO_ROOT / "os" / "common" / "profile.d" / "90-quack-ssh-motd.sh"
    neofetch_conf = REPO_ROOT / "os" / "common" / "neofetch" / "config.conf"
    migration_0005 = REPO_ROOT / "os" / "migrations" / "0005-install-quack-motd-fetch.sh"

    for req in (duck_path, quackfetch_bin, motd_script, neofetch_conf, migration_0005):
        if not req.is_file():
            raise AssertionError(f"missing required asset: {req}")
    if not os.access(quackfetch_bin, os.X_OK):
        raise AssertionError("quackfetch must be executable")
    if (migration_0005.stat().st_mode & 0o111) != 0:
        raise AssertionError("0005-install-quack-motd-fetch.sh must have mode 0644 (non-executable)")
    if migration_0005.read_text().startswith("#!"):
        raise AssertionError("0005-install-quack-motd-fetch.sh must not have a shebang")

    # 1. Verify duck.ascii silhouette bounds & purity (<= 40 cols, <= 18 lines, no ANSI/SPDX)
    duck_text = duck_path.read_text(encoding="utf-8")
    if "SPDX-" in duck_text or "\x1b" in duck_text:
        raise AssertionError("duck.ascii must contain plain silhouette art only (no SPDX or ANSI)")
    duck_lines = duck_text.splitlines()
    if not (1 <= len(duck_lines) <= 18):
        raise AssertionError(f"duck.ascii line count {len(duck_lines)} out of range 1..18")
    max_cols = max(len(line) for line in duck_lines)
    if max_cols > 40:
        raise AssertionError(f"duck.ascii width {max_cols} exceeds 40 cols")

    # 2. Shell syntax checks
    syntax_res = subprocess.run(
        ["bash", "-n", str(quackfetch_bin), str(motd_script), str(migration_0005)],
        capture_output=True,
        text=True,
        check=False,
    )
    if syntax_res.returncode != 0:
        raise AssertionError(f"bash -n failed: {syntax_res.stderr}")

    # 3. Mock QUACK_FETCH_ROOT verification (colored + --no-color + --logo-only)
    mock_root = tmp / "quackfetch-root"
    (mock_root / "etc").mkdir(parents=True, exist_ok=True)
    (mock_root / "proc").mkdir(parents=True, exist_ok=True)
    (mock_root / "var" / "lib" / "quack").mkdir(parents=True, exist_ok=True)
    (mock_root / "usr" / "share" / "quack" / "os").mkdir(parents=True, exist_ok=True)

    (mock_root / "usr" / "share" / "quack" / "os" / "duck.ascii").write_text(duck_text, encoding="utf-8")
    (mock_root / "etc" / "os-release").write_text(
        'PRETTY_NAME="QuackOS 1.0 (thinksmart-view)"\nID=quackos\n',
        encoding="utf-8",
    )
    (mock_root / "etc" / "quack-board").write_text("thinksmart-view\n", encoding="utf-8")
    (mock_root / "etc" / "hostname").write_text("quack-test\n", encoding="utf-8")
    (mock_root / "proc" / "uptime").write_text("90061.42 180000.00\n", encoding="utf-8")
    (mock_root / "proc" / "meminfo").write_text(
        "MemTotal:        1966080 kB\n"
        "MemFree:          524288 kB\n"
        "MemAvailable:    1441792 kB\n"
        "SwapTotal:        524288 kB\n"
        "SwapFree:         512000 kB\n",
        encoding="utf-8",
    )
    (mock_root / "proc" / "swaps").write_text(
        "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0\tpartition\t524284\t12288\t100\n",
        encoding="utf-8",
    )
    (mock_root / "var" / "lib" / "quack" / "settled-orientation").write_text(
        "portrait\n",
        encoding="utf-8",
    )

    base_env = os.environ.copy()
    base_env.pop("NO_COLOR", None)
    base_env["QUACK_FETCH_ROOT"] = str(mock_root)
    base_env["TERM"] = "xterm-256color"

    # 3a. --no-color
    r_plain = subprocess.run(
        [str(quackfetch_bin), "--no-color"],
        env=base_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_plain.returncode != 0:
        raise AssertionError(f"quackfetch --no-color failed ({r_plain.returncode}): {r_plain.stderr}")
    if "\x1b" in r_plain.stdout:
        raise AssertionError("quackfetch --no-color emitted ANSI escape codes")
    for token in (
        "@quack-test",
        "QuackOS 1.0 (thinksmart-view)",
        "thinksmart-view",
        "1d 1h 1m",
        "512 / 1920 MiB (zram 12/512 MiB)",
        "portrait",
        "Turbo:",
        "offline",
    ):
        if token not in r_plain.stdout:
            raise AssertionError(f"quackfetch --no-color missing {token!r} in:\n{r_plain.stdout}")

    # 3b. 24-bit truecolor ivory (#efe9df -> 38;2;239;233;223)
    env_24 = dict(base_env, COLORTERM="truecolor")
    r_24 = subprocess.run(
        [str(quackfetch_bin)],
        env=env_24,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_24.returncode != 0:
        raise AssertionError(f"quackfetch (24-bit) failed ({r_24.returncode}): {r_24.stderr}")
    if "\x1b[38;2;239;233;223m" not in r_24.stdout:
        raise AssertionError("quackfetch (truecolor) missing Warm Ivory #efe9df ANSI sequence")

    # 3c. 256-color fallback (38;5;254)
    env_256 = dict(base_env)
    env_256.pop("COLORTERM", None)
    r_256 = subprocess.run(
        [str(quackfetch_bin)],
        env=env_256,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_256.returncode != 0:
        raise AssertionError(f"quackfetch (256-color) failed ({r_256.returncode}): {r_256.stderr}")
    if "\x1b[38;5;254m" not in r_256.stdout:
        raise AssertionError("quackfetch (256-color fallback) missing ANSI 254 sequence")

    # 3d. --logo-only --no-color
    r_logo = subprocess.run(
        [str(quackfetch_bin), "--logo-only", "--no-color"],
        env=base_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_logo.returncode != 0 or r_logo.stdout.splitlines() != duck_lines:
        raise AssertionError("quackfetch --logo-only --no-color output mismatch")

    # 3e. --json against mock QUACK_FETCH_ROOT
    r_json = subprocess.run(
        [str(quackfetch_bin), "--json"],
        env=base_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_json.returncode != 0:
        raise AssertionError(f"quackfetch --json failed ({r_json.returncode}): {r_json.stderr}")
    try:
        fetch_data = json.loads(r_json.stdout)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"quackfetch --json emitted invalid JSON: {exc}\n{r_json.stdout!r}") from exc

    expected_keys = {
        "user",
        "host",
        "os",
        "board",
        "kernel",
        "uptime",
        "memory",
        "stance",
        "quack_service",
    }
    if set(fetch_data.keys()) != expected_keys:
        raise AssertionError(f"quackfetch --json keys mismatch: {set(fetch_data.keys())} != {expected_keys}")
    if fetch_data["board"] != "thinksmart-view":
        raise AssertionError(f"quackfetch --json board mismatch: {fetch_data['board']!r}")
    if fetch_data["os"] != "QuackOS 1.0 (thinksmart-view)":
        raise AssertionError(f"quackfetch --json os mismatch: {fetch_data['os']!r}")
    if fetch_data["stance"] != "portrait":
        raise AssertionError(f"quackfetch --json stance mismatch: {fetch_data['stance']!r}")
    if fetch_data["quack_service"] != "offline":
        raise AssertionError(f"quackfetch --json quack_service mismatch: {fetch_data['quack_service']!r}")
    if fetch_data["host"] != "quack-test":
        raise AssertionError(f"quackfetch --json host mismatch: {fetch_data['host']!r}")
    if fetch_data["uptime"] != "1d 1h 1m":
        raise AssertionError(f"quackfetch --json uptime mismatch: {fetch_data['uptime']!r}")
    if fetch_data["memory"] != "512 / 1920 MiB (zram 12/512 MiB)":
        raise AssertionError(f"quackfetch --json memory mismatch: {fetch_data['memory']!r}")

    # 3f. --json escaping of backslash and double quotes in pure bash
    esc_root = tmp / "quackfetch-escape-root"
    (esc_root / "etc").mkdir(parents=True, exist_ok=True)
    (esc_root / "etc" / "hostname").write_text('host\\"test\n', encoding="utf-8")
    (esc_root / "etc" / "quack-board").write_text('board\\\\"quoted"\n', encoding="utf-8")
    (esc_root / "etc" / "os-release").write_text('PRETTY_NAME="Quack\\OS"\n', encoding="utf-8")
    esc_env = dict(base_env, QUACK_FETCH_ROOT=str(esc_root))
    r_esc = subprocess.run(
        [str(quackfetch_bin), "--json"],
        env=esc_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_esc.returncode != 0:
        raise AssertionError(f"quackfetch --json (escape) failed ({r_esc.returncode}): {r_esc.stderr}")
    try:
        esc_data = json.loads(r_esc.stdout)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"quackfetch --json failed escaping \\ and \": {exc}\n{r_esc.stdout!r}") from exc
    if esc_data["board"] != 'board\\\\"quoted"' or esc_data["host"] != 'host\\"test':
        raise AssertionError(f"quackfetch --json escape value mismatch: {esc_data!r}")

    # 4. Non-interactive shell guard for 90-quack-ssh-motd.sh (must emit 0 bytes!)
    motd_env = os.environ.copy()
    motd_env["PATH"] = f"{quackfetch_bin.parent}:{motd_env.get('PATH', '')}"
    motd_env["SSH_TTY"] = "/dev/pts/0"
    motd_env["SSH_CONNECTION"] = "192.0.2.1 12345 192.0.2.2 22"
    motd_env.pop("QUACK_NO_MOTD", None)

    for shell_cmd in (
        ["bash", "-c", f"source {shlex.quote(str(motd_script))}"],
        ["sh", "-c", f". {shlex.quote(str(motd_script))}"],
    ):
        r_motd = subprocess.run(
            shell_cmd,
            env=motd_env,
            capture_output=True,
            check=False,
        )
        if r_motd.returncode != 0 or r_motd.stdout != b"" or r_motd.stderr != b"":
            raise AssertionError(
                f"non-interactive {shell_cmd[0]} emitted output or failed: "
                f"rc={r_motd.returncode} stdout={r_motd.stdout!r} stderr={r_motd.stderr!r}"
            )

    return (
        f"duck.ascii {len(duck_lines)}x{max_cols}, quackfetch (plain/24bit/256/json), "
        "90-quack-ssh-motd.sh 0 B non-interactive"
    )


def check_migrations_replay_and_root_safety(tmp: Path) -> str:
    migrate_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-os-migrate"
    migrations_src = REPO_ROOT / "os" / "migrations"
    quackfetch_bin = REPO_ROOT / "os" / "common" / "bin" / "quackfetch"

    # 1. Replay real os/migrations/0001..0007 against staged fake QUACK_TARGET_ROOT.
    replay_dir = tmp / "migrate-replay"
    target_root = replay_dir / "target-root"
    state_dir = replay_dir / "state"
    lock_file = replay_dir / "migrate.lock"
    stub_bin = replay_dir / "stub-bin"
    calls_log = replay_dir / "stub-calls.log"
    stub_bin.mkdir(parents=True, exist_ok=True)
    calls_log.write_text("", encoding="utf-8")

    for tool_name in ("systemctl", "sysctl", "udevadm"):
        stub_path = stub_bin / tool_name
        stub_path.write_text(
            "#!/bin/sh\n"
            f"printf '%s %s\\n' {shlex.quote(tool_name)} \"$*\" >> {shlex.quote(str(calls_log))}\n"
            "exit 0\n",
            encoding="utf-8",
        )
        stub_path.chmod(0o755)

    share_os = target_root / "usr" / "share" / "quack" / "os"
    share_os.mkdir(parents=True, exist_ok=True)
    shutil.copy2(REPO_ROOT / "packaging" / "99-quack-appliance.conf", share_os / "99-quack-appliance.conf")
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "udev" / "60-quack-io-scheduler.rules",
        share_os / "60-quack-io-scheduler.rules",
    )
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "udev" / "60-quack-hw-perms.rules",
        share_os / "60-quack-hw-perms.rules",
    )
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "udev" / "99-quack-wifi-lowlatency.rules",
        share_os / "99-quack-wifi-lowlatency.rules",
    )
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "modprobe.d" / "90-quack-usb-nosuspend.conf",
        share_os / "90-quack-usb-nosuspend.conf",
    )
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "systemd" / "system.conf.d" / "99-quack-nofile.conf",
        share_os / "99-quack-nofile.conf",
    )
    (share_os / "user@.service.d").mkdir(parents=True, exist_ok=True)
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "systemd" / "user@.service.d" / "10-quack-shutdown.conf",
        share_os / "user@.service.d" / "10-quack-shutdown.conf",
    )
    shutil.copy2(REPO_ROOT / "packaging" / "quack-zram.service", share_os / "quack-zram.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-perf-tune.service", share_os / "quack-perf-tune.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack.service", share_os / "quack.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-web.service", share_os / "quack-web.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-boot-splash.service", share_os / "quack-boot-splash.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-splash-sync.path", share_os / "quack-splash-sync.path")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-splash-sync.service", share_os / "quack-splash-sync.service")
    (share_os / "quack.service.d").mkdir(parents=True, exist_ok=True)
    shutil.copy2(
        REPO_ROOT / "packaging" / "quack-turbo.conf",
        share_os / "quack.service.d" / "10-quack-turbo.conf",
    )
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "systemd" / "defer-boot.conf",
        share_os / "defer-boot.conf",
    )
    for bin_name in ("quackfetch", "quack-perf-tune", "quack-wifi-tune", "quack-bench"):
        shutil.copy2(REPO_ROOT / "os" / "common" / "bin" / bin_name, share_os / bin_name)
        (share_os / bin_name).chmod(0o755)
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "profile.d" / "90-quack-ssh-motd.sh",
        share_os / "90-quack-ssh-motd.sh",
    )
    (share_os / "neofetch").mkdir(parents=True, exist_ok=True)
    shutil.copy2(
        REPO_ROOT / "os" / "common" / "neofetch" / "config.conf",
        share_os / "neofetch" / "config.conf",
    )

    fw_loader_dst = target_root / "usr" / "local" / "sbin" / "quack-fw-loader"
    fw_loader_dst.parent.mkdir(parents=True, exist_ok=True)
    fw_loader_dst.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fw_loader_dst.chmod(0o755)

    msm_unit = target_root / "lib" / "systemd" / "system" / "msm-firmware-loader.service"
    msm_unit.parent.mkdir(parents=True, exist_ok=True)
    msm_unit.write_text("[Unit]\nDescription=Stub MSM Firmware Loader\n", encoding="utf-8")
    mm_unit = target_root / "lib" / "systemd" / "system" / "ModemManager.service"
    mm_unit.write_text("[Unit]\nDescription=Stub ModemManager\n", encoding="utf-8")

    etc_systemd = target_root / "etc" / "systemd" / "system"
    etc_systemd.mkdir(parents=True, exist_ok=True)
    for unit_name in ("quack-fw-loader.service", "quack-boot-splash.service", "quack-splash-sync.path"):
        shutil.copy2(REPO_ROOT / "packaging" / unit_name, etc_systemd / unit_name)

    replay_env = os.environ.copy()
    replay_env["QUACK_TARGET_ROOT"] = str(target_root)
    replay_env["PATH"] = f"{stub_bin}:{replay_env.get('PATH', '')}"

    replay_cmd = [
        str(migrate_bin),
        "--migrations-dir",
        str(migrations_src),
        "--state-dir",
        str(state_dir),
        "--lock-file",
        str(lock_file),
    ]
    r_replay1 = subprocess.run(replay_cmd, env=replay_env, capture_output=True, text=True, check=False)
    if r_replay1.returncode != 0:
        raise AssertionError(
            f"real migrations replay failed ({r_replay1.returncode}): {r_replay1.stderr or r_replay1.stdout}"
        )

    real_migrations = sorted(p.name for p in migrations_src.glob("*.sh"))
    if len(real_migrations) < 9:
        raise AssertionError(f"expected >= 9 real migrations, found {real_migrations}")
    for mname in real_migrations:
        if not (state_dir / mname).is_file():
            raise AssertionError(f"missing marker for replayed migration: {mname}")

    expected_installed = [
        target_root / "etc" / "sysctl.d" / "99-quack-appliance.conf",
        target_root / "etc" / "udev" / "rules.d" / "60-quack-io-scheduler.rules",
        target_root / "etc" / "udev" / "rules.d" / "60-quack-hw-perms.rules",
        target_root / "etc" / "udev" / "rules.d" / "99-quack-wifi-lowlatency.rules",
        target_root / "etc" / "modprobe.d" / "90-quack-usb-nosuspend.conf",
        target_root / "etc" / "systemd" / "system.conf.d" / "99-quack-nofile.conf",
        target_root / "etc" / "systemd" / "system" / "user@.service.d" / "10-quack-shutdown.conf",
        target_root / "etc" / "systemd" / "system" / "quack-zram.service",
        target_root / "etc" / "systemd" / "system" / "quack-perf-tune.service",
        target_root / "etc" / "systemd" / "system" / "quack.service",
        target_root / "etc" / "systemd" / "system" / "quack-web.service",
        target_root / "etc" / "systemd" / "system" / "quack.service.d" / "10-quack-turbo.conf",
        target_root / "etc" / "systemd" / "system" / "btproxy.service.d" / "10-quack-defer.conf",
        target_root / "etc" / "systemd" / "system" / "mediamtx.service.d" / "10-quack-defer.conf",
        target_root / "etc" / "systemd" / "system" / "quack-camera-gate.service.d" / "10-quack-defer.conf",
        target_root / "usr" / "local" / "sbin" / "quack-wifi-tune",
        target_root / "usr" / "local" / "sbin" / "quack-perf-tune",
        target_root / "usr" / "local" / "bin" / "quack-bench",
        target_root / "usr" / "local" / "bin" / "quackfetch",
        target_root / "etc" / "profile.d" / "90-quack-ssh-motd.sh",
        target_root / "etc" / "xdg" / "neofetch" / "config.conf",
        target_root / "etc" / "skel" / ".config" / "neofetch" / "config.conf",
        target_root / "root" / ".config" / "neofetch" / "config.conf",
    ]
    for path in expected_installed:
        if not path.is_file():
            raise AssertionError(f"replay did not install expected file: {path}")
    neofetch_link = target_root / "usr" / "local" / "bin" / "neofetch"
    if not neofetch_link.is_symlink() or os.readlink(neofetch_link) != "quackfetch":
        raise AssertionError(f"expected neofetch -> quackfetch symlink, got {neofetch_link}")

    calls_after_1 = calls_log.read_text(encoding="utf-8").splitlines()
    assert f"systemctl --root={target_root} enable quack-splash-sync.path" not in calls_after_1
    for expected_sub in (
        f"systemctl --root={target_root} mask getty@tty1.service",
        f"systemctl --root={target_root} enable quack-zram.service",
        f"systemctl --root={target_root} disable msm-firmware-loader.service",
        f"systemctl --root={target_root} enable quack-fw-loader.service",
        f"systemctl --root={target_root} enable quack-boot-splash.service",
        f"systemctl --root={target_root} mask NetworkManager-wait-online.service",
        f"systemctl --root={target_root} mask systemd-networkd-wait-online.service",
        f"systemctl --root={target_root} mask ModemManager.service",
        f"systemctl --root={target_root} enable quack-perf-tune.service",
        f"systemctl --root={target_root} enable quack.service",
    ):
        if expected_sub not in calls_after_1:
            raise AssertionError(f"expected stub call {expected_sub!r} missing from {calls_after_1}")

    # Second run must be 100% idempotent (0 new stub calls).
    r_replay2 = subprocess.run(replay_cmd, env=replay_env, capture_output=True, text=True, check=False)
    if r_replay2.returncode != 0:
        raise AssertionError(f"idempotent replay failed ({r_replay2.returncode}): {r_replay2.stderr}")
    calls_after_2 = calls_log.read_text(encoding="utf-8").splitlines()
    if calls_after_2 != calls_after_1:
        raise AssertionError(
            f"second replay run was not idempotent; new calls: {calls_after_2[len(calls_after_1):]}"
        )

    # 2. Security & concurrency checks on quack-os-migrate.
    sec_dir = tmp / "migrate-sec"
    sec_dir.mkdir(parents=True, exist_ok=True)

    # 2a. flock contention rejection
    contend_mig = sec_dir / "mig-ok"
    contend_mig.mkdir(parents=True, exist_ok=True)
    (contend_mig / "0001-noop.sh").write_text("true\n", encoding="utf-8")
    contend_lock = sec_dir / "contended.lock"
    with open(contend_lock, "w", encoding="utf-8") as lf:
        fcntl.flock(lf.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            r_flock = subprocess.run(
                [
                    str(migrate_bin),
                    "--migrations-dir",
                    str(contend_mig),
                    "--state-dir",
                    str(sec_dir / "state-flock"),
                    "--lock-file",
                    str(contend_lock),
                ],
                capture_output=True,
                text=True,
                timeout=3.0,
                check=False,
            )
        finally:
            fcntl.flock(lf.fileno(), fcntl.LOCK_UN)
    if r_flock.returncode == 0:
        raise AssertionError("quack-os-migrate succeeded despite held exclusive flock")

    # 2b. Invalid filename rejection (bad.sh)
    bad_mig = sec_dir / "mig-badname"
    bad_mig.mkdir(parents=True, exist_ok=True)
    (bad_mig / "bad.sh").write_text("true\n", encoding="utf-8")
    r_bad = subprocess.run(
        [
            str(migrate_bin),
            "--migrations-dir",
            str(bad_mig),
            "--state-dir",
            str(sec_dir / "state-bad"),
            "--lock-file",
            str(sec_dir / "bad.lock"),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_bad.returncode == 0:
        raise AssertionError("quack-os-migrate accepted invalid migration filename bad.sh")

    # 2c. Symlink migration rejection
    sym_mig = sec_dir / "mig-symlink"
    sym_mig.mkdir(parents=True, exist_ok=True)
    sym_target = sec_dir / "real-target.sh"
    sym_target.write_text("true\n", encoding="utf-8")
    (sym_mig / "0001-symlink.sh").symlink_to(sym_target)
    r_sym = subprocess.run(
        [
            str(migrate_bin),
            "--migrations-dir",
            str(sym_mig),
            "--state-dir",
            str(sec_dir / "state-sym"),
            "--lock-file",
            str(sec_dir / "sym.lock"),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_sym.returncode == 0:
        raise AssertionError("quack-os-migrate accepted symlink migration 0001-symlink.sh")

    # 2d. Stdin isolation: cat >/dev/null in 0001 must not hang or block 0002.
    stdin_mig = sec_dir / "mig-stdin"
    stdin_mig.mkdir(parents=True, exist_ok=True)
    stdin_log = sec_dir / "stdin.log"
    (stdin_mig / "0001-read-stdin.sh").write_text(
        f"cat >/dev/null\nprintf '0001\\n' >> {shlex.quote(str(stdin_log))}\n",
        encoding="utf-8",
    )
    (stdin_mig / "0002-after.sh").write_text(
        f"printf '0002\\n' >> {shlex.quote(str(stdin_log))}\n",
        encoding="utf-8",
    )
    r_fd, w_fd = os.pipe()
    try:
        os.write(w_fd, b"parent-stdin-payload-must-not-hang\n")
        r_stdin = subprocess.run(
            [
                str(migrate_bin),
                "--migrations-dir",
                str(stdin_mig),
                "--state-dir",
                str(sec_dir / "state-stdin"),
                "--lock-file",
                str(sec_dir / "stdin.lock"),
            ],
            stdin=r_fd,
            capture_output=True,
            text=True,
            timeout=3.0,
            check=False,
        )
    finally:
        os.close(r_fd)
        os.close(w_fd)
    if r_stdin.returncode != 0:
        raise AssertionError(f"stdin isolation migration failed ({r_stdin.returncode}): {r_stdin.stderr}")
    if stdin_log.read_text(encoding="utf-8").splitlines() != ["0001", "0002"]:
        raise AssertionError(f"stdin isolation execution order mismatch: {stdin_log.read_text()!r}")

    # 3. Root EUID == 0 ignores QUACK_FETCH_ROOT (when unshare userns works on host).
    unshare_note = "unshare=unavailable"
    if shutil.which("unshare"):
        probe = subprocess.run(
            ["unshare", "--user", "--map-root-user", "true"],
            capture_output=True,
            check=False,
        )
        if probe.returncode == 0:
            bogus_root = sec_dir / "bogus-fetch-root"
            (bogus_root / "etc").mkdir(parents=True, exist_ok=True)
            (bogus_root / "etc" / "os-release").write_text(
                'PRETTY_NAME="SPOOFED_ROOT"\n',
                encoding="utf-8",
            )
            env_root = os.environ.copy()
            env_root["QUACK_FETCH_ROOT"] = str(bogus_root)
            r_root = subprocess.run(
                ["unshare", "--user", "--map-root-user", str(quackfetch_bin), "--no-color"],
                env=env_root,
                capture_output=True,
                text=True,
                check=False,
            )
            if r_root.returncode != 0:
                raise AssertionError(
                    f"unshare root quackfetch failed ({r_root.returncode}): {r_root.stderr}"
                )
            if "SPOOFED_ROOT" in r_root.stdout:
                raise AssertionError("EUID == 0 honored QUACK_FETCH_ROOT (SPOOFED_ROOT leaked)")
            unshare_note = "unshare-euid0=ok"

    return (
        f"replay {len(real_migrations)} migrations + idempotent ({len(calls_after_1)} calls), "
        f"flock/badname/symlink/stdin-iso ok, {unshare_note}"
    )


def check_static_shell_and_privilege_guards(tmp: Path) -> str:
    # 1. Pure-Python scan across os/ and packaging/quack-* for unquoted heredocs
    #    expanding $HOME, $TMPDIR, or $XDG_ while targeting system directories.
    scan_files: list[Path] = []
    for p in sorted((REPO_ROOT / "os").rglob("*")):
        if p.is_file():
            scan_files.append(p)
    for p in sorted((REPO_ROOT / "packaging").glob("quack-*")):
        if p.is_file():
            scan_files.append(p)

    heredoc_re = re.compile(
        r"(?<!<)<<(-?)\s*(?:(['\"])([A-Za-z0-9_-]+)\2|\\([A-Za-z0-9_-]+)|([A-Za-z0-9_-]+))"
    )
    sys_target_re = re.compile(r"(?:/etc|/usr|/opt|/boot|/var/lib)(?:/|\s|\"|'|$)")
    user_var_re = re.compile(r"\$\{?(?:HOME|TMPDIR|XDG_[A-Za-z0-9_]*)\b")

    violations: list[str] = []
    shell_scripts: list[Path] = []

    for fpath in scan_files:
        raw = fpath.read_bytes()
        if b"\x00" in raw:
            continue
        text = raw.decode("utf-8", errors="replace")
        lines = text.splitlines()
        first_line = lines[0] if lines else ""
        if (
            fpath.suffix == ".sh"
            or fpath.parent.name == "migrations"
            or first_line.startswith("#!/bin/sh")
            or first_line.startswith("#!/bin/bash")
            or first_line.startswith("#!/usr/bin/env bash")
        ):
            shell_scripts.append(fpath)

        in_heredoc = False
        delim = ""
        strip_tabs = False
        quoted = False
        target_dangerous = False
        start_line = 0
        body_lines: list[str] = []

        for lineno, line in enumerate(lines, start=1):
            if not in_heredoc:
                m = heredoc_re.search(line)
                if m:
                    strip_tabs = m.group(1) == "-"
                    if m.group(3) is not None:
                        quoted = True
                        delim = m.group(3)
                    elif m.group(4) is not None:
                        quoted = True
                        delim = m.group(4)
                    else:
                        quoted = False
                        delim = m.group(5)
                    target_dangerous = bool(sys_target_re.search(line))
                    in_heredoc = True
                    start_line = lineno
                    body_lines = []
            else:
                cmp_line = line.lstrip("\t") if strip_tabs else line
                if cmp_line == delim:
                    if not quoted and target_dangerous:
                        body = "\n".join(body_lines)
                        if user_var_re.search(body):
                            rel = fpath.relative_to(REPO_ROOT)
                            violations.append(f"{rel}:{start_line}")
                    in_heredoc = False
                else:
                    body_lines.append(line)

    if violations:
        raise AssertionError(
            "unsafe unquoted heredoc(s) expanding $HOME/$TMPDIR/$XDG_ to system path: "
            + ", ".join(violations)
        )

    # 2. Assert exact board-overlay divergence between thinksmart-view and qemu-virt.
    build_script = REPO_ROOT / "os" / "build-quackos.sh"
    ts_root = tmp / "board-check-thinksmart"
    qv_root = tmp / "board-check-qemu"
    for board, root_dir in (("thinksmart-view", ts_root), ("qemu-virt", qv_root)):
        watcher = root_dir / "etc/systemd/system/multi-user.target.wants/quack-splash-sync.path"
        watcher.parent.mkdir(parents=True)
        watcher.symlink_to("../quack-splash-sync.path")
        rb = subprocess.run(
            ["bash", str(build_script), "--board", board, "--rootfs", str(root_dir), "--skip-splash"],
            capture_output=True,
            text=True,
            check=False,
        )
        if rb.returncode != 0:
            raise AssertionError(f"build-quackos.sh --board {board} failed: {rb.stderr or rb.stdout}")

        assert not watcher.is_symlink(), "overlay enabled raw splash watcher"

    # Also verify relative --rootfs path canonicalization in build-quackos.sh (with 0010 guard active).
    rel_name = "board-check-qemu-rel"
    qv_rel = tmp / rel_name
    rel_watcher = qv_rel / "etc/systemd/system/multi-user.target.wants/quack-splash-sync.path"
    rel_watcher.parent.mkdir(parents=True)
    rel_watcher.symlink_to("../quack-splash-sync.path")
    rb_rel = subprocess.run(
        ["bash", str(build_script), "--board", "qemu-virt", "--rootfs", rel_name, "--skip-splash"],
        cwd=str(tmp),
        env=dict(os.environ, CDPATH=f".:{tmp}"),
        capture_output=True,
        text=True,
        check=False,
    )
    if rb_rel.returncode != 0:
        raise AssertionError(
            f"build-quackos.sh --board qemu-virt with relative --rootfs failed: {rb_rel.stderr or rb_rel.stdout}"
        )
    assert not rel_watcher.is_symlink(), "relative --rootfs build must disable raw splash watcher via 0010"

    qcom_rel = Path("etc/systemd/system.conf.d/60-quack-qcom-watchdog.conf")
    fw_rel = Path("etc/systemd/system/quack-fw-loader.service")
    if not (ts_root / qcom_rel).is_file() or not (ts_root / fw_rel).is_file():
        raise AssertionError("thinksmart-view overlay missing qcom-watchdog or quack-fw-loader.service")
    if (qv_root / qcom_rel).exists() or (qv_root / fw_rel).exists():
        raise AssertionError("qemu-virt overlay must not include thinksmart-view qcom/fw-loader files")

    # 3. Run shellcheck if installed on PATH.
    sc_bin = shutil.which("shellcheck")
    if sc_bin:
        for script in shell_scripts:
            sc_cmd = [sc_bin]
            if script.parent.name == "migrations":
                sc_cmd.extend(["-s", "bash"])
            sc_cmd.append(str(script))
            rsc = subprocess.run(sc_cmd, capture_output=True, text=True, check=False)
            if rsc.returncode != 0:
                raise AssertionError(
                    f"shellcheck failed for {script.relative_to(REPO_ROOT)}:\n{rsc.stdout or rsc.stderr}"
                )
        sc_note = f"shellcheck=ok ({len(shell_scripts)} scripts)"
    else:
        sc_note = "shellcheck=absent"

    return (
        f"heredoc scan clean ({len(scan_files)} files), "
        f"thinksmart-view vs qemu-virt divergence ok, {sc_note}"
    )


def check_hardware_sysfs_failure_matrix(tmp: Path) -> str:
    splash_helper = REPO_ROOT / "packaging" / "quack-boot-splash"
    boot_dir = tmp / "boot"
    fb0_only_dir = tmp / "boot-fb0-only"

    want_landscape = gzip.decompress((boot_dir / "fb0-landscape.bgrx.gz").read_bytes())
    want_portrait = gzip.decompress((boot_dir / "fb0-portrait.bgrx.gz").read_bytes())
    want_qemu_fb0 = gzip.decompress((fb0_only_dir / "fb0-landscape.bgrx.gz").read_bytes())
    assert len(want_qemu_fb0) == 1280 * 800 * 4 == 4_096_000

    matrix_dir = tmp / "hw-matrix"
    fast_bin = matrix_dir / "fast-bin"
    fast_bin.mkdir(parents=True, exist_ok=True)
    # Stub sleep so missing/non-writable fb0 50x wait finishes in milliseconds instead of 5 s.
    sleep_stub = fast_bin / "sleep"
    sleep_stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    sleep_stub.chmod(0o755)

    def run_helper(
        iio_dir: Path,
        fb_dev: Path,
        state_file: Path,
        use_boot_dir: Path = boot_dir,
        fast_sleep: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env.update(
            {
                "QUACK_BOOT_DIR": str(use_boot_dir),
                "QUACK_IIO_DIR": str(iio_dir),
                "QUACK_FB_DEV": str(fb_dev),
                "QUACK_ORIENT_STATE": str(state_file),
            }
        )
        if fast_sleep:
            env["PATH"] = f"{fast_bin}:{env.get('PATH', '')}"
        return subprocess.run(
            ["/bin/sh", str(splash_helper)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    # 1. Missing /dev/fb0 exits cleanly (0) without creating device node.
    empty_iio = matrix_dir / "iio-empty"
    empty_iio.mkdir(parents=True, exist_ok=True)
    missing_fb0 = matrix_dir / "missing-fb0"
    state_file = matrix_dir / "last-orientation"
    r_missing = run_helper(empty_iio, missing_fb0, state_file, fast_sleep=True)
    if r_missing.returncode != 0 or missing_fb0.exists():
        raise AssertionError(
            f"missing fb0 did not exit 0 cleanly: rc={r_missing.returncode} stderr={r_missing.stderr!r}"
        )

    # 2. Non-writable /dev/fb0 exits cleanly (0) without modifying file.
    ro_fb0 = matrix_dir / "ro-fb0"
    ro_fb0.write_bytes(b"")
    ro_fb0.chmod(0o444)
    try:
        r_ro = run_helper(empty_iio, ro_fb0, state_file, fast_sleep=True)
        if r_ro.returncode != 0 or ro_fb0.read_bytes() != b"":
            raise AssertionError(
                f"non-writable fb0 failed: rc={r_ro.returncode} bytes={len(ro_fb0.read_bytes())}"
            )
    finally:
        ro_fb0.chmod(0o644)

    # 3. Malformed IIO sysfs (in_accel_x_raw="notanumber") fails closed before touching fb0.
    bad_iio = matrix_dir / "iio-malformed"
    bad_dev = bad_iio / "iio:device0"
    bad_dev.mkdir(parents=True, exist_ok=True)
    (bad_dev / "in_accel_x_raw").write_text("notanumber\n", encoding="utf-8")
    (bad_dev / "in_accel_y_raw").write_text("0\n", encoding="utf-8")
    fb0 = matrix_dir / "fb0"
    fb0.write_bytes(b"")
    r_bad_iio = run_helper(bad_iio, fb0, state_file)
    if r_bad_iio.returncode == 0 or fb0.read_bytes() != b"":
        raise AssertionError(
            f"malformed IIO expected non-zero fail-closed with empty fb0, "
            f"got rc={r_bad_iio.returncode}, fb0_bytes={len(fb0.read_bytes())}"
        )

    # 4. Empty QUACK_IIO_DIR falls back to saved state file (portrait) and default (landscape).
    fb0.write_bytes(b"")
    state_file.write_text("portrait\n", encoding="utf-8")
    r_empty_port = run_helper(empty_iio, fb0, state_file)
    if r_empty_port.returncode != 0 or fb0.read_bytes() != want_portrait:
        raise AssertionError("empty QUACK_IIO_DIR did not fall back to portrait state file")

    fb0.write_bytes(b"")
    state_file.unlink(missing_ok=True)
    r_empty_def = run_helper(empty_iio, fb0, state_file)
    if r_empty_def.returncode != 0 or fb0.read_bytes() != want_landscape:
        raise AssertionError("empty QUACK_IIO_DIR without state did not default to landscape")

    # 5. qemu-virt 1280x800 fb0-only payload delivery (exact 4,096,000-byte match).
    fb0.write_bytes(b"")
    r_qemu = run_helper(empty_iio, fb0, state_file, use_boot_dir=fb0_only_dir)
    got_qemu = fb0.read_bytes()
    if r_qemu.returncode != 0 or len(got_qemu) != 4_096_000 or got_qemu != want_qemu_fb0:
        raise AssertionError(
            f"qemu-virt 1280x800 fb0-only delivery mismatch: rc={r_qemu.returncode}, len={len(got_qemu)}"
        )

    return "missing/ro fb0 exit 0, malformed IIO fail-closed, empty IIO fallback, qemu-virt 4,096,000 B ok"


def check_turbo_os_stack(tmp: Path) -> str:
    perf_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-perf-tune"
    wifi_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-wifi-tune"
    bench_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-bench"
    for tool_bin in (perf_bin, wifi_bin, bench_bin):
        if not tool_bin.is_file() or not os.access(tool_bin, os.X_OK):
            raise AssertionError(f"missing executable turbo helper: {tool_bin}")

    turbo_dir = tmp / "turbo-stack"

    # 1. quack-perf-tune against synthetic sysfs tree
    perf_root = turbo_dir / "perf-root"
    (perf_root / "etc").mkdir(parents=True, exist_ok=True)
    (perf_root / "etc" / "quack-board.env").write_text(
        "CPU_TURBO_UP_US=500\nCPU_TURBO_DOWN_US=20000\nGPU_DEVFREQ_POLL_MS=10\nWIFI_POWERSAVE=off\n",
        encoding="utf-8",
    )
    pol0_sched = perf_root / "sys" / "devices" / "system" / "cpu" / "cpufreq" / "policy0" / "schedutil"
    pol1_sched = perf_root / "sys" / "devices" / "system" / "cpu" / "cpufreq" / "policy1" / "schedutil"
    gpu_df = perf_root / "sys" / "class" / "devfreq" / "1c00000.gpu"
    pol0_sched.mkdir(parents=True, exist_ok=True)
    pol1_sched.mkdir(parents=True, exist_ok=True)
    gpu_df.mkdir(parents=True, exist_ok=True)
    (pol0_sched / "up_rate_limit_us").write_text("99999\n", encoding="utf-8")
    (pol0_sched / "down_rate_limit_us").write_text("99999\n", encoding="utf-8")
    (pol1_sched / "rate_limit_us").write_text("99999\n", encoding="utf-8")
    (gpu_df / "polling_interval").write_text("50\n", encoding="utf-8")

    perf_env = dict(os.environ, QUACK_PERF_ROOT=str(perf_root))
    r_perf = subprocess.run([str(perf_bin)], env=perf_env, capture_output=True, text=True, check=False)
    if r_perf.returncode != 0:
        raise AssertionError(f"quack-perf-tune failed ({r_perf.returncode}): {r_perf.stderr}")
    if (pol0_sched / "up_rate_limit_us").read_text(encoding="utf-8").strip() != "500":
        raise AssertionError("policy0 up_rate_limit_us != 500")
    if (pol0_sched / "down_rate_limit_us").read_text(encoding="utf-8").strip() != "20000":
        raise AssertionError("policy0 down_rate_limit_us != 20000")
    if (pol1_sched / "rate_limit_us").read_text(encoding="utf-8").strip() != "500":
        raise AssertionError("policy1 rate_limit_us != 500")
    if (gpu_df / "polling_interval").read_text(encoding="utf-8").strip() != "10":
        raise AssertionError("1c00000.gpu polling_interval != 10")

    # 2. quack-wifi-tune --dry-run against synthetic wlan + zone.tab + mains/battery
    wifi_root = turbo_dir / "wifi-root"
    (wifi_root / "sys" / "class" / "net" / "wlan99probe" / "wireless").mkdir(parents=True, exist_ok=True)
    (wifi_root / "usr" / "share" / "zoneinfo").mkdir(parents=True, exist_ok=True)
    (wifi_root / "usr" / "share" / "zoneinfo" / "zone.tab").write_text(
        "#code\tcoords\tTZ\n"
        "IL\t+3146+03514\tAsia/Jerusalem\n"
        "US\t+404251-0740023\tAmerica/New_York\n",
        encoding="utf-8",
    )
    (wifi_root / "etc").mkdir(parents=True, exist_ok=True)
    (wifi_root / "etc" / "localtime").symlink_to("/usr/share/zoneinfo/Asia/Jerusalem")

    wifi_env = dict(os.environ, QUACK_WIFI_ROOT=str(wifi_root))
    r_wifi_wall = subprocess.run(
        [str(wifi_bin), "--dry-run", "auto"],
        env=wifi_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_wifi_wall.returncode != 0:
        raise AssertionError(f"quack-wifi-tune wall failed ({r_wifi_wall.returncode}): {r_wifi_wall.stderr}")
    if "iw dev wlan99probe set power_save off" not in r_wifi_wall.stdout:
        raise AssertionError(f"expected power_save off on wall-powered root: {r_wifi_wall.stdout}")
    if "iw reg set IL (tz=Asia/Jerusalem)" not in r_wifi_wall.stdout:
        raise AssertionError(f"expected IL regdom from Asia/Jerusalem: {r_wifi_wall.stdout}")

    # Battery-only (Mains offline) + America/New_York -> power_save on + US
    ps_bat = wifi_root / "sys" / "class" / "power_supply" / "bat0"
    ps_ac = wifi_root / "sys" / "class" / "power_supply" / "ac"
    ps_bat.mkdir(parents=True, exist_ok=True)
    ps_ac.mkdir(parents=True, exist_ok=True)
    (ps_bat / "type").write_text("Battery\n", encoding="utf-8")
    (ps_ac / "type").write_text("Mains\n", encoding="utf-8")
    (ps_ac / "online").write_text("0\n", encoding="utf-8")
    (wifi_root / "etc" / "localtime").unlink()
    (wifi_root / "etc" / "localtime").symlink_to("/usr/share/zoneinfo/America/New_York")

    r_wifi_bat = subprocess.run(
        [str(wifi_bin), "--dry-run", "auto"],
        env=wifi_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if r_wifi_bat.returncode != 0:
        raise AssertionError(f"quack-wifi-tune battery failed ({r_wifi_bat.returncode}): {r_wifi_bat.stderr}")
    if "iw dev wlan99probe set power_save on" not in r_wifi_bat.stdout:
        raise AssertionError(f"expected power_save on for battery-only: {r_wifi_bat.stdout}")
    if "iw reg set US (tz=America/New_York)" not in r_wifi_bat.stdout:
        raise AssertionError(f"expected US regdom from America/New_York: {r_wifi_bat.stdout}")

    # Mains back online -> power_save off
    (ps_ac / "online").write_text("1\n", encoding="utf-8")
    r_wifi_ac = subprocess.run(
        [str(wifi_bin), "--dry-run", "auto"],
        env=wifi_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if "iw dev wlan99probe set power_save off" not in r_wifi_ac.stdout:
        raise AssertionError(f"expected power_save off when mains online: {r_wifi_ac.stdout}")

    # 3. quack-bench --json against synthetic rootfs
    bench_root = turbo_dir / "bench-root"
    for sub in (
        "etc",
        "proc/sys/kernel",
        "proc/sys/net/ipv4",
        "sys/devices/system/cpu/cpufreq/policy0/schedutil",
        "sys/class/devfreq/1c00000.gpu",
        "sys/block/mmcblk0/queue",
        "sys/block/zram0",
        "sys/class/net/wlan0/wireless",
        "run/quack-bench",
        "var/cache/quack/mesa_shader_cache",
    ):
        (bench_root / sub).mkdir(parents=True, exist_ok=True)
    (bench_root / "etc" / "quack-board").write_text("thinksmart-view\n", encoding="utf-8")
    (bench_root / "proc" / "sys" / "kernel" / "osrelease").write_text("6.12.0-quack-arm64\n", encoding="utf-8")
    (bench_root / "proc" / "sys" / "kernel" / "sched_autogroup_enabled").write_text("0\n", encoding="utf-8")
    (bench_root / "proc" / "sys" / "net" / "ipv4" / "tcp_congestion_control").write_text("bbr\n", encoding="utf-8")
    (bench_root / "proc" / "sys" / "net" / "ipv4" / "tcp_fastopen").write_text("3\n", encoding="utf-8")
    (bench_root / "proc" / "sys" / "net" / "ipv4" / "tcp_slow_start_after_idle").write_text("0\n", encoding="utf-8")
    (bench_root / "proc" / "mounts").write_text("/dev/mmcblk0p1 / ext4 rw,noatime,commit=60 0 0\n", encoding="utf-8")
    (bench_root / "proc" / "swaps").write_text(
        "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0\tpartition\t524284\t0\t100\n",
        encoding="utf-8",
    )
    (bench_root / "sys" / "devices" / "system" / "cpu" / "cpufreq" / "policy0" / "scaling_governor").write_text(
        "schedutil\n", encoding="utf-8"
    )
    (bench_root / "sys" / "devices" / "system" / "cpu" / "cpufreq" / "policy0" / "schedutil" / "up_rate_limit_us").write_text(
        "500\n", encoding="utf-8"
    )
    (bench_root / "sys" / "class" / "devfreq" / "1c00000.gpu" / "governor").write_text(
        "msm-adreno-tz\n", encoding="utf-8"
    )
    (bench_root / "sys" / "class" / "devfreq" / "1c00000.gpu" / "polling_interval").write_text(
        "10\n", encoding="utf-8"
    )
    (bench_root / "sys" / "block" / "mmcblk0" / "queue" / "scheduler").write_text(
        "none mq-deadline [kyber]\n", encoding="utf-8"
    )
    (bench_root / "sys" / "block" / "zram0" / "comp_algorithm").write_text("[lzo-rle] zstd lz4\n", encoding="utf-8")
    (bench_root / "sys" / "block" / "zram0" / "disksize").write_text("536870912\n", encoding="utf-8")
    (bench_root / "run" / "quack-wifi-powersave").write_text("off\n", encoding="utf-8")
    (bench_root / "run" / "quack-bench" / "quack.nice").write_text("-10\n", encoding="utf-8")
    (bench_root / "run" / "quack-bench" / "quack.oom_score_adj").write_text("-900\n", encoding="utf-8")
    (bench_root / "run" / "quack-bench" / "quack.rss_kib").write_text("65536\n", encoding="utf-8")
    (bench_root / "run" / "quack-bench" / "boot_userspace_s").write_text("2.41\n", encoding="utf-8")
    (bench_root / "var" / "cache" / "quack" / "mesa_shader_cache" / "a.bin").write_bytes(b"1")
    (bench_root / "var" / "cache" / "quack" / "mesa_shader_cache" / "b.bin").write_bytes(b"2")

    bench_env = dict(os.environ, QUACK_BENCH_ROOT=str(bench_root))
    r_bench = subprocess.run([str(bench_bin), "--json"], env=bench_env, capture_output=True, text=True, check=False)
    if r_bench.returncode != 0:
        raise AssertionError(f"quack-bench --json failed ({r_bench.returncode}): {r_bench.stderr}")
    try:
        bdata = json.loads(r_bench.stdout)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"quack-bench --json emitted invalid JSON: {exc}\n{r_bench.stdout!r}") from exc

    expected_bench = {
        "board": "thinksmart-view",
        "kernel": "6.12.0-quack-arm64",
        "cpu_governor": "schedutil",
        "schedutil_up_us": "500",
        "gpu_devfreq": "msm-adreno-tz (10ms)",
        "io_scheduler": "kyber",
        "rootfs_noatime": "yes",
        "zram": "lzo-rle (512 MiB)",
        "wifi_powersave": "off",
        "tcp_cc": "bbr",
        "tcp_fastopen": "3",
        "tcp_slow_start_after_idle": "0",
        "sched_autogroup": "0",
        "quack_nice": "-10",
        "quack_oom_adj": "-900",
        "quack_rss_mib": "64",
        "mesa_shader_cache_files": 2,
        "boot_userspace_s": "2.41",
    }
    if bdata != expected_bench:
        raise AssertionError(f"quack-bench --json mismatch:\ngot={bdata}\nwant={expected_bench}")

    # 4. EUID == 0 root-safety proof for all three turbo helpers
    unshare_note = "unshare=unavailable"
    if shutil.which("unshare"):
        probe = subprocess.run(["unshare", "--user", "--map-root-user", "true"], capture_output=True, check=False)
        if probe.returncode == 0:
            bogus_perf = turbo_dir / "bogus-perf"
            bogus_pol = bogus_perf / "sys" / "devices" / "system" / "cpu" / "cpufreq" / "policy0" / "schedutil"
            bogus_pol.mkdir(parents=True, exist_ok=True)
            (bogus_pol / "up_rate_limit_us").write_text("99999\n", encoding="utf-8")
            r_perf_root = subprocess.run(
                ["unshare", "--user", "--map-root-user", str(perf_bin), "--dry-run"],
                env=dict(os.environ, QUACK_PERF_ROOT=str(bogus_perf)),
                capture_output=True,
                text=True,
                check=False,
            )
            if r_perf_root.returncode != 0:
                raise AssertionError(f"unshare root quack-perf-tune failed: {r_perf_root.stderr}")
            if str(bogus_perf) in r_perf_root.stdout:
                raise AssertionError("EUID == 0 honored QUACK_PERF_ROOT")

            r_wifi_root = subprocess.run(
                ["unshare", "--user", "--map-root-user", str(wifi_bin), "--dry-run", "auto"],
                env=wifi_env,
                capture_output=True,
                text=True,
                check=False,
            )
            if r_wifi_root.returncode != 0:
                raise AssertionError(f"unshare root quack-wifi-tune failed: {r_wifi_root.stderr}")
            if "wlan99probe" in r_wifi_root.stdout:
                raise AssertionError("EUID == 0 honored QUACK_WIFI_ROOT")

            bogus_bench = turbo_dir / "bogus-bench"
            (bogus_bench / "etc").mkdir(parents=True, exist_ok=True)
            (bogus_bench / "etc" / "quack-board").write_text("SPOOFED_BENCH_BOARD\n", encoding="utf-8")
            r_bench_root = subprocess.run(
                ["unshare", "--user", "--map-root-user", str(bench_bin), "--json"],
                env=dict(os.environ, QUACK_BENCH_ROOT=str(bogus_bench)),
                capture_output=True,
                text=True,
                check=False,
            )
            if r_bench_root.returncode != 0:
                raise AssertionError(f"unshare root quack-bench failed: {r_bench_root.stderr}")
            if "SPOOFED_BENCH_BOARD" in r_bench_root.stdout:
                raise AssertionError("EUID == 0 honored QUACK_BENCH_ROOT")
            unshare_note = "unshare-euid0=ok"

    return f"quack-perf-tune (500/20000/10), quack-wifi-tune (IL/US + ac/bat), quack-bench (18 keys), {unshare_note}"


def find_native_boot_splash() -> Path | None:
    env_bin = os.environ.get("QUACK_BOOT_SPLASH_BIN")
    candidates: list[Path] = []
    if env_bin:
        candidates.append(Path(env_bin))
    candidates.extend(
        [
            REPO_ROOT / "target" / "release" / "quack-boot-splash",
            REPO_ROOT / "target" / "debug" / "quack-boot-splash",
            Path("/tmp/quack-target-splash/release/quack-boot-splash"),
            Path("/tmp/quack-target-splash/debug/quack-boot-splash"),
            Path.home() / ".cache" / "quack-target" / "release" / "quack-boot-splash",
            Path.home() / ".cache" / "quack-target" / "debug" / "quack-boot-splash",
        ]
    )
    for bin_path in candidates:
        if bin_path.is_file() and os.access(bin_path, os.X_OK):
            return bin_path
    return None


def check_wave2_boot_defer_and_splash(tmp: Path) -> str:
    defer_conf = REPO_ROOT / "os" / "common" / "systemd" / "defer-boot.conf"
    iwd_conf = REPO_ROOT / "os" / "common" / "network" / "iwd-main.conf"
    net_conf = REPO_ROOT / "os" / "common" / "network" / "20-quack-wireless.network"
    mig_0008 = REPO_ROOT / "os" / "migrations" / "0008-defer-non-ui-boot-units.sh"

    for req in (defer_conf, iwd_conf, net_conf, mig_0008):
        if not req.is_file():
            raise AssertionError(f"missing Wave 2 asset: {req}")

    # 1. Verify defer-boot.conf INI directives
    cp_defer = configparser.ConfigParser(interpolation=None)
    cp_defer.optionxform = str
    cp_defer.read(defer_conf, encoding="utf-8")
    if cp_defer.get("Unit", "After") != "quack.service":
        raise AssertionError("defer-boot.conf Unit.After != quack.service")
    if cp_defer.get("Service", "Nice") != "10":
        raise AssertionError("defer-boot.conf Service.Nice != 10")
    if cp_defer.get("Service", "IOSchedulingClass") != "idle":
        raise AssertionError("defer-boot.conf Service.IOSchedulingClass != idle")

    # 2. Verify Omarchy lean iwd + systemd-networkd profile
    cp_iwd = configparser.ConfigParser(interpolation=None)
    cp_iwd.optionxform = str
    cp_iwd.read(iwd_conf, encoding="utf-8")
    if cp_iwd.get("General", "EnableNetworkConfiguration") != "false":
        raise AssertionError("iwd-main.conf General.EnableNetworkConfiguration != false")
    if cp_iwd.get("Scan", "DisablePeriodicScan") != "false":
        raise AssertionError("iwd-main.conf Scan.DisablePeriodicScan != false")
    if cp_iwd.get("Network", "NameResolvingService") != "systemd":
        raise AssertionError("iwd-main.conf Network.NameResolvingService != systemd")

    cp_net = configparser.ConfigParser(interpolation=None)
    cp_net.optionxform = str
    cp_net.read(net_conf, encoding="utf-8")
    if cp_net.get("Match", "Name") != "wl*":
        raise AssertionError("20-quack-wireless.network Match.Name != wl*")
    if cp_net.get("Network", "DHCP") != "yes":
        raise AssertionError("20-quack-wireless.network Network.DHCP != yes")
    if cp_net.get("Network", "MulticastDNS") != "no":
        raise AssertionError("20-quack-wireless.network Network.MulticastDNS != no")
    if cp_net.get("Network", "LLMNR") != "no":
        raise AssertionError("20-quack-wireless.network Network.LLMNR != no")
    if cp_net.get("DHCPv4", "RouteMetric") != "600":
        raise AssertionError("20-quack-wireless.network DHCPv4.RouteMetric != 600")

    # 3. Verify 0008 migration contract (0644, no shebang, bash -n, EUID guard, idempotency)
    if (mig_0008.stat().st_mode & 0o111) != 0:
        raise AssertionError("0008-defer-non-ui-boot-units.sh must have mode 0644 (non-executable)")
    mig_text = mig_0008.read_text(encoding="utf-8")
    if mig_text.startswith("#!"):
        raise AssertionError("0008-defer-non-ui-boot-units.sh must not have a shebang")
    if "EUID" not in mig_text or "unset QUACK_TARGET_ROOT" not in mig_text:
        raise AssertionError("0008-defer-non-ui-boot-units.sh missing EUID == 0 root guard")

    r_syntax = subprocess.run(["bash", "-n", str(mig_0008)], capture_output=True, text=True, check=False)
    if r_syntax.returncode != 0:
        raise AssertionError(f"bash -n 0008 failed: {r_syntax.stderr}")

    mig_root = tmp / "wave2-mig-root"
    (mig_root / "usr" / "share" / "quack" / "os").mkdir(parents=True, exist_ok=True)
    shutil.copy2(defer_conf, mig_root / "usr" / "share" / "quack" / "os" / "defer-boot.conf")
    mig_env = dict(os.environ, QUACK_TARGET_ROOT=str(mig_root))

    for run_idx in (1, 2):
        r_mig = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", f"source {shlex.quote(str(mig_0008))}"],
            env=mig_env,
            capture_output=True,
            text=True,
            check=False,
        )
        if r_mig.returncode != 0:
            raise AssertionError(f"0008 migration run #{run_idx} failed ({r_mig.returncode}): {r_mig.stderr}")

    want_defer_bytes = defer_conf.read_bytes()
    for unit in ("btproxy", "mediamtx", "quack-camera-gate"):
        dropin = mig_root / "etc" / "systemd" / "system" / f"{unit}.service.d" / "10-quack-defer.conf"
        if not dropin.is_file():
            raise AssertionError(f"0008 did not install {dropin}")
        if dropin.read_bytes() != want_defer_bytes:
            raise AssertionError(f"0008 drop-in content mismatch for {unit}")

    # 4. Benchmark & verify native Rust quack-boot-splash binary when compiled
    splash_bin = find_native_boot_splash()
    if splash_bin is None:
        return "defer-boot + iwd/networkd + 0008 idempotent ok (native quack-boot-splash binary absent)"

    boot_dir = tmp / "boot"
    want_landscape = gzip.decompress((boot_dir / "fb0-landscape.bgrx.gz").read_bytes())
    want_portrait = gzip.decompress((boot_dir / "fb0-portrait.bgrx.gz").read_bytes())
    assert len(want_landscape) == FB0_BYTES and len(want_portrait) == FB0_BYTES

    sim_dir = tmp / "wave2-native-splash"
    iio_dir = sim_dir / "iio"
    (iio_dir / "iio:device0").mkdir(parents=True, exist_ok=True)
    dev1 = iio_dir / "iio:device1"
    dev1.mkdir(parents=True, exist_ok=True)
    fb_dev = sim_dir / "fb0"
    state_file = sim_dir / "last-orientation"
    blink_file = sim_dir / "cursor_blink"

    def run_native(accel: tuple[str, str], saved: str | None, fb_path: Path = fb_dev) -> tuple[subprocess.CompletedProcess[str], float]:
        (dev1 / "in_accel_x_raw").write_text(f"{accel[0]}\n", encoding="utf-8")
        (dev1 / "in_accel_y_raw").write_text(f"{accel[1]}\n", encoding="utf-8")
        if saved is None:
            state_file.unlink(missing_ok=True)
        else:
            state_file.write_text(f"{saved}\n", encoding="utf-8")
        env = dict(
            os.environ,
            QUACK_BOOT_DIR=str(boot_dir),
            QUACK_IIO_DIR=str(iio_dir),
            QUACK_FB_DEV=str(fb_path),
            QUACK_ORIENT_STATE=str(state_file),
            QUACK_FBCON_BLINK=str(blink_file),
            QUACK_FB_POLL_MS="0",
        )
        t_start = time.perf_counter()
        proc = subprocess.run([str(splash_bin)], env=env, capture_output=True, text=True, check=False)
        return proc, (time.perf_counter() - t_start) * 1000.0

    # Portrait live override + cursor_blink zeroed + timing benchmark
    fb_dev.write_bytes(b"")
    blink_file.write_text("1\n", encoding="utf-8")
    r_port, port_ms = run_native(("0", "-480"), "landscape")
    if r_port.returncode != 0 or fb_dev.read_bytes() != want_portrait:
        raise AssertionError(f"native quack-boot-splash portrait mismatch: rc={r_port.returncode} err={r_port.stderr!r}")
    if blink_file.read_text(encoding="utf-8") != "0":
        raise AssertionError("native quack-boot-splash did not clear cursor_blink")

    # Landscape live + timing benchmark
    fb_dev.write_bytes(b"")
    r_land, land_ms = run_native(("478", "-7"), "portrait")
    if r_land.returncode != 0 or fb_dev.read_bytes() != want_landscape:
        raise AssertionError(f"native quack-boot-splash landscape mismatch: rc={r_land.returncode}")

    # Flat fallback -> saved portrait, else landscape
    fb_dev.write_bytes(b"")
    r_flat_p, _ = run_native(("10", "-12"), "portrait")
    if r_flat_p.returncode != 0 or fb_dev.read_bytes() != want_portrait:
        raise AssertionError("native quack-boot-splash flat fallback did not use saved portrait")

    fb_dev.write_bytes(b"")
    r_flat_d, _ = run_native(("10", "-12"), None)
    if r_flat_d.returncode != 0 or fb_dev.read_bytes() != want_landscape:
        raise AssertionError("native quack-boot-splash flat fallback without state did not default to landscape")

    # Malformed IIO fails closed without touching fb0
    fb_dev.write_bytes(b"SENTINEL_UNTOUCHED")
    r_bad, _ = run_native(("notanumber", "0"), None)
    if r_bad.returncode == 0 or fb_dev.read_bytes() != b"SENTINEL_UNTOUCHED":
        raise AssertionError(f"native quack-boot-splash malformed IIO did not fail closed: rc={r_bad.returncode}")

    # Missing fb0 exits 0 cleanly without creating node
    missing_fb = sim_dir / "missing-fb0"
    r_miss, _ = run_native(("0", "-480"), None, fb_path=missing_fb)
    if r_miss.returncode != 0 or missing_fb.exists():
        raise AssertionError("native quack-boot-splash missing fb0 failed or created file")

    # Read-only fb0 exits 0 cleanly without modifying content
    ro_fb = sim_dir / "ro-fb0"
    ro_fb.write_bytes(b"RO_SENTINEL")
    ro_fb.chmod(0o444)
    try:
        r_ro, _ = run_native(("0", "-480"), None, fb_path=ro_fb)
        if r_ro.returncode != 0 or ro_fb.read_bytes() != b"RO_SENTINEL":
            raise AssertionError(
                f"native quack-boot-splash read-only fb0 failed: rc={r_ro.returncode}"
            )
    finally:
        ro_fb.chmod(0o644)

    size_kib = splash_bin.stat().st_size / 1024.0
    return (
        f"defer-boot + iwd/networkd + 0008 ok; native quack-boot-splash "
        f"({size_kib:.1f} KiB) 4MiB blit {min(port_ms, land_ms):.1f} ms"
    )


def check_migration_0009_rename(tmp: Path) -> str:
    mig_0009 = REPO_ROOT / "os" / "migrations" / "0009-migrate-home-companion-to-quack.sh"
    if not mig_0009.is_file():
        raise AssertionError(f"missing migration: {mig_0009}")
    if (mig_0009.stat().st_mode & 0o111) != 0:
        raise AssertionError("0009-migrate-home-companion-to-quack.sh must have mode 0644 (non-executable)")
    mig_text = mig_0009.read_text(encoding="utf-8")
    if mig_text.startswith("#!"):
        raise AssertionError("0009-migrate-home-companion-to-quack.sh must not have a shebang")
    if "EUID" not in mig_text or "unset QUACK_TARGET_ROOT" not in mig_text:
        raise AssertionError("0009-migrate-home-companion-to-quack.sh missing EUID == 0 root guard")
    r_syntax = subprocess.run(["bash", "-n", str(mig_0009)], capture_output=True, text=True, check=False)
    if r_syntax.returncode != 0:
        raise AssertionError(f"bash -n 0009 failed: {r_syntax.stderr}")

    sim_root = tmp / "mig-0009-legacy"
    stub_bin = tmp / "mig-0009-stubs"
    stub_bin.mkdir(parents=True, exist_ok=True)
    calls_log = tmp / "mig-0009-calls.log"
    calls_log.write_text("", encoding="utf-8")
    sc_stub = stub_bin / "systemctl"
    sc_stub.write_text(
        f"#!/bin/sh\nprintf 'systemctl %s\\n' \"$*\" >> {shlex.quote(str(calls_log))}\nexit 0\n",
        encoding="utf-8",
    )
    sc_stub.chmod(0o755)

    # Seed realistic pre-rename live device state
    (sim_root / "etc" / "home-companion").mkdir(parents=True, exist_ok=True)
    (sim_root / "etc" / "home-companion" / "home-companion.toml").write_text(
        'version = 1\n[quack]\nenabled = true\n', encoding="utf-8"
    )
    (sim_root / "etc" / "home-companion" / "quack-secrets.env").write_text("DUMMY=1\n", encoding="utf-8")
    (sim_root / "opt" / "home-companion").mkdir(parents=True, exist_ok=True)
    (sim_root / "opt" / "home-companion" / "VERSION").write_text("version=0.3.1\n", encoding="utf-8")
    (sim_root / "opt" / "home-companion" / "home-companion").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    (sim_root / "opt" / "home-companion" / "home-companion-web").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    (sim_root / "opt" / "home-companion" / "home-companion-audio-reboot.sh").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    (sim_root / "var" / "lib" / "home-companion").mkdir(parents=True, exist_ok=True)
    (sim_root / "var" / "lib" / "home-companion" / "settled-orientation").write_text("portrait\n", encoding="utf-8")
    (sim_root / "var" / "cache" / "home-companion" / "mesa_shader_cache").mkdir(parents=True, exist_ok=True)
    (sim_root / "var" / "cache" / "home-companion" / "mesa_shader_cache" / "s.bin").write_bytes(b"abc")

    units_dir = sim_root / "etc" / "systemd" / "system"
    (units_dir / "home-companion.service.d").mkdir(parents=True, exist_ok=True)
    (units_dir / "home-companion.service.d" / "10-quack-turbo.conf").write_text("[Service]\nNice=-10\n", encoding="utf-8")
    (units_dir / "home-companion.service.d" / "quack-secrets.conf").write_text(
        "[Service]\nEnvironmentFile=-/etc/home-companion/quack-secrets.env\n", encoding="utf-8"
    )
    (units_dir / "home-companion.service.d" / "20-quack-camera-orientation.conf").write_text(
        "[Service]\nExecStartPre=+/usr/bin/install -d -m 0750 -g home-companion /run/quack-camera\n", encoding="utf-8"
    )
    (units_dir / "home-companion.service.d" / "99-silent-startup.conf").write_text(
        "[Service]\nEnvironment=QUACK_SILENT_STARTUP=1\n", encoding="utf-8"
    )
    (units_dir / "home-companion-web.service.d").mkdir(parents=True, exist_ok=True)
    (units_dir / "home-companion-web.service.d" / "mesa-gmem.conf").write_text(
        "[Service]\nEnvironment=FD_MESA_DEBUG=\n", encoding="utf-8"
    )
    (units_dir / "home-companion.service").write_text("[Unit]\nDescription=Legacy\n", encoding="utf-8")
    (units_dir / "home-companion-web.service").write_text("[Unit]\nDescription=Legacy Web\n", encoding="utf-8")
    (units_dir / "home-companion-update.path").write_text("[Path]\nPathExists=/tmp/x\n", encoding="utf-8")
    (units_dir / "home-companion-update.service").write_text("[Service]\nExecStart=/bin/true\n", encoding="utf-8")
    (units_dir / "multi-user.target.wants").mkdir(parents=True, exist_ok=True)
    (units_dir / "multi-user.target.wants" / "home-companion.service").symlink_to(
        "/etc/systemd/system/home-companion.service"
    )
    (units_dir / "multi-user.target.wants" / "home-companion-update.path").symlink_to(
        "/etc/systemd/system/home-companion-update.path"
    )
    (units_dir / "home-companion.service.wants").mkdir(parents=True, exist_ok=True)
    (units_dir / "home-companion.service.wants" / "home-companion-web.service").symlink_to(
        "/etc/systemd/system/home-companion-web.service"
    )

    share_os = sim_root / "usr" / "share" / "quack" / "os"
    (share_os / "quack.service.d").mkdir(parents=True, exist_ok=True)
    shutil.copy2(REPO_ROOT / "packaging" / "quack-turbo.conf", share_os / "quack.service.d" / "10-quack-turbo.conf")
    shutil.copy2(REPO_ROOT / "packaging" / "quack.service", share_os / "quack.service")
    shutil.copy2(REPO_ROOT / "packaging" / "quack-web.service", share_os / "quack-web.service")
    shutil.copy2(REPO_ROOT / "os" / "common" / "systemd" / "defer-boot.conf", share_os / "defer-boot.conf")

    mig_env = os.environ.copy()
    mig_env["QUACK_TARGET_ROOT"] = str(sim_root)
    mig_env["PATH"] = f"{stub_bin}:{mig_env.get('PATH', '')}"

    for run_idx in (1, 2):
        r = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", f"source {shlex.quote(str(mig_0009))}"],
            env=mig_env,
            capture_output=True,
            text=True,
            check=False,
        )
        if r.returncode != 0:
            raise AssertionError(f"0009 migration run #{run_idx} failed ({r.returncode}): {r.stderr}")

    # Verify directories migrated and compatibility symlinks installed
    for old_rel, new_rel in (
        ("etc/home-companion", "/etc/quack"),
        ("opt/home-companion", "/opt/quack"),
        ("var/lib/home-companion", "/var/lib/quack"),
        ("var/cache/home-companion", "/var/cache/quack"),
    ):
        old_p = sim_root / old_rel
        if not old_p.is_symlink() or os.readlink(old_p) != new_rel:
            raise AssertionError(f"expected symlink {old_p} -> {new_rel}")

    quack_toml = sim_root / "etc" / "quack" / "quack.toml"
    legacy_toml_link = sim_root / "etc" / "quack" / "home-companion.toml"
    if not quack_toml.is_file() or "enabled = true" not in quack_toml.read_text(encoding="utf-8"):
        raise AssertionError("quack.toml missing or content lost after 0009 migration")
    if not legacy_toml_link.is_symlink() or os.readlink(legacy_toml_link) != "quack.toml":
        raise AssertionError("missing relative symlink /etc/quack/home-companion.toml -> quack.toml")
    if not (sim_root / "etc" / "quack" / "quack-secrets.env").is_file():
        raise AssertionError("quack-secrets.env lost during /etc migration")
    if (sim_root / "var" / "lib" / "quack" / "settled-orientation").read_text(encoding="utf-8").strip() != "portrait":
        raise AssertionError("settled-orientation lost during /var/lib migration")
    if not (sim_root / "var" / "cache" / "quack" / "mesa_shader_cache" / "s.bin").is_file():
        raise AssertionError("mesa_shader_cache lost during /var/cache migration")

    # Verify units + aliases + turbo drop-in cleanup
    if not (units_dir / "quack.service").is_file() or not (units_dir / "quack-web.service").is_file():
        raise AssertionError("quack.service or quack-web.service not installed by 0009")
    for alias_name, target_name in (
        ("home-companion.service", "quack.service"),
        ("home-companion-web.service", "quack-web.service"),
    ):
        ap = units_dir / alias_name
        if not ap.is_symlink() or os.readlink(ap) != target_name:
            raise AssertionError(f"expected unit alias symlink {ap} -> {target_name}")
    if (units_dir / "home-companion.service.d" / "10-quack-turbo.conf").exists():
        raise AssertionError("legacy home-companion.service.d/10-quack-turbo.conf was not cleaned up")
    if not (units_dir / "quack.service.d" / "10-quack-turbo.conf").is_file():
        raise AssertionError("quack.service.d/10-quack-turbo.conf not installed by 0009")

    # Verify custom drop-ins preserved (secrets, camera perms normalized to -g quack, silent startup, mesa-gmem)
    secrets_dropin = units_dir / "quack.service.d" / "quack-secrets.conf"
    cam_dropin = units_dir / "quack.service.d" / "20-quack-camera-orientation.conf"
    silent_dropin = units_dir / "quack.service.d" / "99-silent-startup.conf"
    gmem_dropin = units_dir / "quack-web.service.d" / "mesa-gmem.conf"
    if not secrets_dropin.is_file() or "quack-secrets.env" not in secrets_dropin.read_text(encoding="utf-8"):
        raise AssertionError("quack-secrets.conf drop-in not preserved into quack.service.d/")
    if not cam_dropin.is_file() or "-g quack /run/quack-camera" not in cam_dropin.read_text(encoding="utf-8"):
        raise AssertionError("20-quack-camera-orientation.conf not migrated with -g quack")
    if not silent_dropin.is_file() or "QUACK_SILENT_STARTUP=1" not in silent_dropin.read_text(encoding="utf-8"):
        raise AssertionError("99-silent-startup.conf not preserved into quack.service.d/")
    if not gmem_dropin.is_file() or "FD_MESA_DEBUG=" not in gmem_dropin.read_text(encoding="utf-8"):
        raise AssertionError("mesa-gmem.conf not preserved into quack-web.service.d/")

    # Verify retired updater units disabled and removed
    for retired in ("home-companion-update.path", "home-companion-update.service"):
        if (units_dir / retired).exists() or (units_dir / retired).is_symlink():
            raise AssertionError(f"retired unit {retired} was not removed by 0009")
    if (units_dir / "multi-user.target.wants" / "home-companion-update.path").is_symlink():
        raise AssertionError("retired home-companion-update.path wants symlink was not removed")

    # Verify 203/EXEC fallback symlinks in /opt/quack when new binaries not yet deployed
    for new_bin, old_bin in (
        ("quack", "home-companion"),
        ("quack-web", "home-companion-web"),
        ("quack-audio-reboot.sh", "home-companion-audio-reboot.sh"),
    ):
        bp = sim_root / "opt" / "quack" / new_bin
        if not bp.is_symlink() or os.readlink(bp) != old_bin:
            raise AssertionError(f"expected 203/EXEC fallback symlink {bp} -> {old_bin}")

    calls = calls_log.read_text(encoding="utf-8").splitlines()
    for want_call in (
        f"systemctl --root={sim_root} enable quack.service",
        f"systemctl --root={sim_root} enable quack-web.service",
        f"systemctl --root={sim_root} disable home-companion-update.path",
    ):
        if want_call not in calls:
            raise AssertionError(f"0009 missing expected call {want_call!r} in {calls}")

    return "0009 migrated /etc+/opt+/var/lib+/var/cache + drop-ins + aliases + retired updater + 203/EXEC fallbacks"


def check_migration_0010_root_guard(tmp: Path) -> str:
    """Verify 0010 preserves build-quackos.sh explicit rootfs arg while guarding QUACK_TARGET_ROOT."""
    mig_0010 = REPO_ROOT / "os" / "migrations" / "0010-disable-raw-splash-watcher.sh"
    if not mig_0010.is_file():
        raise AssertionError("missing os/migrations/0010-disable-raw-splash-watcher.sh")

    mig_text = mig_0010.read_text(encoding="utf-8")
    if "EUID" not in mig_text or "unset QUACK_TARGET_ROOT" not in mig_text:
        raise AssertionError("0010 must guard QUACK_TARGET_ROOT on non-root EUID and unset it for root")

    # 1. Explicit absolute $ROOTFS path (os/build-quackos.sh:111 image-build contract)
    build_root = tmp / "mig0010-build-root"
    wants = build_root / "etc" / "systemd" / "system" / "multi-user.target.wants"
    wants.mkdir(parents=True, exist_ok=True)
    stale_link = wants / "quack-splash-sync.path"
    stale_link.write_text("stale", encoding="utf-8")
    r_build = subprocess.run(
        ["bash", str(mig_0010), str(build_root)],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_build.returncode != 0:
        raise AssertionError(f"0010 explicit rootfs build invocation failed: {r_build.stderr}")
    if stale_link.exists():
        raise AssertionError("0010 did not remove quack-splash-sync.path in explicit build rootfs")

    # 2. Non-root QUACK_TARGET_ROOT staged replay + root safeguard verification
    staged_root = tmp / "mig0010-staged-root"
    staged_wants = staged_root / "etc" / "systemd" / "system" / "multi-user.target.wants"
    staged_wants.mkdir(parents=True, exist_ok=True)
    staged_link = staged_wants / "quack-splash-sync.path"
    staged_link.write_text("stale", encoding="utf-8")
    if os.geteuid() != 0:
        r_env = subprocess.run(
            ["bash", str(mig_0010)],
            env=dict(os.environ, QUACK_TARGET_ROOT=str(staged_root)),
            capture_output=True,
            text=True,
            check=False,
        )
        if r_env.returncode != 0:
            raise AssertionError(f"0010 QUACK_TARGET_ROOT replay failed: {r_env.stderr}")
        if staged_link.exists():
            raise AssertionError("0010 did not remove quack-splash-sync.path under QUACK_TARGET_ROOT")
    else:
        # Running as root: first verify QUACK_TARGET_ROOT is safely ignored (only outside live systemd host),
        # then replay non-root staged execution via `su`/`runuser` if available.
        if not Path("/run/systemd/system").is_dir():
            fakebin = tmp / "mig0010-fakebin"
            fakebin.mkdir(parents=True, exist_ok=True)
            rm_log = tmp / "mig0010-rm.log"
            for tool_name in ("rm", "systemctl"):
                shim = fakebin / tool_name
                shim.write_text(
                    "#!/usr/bin/env bash\n"
                    f'printf "%s\\n" "$*" >> "{rm_log}"\n'
                    "exit 0\n",
                    encoding="utf-8",
                )
                shim.chmod(0o755)
            r_root_env = subprocess.run(
                ["bash", str(mig_0010)],
                env=dict(
                    os.environ,
                    QUACK_TARGET_ROOT=str(staged_root),
                    PATH=f"{fakebin}:{os.environ.get('PATH', '')}",
                ),
                capture_output=True,
                text=True,
                check=False,
            )
            if r_root_env.returncode != 0:
                raise AssertionError(f"0010 root replay failed: {r_root_env.stderr}")
            if not staged_link.exists():
                raise AssertionError("0010 honored QUACK_TARGET_ROOT while running as EUID 0")
            logged = rm_log.read_text(encoding="utf-8") if rm_log.is_file() else ""
            if "/etc/systemd/system/multi-user.target.wants/quack-splash-sync.path" not in logged or str(staged_root) in logged:
                raise AssertionError(f"0010 root replay did not target live /etc cleanly: {logged!r}")
        su_bin = shutil.which("runuser") or shutil.which("su")
        if su_bin:
            os.chmod(tmp, 0o755)
            os.chmod(staged_root, 0o777)
            os.chmod(staged_wants, 0o777)
            os.chmod(staged_link, 0o666)
            shell_cmd = f"QUACK_TARGET_ROOT={shlex.quote(str(staged_root))} bash {shlex.quote(str(mig_0010))}"
            cmd_nonroot = (
                [su_bin, "-u", "nobody", "--", "bash", "-c", shell_cmd]
                if Path(su_bin).name == "runuser"
                else [su_bin, "-s", "/bin/bash", "nobody", "-c", shell_cmd]
            )
            r_nr = subprocess.run(cmd_nonroot, capture_output=True, text=True, check=False)
            if r_nr.returncode != 0:
                raise AssertionError(f"0010 non-root QUACK_TARGET_ROOT replay failed: {r_nr.stderr}")
            if staged_link.exists():
                raise AssertionError("0010 did not remove quack-splash-sync.path in non-root staged replay")

    # 3. Negative control: existing relative positional $1 must be rejected with exit 2 (not merely missing path)
    rel_existing = tmp / "relative-existing-root"
    rel_wants = rel_existing / "etc" / "systemd" / "system" / "multi-user.target.wants"
    rel_wants.mkdir(parents=True, exist_ok=True)
    rel_sentinel = rel_wants / "quack-splash-sync.path"
    rel_sentinel.write_text("keep", encoding="utf-8")
    r_bad_rel = subprocess.run(
        ["bash", str(mig_0010), "relative-existing-root"],
        cwd=str(tmp),
        capture_output=True,
        text=True,
        check=False,
    )
    if r_bad_rel.returncode != 2:
        raise AssertionError(
            f"0010 must exit 2 for existing relative positional $1, got {r_bad_rel.returncode}: {r_bad_rel.stderr}"
        )
    if "must be an absolute path" not in r_bad_rel.stderr:
        raise AssertionError(f"0010 relative $1 stderr missing absolute-path error: {r_bad_rel.stderr!r}")
    if not rel_sentinel.exists():
        raise AssertionError("0010 modified existing relative rootfs despite rejecting it")

    r_bad_missing = subprocess.run(
        ["bash", str(mig_0010), str(tmp / "does-not-exist-0010")],
        capture_output=True,
        text=True,
        check=False,
    )
    if r_bad_missing.returncode != 2:
        raise AssertionError(
            f"0010 must exit 2 for non-existent positional $1, got {r_bad_missing.returncode}: {r_bad_missing.stderr}"
        )

    # 4. Verify build-quackos.sh canonicalizes relative paths cleanly before calling 0010.
    build_sh = REPO_ROOT / "os" / "build-quackos.sh"
    build_src = build_sh.read_text(encoding="utf-8")
    if 'ROOTFS="$(CDPATH=\'\' cd -- "$ROOTFS" && pwd)"' not in build_src:
        raise AssertionError("os/build-quackos.sh must canonicalize relative --rootfs before calling migration 0010")

    return "0010 explicit build rootfs, relative --rootfs canonicalization, staged replay, and exit-2 $1 guards verified"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--with-fw-loader",
        action="store_true",
        help="Require quack-fw-loader 160-blob benchmark instead of skipping if absent",
    )
    parser.add_argument(
        "--keep-tmp",
        action="store_true",
        help="Keep temporary simulation directory for debugging",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print ONLY a valid JSON scorecard to stdout",
    )
    parser.add_argument(
        "--case",
        metavar="SUBSTR",
        default=None,
        help="Filter checks by case-insensitive substring match against check id or name",
    )
    args = parser.parse_args()

    t_suite_start = time.perf_counter()
    tmp_obj = tempfile.TemporaryDirectory(prefix="quackos-offline-")
    tmp = Path(tmp_obj.name)
    results: list[CheckResult] = []

    def ensure_boot_fixtures() -> None:
        if not (tmp / "boot").is_dir() or not (tmp / "boot-fb0-only").is_dir():
            check_boot_splash_build(tmp)

    def make_simple_runner(check_id: str, name: str, fn, needs_boot_fixtures: bool = False):
        def _runner() -> CheckResult:
            t0 = time.perf_counter()
            repro = f"uv run --script tools/test-quackos-offline.py --case {check_id}"
            try:
                if needs_boot_fixtures:
                    ensure_boot_fixtures()
                detail = fn()
                return CheckResult(check_id, name, "pass", (time.perf_counter() - t0) * 1000, detail, repro)
            except Exception as exc:
                return CheckResult(check_id, name, "fail", (time.perf_counter() - t0) * 1000, str(exc), repro)

        return _runner

    def make_result_runner(check_id: str, name: str, fn):
        def _runner() -> CheckResult:
            repro = f"uv run --script tools/test-quackos-offline.py --case {check_id}"
            try:
                res = fn()
                res.id = check_id
                res.name = name
                res.repro_cmd = repro
                return res
            except Exception as exc:
                return CheckResult(check_id, name, "fail", 0.0, str(exc), repro)

        return _runner

    checks = [
        (
            "boot-splash-build",
            "1. Boot splash build + RLE24/BGRX",
            make_simple_runner("boot-splash-build", "1. Boot splash build + RLE24/BGRX", lambda: check_boot_splash_build(tmp)),
        ),
        (
            "boot-splash-iio",
            "2. quack-boot-splash IIO + fb0 sim",
            make_simple_runner(
                "boot-splash-iio",
                "2. quack-boot-splash IIO + fb0 sim",
                lambda: check_boot_splash_iio_simulation(tmp),
                needs_boot_fixtures=True,
            ),
        ),
        (
            "splash-sync",
            "3. quack-splash-sync 1MiB partition sim",
            make_simple_runner(
                "splash-sync",
                "3. quack-splash-sync 1MiB partition sim",
                lambda: check_splash_sync_simulation(tmp),
                needs_boot_fixtures=True,
            ),
        ),
        (
            "fw-loader-bench",
            "4. quack-fw-loader 160-blob bench",
            make_result_runner(
                "fw-loader-bench",
                "4. quack-fw-loader 160-blob bench",
                lambda: check_fw_loader_bench(tmp, required=args.with_fw_loader),
            ),
        ),
        (
            "systemd-sysctl",
            "5. systemd units + sysctl verify",
            make_simple_runner("systemd-sysctl", "5. systemd units + sysctl verify", check_systemd_and_sysctl),
        ),
        (
            "migrate-and-boards",
            "6. QuackOS migrate + board dry-run",
            make_result_runner(
                "migrate-and-boards",
                "6. QuackOS migrate + board dry-run",
                lambda: check_quackos_migrate_and_boards(tmp),
            ),
        ),
        (
            "quackfetch-motd",
            "7. quackfetch + SSH MOTD guard",
            make_simple_runner("quackfetch-motd", "7. quackfetch + SSH MOTD guard", lambda: check_quackfetch_and_ssh_motd(tmp)),
        ),
        (
            "migrations-replay",
            "8. Migrations replay & root safety",
            make_simple_runner(
                "migrations-replay",
                "8. Migrations replay & root safety",
                lambda: check_migrations_replay_and_root_safety(tmp),
            ),
        ),
        (
            "static-shell-guards",
            "9. Static shell & privilege guards",
            make_simple_runner(
                "static-shell-guards",
                "9. Static shell & privilege guards",
                lambda: check_static_shell_and_privilege_guards(tmp),
            ),
        ),
        (
            "hw-sysfs-matrix",
            "10. Hardware/sysfs failure matrix",
            make_simple_runner(
                "hw-sysfs-matrix",
                "10. Hardware/sysfs failure matrix",
                lambda: check_hardware_sysfs_failure_matrix(tmp),
                needs_boot_fixtures=True,
            ),
        ),
        (
            "turbo-os-stack",
            "11. Turbo OS stack & bench",
            make_simple_runner(
                "turbo-os-stack",
                "11. Turbo OS stack & bench",
                lambda: check_turbo_os_stack(tmp),
            ),
        ),
        (
            "wave2-boot-defer-and-splash",
            "12. Wave 2 boot defer + native splash",
            make_simple_runner(
                "wave2-boot-defer-and-splash",
                "12. Wave 2 boot defer + native splash",
                lambda: check_wave2_boot_defer_and_splash(tmp),
                needs_boot_fixtures=True,
            ),
        ),
        (
            "migration-0009-rename",
            "13. Migration 0009 home-companion->quack",
            make_simple_runner(
                "migration-0009-rename",
                "13. Migration 0009 home-companion->quack",
                lambda: check_migration_0009_rename(tmp),
            ),
        ),
        (
            "migration-0010-root-guard",
            "14. Migration 0010 rootfs & EUID guard",
            make_simple_runner(
                "migration-0010-root-guard",
                "14. Migration 0010 rootfs & EUID guard",
                lambda: check_migration_0010_root_guard(tmp),
            ),
        ),
    ]

    if args.case is not None:
        needle = args.case.lower()
        checks = [c for c in checks if needle in c[0].lower() or needle in c[1].lower()]
        if not checks:
            results.append(CheckResult(
                "case-filter", "Case selection", "fail", 0.0,
                f"No checks matched --case {args.case!r}",
                f"uv run --script tools/test-quackos-offline.py --case {shlex.quote(args.case)}",
            ))

    try:
        for _check_id, _name, runner in checks:
            results.append(runner())
    finally:
        if args.keep_tmp:
            print(f"[info] kept tmpdir: {tmp}", file=sys.stderr if args.json else sys.stdout)
        else:
            tmp_obj.cleanup()

    total_ms = round((time.perf_counter() - t_suite_start) * 1000.0, 2)
    failed = [r for r in results if r.status == "fail"]
    passed = [r for r in results if r.status == "pass"]
    skipped = [r for r in results if r.status == "skip"]

    if args.json:
        scorecard = {
            "schema_version": 1,
            "suite": "quackos-offline",
            "passed": len(passed),
            "skipped": len(skipped),
            "failed": len(failed),
            "total_ms": total_ms,
            "checks": [
                {
                    "id": r.id,
                    "name": r.name,
                    "status": r.status,
                    "duration_ms": round(r.elapsed_ms, 2),
                    "details": r.detail,
                    "repro_cmd": r.repro_cmd,
                }
                for r in results
            ],
        }
        print(json.dumps(scorecard, indent=2))
    else:
        print("\nQuackOS Offline Simulation & Verification Summary")
        print("=" * 96)
        print(f"{'Check':<38} {'Status':<8} {'Time':>8}  Details")
        print("-" * 96)
        for r in results:
            print(f"{r.name:<38} {r.status.upper():<8} {r.elapsed_ms:>6.1f}ms  {r.detail}")
        print("=" * 96)
        print(f"Total: {len(passed)} passed, {len(skipped)} skipped, {len(failed)} failed")

    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
