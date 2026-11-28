#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
"""Offline QuackOS simulation & verification suite (ADR 0033).

Runs entirely offline without Unit 01 hardware:
  1. Generates boot splash assets via tools/build-boot-splash.py --previews,
     verifies SHA256SUMS, and validates round-trip RLE24 <-> BGRX32 pixel parity.
  2. Simulates packaging/quack-boot-splash against synthetic BMA253 IIO sysfs
     (portrait live override, landscape live, flat-table fallback) + fake /dev/fb0.
  3. Simulates packaging/quack-splash-sync against a 1 MiB factory-structured
     partition image (0x0000..0x0fff preservation, SPLASH!! at 0x1000,
     idempotent skip, portrait switch, factory restore) and allowlist validation.
  4. Benchmarks quack-fw-loader --no-mount on 160 synthetic blobs (< 100 ms)
     when available (auto-detected or forced via --with-fw-loader).
  5. Validates packaging systemd units (systemd-analyze verify + structural
     checks) and 99-quack-appliance.conf sysctl drop-in.
"""

from __future__ import annotations

import argparse
import configparser
import gzip
import hashlib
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
    name: str
    status: str  # PASS | SKIP | FAIL
    elapsed_ms: float
    detail: str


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
    t0 = time.perf_counter()
    cmd_prefix = find_fw_loader()
    if cmd_prefix is None:
        if required:
            return CheckResult(
                "4. quack-fw-loader 160-blob bench",
                "FAIL",
                (time.perf_counter() - t0) * 1000,
                "--with-fw-loader specified, but quack-fw-loader binary/crate not found",
            )
        return CheckResult(
            "4. quack-fw-loader 160-blob bench",
            "SKIP",
            (time.perf_counter() - t0) * 1000,
            "quack-fw-loader binary/crate not present (auto-skipped)",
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
    if elapsed_ms >= 100.0:
        raise AssertionError(f"quack-fw-loader took {elapsed_ms:.1f} ms (>= 100 ms budget)")
    return CheckResult(
        "4. quack-fw-loader 160-blob bench",
        "PASS",
        elapsed_ms,
        f"160+ blobs ({len(linked)} entries) linked in {elapsed_ms:.1f} ms (< 100 ms)",
    )


def check_systemd_and_sysctl() -> str:
    # 1. Structural & security directive checks
    required_units = [
        REPO_ROOT / "packaging" / "quack-splash-sync.path",
        REPO_ROOT / "packaging" / "quack-splash-sync.service",
        REPO_ROOT / "packaging" / "quack-zram.service",
        REPO_ROOT / "packaging" / "quack-boot-splash.service",
    ]
    for unit_path in required_units:
        if not unit_path.is_file():
            raise AssertionError(f"missing unit file: {unit_path}")
        cp = configparser.ConfigParser(interpolation=None)
        cp.optionxform = str  # preserve case
        cp.read(unit_path)
        if not cp.has_section("Unit"):
            raise AssertionError(f"{unit_path.name} missing [Unit] section")

    sync_path = configparser.ConfigParser(interpolation=None)
    sync_path.optionxform = str
    sync_path.read(REPO_ROOT / "packaging" / "quack-splash-sync.path")
    assert sync_path.get("Path", "PathChanged") == "/var/lib/home-companion/settled-orientation"
    assert sync_path.get("Path", "Unit") == "quack-splash-sync.service"
    assert sync_path.get("Install", "WantedBy") == "multi-user.target"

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
        "vm.swappiness": "1",
        "vm.page-cluster": "0",
        "vm.watermark_boost_factor": "0",
        "vm.watermark_scale_factor": "125",
        "vm.vfs_cache_pressure": "50",
        "vm.dirty_background_bytes": "67108864",
        "vm.dirty_bytes": "268435456",
        "vm.dirty_writeback_centisecs": "1500",
        "net.core.default_qdisc": "fq",
        "net.ipv4.tcp_congestion_control": "bbr",
        "net.ipv4.tcp_mtu_probing": "1",
        "net.ipv4.conf.all.arp_ignore": "1",
        "net.ipv4.conf.all.arp_announce": "2",
    }
    if kv != expected_sysctl:
        raise AssertionError(f"99-quack-appliance.conf mismatch: {kv} != {expected_sysctl}")

    # 3. systemd-analyze verify on the new units when available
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
        return "3 new units verified by systemd-analyze + 99-quack-appliance.conf ok"

    return "syntax-checked 4 units + 99-quack-appliance.conf (systemd-analyze unavailable)"


def _has_migration_marker(state_dir: Path, prefix: str) -> bool:
    if not state_dir.is_dir():
        return False
    return any(p.is_file() and p.name.startswith(prefix) for p in state_dir.iterdir())


def check_quackos_migrate_and_boards(tmp: Path) -> CheckResult:
    t0 = time.perf_counter()
    migrate_bin = REPO_ROOT / "os" / "common" / "bin" / "quack-os-migrate"
    build_script = REPO_ROOT / "os" / "build-quackos.sh"
    if not migrate_bin.is_file() or not build_script.is_file():
        return CheckResult(
            "6. QuackOS migrate + board dry-run",
            "SKIP",
            (time.perf_counter() - t0) * 1000,
            "os/common/bin/quack-os-migrate or os/build-quackos.sh not present (auto-skipped)",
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

    # 4. Dry-run board builds (including real splash generation)
    for board in ("thinksmart-view", "qemu-virt"):
        cmd = ["bash", str(build_script), "--board", board, "--dry-run"]
        rb = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if rb.returncode != 0:
            raise AssertionError(
                f"build-quackos.sh --board {board} --dry-run failed ({rb.returncode}): "
                f"{rb.stderr or rb.stdout}"
            )

    return CheckResult(
        "6. QuackOS migrate + board dry-run",
        "PASS",
        (time.perf_counter() - t0) * 1000,
        "migrate ordered/75-defer/idempotent/--first-install + thinksmart-view/qemu-virt dry-run ok",
    )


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
    args = parser.parse_args()

    tmp_obj = tempfile.TemporaryDirectory(prefix="quackos-offline-")
    tmp = Path(tmp_obj.name)
    results: list[CheckResult] = []

    def run_check(name: str, fn) -> None:
        t0 = time.perf_counter()
        try:
            detail = fn()
            results.append(CheckResult(name, "PASS", (time.perf_counter() - t0) * 1000, detail))
        except Exception as exc:
            results.append(CheckResult(name, "FAIL", (time.perf_counter() - t0) * 1000, str(exc)))

    try:
        run_check("1. Boot splash build + RLE24/BGRX", lambda: check_boot_splash_build(tmp))
        run_check("2. quack-boot-splash IIO + fb0 sim", lambda: check_boot_splash_iio_simulation(tmp))
        run_check("3. quack-splash-sync 1MiB partition sim", lambda: check_splash_sync_simulation(tmp))
        try:
            results.append(check_fw_loader_bench(tmp, required=args.with_fw_loader))
        except Exception as exc:
            results.append(CheckResult("4. quack-fw-loader 160-blob bench", "FAIL", 0.0, str(exc)))
        # Normalize step #4 label for consistent table numbering
        results[-1].name = "4. quack-fw-loader 160-blob bench"
        run_check("5. systemd units + sysctl verify", check_systemd_and_sysctl)
        try:
            results.append(check_quackos_migrate_and_boards(tmp))
        except Exception as exc:
            results.append(CheckResult("6. QuackOS migrate + board dry-run", "FAIL", 0.0, str(exc)))
    finally:
        if args.keep_tmp:
            print(f"[info] kept tmpdir: {tmp}")
        else:
            tmp_obj.cleanup()

    print("\nQuackOS Offline Simulation & Verification Summary")
    print("=" * 96)
    print(f"{'Check':<38} {'Status':<8} {'Time':>8}  Details")
    print("-" * 96)
    for r in results:
        print(f"{r.name:<38} {r.status:<8} {r.elapsed_ms:>6.1f}ms  {r.detail}")
    print("=" * 96)

    failed = [r for r in results if r.status == "FAIL"]
    passed = [r for r in results if r.status == "PASS"]
    skipped = [r for r in results if r.status == "SKIP"]
    print(f"Total: {len(passed)} passed, {len(skipped)} skipped, {len(failed)} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
