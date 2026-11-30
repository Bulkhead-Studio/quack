#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Offline regression tests for tools/build-boot-splash.py geometry and RLE24 framing."""

from __future__ import annotations

import gzip
import importlib.util
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image

REPO_ROOT = Path(__file__).resolve().parent.parent


def load_module():
    spec = importlib.util.spec_from_file_location(
        "build_boot_splash", REPO_ROOT / "tools" / "build-boot-splash.py"
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_landscape_rot90_matches_slint_kms_270_and_touch_unmap() -> None:
    """Prove PIL ROTATE_90 maps all 4 logical landscape corners identically to SLINT_KMS_ROTATION=270.

    In crates/quack/src/ui/touch.rs::unmap(rotation=270) and
    third_party/i-slint-backend-linuxkms/display.rs::Rotate270:
      logical (x, y) in [0..1280) x [0..800) -> native panel (px=y, py=1279-x) in [0..800) x [0..1280).
    """
    mod = load_module()
    w, h = mod.PANEL_H, mod.PANEL_W  # 1280 x 800 upright landscape
    upright = Image.new("RGB", (w, h), (0, 0, 0))
    markers = {
        (0, 0): (255, 0, 0),            # logical top-left     -> native (0, 1279)
        (w - 1, 0): (0, 255, 0),        # logical top-right    -> native (0, 0)
        (0, h - 1): (0, 0, 255),        # logical bottom-left  -> native (799, 1279)
        (w - 1, h - 1): (255, 255, 0),  # logical bottom-right -> native (799, 0)
    }
    for (lx, ly), rgb in markers.items():
        upright.putpixel((lx, ly), rgb)

    native = mod.to_native_panel(
        upright, portrait=False, panel_w=mod.PANEL_W, panel_h=mod.PANEL_H, landscape_rot=90
    )
    assert native.size == (mod.PANEL_W, mod.PANEL_H)
    for (lx, ly), rgb in markers.items():
        px, py = ly, (mod.PANEL_H - 1) - lx
        got = native.getpixel((px, py))
        assert got == rgb, f"corner ({lx},{ly}) -> native ({px},{py}): got {got}, want {rgb}"


def test_rle24_never_crosses_row_boundary() -> None:
    """Qualcomm fbcon RLE24 advances rows only on packet boundaries."""
    mod = load_module()
    # 10x4 solid image: each row must emit its own run packet (never 40 pixels in one packet).
    row_w, rows = 10, 4
    rgb = bytes([0xEF, 0xE9, 0xDF]) * (row_w * rows)
    rle = mod.encode_rle24(rgb, row_pixels=row_w)
    idx = 0
    col = 0
    total_pixels = 0
    while idx < len(rle):
        ctrl = rle[idx]
        idx += 1
        if ctrl & 0x80:
            count = (ctrl & 0x7F) + 1
            idx += 3
        else:
            count = ctrl + 1
            idx += count * 3
        assert col + count <= row_w, f"RLE24 packet crossed row boundary: col={col}, count={count}, row_w={row_w}"
        col = (col + count) % row_w
        total_pixels += count
    assert total_pixels == row_w * rows
    assert col == 0


def test_full_cli_roundtrip_and_center_geometry() -> None:
    mod = load_module()
    with tempfile.TemporaryDirectory(prefix="quack-boot-splash-py-") as td:
        out = Path(td)
        res = subprocess.run(
            [
                sys.executable,
                str(REPO_ROOT / "tools" / "build-boot-splash.py"),
                "--out",
                str(out),
                "--previews",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res.returncode == 0, f"build-boot-splash.py failed: {res.stderr}"

        for name, portrait, want_size, want_cy_frac in (
            ("landscape", False, (1280, 800), 0.43),
            ("portrait", True, (800, 1280), 0.44),
        ):
            splash_img = mod.decode_rle24_splash((out / f"splash-{name}.bin").read_bytes())
            fb0_raw = gzip.decompress((out / f"fb0-{name}.bgrx.gz").read_bytes())
            fb0_img = mod.decode_fb0_bgrx(fb0_raw, mod.PANEL_W, mod.PANEL_H)
            assert splash_img.tobytes() == fb0_img.tobytes(), f"RLE24 vs fb0 mismatch for {name}"

            with Image.open(out / f"preview-{name}.png") as preview:
                assert preview.size == want_size
                bbox = preview.getbbox()
                assert bbox is not None
                cx = (bbox[0] + bbox[2]) / 2.0
                cy = (bbox[1] + bbox[3]) / 2.0
                assert abs(cx - want_size[0] / 2.0) <= 4.0, f"{name} cx={cx}"
                assert abs(cy - want_size[1] * want_cy_frac) <= 16.0, f"{name} cy={cy}"


def main() -> int:
    test_landscape_rot90_matches_slint_kms_270_and_touch_unmap()
    test_rle24_never_crosses_row_boundary()
    test_full_cli_roundtrip_and_center_geometry()
    print("OK tools/test-boot-splash.py: 3/3 checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
