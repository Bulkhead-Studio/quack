#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# requires-python = ">=3.11,<3.13"
# dependencies = ["numpy", "pillow==10.2.0"]
# ///
"""Deterministic single-source-of-truth generator for Project Quack brand assets.

Reads `brand/tokens.json` and emits all canonical and derived brand artifacts across:
  - `brand/` (SVGs, 1280x320 GitHub hero banner PNG, 512x512 repo avatar PNG)
  - `brand/startup/` (Option 1B `rig.json`, lossless transparent WebP layers,
    48 kHz chime-only `chime.wav`, and standalone/WPE `welcome.html`)
  - `crates/quack-agent/src/companion_web/` (`icon.svg`, `manifest.json`,
    `favicon.ico`, `apple-touch-icon.png`, `icon-192.png`, `icon-512.png`)
  - `ios/QuackCompanion/Resources/Assets.xcassets/AppIcon.appiconset/`

Pillow 10.2 matches the committed image encodings and publishes wheels through Python 3.12.
The banner uses Raqm text shaping. On macOS, install FriBidi and expose
`$(brew --prefix fribidi)/lib` on DYLD_FALLBACK_LIBRARY_PATH for the Pillow wheel.
Pass `--check` in CI or pre-commit to fail if any generated asset has drifted.
"""

from __future__ import annotations

import argparse
import io
import json
import math
import pathlib
import re
import sys
import wave

import numpy as np
from PIL import Image, ImageDraw, ImageFont

ROOT = pathlib.Path(__file__).resolve().parent.parent
BRAND_DIR = ROOT / "brand"
STARTUP_DIR = BRAND_DIR / "startup"
STARTUP_RIG_DIR = STARTUP_DIR / "rig"
COMPANION_WEB = ROOT / "crates" / "quack-agent" / "src" / "companion_web"
IOS_ASSETS = ROOT / "ios" / "QuackCompanion" / "Resources" / "Assets.xcassets"
IOS_APPICON = IOS_ASSETS / "AppIcon.appiconset"
IOS_LAUNCH_MARK = IOS_ASSETS / "LaunchMark.imageset"
SLINT_QUACK_ICONS = ROOT / "crates" / "spike-ui" / "ui" / "design" / "icons" / "quack"
FONTS_DIR = ROOT / "crates" / "spike-ui" / "fixtures" / "fonts"

RATE = 48_000


def hex_to_rgba(color: str, alpha: int = 255) -> tuple[int, int, int, int]:
    h = color.lstrip("#")
    return (int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16), alpha)


def parse_svg_cubic_path(path_d: str, samples_per_curve: int = 28) -> list[tuple[float, float]]:
    """Sample a closed M/C/L/Z SVG path into dense sub-pixel vertices."""
    tokens = re.findall(r"[MCLZ]|-?\d+(?:\.\d+)?", path_d)
    pts: list[tuple[float, float]] = []
    i = 0
    cur = (0.0, 0.0)
    cmd = ""
    while i < len(tokens):
        t = tokens[i]
        if t in ("M", "C", "L", "Z"):
            cmd = t
            i += 1
            if cmd == "Z":
                continue
        if cmd == "M":
            x, y = float(tokens[i]), float(tokens[i + 1])
            i += 2
            cur = (x, y)
            pts.append(cur)
            cmd = "L"
        elif cmd == "L":
            x, y = float(tokens[i]), float(tokens[i + 1])
            i += 2
            cur = (x, y)
            pts.append(cur)
        elif cmd == "C":
            x1, y1 = float(tokens[i]), float(tokens[i + 1])
            x2, y2 = float(tokens[i + 2]), float(tokens[i + 3])
            x3, y3 = float(tokens[i + 4]), float(tokens[i + 5])
            i += 6
            x0, y0 = cur
            for s in range(1, samples_per_curve + 1):
                u = s / samples_per_curve
                mu = 1.0 - u
                bx = (mu**3) * x0 + 3 * (mu**2) * u * x1 + 3 * mu * (u**2) * x2 + (u**3) * x3
                by = (mu**3) * y0 + 3 * (mu**2) * u * y1 + 3 * mu * (u**2) * y2 + (u**3) * y3
                pts.append((bx, by))
            cur = (x3, y3)
    return pts


def rasterize_mark(
    verts: list[tuple[float, float]],
    size: int,
    fill_hex: str,
    bg_hex: str | None = None,
    scale: float = 1.0,
    ss: int = 4,
) -> Image.Image:
    """Render supersampled anti-aliased RGBA image of the pure duck monolith."""
    hi = size * ss
    bg = hex_to_rgba(bg_hex, 255) if bg_hex else (0, 0, 0, 0)
    img = Image.new("RGBA", (hi, hi), bg)
    draw = ImageDraw.Draw(img)
    factor = (hi / 256.0) * scale
    offset = (hi - 256.0 * factor) * 0.5
    poly = [(x * factor + offset, y * factor + offset) for (x, y) in verts]
    draw.polygon(poly, fill=hex_to_rgba(fill_hex, 255))
    return img.resize((size, size), Image.Resampling.LANCZOS)


def rasterize_glow_webp(size: int, color_hex: str) -> bytes:
    """Soft radial ambient bloom for the QuackRigPlayer startup rig."""
    y, x = np.mgrid[0:size, 0:size].astype(np.float32)
    cx = (size - 1) * 0.5
    cy = (size - 1) * 0.5
    r = np.hypot(x - cx, y - cy) / (size * 0.46)
    alpha = np.clip(1.0 - r, 0.0, 1.0) ** 2.2 * 0.16 * 255.0
    rgb = hex_to_rgba(color_hex, 255)[:3]
    arr = np.zeros((size, size, 4), dtype=np.uint8)
    arr[..., 0] = rgb[0]
    arr[..., 1] = rgb[1]
    arr[..., 2] = rgb[2]
    arr[..., 3] = np.clip(np.round(alpha), 0, 255).astype(np.uint8)
    buf = io.BytesIO()
    Image.fromarray(arr, mode="RGBA").save(buf, format="WEBP", lossless=True, method=6)
    return buf.getvalue()


def img_to_png_bytes(img: Image.Image, rgb_opaque: bool = False) -> bytes:
    out = img.convert("RGB") if rgb_opaque else img
    buf = io.BytesIO()
    out.save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def img_to_webp_bytes(img: Image.Image) -> bytes:
    buf = io.BytesIO()
    img.save(buf, format="WEBP", lossless=True, method=6)
    return buf.getvalue()


def build_favicon_ico(verts: list[tuple[float, float]], fill_hex: str, bg_hex: str, scale: float) -> bytes:
    """Build multi-size ICO (16, 32, 48) directly from crisp supersampled renders."""
    base = rasterize_mark(verts, 256, fill_hex, bg_hex=bg_hex, scale=scale, ss=4).convert("RGBA")
    buf = io.BytesIO()
    base.save(buf, format="ICO", sizes=[(16, 16), (32, 32), (48, 48)])
    return buf.getvalue()


def build_banner_png(tokens: dict, verts: list[tuple[float, float]]) -> bytes:
    """Render 1280x320 (4:1) unified README hero banner PNG using bundled DM Sans fonts."""
    w, h = 1280, 320
    rx = int(tokens["radii"]["card"])
    ivory = tokens["colors"]["ivory"]
    edge = tokens["colors"]["surface_pressed"]

    # Subtle obsidian-to-black radial surface + warm alabaster aura matching quack-banner.svg
    y, x = np.mgrid[0:h, 0:w].astype(np.float32)
    d = np.clip(np.hypot((x - w * 0.28) / (w * 0.88), (y - h * 0.32) / (h * 0.88)), 0.0, 1.0)
    c0 = np.array([20.0, 21.0, 26.0], dtype=np.float32)  # #14151a
    c1 = np.array([9.0, 10.0, 13.0], dtype=np.float32)   # #090a0d
    c2 = np.array([0.0, 0.0, 0.0], dtype=np.float32)     # #000000
    t_lo = np.clip(d / 0.55, 0.0, 1.0)[..., None]
    t_hi = np.clip((d - 0.55) / 0.45, 0.0, 1.0)[..., None]
    bg = np.where(d[..., None] <= 0.55, c0 * (1.0 - t_lo) + c1 * t_lo, c1 * (1.0 - t_hi) + c2 * t_hi)

    ad = np.clip(np.hypot((x - w * 0.805) / (w * 0.30), (y - h * 0.50) / (h * 0.30)), 0.0, 1.0)
    aura_alpha = np.where(
        ad <= 0.55,
        0.11 * (1.0 - ad / 0.55) + 0.03 * (ad / 0.55),
        0.03 * (1.0 - (ad - 0.55) / 0.45),
    )[..., None]
    ivory_rgb = np.array(hex_to_rgba(ivory)[:3], dtype=np.float32)
    bg = bg * (1.0 - aura_alpha) + ivory_rgb * aura_alpha

    card = Image.fromarray(np.clip(np.round(bg), 0, 255).astype(np.uint8), mode="RGB").convert("RGBA")

    # Right: sculptural Pure Monolith duck silhouette centered at (1030, 160)
    mark = rasterize_mark(verts, 256, ivory, bg_hex=None, scale=0.92, ss=4)
    card.alpha_composite(mark, (1030 - 128, 160 - 128))

    # Left: pure display wordmark + whisper tagline (same horizontal anchor as quack-banner.svg)
    draw = ImageDraw.Draw(card)
    bold_path = FONTS_DIR / "DMSans-Bold-subset.ttf"
    reg_path = FONTS_DIR / "DMSans-Regular-subset.ttf"
    if bold_path.is_file():
        font_title = ImageFont.truetype(str(bold_path), 88)
    else:
        font_title = ImageFont.load_default()
    if reg_path.is_file():
        font_sub = ImageFont.truetype(str(reg_path), 22)
    else:
        font_sub = ImageFont.load_default()

    title = tokens["brand"]["wordmark"]
    sub = tokens["brand"]["tagline"]
    draw.text((93, 170), title, font=font_title, fill=hex_to_rgba(ivory), anchor="ls")
    draw.text((97, 218), sub, font=font_sub, fill=hex_to_rgba("#8b857b"), anchor="ls")

    # Supersampled rx=18 rounded card clip + subtle 1px edge stroke for dark & light themes
    ss = 4
    mask_hi = Image.new("L", (w * ss, h * ss), 0)
    ImageDraw.Draw(mask_hi).rounded_rectangle(
        [0, 0, w * ss - 1, h * ss - 1], radius=rx * ss, fill=255
    )
    mask = mask_hi.resize((w, h), Image.Resampling.LANCZOS)
    canvas = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    canvas.paste(card, (0, 0), mask)

    border_hi = Image.new("RGBA", (w * ss, h * ss), (0, 0, 0, 0))
    ImageDraw.Draw(border_hi).rounded_rectangle(
        [ss // 2, ss // 2, w * ss - 1 - ss // 2, h * ss - 1 - ss // 2],
        radius=rx * ss,
        outline=hex_to_rgba(edge, 255),
        width=ss,
    )
    canvas.alpha_composite(border_hi.resize((w, h), Image.Resampling.LANCZOS))
    return img_to_png_bytes(canvas, rgb_opaque=False)


def build_startup_chime_wav(tokens: dict) -> bytes:
    """Synthesize Quack's chime-only startup signature (48 kHz 16-bit mono WAV, -9 dBFS).

    Velvet bell-glass fifth bloom (G3 -> D4 -> A4 -> D5), zero speech, modeled on
    `tools/make-sounds.py` soft partials, 5 kHz one-pole low-pass, and short room tail.
    """
    notes = [
        (0.00, 196.00, 1.40, "bell", 0.90),
        (0.09, 293.66, 1.30, "bell", 0.80),
        (0.22, 440.00, 1.15, "glass", 0.58),
        (0.34, 587.33, 1.05, "glass", 0.40),
    ]
    total_len = int(RATE * 1.85)
    buf = np.zeros(total_len, dtype=np.float64)
    for start_s, freq, dur_s, kind, vel in notes:
        n = int(RATE * dur_s)
        t = np.arange(n, dtype=np.float64) / RATE
        attack = 0.009
        env_a = np.minimum(1.0, t / attack)
        partials = (
            [(1.0, 1.0, 2.0), (2.0, 0.30, 3.1), (2.76, 0.12, 4.9)]
            if kind == "bell"
            else [(1.0, 1.0, 2.8), (2.0, 0.12, 6.0), (3.0, 0.04, 10.0)]
        )
        sig = np.zeros(n, dtype=np.float64)
        for ratio, amp, decay in partials:
            sig += amp * np.exp(-decay * t) * np.sin(2.0 * math.pi * freq * ratio * t)
        sig *= vel * env_a
        o = int(start_s * RATE)
        end = min(total_len, o + n)
        buf[o:end] += sig[: end - o]

    # One-pole 5 kHz low-pass + subtle warm room reflections (matching tools/make-sounds.py)
    a = math.exp(-2.0 * math.pi * tokens["audio"]["lowpass_hz"] / RATE)
    y = 0.0
    lp = np.empty_like(buf)
    for idx, v in enumerate(buf):
        y = (1.0 - a) * v + a * y
        lp[idx] = y
    out = np.concatenate([lp, np.zeros(int(RATE * 0.22), dtype=np.float64)])
    for d_ms, g in ((31, 0.16), (47, 0.10)):
        d = int(RATE * d_ms / 1000.0)
        for idx in range(d, len(out)):
            out[idx] += g * out[idx - d]

    peak = max(1e-9, float(np.max(np.abs(out))))
    out = out * (tokens["audio"]["peak_linear"] / peak)
    fi, fo = int(RATE * 0.006), int(RATE * 0.040)
    out[:fi] *= np.linspace(0.0, 1.0, fi)
    # Trim trailing digital silence below -80 dBFS while preserving smooth 40 ms fade-out
    nz = np.where(np.abs(out) >= 1e-4)[0]
    if len(nz) > 0:
        out = out[: min(len(out), int(nz[-1]) + fo + 1)]
    out[-fo:] *= np.linspace(1.0, 0.0, fo)

    pcm16 = np.clip(np.round(out * 32767.0), -32768, 32767).astype("<i2")
    raw = io.BytesIO()
    with wave.open(raw, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(RATE)
        wf.writeframes(pcm16.tobytes())
    return raw.getvalue()


def svg_mark(path_d: str, fill_hex: str) -> str:
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">\n'
        f'  <path d="{path_d}" fill="{fill_hex}"/>\n'
        "</svg>\n"
    )


def svg_icon(path_d: str, fill_hex: str, bg_hex: str, scale: float) -> str:
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">\n'
        f'  <rect width="256" height="256" fill="{bg_hex}"/>\n'
        f'  <g transform="translate(128,128) scale({scale:.2f}) translate(-128,-128)">\n'
        f'    <path d="{path_d}" fill="{fill_hex}"/>\n'
        "  </g>\n"
        "</svg>\n"
    )


def svg_banner(tokens: dict) -> str:
    path_d = tokens["mark"]["path_d"]
    ivory = tokens["colors"]["ivory"]
    edge = tokens["colors"]["surface_pressed"]
    rx = int(tokens["radii"]["card"])
    wordmark = tokens["brand"]["wordmark"]
    tagline = tokens["brand"]["tagline"]
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" width="1280" height="320" viewBox="0 0 1280 320" '
        'role="img" aria-labelledby="quack-title quack-desc">\n'
        f'  <title id="quack-title">{wordmark}</title>\n'
        f'  <desc id="quack-desc">{wordmark} — {tagline}</desc>\n'
        "  <defs>\n"
        '    <radialGradient id="quack-bg" cx="28%" cy="32%" r="88%">\n'
        '      <stop offset="0%" stop-color="#14151a"/>\n'
        '      <stop offset="55%" stop-color="#090a0d"/>\n'
        '      <stop offset="100%" stop-color="#000000"/>\n'
        "    </radialGradient>\n"
        '    <radialGradient id="quack-aura" cx="80.5%" cy="50%" r="30%">\n'
        f'      <stop offset="0%" stop-color="{ivory}" stop-opacity="0.11"/>\n'
        f'      <stop offset="55%" stop-color="{ivory}" stop-opacity="0.03"/>\n'
        f'      <stop offset="100%" stop-color="{ivory}" stop-opacity="0"/>\n'
        "    </radialGradient>\n"
        "  </defs>\n"
        "\n"
        "  <!-- Unified 1280x320 card frame (dark + light theme safe) -->\n"
        f'  <rect x="0.5" y="0.5" width="1279" height="319" rx="{rx}" fill="url(#quack-bg)" stroke="{edge}" stroke-width="1"/>\n'
        f'  <rect x="1" y="1" width="1278" height="318" rx="{rx - 0.5:g}" fill="url(#quack-aura)"/>\n'
        "\n"
        "  <!-- Left: pure display wordmark + whisper tagline -->\n"
        '  <g transform="translate(96 0)">\n'
        f'    <text x="-3" y="170" fill="{ivory}" '
        "font-family=\"DM Sans, -apple-system, BlinkMacSystemFont, 'SF Pro Display', 'Segoe UI', sans-serif\" "
        f'font-size="88" font-weight="700" letter-spacing="-3.2">{wordmark}</text>\n'
        '    <text x="1" y="218" fill="#8b857b" '
        "font-family=\"DM Sans, -apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Segoe UI', sans-serif\" "
        f'font-size="22" font-weight="400" letter-spacing="0.1">{tagline}</text>\n'
        "  </g>\n"
        "\n"
        "  <!-- Right: sculptural Pure Monolith duck silhouette -->\n"
        '  <g transform="translate(1030 160) scale(0.92) translate(-128 -128)">\n'
        f'    <path d="{path_d}" fill="{ivory}"/>\n'
        "  </g>\n"
        "</svg>\n"
    )


def build_startup_rig_json() -> str:
    """Valid Option 1B `RigManifest` v1 loadable by both `character::rig` and `web/rig-player.js`."""
    manifest = {
        "version": 1,
        "id": "startup",
        "archetype": "extra",
        "canvas": [512, 512],
        "content_box": [24.0, 24.0, 488.0, 488.0],
        "parts": {
            "glow": {"file": "rig/glow.webp", "rect": [0.0, 0.0, 512.0, 512.0]},
            "duck": {"file": "rig/duck.webp", "rect": [0.0, 0.0, 512.0, 512.0]},
        },
        "bones": [
            {"id": "root", "parent": None, "pivot": [256.0, 256.0], "z": 0},
            {"id": "glow", "parent": "root", "pivot": [256.0, 256.0], "z": 1, "part": "glow"},
            {"id": "duck_form", "parent": "root", "pivot": [264.0, 300.0], "z": 2, "part": "duck"},
        ],
        "clips": {
            "wake": {
                "fps_cap": 60,
                "duration": 0.9,
                "loop": False,
                "tracks": {
                    "glow": {
                        "scale_x_base": 1.08,
                        "scale_y_base": 1.08,
                        "scale_x_amp": 0.08,
                        "scale_y_amp": 0.08,
                        "scale_hz": 0.7,
                        "audio_scale_y": 0.25,
                        "alpha": 0.92,
                    },
                    "duck_form": {
                        "dy_base": -4.0,
                        "dy_amp": 4.0,
                        "dy_hz": 0.8,
                        "scale_x_base": 1.02,
                        "scale_y_base": 1.02,
                        "audio_dy": -6.0,
                        "audio_scale_y": 0.03,
                        "audio_rot_deg": -1.6,
                        "alpha": 1.0,
                    },
                },
                "fx": [],
            },
            "idle": {
                "fps_cap": 60,
                "duration": 5.0,
                "loop": True,
                "tracks": {
                    "glow": {
                        "scale_x_base": 0.94,
                        "scale_y_base": 0.94,
                        "scale_x_amp": 0.06,
                        "scale_y_amp": 0.06,
                        "scale_hz": 0.2,
                        "audio_scale_y": 0.20,
                        "alpha": 0.55,
                    },
                    "duck_form": {
                        "dy_amp": 3.0,
                        "dy_hz": 0.22,
                        "rot_amp": 0.9,
                        "rot_hz": 0.18,
                        "audio_dy": -5.0,
                        "audio_scale_y": 0.025,
                        "alpha": 1.0,
                    },
                },
                "fx": [],
            },
            "sleep": {
                "fps_cap": 0,
                "duration": 1.0,
                "loop": True,
                "tracks": {
                    "glow": {"alpha": 0.0},
                    "duck_form": {"alpha": 1.0},
                },
                "fx": [],
            },
        },
    }
    return json.dumps(manifest, indent=2) + "\n"


def build_startup_welcome_html(tokens: dict) -> str:
    """Chime-only obsidian startup welcome powered by `QuackRigPlayer` v1 (`web/rig-player.js`)."""
    ivory = tokens["colors"]["ivory"]
    wordmark = tokens["brand"]["wordmark"]
    return f"""<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
  <title>{wordmark}</title>
  <style>
    :root {{
      --bg: #000000;
      --ivory: {ivory};
      --accent: {ivory};
    }}
    *, *::before, *::after {{ box-sizing: border-box; }}
    html, body {{
      margin: 0;
      padding: 0;
      width: 100%;
      height: 100%;
      overflow: hidden;
      background: var(--bg);
      color: var(--ivory);
      font-family: 'DM Sans', -apple-system, BlinkMacSystemFont, sans-serif;
      -webkit-font-smoothing: antialiased;
    }}
    .stage {{
      position: relative;
      width: 100%;
      height: 100%;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      background: var(--bg);
      transition: opacity 650ms cubic-bezier(0.22, 1.0, 0.36, 1.0);
    }}
    .stage.fade-out {{ opacity: 0; }}
    canvas {{
      width: min(300px, 42vmin);
      height: min(300px, 42vmin);
      display: block;
    }}
    .wordmark {{
      margin-top: 10px;
      font-size: 32px;
      font-weight: 600;
      letter-spacing: -0.035em;
      color: var(--ivory);
      opacity: 0;
      transform: translateY(6px);
      transition: opacity 520ms ease, transform 520ms cubic-bezier(0.22, 1.0, 0.36, 1.0);
    }}
    .wordmark.visible {{
      opacity: 1;
      transform: translateY(0);
    }}
  </style>
</head>
<body>
  <main class="stage" id="stage">
    <canvas id="rig" width="512" height="512" aria-label="{wordmark}"></canvas>
    <div class="wordmark" id="wordmark">{wordmark}</div>
  </main>
  <script src="../../web/rig-player.js"></script>
  <script>
    (function () {{
      "use strict";
      var canvas = document.getElementById("rig");
      var wordmark = document.getElementById("wordmark");
      var stage = document.getElementById("stage");
      var player = new window.QuackRigPlayer(canvas, {{ background: "#000000" }});

      function playChimeOnly() {{
        if (window.quack && typeof window.quack.sfx === "function") {{
          window.quack.sfx("startup_chime");
          return;
        }}
        var audio = new Audio("chime.wav");
        audio.volume = 0.85;
        audio.play().catch(function () {{}});
      }}

      player.load("rig.json").then(function () {{
        player.start();
        player.setClip("wake");
        playChimeOnly();
        setTimeout(function () {{
          wordmark.classList.add("visible");
          player.setClip("idle");
        }}, 220);
        setTimeout(function () {{
          stage.classList.add("fade-out");
          if (window.quack && typeof window.quack.emit === "function") {{
            window.quack.emit("state", {{ action: "startup_handoff" }});
          }}
        }}, 1120);
        setTimeout(function () {{
          if (window.quack && typeof window.quack.emit === "function") {{
            window.quack.emit("state", {{ action: "startup_complete" }});
          }}
        }}, 1720);
      }});

      stage.addEventListener("click", function () {{
        player.setClip("wake");
        playChimeOnly();
        setTimeout(function () {{ player.setClip("idle"); }}, 850);
      }});
    }})();
  </script>
</body>
</html>
"""


def build_companion_manifest(tokens: dict) -> str:
    citrus = tokens["palettes"]["citrus"]
    manifest = {
        "name": f"{tokens['brand']['name']} Companion",
        "short_name": tokens["brand"]["short_name"],
        "description": "Local household companion for Project Quack display, photos, stage, and accounts.",
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "background_color": citrus["plate_upper"],
        "theme_color": citrus["screen_bg"],
        "icons": [
            {
                "src": "/icon.svg",
                "sizes": "any",
                "type": "image/svg+xml",
                "purpose": "any maskable",
            },
            {
                "src": "/icon-192.png",
                "sizes": "192x192",
                "type": "image/png",
                "purpose": "any maskable",
            },
            {
                "src": "/icon-512.png",
                "sizes": "512x512",
                "type": "image/png",
                "purpose": "any maskable",
            },
        ],
    }
    return json.dumps(manifest, indent=2) + "\n"


def rasterize_ios_appicon(
    verts: list[tuple[float, float]],
    size: int,
    fill_hex: str,
    bg_top_hex: str,
    bg_bottom_hex: str,
    glow_hex: str | None = None,
    glow_strength: float = 0.0,
    scale: float = 0.72,
    ss: int = 4,
) -> Image.Image:
    """Render deterministic Citrus Espresso / Dark / Tinted iOS App Icon (1024x1024)."""
    y, x = np.mgrid[0:size, 0:size].astype(np.float32) / float(max(size - 1, 1))
    # Subtle 155-degree diagonal plate gradient for tactile hardware depth
    grad = np.clip(0.32 * x + 0.68 * y, 0.0, 1.0)
    top_rgb = np.array(hex_to_rgba(bg_top_hex)[:3], dtype=np.float32)
    bot_rgb = np.array(hex_to_rgba(bg_bottom_hex)[:3], dtype=np.float32)
    bg = top_rgb * (1.0 - grad[..., None]) + bot_rgb * grad[..., None]

    if glow_hex and glow_strength > 0.0:
        dist = np.hypot((x - 0.5) / 0.44, (y - 0.48) / 0.44)
        bloom = (np.clip(1.0 - dist, 0.0, 1.0) ** 2.1) * glow_strength
        glow_rgb = np.array(hex_to_rgba(glow_hex)[:3], dtype=np.float32)
        bg = bg * (1.0 - bloom[..., None]) + glow_rgb * bloom[..., None]

    canvas = Image.fromarray(np.clip(np.round(bg), 0, 255).astype(np.uint8), mode="RGB").convert("RGBA")
    mark = rasterize_mark(verts, size, fill_hex, bg_hex=None, scale=scale, ss=ss)
    canvas.alpha_composite(mark, (0, 0))
    return canvas


def build_ios_assets_root_json() -> str:
    return json.dumps({"info": {"author": "xcode", "version": 1}}, indent=2) + "\n"


def build_ios_appicon_contents_json() -> str:
    return (
        json.dumps(
            {
                "images": [
                    {
                        "filename": "AppIcon-1024.png",
                        "idiom": "universal",
                        "platform": "ios",
                        "size": "1024x1024",
                    },
                    {
                        "appearances": [{"appearance": "luminosity", "value": "dark"}],
                        "filename": "AppIcon-Dark-1024.png",
                        "idiom": "universal",
                        "platform": "ios",
                        "size": "1024x1024",
                    },
                    {
                        "appearances": [{"appearance": "luminosity", "value": "tinted"}],
                        "filename": "AppIcon-Tinted-1024.png",
                        "idiom": "universal",
                        "platform": "ios",
                        "size": "1024x1024",
                    },
                ],
                "info": {"author": "xcode", "version": 1},
            },
            indent=2,
        )
        + "\n"
    )


def build_ios_launch_mark_contents_json() -> str:
    return (
        json.dumps(
            {
                "images": [
                    {
                        "filename": "LaunchMark.svg",
                        "idiom": "universal",
                    }
                ],
                "info": {"author": "xcode", "version": 1},
                "properties": {
                    "preserves-vector-representation": True,
                },
            },
            indent=2,
        )
        + "\n"
    )


def generate_all(tokens: dict) -> dict[pathlib.Path, bytes]:
    c = tokens["colors"]
    citrus = tokens["palettes"]["citrus"]
    path_d = tokens["mark"]["path_d"]
    safe_scale = float(tokens["mark"]["icon_safe_scale"])
    verts = parse_svg_cubic_path(path_d)

    # Raster icons
    icon_180 = img_to_png_bytes(rasterize_mark(verts, 180, c["ivory"], bg_hex=c["obsidian"], scale=safe_scale), rgb_opaque=True)
    icon_192 = img_to_png_bytes(rasterize_mark(verts, 192, c["ivory"], bg_hex=c["obsidian"], scale=safe_scale), rgb_opaque=True)
    icon_512 = img_to_png_bytes(rasterize_mark(verts, 512, c["ivory"], bg_hex=c["obsidian"], scale=safe_scale), rgb_opaque=True)
    # Branding A (Citrus Espresso): warm tactile Citrus plate + Butter Pure Monolith Duck
    ios_icon_default = img_to_png_bytes(
        rasterize_ios_appicon(
            verts,
            1024,
            fill_hex=citrus["butter"],
            bg_top_hex=citrus["raised_bg"],
            bg_bottom_hex=citrus["plate_lower"],
            glow_hex=citrus["butter"],
            glow_strength=0.065,
            scale=0.72,
        ),
        rgb_opaque=True,
    )
    ios_icon_dark = img_to_png_bytes(
        rasterize_ios_appicon(
            verts,
            1024,
            fill_hex=citrus["butter"],
            bg_top_hex=citrus["plate_upper"],
            bg_bottom_hex=citrus["plate_hinge"],
            glow_hex=citrus["butter"],
            glow_strength=0.05,
            scale=0.72,
        ),
        rgb_opaque=True,
    )
    ios_icon_tinted = img_to_png_bytes(
        rasterize_ios_appicon(
            verts,
            1024,
            fill_hex="#ffffff",
            bg_top_hex="#262626",
            bg_bottom_hex="#141414",
            scale=0.72,
        ),
        rgb_opaque=True,
    )
    ios_launch_mark_svg = (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="112" height="112" viewBox="0 0 256 256">\n'
        f'  <path d="{path_d}" fill="{citrus["butter"]}"/>\n'
        f'</svg>\n'
    ).encode("utf-8")
    favicon_ico = build_favicon_ico(verts, c["ivory"], c["obsidian"], safe_scale)
    banner_png = build_banner_png(tokens, verts)

    # Startup rig WebP parts + chime-only WAV
    duck_webp = img_to_webp_bytes(rasterize_mark(verts, 512, c["ivory"], bg_hex=None, scale=1.0))
    glow_webp = rasterize_glow_webp(512, c["ivory"])
    chime_wav = build_startup_chime_wav(tokens)

    icon_svg_bytes = svg_icon(path_d, c["ivory"], c["obsidian"], safe_scale).encode("utf-8")

    return {
        # Canonical brand/ kit
        BRAND_DIR / "quack-mark.svg": svg_mark(path_d, c["ivory"]).encode("utf-8"),
        BRAND_DIR / "quack-mark-gold.svg": svg_mark(path_d, c["gold"]).encode("utf-8"),
        BRAND_DIR / "quack-mark-dark.svg": svg_mark(path_d, c["ink"]).encode("utf-8"),
        BRAND_DIR / "quack-icon.svg": icon_svg_bytes,
        BRAND_DIR / "quack-banner.svg": svg_banner(tokens).encode("utf-8"),
        BRAND_DIR / "quack-banner.png": banner_png,
        BRAND_DIR / "repo-avatar-512.png": icon_512,
        # Startup welcome (QuackRigPlayer v1 + chime-only)
        STARTUP_DIR / "rig.json": build_startup_rig_json().encode("utf-8"),
        STARTUP_RIG_DIR / "duck.webp": duck_webp,
        STARTUP_RIG_DIR / "glow.webp": glow_webp,
        STARTUP_DIR / "chime.wav": chime_wav,
        STARTUP_DIR / "welcome.html": build_startup_welcome_html(tokens).encode("utf-8"),
        # Local Web Companion PWA
        COMPANION_WEB / "icon.svg": icon_svg_bytes,
        COMPANION_WEB / "manifest.json": build_companion_manifest(tokens).encode("utf-8"),
        COMPANION_WEB / "favicon.ico": favicon_ico,
        COMPANION_WEB / "apple-touch-icon.png": icon_180,
        COMPANION_WEB / "icon-192.png": icon_192,
        COMPANION_WEB / "icon-512.png": icon_512,
        # iOS Companion Asset Catalog (Branding A: Citrus Espresso + Dark/Tinted + LaunchMark)
        IOS_ASSETS / "Contents.json": build_ios_assets_root_json().encode("utf-8"),
        IOS_APPICON / "Contents.json": build_ios_appicon_contents_json().encode("utf-8"),
        IOS_APPICON / "AppIcon-1024.png": ios_icon_default,
        IOS_APPICON / "AppIcon-Dark-1024.png": ios_icon_dark,
        IOS_APPICON / "AppIcon-Tinted-1024.png": ios_icon_tinted,
        IOS_LAUNCH_MARK / "Contents.json": build_ios_launch_mark_contents_json().encode("utf-8"),
        IOS_LAUNCH_MARK / "LaunchMark.svg": ios_launch_mark_svg,
        # Native Slint startup & brand glyph
        SLINT_QUACK_ICONS / "brand-duck.svg": svg_mark(path_d, c["ivory"]).encode("utf-8"),
    }


def _assets_equal(path: pathlib.Path, expected: bytes) -> bool:
    if not path.is_file():
        return False
    actual = path.read_bytes()
    if actual == expected:
        return True
    # Different libwebp/zlib builds across Debian/macOS can pack lossless rasters into
    # slightly different byte lengths while decoding to bit-exact identical RGBA pixels.
    if path.suffix.lower() in {".png", ".webp"}:
        try:
            with Image.open(io.BytesIO(actual)) as a_im, Image.open(io.BytesIO(expected)) as e_im:
                if a_im.format != e_im.format or a_im.size != e_im.size or a_im.mode != e_im.mode:
                    return False
                return bool(np.array_equal(np.asarray(a_im.convert("RGBA")), np.asarray(e_im.convert("RGBA"))))
        except Exception:
            return False
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description="Sync Project Quack brand assets from brand/tokens.json.")
    parser.add_argument("--check", action="store_true", help="Verify derived assets match brand/tokens.json without writing.")
    parser.add_argument(
        "--scope",
        choices=("all", "ios"),
        default="all",
        help="Limit generation/checking to all assets or only iOS asset catalog outputs.",
    )
    args = parser.parse_args()

    tokens = json.loads((BRAND_DIR / "tokens.json").read_text(encoding="utf-8"))
    outputs = generate_all(tokens)
    if args.scope == "ios":
        outputs = {p: b for p, b in outputs.items() if IOS_ASSETS in p.parents}

    drifted = []
    for path, expected in sorted(outputs.items()):
        rel = path.relative_to(ROOT)
        if args.check:
            if not _assets_equal(path, expected):
                drifted.append(str(rel))
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(expected)
            print(f"wrote {rel} ({len(expected):,} B)")

    if args.check:
        if drifted:
            print("sync-brand-assets: drift detected in:", file=sys.stderr)
            for item in drifted:
                print(f"  - {item}", file=sys.stderr)
            print("Run `./tools/sync-brand-assets.py` to regenerate.", file=sys.stderr)
            return 1
        print(f"sync-brand-assets: ok ({len(outputs)} assets in sync)")
    else:
        print(f"sync-brand-assets: synced {len(outputs)} assets")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
