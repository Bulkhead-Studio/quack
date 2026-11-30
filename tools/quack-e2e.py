#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Unified two-layer silent visual agitation & meaningful-workflow E2E suite.

Runs end-to-end touch, swipe, voice, AudioTap, media, home, camera, and
portrait/landscape workflows against:
  - Layer 1: Headless Docker Simulator (`--mcp http://127.0.0.1:18765/mcp`)
  - Layer 2: Live Unit 01 Hardware over an SSH loopback tunnel (`--unit01`, real `evdev` touch)

Guaranteed 0 dB speaker silence by default via `qa.lease` unless `--allow-speaker-audio`
is explicitly passed (and permitted by the device's quiet-hours interlock).
"""

import argparse
import base64
import contextlib
import http.client
import importlib.util
import io
import json
import math
import os
import re
import runpy
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageStat
from quack_feature_controls import (
    DEFAULT_FEATURE_SEEDS,
    TouchJourney,
    home_control_sequence,
    home_light_and_cover_sequence,
    portrait_timer_sequence,
    timer_cancel_target,
)


class McpClient:
    """Minimal JSON-RPC client for home-companion's loopback MCP server."""

    def __init__(self, url: str):
        self.url = url
        self._id = 0

    def call(self, name: str, timeout: float = 18.0, **arguments):
        self._id += 1
        payload = json.dumps({
            "jsonrpc": "2.0",
            "id": self._id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }).encode("utf-8")
        req = urllib.request.Request(
            self.url,
            data=payload,
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = json.loads(resp.read().decode("utf-8"))
        if "error" in body:
            raise RuntimeError(f"{name} RPC error: {body['error']}")
        result = body.get("result", {})
        structured = result.get("structuredContent")
        if structured is None and result.get("content"):
            structured = json.loads(result["content"][0]["text"])
        if result.get("isError"):
            raise RuntimeError(f"{name} failed: {structured}")
        return structured


def run_volume_hud_checks(client, check, grab, record_clip):
    saved = client.call("speaker.volume", action="status")

    def volume_turn(utterance, arguments, percent, muted):
        turn = client.call(
            "qa.voice_turn", utterance=utterance, speech_ms=180,
            reply="Done.", tool_call={"name": "device_control",
                                      "arguments": {"action": "volume", **arguments}},
        )
        response = dict(turn["tool_responses"]).get("device_control")
        expected = {"percent": percent, "level": (percent + 9) // 10, "muted": muted}
        if response != expected:
            raise AssertionError(f"{utterance!r}: expected {expected}, got {response}")
        return client.call("qa.wait_for", volume_shown=True, speaker_volume_percent=percent,
                           speaker_muted=muted, timeout_ms=1000)["snapshot"]

    try:
        for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
            client.call("display.orientation_set", mode=orientation)
            client.call("qa.wait_for", portrait=orientation == "portrait", state="home",
                        settled=True, timeout_ms=4000)
            client.call("speaker.volume", action="set", value=30)
            client.call("qa.wait_for", volume_shown=False, timeout_ms=3500)
            record_clip(
                f"09-volume-hud-{orientation}", f"Volume HUD · {orientation}",
                lambda: volume_turn("Volume to seven", {"level": 7}, 70, False),
                fps=24, max_frames=32, filmstrip_name=f"09-volume-{orientation}-filmstrip.png",
            )
            grab(f"09-volume-seven-{orientation}", annotate=False, expected_size=size)
            volume_turn("Play quieter", {"mode": "down"}, 60, False)
            volume_turn("Mute", {"mode": "mute"}, 60, True)
            grab(f"09-volume-muted-{orientation}", annotate=False, expected_size=size)
            volume_turn("Unmute", {"mode": "unmute"}, 60, False)
            snap = client.call("qa.wait_for", volume_shown=False, settled=True,
                               timeout_ms=3500)["snapshot"]
            check(f"09-volume-hud-{orientation}", snap["speaker_volume_percent"] == 60
                  and not snap["speaker_muted"], "7→70%, quieter→60%, mute/unmute, HUD dismisses")
    finally:
        client.call("speaker.volume", action="set", value=saved["percent"])
        if saved["muted"]:
            client.call("speaker.volume", action="mute")
        client.call("display.orientation_set", mode="landscape")
        client.call("qa.wait_for", portrait=False, volume_shown=False, timeout_ms=5000)


def check_weather_details(client, dispatch, grab, portrait):
    def elements():
        return client.call("qa.ui_tree")["elements"]

    def tap(prefix):
        target = next(e for e in elements() if e.get("role") == "Button"
                      and e.get("label", "").startswith(prefix))
        client.call("qa.act", action="tap", dispatch=dispatch, ref=target["ref"], settle_ms=160)

    def visible(text):
        return any(e.get("role") == "Text" and text in e.get("label", "") for e in elements())

    size = (800, 1280) if portrait else (1280, 800)
    orientation = "portrait" if portrait else "landscape"
    def forecast_rows(prefix):
        return [e["label"][len(prefix):] for e in elements()
                if e.get("role") == "Button" and e.get("label", "").startswith(prefix)]

    day_prefix = "Daily forecast, "
    days = forecast_rows(day_prefix)
    assert len(days) >= 2, "Need two daily forecast entries for touch replay"

    def daily_page(day):
        tree = elements()
        marker = next((e for e in tree if e.get("label") == "Daily forecast details"), None)
        assert marker, f"Expected a full-screen daily forecast for {day}"
        x, y, w, h = marker["bounds"]
        assert abs(x) <= 1 and abs(y) <= 1 and abs(w - size[0]) <= 1 and abs(h - size[1]) <= 1, (
            f"Daily forecast panel bounds {marker['bounds']} do not fill {size}"
        )
        assert any(e.get("role") == "Text" and e.get("label") == day and e["bounds"][3] >= 48
                   for e in tree), f"Daily forecast heading did not select {day}"
        assert not forecast_rows(day_prefix), "Daily overview stayed mounted behind its details"

    def daily_overview():
        assert client.call("qa.snapshot")["page"] == "weather", "Back left Weather"
        assert not any(e.get("label") == "Daily forecast details" for e in elements()), (
            "Back left daily forecast details open"
        )
        assert forecast_rows(day_prefix) == days, "Back did not restore the same Weather overview"

    tap(day_prefix + days[0])
    grab(f"weather-{orientation}-daily-first", annotate=False, expected_size=size)
    daily_page(days[0])
    tap("View " + days[1])
    daily_page(days[1])
    grab(f"weather-{orientation}-daily", annotate=False, expected_size=size)
    tap("View " + days[0])
    daily_page(days[0])
    tap("Back to Weather")
    daily_overview()
    tap(day_prefix + days[1])
    daily_page(days[1])
    y = size[1] // 2
    client.call("qa.act", action="swipe", dispatch=dispatch,
                points=[[16, y], [224, y]], duration_ms=240, settle_ms=300)
    daily_overview()
    grab(f"weather-{orientation}-daily-back", annotate=False, expected_size=size)

    hour_prefix = "Hourly forecast, "
    hours = forecast_rows(hour_prefix)
    assert len(hours) >= 2, "Need two hourly forecast entries for touch replay"
    tap(hour_prefix + hours[0])
    assert visible(hours[0] + "   "), "First hourly detail did not open"
    tap("Next")
    assert visible(hours[1] + "   "), "Next hourly detail did not open"
    grab(f"weather-{orientation}-hourly", annotate=False, expected_size=size)
    tap("Previous")
    assert visible(hours[0] + "   "), "Previous hourly detail did not return"
    tap("Done")

    tap("Forecast location, ")
    assert visible("set your home city on your phone.")
    tap("Set home city")
    client.call("qa.wait_for", companion_open=True, timeout_ms=4000)
    tap("Done")
    client.call("qa.wait_for", page="weather", companion_open=False, timeout_ms=3000)


def build_unit01_ssh_base(unit_dir: Path) -> tuple[list[str], str]:
    """Return pinned SSH command prefix and target host for Unit 01."""
    ip_file = unit_dir / "debian-ip"
    kh_file = unit_dir / "debian-known-hosts"
    if not ip_file.is_file() or not kh_file.is_file():
        raise RuntimeError(f"Missing Unit 01 SSH credentials in {unit_dir}")
    ip = ip_file.read_text(encoding="utf-8").strip()
    alias = os.environ.get("QUACK_UNIT_HOST_KEY_ALIAS") or unit_dir.resolve().name
    cmd = [
        "ssh",
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10",
        "-o", "ControlPath=none",
        "-o", "StrictHostKeyChecking=yes",
        "-o", f"HostKeyAlias={alias}",
        "-o", "HostKeyAlgorithms=ssh-ed25519",
        "-o", "GlobalKnownHostsFile=/dev/null",
        "-o", f"UserKnownHostsFile={kh_file}",
        "-o", f"HostName={ip}",
    ]
    return cmd, f"root@{alias}"


@contextlib.contextmanager
def unit01_ssh_tunnel(unit_dir: Path):
    """Open an authenticated SSH local port forward to Unit 01's loopback MCP."""
    ssh_base, host = build_unit01_ssh_base(unit_dir)
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        local_port = s.getsockname()[1]

    cmd = [
        *ssh_base,
        "-N",
        "-o", "ExitOnForwardFailure=yes",
        "-L", f"127.0.0.1:{local_port}:127.0.0.1:8765",
        host,
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        url = f"http://127.0.0.1:{local_port}/mcp"
        client = McpClient(url)
        ready = False
        for _ in range(30):
            if proc.poll() is not None:
                err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                raise RuntimeError(f"SSH tunnel exited early: {err.strip()}")
            try:
                client.call("device.status", timeout=2.0)
                ready = True
                break
            except Exception:
                time.sleep(0.2)
        if not ready:
            raise RuntimeError("Timed out waiting for Unit 01 loopback MCP over SSH tunnel")
        yield url, ssh_base, host
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()


def _to_rgb(source) -> Image.Image:
    if isinstance(source, Image.Image):
        return source.convert("RGB")
    if isinstance(source, (Path, str)):
        with Image.open(source) as im:
            return im.convert("RGB")
    if isinstance(source, (bytes, bytearray)):
        with Image.open(io.BytesIO(source)) as im:
            return im.convert("RGB")
    raise TypeError(f"Unsupported image source type: {type(source)}")


def mean_abs_pixel_diff(img_a, img_b) -> float:
    """Return mean absolute per-channel RGB difference (0..255) between two frames."""
    a = _to_rgb(img_a)
    b = _to_rgb(img_b)
    if a.size != b.size:
        b = b.resize(a.size, Image.Resampling.BILINEAR)
    diff = ImageChops.difference(a, b)
    stat = ImageStat.Stat(diff)
    return sum(stat.mean) / 3.0


def rgb_channel_stddevs(source) -> tuple[float, float, float]:
    """Return (R, G, B) standard deviations for an image."""
    stat = ImageStat.Stat(_to_rgb(source))
    return float(stat.stddev[0]), float(stat.stddev[1]), float(stat.stddev[2])


LEGACY_GOLD_RGBS: tuple[tuple[int, int, int], ...] = (
    (0xD4, 0xAB, 0x63),  # legacy #d4ab63
    (0xDF, 0xB4, 0x6C),  # legacy #dfb46c (allowed only in amber preset / semantic art)
)

ACCENT_PRESET_RGBS: dict[str, tuple[int, int, int]] = {
    "ivory": (0xEF, 0xE9, 0xDF),
    "sage": (0x7C, 0xC4, 0xA0),
    "glacier": (0x84, 0xB8, 0xE8),
    "amber": (0xDF, 0xB4, 0x6C),
    "terracotta": (0xE0, 0x86, 0x6C),
}


def count_matching_rgb_pixels(source, target_rgb: tuple[int, int, int], tol: int = 8) -> int:
    """Count RGB pixels within +/- `tol` per channel of `target_rgb`."""
    img = _to_rgb(source)
    tr, tg, tb = target_rgb
    data = img.tobytes()
    matches = 0
    for idx in range(0, len(data), 3):
        if (
            abs(data[idx] - tr) <= tol
            and abs(data[idx + 1] - tg) <= tol
            and abs(data[idx + 2] - tb) <= tol
        ):
            matches += 1
    return matches


def count_stray_legacy_gold_pixels(source, tol: int = 6) -> int:
    """Count pixels matching legacy #d4ab63 or #dfb46c gold in default-ivory captures."""
    img = _to_rgb(source)
    data = img.tobytes()
    matches = 0
    for idx in range(0, len(data), 3):
        r, g, b = data[idx], data[idx + 1], data[idx + 2]
        for tr, tg, tb in LEGACY_GOLD_RGBS:
            if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
                matches += 1
                break
    return matches


def measure_ivory_mark_box(source, y_max: int | None = None, y_min: int = 0) -> dict | None:
    """Measure bounding box and centroid of the bright Warm Ivory duck mark."""
    img = _to_rgb(source)
    w, h = img.size
    limit_y = min(h, y_max) if y_max is not None else h
    raw = img.crop((0, 0, w, limit_y)).tobytes()
    min_x, min_y = w, limit_y
    max_x, max_y = -1, -1
    sum_x = 0
    sum_y = 0
    count = 0
    for y in range(y_min, limit_y):
        row_off = y * w * 3
        for x in range(w):
            i = row_off + x * 3
            if raw[i] >= 180 and raw[i + 1] >= 170 and raw[i + 2] >= 160:
                if x < min_x:
                    min_x = x
                if x > max_x:
                    max_x = x
                if y < min_y:
                    min_y = y
                if y > max_y:
                    max_y = y
                sum_x += x
                sum_y += y
                count += 1
    if count == 0:
        return None
    return {
        "x": min_x,
        "y": min_y,
        "w": max_x - min_x + 1,
        "h": max_y - min_y + 1,
        "cx": sum_x / count,
        "cy": sum_y / count,
        "pixels": count,
    }


def _load_boot_splash_module():
    splash_script = Path(__file__).resolve().parent / "build-boot-splash.py"
    spec = importlib.util.spec_from_file_location("quack_build_boot_splash", splash_script)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {splash_script}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def audit_transition_frames(frames_png_b64: list[str]) -> dict:
    """Detect screen-transition flashes (black dips, bright spikes, or 1-frame flicker reversals)."""
    lums: list[float] = []
    lit_ratios: list[float] = []
    for b64 in frames_png_b64:
        img = _to_rgb(base64.b64decode(b64)).convert("L")
        lums.append(float(ImageStat.Stat(img).mean[0]))
        hist = img.histogram()
        total = max(1, img.width * img.height)
        lit_ratios.append(sum(hist[12:]) / total)

    if len(lums) < 2:
        return {
            "frames": len(lums),
            "black_dips": 0,
            "bright_spikes": 0,
            "flicker_reversals": 0,
            "min_lum": round(min(lums), 2) if lums else 0.0,
            "max_lum": round(max(lums), 2) if lums else 0.0,
            "ok": False,
        }

    endpoints_lit = lit_ratios[0] >= 0.004 and lit_ratios[-1] >= 0.004
    black_dips = sum(1 for r in lit_ratios[1:-1] if endpoints_lit and r < 0.002)
    lum_ceiling = max(lums[0], lums[-1]) + 6.0
    bright_spikes = sum(1 for lum in lums[1:-1] if lum > lum_ceiling)
    flicker_reversals = 0
    for idx in range(1, len(lums) - 1):
        d1 = lums[idx] - lums[idx - 1]
        d2 = lums[idx + 1] - lums[idx]
        if abs(d1) > 5.0 and abs(d2) > 5.0 and (d1 * d2) < 0:
            flicker_reversals += 1

    return {
        "frames": len(lums),
        "black_dips": black_dips,
        "bright_spikes": bright_spikes,
        "flicker_reversals": flicker_reversals,
        "min_lum": round(min(lums), 2),
        "max_lum": round(max(lums), 2),
        "ok": black_dips == 0 and bright_spikes == 0 and flicker_reversals == 0,
    }


def audit_drag_smoothness(
    frames_png_b64: list[str],
    *,
    max_step_path_share: float = 0.42,
    max_top2_path_share: float = 0.68,
    min_first_half_share: float = 0.22,
    min_active_steps: int = 4,
    max_oscillations: int = 0,
    min_path_len: float = 2.0,
) -> dict:
    """Audit live drag/swipe filmstrip frames via arc-length pacing and triangle-inequality oscillation detection."""
    imgs = [_to_rgb(base64.b64decode(b64)) for b64 in frames_png_b64]
    if len(imgs) < 4:
        return {
            "ok": False,
            "frames": len(imgs),
            "path_len": 0.0,
            "active_steps": 0,
            "max_step_path_share": 0.0,
            "top2_path_share": 0.0,
            "first_half_share": 0.0,
            "oscillations": 0,
            "black_dips": 0,
            "flicker_reversals": 0,
            "shares": [],
        }

    step_diffs = [mean_abs_pixel_diff(imgs[i], imgs[i + 1]) for i in range(len(imgs) - 1)]
    path_len = sum(step_diffs)
    denom = max(0.01, path_len)
    step_shares = [s / denom for s in step_diffs]
    active_idx = [i for i, sh in enumerate(step_shares) if sh >= 0.025]
    active_steps = len(active_idx)
    max_step_val = max(step_shares)
    top2_val = sum(sorted(step_shares, reverse=True)[:2])
    if len(active_idx) >= 2:
        mid = active_idx[0] + (active_idx[-1] - active_idx[0] + 1) // 2
        first_half_share = sum(step_shares[active_idx[0]:mid])
    else:
        first_half_share = 0.0

    oscillations = 0
    for i in range(1, len(imgs) - 1):
        dp = step_diffs[i - 1]
        dn = step_diffs[i]
        if dp >= 0.8 and dn >= 0.8:
            dskip = mean_abs_pixel_diff(imgs[i - 1], imgs[i + 1])
            if dskip < 0.80 * max(dp, dn):
                oscillations += 1

    flash = audit_transition_frames(frames_png_b64)
    ok = (
        path_len >= min_path_len
        and active_steps >= min_active_steps
        and max_step_val <= max_step_path_share
        and top2_val <= max_top2_path_share
        and first_half_share >= min_first_half_share
        and oscillations <= max_oscillations
        and flash["black_dips"] == 0
        and flash["flicker_reversals"] == 0
    )
    return {
        "ok": ok,
        "frames": len(imgs),
        "path_len": round(path_len, 3),
        "active_steps": active_steps,
        "max_step_path_share": round(max_step_val, 3),
        "top2_path_share": round(top2_val, 3),
        "first_half_share": round(first_half_share, 3),
        "oscillations": oscillations,
        "black_dips": flash["black_dips"],
        "flicker_reversals": flash["flicker_reversals"],
        "shares": [round(s, 3) for s in step_shares],
    }


def audit_stage_sprite_aspect(snapshot: dict, ui_tree: dict, *, max_rel_err: float = 0.04) -> dict:
    """Verify rendered stage-sprite:<id> bounds preserve active sprite texture aspect ratio."""
    rendered_by_id: dict[str, list] = {}
    for el in ui_tree.get("elements", []):
        if el.get("role") == "Image":
            label = str(el.get("label") or "")
            if label.startswith("stage-sprite:"):
                rendered_by_id[label.split("stage-sprite:", 1)[1]] = el.get("bounds") or []

    checked = 0
    max_err = 0.0
    distorted: list[dict] = []
    for member in snapshot.get("family_sprites", []):
        if member.get("leaving"):
            continue
        mid = str(member.get("id") or "")
        bounds = rendered_by_id.get(mid)
        if not bounds or len(bounds) < 4:
            continue
        rw = float(bounds[2])
        rh = float(bounds[3])
        if rw <= 0.0 or rh <= 0.0:
            continue
        motion_w = float(member.get("motion_w") or 0)
        motion_h = float(member.get("motion_h") or 0)
        if motion_w > 0.0 and motion_h > 0.0:
            tex_w, tex_h = motion_w, motion_h
        else:
            tex_w = float(member.get("sprite_w") or 0)
            tex_h = float(member.get("sprite_h") or 0)
        sx = float(member.get("sx") or 1.0)
        sy = float(member.get("sy") or 1.0)
        if tex_w <= 0.0 or tex_h <= 0.0 or sx <= 0.0 or sy <= 0.0:
            continue
        expected_aspect = (tex_w / tex_h) * (sx / sy)
        if expected_aspect <= 0.0:
            continue
        rendered_aspect = rw / rh
        rel_err = abs(rendered_aspect / expected_aspect - 1.0)
        checked += 1
        if rel_err > max_err:
            max_err = rel_err
        if rel_err > max_rel_err:
            distorted.append({
                "id": mid,
                "tex": [int(tex_w), int(tex_h)],
                "bounds": [round(rw, 1), round(rh, 1)],
                "expected_aspect": round(expected_aspect, 4),
                "rendered_aspect": round(rendered_aspect, 4),
                "rel_err": round(rel_err, 4),
            })

    return {
        "ok": checked > 0 and not distorted,
        "checked": checked,
        "max_rel_err": round(max_err, 4),
        "distorted": distorted,
    }


def collect_unit01_hw_snapshot(ssh_cmd_base: list[str], host: str) -> dict:
    """Read live quack RSS, FDs, threads, and zombie process count on Unit 01."""
    script = r"""
set -euo pipefail
pid=$(systemctl show --property=MainPID --value quack.service)
if [ "${pid:-0}" -le 0 ] 2>/dev/null; then
    pid=$(systemctl show --property=MainPID --value home-companion.service)
fi
test "$pid" -gt 0
echo "PID=$pid"
awk '/^(VmRSS|VmHWM|RssAnon|RssFile|RssShmem|VmSwap|Threads):/ { print $1, $2 }' "/proc/$pid/status"
fds=$(find "/proc/$pid/fd" -mindepth 1 -maxdepth 1 -printf '.' | wc -c)
echo "FDS=$fds"
echo "---PS---"
ps -eo stat=,ppid=,comm=
"""
    res = subprocess.run(
        [*ssh_cmd_base, host, "bash", "-s"],
        input=script,
        text=True,
        capture_output=True,
        timeout=12,
        check=True,
    )
    pid = None
    rss_kb = None
    memory_kb = {}
    threads = None
    fds = None
    zombies = 0
    zombie_lines = []
    in_ps = False
    for raw in res.stdout.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line == "---PS---":
            in_ps = True
            continue
        if not in_ps:
            if line.startswith("PID="):
                val = line.split("=", 1)[1].strip()
                pid = int(val) if val.isdigit() else None
            elif line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
            elif line.partition(":")[0] in {"VmHWM", "RssAnon", "RssFile", "RssShmem", "VmSwap"}:
                key, _, value = line.partition(":")
                memory_kb[key] = int(value.strip())
            elif line.startswith("Threads:"):
                threads = int(line.split()[1])
            elif line.startswith("FDS="):
                fds = int(line.split("=", 1)[1].strip())
        else:
            parts = line.split(None, 2)
            if parts and parts[0].startswith("Z"):
                zombies += 1
                zombie_lines.append(line)
    return {
        "pid": pid,
        "rss_kb": rss_kb,
        "memory_kb": memory_kb,
        "threads": threads,
        "fds": fds,
        "zombies": zombies if in_ps else None,
        "zombie_lines": zombie_lines,
    }


def collect_unit01_journal(ssh_cmd_base: list[str], host: str, *argv: str) -> list[dict]:
    """Fetch structured Unit 01 journal entries without comparing host/device clocks."""
    args = ["journalctl", "-u", "quack.service", "--no-pager", "--output=json", *argv]
    res = subprocess.run(
        [*ssh_cmd_base, host, shlex.join(args)],
        text=True,
        capture_output=True,
        timeout=15,
        check=True,
    )
    return [json.loads(line) for line in res.stdout.splitlines() if line.strip()]


MIN_RENDERED_FRAMES = 30
UNIT01_RSS_LIMIT_MIB = 120  # v1 roadmap and auto-portrait hardware gate.


def audit_unit01_hw_health(pre: dict, post: dict, journal: list[dict], timings: dict) -> list[str]:
    """Validate Unit 01 resource evidence, actual KMS CPU and action timings, and clean logs."""
    issues = []
    valid = {}
    for label, snapshot in (("pre-tour", pre), ("post-tour", post)):
        good = True
        for key in ("pid", "rss_kb", "threads", "fds", "zombies"):
            value = snapshot.get(key)
            if type(value) is not int or value < (0 if key == "zombies" else 1):
                issues.append(f"{label} {key} measurement is missing or invalid")
                good = False
        valid[label] = good
    if all(valid.values()):
        if pre["pid"] != post["pid"]:
            issues.append(f"quack PID changed mid-run ({pre['pid']} -> {post['pid']})")
        rss_delta_mib = (post["rss_kb"] - pre["rss_kb"]) / 1024.0
        if rss_delta_mib > 35.0:
            issues.append(f"VmRSS grew by {rss_delta_mib:.1f} MiB (> 35.0 MiB limit)")
        fd_delta = post["fds"] - pre["fds"]
        if fd_delta > 16:
            issues.append(f"Open FDs grew by {fd_delta} (> 16 limit)")
        thread_delta = post["threads"] - pre["threads"]
        if thread_delta > 8:
            issues.append(f"Thread count grew by {thread_delta} (> 8 limit)")
    for label, snapshot in (("pre-tour", pre), ("post-tour", post)):
        if not valid[label]:
            continue
        rss_mib = snapshot["rss_kb"] / 1024
        if rss_mib >= UNIT01_RSS_LIMIT_MIB:
            issues.append(f"{label} VmRSS={rss_mib:.1f} MiB (requires < {UNIT01_RSS_LIMIT_MIB} MiB)")
        if snapshot["zombies"]:
            issues.append(f"{label} detected {snapshot['zombies']} zombie processes")

    for name, limit in (("max_frame_cpu_ms", 16.6), ("home_open_ms", 600.0),
                        ("character_switch_ms", 250.0), ("rotation_to_portrait_ms", 250.0),
                        ("rotation_to_landscape_ms", 250.0)):
        value = timings.get(name)
        if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
            issues.append(f"{name} measurement is missing or invalid")
        elif value >= limit:
            issues.append(f"{name}={value:.2f} ms (requires < {limit:.1f} ms)")
    frames = timings.get("kms_rendered_frames")
    if type(frames) is not int or frames < MIN_RENDERED_FRAMES:
        issues.append(f"KMS CPU sample requires at least {MIN_RENDERED_FRAMES} successful frames (got {frames})")
    clock_failures = timings.get("kms_cpu_clock_failures")
    if type(clock_failures) is not int or clock_failures != 0:
        issues.append("KMS thread CPU clock was unavailable or failed during sampling")

    messages = [str(entry.get("MESSAGE", "")) for entry in journal]
    body_text = "\n".join(messages)
    severe = sum(
        str(entry.get("PRIORITY", "")) in ("0", "1", "2", "3")
        or re.search(r"\b(?:ERROR|CRITICAL|PANIC)\b", message) is not None
        for entry, message in zip(journal, messages)
    )
    if severe:
        issues.append(f"journal contains {severe} error, critical or panic entries")
    if re.search(r"panicked at", body_text, re.IGNORECASE):
        issues.append("journal contains Rust panic ('panicked at')")
    if re.search(r"not-negotiated", body_text, re.IGNORECASE):
        issues.append("journal contains GStreamer 'not-negotiated'")
    if re.search(r"\b(?:xruns?|underruns?)\b(?!\s*=\s*0\b)", body_text, re.IGNORECASE):
        issues.append("journal contains ALSA xrun/underrun")
    if re.search(r"\b1007\b", body_text):
        issues.append("journal contains WebSocket error 1007")
    ebusy_hits = len(re.findall(r"\bEBUSY\b", body_text))
    if ebusy_hits >= 5:
        issues.append(f"journal contains EBUSY loop ({ebusy_hits} occurrences >= 5)")
    return issues


def build_contact_sheet(out_dir: Path, captures: list[dict]) -> Path:
    """Assemble captured screenshots into a labeled contact sheet PNG."""
    cols = 4
    rows = max(1, (len(captures) + cols - 1) // cols)
    tw, th = 320, 200
    pad = 14
    label_h = 22
    sheet = Image.new("RGB", (pad + cols * (tw + pad), pad + rows * (th + label_h + pad)), "#0d1117")
    draw = ImageDraw.Draw(sheet)

    for idx, cap in enumerate(captures):
        col = idx % cols
        row = idx // cols
        x = pad + col * (tw + pad)
        y = pad + row * (th + label_h + pad)
        status_color = "#7ee787" if not cap.get("issues") else "#ff7b72"
        draw.text((x, y), f"{cap['id']} ({cap['size'][0]}x{cap['size'][1]})", fill=status_color)
        with Image.open(out_dir / cap["file"]) as img:
            rgb = img.convert("RGB")
            rgb.thumbnail((tw, th), Image.Resampling.LANCZOS)
            ox = x + (tw - rgb.width) // 2
            oy = y + label_h + (th - rgb.height) // 2
            sheet.paste(rgb, (ox, oy))
            draw.rectangle([ox - 1, oy - 1, ox + rgb.width, oy + rgb.height], outline="#30363d")

    dest = out_dir / "workflow-contact-sheet.png"
    sheet.save(dest)
    return dest


def _render_hud_frame(
    raw_png_bytes: bytes,
    title: str,
    frame_idx: int,
    total_frames: int,
    elapsed_ms: int,
    page: str,
    rms_dbfs: float,
    audible: bool,
) -> Image.Image:
    canvas = Image.new("RGB", (960, 600), "#0d1117")
    draw = ImageDraw.Draw(canvas)

    # Top HUD bar
    hud_h = 48
    draw.rectangle([0, 0, 960, hud_h], fill="#161b22")
    draw.line([(0, hud_h), (960, hud_h)], fill="#30363d", width=1)
    draw.text((14, 7), title, fill="#f0f6fc")
    draw.text(
        (14, 26),
        f"frame {frame_idx + 1}/{total_frames}  |  {elapsed_ms} ms  |  page: {page}",
        fill="#8b949e",
    )

    # Right-side 0 dB Silence badge + Gold AudioTap meter
    badge_text = "SPEAKER: AUDIBLE" if audible else "SPEAKER: 0 dB MUTED"
    badge_bg = "#6e3814" if audible else "#163b26"
    badge_fg = "#f5aa3c" if audible else "#7ee787"
    draw.rounded_rectangle([612, 11, 766, 37], radius=5, fill=badge_bg, outline=badge_fg)
    draw.text((624, 18), badge_text, fill=badge_fg)

    # Gold AudioTap dBFS meter (-90..0 dBFS)
    bar_x0, bar_y0, bar_x1, bar_y1 = 780, 12, 946, 36
    draw.rounded_rectangle([bar_x0, bar_y0, bar_x1, bar_y1], radius=4, fill="#0d1117", outline="#30363d")
    norm = max(0.0, min(1.0, (float(rms_dbfs) + 90.0) / 90.0))
    fill_w = int((bar_x1 - bar_x0 - 4) * norm)
    if fill_w > 0:
        draw.rectangle([bar_x0 + 2, bar_y0 + 2, bar_x0 + 2 + fill_w, bar_y1 - 2], fill="#f5aa3c")
    draw.text((bar_x0 + 6, bar_y0 + 6), f"TAP {rms_dbfs:+.0f} dBFS", fill="#f0f6fc")

    # Center the recorded frame preserving aspect ratio (supports both 1280x800 & 800x1280).
    with Image.open(io.BytesIO(raw_png_bytes)) as src:
        frame = src.convert("RGB")
        frame.thumbnail((944, 536), Image.Resampling.LANCZOS)
        fx = (960 - frame.width) // 2
        fy = hud_h + (600 - hud_h - frame.height) // 2
        canvas.paste(frame, (fx, fy))
        draw.rectangle([fx - 1, fy - 1, fx + frame.width, fy + frame.height], outline="#30363d")
    return canvas


_HAS_FFMPEG_LIBX264: bool | None = None


def _ffmpeg_has_libx264(ffmpeg_bin: str) -> bool:
    global _HAS_FFMPEG_LIBX264
    if _HAS_FFMPEG_LIBX264 is None:
        if not shutil.which(ffmpeg_bin):
            _HAS_FFMPEG_LIBX264 = False
        else:
            probe = subprocess.run(
                [ffmpeg_bin, "-hide_banner", "-encoders"],
                capture_output=True,
                text=True,
                timeout=5,
            )
            _HAS_FFMPEG_LIBX264 = probe.returncode == 0 and "libx264" in probe.stdout
    return _HAS_FFMPEG_LIBX264


def _encode_png_frames_to_mp4(frames: list[Image.Image], dest: Path, ffmpeg_bin: str, framerate: int = 12):
    dest.parent.mkdir(parents=True, exist_ok=True)
    if _ffmpeg_has_libx264(ffmpeg_bin):
        cmd = [
            ffmpeg_bin,
            "-y",
            "-f", "image2pipe",
            "-vcodec", "png",
            "-framerate", str(framerate),
            "-i", "-",
            "-c:v", "libx264",
            "-preset", "fast",
            "-crf", "23",
            "-pix_fmt", "yuv420p",
            "-movflags", "+faststart",
            str(dest),
        ]
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        assert proc.stdin is not None
        try:
            for frame in frames:
                buf = io.BytesIO()
                frame.save(buf, format="PNG")
                proc.stdin.write(buf.getvalue())
            proc.stdin.close()
        except BrokenPipeError:
            pass
        stderr_bytes = proc.stderr.read() if proc.stderr else b""
        rc = proc.wait(timeout=60)
        if rc != 0:
            err = stderr_bytes.decode("utf-8", errors="replace")
            raise RuntimeError(f"ffmpeg failed ({rc}) encoding {dest}: {err[-500:]}")
        return

    if not shutil.which("gst-launch-1.0"):
        raise RuntimeError(f"Neither {ffmpeg_bin} (with libx264) nor gst-launch-1.0 is available to encode {dest}")

    w, h = frames[0].size
    cmd = [
        "gst-launch-1.0", "-q",
        "fdsrc",
        "!", "rawvideoparse", "format=rgb", f"width={w}", f"height={h}", f"framerate={framerate}/1",
        "!", "videoconvert",
        "!", "video/x-raw,format=I420",
        "!", "x264enc", "tune=zerolatency", "speed-preset=fast",
        "!", "h264parse",
        "!", "mp4mux", "faststart=true",
        "!", "filesink", f"location={dest}",
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    assert proc.stdin is not None
    try:
        for frame in frames:
            rgb = frame if frame.mode == "RGB" else frame.convert("RGB")
            if rgb.size != (w, h):
                rgb = rgb.resize((w, h), Image.Resampling.LANCZOS)
            proc.stdin.write(rgb.tobytes())
        proc.stdin.close()
    except BrokenPipeError:
        pass
    stderr_bytes = proc.stderr.read() if proc.stderr else b""
    rc = proc.wait(timeout=60)
    if rc != 0:
        err = stderr_bytes.decode("utf-8", errors="replace")
        raise RuntimeError(f"gst-launch-1.0 failed ({rc}) encoding {dest}: {err[-500:]}")


def encode_motion_proof_mp4(
    out_dir: Path,
    clips: list[dict],
    audible: bool = False,
    ffmpeg_bin: str = "/usr/bin/ffmpeg",
) -> dict:
    """Encode individual clip MP4s and stitched motion-proof.mp4 with HUD overlays."""
    clips_dir = out_dir / "clips"
    clips_dir.mkdir(parents=True, exist_ok=True)
    stitched_frames: list[Image.Image] = []
    clip_records = []

    for clip in clips:
        raw_frames = clip.get("frames_png_base64") or []
        if not raw_frames:
            continue
        clip_id = clip["id"]
        title = clip.get("title") or clip_id
        rms_list = clip.get("frame_rms_dbfs") or []
        pages = clip.get("frame_pages") or []
        elapsed_list = clip.get("frame_elapsed_ms") or []
        total = len(raw_frames)

        rendered: list[Image.Image] = []
        for idx, b64 in enumerate(raw_frames):
            png_bytes = base64.b64decode(b64)
            rms = float(rms_list[idx]) if idx < len(rms_list) else -90.0
            page = str(pages[idx]) if idx < len(pages) else "unknown"
            elapsed = int(elapsed_list[idx]) if idx < len(elapsed_list) else idx * 80
            rendered.append(
                _render_hud_frame(png_bytes, title, idx, total, elapsed, page, rms, audible)
            )

        clip_fps = int(clip.get("fps") or 12)
        if len(elapsed_list) >= 2:
            span_ms = int(elapsed_list[-1]) - int(elapsed_list[0])
            if span_ms >= 100:
                clip_fps = max(12, min(30, round(1000.0 * (total - 1) / span_ms)))

        clip_path = clips_dir / f"{clip_id}.mp4"
        _encode_png_frames_to_mp4(rendered, clip_path, ffmpeg_bin=ffmpeg_bin, framerate=clip_fps)
        clip_records.append({
            "id": clip_id,
            "title": title,
            "path": str(clip_path),
            "frames": len(rendered),
            "fps": clip_fps,
        })
        stitched_frames.extend(rendered)
        # Hold the final frame 3 ticks so transitions read clearly in the stitched proof video.
        stitched_frames.extend([rendered[-1]] * 3)

    motion_path = out_dir / "motion-proof.mp4"
    if stitched_frames:
        _encode_png_frames_to_mp4(stitched_frames, motion_path, ffmpeg_bin=ffmpeg_bin, framerate=12)

    return {
        "motion_video": str(motion_path) if stitched_frames else None,
        "clips": clip_records,
    }


def stage_lit_ratio(frame, bounds):
    stage = frame.crop(bounds).convert("L")
    return sum(stage.histogram()[23:]) / (stage.width * stage.height)


def build_stage_motion_proof(output: Path, filmstrips: list[tuple[Path, int]]) -> float:
    """Encode the 640×400 thumbs from qa.record without a speaker audio track."""
    frames = []
    for path, count in filmstrips:
        if count < 2:
            raise RuntimeError(f"{path.name}: fewer than two recorded frames")
        with Image.open(path).convert("RGB") as sheet:
            columns = min(4, count)
            if sheet.width != 10 + columns * 650 or sheet.height != 10 + ((count + columns - 1) // columns) * 418:
                raise RuntimeError(f"{path.name}: unexpected stage filmstrip dimensions {sheet.size}")
            for index in range(count):
                x, y = 10 + (index % columns) * 650, 18 + (index // columns) * 418
                frames.append(sheet.crop((x, y, x + 640, y + 400)))
    _encode_png_frames_to_mp4(frames, output, os.environ.get("QUACK_QA_FFMPEG", "/usr/bin/ffmpeg"), framerate=8)
    if not output.is_file() or not output.stat().st_size:
        raise RuntimeError(f"stage encoder did not produce {output.name}")
    return min(stage_lit_ratio(frame, (0, 40, 320, 365)) for frame in frames)


def _build_h264_hls_fixture(
    hls_dir: Path,
    *,
    width: int,
    height: int,
    fps: int,
    segment_count: int,
    playlist_name: str = "h264.m3u8",
    seg_prefix: str = "h264",
    raw_path: Path | None = None,
    timeout_s: float = 30.0,
) -> Path:
    """Encode a finite SMPTE H.264 MPEG-TS HLS playlist with fixed 1s GOP segments."""
    h264_mp4 = hls_dir / f"{seg_prefix}.mp4"
    source = [
        "videotestsrc", f"num-buffers={fps * segment_count}", "pattern=smpte", "horizontal-speed=12",
        "!", f"video/x-raw,format=I420,width={width},height={height},framerate={fps}/1",
    ]
    # Spool the one encode with timestamps, then remux from that
    # complete file. hlssink2 can stall even with a queued tee.
    annex_b = [
        "filesrc", f"location={h264_mp4}", "!", "qtdemux",
        "!", "h264parse", "config-interval=-1",
        "!", "video/x-h264,stream-format=byte-stream,alignment=au", "!",
    ]
    deadline = time.monotonic() + timeout_s
    pipelines = [
        [*source, "!", "x264enc", "tune=zerolatency", "speed-preset=ultrafast",
         "threads=2", f"key-int-max={fps}", "option-string=scenecut=0",
         "!", "h264parse", "!", "mp4mux", "!", "filesink", f"location={h264_mp4}"],
    ]
    if raw_path is not None:
        pipelines.append([*annex_b, "filesink", f"location={raw_path}"])
    pipelines.append([
        *annex_b, "splitmuxsink", "muxer=mpegtsmux",
        f"location={hls_dir}/{seg_prefix}-%05d.ts", "max-size-time=1000000000",
    ])
    for pipeline in pipelines:
        subprocess.run(
            ["gst-launch-1.0", "-q", *pipeline], check=True, capture_output=True, text=True,
            timeout=max(1.0, deadline - time.monotonic()),
        )
    segments = sorted(hls_dir.glob(f"{seg_prefix}-*.ts"))
    if len(segments) != segment_count or any(segment.stat().st_size == 0 for segment in segments):
        raise RuntimeError(f"expected {segment_count} nonempty H.264 transport-stream segments")
    entries = ["#EXTM3U", "#EXT-X-VERSION:3", "#EXT-X-TARGETDURATION:1", "#EXT-X-MEDIA-SEQUENCE:0"]
    for segment in segments:
        entries.extend(("#EXTINF:1.0,", segment.name))
    playlist = hls_dir / playlist_name
    playlist.write_text("\n".join([*entries, "#EXT-X-ENDLIST", ""]), encoding="utf-8")
    return playlist


def _start_camera_fixture_server():
    """Start an in-process HTTP server serving dynamic PNG snapshots and a finite H.264 HLS fixture."""
    counter = {"front": 0, "garden": 0}
    lock = threading.Lock()
    hls_stop = threading.Event()
    hls_tmp = tempfile.TemporaryDirectory(prefix="quack-cam-hls-")
    try:
        hls_dir = Path(hls_tmp.name)
        _build_h264_hls_fixture(
            hls_dir,
            width=640,
            height=360,
            fps=15,
            segment_count=5,
            playlist_name="cam.m3u8",
            seg_prefix="seg",
        )
        hls_assets: dict[str, bytes] = {
            f"/hls/{item.name}": item.read_bytes()
            for item in hls_dir.iterdir()
            if item.name == "cam.m3u8" or (item.name.startswith("seg-") and item.suffix == ".ts")
        }
    except Exception:
        hls_tmp.cleanup()
        raise

    def render_cam_png(label: str, count: int, base_rgb: tuple[int, int, int]) -> bytes:
        img = Image.new("RGB", (640, 360), base_rgb)
        draw = ImageDraw.Draw(img)
        bar_x = (count * 47) % 560
        draw.rectangle([bar_x, 90, bar_x + 80, 270], fill=(245, 170, 60))
        draw.rectangle([20, 20, 620, 72], fill=(16, 20, 28))
        draw.text((34, 38), f"{label}  FRAME #{count}", fill=(240, 246, 252))
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        return buf.getvalue()

    class CamHandler(BaseHTTPRequestHandler):
        def _resolve_response(self, path: str, *, pace: bool = True) -> tuple[bytes, str] | None:
            if path == "/front.png":
                with lock:
                    if pace:
                        counter["front"] += 1
                    count = counter["front"]
                return render_cam_png("FRONT COUNTER", count, (24, 62, 88)), "image/png"
            if path == "/garden.png":
                with lock:
                    if pace:
                        counter["garden"] += 1
                    count = counter["garden"]
                return render_cam_png("GARDEN PATIO", count, (28, 78, 44)), "image/png"
            if path == "/hls/cam.m3u8":
                return hls_assets["/hls/cam.m3u8"], "application/vnd.apple.mpegurl"
            if path in hls_assets:
                # Decode segments 0..1 immediately so status reaches live quickly, then
                # pace later finite VOD segments so polling + capture stay inside the live window.
                if pace:
                    match = re.match(r"^/hls/seg-(\d+)\.ts$", path)
                    if match and int(match.group(1)) >= 2:
                        hls_stop.wait(0.8)
                return hls_assets[path], "video/mp2t"
            return None

        def do_HEAD(self):
            path = self.path.split("?", 1)[0]
            resolved = self._resolve_response(path, pace=False)
            if resolved is None:
                self.send_response(404)
                self.end_headers()
                return
            payload, content_type = resolved
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def do_GET(self):
            path = self.path.split("?", 1)[0]
            resolved = self._resolve_response(path)
            if resolved is None:
                self.send_response(404)
                self.end_headers()
                return
            payload, content_type = resolved
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format, *args):
            return

    class _CameraFixtureServer(ThreadingHTTPServer):
        def server_close(self):
            hls_stop.set()
            try:
                super().server_close()
            finally:
                hls_tmp.cleanup()

    server = _CameraFixtureServer(("127.0.0.1", 0), CamHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, server.server_address[1]


SOFTWARE_GST_RANK = (
    "v4l2h264dec:NONE,v4l2vp9dec:NONE,v4l2h265dec:NONE,"
    "v4l2mpeg4dec:NONE,nvv4l2decoder:NONE"
)


def _run_vp9_rank_check(check_fn):
    """Verify GST_PLUGIN_FEATURE_RANK prevents hardware v4l2*dec autoplugging for VP9."""
    with tempfile.TemporaryDirectory(prefix="quack-vp9-") as tmp:
        webm = Path(tmp) / "test-vp9.webm"
        enc = subprocess.run(
            [
                "gst-launch-1.0", "-q",
                "videotestsrc", "num-buffers=12", "pattern=smpte",
                "!", "video/x-raw,width=640,height=360,framerate=15/1",
                "!", "vp9enc", "!", "webmmux", "!", "filesink", f"location={webm}",
            ],
            capture_output=True,
            text=True,
            timeout=25,
        )
        if enc.returncode != 0 or not webm.is_file():
            check_fn("06-gate1-vp9-feature-rank", False, f"vp9 encode failed: {enc.stderr.strip()}")
            return

        env = os.environ.copy()
        env["GST_PLUGIN_FEATURE_RANK"] = SOFTWARE_GST_RANK
        env["GST_DEBUG"] = "GST_ELEMENT_FACTORY:4"
        dec = subprocess.run(
            [
                "gst-launch-1.0",
                "playbin", f"uri=file://{webm}",
                "video-sink=videoconvert ! video/x-raw,format=NV12 ! fakesink",
                "audio-sink=fakesink",
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=25,
        )
        combined = (dec.stdout or "") + "\n" + (dec.stderr or "")
        no_v4l2 = ("v4l2vp9dec" not in combined) and ("v4l2h264dec" not in combined)
        sw_vp9 = ("vp9dec" in combined) or ("avdec_vp9" in combined)
        check_fn(
            "06-gate1-vp9-feature-rank",
            dec.returncode == 0 and no_v4l2 and sw_vp9,
            f"rc={dec.returncode} no_v4l2={no_v4l2} sw_vp9={sw_vp9}",
        )


def _make_vp9_hls(directory: Path, source: list[str]) -> Path:
    """Wrap GStreamer's one-second VP9 MP4 fragments in a local VOD playlist."""
    mp4 = directory / "vp9.mp4"
    subprocess.run(
        ["gst-launch-1.0", "-q", *source, "!", "vp9enc", "deadline=1",
         "keyframe-max-dist=24", "!", "vp9parse", "!", "mp4mux",
         "fragment-duration=1000", "streamable=true", "!", "filesink",
         f"location={mp4}"],
        check=True, capture_output=True, text=True, timeout=45,
    )
    data = mp4.read_bytes()
    offset = 0
    fragments = []
    while offset + 8 <= len(data):
        size = int.from_bytes(data[offset:offset + 4], "big")
        if size < 8 or offset + size > len(data):
            raise ValueError("invalid VP9 fixture MP4 box")
        if data[offset + 4:offset + 8] == b"moof":
            fragments.append(offset)
        offset += size
    if not fragments or offset != len(data):
        raise ValueError("missing VP9 fixture MP4 fragments")
    (directory / "init.mp4").write_bytes(data[:fragments[0]])
    entries = [
        "#EXTM3U", "#EXT-X-VERSION:7", "#EXT-X-TARGETDURATION:1",
        "#EXT-X-MEDIA-SEQUENCE:0", '#EXT-X-MAP:URI="init.mp4"',
    ]
    for index, (start, end) in enumerate(zip(fragments, fragments[1:] + [offset])):
        segment = f"vp9-{index}.m4s"
        (directory / segment).write_bytes(data[start:end])
        entries.extend(("#EXTINF:1.0,", segment))
    playlist = directory / "vp9.m3u8"
    playlist.write_text("\n".join([*entries, "#EXT-X-ENDLIST", ""]), encoding="utf-8")
    return playlist


def check_restart_cancellation(client, dispatch, capture, portrait):
    """Tap through the Settings confirmation while the full tour stays in one process."""
    orientation = "portrait" if portrait else "landscape"
    size = (800, 1280) if portrait else (1280, 800)

    def button(elements, label):
        for element in elements:
            if element.get("role") == "Button" and element.get("label") == label:
                return element
        raise RuntimeError(f"missing {label!r} button in {orientation}")

    settings = client.call("qa.ui_tree")["elements"]
    back_x, back_y = button(settings, "Back")["center"]
    row = button(settings, "Restart Quack")
    client.call("qa.act", action="tap", dispatch=dispatch, ref=row["ref"], settle_ms=250)
    dialog = client.call("qa.ui_tree")["elements"]
    if not any(el.get("label") == "Restart Quack?" for el in dialog):
        raise RuntimeError("Restart Quack confirmation did not open")
    button(dialog, "Cancel")
    button(dialog, "Restart")
    capture(f"06-restart-dialog-{orientation}", annotate=False, expected_size=size)

    # Exercise the Settings Back button through the scrim. It must stay blocked.
    client.call("qa.act", action="tap", dispatch=dispatch, x=round(back_x), y=round(back_y), settle_ms=250)
    still_open = client.call("qa.ui_tree")["elements"]
    if not any(el.get("label") == "Restart Quack?" for el in still_open):
        raise RuntimeError("outside tap dismissed the restart confirmation")
    cancel = button(still_open, "Cancel")
    client.call("qa.act", action="tap", dispatch=dispatch, ref=cancel["ref"], settle_ms=250)
    client.call("qa.wait_for", page="quack-settings", portrait=portrait, settled=True, timeout_ms=3000)
    restored = client.call("qa.ui_tree")["elements"]
    if any(el.get("label") == "Restart Quack?" for el in restored):
        raise RuntimeError("Cancel left the restart confirmation open")
    button(restored, "Restart Quack")


def run_workflows(
    client: McpClient,
    out_dir: Path,
    dispatch: str,
    audible: bool,
    unit01: bool = False,
    ipc_dir: Path | None = None,
    ssh_ctx: tuple[list[str], str] | None = None,
    stage_fixtures: bool = False,
    stage_pins: list[str] | None = None,
    stage_heights: dict[str, int] | None = None,
    stage_sleep_scales: dict[str, float] | None = None,
    stage_music_clip: str | None = None,
    feature_seeds: tuple[int, ...] = DEFAULT_FEATURE_SEEDS,
    feature_negative_control: bool = False,
) -> dict:
    """Run all 12 Quack app workflows and Gates 1-5 at 0 dB default silence."""
    if stage_fixtures and (unit01 or audible):
        raise ValueError("Stage fixtures require the silent simulator")
    if unit01 and dispatch != "evdev":
        raise ValueError("Unit 01 E2E requires kernel evdev touch dispatch")
    out_dir.mkdir(parents=True, exist_ok=True)
    ipc_root = ipc_dir or Path(os.environ.get("QUACK_SIM_IPC_DIR", "/tmp/quack-sim-ipc"))
    captures = []
    workflow_results = []
    failures = []
    recorded_clips = []
    stage_motion = {}
    feature_journeys = []
    timings = {"max_ui_tick_ms": 0.0}

    pre_hw = None
    post_hw = None
    hw_audit = None
    journal_cursor = None
    telemetry_errors = []
    hw_milestones = {}
    if unit01:
        try:
            if ssh_ctx is None:
                raise RuntimeError("Unit 01 telemetry requires its SSH session")
            pre_hw = collect_unit01_hw_snapshot(*ssh_ctx)
            recent = collect_unit01_journal(*ssh_ctx, "-n", "1")
            journal_cursor = recent[-1].get("__CURSOR") if recent else None
            if not journal_cursor:
                raise RuntimeError("no readable Unit 01 service journal cursor")
        except Exception as exc:
            telemetry_errors.append(f"Unable to collect pre-tour telemetry ({type(exc).__name__})")

    def check(workflow: str, condition: bool, detail: str):
        status = "passed" if condition else "failed"
        workflow_results.append({"workflow": workflow, "status": status, "ok": bool(condition), "detail": detail})
        if not condition:
            failures.append(f"[{workflow}] {detail}")

    def skip(workflow: str, reason: str):
        workflow_results.append({"workflow": workflow, "status": "skipped", "ok": None, "detail": reason})

    def feature_journey(workflow, sequence, seed=None):
        trace = []
        evidence = {"workflow": workflow, "seed": seed, "trace": trace}
        feature_journeys.append(evidence)
        try:
            sequence(TouchJourney(client, grab, trace))
        except Exception as exc:
            evidence["error"] = str(exc).partition("last snapshot: ")[0]
            check(workflow, False, json.dumps(evidence, separators=(",", ":")))
        else:
            check(workflow, True, f"executed {len(trace)} actions and observations"
                  + (f" with seed {seed}" if seed is not None else ""))

    @contextlib.contextmanager
    def collect_workflow(name: str):
        try:
            yield
        except Exception as exc:
            detail, separator, snapshot = str(exc).partition("last snapshot: ")
            if separator:
                page = re.search(r'"page":"([^"]*)"', snapshot)
                detail += f"page={page[1]}" if page else "screen did not reach the expected state"
            check(name, False, f"{type(exc).__name__}: {detail}")
        finally:
            if unit01 and ssh_ctx is not None and name in {
                "clock-and-tray", "character-stage", "home", "sounds", "airplay-video",
                "youtube", "timers", "cameras", "voice-and-portrait", "screensaver-and-setup",
                "unit01-kms-character-latency", "unit01-frame-cpu",
            }:
                try:
                    hw_milestones[name] = collect_unit01_hw_snapshot(*ssh_ctx)
                except Exception as exc:
                    hw_milestones[name] = {"error": type(exc).__name__}

    def reset_clock():
        client.call("app.open", app="clock")
        time.sleep(0.2)
        if client.call("qa.snapshot")["page"] != "home":
            # Legacy drawers and Camera/Music overlays can close onto an app
            # whose runtime setting already says "clock".
            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
            client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", timeout_ms=3000)

    def tap_grid_tile(label: str, page: str):
        tree = client.call("qa.ui_tree")
        tile = next((element for element in tree["elements"]
                     if element.get("label") == label and element.get("role") == "Button"), None)
        if tile is None:
            raise RuntimeError(f"Apps grid has no visible {label} button")
        started = time.monotonic()
        client.call("qa.act", action="tap", dispatch=dispatch, ref=tile["ref"], settle_ms=0)
        opened = client.call("qa.wait_for", page=page, timeout_ms=3000)
        return opened["snapshot"], started

    def launch_from_grid(label: str, page: str):
        reset_clock()
        client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=320)
        client.call("qa.wait_for", page="apps", timeout_ms=3000)
        return tap_grid_tile(label, page)

    def verify_touch_entry(workflow: str, route: str, enter, app: str, page: str):
        try:
            enter()
        except Exception as exc:
            detail = str(exc).partition("last snapshot: ")[0].strip()
            try:
                cur_page = client.call("qa.snapshot").get("page")
            except Exception:
                cur_page = None
            check(workflow, False, f"{route} failed ({type(exc).__name__}: {detail}; page={cur_page}). "
                  f"Recovering with app.open({app}) for page checks.")
            client.call("app.open", app=app)
            client.call("qa.wait_for", page=page, timeout_ms=4000)
        else:
            check(workflow, True, f"{route} reached {page} by {dispatch} touch")

    def open_character_library():
        launch_from_grid("Settings", "quack-settings")
        client.call("qa.act", action="tap", dispatch=dispatch, label="Library & Group", settle_ms=380)
        client.call("qa.wait_for", page="character-library", timeout_ms=4000)

    def tap_clock_timer_card(label: str):
        deadline = time.monotonic() + 3.0
        while True:
            cards = client.call("qa.ui_tree")["elements"]
            title = next((element for element in cards
                          if element.get("role") == "Text" and element.get("label") == label), None)
            if title:
                break
            if time.monotonic() >= deadline:
                raise RuntimeError("no visible timer card on the Clock")
            time.sleep(0.08)
        client.call("qa.act", action="tap", dispatch=dispatch, ref=title["ref"], settle_ms=300)
        client.call("qa.wait_for", page="timers", timeout_ms=3000)

    def record_clip(clip_id: str, title: str, fn, fps: int = 14, max_frames: int = 24, filmstrip_name: str | None = None):
        client.call("qa.record", action="start", fps=fps, max_frames=max_frames)
        try:
            fn()
        finally:
            film = client.call(
                "qa.record",
                action="stop",
                include_base64=True,
                include_frames_base64=True,
                timeout=30.0,
            )
        if filmstrip_name and film.get("filmstrip_png_base64"):
            (out_dir / filmstrip_name).write_bytes(base64.b64decode(film["filmstrip_png_base64"]))
        tick = float(film.get("max_ui_tick_ms", 0.0))
        if tick > timings["max_ui_tick_ms"]:
            timings["max_ui_tick_ms"] = tick
        recorded_clips.append({
            "id": clip_id,
            "title": title,
            "fps": fps,
            "frames_png_base64": film.get("frames_png_base64") or [],
            "frame_rms_dbfs": film.get("frame_rms_dbfs") or [],
            "frame_pages": film.get("frame_pages") or [],
            "frame_elapsed_ms": film.get("frame_elapsed_ms") or [],
        })
        if int(film.get("frame_count", 0)) < 2 or len(film.get("frames_png_base64") or []) < 2:
            raise RuntimeError(f"{clip_id}: recording did not return at least two captured frames")
        return film

    def grab(label: str, annotate: bool = True, expect_non_black: float = 0.004, expected_size=(1280, 800)):
        res = client.call("qa.screenshot", annotate=annotate, include_base64=True)
        png_bytes = base64.b64decode(res["png_base64"])
        filename = f"{label}.png"
        (out_dir / filename).write_bytes(png_bytes)
        stats = res["stats"]
        snap = res["snapshot"]
        size = (stats["width"], stats["height"])
        issues = []
        if size != expected_size:
            issues.append(f"expected {expected_size[0]}x{expected_size[1]}, got {size[0]}x{size[1]}")
        if stats["non_black_ratio"] < expect_non_black:
            issues.append(f"screen nearly blank (non_black_ratio={stats['non_black_ratio']:.4f})")
        if not audible and not snap.get("silent_lease_active", False):
            issues.append("0 dB silent lease unexpectedly inactive")
        for issue in issues:
            failures.append(f"[{label}] {issue}")
        captures.append({
            "id": label,
            "file": filename,
            "size": list(size),
            "stats": stats,
            "page": snap.get("page"),
            "state": snap.get("state"),
            "issues": issues,
        })
        return snap, stats

    lease_acquired = False
    settings_before = None
    test_sound_active = False
    test_camera_open = False
    test_screensaver_active = False
    test_presence_active = False
    try:
        # Keep a private in-memory baseline so the lease's built-in restore can be checked.
        settings_before = client.call("settings.get").get("settings")
        pre_test = client.call("qa.snapshot")
        if unit01:
            active_sessions = [
                bool(pre_test.get("music_active")),
                bool(pre_test.get("sound_playing")),
                bool(pre_test.get("camera_wall_open")),
                bool(pre_test.get("mirror_frames", 0)) or pre_test.get("page") == "mirror",
            ]
            if any(active_sessions):
                raise RuntimeError("Unit 01 QA requires existing Quack media, camera, and mirroring sessions to be idle")
        lease = client.call("qa.lease", action="acquire", audible=audible, ttl_secs=360)
        lease_acquired = bool(lease.get("active"))
        check("00-silence-guard", lease_acquired and lease.get("silent_0db") == (not audible), f"lease={lease}")
        if not lease_acquired or lease.get("silent_0db") != (not audible):
            raise RuntimeError(f"QA lease did not confirm requested audio mode: {lease}")

        if unit01:
            skip("04-home-fixture-control-sequences", "Home controls use synthetic entities in the simulator")
            skip("06-live-airplay-source-unit01", "a live AirPlay sender was not provided")
            skip("07-touch-timer-fixtures", "timer create and cancel require isolated simulator state")
        else:
            skip("10-unit01-hw-telemetry", "kernel evdev, KMS, resource and journal audit require Unit 01")
            skip("08-gate5-cameras-wall-unit01", "live RTSP and go2rtc sources require Unit 01")

        # Normalize clean starting surface: Landscape Minimal Clock, Focus Off, Character Off.
        client.call("display.orientation_set", mode="landscape")
        client.call("focus.set", mode="off")
        client.call("settings.patch", character_visible=False, clock_face="minimal", launcher="grid", accent="ivory")
        client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", portrait=False, character_visible=False,
                    stage_order=[], settled=True, timeout_ms=4000)

        # ---- 0. QuackStartupOverlay & Boot-Splash Handoff Alignment -------------------------
        if not unit01:
            with collect_workflow("startup-overlay-alignment"):
                splash_mod = _load_boot_splash_module()
                duck_path = Path(__file__).resolve().parent.parent / "brand/startup/rig/duck.webp"
                duck = splash_mod.load_monolith_duck(duck_path)
                for orientation, is_portrait, expected_size in (
                    ("landscape", False, (1280, 800)),
                    ("portrait", True, (800, 1280)),
                ):
                    client.call("display.orientation_set", mode=orientation)
                    client.call(
                        "qa.wait_for",
                        page="home",
                        portrait=is_portrait,
                        viewport_width=expected_size[0],
                        viewport_height=expected_size[1],
                        settled=True,
                        timeout_ms=4000,
                    )
                    startup_captures = []
                    try:
                        for stage, t, rms in (("handoff", 0.0, 0.0), ("chime", 0.4, 0.9), ("release", 1.00, 0.0)):
                            client.call("qa.startup_overlay", t=t, rms=rms)
                            time.sleep(0.15)
                            label = f"00-startup-overlay-{orientation}-{stage}"
                            grab(label, annotate=False, expect_non_black=0.0, expected_size=expected_size)
                            startup_captures.append((stage, label))
                    finally:
                        client.call("qa.startup_overlay", t=-1.0, rms=0.0)
                        time.sleep(0.08)

                    # Round-trip build-boot-splash.py (splash-{orientation}.bin + fb0-{orientation}.bgrx.gz)
                    upright = splash_mod.render_upright(duck, portrait=is_portrait)
                    native = splash_mod.to_native_panel(upright, portrait=is_portrait)
                    splash_blob = splash_mod.build_splash_payload(native)
                    decoded_splash = splash_mod.decode_rle24_splash(splash_blob)
                    fb0_raw = splash_mod.encode_fb0_bgrx(native)
                    decoded_fb0 = splash_mod.decode_fb0_bgrx(
                        fb0_raw, splash_mod.PANEL_W, splash_mod.PANEL_H
                    )
                    rot = splash_mod.native_rotation_for_orientation(portrait=is_portrait)
                    inv = splash_mod._INV_TRANSPOSE[rot]
                    ref_splash = decoded_splash if inv is None else decoded_splash.transpose(inv)
                    ref_fb0 = decoded_fb0 if inv is None else decoded_fb0.transpose(inv)
                    roundtrip_ok = ref_splash.tobytes() == upright.tobytes() == ref_fb0.tobytes()

                    # Restrict below-mark crop above the "Quack" wordmark (cy + mark_sz * 0.52).
                    ref_box = measure_ivory_mark_box(ref_splash)
                    y_cut = (ref_box["y"] + ref_box["h"] + 12) if ref_box else None
                    handoff_box = None
                    for stage, label in startup_captures:
                        capture = out_dir / f"{label}.png"
                        cap_box = measure_ivory_mark_box(capture, y_max=y_cut)
                        if stage == "handoff":
                            handoff_box = cap_box
                        stationary = (
                            cap_box is not None and handoff_box is not None
                            and all(cap_box[key] == handoff_box[key] for key in ("x", "y", "w", "h"))
                            and abs(cap_box["cx"] - handoff_box["cx"]) < 0.25
                            and abs(cap_box["cy"] - handoff_box["cy"]) < 0.25
                        )
                        dx = abs(cap_box["cx"] - ref_box["cx"]) if (cap_box and ref_box) else 999.0
                        dy = abs(cap_box["cy"] - ref_box["cy"]) if (cap_box and ref_box) else 999.0
                        dw = abs(cap_box["w"] - ref_box["w"]) if (cap_box and ref_box) else 999
                        dh = abs(cap_box["h"] - ref_box["h"]) if (cap_box and ref_box) else 999
                        wordmark = measure_ivory_mark_box(capture, y_min=y_cut) if y_cut else None
                        check(
                            f"00-startup-boot-alignment-{orientation}-{stage}",
                            roundtrip_ok and stationary and cap_box is not None and ref_box is not None
                            and dx <= 4.0 and dy <= 4.0 and dw <= 8 and dh <= 8
                            and (wordmark is None) == (stage == "handoff"),
                            f"roundtrip={roundtrip_ok} dx={dx:.2f}px dy={dy:.2f}px dw={dw}px dh={dh}px "
                            f"stationary={stationary} cap={cap_box} ref={ref_box} wordmark={wordmark}",
                        )
                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=4000)

        # ---- 1. Clock/Stage & Control Tray (including Sleep Focus pull-down regression) -------
        with collect_workflow("clock-and-tray"):
            snap, _ = grab("01-idle-flip-clock", annotate=False, expect_non_black=0.002)
            check("01-idle-clock", snap["page"] == "home" and not snap["character_visible"] and not snap["stage_order"],
                  f"page={snap['page']} visible={snap['character_visible']} cast_size={len(snap['stage_order'])}")

            # Analog clock face capture (landscape idle).
            client.call("settings.patch", clock_face="analog")
            client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=3000)
            time.sleep(0.15)
            analog_snap, _ = grab("01b-analog-clock", annotate=False, expect_non_black=0.004)
            analog_tree = client.call("qa.ui_tree")["elements"]
            has_analog = any(el.get("type") == "QuackAnalogClock" for el in analog_tree)
            check("01-analog-clock-face", analog_snap["page"] == "home" and has_analog,
                  f"page={analog_snap['page']} analog_present={has_analog}")

            # Portrait idle Flip Clock (HH over MM) capture.
            client.call("settings.patch", clock_face="flip")
            client.call("display.orientation_set", mode="portrait")
            client.call("qa.wait_for", page="home", portrait=True, viewport_width=800, viewport_height=1280,
                        settled=True, timeout_ms=4000)
            time.sleep(0.15)
            p_flip_snap, _ = grab("01c-portrait-flip-clock", annotate=False, expect_non_black=0.004,
                                  expected_size=(800, 1280))
            p_flip_tree = client.call("qa.ui_tree")["elements"]
            has_flip = any(el.get("type") == "QuackFlipClock" for el in p_flip_tree)
            check("01-portrait-flip-clock", p_flip_snap["page"] == "home" and p_flip_snap["portrait"] is True and has_flip,
                  f"portrait={p_flip_snap['portrait']} flip_present={has_flip}")

            client.call("display.orientation_set", mode="landscape")
            client.call("settings.patch", clock_face="minimal")
            client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=4000)

            client.call("settings.patch", character_visible=True, presence_auto_sync=False)
            client.call("qa.wait_for", character_ready=True, timeout_ms=4000)
            time.sleep(0.3)
            snap, _ = grab("02-stage-character", annotate=False, expect_non_black=0.01)
            check("01-stage-character", snap["character_ready"] is True, f"state={snap.get('character_state')}")

            film_tray = record_clip(
                "01-control-tray-swipe",
                "01 · Control Tray Pull-Down (0 dB)",
                lambda: client.call(
                    "qa.act", action="swipe", dispatch=dispatch,
                    points=[[640, 18], [640, 310]], duration_ms=260, settle_ms=260,
                ),
                fps=24,
                max_frames=36,
                filmstrip_name="03-control-swipe-filmstrip.png",
            )
            snap, _ = grab("03-control-tray-open", annotate=True, expect_non_black=0.02)
            check(
                "01-control-tray-swipe",
                snap["control_open"] is True
                and film_tray["black_frames"] == 0
                and float(film_tray["max_ui_tick_ms"]) < 16.6,
                f"control_open={snap['control_open']} frames={film_tray['frame_count']} max_tick={film_tray['max_ui_tick_ms']}ms",
            )
            tray_smooth = audit_drag_smoothness(film_tray.get("frames_png_base64") or [])
            check("01-control-tray-smoothness", tray_smooth["ok"], f"smooth={tray_smooth}")

            tree = client.call("qa.ui_tree")
            check("01-slint-element-tree", tree["count"] >= 5, f"elements={tree['count']} warnings={tree['warnings']}")

            before_vol = snap["volume"]
            before_bri = snap["brightness"]
            client.call("qa.act", action="drag", dispatch=dispatch,
                        points=[[360, 484], [650, 484]], duration_ms=240, settle_ms=160)
            client.call("qa.act", action="drag", dispatch=dispatch,
                        points=[[360, 400], [680, 400]], duration_ms=240, settle_ms=160)
            after_sliders = client.call("qa.snapshot")
            check(
                "01-control-sliders",
                after_sliders["brightness"] != before_bri
                and after_sliders["volume"] != before_vol
                and not after_sliders["volume_shown"]
                and (audible or after_sliders["audio_tap"]["silent_gate_active"]),
                f"bri {before_bri}->{after_sliders['brightness']}, vol {before_vol}->{after_sliders['volume']}, hud={after_sliders['volume_shown']}",
            )

            # Cycle Focus Off -> Sleep -> Do Not Disturb -> Off and verify Sleep top-edge pull-down!
            seen_modes = []
            sleep_pulldown_ok = False
            dnd_mood_ok = False
            # The mood changes as soon as Focus is selected. The pose changes
            # only after the complete cast has been decoded and projected.
            focus_cast = after_sliders["stage_order"]

            def capture_focus_stage(label, mood, pose, portrait=False):
                size = (800, 1280) if portrait else (1280, 800)
                client.call("qa.wait_for", page="home", control_open=False, stage_mood=mood,
                            stage_pose=pose, stage_order=focus_cast, portrait=portrait,
                            orient_settle=1.0, settled=True, timeout_ms=6000)
                state, _ = grab(label, annotate=False, expect_non_black=0.002, expected_size=size)
                check(label, state["stage_pose"] == pose and state["stage_order"] == focus_cast
                      and state["stage_solo"] is None,
                      f"{len(focus_cast)} characters settled in {pose}")

            for expected_mode in ("sleep", "do_not_disturb", "off"):
                if not client.call("qa.snapshot")["control_open"]:
                    client.call("qa.act", action="swipe", dispatch=dispatch,
                                points=[[640, 18], [640, 310]], duration_ms=240, settle_ms=240)
                client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=176, settle_ms=240)
                waited = client.call("qa.wait_for", focus_mode=expected_mode, timeout_ms=3000)
                seen_modes.append(waited["snapshot"]["focus_mode"])
                if expected_mode == "sleep":
                    if waited["snapshot"]["control_open"]:
                        client.call("qa.act", action="tap", dispatch=dispatch, x=100, y=250, settle_ms=240)
                    if focus_cast:
                        capture_focus_stage("03-focus-sleep-stage", "sleep", "Sleeping")
                        if unit01:
                            client.call("display.orientation_set", mode="portrait")
                            capture_focus_stage("03-focus-sleep-stage-portrait", "sleep", "Sleeping", portrait=True)
                            client.call("display.orientation_set", mode="landscape")
                            client.call("qa.wait_for", portrait=False, orient_settle=1.0, settled=True, timeout_ms=4000)
                    client.call("qa.act", action="swipe", dispatch=dispatch,
                                points=[[640, 18], [640, 310]], duration_ms=240, settle_ms=240)
                    sleep_pulldown_ok = client.call("qa.snapshot").get("control_open") is True
                elif expected_mode == "do_not_disturb":
                    if waited["snapshot"]["control_open"]:
                        client.call("qa.act", action="tap", dispatch=dispatch, x=100, y=250, settle_ms=240)
                    dnd_snap = client.call("qa.wait_for", dnd=True, timeout_ms=3000)["snapshot"]
                    dnd_mood_ok = (dnd_snap.get("dnd") is True) and (dnd_snap.get("stage_mood") == "dnd")
                    if focus_cast:
                        capture_focus_stage("04-focus-dnd-character", "dnd", "Muted")
                    else:
                        grab("04-focus-dnd-character", annotate=False, expect_non_black=0.01)
            if client.call("qa.snapshot")["control_open"]:
                client.call("qa.act", action="tap", dispatch=dispatch, x=100, y=250, settle_ms=240)
            check("01-sleep-focus-pulldown", sleep_pulldown_ok, f"control_open_in_sleep={sleep_pulldown_ok}")
            check("01-focus-dnd-mood", dnd_mood_ok, "DND mood active")
            check("01-focus-tile-cycle", seen_modes == ["sleep", "do_not_disturb", "off"], f"modes={seen_modes}")

        # ---- 2. Apps Grid, Settings & Wake Word Hygiene ---------------------------------------
        with collect_workflow("launcher-and-settings"):
            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[640, 782], [640, 360]], duration_ms=260, settle_ms=360)
            snap = client.call("qa.snapshot")
            if snap["page"] != "apps":
                check("02-bottom-up-apps-swipe", False, f"landed on page='{snap['page']}' instead of 'apps'")
                client.call("app.open", app="apps")
                client.call("qa.wait_for", page="apps", timeout_ms=3000)
            else:
                check("02-bottom-up-apps-swipe", True, "bottom-up swipe opened Apps launcher")
            grab("05-apps-grid", annotate=True, expect_non_black=0.01)
            apps_tree = client.call("qa.ui_tree")
            photos_el = next(
                (el for el in apps_tree.get("elements", [])
                 if el.get("label") == "Photos" and el.get("role") == "Button"),
                None,
            )
            photos_bounds = photos_el.get("bounds") if photos_el else None
            photos_in_viewport = (
                isinstance(photos_bounds, list)
                and len(photos_bounds) == 4
                and photos_bounds[0] >= 0
                and photos_bounds[1] >= 0
                and photos_bounds[0] + photos_bounds[2] <= 1280
                and photos_bounds[1] + photos_bounds[3] <= 800
            )
            apps_warnings = apps_tree.get("warnings", [])
            check(
                "02-apps-grid-photos-tile",
                photos_el is not None and photos_in_viewport and len(apps_warnings) == 0,
                f"photos={photos_bounds} warnings={apps_warnings}",
            )

            verify_touch_entry("02-settings-semantic-launcher-tap", "Apps → Settings",
                               lambda: tap_grid_tile("Settings", "quack-settings"), "settings", "quack-settings")
            time.sleep(0.32)
            grab("06-settings", annotate=True, expect_non_black=0.015)

            # Anti-gold regression guard on default ivory non-semantic screens (DESIGN.md).
            anti_gold_targets = (
                "01-idle-flip-clock",
                "03-control-tray-open",
                "05-apps-grid",
                "06-settings",
            )
            gold_counts = {
                name: count_stray_legacy_gold_pixels(out_dir / f"{name}.png")
                for name in anti_gold_targets
                if (out_dir / f"{name}.png").is_file()
            }
            check(
                "02-anti-gold-regression-guard",
                len(gold_counts) == len(anti_gold_targets) and all(v == 0 for v in gold_counts.values()),
                f"stray_gold_pixels={gold_counts}",
            )

            # Curated accent presets visual round-trip (ivory -> sage -> glacier -> amber -> terracotta -> ivory).
            if not unit01:
                try:
                    baseline_shot = client.call("qa.screenshot", annotate=False, include_base64=True)
                    ivory_img = _to_rgb(base64.b64decode(baseline_shot["png_base64"]))
                    preset_results = {}
                    for preset, rgb in ACCENT_PRESET_RGBS.items():
                        client.call("settings.patch", accent=preset)
                        time.sleep(0.08)
                        waited_acc = client.call("qa.wait_for", accent=preset, settled=True, timeout_ms=3000)["snapshot"]
                        time.sleep(0.08)
                        shot = client.call("qa.screenshot", annotate=False, include_base64=True)
                        png_bytes = base64.b64decode(shot["png_base64"])
                        if preset == "glacier":
                            grab("06b-accent-glacier", annotate=False, expect_non_black=0.015)
                        px_hits = count_matching_rgb_pixels(png_bytes, rgb, tol=8)
                        diff_vs_ivory = mean_abs_pixel_diff(ivory_img, png_bytes)
                        preset_results[preset] = {
                            "snap": waited_acc.get("accent"),
                            "px": px_hits,
                            "diff": round(diff_vs_ivory, 3),
                        }
                    all_presets_ok = all(
                        preset_results[p]["snap"] == p
                        and preset_results[p]["px"] > 0
                        and (p == "ivory" or preset_results[p]["diff"] > 0.01)
                        for p in ACCENT_PRESET_RGBS
                    )
                finally:
                    client.call("settings.patch", accent="ivory")
                    restored_acc = client.call("qa.wait_for", accent="ivory", settled=True, timeout_ms=3000)["snapshot"]
                check(
                    "02-accent-presets-visual",
                    all_presets_ok and restored_acc.get("accent") == "ivory",
                    f"presets={preset_results} restored={restored_acc.get('accent')}",
                )

            with collect_workflow("02-restart-cancel-landscape"):
                check_restart_cancellation(client, dispatch, grab, portrait=False)
                check("02-restart-cancel-landscape", True, "outside tap blocked and Cancel returned to Settings")

            settings_tree = client.call("qa.ui_tree")
            check("02-settings-no-legacy-code", "482-910" not in json.dumps(settings_tree), "no legacy code in UI tree")

            client.call("qa.act", action="tap", dispatch=dispatch, label="Sleep", settle_ms=220)
            s_sleep = client.call("qa.wait_for", focus_mode="sleep", timeout_ms=2500)["snapshot"]
            client.call("qa.act", action="tap", dispatch=dispatch, label="Off", settle_ms=220)
            s_off = client.call("qa.wait_for", focus_mode="off", timeout_ms=2500)["snapshot"]
            check("02-settings-focus-segments", s_sleep["night"] is True and s_off["focus_mode"] == "off", "Focus segments OK")

            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=260)
            back_snap = client.call("qa.wait_for", page="home", timeout_ms=3000)["snapshot"]
            check("02-settings-edge-swipe-back", back_snap["page"] == "home", f"page={back_snap['page']}")

        # ---- 3. Gate 2: Characters App & Order-Invariant Real-Height Calibration -------------
        with collect_workflow("character-stage"):
            verify_touch_entry("03-characters-touch-entry", "Apps → Settings → Library & Group",
                               open_character_library, "characters", "character-library")
            deadline = time.monotonic() + 3.0
            char_snap = client.call("qa.snapshot")
            min_thumbs = 1 if unit01 else 4
            while char_snap.get("character_thumbnails", 0) < min_thumbs and time.monotonic() < deadline:
                time.sleep(0.08)
                char_snap = client.call("qa.snapshot")
            grab("07-characters-library", annotate=False, expect_non_black=0.01)
            check(
                "03-characters-library",
                char_snap["page"] == "character-library" and char_snap.get("character_thumbnails", 0) >= min_thumbs,
                f"thumbs={char_snap.get('character_thumbnails')}",
            )

            if not unit01:
                def capture_family(order, label):
                    def ready(snapshot):
                        rows = snapshot.get("family_sprites", [])
                        return (
                            [row["id"] for row in rows] == order
                            and all(not row["leaving"] and row["w"] > 0 and row["h"] > 0 for row in rows)
                        )

                    client.call(
                        "settings.patch",
                        character_visible=True,
                        presence_auto_sync=False,
                        custom_family_group=order,
                        character_order=order,
                    )
                    client.call("app.open", app="clock")
                    client.call("qa.wait_for", page="home", stage_order=order, settled=True, timeout_ms=4000)
                    # An exiting sprite stays in the model temporarily, and a new
                    # sprite can be decoded before its entrance fade has rendered.
                    deadline = time.monotonic() + 3.0
                    previous_lit = None
                    while True:
                        rendered = client.call("qa.screenshot", annotate=False)
                        fam = rendered["snapshot"]
                        lit = rendered["stats"]["non_black_ratio"]
                        if ready(fam) and lit >= 0.08:
                            if previous_lit is not None and abs(lit - previous_lit) <= 0.002:
                                break
                            previous_lit = lit
                        else:
                            previous_lit = None
                        if time.monotonic() >= deadline:
                            ids = [(row["id"], row["leaving"]) for row in fam.get("family_sprites", [])]
                            raise RuntimeError(f"Family {order} did not settle: rows={ids}, lit={lit:.3f}")
                        time.sleep(0.08)

                    fam, stats = grab(label, annotate=False, expect_non_black=0.08)
                    if not ready(fam):
                        raise RuntimeError(f"{label}: family rows changed before capture")
                    tree = client.call("qa.ui_tree")["elements"]
                    clock_bounds = {
                        tuple(elem["bounds"])
                        for elem in tree
                        if elem.get("type") in ("QuackFlipClock", "QuackMinimalClock", "QuackAnalogClock")
                    }
                    sprite_bounds = {tuple(elem["bounds"]) for elem in tree if elem.get("type") == "FamilyMember"}
                    if len(clock_bounds) != 1 or len(sprite_bounds) != len(order):
                        raise RuntimeError(f"{label}: visible clock bounds {clock_bounds}, sprite bounds {sprite_bounds}")
                    stage_right = max(left + width for left, _, width, _ in sprite_bounds)
                    clock_left = next(iter(clock_bounds))[0]
                    taller, shorter, *_ = sorted(sprite_bounds, key=lambda bounds: bounds[3], reverse=True)
                    sprites = {row["id"]: row for row in fam["family_sprites"]}
                    return sprites, stats["non_black_ratio"], clock_left - stage_right, (taller[0], shorter[0])

                sprites_a, lit_a, gap_a, adult_positions_a = capture_family(
                    ["atlas", "nova", "pip", "bark"], "08-family-gathering-4",
                )
                sprites_b, lit_b, gap_b, adult_positions_b = capture_family(
                    ["nova", "atlas", "pip", "bark"], "08b-family-gathering-swapped",
                )
                heights_ok = all(
                    sprites["bark"]["h"] < sprites["pip"]["h"] < sprites["nova"]["h"] < sprites["atlas"]["h"]
                    for sprites in (sprites_a, sprites_b)
                )
                ratio_a = sprites_a["nova"]["h"] / sprites_a["atlas"]["h"]
                ratio_b = sprites_b["nova"]["h"] / sprites_b["atlas"]["h"]
                swapped = adult_positions_a[0] < adult_positions_a[1] and adult_positions_b[0] > adult_positions_b[1]
                check(
                    "03-gate2-family-height-calibration",
                    heights_ok and swapped and gap_a > 0 and gap_b > 0
                    and abs(ratio_a - 155 / 180) <= 0.015 and abs(ratio_a - ratio_b) <= 0.01,
                    f"sprites=4/4 lit={lit_a:.3f}/{lit_b:.3f} ratios={ratio_a:.4f}/{ratio_b:.4f} "
                    f"clock gaps={gap_a:.1f}/{gap_b:.1f}px adults swapped={swapped}",
                )

        # ---- 4. Gate 3: Home App UX Invariants (2-Line, Zero-Blink, Stable Order, Sheet) ---
        with collect_workflow("home"):
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            home_snap, t0 = launch_from_grid("Home", "home-app")
            deadline = time.monotonic() + 2.0
            while home_snap["home_tile_count"] == 0 and time.monotonic() < deadline:
                time.sleep(0.04)
                home_snap = client.call("qa.snapshot")
            home_ms = (time.monotonic() - t0) * 1000.0
            if home_snap["page"] == "home-app" and home_snap["home_tile_count"] > 0:
                timings["home_open_ms"] = home_ms
            time.sleep(0.3)
            grab("09-home-app", annotate=False, expect_non_black=0.01)

            home_budget = 600.0 if unit01 else 1500.0
            check("04-gate3-home-open", "home_open_ms" in timings and home_ms < home_budget,
                  f"tiles={home_snap['home_tile_count']} open_ms={home_ms:.0f}")

            home_tree = client.call("qa.ui_tree")
            tiles = home_snap.get("home_tiles") or []
            ids_before = [t["id"] for t in tiles]

            if not unit01:
                long_tile = next((t for t in tiles if "Living Room Ceiling Chandelier" in t.get("name", "")), None)
                long_el = next((el for el in home_tree.get("elements", [])
                                if el.get("role") == "Text"
                                and el.get("label") == "Living Room Ceiling Chandelier"), None)
                bounds_ok = long_el is not None and long_el["bounds"][3] >= 44
                check(
                    "04-gate3-home-2line-names",
                    long_tile is not None and bounds_ok,
                    f"found={long_tile is not None} bounds={long_el.get('bounds') if long_el else None}",
                )

            def tap_home_badge(tree, tile):
                button = next((el for el in tree.get("elements", [])
                               if tile and el.get("role") == "Button" and el.get("label") == tile["name"]), None)
                if button:
                    bx, by, _, _ = button["bounds"]
                    client.call("qa.act", action="tap", dispatch=dispatch,
                                x=round(bx + 48), y=round(by + 48), settle_ms=320)
                    return
                raise RuntimeError("no visible semantic UI target for a home tile icon")

            if unit01:
                # Home is read-only on real hardware: never toggle a discovered household load.
                states_before = {t["id"]: t.get("on") for t in tiles if isinstance(t.get("on"), bool)}
                film_home = record_clip(
                    "02-home-readonly-stability",
                    "02 · Home Read-Only Stability",
                    lambda: time.sleep(1.0),
                    fps=20,
                    max_frames=24,
                )
                after_home_snap = client.call("qa.snapshot")
                after_tiles = after_home_snap.get("home_tiles") or []
                ids_after = [t["id"] for t in after_tiles]
                states_after = {t["id"]: t.get("on") for t in after_tiles if isinstance(t.get("on"), bool)}
                check(
                    "04-gate3-home-readonly-stability",
                    int(film_home.get("frame_count", 0)) >= 2
                    and bool(tiles)
                    and states_after == states_before
                    and film_home.get("home_blink_count") == 0
                    and float(film_home["max_ui_tick_ms"]) < 16.6
                    and ids_after == ids_before,
                    f"frames={film_home['frame_count']} state/order stable={states_after == states_before and ids_after == ids_before} "
                    f"blink={film_home.get('home_blink_count')} tick={film_home['max_ui_tick_ms']}ms",
                )
            else:
                toggles = [t for t in tiles if t.get("kind") in ("switch", "plug", "light") and t.get("available", True)]
                target_tile = next((tile for tile in toggles if tile["kind"] in ("switch", "plug")),
                                   toggles[0] if toggles else None)
                home_state_before = {t["id"]: t.get("on") for t in tiles if isinstance(t.get("on"), bool)}
                film_home = record_clip(
                    "02-home-switch-noblink",
                    "02 · Home Switch Zero-Blink (Simulator Fixture)",
                    lambda: tap_home_badge(home_tree, target_tile),
                    fps=20,
                    max_frames=24,
                )
                after_toggle_snap = client.call("qa.snapshot")
                ids_after = [t["id"] for t in (after_toggle_snap.get("home_tiles") or [])]
                toggled = next((t for t in after_toggle_snap.get("home_tiles", [])
                                if target_tile and t.get("id") == target_tile.get("id")), None)
                state_changed = bool(target_tile and target_tile.get("id") in home_state_before
                                     and toggled and toggled.get("on") != home_state_before[target_tile["id"]])
                check(
                    "04-gate3-home-noblink-order",
                    int(film_home.get("frame_count", 0)) >= 2
                    and state_changed
                    and target_tile is not None
                    and isinstance(home_state_before.get(target_tile["id"]), bool)
                    and film_home.get("home_blink_count") == 0
                    and float(film_home["max_ui_tick_ms"]) < 16.6
                    and ids_after == ids_before,
                    f"frames={film_home['frame_count']} state_changed={state_changed} "
                    f"blink={film_home.get('home_blink_count')} tick={film_home['max_ui_tick_ms']}ms "
                    f"order_same={ids_after == ids_before}",
                )

            # Verify Room tab stability & Scene/Climate/Light control in Simulator.
            if not unit01:
                selected_room = "Kitchen"
                room_el = next((el for el in home_tree.get("elements", [])
                                if el.get("label") == selected_room and el.get("role") == "Button"), None)
                if room_el:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=room_el["ref"], settle_ms=220)
                    before = client.call("qa.snapshot")
                    room_tiles = before.get("home_tiles", [])
                    switch = next((t for t in room_tiles if t.get("kind") == "switch"), None)
                    if switch:
                        tap_home_badge(client.call("qa.ui_tree"), switch)
                    after = client.call("qa.snapshot")
                    after_tiles = after.get("home_tiles", [])
                    changed = any(switch and t["id"] == switch["id"] and t["on"] != switch["on"] for t in after_tiles)
                    order_same = [t["id"] for t in after_tiles] == [t["id"] for t in room_tiles]
                    check("04-gate3-room-tab-order", before.get("home_room") == selected_room and changed and order_same,
                          f"room={before.get('home_room')} tiles={len(room_tiles)} changed={changed} order_same={order_same}")
                else:
                    check("04-gate3-room-tab-order", False, "Kitchen room tab has no visible touch target")

                climate_ready = "home_sheet_open" in client.call("qa.snapshot")
                if climate_ready:
                    for orientation in ("landscape", "portrait"):
                        portrait = orientation == "portrait"
                        client.call("display.orientation_set", mode=orientation)
                        client.call("qa.wait_for", portrait=portrait, settled=True, timeout_ms=4000)
                        client.call("qa.act", action="tap", dispatch=dispatch, label="Kitchen", settle_ms=260)
                        kitchen_ids = [tile["id"] for tile in client.call("qa.snapshot")["home_tiles"]]
                        island_id = "light.kitchen_island"
                        neighbors = {
                            eid: client.call("home.get", entity_id=eid)["entity"]
                            for eid in kitchen_ids if eid != island_id
                        }
                        island = next(el for el in client.call("qa.ui_tree")["elements"]
                                      if el.get("role") == "Button" and el.get("label") == "Kitchen Island")
                        x, y, w, h = island["bounds"]
                        target = 41 if not portrait else 63
                        track_y = round(y + h - 22)
                        client.call(
                            "qa.act", action="drag", dispatch=dispatch, duration_ms=180, settle_ms=260,
                            points=[[round(x + w / 2), track_y],
                                    [round(x + 20 + (w - 40) * target / 100), track_y]],
                        )
                        level = client.call("home.get", entity_id=island_id)["entity"]["attributes"].get("brightness_pct")
                        room_ids = [tile["id"] for tile in client.call("qa.snapshot")["home_tiles"]]
                        client.call("qa.act", action="tap", dispatch=dispatch, settle_ms=260,
                                    x=round(x + w * 0.75), y=round(y + h * 0.55))
                        sheet = client.call("qa.snapshot")
                        visible_level = any(el.get("label") == f"{level}%"
                                            for el in client.call("qa.ui_tree")["elements"])
                        check(
                            f"04-gate3-room-dimmer-{orientation}",
                            isinstance(level, int) and abs(level - target) <= 1
                            and room_ids == kitchen_ids and visible_level
                            and sheet.get("home_sheet_entity_id") == island_id
                            and all(client.call("home.get", entity_id=eid)["entity"] == entity
                                    for eid, entity in neighbors.items()),
                            f"level={level} target={target} room_order={room_ids == kitchen_ids} "
                            f"sheet={sheet.get('home_sheet_entity_id')} visible_level={visible_level}",
                        )
                        if sheet.get("home_sheet_open"):
                            grab(f"09-dimmer-{orientation}", annotate=False,
                                 expected_size=(800, 1280) if portrait else (1280, 800))
                            client.call("qa.act", action="swipe", dispatch=dispatch,
                                        points=[[25, 400], [230, 400]], duration_ms=200, settle_ms=260)
                            client.call("qa.wait_for", home_sheet_open=False, timeout_ms=3000)
                        client.call("qa.act", action="tap", dispatch=dispatch, label="Living Room", settle_ms=320)
                        tree = client.call("qa.ui_tree")
                        thermostat = next((el for el in tree.get("elements", [])
                                           if el.get("role") == "Button" and el.get("label") == "Thermostat"), None)
                        if thermostat:
                            bx, by, bw, bh = thermostat["bounds"]
                            client.call("qa.act", action="tap", dispatch=dispatch,
                                        x=round(bx + bw * 0.75), y=round(by + bh * 0.55), settle_ms=300)
                        opened = client.call("qa.snapshot").get("home_sheet_open") is True
                        check(f"04-gate3-climate-sheet-{orientation}", opened, f"thermostat={bool(thermostat)} opened={opened}")
                        if opened:
                            grab(f"09-climate-{orientation}", annotate=False,
                                 expected_size=(800, 1280) if portrait else (1280, 800))
                            if portrait:
                                # Live swipe-down on the Portrait grabber pill dismisses MintDeviceSheet.
                                film_sheet = record_clip(
                                    "08g-portrait-sheet-swipe-down",
                                    "08g · Portrait Sheet Swipe-Down",
                                    lambda: (
                                        client.call(
                                            "qa.act",
                                            action="swipe",
                                            dispatch=dispatch,
                                            points=[[400, 515], [400, 715]],
                                            duration_ms=240,
                                            settle_ms=300,
                                        ),
                                        client.call("qa.wait_for", home_sheet_open=False, timeout_ms=2000),
                                    ),
                                    fps=24,
                                    max_frames=36,
                                )
                                check(f"04-gate3-climate-dismiss-{orientation}",
                                      client.call("qa.snapshot").get("home_sheet_open") is False, "portrait grabber swipe-down")
                                sheet_smooth = audit_drag_smoothness(film_sheet.get("frames_png_base64") or [])
                                check("04-portrait-sheet-swipe-smoothness", sheet_smooth["ok"], f"smooth={sheet_smooth}")
                            else:
                                client.call("qa.act", action="tap", dispatch=dispatch, x=32, y=32, settle_ms=300)
                                check(f"04-gate3-climate-dismiss-{orientation}",
                                      client.call("qa.snapshot").get("home_sheet_open") is False, "backdrop tap")
                    client.call("display.orientation_set", mode="landscape")
                    client.call("qa.wait_for", portrait=False, settled=True, timeout_ms=4000)
                else:
                    check("04-gate3-climate-sheet", False, "Climate sheet is absent from this build")

                # Long-press directly on a device tile's left icon badge opens its detail sheet
                # without toggling power, and left-to-right edge-swipe dismisses the sheet 1 level back.
                client.call("qa.act", action="tap", dispatch=dispatch, label="Kitchen", settle_ms=260)
                lp_entity_id = "light.kitchen_island"
                lp_before_state = client.call("home.get", entity_id=lp_entity_id)["entity"]["state"]
                lp_tree = client.call("qa.ui_tree")
                lp_tile = next(
                    (el for el in lp_tree.get("elements", [])
                     if el.get("role") == "Button" and el.get("label") == "Kitchen Island"),
                    None,
                )
                lp_opened = False
                lp_sheet_id = None
                lp_state_unchanged = False
                lp_swipe_dismissed = False
                lp_stayed_home = False
                if lp_tile is not None:
                    bx, by, _, _ = lp_tile["bounds"]
                    client.call(
                        "qa.act",
                        action="long_press",
                        dispatch=dispatch,
                        x=round(bx + 44),
                        y=round(by + 44),
                        hold_ms=600,
                        settle_ms=300,
                    )
                    lp_snap = client.call("qa.wait_for", home_sheet_open=True, timeout_ms=3000)["snapshot"]
                    lp_opened = lp_snap.get("home_sheet_open") is True
                    lp_sheet_id = lp_snap.get("home_sheet_entity_id")
                    lp_after_state = client.call("home.get", entity_id=lp_entity_id)["entity"]["state"]
                    lp_state_unchanged = lp_after_state == lp_before_state
                    client.call(
                        "qa.act",
                        action="swipe",
                        dispatch=dispatch,
                        points=[[30, 400], [230, 400]],
                        duration_ms=220,
                        settle_ms=260,
                    )
                    after_swipe = client.call("qa.wait_for", home_sheet_open=False, timeout_ms=3000)["snapshot"]
                    lp_swipe_dismissed = after_swipe.get("home_sheet_open") is False
                    lp_stayed_home = after_swipe.get("page") == "home-app"
                check(
                    "04-gate3-home-long-press-sheet",
                    lp_opened and lp_sheet_id == lp_entity_id and lp_state_unchanged
                    and lp_swipe_dismissed and lp_stayed_home,
                    f"tile={bool(lp_tile)} opened={lp_opened} sheet={lp_sheet_id} "
                    f"state_unchanged={lp_state_unchanged} swipe_dismissed={lp_swipe_dismissed} stayed_home={lp_stayed_home}",
                )

                # Verify tapping the › chevron area on a dimmable light opens its sheet
                # instead of being stolen by the bottom inline dimmer track.
                chev_opened = False
                if lp_tile is not None:
                    bx, by, bw, _ = lp_tile["bounds"]
                    client.call(
                        "qa.act",
                        action="tap",
                        dispatch=dispatch,
                        x=round(bx + bw - 22),
                        y=round(by + 130),
                        settle_ms=300,
                    )
                    chev_snap = client.call("qa.snapshot")
                    chev_opened = (
                        chev_snap.get("home_sheet_open") is True
                        and chev_snap.get("home_sheet_entity_id") == lp_entity_id
                    )
                    if chev_snap.get("home_sheet_open"):
                        client.call(
                            "qa.act",
                            action="swipe",
                            dispatch=dispatch,
                            points=[[30, 400], [230, 400]],
                            duration_ms=200,
                            settle_ms=240,
                        )
                        client.call("qa.wait_for", home_sheet_open=False, timeout_ms=3000)
                check("04-gate3-dimmer-chevron-no-steal", chev_opened, f"chevron_opened_sheet={chev_opened}")

            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=260)

        # ---- 5. Gate 4: Sounds Multilingual Subtitles + Full-Bleed Dice Zero-Drop Swap -------
        with collect_workflow("sounds"):
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            client.call("qa.audio_tap", action="clear")
            launch_from_grid("Sounds", "sounds-library")
            time.sleep(0.25)
            grab("10-sounds-library", annotate=False, expect_non_black=0.01)

            if unit01:
                client.call("sounds.play", subject="duck")
                test_sound_active = True
            else:
                # A real card press spans multiple periodic catalog refreshes.
                client.call("qa.act", action="long_press", dispatch=dispatch, label="Duck",
                            hold_ms=700, settle_ms=240)
            client.call("qa.wait_for", sounds_fullbleed=True, sounds_image_ready=True, timeout_ms=4000)
            time.sleep(0.25)
            s1_snap, _ = grab("11-sounds-duck-take1", annotate=False, expect_non_black=0.02)
            sub = s1_snap.get("sounds_subtitle", "")
            title_ok = "duck" in s1_snap.get("sounds_title", "").lower()
            if not unit01:
                sub_ok = ("ברווז" in sub) and ("Утка" in sub) and ("take" not in sub.lower())
            else:
                sub_ok = "take" not in sub.lower()
            check("05-gate4-sounds-multilingual", title_ok and sub_ok, f"title={s1_snap.get('sounds_title')!r} sub={sub!r}")

            tap_stats = client.call("qa.audio_tap", action="status")
            wav_export = client.call("qa.audio_tap", action="save_wav", path="/tmp/quack-qa-duck-tap.wav", include_base64=True)
            (out_dir / "duck-output-tap.wav").write_bytes(base64.b64decode(wav_export["wav_base64"]))
            check(
                "05-gate4-sounds-silent-audiotap",
                tap_stats["nonzero_frames"] > 1000 and (audible or tap_stats["silent_gate_active"]),
                f"nonzero={tap_stats['nonzero_frames']} rms={tap_stats['rms_dbfs']:.1f}dBFS",
            )

            # Reveal full-bleed controls and record Dice swap burst.
            client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=300)
            sounds_tree = client.call("qa.ui_tree")
            dice_target = next((el for el in sounds_tree.get("elements", [])
                                if "different" in str(el.get("id", "")).lower()
                                or "different" in str(el.get("label", "")).lower()), None)
            dice_bounds = dice_target.get("bounds") if dice_target else None
            if not (isinstance(dice_bounds, list) and len(dice_bounds) == 4):
                # The element tree can hit its output limit before the overlay.
                # QuackSoundsOverlay anchors a 248px action row 36px from the right
                # and bottom edges, with the 68px Dice button first in the row.
                vw, vh = sounds_tree["viewport"]
                dice_bounds = [vw - 36 - 248, vh - 36 - 76 + 4, 68, 68]
            take_before = client.call("qa.snapshot").get("sounds_take_id")

            def _trigger_dice():
                bx, by, bw, bh = dice_bounds
                client.call("qa.act", action="tap", dispatch=dispatch,
                            x=int(bx + bw / 2), y=int(by + bh / 2), settle_ms=150)
                time.sleep(0.45)

            film_dice = record_clip(
                "03-sounds-dice-swap",
                "03 · Sounds Dice Swap",
                _trigger_dice,
                fps=20,
                max_frames=28,
            )
            client.call("qa.wait_for", sounds_image_ready=True, timeout_ms=4000)
            take_after = client.call("qa.snapshot").get("sounds_take_id")
            time.sleep(0.15)
            grab("12-sounds-duck-take2", annotate=False, expect_non_black=0.02)
            take_diff = mean_abs_pixel_diff(out_dir / "11-sounds-duck-take1.png", out_dir / "12-sounds-duck-take2.png")
            check(
                "05-gate4-sounds-dice-swap",
                film_dice.get("sounds_fullbleed_drops", 0) == 0
                and film_dice["black_frames"] == 0
                and bool(take_before) and bool(take_after) and take_before != take_after
                and take_diff > 3.0,
                f"take={take_before!r}->{take_after!r} drops={film_dice.get('sounds_fullbleed_drops', 0)} black={film_dice['black_frames']} diff={take_diff:.2f}",
            )
            client.call("media.stop")
            test_sound_active = False

        # ---- 6. Gate 1: H.264 mirroring and H.264/VP9 HLS over unixfdsink ---------------
        with collect_workflow("airplay-video"):
            if not unit01:
                client.call("media.stop")
                reset_clock()
                client.call("qa.wait_for", page="home", sounds_fullbleed=False, timeout_ms=4000)
                _run_vp9_rank_check(check)
                with tempfile.TemporaryDirectory(prefix="quack-hls-") as hls_tmp:
                    hls_dir = Path(hls_tmp)
                    raw_path = hls_dir / "mirror.h264"
                    fps = 24
                    segment_count = 5
                    source = [
                        "videotestsrc", f"num-buffers={fps * segment_count}", "pattern=smpte", "horizontal-speed=12",
                        "!", f"video/x-raw,format=I420,width=1280,height=720,framerate={fps}/1",
                    ]
                    h264_hls = _build_h264_hls_fixture(
                        hls_dir,
                        width=1280,
                        height=720,
                        fps=fps,
                        segment_count=segment_count,
                        playlist_name="h264.m3u8",
                        seg_prefix="h264",
                        raw_path=raw_path,
                    )
                    vp9_source = [part.replace("1280", "640").replace("720", "360") for part in source]
                    vp9_hls = _make_vp9_hls(hls_dir, vp9_source)
                    decoder = next(
                        name for name in ("avdec_h264", "openh264dec")
                        if subprocess.run(["gst-inspect-1.0", name], stdout=subprocess.DEVNULL,
                                          stderr=subprocess.DEVNULL).returncode == 0
                    )
                    env = {**os.environ, "GST_PLUGIN_FEATURE_RANK": f"{SOFTWARE_GST_RANK},{decoder}:PRIMARY"}
                    sock_path = ipc_root / "airplay" / "video.sock"
                    sock_path.parent.mkdir(parents=True, exist_ok=True)

                    def verify_mirror(variant: str, pipeline: list[str], playbin: bool = False):
                        sock_path.unlink(missing_ok=True)
                        output = ["videoconvert", "!", "video/x-raw,format=NV12", "!", "unixfdsink"]
                        if playbin:
                            sink = f"{' '.join(output)} socket-path={json.dumps(str(sock_path))} sync=true async=false"
                            pipeline = [*pipeline, f"video-sink={sink}", "audio-sink=fakesink"]
                        else:
                            pipeline = [*pipeline, "!", *output, f"socket-path={sock_path}", "sync=true", "async=false"]
                        with tempfile.TemporaryFile() as gst_log:
                            player = subprocess.Popen(
                                ["gst-launch-1.0", "-q", *pipeline], env=env,
                                stdout=gst_log, stderr=gst_log,
                            )
                            try:
                                deadline = time.monotonic() + 4
                                while not sock_path.is_socket() and player.poll() is None and time.monotonic() < deadline:
                                    time.sleep(0.05)
                                if not sock_path.is_socket():
                                    gst_log.seek(0)
                                    raise RuntimeError(gst_log.read().decode(errors="replace") or f"{variant} video socket unavailable")

                                def capture_video():
                                    client.call("qa.mirror", action="connect", source="QA iPhone", socket_path=str(sock_path))
                                    deadline = time.monotonic() + 4
                                    snap = client.call("qa.snapshot")
                                    while snap.get("mirror_frames", 0) < 5 and time.monotonic() < deadline:
                                        time.sleep(0.08)
                                        snap = client.call("qa.snapshot")
                                    label = f"13-airplay-{variant}"
                                    snap, stats = grab(label, annotate=False, expect_non_black=0.40)
                                    time.sleep(0.32)
                                    shot = client.call("qa.screenshot", annotate=False, include_base64=True)
                                    later = base64.b64decode(shot["png_base64"])
                                    (out_dir / f"{label}-later.png").write_bytes(later)
                                    frame = out_dir / f"{label}.png"
                                    stds = rgb_channel_stddevs(frame)
                                    motion = mean_abs_pixel_diff(frame, later)
                                    check(
                                        f"06-gate1-{variant}",
                                        snap.get("page") == "mirror"
                                        and snap.get("mirror_frames", 0) >= 5
                                        and stats["non_black_ratio"] >= 0.40
                                        and min(stds) > 25.0 and motion > 2.0,
                                        f"page={snap.get('page')} frames={snap.get('mirror_frames')} "
                                        f"lit={stats['non_black_ratio']:.3f} min_std={min(stds):.1f} motion={motion:.2f}",
                                    )

                                if variant == "h264-mirror":
                                    record_clip("04-airplay-live-video", "04 · AirPlay Live Video (NV12)",
                                                capture_video, fps=12, max_frames=26)
                                else:
                                    capture_video()
                            finally:
                                try:
                                    client.call("qa.mirror", action="disconnect")
                                finally:
                                    if player.poll() is None:
                                        player.terminate()
                                    try:
                                        player.wait(timeout=3)
                                    except subprocess.TimeoutExpired:
                                        player.kill()
                                        player.wait()

                    verify_mirror("h264-mirror", ["filesrc", f"location={raw_path}", "!", "h264parse", "!", decoder])
                    for codec, playlist in (("h264", h264_hls), ("vp9", vp9_hls)):
                        verify_mirror(f"{codec}-hls", ["playbin", f"uri={playlist.as_uri()}"], playbin=True)

        # ---- 7. Music & Synced Lyrics + YouTube + Timers Apps --------------------------------
        with collect_workflow("music"), contextlib.ExitStack() as music_fixture:
            if not unit01:
                music_fixture.callback(client.call, "qa.music_sim", action="stop")
                client.call("qa.audio_tap", action="clear")
                client.call(
                    "qa.music_sim",
                    action="play",
                    title="Golden Hour",
                    artist="Quack Quartet",
                    album="Midnight Counter",
                    lyrics_open=False,
                )
            verify_touch_entry("07-airplay-touch-entry", "Apps → AirPlay",
                               lambda: launch_from_grid("AirPlay", "airplay"), "airplay", "airplay")
            if not unit01:
                client.call("qa.wait_for", page="airplay", music_active=True, timeout_ms=4000)
                time.sleep(0.3)
                client.call("qa.act", action="tap", dispatch=dispatch, x=1226, y=50, settle_ms=320)
                mu_snap, _ = grab("14-music-synced-lyrics", annotate=False, expect_non_black=0.01)
                lyrics = str(mu_snap.get("music_lyric_current", "")).strip()
                lyrics_visible = any(
                    element.get("label") == lyrics
                    for element in client.call("qa.ui_tree")["elements"]
                )
                check(
                    "07-music-synced-lyrics",
                    mu_snap.get("page") == "airplay"
                    and mu_snap.get("music_active") is True
                    and mu_snap.get("music_lyrics_open") is True
                    and bool(lyrics) and lyrics_visible
                    and mu_snap.get("audio_tap", {}).get("nonzero_frames", 0) > 1000
                    and (audible or mu_snap.get("silent_lease_active", False)),
                    f"page={mu_snap.get('page')} lyrics={mu_snap.get('music_lyrics_open')} line_visible={lyrics_visible} line={lyrics!r}",
                )

        with collect_workflow("youtube"):
            verify_touch_entry("07-youtube-touch-entry", "Apps → YouTube",
                               lambda: launch_from_grid("YouTube", "youtube"), "youtube", "youtube")
            time.sleep(0.3)
            yt_snap, _ = grab("15-youtube-app", annotate=False, expect_non_black=0.01)
            yt_tree = client.call("qa.ui_tree")
            check(
                "07-youtube-app",
                yt_snap["page"] == "youtube"
                and "482-910" not in json.dumps(yt_snap)
                and "482-910" not in json.dumps(yt_tree),
                f"page={yt_snap['page']}",
            )
            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=240)

        with collect_workflow("timers"):
            reset_clock()
            if unit01:
                # The Apps grid has no Timers tile. Use an existing identifiable
                # timer without changing the household's live timers.
                labels = [timer["label"] for timer in client.call("timer.list")["timers"] if timer.get("label")]
                if labels:
                    verify_touch_entry("07-timers-touch-entry", "Clock → active timer card",
                                       lambda: tap_clock_timer_card(labels[0]), "timers", "timers")
                else:
                    skip("07-timers-touch-entry", "no named timer fixture on Clock. app.open positions the read-only page check")
                    client.call("app.open", app="timers")
            else:
                baseline = client.call("qa.snapshot")["timer_count"]
                label = "QA timer entry"
                seed = client.call("timer.set", label=label, duration_secs=300)["timer"]["id"]
                try:
                    verify_touch_entry("07-timers-touch-entry", "Clock → simulator timer card",
                                       lambda: tap_clock_timer_card(label), "timers", "timers")
                finally:
                    client.call("timer.cancel", id=seed)
                client.call("qa.wait_for", timer_count=baseline, timeout_ms=3000)
            timers = client.call("qa.wait_for", page="timers", timeout_ms=3000)["snapshot"]
            if not unit01:
                client.call("qa.act", action="tap", dispatch=dispatch, label="New timer", settle_ms=300)
                client.call("qa.act", action="tap", dispatch=dispatch, label="Start", settle_ms=350)
                deadline = time.monotonic() + 2
                while client.call("qa.snapshot")["timer_count"] <= timers["timer_count"] and time.monotonic() < deadline:
                    time.sleep(0.10)
            time.sleep(0.3)
            tm_snap, _ = grab("16-timers-app", annotate=False, expect_non_black=0.01)
            check("07-timers-app", tm_snap["page"] == "timers"
                  and (unit01 or tm_snap.get("timer_count") == timers["timer_count"] + 1),
                  f"timer_count={tm_snap.get('timer_count')}")
            if not unit01:
                tree = client.call("qa.ui_tree")
                # Slint identifies the inner touch area by its defining component.
                # Match the button inside a timer row to exclude alarm delete buttons.
                cancel = timer_cancel_target(tree["elements"])
                before_cancel = tm_snap["timer_count"]
                after_cancel = before_cancel
                if cancel and before_cancel == timers["timer_count"] + 1:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=cancel["ref"], settle_ms=300)
                    deadline = time.monotonic() + 2
                    after_cancel = client.call("qa.snapshot")["timer_count"]
                    while after_cancel == before_cancel and time.monotonic() < deadline:
                        time.sleep(0.10)
                        after_cancel = client.call("qa.snapshot")["timer_count"]
                check("07-timer-cancel", bool(cancel) and after_cancel == before_cancel - 1
                      and after_cancel == timers["timer_count"],
                      f"cancel_target={bool(cancel)} timer_count={before_cancel}->{after_cancel}")

        if not unit01 and not audible:
            with collect_workflow("simulator-feature-fixtures"):
                client.call("qa.lease", action="renew", audible=False, ttl_secs=360)
                # The server grants this hook only with a simulator Home adapter
                # and a silent lease. Run it before fixture mutations.
                client.call("qa.stage_fixture", music=False)
                for seed in feature_seeds:
                    feature_journey(
                        f"04-home-controls-seed-{seed}",
                        lambda journey, s=seed: home_control_sequence(journey, s, feature_negative_control),
                        seed=seed,
                    )
                    if not feature_negative_control:
                        feature_journey(
                            f"04-home-light-cover-seed-{seed}",
                            lambda journey, s=seed: home_light_and_cover_sequence(journey, s),
                            seed=seed,
                        )
                feature_journey("07-timer-portrait-reopen-cancel", portrait_timer_sequence)
        elif not unit01:
            skip("04-home-fixture-control-sequences", "feature fixtures require a silent QA lease")
            skip("07-touch-timer-fixtures", "timer rotation requires a silent QA lease")

        # ---- 8. Gate 5: Cameras App Local & Remote Stream Verification -----------------------
        with collect_workflow("cameras"):
            if not unit01:
                cam_server, cam_port = _start_camera_fixture_server()
                try:
                    client.call(
                        "qa.cameras_seed",
                        cameras=[
                            {
                                "id": "front_local",
                                "name": "Front Counter",
                                "room": "Kitchen",
                                "snapshot_url": f"http://127.0.0.1:{cam_port}/front.png",
                                "source_badge": "Local",
                            },
                            {
                                "id": "garden_go2rtc",
                                "name": "Garden Patio",
                                "room": "Outdoor",
                                "snapshot_url": f"http://127.0.0.1:{cam_port}/garden.png",
                                "source_badge": "go2rtc",
                            },
                        ],
                    )
                    client.call("cameras.open", cameras=["front_local", "garden_go2rtc"], layout=2)
                    client.call("qa.wait_for", page="cameras", timeout_ms=4000)
                    time.sleep(0.8)
                    cam_snap1, cam_stats1 = grab("17-cameras-wall", annotate=False, expect_non_black=0.10)
                    time.sleep(1.2)
                    cam_shot2 = client.call("qa.screenshot", annotate=False, include_base64=True)
                    cam_bytes2 = base64.b64decode(cam_shot2["png_base64"])
                    (out_dir / "17b-cameras-wall-t2.png").write_bytes(cam_bytes2)
                    cam_a = _to_rgb(out_dir / "17-cameras-wall.png")
                    cam_b = _to_rgb(cam_bytes2)
                    half = cam_a.width // 2
                    regions = [(0, 0, half, cam_a.height), (half, 0, cam_a.width, cam_a.height)]
                    diffs = [mean_abs_pixel_diff(cam_a.crop(region), cam_b.crop(region)) for region in regions]
                    info = client.call("cameras.list")
                    snapshots = {c["id"] for c in info["cameras"] if c.get("status") == "snapshot"}
                    check(
                        "08-gate5-camera-snapshot-fixtures",
                        cam_snap1["page"] == "cameras"
                        and cam_stats1["non_black_ratio"] > 0.10
                        and set(info["slots"]) == {"front_local", "garden_go2rtc"}
                        and snapshots == {"front_local", "garden_go2rtc"}
                        and min(diffs) > 0.5,
                        f"slots={info['slots']} snapshot_sources={sorted(snapshots)} "
                        f"frame_diffs={[round(diff, 2) for diff in diffs]}",
                    )
                    client.call("qa.act", action="double_tap", dispatch=dispatch, x=960, y=400, settle_ms=300)
                    focused = client.call("cameras.list")
                    grab("17c-camera-single", annotate=False, expect_non_black=0.10)
                    check("08-gate5-camera-focus-gesture",
                          focused.get("layout") == 1 and focused.get("slots") == ["garden_go2rtc"],
                          f"layout={focused.get('layout')} slots={focused.get('slots')}")
                    client.call("cameras.close")
                    check("08-gate5-camera-close", not client.call("cameras.list").get("open"),
                          "camera wall stopped")

                    hls_url = f"http://127.0.0.1:{cam_port}/hls/cam.m3u8"
                    client.call(
                        "qa.cameras_seed",
                        cameras=[
                            {
                                "id": "hls_go2rtc",
                                "name": "HLS Patio",
                                "room": "Outdoor",
                                "hls_url": hls_url,
                                "source_badge": "HLS",
                            },
                        ],
                    )
                    test_camera_open = True
                    client.call("cameras.open", cameras=["hls_go2rtc"], layout=1)
                    client.call("qa.wait_for", page="cameras", timeout_ms=4000)
                    hls_info = client.call("cameras.list")
                    # Verify the exact cameras.rs StreamTransport::Hls GStreamer pipeline on host
                    # (the builder container intentionally omits gst-launch-1.0/ffmpeg), capping the
                    # decoded sample at 3 RGBA frames so a demuxer waiting on the next segment can
                    # never hang QA.
                    hls_w, hls_h = 640, 360
                    frame_bytes = hls_w * hls_h * 4
                    hls_env = {**os.environ, "GST_PLUGIN_FEATURE_RANK": SOFTWARE_GST_RANK}
                    hls_cmd = [
                        "gst-launch-1.0", "-q",
                        "souphttpsrc", f"location={hls_url}",
                        "!", "hlsdemux",
                        "!", "decodebin", "force-sw-decoders=true", "name=hlsdec",
                        "hlsdec.", "!", "queue",
                        "!", "videorate", "drop-only=true", "max-rate=10",
                        "!", "videoscale", "add-borders=true",
                        "!", "videoconvert",
                        "!", f"video/x-raw,format=RGBA,width={hls_w},height={hls_h},pixel-aspect-ratio=1/1",
                        "!", "fdsink", "fd=1", "sync=false", "async=false",
                    ]
                    hls_frames: list[Image.Image] = []
                    hls_proc = subprocess.Popen(
                        hls_cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=hls_env
                    )
                    try:
                        raw = bytearray()
                        deadline = time.monotonic() + 10.0
                        target_bytes = frame_bytes * 3
                        while len(raw) < target_bytes and time.monotonic() < deadline:
                            chunk = hls_proc.stdout.read(min(65536, target_bytes - len(raw)))
                            if not chunk:
                                break
                            raw.extend(chunk)
                        for idx in range(len(raw) // frame_bytes):
                            seg = bytes(raw[idx * frame_bytes:(idx + 1) * frame_bytes])
                            hls_frames.append(Image.frombytes("RGBA", (hls_w, hls_h), seg).convert("RGB"))
                    finally:
                        hls_proc.terminate()
                        try:
                            hls_proc.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            hls_proc.kill()
                    hls_non_black = 0.0
                    hls_min_std = 0.0
                    hls_motion = 0.0
                    if hls_frames:
                        hls_png = out_dir / "17d-camera-hls-live.png"
                        hls_frames[-1].save(hls_png)
                        captures.append({
                            "id": "17d-camera-hls-live",
                            "file": hls_png.name,
                            "size": [hls_w, hls_h],
                            "issues": [],
                        })
                        pixels = list(hls_frames[-1].getdata())
                        hls_non_black = sum(1 for r, g, b in pixels if r > 12 or g > 12 or b > 12) / max(1, len(pixels))
                        hls_min_std = min(rgb_channel_stddevs(hls_frames[-1]))
                        if len(hls_frames) >= 2:
                            hls_motion = mean_abs_pixel_diff(hls_frames[0], hls_frames[-1])
                    check(
                        "08-gate5-camera-hls-sim",
                        hls_info.get("open")
                        and hls_info.get("slots") == ["hls_go2rtc"]
                        and len(hls_frames) >= 2
                        and hls_non_black >= 0.40
                        and hls_min_std > 25.0
                        and hls_motion > 2.0,
                        f"slots={hls_info.get('slots')} decoded_frames={len(hls_frames)} "
                        f"lit={hls_non_black:.3f} min_std={hls_min_std:.1f} motion={hls_motion:.2f}",
                    )
                    client.call("cameras.close")
                    test_camera_open = False
                finally:
                    cam_server.shutdown()
                    cam_server.server_close()
            else:
                camera_id = os.environ.get("QUACK_UNIT01_CAMERA_ID", "").strip()
                if not camera_id:
                    skip("08-gate5-cameras-wall-unit01", "no explicitly permitted camera source was selected")
                else:
                    cam_info = client.call("cameras.list")
                    selected = any(c.get("id") == camera_id for c in cam_info.get("cameras", []))
                    if not selected:
                        check("08-gate5-cameras-wall-unit01", False,
                              "the explicitly selected camera source is unavailable")
                    else:
                        test_camera_open = True
                        try:
                            client.call("cameras.open", cameras=[camera_id], layout=1)
                        except Exception as exc:
                            raise RuntimeError("the explicitly selected camera source could not be opened") from exc
                        client.call("qa.wait_for", page="cameras", timeout_ms=4000)
                        deadline = time.monotonic() + 8.0
                        status = "connecting"
                        while time.monotonic() < deadline:
                            info = client.call("cameras.list")
                            status = next((c.get("status") for c in info["cameras"] if c["id"] == camera_id), None)
                            if info.get("open") and info.get("slots") == [camera_id] and status == "live":
                                break
                            time.sleep(0.15)
                        # The camera manager publishes Live only after a decoded frame arrives.
                        # A lit camera page or fallback snapshot cannot confirm a live feed.
                        check(
                            "08-gate5-cameras-wall-unit01",
                            info.get("open") and info.get("slots") == [camera_id] and status == "live",
                            f"selected source decoder status={status}",
                        )
                        client.call("cameras.close")
                        test_camera_open = False

        # ---- 9. Voice Multi-Stage + Barge-In & Portrait (800x1280) Recorded Flip -------------
        with collect_workflow("voice-and-portrait"):
            reset_clock()
            client.call("settings.patch", character_visible=False)
            client.call("qa.wait_for", page="home", timeout_ms=3000)

            voice_res = client.call(
                "qa.voice_turn",
                utterance="What time is it?",
                reply="It is quarter to nine, and the house is quiet.",
                speech_ms=520,
                end_conversation=True,
            )
            v_tap = voice_res["audio_tap"]
            after_voice = client.call("qa.wait_for", state="home", timeout_ms=4000)["snapshot"]
            check(
                "09-voice-turn-silent-speech",
                voice_res["closed"] is True
                and v_tap["nonzero_frames"] > 2000
                and "{" not in after_voice.get("voice_answer", "")
                and not after_voice.get("voice_error_visible", False),
                f"closed={voice_res['closed']} nonzero={v_tap['nonzero_frames']} rms={v_tap['rms_dbfs']:.1f}dBFS",
            )

            barge_res = client.call(
                "qa.voice_turn",
                utterance="Tell me a long story",
                reply="Once upon a midnight dreary while the appliance stayed silent...",
                speech_ms=700,
                barge_in_stop=True,
            )
            barge_snap, _ = grab("18-after-voice-stop", annotate=False, expect_non_black=0.002)
            check(
                "09-voice-barge-in-stop",
                barge_res["closed"] is True and not barge_snap.get("voice_error_visible", False),
                f"closed={barge_res['closed']} error_visible={barge_snap.get('voice_error_visible')}",
            )

            conversation_checks = runpy.run_path(str(Path(__file__).with_name("quack-e2e-voice.py")))
            conversation_checks["run_conversation_checks"](
                client, dispatch, check, grab, record_clip,
                negative_control=feature_negative_control, verify_history=not unit01,
            )

            run_volume_hud_checks(client, check, grab, record_clip)

            def _portrait_flip_and_tray():
                client.call("display.orientation_set", mode="portrait")
                client.call("qa.wait_for", portrait=True, timeout_ms=4000)
                time.sleep(0.2)
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[400, 18], [400, 310]], duration_ms=260, settle_ms=260)

            record_clip(
                "05-portrait-flip",
                "05 · Portrait 800x1280 Stance Flip",
                _portrait_flip_and_tray,
                fps=14,
                max_frames=24,
            )
            p_tray, _ = grab("19-portrait-control-tray", annotate=True, expect_non_black=0.02, expected_size=(800, 1280))
            check("09-portrait-control-swipe", p_tray["portrait"] is True and p_tray["control_open"] is True,
                  f"viewport={p_tray['viewport_width']}x{p_tray['viewport_height']} control={p_tray['control_open']}")
            client.call("qa.act", action="tap", dispatch=dispatch, x=400, y=1180, settle_ms=240)

            def open_portrait_settings():
                client.call("qa.wait_for", page="home", portrait=True, control_open=False, timeout_ms=3000)
                launch_from_grid("Settings", "quack-settings")
                client.call("qa.wait_for", page="quack-settings", portrait=True, timeout_ms=3000)

            verify_touch_entry("09-portrait-settings-touch-entry", "Portrait Clock → Apps → Settings",
                               open_portrait_settings, "settings", "quack-settings")
            time.sleep(0.32)
            grab("20-portrait-settings", annotate=False, expect_non_black=0.015, expected_size=(800, 1280))
            with collect_workflow("02-restart-cancel-portrait"):
                check_restart_cancellation(client, dispatch, grab, portrait=True)
                check("02-restart-cancel-portrait", True, "outside tap blocked and Cancel returned to Settings")

            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[24, 640], [210, 640]], duration_ms=220, settle_ms=260)
            p_back = client.call("qa.wait_for", page="home", timeout_ms=3000)["snapshot"]
            check("09-portrait-edge-swipe-back", p_back["page"] == "home", f"page={p_back['page']}")

            client.call("display.orientation_set", mode="landscape")
            client.call("qa.wait_for", portrait=False, timeout_ms=4000)

        with collect_workflow("weather-forecast-details"):
            for portrait in (False, True):
                client.call("display.orientation_set", mode="portrait" if portrait else "landscape")
                client.call("qa.wait_for", portrait=portrait, settled=True, timeout_ms=5000)
                launch_from_grid("Weather", "weather")
                check_weather_details(client, dispatch, grab, portrait)
                check("weather-forecast-details", True,
                      f"hourly detail, daily page and both return gestures passed in portrait={portrait}")

        # ---- 10. Photo Screen Saver & Zero-Typing QR Setup -----------------------------
        with collect_workflow("screensaver-and-setup"):
            test_screensaver_active = True
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            client.call("display.orientation_set", mode="landscape")
            client.call("focus.set", mode="off")
            client.call("qa.wait_for", portrait=False, focus_mode="off", timeout_ms=4000)
            reset_clock()

            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
            time.sleep(0.25)

            settings_tree = client.call("qa.ui_tree")
            ss_card = (
                next(
                    (el for el in settings_tree.get("elements", [])
                     if "configure-touch" in el.get("id", "")
                     or "screensaver-card-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in settings_tree.get("elements", [])
                     if el.get("label") in ("Screen Saver", "Configure", "SCREEN SAVER")),
                    None,
                )
            )
            if ss_card is not None:
                client.call("qa.act", action="tap", dispatch=dispatch, ref=ss_card["ref"], settle_ms=300)
            else:
                # Balanced 4x2 Landscape Settings layout: Row 4 Left card spans x=82..626, y=458..562.
                client.call("qa.act", action="tap", dispatch=dispatch, x=354, y=510, settle_ms=300)

            setup_snap = client.call("qa.wait_for", screensaver_setup_open=True, timeout_ms=3000)["snapshot"]
            grab("21-screensaver-setup", annotate=True, expect_non_black=0.02)
            min_albums = 2 if not unit01 else 0
            on_this_day_ok = (
                isinstance(setup_snap.get("screensaver_on_this_day"), bool)
                if unit01
                else (setup_snap.get("screensaver_on_this_day") is True)
            )
            check(
                "10-screensaver-setup",
                setup_snap.get("screensaver_setup_open") is True
                and setup_snap.get("screensaver_album_count", 0) >= min_albums
                and on_this_day_ok,
                f"setup_open={setup_snap.get('screensaver_setup_open')} albums={setup_snap.get('screensaver_album_count')} on_this_day={setup_snap.get('screensaver_on_this_day')}",
            )

            setup_tree = client.call("qa.ui_tree")
            add_btn = (
                next(
                    (el for el in setup_tree.get("elements", [])
                     if "add-touch" in el.get("id", "") and "empty-add-touch" not in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in setup_tree.get("elements", [])
                     if el.get("label") in ("+ Add Album", "+ Add iCloud")),
                    None,
                )
            )
            if add_btn is None:
                raise RuntimeError("'+ Add Album' button not found in qa.ui_tree")
            client.call("qa.act", action="tap", dispatch=dispatch, ref=add_btn["ref"], settle_ms=300)

            qr_snap = client.call("qa.wait_for", screensaver_qr_open=True, screensaver_qr_ready=True,
                                  timeout_ms=3000)["snapshot"]
            grab("22-screensaver-qr-setup", annotate=True, expect_non_black=0.05)
            check(
                "10-screensaver-qr-open",
                qr_snap.get("screensaver_qr_open") is True,
                f"qr_open={qr_snap.get('screensaver_qr_open')}",
            )

            if not unit01:
                qr_url = qr_snap.get("screensaver_qr_fixture_url")
                qr_parts = urllib.parse.urlsplit(qr_url or "")
                if qr_parts.port != qr_snap.get("companion_port"):
                    raise AssertionError("Photo QR must use the reachable Companion listener")
                with urllib.request.urlopen(qr_url, timeout=5) as browser:
                    check(
                        "10-screensaver-qr-browser",
                        browser.status == 200 and b"Add Photo Album" in browser.read(),
                        "Phone browser form opened on the Companion listener",
                    )

            qr_tree = client.call("qa.ui_tree")
            done_btn = (
                next(
                    (el for el in qr_tree.get("elements", [])
                     if "done-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in qr_tree.get("elements", [])
                     if el.get("label") == "Done"),
                    None,
                )
            )
            if done_btn is None:
                raise RuntimeError("QR modal 'Done' button not found in qa.ui_tree")
            client.call("qa.act", action="tap", dispatch=dispatch, ref=done_btn["ref"], settle_ms=260)
            qr_closed = client.call("qa.wait_for", screensaver_qr_open=False, timeout_ms=3000)["snapshot"]
            check(
                "10-screensaver-qr-close",
                qr_closed.get("screensaver_qr_open") is False,
                f"qr_open={qr_closed.get('screensaver_qr_open')}",
            )

            if not unit01:
                try:
                    urllib.request.urlopen(qr_url, timeout=5).close()
                except urllib.error.HTTPError as error:
                    check("10-screensaver-qr-revoked", error.code == 403, "Dismissed QR rejected")
                else:
                    check("10-screensaver-qr-revoked", False, "Dismissed QR remained usable")

            if not unit01 or qr_closed.get("screensaver_album_count", 0) > 0:
                setup_tree = client.call("qa.ui_tree")
                diptych_el = next(
                    (el for el in setup_tree.get("elements", []) if el.get("label") == "Diptych"),
                    None,
                )
                if diptych_el is not None:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=diptych_el["ref"], settle_ms=200)
                else:
                    client.call("settings.patch", screensaver_style="diptych")

                preview_el = (
                    next(
                        (el for el in setup_tree.get("elements", [])
                         if "preview-touch" in el.get("id", "")),
                        None,
                    )
                    or next(
                        (el for el in setup_tree.get("elements", [])
                         if el.get("label") == "Preview"),
                        None,
                    )
                )
                if preview_el is None:
                    raise RuntimeError("'Preview' button not found in qa.ui_tree")

                seen_memory_badges = []

                def _screensaver_transitions():
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=preview_el["ref"], settle_ms=100)
                    first_snap = client.call("qa.wait_for", screensaver_active=True, timeout_ms=3000)["snapshot"]
                    if first_snap.get("screensaver_memory_badge"):
                        seen_memory_badges.append(first_snap["screensaver_memory_badge"])
                    time.sleep(0.75)
                    snap_pre_swipe = client.call("qa.snapshot")
                    if snap_pre_swipe.get("screensaver_memory_badge"):
                        seen_memory_badges.append(snap_pre_swipe["screensaver_memory_badge"])
                    client.call(
                        "qa.act",
                        action="swipe",
                        dispatch=dispatch,
                        points=[[980, 400], [260, 400]],
                        duration_ms=220,
                        settle_ms=900,
                    )
                    snap_post_swipe = client.call("qa.snapshot")
                    if snap_post_swipe.get("screensaver_memory_badge"):
                        seen_memory_badges.append(snap_post_swipe["screensaver_memory_badge"])
                    client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=300)
                    hud_tree = client.call("qa.ui_tree")
                    clock_btn = (
                        next(
                            (el for el in hud_tree.get("elements", [])
                             if "exit-touch" in el.get("id", "")),
                            None,
                        )
                        or next(
                            (el for el in hud_tree.get("elements", [])
                             if el.get("label") == "Clock" and el.get("bounds", [0, 0, 0, 0])[1] > 600),
                            None,
                        )
                    )
                    if clock_btn is not None:
                        client.call("qa.act", action="tap", dispatch=dispatch, ref=clock_btn["ref"], settle_ms=420)
                    else:
                        client.call("screensaver.stop")
                        time.sleep(0.42)

                film_ss = record_clip(
                    "06-screensaver-transitions",
                    "06 · Screensaver Enter, Crossfade & Exit",
                    _screensaver_transitions,
                    fps=12,
                    max_frames=36,
                )
                exited_snap = client.call("qa.wait_for", screensaver_active=False, timeout_ms=3000)["snapshot"]
                check(
                    "10-screensaver-transitions-clip",
                    int(film_ss.get("frame_count", 0)) >= 2
                    and film_ss.get("black_frames") == 0
                    and float(film_ss.get("max_ui_tick_ms", 0.0)) < 16.6
                    and exited_snap.get("screensaver_active") is False,
                    f"frames={film_ss.get('frame_count')} tick={film_ss.get('max_ui_tick_ms')}ms exited={not exited_snap.get('screensaver_active')}",
                )

                client.call("screensaver.start", style="diptych")
                client.call("qa.wait_for", screensaver_active=True, timeout_ms=4000)
                time.sleep(0.75)
                ss_land, _ = grab("23-screensaver-active-landscape", annotate=False, expect_non_black=0.20)
                land_subtitle = str(ss_land.get("screensaver_subtitle", ""))
                if ss_land.get("screensaver_memory_badge"):
                    seen_memory_badges.append(ss_land["screensaver_memory_badge"])
                if not unit01 and not any("years ago today" in b for b in seen_memory_badges):
                    prev_gen = int(ss_land.get("screensaver_slide_gen", 0))
                    for _ in range(8):
                        client.call("screensaver.next")
                        client.call("qa.wait_for", screensaver_active=True, timeout_ms=3000)
                        time.sleep(0.25)
                        probe = client.call("qa.snapshot")
                        if int(probe.get("screensaver_slide_gen", 0)) == prev_gen:
                            time.sleep(0.25)
                            probe = client.call("qa.snapshot")
                        prev_gen = int(probe.get("screensaver_slide_gen", 0))
                        if probe.get("screensaver_memory_badge"):
                            seen_memory_badges.append(probe["screensaver_memory_badge"])
                        if any("years ago today" in b for b in seen_memory_badges):
                            break
                has_year_in_subtitle = bool(re.search(r"\b(?:19|20)\d{2}\b", land_subtitle))
                has_years_ago_badge = any("years ago today" in b for b in seen_memory_badges)
                check(
                    "10-screensaver-active-landscape",
                    ss_land.get("screensaver_active") is True
                    and int(ss_land.get("screensaver_slide_gen", 0)) >= 1
                    and has_year_in_subtitle
                    and (unit01 or has_years_ago_badge),
                    (
                        f"active={ss_land.get('screensaver_active')} "
                        f"slide_gen={ss_land.get('screensaver_slide_gen')} "
                        f"subtitle={land_subtitle!r} badges={seen_memory_badges}"
                    ),
                )

                client.call("display.orientation_set", mode="portrait")
                client.call("qa.wait_for", portrait=True, timeout_ms=4000)
                time.sleep(0.45)
                ss_port, _ = grab(
                    "24-screensaver-portrait",
                    annotate=False,
                    expect_non_black=0.20,
                    expected_size=(800, 1280),
                )
                check(
                    "10-screensaver-portrait",
                    ss_port.get("portrait") is True and ss_port.get("screensaver_active") is True,
                    f"portrait={ss_port.get('portrait')} active={ss_port.get('screensaver_active')}",
                )

                client.call("focus.set", mode="sleep")
                client.call("qa.wait_for", focus_mode="sleep", screensaver_active=False, timeout_ms=3000)
                time.sleep(0.45)
                ss_sleep = client.call("qa.snapshot")
                check(
                    "10-screensaver-sleep-suppressed",
                    ss_sleep.get("screensaver_active") is False,
                    f"active_in_sleep={ss_sleep.get('screensaver_active')}",
                )

                client.call("focus.set", mode="off")
                client.call("display.orientation_set", mode="landscape")
                client.call("screensaver.stop")
                client.call("qa.wait_for", focus_mode="off", portrait=False, screensaver_active=False, timeout_ms=4000)
                reset_clock()

                # 1-Tap Manual Start from Apps Grid
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[640, 782], [640, 360]], duration_ms=260, settle_ms=360)
                if client.call("qa.snapshot")["page"] != "apps":
                    client.call("app.open", app="apps")
                    client.call("qa.wait_for", page="apps", timeout_ms=3000)
                apps_tree = client.call("qa.ui_tree")
                photos_tile = next(
                    (el for el in apps_tree.get("elements", [])
                     if el.get("label") == "Photos" and el.get("role") == "Button"),
                    None,
                )
                if photos_tile is None:
                    raise RuntimeError("Apps grid has no visible Photos button")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=photos_tile["ref"], settle_ms=200)
                photos_snap = client.call("qa.wait_for", screensaver_active=True, timeout_ms=4000)["snapshot"]
                check(
                    "10-photos-app-1tap-start",
                    photos_snap.get("screensaver_active") is True and photos_snap["page"] == "apps",
                    f"active={photos_snap.get('screensaver_active')} page={photos_snap.get('page')}",
                )

                # Back & Forward Scroll + Fast Scrub (320ms)
                gen_start = int(photos_snap.get("screensaver_slide_gen", 0))
                client.call(
                    "qa.act",
                    action="swipe",
                    dispatch=dispatch,
                    points=[[980, 400], [260, 400]],
                    duration_ms=220,
                    settle_ms=450,
                )
                deadline = time.monotonic() + 3.0
                fwd_snap = client.call("qa.snapshot")
                while int(fwd_snap.get("screensaver_slide_gen", 0)) <= gen_start and time.monotonic() < deadline:
                    time.sleep(0.08)
                    fwd_snap = client.call("qa.snapshot")
                gen_fwd = int(fwd_snap.get("screensaver_slide_gen", 0))

                client.call(
                    "qa.act",
                    action="swipe",
                    dispatch=dispatch,
                    points=[[260, 400], [980, 400]],
                    duration_ms=220,
                    settle_ms=450,
                )
                deadline = time.monotonic() + 3.0
                back_snap = client.call("qa.snapshot")
                while int(back_snap.get("screensaver_slide_gen", 0)) <= gen_fwd and time.monotonic() < deadline:
                    time.sleep(0.08)
                    back_snap = client.call("qa.snapshot")
                gen_back = int(back_snap.get("screensaver_slide_gen", 0))
                check(
                    "10-screensaver-manual-scrub",
                    back_snap.get("screensaver_transition_ms") == 320
                    and gen_fwd > gen_start
                    and gen_back > gen_fwd,
                    f"transition_ms={back_snap.get('screensaver_transition_ms')} gen={gen_start}->{gen_fwd}->{gen_back}",
                )

                # Hide -> Undo Toast -> Undo
                before_hidden = int(back_snap.get("screensaver_hidden_count", 0))
                hide_res = client.call("photos", action="hide")
                hidden_snap = client.call(
                    "qa.wait_for",
                    screensaver_hidden_count=before_hidden + 1,
                    screensaver_toast="Photo hidden",
                    timeout_ms=3000,
                )["snapshot"]
                toast_tree = client.call("qa.ui_tree")
                undo_btn = (
                    next(
                        (el for el in toast_tree.get("elements", [])
                         if "undo-hide-touch" in el.get("id", "")),
                        None,
                    )
                    or next(
                        (el for el in toast_tree.get("elements", [])
                         if el.get("label") == "Undo"),
                        None,
                    )
                )
                if undo_btn is None:
                    raise RuntimeError("Screensaver 'Undo' toast button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=undo_btn["ref"], settle_ms=300)
                restored_snap = client.call("qa.wait_for", screensaver_hidden_count=before_hidden, timeout_ms=3000)["snapshot"]
                check(
                    "10-screensaver-hide-and-undo",
                    hide_res.get("ok") is True
                    and hidden_snap.get("screensaver_hidden_count") == before_hidden + 1
                    and hidden_snap.get("screensaver_toast") == "Photo hidden"
                    and hidden_snap.get("screensaver_toast_undoable") is True
                    and restored_snap.get("screensaver_hidden_count") == before_hidden,
                    (
                        f"hidden={hidden_snap.get('screensaver_hidden_count')} "
                        f"toast={hidden_snap.get('screensaver_toast')!r} "
                        f"restored_hidden={restored_snap.get('screensaver_hidden_count')}"
                    ),
                )

                # Consolidated photos voice tool fuzzy album match
                if not unit01:
                    fuzzy_res = client.call("photos", action="start", album="land")
                    fuzzy_snap = client.call("qa.wait_for", screensaver_active=True, timeout_ms=3000)["snapshot"]
                    check(
                        "10-photos-voice-fuzzy-album",
                        fuzzy_res.get("ok") is True and fuzzy_snap.get("screensaver_active") is True,
                        f"ok={fuzzy_res.get('ok')} matched={fuzzy_res.get('matched_album')!r} active={fuzzy_snap.get('screensaver_active')}",
                    )

                client.call("focus.set", mode="off")
                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", focus_mode="off", portrait=False, timeout_ms=4000)
                def leave_photo_overlay():
                    def exit_target():
                        return next(
                            (el for el in client.call("qa.ui_tree")["elements"]
                             if "exit-touch" in el.get("id", "")),
                            None,
                        )

                    photo_exit = exit_target()
                    if photo_exit is None:
                        client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=300)
                        photo_exit = exit_target()
                    if photo_exit is None:
                        raise AssertionError("Photos HUD has no exit control")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=photo_exit["ref"], settle_ms=300)
                    return client.call("qa.wait_for", screensaver_active=False, timeout_ms=3000)["snapshot"]["page"]

                page = leave_photo_overlay()
                check("10-photos-return-to-apps", page == "apps", f"page={page}")
                if not unit01:
                    client.call("screensaver.restore_hidden")
                    client.call("screensaver.set_albums", album_ids=[])
                client.call("app.open", app="clock")
                client.call("qa.wait_for", page="home", screensaver_active=False, timeout_ms=3000)
                client.call("app.open", app="photos")
                client.call("qa.wait_for", screensaver_active=True, timeout_ms=3000)
                page = leave_photo_overlay()
                check("10-photos-return-to-clock", page == "home", f"page={page}")
            else:
                if qr_closed.get("screensaver_setup_open"):
                    client.call("qa.act", action="tap", dispatch=dispatch, x=50, y=46, settle_ms=260)
                    closed_setup = client.call("qa.wait_for", screensaver_setup_open=False, timeout_ms=3000)["snapshot"]
                    check(
                        "10-screensaver-setup-close",
                        closed_setup.get("screensaver_setup_open") is False,
                        f"setup_open={closed_setup.get('screensaver_setup_open')}",
                    )
                skip(
                    "10-screensaver-slide-transitions",
                    "Unit 01 has 0 configured screensaver albums (demo-photo slide transitions skipped)",
                )
                client.call("app.open", app="clock")
                client.call("qa.wait_for", page="home", timeout_ms=3000)

        # ---- 10b. Local Web Companion & Pairing --------------------------------------------
        with collect_workflow("companion-and-pairing"):
            def find_ui_el(id_sub: str, labels: tuple[str, ...]):
                tree = client.call("qa.ui_tree")
                elems = tree.get("elements", [])
                return (
                    next((el for el in elems if id_sub in el.get("id", "")), None)
                    or next((el for el in elems if el.get("label") in labels), None)
                )

            def companion_http(port: int, method: str, path: str, body=None, headers=None, host_header=None):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                try:
                    if host_header is not None:
                        conn.putrequest(method, path, skip_host=True)
                        conn.putheader("Host", host_header)
                    else:
                        conn.putrequest(method, path)
                    raw_body = b""
                    if body is not None:
                        raw_body = body if isinstance(body, (bytes, bytearray)) else json.dumps(body).encode("utf-8")
                        conn.putheader("Content-Length", str(len(raw_body)))
                    for hk, hv in (headers or {}).items():
                        conn.putheader(hk, hv)
                    conn.endheaders(raw_body if body is not None else None)
                    resp = conn.getresponse()
                    data = resp.read()
                    resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                    return resp.status, resp_headers, data
                finally:
                    conn.close()

            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            client.call("display.orientation_set", mode="landscape")
            client.call("focus.set", mode="off")
            client.call("qa.wait_for", portrait=False, focus_mode="off", timeout_ms=4000)
            reset_clock()

            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
            time.sleep(0.25)

            comp_btn = find_ui_el("companion-touch", ("Phone Companion", "Phone"))
            if comp_btn is None:
                raise RuntimeError("'Phone Companion' button not found in qa.ui_tree")
            client.call("qa.act", action="tap", dispatch=dispatch, ref=comp_btn["ref"], settle_ms=300)

            comp_snap = client.call(
                "qa.wait_for", companion_open=True, companion_qr_ready=True, timeout_ms=4000
            )["snapshot"]
            comp_port = int(comp_snap.get("companion_port", 0) or 0)
            comp_addr = str(comp_snap.get("companion_address", "")).strip()
            grab("23-companion-qr", annotate=True, expect_non_black=0.05)
            check(
                "10b-companion-qr-open",
                comp_snap.get("companion_open") is True
                and comp_snap.get("companion_qr_ready") is True
                and comp_port > 0
                and bool(comp_addr),
                f"open={comp_snap.get('companion_open')} qr={comp_snap.get('companion_qr_ready')} port={comp_port} addr={comp_addr!r}",
            )

            if unit01:
                done_btn = find_ui_el("done-touch", ("Done",))
                if done_btn is None:
                    raise RuntimeError("Companion 'Done' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=done_btn["ref"], settle_ms=260)
                closed_comp = client.call("qa.wait_for", companion_open=False, timeout_ms=3000)["snapshot"]
                check(
                    "10b-companion-close",
                    closed_comp.get("companion_open") is False,
                    f"open={closed_comp.get('companion_open')}",
                )
                client.call("app.open", app="clock")
                client.call("qa.wait_for", page="home", timeout_ms=3000)
            else:
                st_idx, _, body_idx = companion_http(comp_port, "GET", "/")
                st_man, _, _ = companion_http(comp_port, "GET", "/manifest.json")
                st_info, _, body_info = companion_http(comp_port, "GET", "/api/info")
                info_json = json.loads(body_info.decode("utf-8"))
                st_unauth, _, _ = companion_http(comp_port, "GET", "/api/state")
                st_rebind, _, _ = companion_http(
                    comp_port, "GET", "/api/info", host_header="evil.example.com"
                )
                check(
                    "10b-companion-http-gates",
                    st_idx == 200
                    and "Quack" in body_idx.decode("utf-8", errors="replace")
                    and st_man == 200
                    and st_info == 200
                    and info_json.get("paired") is False
                    and st_unauth == 401
                    and st_rebind == 403,
                    f"idx={st_idx} man={st_man} info={st_info} paired={info_json.get('paired')} unauth={st_unauth} rebind={st_rebind}",
                )

                st_req, _, body_req = companion_http(
                    comp_port,
                    "POST",
                    "/api/pair/request",
                    body={"device_name": "E2E iPhone", "client_kind": "ios"},
                    headers={"Content-Type": "application/json"},
                )
                req_json = json.loads(body_req.decode("utf-8"))
                req_id = req_json["request_id"]
                poll_tok = req_json["poll_token"]
                verif_code = req_json["verification_code"]
                check(
                    "10b-companion-pair-request",
                    st_req == 200 and len(verif_code.replace(" ", "")) == 6,
                    f"status={st_req} code={verif_code!r}",
                )

                pend_snap = client.call(
                    "qa.wait_for",
                    companion_pending_open=True,
                    companion_pending_code=verif_code,
                    timeout_ms=4000,
                )["snapshot"]
                grab("24-companion-approve", annotate=True, expect_non_black=0.05)
                check(
                    "10b-companion-pending-ui",
                    pend_snap.get("companion_pending_open") is True
                    and pend_snap.get("companion_pending_code") == verif_code
                    and pend_snap.get("companion_pending_device") == "E2E iPhone",
                    f"device={pend_snap.get('companion_pending_device')!r} code={pend_snap.get('companion_pending_code')!r}",
                )

                approve_btn = find_ui_el("approve-touch", ("Approve Pairing", "Approve"))
                if approve_btn is None:
                    raise RuntimeError("'Approve Pairing' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=approve_btn["ref"], settle_ms=300)

                st_poll, hdr_poll, body_poll = companion_http(
                    comp_port, "GET", f"/api/pair/status?id={req_id}&poll={poll_tok}"
                )
                poll_json = json.loads(body_poll.decode("utf-8"))
                set_cookie = hdr_poll.get("set-cookie", "")
                cookie_pair = set_cookie.split(";", 1)[0].strip()
                paired_snap = client.call("qa.wait_for", companion_paired_count=1, timeout_ms=4000)["snapshot"]
                check(
                    "10b-companion-paired-cookie",
                    st_poll == 200
                    and poll_json.get("status") == "approved"
                    and cookie_pair.startswith("quack_companion=")
                    and paired_snap.get("companion_paired_count") == 1,
                    f"poll={st_poll} status={poll_json.get('status')!r} cookie={bool(cookie_pair)} count={paired_snap.get('companion_paired_count')}",
                )

                auth_headers = {"Cookie": cookie_pair}
                st_state, _, body_state = companion_http(
                    comp_port, "GET", "/api/state", headers=auth_headers
                )
                state_json = json.loads(body_state.decode("utf-8"))
                st_tool_ok, _, _ = companion_http(
                    comp_port,
                    "POST",
                    "/api/tool",
                    body={"tool": "settings.get", "args": {}},
                    headers={**auth_headers, "Content-Type": "application/json"},
                )
                st_tool_block, _, _ = companion_http(
                    comp_port,
                    "POST",
                    "/api/tool",
                    body={"tool": "agent.turn", "args": {}},
                    headers={**auth_headers, "Content-Type": "application/json"},
                )
                check(
                    "10b-companion-api-and-allowlist",
                    st_state == 200
                    and "settings" in state_json
                    and "focus" in state_json
                    and st_tool_ok == 200
                    and st_tool_block == 403,
                    f"state={st_state} ok_tool={st_tool_ok} blocked_tool={st_tool_block}",
                )

                png_buf = io.BytesIO()
                Image.new("RGB", (16, 16), (48, 128, 210)).save(png_buf, format="PNG")
                st_up, _, _ = companion_http(
                    comp_port,
                    "POST",
                    "/api/photos/upload",
                    body=png_buf.getvalue(),
                    headers={
                        **auth_headers,
                        "Content-Type": "image/png",
                        "X-Quack-Album": "e2e-trip",
                        "X-Quack-Album-Label": "E2E Trip",
                        "X-Quack-Asset-Id": "asset-001",
                    },
                )
                st_sync, _, body_sync = companion_http(
                    comp_port, "GET", "/api/photos/synced?album=e2e-trip", headers=auth_headers
                )
                sync_json = json.loads(body_sync.decode("utf-8"))
                st_del, _, _ = companion_http(
                    comp_port,
                    "DELETE",
                    "/api/photos/upload?album=e2e-trip&asset_id=asset-001",
                    headers=auth_headers,
                )
                try:
                    client.call("screensaver.remove_album", album_id="companion_e2e-trip")
                except Exception:
                    pass
                check(
                    "10b-companion-photo-sync-and-delete",
                    st_up == 200
                    and st_sync == 200
                    and any(a.get("asset_id") == "asset-001" for a in sync_json.get("assets", []))
                    and st_del == 200,
                    f"up={st_up} sync={st_sync} del={st_del}",
                )

                demo_secret = "demo-test-value-only-123456"
                try:
                    st_auth_set, _, _ = companion_http(
                        comp_port,
                        "POST",
                        "/api/auth/provider",
                        body={"provider": "gemini", "api_key": demo_secret},
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )
                    st_auth_get, _, body_auth_get = companion_http(
                        comp_port, "GET", "/api/auth/status", headers=auth_headers
                    )
                    raw_auth_get = body_auth_get.decode("utf-8")
                    auth_json = json.loads(raw_auth_get)
                    gem = next(
                        (p for p in auth_json.get("providers", []) if p.get("id") == "gemini"),
                        {},
                    )
                    check(
                        "10b-companion-ai-auth-redacted",
                        st_auth_set == 200
                        and st_auth_get == 200
                        and gem.get("configured") is True
                        and demo_secret not in raw_auth_get,
                        f"set={st_auth_set} get={st_auth_get} configured={gem.get('configured')}",
                    )
                finally:
                    companion_http(
                        comp_port,
                        "POST",
                        "/api/auth/provider",
                        body={"provider": "gemini", "disconnect": True},
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )

                # 10c. Linked Units, Family Events / Birthdays & Calm Notes
                close_for_clock = find_ui_el("done-touch", ("Done",))
                if close_for_clock is None:
                    raise RuntimeError("Companion 'Done' button not found before 10c family checks")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=close_for_clock["ref"], settle_ms=260)
                client.call("qa.wait_for", companion_open=False, timeout_ms=3000)
                client.call("app.open", app="clock")
                client.call("qa.wait_for", page="home", timeout_ms=3000)

                now_utc = time.gmtime()
                ev_id = ""
                linked_peer_id = ""
                peer_auth = {}
                try:
                    st_ev_add, _, body_ev_add = companion_http(
                        comp_port,
                        "POST",
                        "/api/family/events",
                        body={
                            "title": "Alex's Birthday",
                            "kind": "birthday",
                            "month": now_utc.tm_mon,
                            "day": now_utc.tm_mday,
                            "year": 1990,
                            "recurring_yearly": True,
                            "share_with_linked": True,
                        },
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )
                    ev_add_json = json.loads(body_ev_add.decode("utf-8"))
                    ev_id = str((ev_add_json.get("event") or {}).get("id", ""))

                    st_ev_sync, _, body_ev_sync = companion_http(
                        comp_port,
                        "POST",
                        "/api/events/sync",
                        body={
                            "source_label": "Phone Calendar",
                            "events": [
                                {
                                    "external_id": "e2e-cal-1",
                                    "title": "Family Dinner",
                                    "kind": "event",
                                    "month": now_utc.tm_mon,
                                    "day": now_utc.tm_mday,
                                    "year": now_utc.tm_year,
                                    "recurring_yearly": False,
                                    "share_with_linked": False,
                                }
                            ],
                        },
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )
                    st_ev_list, _, body_ev_list = companion_http(
                        comp_port, "GET", "/api/family/events", headers=auth_headers
                    )
                    ev_list_json = json.loads(body_ev_list.decode("utf-8"))
                    ev_titles = {e.get("title") for e in ev_list_json.get("events", [])}

                    bday_snap = client.call(
                        "qa.wait_for",
                        page="home",
                        calendar_glance_shown=True,
                        calendar_glance_kind="celebration",
                        timeout_ms=4000,
                    )["snapshot"]
                    grab("26-clock-birthday-celebration", annotate=True, expect_non_black=0.05)

                    client.call("focus.set", mode="sleep")
                    sleep_glance_snap = client.call(
                        "qa.wait_for", calendar_glance_shown=False, timeout_ms=4000
                    )["snapshot"]
                    client.call("focus.set", mode="off")
                    awake_glance_snap = client.call(
                        "qa.wait_for",
                        calendar_glance_shown=True,
                        calendar_glance_kind="celebration",
                        timeout_ms=4000,
                    )["snapshot"]
                    check(
                        "10c-family-events-clock-and-sleep",
                        st_ev_add == 200
                        and bool(ev_id)
                        and st_ev_sync == 200
                        and st_ev_list == 200
                        and "Alex's Birthday" in ev_titles
                        and "Family Dinner" in ev_titles
                        and bday_snap.get("calendar_glance_kind") == "celebration"
                        and "Alex's Birthday" in str(bday_snap.get("calendar_glance_title", ""))
                        and sleep_glance_snap.get("calendar_glance_shown") is False
                        and awake_glance_snap.get("calendar_glance_shown") is True,
                        f"add={st_ev_add} sync={st_ev_sync} title={bday_snap.get('calendar_glance_title')!r} sleep_hidden={not sleep_glance_snap.get('calendar_glance_shown')}",
                    )

                    # Fail-closed FamilyHome invite -> accept -> single-use replay -> isolation -> note + touch dismiss
                    st_inv, _, body_inv = companion_http(
                        comp_port,
                        "POST",
                        "/api/link/invite",
                        body={"scope": "family_home", "ttl_secs": 300},
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )
                    inv_code = str(json.loads(body_inv.decode("utf-8")).get("code", ""))
                    st_acc, _, body_acc = companion_http(
                        comp_port,
                        "POST",
                        "/api/link/accept",
                        body={
                            "code": inv_code,
                            "peer_unit_id": "unit-parents-e2e",
                            "peer_name": "Parents House",
                            "scope": "family_home",
                        },
                        headers={"Content-Type": "application/json"},
                    )
                    acc_json = json.loads(body_acc.decode("utf-8"))
                    peer_tok = str(acc_json.get("peer_token", ""))
                    st_replay, _, _ = companion_http(
                        comp_port,
                        "POST",
                        "/api/link/accept",
                        body={
                            "code": inv_code,
                            "peer_unit_id": "unit-replay-e2e",
                            "peer_name": "Replay",
                            "scope": "family_home",
                        },
                        headers={"Content-Type": "application/json"},
                    )

                    peer_auth = {"Authorization": "Bearer " + peer_tok}
                    st_iso_state, _, _ = companion_http(comp_port, "GET", "/api/state", headers=peer_auth)
                    st_iso_tool, _, _ = companion_http(
                        comp_port,
                        "POST",
                        "/api/tool",
                        body={"tool": "settings.get", "args": {}},
                        headers={**peer_auth, "Content-Type": "application/json"},
                    )
                    st_iso_focus, _, _ = companion_http(
                        comp_port,
                        "POST",
                        "/api/link/focus",
                        body={"mode": "sleep"},
                        headers={**peer_auth, "Content-Type": "application/json"},
                    )
                    st_feed, _, body_feed = companion_http(comp_port, "GET", "/api/link/feed", headers=peer_auth)
                    feed_json = json.loads(body_feed.decode("utf-8"))
                    feed_titles = {e.get("title") for e in feed_json.get("events", [])}

                    st_peers, _, body_peers = companion_http(comp_port, "GET", "/api/link/peers", headers=auth_headers)
                    peers_list = json.loads(body_peers.decode("utf-8")).get("peers", [])
                    if peers_list:
                        linked_peer_id = str(peers_list[0].get("id", ""))

                    check(
                        "10c-linked-units-handshake-and-isolation",
                        st_inv == 200
                        and st_acc == 200
                        and bool(peer_tok)
                        and st_replay == 401
                        and st_iso_state == 401
                        and st_iso_tool == 401
                        and st_iso_focus == 403
                        and st_feed == 200
                        and "Alex's Birthday" in feed_titles
                        and "Family Dinner" not in feed_titles
                        and st_peers == 200
                        and bool(linked_peer_id),
                        f"inv={st_inv} acc={st_acc} replay={st_replay} iso=({st_iso_state},{st_iso_tool},{st_iso_focus}) feed={st_feed}",
                    )

                    # Send calm Family Note from linked home -> Clock note glance -> real tap-to-dismiss
                    st_note, _, _ = companion_http(
                        comp_port,
                        "POST",
                        "/api/link/note",
                        body={"text": "Happy Birthday from Parents!"},
                        headers={**peer_auth, "Content-Type": "application/json"},
                    )
                    note_snap = client.call(
                        "qa.wait_for",
                        page="home",
                        calendar_glance_shown=True,
                        calendar_glance_kind="note",
                        companion_linked_count=1,
                        timeout_ms=4000,
                    )["snapshot"]
                    grab("27-clock-family-note", annotate=True, expect_non_black=0.05)

                    dismiss_el = find_ui_el("note-dismiss-touch", ("Dismiss note",))
                    if dismiss_el is None:
                        raise RuntimeError("'note-dismiss-touch' not found in qa.ui_tree")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=dismiss_el["ref"], settle_ms=300)
                    after_dismiss = client.call(
                        "qa.wait_for",
                        page="home",
                        calendar_glance_shown=True,
                        calendar_glance_kind="celebration",
                        timeout_ms=4000,
                    )["snapshot"]
                    check(
                        "10c-family-note-and-touch-dismiss",
                        st_note == 200
                        and note_snap.get("calendar_glance_kind") == "note"
                        and "Happy Birthday" in str(note_snap.get("calendar_glance_title", ""))
                        and after_dismiss.get("calendar_glance_kind") == "celebration",
                        f"note={st_note} shown={note_snap.get('calendar_glance_title')!r} after={after_dismiss.get('calendar_glance_kind')!r}",
                    )

                    # Re-open Companion overlay and verify linked pill ("1 phone · 1 linked")
                    client.call("app.open", app="settings")
                    client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
                    time.sleep(0.2)
                    reopen_comp = find_ui_el("companion-touch", ("Phone Companion", "Phone"))
                    if reopen_comp is None:
                        raise RuntimeError("Settings 'Phone Companion' button not found for linked pill check")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=reopen_comp["ref"], settle_ms=300)
                    linked_pill_snap = client.call(
                        "qa.wait_for",
                        companion_open=True,
                        companion_paired_count=1,
                        companion_linked_count=1,
                        timeout_ms=4000,
                    )["snapshot"]
                    grab("28-companion-linked-pill", annotate=True, expect_non_black=0.05)

                    # Unlink peer and verify instant token revocation
                    st_unlink, _, _ = companion_http(
                        comp_port,
                        "DELETE",
                        f"/api/link/peer?id={linked_peer_id}",
                        headers=auth_headers,
                    )
                    linked_peer_id = ""
                    st_revoked_feed, _, _ = companion_http(comp_port, "GET", "/api/link/feed", headers=peer_auth)
                    unlinked_snap = client.call(
                        "qa.wait_for", companion_linked_count=0, timeout_ms=4000
                    )["snapshot"]
                    check(
                        "10c-linked-pill-and-unlink-revoke",
                        linked_pill_snap.get("companion_linked_count") == 1
                        and st_unlink == 200
                        and st_revoked_feed == 401
                        and unlinked_snap.get("companion_linked_count") == 0,
                        f"linked={linked_pill_snap.get('companion_linked_count')} unlink={st_unlink} revoked_feed={st_revoked_feed}",
                    )
                finally:
                    if linked_peer_id:
                        companion_http(
                            comp_port, "DELETE", f"/api/link/peer?id={linked_peer_id}", headers=auth_headers
                        )
                    if ev_id:
                        companion_http(
                            comp_port, "DELETE", f"/api/family/events?id={ev_id}", headers=auth_headers
                        )
                    companion_http(
                        comp_port,
                        "POST",
                        "/api/events/sync",
                        body={"source_label": "Phone Calendar", "events": []},
                        headers={**auth_headers, "Content-Type": "application/json"},
                    )

                unpair_btn = find_ui_el("unpair-touch", ("Unpair All",))
                if unpair_btn is None:
                    raise RuntimeError("'Unpair All' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=unpair_btn["ref"], settle_ms=300)
                unpaired_snap = client.call("qa.wait_for", companion_paired_count=0, timeout_ms=4000)["snapshot"]
                st_revoked, _, _ = companion_http(
                    comp_port, "GET", "/api/state", headers=auth_headers
                )
                check(
                    "10b-companion-unpair-all",
                    unpaired_snap.get("companion_paired_count") == 0 and st_revoked == 401,
                    f"count={unpaired_snap.get('companion_paired_count')} revoked_state={st_revoked}",
                )

                done_btn = find_ui_el("done-touch", ("Done",))
                if done_btn is None:
                    raise RuntimeError("Companion 'Done' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=done_btn["ref"], settle_ms=260)
                closed_comp = client.call("qa.wait_for", companion_open=False, timeout_ms=3000)["snapshot"]
                check(
                    "10b-companion-close-landscape",
                    closed_comp.get("companion_open") is False,
                    f"open={closed_comp.get('companion_open')}",
                )

                # Portrait Phone Companion layout verification.
                client.call("display.orientation_set", mode="portrait")
                client.call("qa.wait_for", portrait=True, viewport_width=800, viewport_height=1280, timeout_ms=4000)
                client.call("app.open", app="settings")
                client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
                time.sleep(0.25)

                p_comp_btn = find_ui_el("companion-touch", ("Phone Companion", "Phone"))
                if p_comp_btn is None:
                    raise RuntimeError("Portrait 'Phone Companion' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=p_comp_btn["ref"], settle_ms=300)
                p_comp_snap = client.call(
                    "qa.wait_for", companion_open=True, companion_qr_ready=True, timeout_ms=4000
                )["snapshot"]
                grab("25-portrait-companion", annotate=True, expected_size=(800, 1280), expect_non_black=0.05)
                check(
                    "10b-portrait-companion-open",
                    p_comp_snap.get("companion_open") is True and p_comp_snap.get("companion_qr_ready") is True,
                    f"open={p_comp_snap.get('companion_open')} qr={p_comp_snap.get('companion_qr_ready')}",
                )

                p_done_btn = find_ui_el("done-touch", ("Done",))
                if p_done_btn is None:
                    raise RuntimeError("Portrait Companion 'Done' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=p_done_btn["ref"], settle_ms=260)
                p_closed = client.call("qa.wait_for", companion_open=False, timeout_ms=3000)["snapshot"]
                check(
                    "10b-portrait-companion-close",
                    p_closed.get("companion_open") is False,
                    f"open={p_closed.get('companion_open')}",
                )

                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", portrait=False, timeout_ms=4000)
                client.call("app.open", app="clock")
                client.call("qa.wait_for", page="home", timeout_ms=3000)

        with collect_workflow("play-and-canvas"):
            reset_clock()
            client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=320)
            client.call("qa.wait_for", page="apps", timeout_ms=3000)
            apps_tree = client.call("qa.ui_tree")
            play_tile = next(
                (el for el in apps_tree.get("elements", [])
                 if el.get("label") == "Games" and el.get("role") == "Button"),
                None,
            )
            play_overflow = [w for w in apps_tree.get("warnings", []) if "overflow" in str(w).lower()]
            check(
                "10d-apps-grid-play-tile",
                play_tile is not None and not play_overflow,
                f"found={play_tile is not None} overflow={len(play_overflow)}",
            )
            if play_tile is None:
                raise RuntimeError("Apps grid has no visible Games button")

            client.call("qa.act", action="tap", dispatch=dispatch, ref=play_tile["ref"], settle_ms=320)
            play_snap = client.call("qa.wait_for", page="play", timeout_ms=3500)["snapshot"]
            deadline = time.monotonic() + 3.0
            while int(play_snap.get("play_cards_count", 0)) < 3 and time.monotonic() < deadline:
                time.sleep(0.1)
                play_snap = client.call("qa.snapshot")
            grab("29-play-library", annotate=True, expect_non_black=0.05)
            check(
                "10d-play-library-loaded",
                play_snap.get("page") == "play" and int(play_snap.get("play_cards_count", 0)) >= 3,
                f"page={play_snap.get('page')} cards={play_snap.get('play_cards_count')}",
            )

            client.call("qa.audio_tap", action="clear")

            def _play_canvas_journey():
                play_tree = client.call("qa.ui_tree")
                quiz_card = next(
                    (el for el in play_tree.get("elements", [])
                     if "Guess" in str(el.get("label", "")) or str(el.get("id", "")).endswith("card-touch")),
                    None,
                )
                if quiz_card is not None:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=quiz_card["ref"], settle_ms=320)
                else:
                    client.call("canvas.show", pack_id="builtin-guess-sound")
                quiz_snap = client.call(
                    "qa.wait_for",
                    canvas_active=True,
                    canvas_template_kind="choice_quiz",
                    timeout_ms=4000,
                )["snapshot"]
                grab("30-canvas-choice-quiz", annotate=True, expect_non_black=0.05)

                round_before = int(quiz_snap.get("canvas_round_id", 0))
                quiz_tree = client.call("qa.ui_tree")
                opt_btns = [
                    el for el in quiz_tree.get("elements", [])
                    if str(el.get("id", "")).endswith("opt-touch")
                ]
                if not opt_btns:
                    raise RuntimeError("Choice Quiz has no visible opt-touch answer buttons")
                after_tap = quiz_snap
                for btn in opt_btns:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=btn["ref"], settle_ms=220)
                    after_tap = client.call("qa.snapshot")
                    if int(after_tap.get("canvas_round_id", 0)) > round_before:
                        break
                tap_stats = client.call("qa.audio_tap", action="status")
                check(
                    "10d-canvas-quiz-touch-and-sfx",
                    after_tap.get("canvas_active") is True
                    and int(after_tap.get("canvas_round_id", 0)) > round_before
                    and int(after_tap.get("canvas_score", 0)) >= 1
                    and int(tap_stats.get("nonzero_frames", 0)) > 0,
                    f"round={round_before}->{after_tap.get('canvas_round_id')} score={after_tap.get('canvas_score')} sfx_frames={tap_stats.get('nonzero_frames')}",
                )

                # Voice/tool steering via canvas.interact.
                hint_res = client.call("canvas.interact", command="show_hint", args={})
                time.sleep(0.2)
                after_hint = client.call("qa.snapshot")
                check(
                    "10d-canvas-voice-interact",
                    bool(hint_res.get("ok", True))
                    and int(after_hint.get("canvas_round_id", 0)) >= int(after_tap.get("canvas_round_id", 0)),
                    f"round={after_hint.get('canvas_round_id')} score={after_hint.get('canvas_score')}",
                )

                # Open Tier-0 Sound Memory Grid, flip two cards, and verify Portrait layout.
                client.call("canvas.show", pack_id="builtin-sound-memory")
                client.call(
                    "qa.wait_for",
                    canvas_active=True,
                    canvas_template_kind="memory_grid",
                    timeout_ms=4000,
                )
                mem_tree = client.call("qa.ui_tree")
                mem_cards = [
                    el for el in mem_tree.get("elements", [])
                    if str(el.get("id", "")).endswith("mem-touch")
                ]
                for card_el in mem_cards[:2]:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=card_el["ref"], settle_ms=180)
                grab("31-canvas-memory-grid", annotate=True, expect_non_black=0.05)

                client.call("display.orientation_set", mode="portrait")
                port_canvas = client.call(
                    "qa.wait_for",
                    portrait=True,
                    viewport_width=800,
                    viewport_height=1280,
                    canvas_active=True,
                    settled=True,
                    timeout_ms=5000,
                )["snapshot"]
                time.sleep(0.35)
                grab("32-portrait-canvas-memory", annotate=True, expected_size=(800, 1280), expect_non_black=0.05)
                check(
                    "10d-canvas-portrait-layout",
                    port_canvas.get("portrait") is True and port_canvas.get("canvas_active") is True,
                    f"portrait={port_canvas.get('portrait')} kind={port_canvas.get('canvas_template_kind')}",
                )

            record_clip(
                "07-play-canvas-interactive",
                "Play Library -> Choice Quiz -> Memory Grid -> Portrait",
                _play_canvas_journey,
                fps=12,
                max_frames=36,
                filmstrip_name="play-canvas-filmstrip.png",
            )

            # FocusMode::Sleep immediately suppresses Canvas & guarantees wpe_active == False.
            client.call("focus.set", mode="sleep")
            sleep_canvas = client.call(
                "qa.wait_for",
                focus_mode="sleep",
                canvas_active=False,
                canvas_wpe_active=False,
                timeout_ms=4000,
            )["snapshot"]
            sleep_blocked = False
            try:
                res = client.call("canvas.show", pack_id="builtin-guess-sound")
                sleep_blocked = res.get("ok") is False or bool(res.get("error"))
            except Exception:
                sleep_blocked = True
            still_closed = client.call("qa.snapshot")
            check(
                "10d-canvas-sleep-suppression-and-idle-teardown",
                sleep_canvas.get("canvas_active") is False
                and sleep_canvas.get("canvas_wpe_active") is False
                and sleep_blocked
                and still_closed.get("canvas_active") is False,
                f"active={still_closed.get('canvas_active')} wpe_active={still_closed.get('canvas_wpe_active')} blocked={sleep_blocked}",
            )

            client.call("focus.set", mode="off")
            client.call("display.orientation_set", mode="landscape")
            client.call("qa.wait_for", focus_mode="off", portrait=False, timeout_ms=4000)
            reset_clock()

        # ---- 11. Auto Presence Sensing & Setup Overlay ------------------------------
        with collect_workflow("auto-presence"):
            test_presence_active = True
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            # Exercise Near on the Clock independently of time-of-day Weather.
            client.call("settings.patch", morning_weather_enabled=False)
            client.call("display.orientation_set", mode="landscape")
            client.call("focus.set", mode="off")
            client.call("qa.wait_for", focus_mode="off", portrait=False, timeout_ms=4000)
            reset_clock()

            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
            time.sleep(0.2)

            settings_tree = client.call("qa.ui_tree")
            auto_wake_btn = (
                next(
                    (el for el in settings_tree.get("elements", [])
                     if "presence-setup-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in settings_tree.get("elements", [])
                     if el.get("label") == "Auto Wake"),
                    None,
                )
            )
            if auto_wake_btn is None:
                raise RuntimeError("'Auto Wake' button not found in Settings qa.ui_tree")
            client.call("qa.act", action="tap", dispatch=dispatch, ref=auto_wake_btn["ref"], settle_ms=260)
            setup_snap = client.call("qa.wait_for", presence_setup_open=True, timeout_ms=3000)["snapshot"]
            grab("23-presence-setup", annotate=True, expect_non_black=0.05)

            setup_tree = client.call("qa.ui_tree")
            dark_sleep_row = (
                next(
                    (el for el in setup_tree.get("elements", [])
                     if "dark-sleep-row-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in setup_tree.get("elements", [])
                     if el.get("label") == "Sleep When Dark or Empty"),
                    None,
                )
            )
            if dark_sleep_row is None:
                raise RuntimeError("'Sleep When Dark or Empty' row not found in qa.ui_tree")
            if setup_snap.get("presence_dark_sleep") is not True:
                client.call("qa.act", action="tap", dispatch=dispatch, ref=dark_sleep_row["ref"], settle_ms=220)

            ultra_row = (
                next(
                    (el for el in setup_tree.get("elements", [])
                     if "ultrasonic-row-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in setup_tree.get("elements", [])
                     if el.get("label") == "Ultrasonic Approach"),
                    None,
                )
            )
            if ultra_row is None:
                raise RuntimeError("'Ultrasonic Approach' row not found in qa.ui_tree")
            if setup_snap.get("presence_ultrasonic") is not True:
                client.call("qa.act", action="tap", dispatch=dispatch, ref=ultra_row["ref"], settle_ms=220)

            toggled_snap = client.call(
                "qa.wait_for",
                presence_dark_sleep=True,
                presence_ultrasonic=True,
                timeout_ms=3000,
            )["snapshot"]
            check(
                "11-presence-setup-toggles",
                toggled_snap.get("presence_setup_open") is True
                and toggled_snap.get("presence_dark_sleep") is True
                and toggled_snap.get("presence_ultrasonic") is True
                and toggled_snap.get("presence_ultrasonic_active") is False,
                f"dark_sleep={toggled_snap.get('presence_dark_sleep')} ultrasonic={toggled_snap.get('presence_ultrasonic')} ultra_active={toggled_snap.get('presence_ultrasonic_active')}",
            )

            close_tree = client.call("qa.ui_tree")
            done_btn = (
                next(
                    (el for el in close_tree.get("elements", [])
                     if "presence-done-touch" in el.get("id", "")),
                    None,
                )
                or next(
                    (el for el in close_tree.get("elements", [])
                     if el.get("label") == "Done"),
                    None,
                )
            )
            if done_btn is None:
                raise RuntimeError("Presence Setup 'Done' button not found in qa.ui_tree")
            client.call("qa.act", action="tap", dispatch=dispatch, ref=done_btn["ref"], settle_ms=240)
            client.call("qa.wait_for", presence_setup_open=False, timeout_ms=3000)

            # 2. Return to Clock and inject Near approach -> verify glance pill visually.
            reset_clock()
            client.call("qa.presence", action="inject", zone="near", distance_m=0.72)
            near_snap = client.call(
                "qa.wait_for",
                page="home",
                presence_near=True,
                presence_zone="near",
                timeout_ms=3000,
            )["snapshot"]
            grab("24-presence-near-clock", annotate=True, expect_non_black=0.02)
            check(
                "11-presence-near-approach-pill",
                near_snap.get("presence_near") is True and near_snap.get("presence_zone") == "near",
                f"near={near_snap.get('presence_near')} zone={near_snap.get('presence_zone')}",
            )

            # 3. Away + low lux -> soft sleep (screen_off == True).
            client.call("qa.presence", action="inject", zone="away", lux=0.2)
            away_snap = client.call(
                "qa.wait_for",
                presence_zone="away",
                screen_off=True,
                timeout_ms=3000,
            )["snapshot"]
            check(
                "11-presence-away-dark-sleep",
                away_snap.get("presence_zone") == "away"
                and away_snap.get("screen_off") is True
                and away_snap.get("presence_dark_room") is True,
                f"zone={away_snap.get('presence_zone')} screen_off={away_snap.get('screen_off')} dark_room={away_snap.get('presence_dark_room')}",
            )

            # 4. Sleep focus lockout: Near must NOT wake screen or show approach pill.
            client.call("focus.set", mode="sleep")
            client.call("qa.wait_for", focus_mode="sleep", timeout_ms=3000)
            sleep_near_res = client.call("qa.presence", action="inject", zone="near", distance_m=0.6)
            sleep_near = sleep_near_res["snapshot"]
            check(
                "11-presence-sleep-focus-lockout",
                sleep_near.get("presence_near") is False and sleep_near.get("screen_off") is True,
                f"near={sleep_near.get('presence_near')} screen_off={sleep_near.get('screen_off')}",
            )

            # 5. Still in Sleep focus: Wave triggers dim peek (screen_off == False).
            client.call("qa.presence", action="inject", zone="wave")
            wave_peek = client.call(
                "qa.wait_for",
                presence_dim_peek=True,
                screen_off=False,
                timeout_ms=3000,
            )["snapshot"]
            check(
                "11-presence-sleep-wave-dim-peek",
                wave_peek.get("presence_dim_peek") is True and wave_peek.get("screen_off") is False,
                f"dim_peek={wave_peek.get('presence_dim_peek')} screen_off={wave_peek.get('screen_off')}",
            )

            # 6. Reset override and Focus.
            client.call("qa.presence", action="reset")
            client.call("focus.set", mode="off")
            client.call("qa.wait_for", focus_mode="off", screen_off=False, timeout_ms=3000)

        # ---- 12. All-Screens Left-to-Right Edge-Swipe-Back Matrix & Reaction Latency ---------
        if not unit01:
            with collect_workflow("edge-swipe-and-latency"):
                client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
                client.call("display.orientation_set", mode="landscape")
                client.call("focus.set", mode="off")
                client.call("qa.wait_for", portrait=False, focus_mode="off", timeout_ms=4000)
                reset_clock()

                reaction_ms: dict[str, float] = {}
                swipe_results: dict[str, bool] = {}

                def swipe_back(label: str, *, y: int = 400, expect: dict):
                    t0 = time.monotonic()
                    client.call(
                        "qa.act",
                        action="swipe",
                        dispatch=dispatch,
                        points=[[30, y], [230, y]],
                        duration_ms=200,
                        settle_ms=0,
                    )
                    snap = client.call("qa.wait_for", timeout_ms=3500, **expect)["snapshot"]
                    elapsed = round((time.monotonic() - t0) * 1000.0, 1)
                    reaction_ms[f"swipe_back_{label}"] = elapsed
                    ok = all(snap.get(k) == v for k, v in expect.items())
                    swipe_results[label] = ok
                    return snap

                # 1. Clock -> Apps tap latency + top-left corner swipe-back (y=48, past 25px bezel deadzone).
                t0 = time.monotonic()
                client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=0)
                client.call("qa.wait_for", page="apps", timeout_ms=3500)
                reaction_ms["tap_clock_to_apps"] = round((time.monotonic() - t0) * 1000.0, 1)
                swipe_back("apps_corner", y=48, expect={"page": "home"})

                # 2. Apps -> Settings tap latency + mid-edge swipe-back.
                client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=260)
                client.call("qa.wait_for", page="apps", timeout_ms=3000)
                t0 = time.monotonic()
                tap_grid_tile("Settings", "quack-settings")
                reaction_ms["tap_apps_to_settings"] = round((time.monotonic() - t0) * 1000.0, 1)
                swipe_back("settings_mid", y=400, expect={"page": "home"})

                # 3-8. App pages: Home (top-left corner), Sounds, Characters, AirPlay, YouTube, Timers.
                for app_name, page_name, y_pos in (
                    ("home", "home-app", 48),
                    ("sounds", "sounds-library", 400),
                    ("characters", "character-library", 400),
                    ("airplay", "airplay", 400),
                    ("youtube", "youtube", 400),
                    ("timers", "timers", 400),
                ):
                    client.call("app.open", app=app_name)
                    client.call("qa.wait_for", page=page_name, timeout_ms=3000)
                    time.sleep(0.15)
                    swipe_back(app_name, y=y_pos, expect={"page": "home"})

                # 9. Play library steps back 1 level to Apps.
                client.call("app.open", app="play")
                client.call("qa.wait_for", page="play", timeout_ms=3000)
                time.sleep(0.15)
                swipe_back("play_to_apps", y=400, expect={"page": "apps"})

                # 10. Interactive Canvas closes cleanly on left-edge swipe-back.
                client.call("canvas.show", pack_id="builtin-guess-sound")
                client.call("qa.wait_for", canvas_active=True, timeout_ms=4000)
                time.sleep(0.15)
                swipe_back("canvas_overlay", y=400, expect={"canvas_active": False})

                # 11 & 12. Settings overlays (Phone Companion & Screen Saver Setup) step back 1 level to Settings.
                client.call("app.open", app="settings")
                client.call("qa.wait_for", page="quack-settings", timeout_ms=3000)
                time.sleep(0.2)
                st_tree = client.call("qa.ui_tree")
                comp_el = next((el for el in st_tree.get("elements", []) if "companion-touch" in el.get("id", "")), None)
                if comp_el is not None:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=comp_el["ref"], settle_ms=240)
                    client.call("qa.wait_for", companion_open=True, timeout_ms=3500)
                    swipe_back("companion_overlay", y=400, expect={"companion_open": False, "page": "quack-settings"})
                else:
                    swipe_results["companion_overlay"] = False

                ss_el = next((el for el in st_tree.get("elements", []) if "screensaver-card-touch" in el.get("id", "") or "configure-touch" in el.get("id", "")), None)
                if ss_el is not None:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=ss_el["ref"], settle_ms=240)
                    client.call("qa.wait_for", screensaver_setup_open=True, timeout_ms=3500)
                    swipe_back("screensaver_setup_overlay", y=400, expect={"screensaver_setup_open": False, "page": "quack-settings"})
                else:
                    swipe_results["screensaver_setup_overlay"] = False

                # 13. Portrait top-left corner swipe-back from Apps -> Clock.
                client.call("display.orientation_set", mode="portrait")
                client.call("qa.wait_for", portrait=True, viewport_width=800, viewport_height=1280, settled=True, timeout_ms=4000)
                client.call("app.open", app="apps")
                client.call("qa.wait_for", page="apps", portrait=True, timeout_ms=3000)
                time.sleep(0.15)
                swipe_back("portrait_apps_corner", y=48, expect={"page": "home", "portrait": True})

                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", portrait=False, settled=True, timeout_ms=4000)
                reset_clock()

                timings["reaction_ms"] = reaction_ms
                failed_swipes = [k for k, ok in swipe_results.items() if not ok]
                check(
                    "12-edge-swipe-back-matrix",
                    len(swipe_results) == 13 and not failed_swipes,
                    f"passed={len(swipe_results) - len(failed_swipes)}/{len(swipe_results)} failed={failed_swipes}",
                )
                reaction_budget_ms = 1500.0
                slow_actions = {k: v for k, v in reaction_ms.items() if v >= reaction_budget_ms}
                max_react = max(reaction_ms.values()) if reaction_ms else 0.0
                check(
                    "12-reaction-latency-budget",
                    bool(reaction_ms) and not slow_actions,
                    f"max={max_react:.1f}ms budget={reaction_budget_ms:.0f}ms slow={slow_actions} samples={reaction_ms}",
                )

                # Anti-flash transition proof: record 20 fps single-hop transitions across
                # Clock->Apps, Apps->Settings, and Settings->Clock and verify zero black-frame dips,
                # zero bright spikes above either endpoint, and zero 1-frame flicker reversals.
                reset_clock()
                hop_audits = {}
                hop_ok = True
                edge_smooth = None
                for hop_id, hop_title, hop_fps, hop_max_frames, hop_fn in (
                    (
                        "08a-transition-clock-to-apps",
                        "08a · Transition Clock -> Apps (Zero-Flash)",
                        20,
                        24,
                        lambda: (
                            client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=220),
                            client.call("qa.wait_for", page="apps", settled=True, timeout_ms=3000),
                        ),
                    ),
                    (
                        "08b-transition-apps-to-settings",
                        "08b · Transition Apps -> Settings (Zero-Flash)",
                        20,
                        24,
                        lambda: (
                            tap_grid_tile("Settings", "quack-settings"),
                            client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000),
                        ),
                    ),
                    (
                        "08c-transition-settings-to-clock",
                        "08c · Transition Settings -> Clock (Zero-Flash)",
                        24,
                        36,
                        lambda: (
                            client.call(
                                "qa.act",
                                action="swipe",
                                dispatch=dispatch,
                                points=[[30, 400], [230, 400]],
                                duration_ms=240,
                                settle_ms=260,
                            ),
                            client.call("qa.wait_for", page="home", settled=True, timeout_ms=3000),
                        ),
                    ),
                ):
                    film_hop = record_clip(hop_id, hop_title, hop_fn, fps=hop_fps, max_frames=hop_max_frames)
                    audit = audit_transition_frames(film_hop.get("frames_png_base64") or [])
                    hop_audits[hop_id] = {
                        "black_frames": film_hop.get("black_frames"),
                        "tick_ms": film_hop.get("max_ui_tick_ms"),
                        **audit,
                    }
                    if hop_id == "08c-transition-settings-to-clock":
                        edge_smooth = audit_drag_smoothness(film_hop.get("frames_png_base64") or [])
                    if (
                        film_hop.get("black_frames", 1) != 0
                        or float(film_hop.get("max_ui_tick_ms", 99.0)) >= 16.6
                        or not audit["ok"]
                    ):
                        hop_ok = False
                check("12-transition-no-flash", hop_ok, f"hops={hop_audits}")
                check(
                    "12-edge-swipe-back-smoothness",
                    bool(edge_smooth and edge_smooth["ok"]),
                    f"smooth={edge_smooth}",
                )

                # Clock Face Editor long-press ergonomics check (hold Clock -> swipe carousel -> Done button visible -> tap Done).
                reset_clock()
                client.call("qa.act", action="long_press", dispatch=dispatch, x=640, y=380, hold_ms=650, settle_ms=320)
                ed_tree = client.call("qa.ui_tree")
                ed_done = next(
                    (el for el in ed_tree.get("elements", [])
                     if el.get("role") == "Button" and el.get("label") == "Done"),
                    None,
                )
                ed_closed = False
                if ed_done is not None:
                    film_ed = record_clip(
                        "08f-clock-editor-swipe",
                        "08f · Clock Editor Swipe",
                        lambda: client.call(
                            "qa.act",
                            action="swipe",
                            dispatch=dispatch,
                            points=[[900, 380], [420, 380]],
                            duration_ms=240,
                            settle_ms=260,
                        ),
                        fps=24,
                        max_frames=36,
                    )
                    ed_smooth = audit_drag_smoothness(film_ed.get("frames_png_base64") or [])
                    check("12-clock-editor-swipe-smoothness", ed_smooth["ok"], f"smooth={ed_smooth}")
                    client.call(
                        "qa.act",
                        action="swipe",
                        dispatch=dispatch,
                        points=[[420, 380], [900, 380]],
                        duration_ms=200,
                        settle_ms=220,
                    )
                    ed_back_tree = client.call("qa.ui_tree")
                    ed_done_now = next(
                        (el for el in ed_back_tree.get("elements", [])
                         if el.get("role") == "Button" and el.get("label") == "Done"),
                        ed_done,
                    )
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=ed_done_now["ref"], settle_ms=240)
                    ed_after_tree = client.call("qa.ui_tree")
                    ed_closed = not any(
                        el.get("role") == "Button" and el.get("label") == "Done"
                        for el in ed_after_tree.get("elements", [])
                    )
                else:
                    check("12-clock-editor-swipe-smoothness", False, "clock editor did not open")
                check(
                    "12-clock-editor-long-press",
                    ed_done is not None and ed_closed,
                    f"opened={ed_done is not None} closed={ed_closed}",
                )

                # Edge-swipe cancel proof: drag past 84px then slide back left before releasing -> stays on Settings.
                client.call("app.open", app="settings")
                client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000)
                client.call(
                    "qa.act",
                    action="swipe",
                    dispatch=dispatch,
                    points=[[30, 400], [160, 400], [52, 400]],
                    duration_ms=260,
                    settle_ms=240,
                )
                cancel_snap = client.call("qa.snapshot")
                check(
                    "12-edge-swipe-cancel",
                    cancel_snap.get("page") == "quack-settings",
                    f"stayed_on={cancel_snap.get('page')}",
                )
                reset_clock()

                # Control Tray top-z bottom grabber pill swipe-up-to-close proof.
                client.call(
                    "qa.act",
                    action="swipe",
                    dispatch=dispatch,
                    points=[[640, 18], [640, 310]],
                    duration_ms=220,
                    settle_ms=240,
                )
                tray_open_snap = client.call("qa.wait_for", control_open=True, settled=True, timeout_ms=3000)["snapshot"]
                grabber_y = max(320, int(round(float(tray_open_snap.get("control_height") or 620))) - 28)
                film_close = record_clip(
                    "08e-control-tray-grabber-close",
                    "08e · Control Tray Grabber Close",
                    lambda: client.call(
                        "qa.act",
                        action="swipe",
                        dispatch=dispatch,
                        points=[[640, grabber_y], [640, max(120, grabber_y - 260)]],
                        duration_ms=240,
                        settle_ms=260,
                    ),
                    fps=24,
                    max_frames=36,
                )
                tray_closed_snap = client.call("qa.wait_for", control_open=False, settled=True, timeout_ms=3000)["snapshot"]
                close_smooth = audit_drag_smoothness(film_close.get("frames_png_base64") or [])
                check(
                    "12-control-tray-grabber-swipe-close",
                    tray_open_snap.get("control_open") is True
                    and tray_closed_snap.get("control_open") is False
                    and close_smooth["ok"],
                    f"opened={tray_open_snap.get('control_open')} closed={not tray_closed_snap.get('control_open')} smooth={close_smooth}",
                )

                # Voice Mode opaque zero-flash proof (20 fps clip across simulated turn).
                film_voice = record_clip(
                    "08d-voice-mode-no-flash",
                    "08d · Voice Mode Zero-Flash Proof",
                    lambda: (
                        client.call(
                            "qa.voice_turn",
                            utterance="Good morning Quack",
                            reply="Good morning! Everything is calm and ready.",
                            speech_ms=320,
                            end_conversation=True,
                        ),
                        client.call("qa.wait_for", state="home", settled=True, timeout_ms=4000),
                    ),
                    fps=20,
                    max_frames=28,
                )
                v_audit = audit_transition_frames(film_voice.get("frames_png_base64") or [])
                check(
                    "12-voice-mode-no-flash",
                    film_voice.get("black_frames", 1) == 0
                    and float(film_voice.get("max_ui_tick_ms", 99.0)) < 16.6
                    and v_audit["black_dips"] == 0
                    and v_audit["flicker_reversals"] == 0,
                    f"black_frames={film_voice.get('black_frames')} tick={film_voice.get('max_ui_tick_ms')}ms audit={v_audit}",
                )

        if unit01:
            with collect_workflow("unit01-kms-character-latency"):
                reset_clock()
                client.call("settings.patch", character_visible=True, presence_auto_sync=False,
                            custom_family_group=[])
                current = client.call("settings.get")["settings"]["active_character_id"]
                kits = client.call("character.list")["characters"]
                before = client.call("qa.wait_for", page="home", state="home", character_ready=True, stage_pose="Idle",
                                     stage_order=[current], kms_stage_character_id=current, timeout_ms=3000)["snapshot"]
                prepared = set(before["character_prepared_idle_ids"])
                target = next((kit["id"] for kit in kits
                               if kit["enabled"] and kit["id"] != current and kit["id"] not in prepared), None)
                if target is None:
                    raise RuntimeError("character switch measurement requires an enabled kit with no prepared Idle pose")

                started = time.monotonic()
                client.call("character.set", id=target)
                timings["character_tool_response_ms"] = (time.monotonic() - started) * 1000
                shown = client.call("qa.wait_for", page="home", state="home", character_ready=True, stage_pose="Idle",
                                    stage_order=[target], kms_stage_character_id=target, timeout_ms=3000)["snapshot"]
                if shown["kms_submitted_frames"] <= before["kms_submitted_frames"]:
                    raise RuntimeError("no new KMS frame submitted for the cold character")
                timings["character_switch_ms"] = (time.monotonic() - started) * 1000
                timings.update(shown["stage_character_timing"])

            with collect_workflow("unit01-kms-rotation-latency"):
                reset_clock()
                client.call("qa.wait_for", kms_submitted_rotation=270, portrait=False, timeout_ms=3000)
                for orientation, degrees, viewport in (
                    ("portrait", 0, (800, 1280)), ("landscape", 270, (1280, 800)),
                ):
                    before = client.call("qa.snapshot")
                    if before.get("kms_submitted_rotation") == degrees:
                        raise RuntimeError(f"screen already at the {orientation} KMS rotation")
                    started = time.monotonic()
                    client.call("display.orientation_set", mode=orientation)
                    rotated = client.call(
                        "qa.wait_for", kms_submitted_rotation=degrees, portrait=orientation == "portrait",
                        viewport_width=viewport[0], viewport_height=viewport[1], timeout_ms=3000,
                    )["snapshot"]
                    if rotated["kms_submitted_frames"] <= before["kms_submitted_frames"]:
                        raise RuntimeError(f"no new KMS frame submitted for {orientation}")
                    timings[f"rotation_to_{orientation}_ms"] = (time.monotonic() - started) * 1000

            with collect_workflow("unit01-frame-cpu"):
                reset_clock()
                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", page="home", portrait=False, orient_settle=1.0,
                            control_open=False, settled=True, timeout_ms=3500)

                cpu_samples = {}

                @contextlib.contextmanager
                def measure_workload(name):
                    client.call("qa.frame_cpu", action="start")
                    try:
                        yield
                    finally:
                        cpu_samples[name] = client.call("qa.frame_cpu", action="stop")

                # Include every frame of the tray's visible entrance, then
                # isolate slider frames from the preceding orientation change.
                with measure_workload("tray_open"):
                    client.call("qa.act", action="swipe", dispatch=dispatch,
                                points=[[640, 18], [640, 310]], duration_ms=260, settle_ms=350)
                    client.call("qa.wait_for", control_open=True, control_y=0.0, settled=True, timeout_ms=3000)

                observed_volumes = [client.call("qa.snapshot")["volume"]]
                with measure_workload("slider_drags"):
                    for start_x, end_x in ((360, 680), (680, 360), (360, 680)):
                        client.call("qa.act", action="drag", dispatch=dispatch,
                                    points=[[start_x, 400], [end_x, 400]], duration_ms=760, settle_ms=100)
                        end = client.call("qa.snapshot")
                        if not end["control_open"]:
                            raise RuntimeError("Control Tray closed during volume measurement")
                        observed_volumes.append(end["volume"])

                worst, sample = max(cpu_samples.items(), key=lambda item: item[1]["max_frame_cpu_ms"])
                timings["kms_rendered_frames"] = cpu_samples["slider_drags"]["rendered_frames"]
                timings["kms_cpu_clock_failures"] = sum(item["clock_failures"] for item in cpu_samples.values())
                timings["max_frame_cpu_ms"] = sample["max_frame_cpu_ms"]
                timings["kms_frame_cpu_details"] = {"workload": worst, **sample}
                timings["kms_frame_cpu_workloads"] = cpu_samples
                check(
                    "10-unit01-frame-cpu-workload",
                    cpu_samples["tray_open"]["rendered_frames"] > 1 and len(set(observed_volumes)) >= 2,
                    f"tray_frames={cpu_samples['tray_open']['rendered_frames']} volume={observed_volumes}",
                )

        if stage_fixtures:
            with collect_workflow("stage-fixtures"):
                sleep_scales = stage_sleep_scales or {}

                def wait_for_stage(predicate, detail, timeout=8):
                    until = time.monotonic() + timeout
                    while True:
                        stage = client.call("qa.snapshot")
                        if predicate(stage):
                            return stage
                        if time.monotonic() > until:
                            raise RuntimeError(f"{detail}: {stage.get('stage_order')}, {stage.get('stage_mood')}")
                        time.sleep(0.08)

                def capture_arrival(id):
                    client.call("qa.record", action="start", fps=8, max_frames=24)
                    client.call("qa.stage_fixture", id=id, home=True)
                    stage = wait_for_stage(
                        lambda stage: id in stage["stage_order"],
                        f"{id} did not join stage cast",
                    )
                    settled = client.call("qa.wait_for", page="home", settled=True, timeout_ms=4000)["snapshot"]
                    check(
                        f"11-arrival-direct-{id}",
                        "stage_arrival" not in settled and id in settled["stage_order"],
                        f"{id} joined stage directly without corner-peek overlay",
                    )
                    grab(f"stage-14-arrival-{id}", annotate=False)
                    film = client.call("qa.record", action="stop", include_base64=True, thumb_width=640, timeout=30)
                    path = out_dir / f"stage-arrival-{id}-filmstrip.png"
                    path.write_bytes(base64.b64decode(film["filmstrip_png_base64"]))
                    check(f"11-arrival-{id}", film["black_frames"] == 0, f"{film['frame_count']} frames")
                    return path, film["frame_count"]

                def capture_visible_stage(label):
                    grab(label, annotate=False)
                    with Image.open(out_dir / f"{label}.png") as frame:
                        lit_ratio = stage_lit_ratio(frame, (0, 80, 640, 730))
                    check(f"11-visible-{label}", lit_ratio > 0.02, f"lit fraction on stage={lit_ratio:.3f}")

                def capture_stage_sizes(label, cast, portrait, pose):
                    def complete_cast(snapshot):
                        rows = snapshot["family_sprites"]
                        return ({row["id"] for row in rows} == cast and len(rows) == len(cast)
                                and all(not row["leaving"] for row in rows))

                    client.call("qa.wait_for", page="home", portrait=portrait, stage_pose=pose,
                                stage_solo=None, settled=True, timeout_ms=5000)
                    wait_for_stage(complete_cast, f"{label}: outgoing cast did not clear")
                    size = (800, 1280) if portrait else (1280, 800)
                    snapshot, _ = grab(label, annotate=False, expected_size=size)
                    slots = snapshot["stage_sprites"]
                    if (snapshot["stage_pose"] != pose or not complete_cast(snapshot)
                            or {s["id"] for s in slots} != cast or len(slots) != len(cast)):
                        raise RuntimeError(f"{label}: expected cast {sorted(cast)} in {pose}, got {slots}")

                    def center_x(bounds):
                        return bounds[0] + bounds[2] / 2

                    tree = client.call("qa.ui_tree")["elements"]
                    members = {tuple(elem["bounds"]) for elem in tree if elem.get("type") == "FamilyMember"}
                    if len(members) != len(slots):
                        raise RuntimeError(f"{label}: expected {len(slots)} rendered members, got {len(members)}")
                    slots.sort(key=lambda sprite: center_x(sprite["bounds"]))
                    visible = {}
                    for slot, bounds in zip(slots, sorted(members, key=center_x)):
                        x, y, width, height = bounds
                        if x < -1 or y < -1 or x + width > size[0] + 1 or y + height > size[1] + 1:
                            raise RuntimeError(f"{label}: {slot['id']} extends outside the viewport: {bounds}")
                        if abs(center_x(bounds) - center_x(slot["bounds"])) > max(4, slot["bounds"][2] * 0.06):
                            raise RuntimeError(f"{label}: rendered member does not align with slot {slot}: {bounds}")
                        visible[slot["id"]] = (width, height)
                    crop = (
                        round(min(x for x, _, _, _ in members)),
                        round(min(y for _, y, _, _ in members)),
                        round(max(x + width for x, _, width, _ in members)),
                        round(max(y + height for _, y, _, height in members)),
                    )
                    with Image.open(out_dir / f"{label}.png") as frame:
                        lit_ratio = stage_lit_ratio(frame, crop)
                    check(f"11-visible-{label}", lit_ratio > 0.02, f"lit fraction on stage={lit_ratio:.3f}")
                    if pose == "Sleeping":
                        check("11-sleep-still-portrait" if portrait else "11-sleep-still",
                              snapshot["stage_solo"] is None,
                              f"{pose} pose with no active choreography")
                    return visible

                def check_sleep_envelopes(stance, awake, asleep):
                    # A reclining pose trades height for width. Compare its longest
                    # side to the upright height adjusted by any authored scale.
                    expected = {member: height * sleep_scales.get(member, 1.0)
                                for member, (_, height) in awake.items()}
                    ratios = {member: max(asleep[member]) / length
                              for member, length in expected.items()}
                    oversized = [member for member, ratio in ratios.items() if ratio > 1.12]
                    undersized = [member for member, ratio in ratios.items() if ratio < 0.88]
                    sizes = ", ".join(
                        f"{member} {width:.0f}x{height:.0f}->{asleep[member][0]:.0f}x{asleep[member][1]:.0f}"
                        f" (expected {expected[member]:.0f}px)"
                        for member, (width, height) in awake.items()
                    )
                    check(f"11-sleep-body-envelope-{stance}", not oversized and not undersized,
                          f"{sizes}. Oversized={oversized}, shrunk={undersized}")

                client.call("qa.lease", action="renew", audible=False, ttl_secs=360)
                reset_clock()
                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", portrait=False, settled=True, timeout_ms=4000)
                kits = client.call("character.list")["characters"]
                enabled_ids = {kit["id"] for kit in kits if kit["enabled"]}
                arrivals = ("atlas", "nova")
                pinned = stage_pins or ["alfred", "pip", "bark", "ember"]
                if set(pinned) & set(arrivals) or not (set(pinned) | set(arrivals)) <= enabled_ids:
                    raise RuntimeError("Stage pins must name enabled kits distinct from the two arrival fixtures")
                if stage_heights and not stage_heights.keys() <= set(pinned) | set(arrivals):
                    raise RuntimeError("Stage heights must name cast members or arrival fixtures")
                sleep_cast = set(pinned) if stage_pins else set(pinned) | set(arrivals)
                if not sleep_scales.keys() <= sleep_cast:
                    raise RuntimeError("Stage Sleep scales must name members of the Sleep cast")
                for member_id in arrivals:
                    client.call("qa.stage_fixture", id=member_id, home=False)
                client.call("focus.set", mode="off")
                height_edits = [{"id": member_id, "cm": cm} for member_id, cm in (stage_heights or {}).items()]
                client.call("settings.patch", character_visible=True, presence_auto_sync=True,
                            custom_family_group=pinned, character_order=[], character_heights_cm=height_edits)
                client.call("qa.wait_for", stage_mood="idle", timeout_ms=4000)
                wait_for_stage(lambda stage: set(stage["stage_order"]) == set(pinned) and stage["stage_pose"] == "Idle",
                               "initial cast did not load")
                initial_snap = client.call("qa.snapshot")
                check("11-initial-presence",
                      "stage_arrival" not in initial_snap and set(initial_snap["stage_order"]) == set(pinned),
                      "startup cast loaded directly with no corner peek")
                arrival_films = [capture_arrival(member_id) for member_id in arrivals]
                arrival_lit_ratio = build_stage_motion_proof(out_dir / "stage-arrival.mp4", arrival_films)
                check("11-arrival-cast-stays-visible", arrival_lit_ratio > 0.015,
                      f"minimum lit fraction on stage={arrival_lit_ratio:.3f}")
                stage_motion["stage-arrival.mp4"] = str(out_dir / "stage-arrival.mp4")
                expected_cast = set(pinned) | set(arrivals)
                cast = wait_for_stage(lambda stage: set(stage["stage_order"]) == expected_cast, "cast did not fill")
                if stage_heights and len(stage_heights) >= 2:
                    first, *others = stage_heights
                    shown = {sprite["id"]: sprite["bounds"][3] for sprite in cast["stage_sprites"]}
                    for second in others:
                        ratio = shown[first] / shown[second]
                        expected_ratio = stage_heights[first] / stage_heights[second]
                        check(f"11-measured-height-ratio-{first}-{second}", abs(ratio - expected_ratio) < 0.012,
                              f"rendered ratio={ratio:.3f}, measured ratio={expected_ratio:.3f}")
                def check_stage_aspect(check_name: str):
                    asp_snap = client.call("qa.snapshot")
                    asp_tree = client.call("qa.ui_tree")
                    asp = audit_stage_sprite_aspect(asp_snap, asp_tree)
                    check(check_name, asp["ok"], f"aspect={asp}")

                capture_visible_stage("stage-15-cast-landscape")
                check_stage_aspect("11-stage-aspect-idle")
                expected = list(reversed(client.call("qa.snapshot")["stage_order"]))
                client.call("settings.patch", character_order=expected)
                reordered = client.call("qa.wait_for", stage_order=expected, timeout_ms=4000)["snapshot"]
                check("11-cast-depth", reordered["stage_order"] == expected, f"reordered {len(expected)} cast members")
                solo = wait_for_stage(lambda stage: stage["stage_solo"] is not None, "idle heartbeat did not start")
                check("11-idle-heartbeat", solo["stage_solo"]["id"] in expected, f"solo: {solo['stage_solo']}")
                if stage_pins:
                    client.call("settings.patch", custom_family_group=pinned, presence_auto_sync=False, character_order=[])
                    wait_for_stage(lambda stage: set(stage["stage_order"]) == set(pinned), "family cast did not settle")
                    grab("stage-15-family-idle", annotate=False)
                client.call("qa.stage_fixture", music=True)
                music = client.call("qa.wait_for", stage_mood="music", stage_pose="Music", timeout_ms=5000)["snapshot"]
                capture_visible_stage("stage-16-cast-music")
                check_stage_aspect("11-stage-aspect-music")
                check("11-music-solo", music["stage_solo"] is not None, f"solo: {music['stage_solo']}")
                def tap_music_member(portrait):
                    suffix = "-portrait" if portrait else ""
                    size = (800, 1280) if portrait else (1280, 800)
                    still_music = wait_for_stage(
                        lambda stage: stage["stage_solo"] is None and stage["stage_pose"] == "Music"
                        and stage["portrait"] == portrait,
                        "music solo did not settle before the tap",
                    )
                    sprites = still_music["stage_sprites"]
                    target = next((sprite for sprite in sprites if sprite["id"] == stage_music_clip), sprites[-1])
                    if stage_music_clip and target["id"] != stage_music_clip:
                        raise RuntimeError(f"Music clip fixture {stage_music_clip!r} is outside the cast")
                    x, y, width, height = target["bounds"]
                    touch_x, touch_y = (0.60, 0.66) if stage_music_clip else (0.52, 0.38)

                    def tapped_actor(stage):
                        solo = stage.get("stage_solo") or {}
                        return solo.get("id") == target["id"] and (not stage_music_clip or solo.get("action") == "music")

                    client.call("qa.act", action="tap", dispatch=dispatch,
                                x=x + width * touch_x, y=y + height * touch_y, settle_ms=90)
                    tapped = wait_for_stage(tapped_actor, "tapped member did not take the Music solo", timeout=1.2)
                    grab(f"stage-16-character-tap{suffix}", annotate=False, expected_size=size)
                    settled = wait_for_stage(lambda stage: stage["stage_solo"] is None,
                                             "tapped member did not return to their music pose")
                    check(f"11-tap-solo-resume{suffix}",
                          tapped["stage_pose"] == settled["stage_pose"] == "Music"
                          and settled["stage_sprites"] == sprites,
                          f"{target['id']} played {tapped['stage_solo']['action']} and returned to Music")

                client.call("qa.record", action="start", fps=8, max_frames=30)
                tap_music_member(portrait=False)
                tap_film = client.call("qa.record", action="stop", include_base64=True, thumb_width=640, timeout=30)
                tap_path = out_dir / "stage-tap-filmstrip.png"
                tap_path.write_bytes(base64.b64decode(tap_film["filmstrip_png_base64"]))
                build_stage_motion_proof(out_dir / "character-tap.mp4", [(tap_path, tap_film["frame_count"])])
                stage_motion["character-tap.mp4"] = str(out_dir / "character-tap.mp4")
                check("11-character-tap-recording", tap_film["black_frames"] == 0, f"{tap_film['frame_count']} frames")

                client.call("display.orientation_set", mode="portrait")
                client.call("qa.wait_for", page="home", portrait=True, settled=True, timeout_ms=5000)
                tap_music_member(portrait=True)
                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=5000)
                client.call("focus.set", mode="do_not_disturb")
                stage = client.call("qa.wait_for", stage_mood="dnd", stage_pose="Muted", timeout_ms=5000)["snapshot"]
                capture_visible_stage("stage-17-cast-dnd")
                check_stage_aspect("11-stage-aspect-dnd")
                check("11-dnd-still", stage["stage_solo"] is None,
                      "Muted pose with no active choreography")

                client.call("qa.stage_fixture", music=False)
                for stance, awake_label, sleep_label in (
                    ("landscape", "stage-17-cast-awake", "stage-17-cast-sleep"),
                    ("portrait", "stage-18-cast-portrait", "stage-18-cast-portrait-sleep"),
                ):
                    client.call("focus.set", mode="off")
                    client.call("display.orientation_set", mode=stance)
                    portrait = stance == "portrait"
                    awake = capture_stage_sizes(awake_label, sleep_cast, portrait, "Idle")
                    client.call("focus.set", mode="sleep")
                    asleep = capture_stage_sizes(sleep_label, sleep_cast, portrait, "Sleeping")
                    check_sleep_envelopes(stance, awake, asleep)
                client.call("focus.set", mode="off")
                client.call("qa.wait_for", portrait=True, stage_pose="Idle", settled=True, timeout_ms=5000)
                client.call("qa.act", action="swipe", dispatch=dispatch, points=[[400, 1262], [400, 880]],
                            duration_ms=260, settle_ms=320)
                client.call("qa.wait_for", page="apps", timeout_ms=4000)
                client.call("qa.act", action="tap", dispatch=dispatch, label="Settings", settle_ms=400)
                client.call("qa.wait_for", page="quack-settings", timeout_ms=4000)
                client.call("qa.act", action="tap", dispatch=dispatch, label="Library & Group", settle_ms=380)
                client.call("qa.wait_for", page="character-library", timeout_ms=4000)
                wait_for_stage(lambda stage: stage.get("character_thumbnails", 0) >= len(enabled_ids),
                               "character thumbnails did not load")
                client.call("settings.patch", character_heights_cm=[{"id": "alfred", "cm": 180}])
                client.call("qa.act", action="tap", dispatch=dispatch, label="Edit Alfred", settle_ms=300)
                client.call("qa.act", action="tap", dispatch=dispatch, label="Increase character height", settle_ms=300)
                client.call("qa.act", action="tap", dispatch=dispatch, label="Done", settle_ms=300)
                height_settings = client.call("settings.get")["settings"]["character_heights_cm"]
                check("11-character-height-control", height_settings.get("alfred") == 185,
                      f"Alfred's height stepper saved {height_settings.get('alfred')} cm (expected 185)")
                grab("stage-19-characters-before-scroll", annotate=False, expected_size=(800, 1280))
                client.call("qa.act", action="swipe", dispatch=dispatch, points=[[380, 922], [380, 355]],
                            duration_ms=320, settle_ms=420)
                grab("stage-20-characters-after-scroll", annotate=False, expected_size=(800, 1280))
                with Image.open(out_dir / "stage-19-characters-before-scroll.png") as before, \
                     Image.open(out_dir / "stage-20-characters-after-scroll.png") as after:
                    delta = ImageChops.difference(before.convert("RGB"), after.convert("RGB"))
                    grid_changed = delta.crop((24, 96, 776, 1256)).getbbox() is not None
                    header_changed = delta.crop((0, 0, 800, 84)).getbbox() is not None
                scroll_needed = len(kits) > 9
                lib_ok = (grid_changed and not header_changed) if scroll_needed else (not header_changed)
                check("11-library-scroll", lib_ok,
                      f"{len(kits)} kits, scroll_needed={scroll_needed}, grid moved={grid_changed}, header changed={header_changed}")
                # Curated accent preset round-trip (Ivory default -> Glacier -> Ivory restore).
                client.call("settings.patch", accent="glacier")
                accent_snap = client.call("qa.snapshot")
                client.call("settings.patch", accent="ivory")
                accent_restored = client.call("qa.snapshot")
                check("11-accent-preset-switch",
                      accent_snap.get("accent") == "glacier" and accent_restored.get("accent") == "ivory",
                      f"switched={accent_snap.get('accent')}, restored={accent_restored.get('accent')}")
                client.call("display.orientation_set", mode="landscape")
    except Exception as exc:
        message = f"{type(exc).__name__}: {exc}"
        check("workflow-aborted", False, message)
    finally:
        if lease_acquired:
            cleanup_calls = []
            if test_sound_active:
                cleanup_calls.append(("media.stop", {}))
            if test_camera_open:
                cleanup_calls.append(("cameras.close", {}))
            if test_screensaver_active:
                cleanup_calls.append(("screensaver.stop", {}))
            if test_presence_active:
                cleanup_calls.append(("qa.presence", {"action": "reset"}))
            for cleanup_tool, cleanup_args in cleanup_calls:
                try:
                    client.call(cleanup_tool, **cleanup_args)
                except Exception:
                    pass
            if settings_before is not None:
                restore_errors = []
                restore_patch = {
                    key: settings_before[key]
                    for key in (
                        "volume", "brightness", "clock_face", "accent", "launcher", "active_character_id",
                        "character_visible", "presence_auto_sync", "custom_family_group", "muted",
                        "rtl_enabled", "clock_scale",
                        "screensaver_enabled", "screensaver_idle_seconds", "screensaver_slide_seconds",
                        "screensaver_style", "screensaver_album_mix", "screensaver_show_clock",
                        "screensaver_show_caption", "screensaver_on_this_day",
                        "presence_auto_wake", "presence_dark_sleep", "presence_wave_gestures",
                        "presence_ultrasonic", "presence_ultrasonic_pet_pause",
                        "presence_empty_sleep_secs", "morning_weather_enabled",
                    )
                    if key in settings_before
                }
                for tool_name, arguments in (
                    ("character.set", {
                        "id": settings_before.get("active_character_id", "alfred"),
                        "visible": settings_before.get("character_visible", False),
                    }),
                    ("settings.patch", restore_patch),
                    ("focus.set", {"mode": settings_before.get("focus_mode", "off")}),
                    ("display.orientation_set", {"mode": settings_before.get("orientation_mode", "auto")}),
                    ("app.open", {"app": settings_before.get("active_app", "clock")}),
                ):
                    try:
                        client.call(tool_name, **arguments)
                    except Exception as exc:
                        restore_errors.append(type(exc).__name__)
                if restore_errors:
                    check("00-qa-pre-release-restoration", False,
                          f"failed to restore {len(restore_errors)} settings groups before releasing silence")
            try:
                released = client.call("qa.lease", action="release")
                if released.get("active") is True:
                    failures.append("[lease-release] QA lease remained active after release")
            except Exception as exc:
                failures.append(f"[lease-release] {exc}")
            if settings_before is not None:
                try:
                    restored = client.call("settings.get").get("settings", {})
                    keys = (
                        "volume", "brightness", "night_mode", "focus_mode", "clock_face", "accent",
                        "launcher", "active_character_id", "character_visible", "presence_auto_sync",
                        "custom_family_group", "muted", "active_app", "orientation_mode",
                    ) + tuple(
                        key for key in (
                            "screensaver_enabled", "screensaver_idle_seconds", "screensaver_slide_seconds",
                            "screensaver_style", "screensaver_album_mix", "screensaver_show_clock",
                            "screensaver_show_caption", "screensaver_on_this_day",
                            "presence_auto_wake", "presence_dark_sleep", "presence_wave_gestures",
                            "presence_ultrasonic", "presence_ultrasonic_pet_pause",
                            "presence_empty_sleep_secs", "morning_weather_enabled",
                        )
                        if key in settings_before
                    )
                    if stage_fixtures:
                        keys += ("character_order", "character_heights_cm")
                    mismatched = [key for key in keys if restored.get(key) != settings_before.get(key)]
                    check("00-qa-lease-settings-restored", not mismatched,
                          f"restored={len(keys) - len(mismatched)}/{len(keys)} settings" +
                          (f"; mismatched fields: {', '.join(mismatched)}" if mismatched else ""))
                except Exception as exc:
                    check("00-qa-lease-settings-restored", False,
                          f"could not verify settings restoration ({type(exc).__name__})")

    if unit01:
        journal = []
        if ssh_ctx is not None:
            try:
                post_hw = collect_unit01_hw_snapshot(*ssh_ctx)
            except Exception as exc:
                telemetry_errors.append(f"Unable to collect post-tour resource telemetry ({type(exc).__name__})")
            if journal_cursor:
                try:
                    journal = collect_unit01_journal(*ssh_ctx, "--after-cursor", journal_cursor)
                except Exception as exc:
                    telemetry_errors.append(f"Unable to collect service journal ({type(exc).__name__})")
        hw_issues = telemetry_errors + audit_unit01_hw_health(pre_hw or {}, post_hw or {}, journal, timings)
        hw_audit = {
            "pre": pre_hw,
            "post": post_hw,
            "milestones": hw_milestones,
            "timings": timings,
            "journal_entries": len(journal),
            "issues": hw_issues,
        }
        (out_dir / "hw-telemetry.json").write_text(json.dumps(hw_audit, indent=2), encoding="utf-8")
        check("10-unit01-hw-telemetry", len(hw_issues) == 0, "; ".join(hw_issues) if hw_issues else "clean HW & logs")

    sheet = build_contact_sheet(out_dir, captures)
    motion_info = {"motion_video": None, "clips": []}
    expected_home_clip = "02-home-readonly-stability" if unit01 else "02-home-switch-noblink"
    expected_clips = {
        "01-control-tray-swipe", expected_home_clip, "03-sounds-dice-swap",
        "05-portrait-flip", "07-play-canvas-interactive",
    }
    if not unit01:
        expected_clips.add("04-airplay-live-video")
        expected_clips.add("06-screensaver-transitions")
    present_clips = {clip.get("id") for clip in recorded_clips}
    missing_clips = sorted(expected_clips - present_clips)
    if missing_clips:
        failures.append(f"[motion-proof] missing required recorded clips: {', '.join(missing_clips)}")
    encoder_available = bool(shutil.which("/usr/bin/ffmpeg") or shutil.which("gst-launch-1.0"))
    if not encoder_available:
        failures.append("[motion-proof] neither ffmpeg nor gst-launch-1.0 is available")
    elif recorded_clips:
        try:
            motion_info = encode_motion_proof_mp4(out_dir, recorded_clips, audible=audible)
            if not motion_info.get("motion_video") or not Path(motion_info["motion_video"]).is_file():
                failures.append("[motion-proof] encoder did not produce stitched motion-proof.mp4")
            produced = {str(c.get("id", "")) for c in motion_info.get("clips", [])}
            for clip_id in expected_clips:
                if clip_id not in produced:
                    failures.append(f"[motion-proof] missing encoded clip for {clip_id}")
        except Exception as exc:
            failures.append(f"[motion-proof] encoding failed: {type(exc).__name__}: {exc}")

    report = {
        "ok": len(failures) == 0,
        "dispatch": dispatch,
        "audible": audible,
        "unit01": unit01,
        "contact_sheet": str(sheet),
        "motion_video": motion_info["motion_video"],
        "clips": motion_info["clips"],
        "timings": timings,
        "hw_audit": hw_audit,
        "stage_motion": stage_motion,
        "feature_journeys": feature_journeys,
        "workflows": workflow_results,
        "captures": captures,
        "failures": failures,
    }
    (out_dir / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def run_self_test() -> int:
    """Run offline unit checks for telemetry auditing, pixel diffs, contact sheet, and MP4 encoding."""
    class FailingSetupClient(McpClient):
        def __init__(self):
            self.released = False

        def call(self, name, **arguments):
            if name in {"settings.get", "qa.snapshot"}:
                return {}
            if name == "qa.lease" and arguments.get("action") == "acquire":
                return {"active": True, "silent_0db": True}
            if name == "qa.lease" and arguments.get("action") == "release":
                self.released = True
                return {"active": False}
            raise RuntimeError("synthetic failure after lease acquisition")

    with tempfile.TemporaryDirectory(prefix="quack-e2e-failure-") as tmp:
        client = FailingSetupClient()
        report = run_workflows(client, Path(tmp), dispatch="slint", audible=False)
        assert client.released, "runner must release the silent lease when setup fails"
        assert any(w["workflow"] == "workflow-aborted" and w["status"] == "failed" for w in report["workflows"])
        assert not report["ok"] and (Path(tmp) / "report.json").is_file()

    clean_pre = {"pid": 1234, "rss_kb": 100 * 1024, "threads": 12, "fds": 40, "zombies": 0}
    clean_post = {"pid": 1234, "rss_kb": 112 * 1024, "threads": 14, "fds": 45, "zombies": 0}
    clean_timings = {
        "max_frame_cpu_ms": 8.4, "home_open_ms": 220.0, "character_switch_ms": 141.0,
        "rotation_to_portrait_ms": 110.0, "rotation_to_landscape_ms": 102.0,
        "kms_rendered_frames": 72, "kms_cpu_clock_failures": 0,
    }
    clean_journal = [{"PRIORITY": "6", "MESSAGE": "event=stats underruns=0 overruns=0"}]
    assert audit_unit01_hw_health(clean_pre, clean_post, clean_journal, clean_timings) == [], "expected clean audit pass"

    for message in ("ALSA playback xrun", "event=stats underruns=2"):
        issues = audit_unit01_hw_health(clean_pre, clean_post, [{"PRIORITY": "6", "MESSAGE": message}], clean_timings)
        assert any("xrun/underrun" in issue for issue in issues)

    missing = audit_unit01_hw_health({}, {}, [], {})
    assert any("max_frame_cpu_ms measurement" in x for x in missing)
    assert any("home_open_ms measurement" in x for x in missing)
    assert any("character_switch_ms measurement" in x for x in missing)
    assert any("rotation_to_portrait_ms measurement" in x for x in missing)
    assert any("post-tour fds measurement" in x for x in missing)
    assert audit_unit01_hw_health(clean_pre, clean_post, [], clean_timings) == []
    edge = {**clean_timings, "max_frame_cpu_ms": 16.6, "kms_rendered_frames": MIN_RENDERED_FRAMES - 1}
    edge_issues = audit_unit01_hw_health(clean_pre, clean_post, clean_journal, edge)
    assert any("max_frame_cpu_ms" in x for x in edge_issues)
    assert any("successful frames" in x for x in edge_issues)

    rss_leak = {**clean_post, "rss_kb": 150 * 1024}
    assert any("VmRSS grew" in x for x in audit_unit01_hw_health(clean_pre, rss_leak, clean_journal, clean_timings))
    rss_high = {**clean_post, "rss_kb": UNIT01_RSS_LIMIT_MIB * 1024}
    assert any("post-tour VmRSS=" in x for x in audit_unit01_hw_health(clean_pre, rss_high, clean_journal, clean_timings))

    zombie_post = {**clean_post, "zombies": 1, "zombie_lines": ["Z 1234 helper"]}
    assert any("zombie" in x for x in audit_unit01_hw_health(clean_pre, zombie_post, clean_journal, clean_timings))

    for msg, priority, expected in (
        ("GStreamer error: not-negotiated", "6", "not-negotiated"),
        ("WebSocket close 1007", "6", "1007"),
        ("EBUSY " * 5, "6", "EBUSY"),
        ("Renderer failed", "3", "error, critical or panic"),
        (" ERROR renderer failed", "6", "error, critical or panic"),
    ):
        journal_issues = audit_unit01_hw_health(clean_pre, clean_post, [{"MESSAGE": msg, "PRIORITY": priority}], clean_timings)
        assert any(expected in x for x in journal_issues), journal_issues

    img1 = Image.new("RGB", (640, 400), (10, 20, 30))
    img2 = Image.new("RGB", (640, 400), (110, 120, 130))
    assert abs(mean_abs_pixel_diff(img1, img1)) < 1e-6
    assert abs(mean_abs_pixel_diff(img1, img2) - 100.0) < 1e-6

    # Anti-gold, accent RGB matcher, and ivory mark bounding box self-tests.
    ivory_only = Image.new("RGB", (64, 64), (0xEF, 0xE9, 0xDF))
    assert count_stray_legacy_gold_pixels(ivory_only) == 0
    assert count_matching_rgb_pixels(ivory_only, ACCENT_PRESET_RGBS["ivory"]) == 64 * 64
    gold_img = Image.new("RGB", (64, 64), (0, 0, 0))
    ImageDraw.Draw(gold_img).rectangle([10, 10, 19, 19], fill=(0xD4, 0xAB, 0x63))
    assert count_stray_legacy_gold_pixels(gold_img) == 100
    mark_img = Image.new("RGB", (100, 100), (0, 0, 0))
    ImageDraw.Draw(mark_img).rectangle([20, 30, 59, 69], fill=(0xEF, 0xE9, 0xDF))
    box = measure_ivory_mark_box(mark_img)
    assert box is not None and box["w"] == 40 and box["h"] == 40 and abs(box["cx"] - 39.5) < 0.1

    def _solid_b64(val: int) -> str:
        buf = io.BytesIO()
        Image.new("RGB", (32, 32), (val, val, val)).save(buf, format="PNG")
        return base64.b64encode(buf.getvalue()).decode("ascii")

    smooth_audit = audit_transition_frames([_solid_b64(v) for v in (20, 22, 25, 28, 30)])
    assert smooth_audit["ok"], smooth_audit
    black_flash_audit = audit_transition_frames([_solid_b64(v) for v in (25, 0, 25)])
    assert not black_flash_audit["ok"] and black_flash_audit["black_dips"] == 1, black_flash_audit
    bright_flash_audit = audit_transition_frames([_solid_b64(v) for v in (20, 60, 22)])
    assert not bright_flash_audit["ok"] and bright_flash_audit["bright_spikes"] == 1 and bright_flash_audit["flicker_reversals"] == 1, bright_flash_audit

    # Drag-smoothness auditor unit tests: sliding rectangle ramp, delayed-blank-then-teleport, and oscillation jitter.
    def _rect_b64(x: int) -> str:
        img = Image.new("RGB", (160, 80), (16, 20, 28))
        ImageDraw.Draw(img).rectangle([x, 20, x + 30, 60], fill=(239, 233, 223))
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        return base64.b64encode(buf.getvalue()).decode("ascii")

    drag_smooth_ok = audit_drag_smoothness([_rect_b64(10 + i * 12) for i in range(10)])
    assert drag_smooth_ok["ok"] and drag_smooth_ok["oscillations"] == 0, drag_smooth_ok

    drag_teleport = audit_drag_smoothness([_rect_b64(x) for x in (10, 11, 12, 13, 14, 104)])
    assert not drag_teleport["ok"], drag_teleport
    assert drag_teleport["max_step_path_share"] > 0.42 and drag_teleport["first_half_share"] < 0.22, drag_teleport

    drag_jitter = audit_drag_smoothness([_rect_b64(x) for x in (10, 70, 15, 80, 20, 90)])
    assert not drag_jitter["ok"] and drag_jitter["oscillations"] > 0, drag_jitter

    # Stage sprite aspect-ratio distortion guard unit tests.
    music_snap = {
        "family_sprites": [{
            "id": "alfred",
            "leaving": False,
            "sprite_w": 112,
            "sprite_h": 320,
            "motion_w": 149,
            "motion_h": 320,
            "sx": 1.0,
            "sy": 1.0,
        }],
    }
    aspect_ok = audit_stage_sprite_aspect(
        music_snap,
        {"elements": [{"role": "Image", "label": "stage-sprite:alfred", "bounds": [100, 200, 257, 552]}]},
    )
    assert aspect_ok["ok"] and aspect_ok["max_rel_err"] < 0.01, aspect_ok

    aspect_squished = audit_stage_sprite_aspect(
        music_snap,
        {"elements": [{"role": "Image", "label": "stage-sprite:alfred", "bounds": [100, 200, 194, 552]}]},
    )
    assert not aspect_squished["ok"] and aspect_squished["max_rel_err"] > 0.20, aspect_squished

    with tempfile.TemporaryDirectory(prefix="quack-e2e-selftest-") as tmp:
        tmp_dir = Path(tmp)
        cap_img = Image.new("RGB", (640, 400), (30, 90, 140))
        cap_img.save(tmp_dir / "cap1.png")
        sheet = build_contact_sheet(tmp_dir, [{"id": "cap1", "file": "cap1.png", "size": [640, 400], "issues": []}])
        assert sheet.is_file() and sheet.stat().st_size > 0

        frames_b64 = []
        for idx in range(12):
            frame = Image.new("RGB", (640, 400), (16, 20, 28))
            draw = ImageDraw.Draw(frame)
            draw.rectangle([30 + idx * 30, 80, 110 + idx * 30, 280], fill=(245, 170, 60))
            buf = io.BytesIO()
            frame.save(buf, format="PNG")
            frames_b64.append(base64.b64encode(buf.getvalue()).decode("ascii"))

        res = encode_motion_proof_mp4(
            tmp_dir,
            [{
                "id": "01-self-test",
                "title": "01 · Self-Test Motion Clip (0 dB)",
                "frames_png_base64": frames_b64,
                "frame_rms_dbfs": [-90.0] * 12,
                "frame_pages": ["home"] * 12,
                "frame_elapsed_ms": [i * 80 for i in range(12)],
            }],
        )
        mp4 = Path(res["motion_video"])
        assert mp4.is_file()
        probe = subprocess.run(
            ["ffprobe", "-v", "error", "-select_streams", "v:0",
             "-count_frames", "-show_entries", "stream=codec_name,pix_fmt,nb_read_frames",
             "-of", "json", str(mp4)],
            capture_output=True,
            text=True,
        )
        if probe.returncode == 0:
            stream = json.loads(probe.stdout)["streams"][0]
            assert stream["codec_name"] == "h264", f"codec={stream['codec_name']}"
            assert stream["pix_fmt"] == "yuv420p", f"pix_fmt={stream['pix_fmt']}"
            assert int(stream["nb_read_frames"]) >= 12, f"frames={stream['nb_read_frames']}"
            print(
                f"self-test OK: ffprobe codec={stream['codec_name']} pix_fmt={stream['pix_fmt']} "
                f"nb_frames={stream['nb_read_frames']}"
            )
        else:
            disc = subprocess.run(
                ["gst-discoverer-1.0", "-v", str(mp4)],
                capture_output=True,
                text=True,
                check=True,
            )
            out = disc.stdout
            assert "H.264" in out, f"missing H.264 in gst-discoverer output: {out}"
            assert "chroma-format=(string)4:2:0" in out, f"missing 4:2:0 in gst-discoverer output: {out}"
            assert "width=(int)960, height=(int)600" in out, f"unexpected dimensions: {out}"
            assert "Duration: 0:00:01." in out, f"unexpected duration (<12 frames at 12fps): {out}"
            print(
                "self-test OK: gst-discoverer codec=h264 chroma=4:2:0 size=960x600 "
                "fps=12/1 duration>=1.0s (>=12 frames)"
            )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mcp", default="http://127.0.0.1:18765/mcp", help="Target MCP URL (Simulator)")
    parser.add_argument("--unit01", action="store_true", help="Tunnel to Live Unit 01 over SSH and use kernel evdev touch")
    parser.add_argument("--stage-pins", help="Comma-separated list of up to four installed stage demo kits")
    parser.add_argument("--stage-height", action="append", default=[], metavar="ID=CM",
                        help="Set a private height measurement for a stage demo kit")
    parser.add_argument("--stage-sleep-scale", action="append", default=[], metavar="ID=FRACTION",
                        help="Verify an authored Sleep scale for a stage demo kit")
    parser.add_argument("--stage-music-clip", metavar="ID", help="Require an authored Music clip on a stage tap")
    parser.add_argument("--stage-fixtures", action="store_true", help="Exercise demo presence and Music fixtures")
    parser.add_argument("--feature-seed", type=int, action="append",
                        help="Replay specific simulator Home touch sequences (default: 23 and 101)")
    parser.add_argument("--feature-negative-control", action="store_true",
                        help="Tap the opposite thermostat step to demonstrate a failing simulator oracle")
    parser.add_argument("--dispatch", choices=["auto", "slint", "evdev"], default=None)
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument(
        "--ipc-dir",
        type=Path,
        default=Path(os.environ.get("QUACK_SIM_IPC_DIR", "/tmp/quack-sim-ipc")),
        help="Shared IPC directory for simulator unixfdsink AirPlay video socket",
    )
    parser.add_argument(
        "--allow-speaker-audio",
        action="store_true",
        help="Explicitly request audible speaker output (still blocked by night-hours interlock unless forced on host)",
    )
    parser.add_argument("--self-test", action="store_true", help="Run offline validator/MP4 self-tests and exit")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    if args.stage_fixtures and (args.unit01 or args.allow_speaker_audio):
        parser.error("--stage-fixtures requires the silent simulator")
    if (args.feature_seed or args.feature_negative_control) and (args.unit01 or args.allow_speaker_audio):
        parser.error("feature replay requires the silent simulator")
    if args.feature_negative_control and len(args.feature_seed or []) != 1:
        parser.error("--feature-negative-control requires exactly one --feature-seed")
    if (args.stage_pins or args.stage_height or args.stage_sleep_scale or args.stage_music_clip) and not args.stage_fixtures:
        parser.error("Stage calibration and Music clip options require --stage-fixtures")
    stage_pins = [member.strip() for member in args.stage_pins.split(",")] if args.stage_pins else None
    if stage_pins and (len(stage_pins) > 4 or len(set(stage_pins)) != len(stage_pins) or "" in stage_pins):
        parser.error("--stage-pins requires up to four distinct character IDs")

    try:
        stage_heights = {id: int(cm) for id, cm in (item.split("=", 1) for item in args.stage_height)}
        if any(not id or not 1 <= cm <= 999 for id, cm in stage_heights.items()):
            raise ValueError
    except ValueError:
        parser.error("--stage-height expects ID=CM with a whole-centimeter measurement")
    try:
        stage_sleep_scales = {id: float(scale) for id, scale in
                              (item.split("=", 1) for item in args.stage_sleep_scale)}
        if any(not id or not 0 < scale <= 1 for id, scale in stage_sleep_scales.items()):
            raise ValueError
    except ValueError:
        parser.error("--stage-sleep-scale expects ID=FRACTION in (0, 1]")

    if args.unit01:
        if args.dispatch not in (None, "evdev"):
            parser.error("--unit01 requires --dispatch evdev")
        default_unit = Path(
            os.environ.get("QUACK_UNIT_DIR")
            or Path(os.environ.get("XDG_DATA_HOME", Path.home() / ".local/share")) / "quack/units/unit01"
        )
        out_dir = args.out or Path("/tmp/quack-unit01-e2e")
        dispatch = args.dispatch or "evdev"
        with unit01_ssh_tunnel(default_unit) as (url, ssh_base, host):
            report = run_workflows(
                McpClient(url),
                out_dir,
                dispatch=dispatch,
                audible=args.allow_speaker_audio,
                unit01=True,
                ipc_dir=args.ipc_dir,
                ssh_ctx=(ssh_base, host),
            )
    else:
        out_dir = args.out or Path("/tmp/quack-sim-e2e")
        dispatch = args.dispatch or "slint"
        report = run_workflows(
            McpClient(args.mcp),
            out_dir,
            dispatch=dispatch,
            audible=args.allow_speaker_audio,
            unit01=False,
            ipc_dir=args.ipc_dir,
            stage_fixtures=args.stage_fixtures,
            stage_pins=stage_pins,
            stage_heights=stage_heights,
            stage_sleep_scales=stage_sleep_scales,
            stage_music_clip=args.stage_music_clip,
            feature_seeds=tuple(args.feature_seed or DEFAULT_FEATURE_SEEDS),
            feature_negative_control=args.feature_negative_control,
        )

    print(f"Contact sheet: {report['contact_sheet']}")
    if report.get("motion_video"):
        print(f"Motion proof:  {report['motion_video']}")
    for wf in report["workflows"]:
        mark = {"passed": "PASS", "failed": "FAIL", "skipped": "SKIP"}[wf["status"]]
        print(f"  [{mark}] {wf['workflow']}: {wf['detail']}")
    if report["failures"]:
        print("\nDetected workflow issues:", file=sys.stderr)
        for fail in report["failures"]:
            print(f"  - {fail}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
