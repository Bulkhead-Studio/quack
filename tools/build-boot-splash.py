#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow"]
# ///
"""Generate Apple-style Quack boot splash assets for Qualcomm aboot and Linux /dev/fb0.

Produces:
  - splash-landscape.bin  : Qualcomm SPLASH!! RLE24 payload (written at offset 0x1000 of /dev/mmcblk0p18)
  - splash-portrait.bin   : Qualcomm SPLASH!! RLE24 payload (written at offset 0x1000 of /dev/mmcblk0p18)
  - fb0-landscape.bgrx.gz : Gzipped 800x1280 BGRX32 framebuffer image for early Linux /dev/fb0
  - fb0-portrait.bgrx.gz  : Gzipped 800x1280 BGRX32 framebuffer image for early Linux /dev/fb0
  - preview-landscape.png : Upright 1280x800 visual proof (optional, --previews)
  - preview-portrait.png  : Upright 800x1280 visual proof (optional, --previews)

Panel geometry (Lenovo ThinkSmart View CD-18781Y, Reference Board #1):
  - Native MIPI DSI panel is 800x1280 (portrait, 0 deg).
  - Landscape (1280x800 upright) maps to the native panel via 90 deg CCW (PIL ROTATE_90),
    verified against Unit 01's factory splash partition and SLINT_KMS_ROTATION=270.
  - Duck mark color: Warm Ivory #efe9df on pure OLED black #000000, matching
    QuackStartupOverlay (244 px @ cy=0.43h in landscape, 216 px @ cy=0.44h in portrait).
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import struct
import sys
from pathlib import Path

from PIL import Image

PANEL_W = 800
PANEL_H = 1280
IVORY_RGB = (0xEF, 0xE9, 0xDF)
SPLASH_MAGIC = b"SPLASH!!"
SPLASH_HDR_SIZE = 512
SPLASH_TYPE_RLE24 = 1


_ROT_TRANSPOSE = {
    0: None,
    90: Image.Transpose.ROTATE_90,
    270: Image.Transpose.ROTATE_270,
}
_INV_TRANSPOSE = {
    0: None,
    90: Image.Transpose.ROTATE_270,
    270: Image.Transpose.ROTATE_90,
}


def load_monolith_duck(duck_path: Path) -> Image.Image:
    """Load the Pure Monolith Duck alpha mask and tint uniformly to Warm Ivory #efe9df."""
    src = Image.open(duck_path).convert("RGBA")
    alpha = src.getchannel("A")
    ivory = Image.new("RGBA", src.size, (*IVORY_RGB, 255))
    ivory.putalpha(alpha)
    return ivory


def render_upright(
    duck: Image.Image,
    portrait: bool,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
) -> Image.Image:
    """Render upright canvas matching QuackStartupOverlay settled geometry."""
    short_side = min(panel_w, panel_h)
    long_side = max(panel_w, panel_h)
    if portrait:
        w, h = short_side, long_side
        mark_sz = round(216 * short_side / PANEL_W)
        cy = round(h * 0.44)
    else:
        w, h = long_side, short_side
        mark_sz = round(244 * short_side / PANEL_W)
        cy = round(h * 0.43)

    canvas = Image.new("RGB", (w, h), (0, 0, 0))
    mark = duck.resize((mark_sz, mark_sz), Image.Resampling.LANCZOS)
    x = (w - mark_sz) // 2
    y = cy - mark_sz // 2
    canvas.paste(mark, (x, y), mark)
    return canvas


def native_rotation_for_orientation(
    portrait: bool,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
    landscape_rot: int = 90,
) -> int:
    """Return PIL rotation degrees (0, 90, 270) mapping upright orientation to native panel."""
    if landscape_rot not in _ROT_TRANSPOSE:
        raise ValueError(f"unsupported landscape_rot={landscape_rot}; expected 0, 90, or 270")
    if portrait:
        return 0 if panel_h >= panel_w else 270
    return landscape_rot


def to_native_panel(
    upright: Image.Image,
    portrait: bool,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
    landscape_rot: int = 90,
) -> Image.Image:
    """Map upright logical image to native panel framebuffer coordinates."""
    rot = native_rotation_for_orientation(
        portrait=portrait,
        panel_w=panel_w,
        panel_h=panel_h,
        landscape_rot=landscape_rot,
    )
    transpose = _ROT_TRANSPOSE[rot]
    # Verified against Unit 01 stock splash: raw->landscape is ROTATE_270 (90 CW),
    # so landscape->raw is ROTATE_90 (90 CCW) when landscape_rot=90.
    native = upright if transpose is None else upright.transpose(transpose)
    if native.size != (panel_w, panel_h):
        raise ValueError(
            f"native size {native.size} does not match panel {panel_w}x{panel_h} "
            f"(portrait={portrait}, landscape_rot={landscape_rot})"
        )
    return native


def encode_rle24(rgb_bytes: bytes, row_pixels: int) -> bytes:
    """Encode RGB888 bytes into Qualcomm RLE24 (BGR888 pixel order)."""
    n_pixels = len(rgb_bytes) // 3
    # Convert RGB -> BGR tuples
    bgr = bytearray(len(rgb_bytes))
    bgr[0::3] = rgb_bytes[2::3]
    bgr[1::3] = rgb_bytes[1::3]
    bgr[2::3] = rgb_bytes[0::3]

    out = bytearray()
    i = 0
    while i < n_pixels:
        # Qualcomm fbcon advances to the next row only at a packet boundary.
        row_end = min(n_pixels, (i // row_pixels + 1) * row_pixels)
        p0 = bgr[i * 3 : i * 3 + 3]
        # Check run length (max 128)
        run = 1
        while run < 128 and (i + run) < row_end and bgr[(i + run) * 3 : (i + run) * 3 + 3] == p0:
            run += 1
        if run >= 3:
            out.append(0x80 | (run - 1))
            out.extend(p0)
            i += run
        else:
            # Literal run (max 128) until we hit a repeat of >= 3
            lit_start = i
            lit = 0
            while lit < 128 and (i + lit) < row_end:
                if (
                    (i + lit + 2) < row_end
                    and bgr[(i + lit) * 3 : (i + lit) * 3 + 3]
                    == bgr[(i + lit + 1) * 3 : (i + lit + 1) * 3 + 3]
                    == bgr[(i + lit + 2) * 3 : (i + lit + 2) * 3 + 3]
                ):
                    break
                lit += 1
            if lit == 0:
                lit = 1
            out.append(lit - 1)
            out.extend(bgr[lit_start * 3 : (lit_start + lit) * 3])
            i += lit
    return bytes(out)


def decode_rle24_splash(
    blob: bytes,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
) -> Image.Image:
    """Round-trip verify a Qualcomm SPLASH!! RLE24 payload."""
    if len(blob) < SPLASH_HDR_SIZE:
        raise ValueError("splash payload shorter than 512-byte header")
    magic = blob[:8]
    if magic != SPLASH_MAGIC:
        raise ValueError(f"bad splash magic: {magic!r}")
    w, h, typ, blocks = struct.unpack("<4I", blob[8:24])
    if (w, h, typ) != (panel_w, panel_h, SPLASH_TYPE_RLE24):
        raise ValueError(f"unexpected header fields: w={w} h={h} type={typ}")
    rle = blob[SPLASH_HDR_SIZE : SPLASH_HDR_SIZE + blocks * 512]
    if len(rle) != blocks * 512:
        raise ValueError(f"truncated RLE payload: got {len(rle)}, expected {blocks * 512}")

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
        raise ValueError(f"decoded {len(bgr)} bytes, expected {target}")
    rgb = bytearray(target)
    rgb[0::3] = bgr[2::3]
    rgb[1::3] = bgr[1::3]
    rgb[2::3] = bgr[0::3]
    return Image.frombytes("RGB", (w, h), bytes(rgb))


def build_splash_payload(
    native_img: Image.Image,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
) -> bytes:
    """Pack native RGB image into 512-byte-aligned Qualcomm SPLASH!! RLE24 payload."""
    if native_img.size != (panel_w, panel_h):
        raise ValueError(
            f"native image size {native_img.size} != expected {(panel_w, panel_h)}"
        )
    rle = encode_rle24(native_img.tobytes(), panel_w)
    blocks = (len(rle) + 511) // 512
    padded_rle = rle + b"\x00" * (blocks * 512 - len(rle))
    header = SPLASH_MAGIC + struct.pack("<4I", panel_w, panel_h, SPLASH_TYPE_RLE24, blocks)
    header += b"\x00" * (SPLASH_HDR_SIZE - len(header))
    payload = header + padded_rle

    # Mandatory round-trip verification
    decoded = decode_rle24_splash(payload, panel_w=panel_w, panel_h=panel_h)
    if decoded.tobytes() != native_img.tobytes():
        raise AssertionError("RLE24 round-trip mismatch!")
    return payload


def encode_fb0_bgrx(
    native_img: Image.Image,
    panel_w: int = PANEL_W,
    panel_h: int = PANEL_H,
) -> bytes:
    """Encode native RGB image into Linux /dev/fb0 BGRX32 (32 bpp) bytes."""
    if native_img.size != (panel_w, panel_h):
        raise ValueError(
            f"native image size {native_img.size} != expected {(panel_w, panel_h)}"
        )
    rgb = native_img.tobytes()
    n = panel_w * panel_h
    bgrx = bytearray(n * 4)
    bgrx[0::4] = rgb[2::3]
    bgrx[1::4] = rgb[1::3]
    bgrx[2::4] = rgb[0::3]
    # byte 3 (X) remains 0
    return bytes(bgrx)


def decode_fb0_bgrx(bgrx: bytes, panel_w: int, panel_h: int) -> Image.Image:
    """Decode Linux /dev/fb0 BGRX32 bytes into an RGB Image for preview verification."""
    expected = panel_w * panel_h * 4
    if len(bgrx) != expected:
        raise ValueError(f"fb0 size {len(bgrx)} != expected {expected}")
    rgb = bytearray(panel_w * panel_h * 3)
    rgb[0::3] = bgrx[2::4]
    rgb[1::3] = bgrx[1::4]
    rgb[2::3] = bgrx[0::4]
    return Image.frombytes("RGB", (panel_w, panel_h), bytes(rgb))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--duck",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "brand/startup/rig/duck.webp",
        help="Path to Pure Monolith Duck RGBA source",
    )
    parser.add_argument(
        "--out",
        type=Path,
        required=True,
        help="Output directory for generated splash and fb0 assets",
    )
    parser.add_argument(
        "--panel-w",
        type=int,
        default=PANEL_W,
        help=f"Native panel width in pixels (default: {PANEL_W})",
    )
    parser.add_argument(
        "--panel-h",
        type=int,
        default=PANEL_H,
        help=f"Native panel height in pixels (default: {PANEL_H})",
    )
    parser.add_argument(
        "--landscape-rot",
        type=int,
        choices=[0, 90, 270],
        default=90,
        help="CCW rotation degrees from upright landscape to native panel (default: 90)",
    )
    parser.add_argument(
        "--splash-format",
        choices=["qcom-rle24", "fb0-only"],
        default="qcom-rle24",
        help="Splash output format (default: qcom-rle24)",
    )
    parser.add_argument(
        "--previews",
        action="store_true",
        help="Also emit upright preview-landscape.png and preview-portrait.png",
    )
    args = parser.parse_args()

    if args.panel_w <= 0 or args.panel_h <= 0:
        raise ValueError(f"panel dimensions must be positive, got {args.panel_w}x{args.panel_h}")

    args.out.mkdir(parents=True, exist_ok=True)
    duck = load_monolith_duck(args.duck)

    manifest_lines = []
    for name, portrait in (("landscape", False), ("portrait", True)):
        upright = render_upright(
            duck,
            portrait=portrait,
            panel_w=args.panel_w,
            panel_h=args.panel_h,
        )
        native = to_native_panel(
            upright,
            portrait=portrait,
            panel_w=args.panel_w,
            panel_h=args.panel_h,
            landscape_rot=args.landscape_rot,
        )

        emitted: list[Path] = []
        splash_bytes: bytes | None = None
        if args.splash_format == "qcom-rle24":
            splash_bytes = build_splash_payload(
                native,
                panel_w=args.panel_w,
                panel_h=args.panel_h,
            )
            splash_path = args.out / f"splash-{name}.bin"
            splash_path.write_bytes(splash_bytes)
            emitted.append(splash_path)

        fb0_raw = encode_fb0_bgrx(
            native,
            panel_w=args.panel_w,
            panel_h=args.panel_h,
        )
        fb0_path = args.out / f"fb0-{name}.bgrx.gz"
        with fb0_path.open("wb") as raw_f, gzip.GzipFile(
            filename="", mode="wb", compresslevel=9, fileobj=raw_f, mtime=0
        ) as gz:
            gz.write(fb0_raw)
        emitted.append(fb0_path)

        for p in emitted:
            digest = hashlib.sha256(p.read_bytes()).hexdigest()
            manifest_lines.append(f"{digest}  {p.name}")
            print(f"OK {p.name:24s} {p.stat().st_size:7d} bytes  sha256={digest[:16]}...")

        if args.previews:
            # Verify preview from round-trip decoded SPLASH!! or BGRX32 bytes
            decoded_native = (
                decode_rle24_splash(
                    splash_bytes,
                    panel_w=args.panel_w,
                    panel_h=args.panel_h,
                )
                if splash_bytes is not None
                else decode_fb0_bgrx(fb0_raw, args.panel_w, args.panel_h)
            )
            rot = native_rotation_for_orientation(
                portrait=portrait,
                panel_w=args.panel_w,
                panel_h=args.panel_h,
                landscape_rot=args.landscape_rot,
            )
            inv_transpose = _INV_TRANSPOSE[rot]
            preview = (
                decoded_native
                if inv_transpose is None
                else decoded_native.transpose(inv_transpose)
            )
            preview_path = args.out / f"preview-{name}.png"
            preview.save(preview_path)
            print(f"OK {preview_path.name:24s} {preview.size[0]}x{preview.size[1]}")

    (args.out / "SHA256SUMS").write_text("\n".join(manifest_lines) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
