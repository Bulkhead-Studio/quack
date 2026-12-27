#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Zero-dependency perceptual forensics exporter for failing synthetic Quack lab scenes.

Saves `room_mix.wav`, `quack_out.wav`, and a crisp 3-track waveform/event timeline PNG
(Mic In / Room Mix, Speaker Out, AEC3 Residual + VAD/wake/barge-in/sound event markers)
strictly for FAILING synthetic lab scenes — NEVER on passing scenes and NEVER on real
household audio.
"""

from __future__ import annotations

from array import array
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import wave
import zlib

_SAFE_SCENE_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
_SAFE_BOARD_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_OWNED_FAILURE_FILES = (
    "room_mix.wav",
    "quack_out.wav",
    "timeline.png",
    ".forensics-meta.json",
)

# Compact 5x7 uppercase/ASCII bitmap font for pure-stdlib PNG text rendering.
_FONT_5X7: dict[str, tuple[str, ...]] = {
    " ": (".....", ".....", ".....", ".....", ".....", ".....", "....."),
    "A": ("..#..", ".#.#.", "#...#", "#####", "#...#", "#...#", "#...#"),
    "B": ("####.", "#...#", "#...#", "####.", "#...#", "#...#", "####."),
    "C": (".####", "#....", "#....", "#....", "#....", "#....", ".####"),
    "D": ("####.", "#...#", "#...#", "#...#", "#...#", "#...#", "####."),
    "E": ("#####", "#....", "#....", "####.", "#....", "#....", "#####"),
    "F": ("#####", "#....", "#....", "####.", "#....", "#....", "#...."),
    "G": (".####", "#....", "#....", "#..##", "#...#", "#...#", ".####"),
    "H": ("#...#", "#...#", "#...#", "#####", "#...#", "#...#", "#...#"),
    "I": (".###.", "..#..", "..#..", "..#..", "..#..", "..#..", ".###."),
    "J": ("..###", "...#.", "...#.", "...#.", "#..#.", "#..#.", ".##.."),
    "K": ("#...#", "#..#.", "#.#..", "##...", "#.#..", "#..#.", "#...#"),
    "L": ("#....", "#....", "#....", "#....", "#....", "#....", "#####"),
    "M": ("#...#", "##.##", "#.#.#", "#...#", "#...#", "#...#", "#...#"),
    "N": ("#...#", "##..#", "#.#.#", "#..##", "#...#", "#...#", "#...#"),
    "O": (".###.", "#...#", "#...#", "#...#", "#...#", "#...#", ".###."),
    "P": ("####.", "#...#", "#...#", "####.", "#....", "#....", "#...."),
    "Q": (".###.", "#...#", "#...#", "#...#", "#.#.#", "#..#.", ".##.#"),
    "R": ("####.", "#...#", "#...#", "####.", "#.#..", "#..#.", "#...#"),
    "S": (".####", "#....", "#....", ".###.", "....#", "....#", "####."),
    "T": ("#####", "..#..", "..#..", "..#..", "..#..", "..#..", "..#.."),
    "U": ("#...#", "#...#", "#...#", "#...#", "#...#", "#...#", ".###."),
    "V": ("#...#", "#...#", "#...#", "#...#", "#...#", ".#.#.", "..#.."),
    "W": ("#...#", "#...#", "#...#", "#...#", "#.#.#", "##.##", "#...#"),
    "X": ("#...#", "#...#", ".#.#.", "..#..", ".#.#.", "#...#", "#...#"),
    "Y": ("#...#", "#...#", ".#.#.", "..#..", "..#..", "..#..", "..#.."),
    "Z": ("#####", "....#", "...#.", "..#..", ".#...", "#....", "#####"),
    "0": (".###.", "#..##", "#.#.#", "#.#.#", "##..#", "#...#", ".###."),
    "1": ("..#..", ".##..", "..#..", "..#..", "..#..", "..#..", ".###."),
    "2": (".###.", "#...#", "....#", "..##.", ".#...", "#....", "#####"),
    "3": ("####.", "....#", "....#", ".###.", "....#", "....#", "####."),
    "4": ("#..#.", "#..#.", "#..#.", "#####", "...#.", "...#.", "...#."),
    "5": ("#####", "#....", "####.", "....#", "....#", "#...#", ".###."),
    "6": (".###.", "#....", "####.", "#...#", "#...#", "#...#", ".###."),
    "7": ("#####", "....#", "...#.", "..#..", ".#...", ".#...", ".#..."),
    "8": (".###.", "#...#", "#...#", ".###.", "#...#", "#...#", ".###."),
    "9": (".###.", "#...#", "#...#", ".####", "....#", "....#", ".###."),
    "-": (".....", ".....", ".....", "#####", ".....", ".....", "....."),
    "_": (".....", ".....", ".....", ".....", ".....", ".....", "#####"),
    ":": (".....", "..#..", "..#..", ".....", "..#..", "..#..", "....."),
    ".": (".....", ".....", ".....", ".....", ".....", "..#..", "..#.."),
    ",": (".....", ".....", ".....", ".....", ".....", "..#..", ".#..."),
    "/": ("....#", "...#.", "...#.", "..#..", ".#...", ".#...", "#...."),
    "(": ("...#.", "..#..", ".#...", ".#...", ".#...", "..#..", "...#."),
    ")": (".#...", "..#..", "...#.", "...#.", "...#.", "..#..", ".#..."),
    "[": (".###.", ".#...", ".#...", ".#...", ".#...", ".#...", ".###."),
    "]": (".###.", "...#.", "...#.", "...#.", "...#.", "...#.", ".###."),
    "=": (".....", ".....", "#####", ".....", "#####", ".....", "....."),
    "+": (".....", "..#..", "..#..", "#####", "..#..", "..#..", "....."),
    "|": ("..#..", "..#..", "..#..", "..#..", "..#..", "..#..", "..#.."),
    "@": (".###.", "#...#", "#.###", "#.#.#", "#.###", "#....", ".###."),
    "%": ("##..#", "##.#.", "..#..", "..#..", ".#.##", "#..##", "....."),
    "!": ("..#..", "..#..", "..#..", "..#..", "..#..", ".....", "..#.."),
    "?": (".###.", "#...#", "....#", "..##.", "..#..", ".....", "..#.."),
}


class _Canvas:
    def __init__(self, width: int, height: int, bg: tuple[int, int, int]) -> None:
        self.w = width
        self.h = height
        r, g, b = bg
        self.buf = bytearray(bytes((r, g, b)) * (width * height))

    def set_px(self, x: int, y: int, color: tuple[int, int, int]) -> None:
        if 0 <= x < self.w and 0 <= y < self.h:
            i = (y * self.w + x) * 3
            self.buf[i] = color[0]
            self.buf[i + 1] = color[1]
            self.buf[i + 2] = color[2]

    def blend_rect(self, x0: int, y0: int, x1: int, y1: int, color: tuple[int, int, int], alpha: float) -> None:
        x0, x1 = max(0, x0), min(self.w, x1)
        y0, y1 = max(0, y0), min(self.h, y1)
        cr, cg, cb = color
        inv = 1.0 - alpha
        for y in range(y0, y1):
            row = y * self.w * 3
            for x in range(x0, x1):
                i = row + x * 3
                self.buf[i] = int(self.buf[i] * inv + cr * alpha)
                self.buf[i + 1] = int(self.buf[i + 1] * inv + cg * alpha)
                self.buf[i + 2] = int(self.buf[i + 2] * inv + cb * alpha)

    def fill_rect(self, x0: int, y0: int, x1: int, y1: int, color: tuple[int, int, int]) -> None:
        x0, x1 = max(0, x0), min(self.w, x1)
        y0, y1 = max(0, y0), min(self.h, y1)
        if x1 <= x0 or y1 <= y0:
            return
        span = bytes(color) * (x1 - x0)
        for y in range(y0, y1):
            start = (y * self.w + x0) * 3
            self.buf[start : start + len(span)] = span

    def vline(self, x: int, y0: int, y1: int, color: tuple[int, int, int], dashed: bool = False) -> None:
        if not (0 <= x < self.w):
            return
        y0, y1 = max(0, y0), min(self.h - 1, y1)
        for y in range(y0, y1 + 1):
            if dashed and (y // 4) % 2 == 1:
                continue
            self.set_px(x, y, color)

    def hline(self, x0: int, x1: int, y: int, color: tuple[int, int, int]) -> None:
        if not (0 <= y < self.h):
            return
        self.fill_rect(x0, y, x1 + 1, y + 1, color)

    def text(self, x: int, y: int, s: str, color: tuple[int, int, int], scale: int = 1) -> None:
        cx = x
        for ch in s.upper():
            glyph = _FONT_5X7.get(ch, _FONT_5X7["?"])
            for gy, row in enumerate(glyph):
                for gx, bit in enumerate(row):
                    if bit == "#":
                        self.fill_rect(
                            cx + gx * scale,
                            y + gy * scale,
                            cx + (gx + 1) * scale,
                            y + (gy + 1) * scale,
                            color,
                        )
            cx += 6 * scale

    def write_png(self, path: Path) -> None:
        def _chunk(tag: bytes, data: bytes) -> bytes:
            return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

        stride = self.w * 3
        raw = bytearray()
        for y in range(self.h):
            raw.append(0)
            row_start = y * stride
            raw.extend(self.buf[row_start : row_start + stride])
        ihdr = struct.pack(">IIBBBBB", self.w, self.h, 8, 2, 0, 0, 0)
        png = (
            b"\x89PNG\r\n\x1a\n"
            + _chunk(b"IHDR", ihdr)
            + _chunk(b"IDAT", zlib.compress(bytes(raw), level=6))
            + _chunk(b"IEND", b"")
        )
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(png)


def _read_mono_pcm16(path: Path) -> tuple[array, int]:
    with wave.open(str(path), "rb") as wf:
        ch, sw, sr, n = wf.getnchannels(), wf.getsampwidth(), wf.getframerate(), wf.getnframes()
        raw = array("h", wf.readframes(n))
    if sw != 2:
        raise ValueError(f"{path}: expected 16-bit PCM WAV")
    if ch > 1:
        raw = array("h", raw[::ch])
    return raw, sr


def _write_mono_pcm16(path: Path, samples: array, rate: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as wf:
        wf.setparams((1, 2, rate, len(samples), "NONE", "not compressed"))
        wf.writeframes(samples.tobytes())


def _reconstruct_room_mix(record: dict, plan_scene: dict | None, fixtures_dir: Path | None, dur_ms: int) -> array:
    """Fallback reconstruction of 16 kHz room_mix.wav from fixtures when raw Rust capture is absent."""
    sr = 16_000
    n_total = max(sr, int(dur_ms * sr // 1000))
    acc = [0] * n_total
    if fixtures_dir and plan_scene:
        room_rel = plan_scene.get("room")
        if room_rel and (fixtures_dir / room_rel).is_file():
            room_pcm, _ = _read_mono_pcm16(fixtures_dir / room_rel)
            if room_pcm:
                rlen = len(room_pcm)
                for i in range(n_total):
                    acc[i] = room_pcm[i % rlen]
        step_wavs = {st["id"]: st["wav"] for st in plan_scene.get("steps", [])}
        step_offsets = {st["id"]: int(st.get("from_ms", 0)) for st in plan_scene.get("steps", [])}
        for srow in record.get("said", []):
            sid = srow.get("id")
            wrel = step_wavs.get(sid)
            if not wrel or not (fixtures_dir / wrel).is_file():
                continue
            sp_pcm, _ = _read_mono_pcm16(fixtures_dir / wrel)
            start_ms = max(0, int(srow.get("from_ms", 0)) - step_offsets.get(sid, 0))
            off = start_ms * sr // 1000
            for j, val in enumerate(sp_pcm):
                idx = off + j
                if idx >= n_total:
                    break
                acc[idx] = max(-32768, min(32767, acc[idx] + val))
    return array("h", acc)


def _extract_bool_spans(events: list[dict], kind: str, end_ms: int, truthy_fn=None) -> list[tuple[int, int]]:
    fn = truthy_fn or (lambda v: bool(v))
    spans: list[tuple[int, int]] = []
    active_at: int | None = None
    for ev in events:
        if ev.get("kind") != kind:
            continue
        t = int(ev.get("ms", 0))
        on = fn(ev.get("value"))
        if on and active_at is None:
            active_at = t
        elif not on and active_at is not None:
            spans.append((active_at, max(active_at, t)))
            active_at = None
    if active_at is not None:
        spans.append((active_at, max(active_at, end_ms)))
    return spans


def _draw_waveform_track(
    canvas: _Canvas,
    pcm: array | None,
    sr: int,
    dur_ms: int,
    *,
    x0: int,
    x1: int,
    y0: int,
    y1: int,
    wave_color: tuple[int, int, int],
    title: str,
    subtitle: str,
) -> None:
    canvas.fill_rect(x0, y0, x1, y1, (22, 27, 38))
    canvas.hline(x0, x1, y0, (51, 65, 85))
    canvas.hline(x0, x1, y1, (51, 65, 85))
    mid = (y0 + y1) // 2
    canvas.hline(x0, x1, mid, (42, 52, 69))
    canvas.text(x0 + 8, y0 + 6, title, (226, 232, 240), scale=1)
    canvas.text(x0 + 8 + len(title) * 6 + 10, y0 + 6, subtitle, (148, 163, 184), scale=1)
    if not pcm:
        canvas.text(x0 + 16, mid - 4, "NO AUDIO CAPTURED", (100, 116, 139), scale=1)
        return
    width = max(1, x1 - x0)
    half_h = max(8, (y1 - y0) // 2 - 14)
    n_samples = len(pcm)
    total_samples = max(n_samples, int(dur_ms * sr // 1000))
    # Adaptive normalization (keep quiet signals readable while marking full-scale reference)
    peak = max((abs(v) for v in pcm), default=1)
    scale_denom = max(float(peak), 2048.0)
    for px in range(width):
        s0 = (px * total_samples) // width
        s1 = min(n_samples, max(s0 + 1, ((px + 1) * total_samples) // width))
        if s0 >= n_samples:
            break
        # Stride long buckets so rendering stays < 25 ms in pure Python
        step = max(1, (s1 - s0) // 48)
        lo_v = 0
        hi_v = 0
        for idx in range(s0, s1, step):
            v = pcm[idx]
            if v < lo_v:
                lo_v = v
            if v > hi_v:
                hi_v = v
        ya = mid - int((hi_v / scale_denom) * half_h)
        yb = mid - int((lo_v / scale_denom) * half_h)
        canvas.vline(x0 + px, min(ya, yb), max(ya, yb), wave_color)


def render_forensics_timeline_png(
    png_path: Path,
    *,
    scene_row: dict,
    record: dict,
    room_mix_pcm: array | None,
    room_mix_sr: int,
    quack_out_pcm: array | None,
    quack_out_sr: int,
    aec_resid_pcm: array | None,
    aec_resid_sr: int,
) -> None:
    """Render a 1280x680 dual/tri-track waveform + event timeline PNG for a failing synthetic scene."""
    w, h = 1280, 680
    c = _Canvas(w, h, (13, 17, 23))

    events = record.get("events") or []
    rec_events = record.get("recorder_events") or []
    said = record.get("said") or []

    dur_ms = max(
        int(record.get("ticks", 0)) * 20,
        int(len(room_mix_pcm) * 1000 // max(1, room_mix_sr)) if room_mix_pcm else 0,
        int(len(quack_out_pcm) * 1000 // max(1, quack_out_sr)) if quack_out_pcm else 0,
        max((int(ev.get("ms", 0)) for ev in events), default=0),
        1000,
    )

    # Header bar
    c.fill_rect(0, 0, w, 54, (20, 26, 38))
    c.hline(0, w - 1, 54, (51, 65, 85))
    c.fill_rect(14, 12, 84, 40, (220, 38, 38))
    c.text(24, 19, "FAIL", (255, 255, 255), scale=2)
    header_title = f"{scene_row.get('scene', 'unknown')} ({scene_row.get('lang', '?')})  {dur_ms / 1000.0:.2f}S"
    c.text(98, 12, header_title[:75], (248, 250, 252), scale=2)
    issues_txt = "ISSUES: " + (", ".join(scene_row.get("issues") or []) or "NONE")
    c.text(98, 36, issues_txt[:180], (252, 165, 165), scale=1)

    # Legend bar
    legend = (
        ("USER", (56, 189, 248)),
        ("WAKE", (250, 204, 21)),
        ("VAD/LISTEN", (34, 211, 238)),
        ("VOICE OUT", (167, 139, 250)),
        ("SOUND PACK", (251, 146, 60)),
        ("MUSIC", (96, 165, 250)),
        ("BARGE-IN/ERR", (244, 63, 94)),
    )
    lx = 16
    for lbl, col in legend:
        c.fill_rect(lx, 63, lx + 12, 75, col)
        c.text(lx + 17, 66, lbl, (203, 213, 225), scale=1)
        lx += 24 + len(lbl) * 6 + 14

    px0, px1 = 24, w - 24
    pw = px1 - px0

    def ms_to_x(ms: int) -> int:
        return px0 + int(max(0.0, min(1.0, ms / float(dur_ms))) * pw)

    tracks = (
        (88, 236, room_mix_pcm, room_mix_sr, (56, 189, 248), "MIC IN / ROOM MIX", f"({room_mix_sr} HZ)"),
        (252, 400, quack_out_pcm, quack_out_sr, (52, 211, 153), "SPEAKER OUT / QUACK_OUT", f"({quack_out_sr} HZ)"),
        (
            416,
            564,
            aec_resid_pcm,
            aec_resid_sr,
            (251, 146, 60),
            "AEC3 RESIDUAL",
            f"({aec_resid_sr} HZ)" if aec_resid_pcm else "(UNRECORDED)",
        ),
    )

    for y0, y1, pcm, sr, col, title, sub in tracks:
        _draw_waveform_track(c, pcm, sr, dur_ms, x0=px0, x1=px1, y0=y0, y1=y1, wave_color=col, title=title, subtitle=sub)

    # Time gridlines across all 3 tracks
    step_ms = 1000 if dur_ms <= 16_000 else (2000 if dur_ms <= 36_000 else 5000)
    for t_ms in range(0, dur_ms + 1, step_ms):
        tx = ms_to_x(t_ms)
        for y0, y1, *_ in tracks:
            c.vline(tx, y0 + 16, y1 - 1, (34, 43, 59))
        c.vline(tx, 568, 576, (148, 163, 184))
        c.text(max(px0, min(px1 - 30, tx - 10)), 580, f"{t_ms / 1000.0:.0f}S", (148, 163, 184), scale=1)

    # Overlay state bands on tracks
    # User speech intervals on Track 1
    for srow in said:
        x_a = ms_to_x(int(srow.get("from_ms", 0)))
        x_b = ms_to_x(int(srow.get("until_ms", 0)))
        c.blend_rect(x_a, 106, max(x_a + 2, x_b), 235, (56, 189, 248), 0.18)
        c.fill_rect(x_a, 104, max(x_a + 2, x_b), 108, (56, 189, 248))
        c.text(x_a + 2, 224, str(srow.get("id", "STEP"))[:14], (186, 230, 253), scale=1)

    # Voice Out / Sound Pack / Music ribbons on Track 2
    for a, b in _extract_bool_spans(events, "music", dur_ms):
        c.fill_rect(ms_to_x(a), 268, max(ms_to_x(a) + 2, ms_to_x(b)), 272, (96, 165, 250))
    for a, b in _extract_bool_spans(events, "voice_now", dur_ms):
        c.blend_rect(ms_to_x(a), 274, max(ms_to_x(a) + 2, ms_to_x(b)), 399, (167, 139, 250), 0.20)
        c.fill_rect(ms_to_x(a), 273, max(ms_to_x(a) + 2, ms_to_x(b)), 277, (167, 139, 250))
    for a, b in _extract_bool_spans(events, "sound", dur_ms, truthy_fn=lambda v: v is not None):
        c.blend_rect(ms_to_x(a), 278, max(ms_to_x(a) + 2, ms_to_x(b)), 399, (251, 146, 60), 0.22)
        c.fill_rect(ms_to_x(a), 278, max(ms_to_x(a) + 2, ms_to_x(b)), 283, (251, 146, 60))

    # Listening / VAD state ribbon on Track 3
    for a, b in _extract_bool_spans(events, "state", dur_ms, truthy_fn=lambda v: v == "listening"):
        c.blend_rect(ms_to_x(a), 434, max(ms_to_x(a) + 2, ms_to_x(b)), 563, (34, 211, 238), 0.16)
        c.fill_rect(ms_to_x(a), 433, max(ms_to_x(a) + 2, ms_to_x(b)), 437, (34, 211, 238))

    # Discrete vertical event timestamps across all 3 tracks + bottom summary lane
    markers: list[tuple[int, str, tuple[int, int, int]]] = []
    prev_wakes = 0
    for ev in events:
        t = int(ev.get("ms", 0))
        kind = ev.get("kind")
        val = ev.get("value")
        if kind == "wakes" and isinstance(val, int) and val > prev_wakes:
            prev_wakes = val
            markers.append((t, f"WAKE@{t}MS", (250, 204, 21)))
        elif kind == "voice_error" and val:
            markers.append((t, f"ERR@{t}MS", (244, 63, 94)))
        elif kind == "sound" and val is not None:
            markers.append((t, f"SND:{str(val)[:8]}@{t}", (251, 146, 60)))
    for rev in rec_events:
        if rev.get("kind") == "wake_detected":
            t = int(rev.get("t_ms", 0))
            if not any(abs(t - mt) < 120 and lbl.startswith("WAKE") for mt, lbl, _ in markers):
                markers.append((t, f"WAKE@{t}MS", (250, 204, 21)))

    # Mark barge-in onset & cutoff from graded steps
    said_by_id = {s.get("id"): s for s in said}
    for st in scene_row.get("steps") or []:
        srow = said_by_id.get(st.get("id"))
        if st.get("interrupt_ms") is not None and srow is not None:
            barge_t = int(srow["from_ms"])
            cut_t = barge_t + int(st["interrupt_ms"])
            markers.append((barge_t, f"BARGE@{barge_t}MS", (244, 63, 94)))
            markers.append((cut_t, f"CUT+{st['interrupt_ms']}MS", (244, 63, 94)))

    # Draw vertical markers & staggered bottom event tags
    c.fill_rect(px0, 598, px1, 668, (20, 26, 38))
    c.hline(px0, px1, 598, (51, 65, 85))
    c.text(px0 + 8, 604, "EVENT TIMESTAMPS:", (148, 163, 184), scale=1)
    tag_x = px0 + 8
    tag_y = 620
    for t_ms, lbl, col in sorted(markers, key=lambda m: m[0]):
        tx = ms_to_x(t_ms)
        c.vline(tx, 88, 564, col, dashed=True)
        tag_w = len(lbl) * 6 + 14
        if tag_x + tag_w > px1 - 8:
            tag_x = px0 + 8
            tag_y += 18
        if tag_y <= 654:
            c.fill_rect(tag_x, tag_y - 2, tag_x + 4, tag_y + 9, col)
            c.text(tag_x + 7, tag_y, lbl, col, scale=1)
            tag_x += tag_w

    c.write_png(png_path)


def validate_safe_scene_id(scene_id: object) -> str:
    """Enforce a strict single-component scene ID with no path traversal or separator characters."""
    if not isinstance(scene_id, str):
        raise ValueError(f"invalid scene id type: {type(scene_id).__name__}")
    sid = scene_id.strip()
    if (
        not sid
        or sid in (".", "..")
        or "/" in sid
        or "\\" in sid
        or "\x00" in sid
        or not _SAFE_SCENE_ID_RE.fullmatch(sid)
    ):
        raise ValueError(f"unsafe scene id {scene_id!r}: must match {_SAFE_SCENE_ID_RE.pattern}")
    return sid


def _owned_failure_dir(out_dir: Path, sid: str) -> tuple[Path, Path]:
    """Resolve and containment-check `out_dir/failures/<sid>` without following symlinks inside `out_dir`."""
    out_resolved = out_dir.resolve()
    failures_root = out_resolved / "failures"
    if failures_root.is_symlink():
        raise ValueError(f"refusing symlink failures directory: {failures_root}")
    fail_dir = failures_root / sid
    if fail_dir.is_symlink():
        raise ValueError(f"refusing symlink scene failure directory: {fail_dir}")
    # Containment check works even before `failures_root` or `fail_dir` exist on disk.
    failures_resolved = failures_root.resolve()
    fail_resolved = (failures_resolved / sid).resolve()
    if fail_resolved.parent != failures_resolved:
        raise ValueError(f"scene failure directory escaped failures root: {fail_dir}")
    return failures_root, fail_dir


def _cleanup_owned_failure_dir(fail_dir: Path, failures_root: Path) -> None:
    """Unlink ONLY the owned forensics files inside `fail_dir` and `rmdir()` if empty."""
    if fail_dir.is_symlink() or failures_root.is_symlink():
        raise ValueError(f"refusing cleanup through symlink: {fail_dir}")
    if fail_dir.resolve().parent != failures_root.resolve():
        raise ValueError(f"refusing cleanup outside failures root: {fail_dir}")
    if not fail_dir.is_dir():
        return
    for name in _OWNED_FAILURE_FILES:
        target = fail_dir / name
        if target.is_symlink():
            raise ValueError(f"refusing to unlink symlink inside failure directory: {target}")
        if target.is_file():
            target.unlink()
    try:
        fail_dir.rmdir()
    except OSError:
        # Leave directory intact if it contains user/unowned files.
        pass


def cleanup_all_raw_forensics(out_dir: Path) -> None:
    """Always remove temporary `.raw-*.room_mix.wav` and `.raw-*.aec_resid.wav` files from `out_dir`.

    Resolves a symlinked `--out` directory safely once while refusing to follow symlinked `.raw-*`
    files inside it.
    """
    try:
        resolved_out = out_dir.resolve()
    except OSError:
        return
    if not resolved_out.is_dir():
        return
    for entry in resolved_out.iterdir():
        name = entry.name
        if not name.startswith(".raw-"):
            continue
        if not (name.endswith(".room_mix.wav") or name.endswith(".aec_resid.wav")):
            continue
        if entry.is_symlink():
            continue
        try:
            if entry.resolve().parent == resolved_out and entry.is_file():
                entry.unlink()
        except OSError:
            pass


def _sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _record_run_signature(record: dict) -> str:
    payload = json.dumps(
        {
            "scene": record.get("scene"),
            "ticks": record.get("ticks"),
            "said": record.get("said"),
            "events": record.get("events"),
        },
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def resolve_lab_board_profile(
    repo_root: Path,
    board: str | None = None,
    board_preset: str | None = None,
    board_profile: str | Path | None = None,
    env: dict[str, str] | None = None,
) -> dict[str, object]:
    """Resolve board acoustic profile path, preset, and content hashes for lab execution & comparison."""
    env_map = os.environ if env is None else env
    raw_preset = (
        board_preset.strip()
        if isinstance(board_preset, str) and board_preset.strip()
        else env_map.get("QUACK_BOARD_PRESET", "").strip() or None
    )

    boards_root = (repo_root / "os" / "boards").resolve()
    explicit_path_str = (
        str(board_profile).strip()
        if board_profile is not None and str(board_profile).strip()
        else ""
    )
    if explicit_path_str:
        cand_path = Path(explicit_path_str)
        if not cand_path.is_file():
            raise FileNotFoundError(f"explicit board acoustic profile not found: {cand_path}")
        profile_path = cand_path.resolve()
        external = not profile_path.is_relative_to(boards_root)
        explicit_file = True
        raw_board = profile_path.parent.name
    else:
        raw_board = (
            board.strip()
            if isinstance(board, str) and board.strip()
            else (
                env_map.get("QUACK_BOARD_ACOUSTIC_PROFILE", "").strip()
                or env_map.get("QUACK_BOARD", "").strip()
                or "thinksmart-view"
            )
        )
        cand_path = Path(raw_board)
        if cand_path.is_file():
            profile_path = cand_path.resolve()
            external = not profile_path.is_relative_to(boards_root)
            explicit_file = True
        else:
            if (
                raw_board in (".", "..")
                or "/" in raw_board
                or "\\" in raw_board
                or not _SAFE_BOARD_NAME_RE.fullmatch(raw_board)
            ):
                raise ValueError(f"invalid board name or missing profile file: {raw_board!r}")
            profile_path = (boards_root / raw_board / "acoustic-profile.json").resolve()
            if not profile_path.is_relative_to(boards_root) or not profile_path.is_file():
                raise FileNotFoundError(f"board acoustic profile not found: {profile_path}")
            external = False
            explicit_file = False

    data = json.loads(profile_path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or int(data.get("schema_version", 0)) != 1:
        raise ValueError(f"invalid acoustic-profile.json schema_version in {profile_path}")
    presets = data.get("presets")
    if not isinstance(presets, dict) or not presets:
        raise ValueError(f"{profile_path}: missing presets")
    default_preset = str(data.get("default_preset") or "")
    preset_name = raw_preset or default_preset
    if preset_name not in presets:
        raise ValueError(f"{profile_path}: preset {preset_name!r} not in {sorted(presets)}")

    spec = presets[preset_name]
    measured = data.get("measured") or {}
    explicit_htf = spec.get("htf_wav")
    has_explicit_htf = isinstance(explicit_htf, str) and bool(explicit_htf.strip())
    use_measured_override = (
        preset_name == default_preset
        and not has_explicit_htf
        and data.get("calibration_status") == "measured"
    )
    htf_rel = (
        explicit_htf
        if has_explicit_htf
        else (measured.get("htf_wav") if use_measured_override else None)
    )
    htf_path: Path | None = None
    htf_sha256: str | None = None
    if isinstance(htf_rel, str) and htf_rel.strip():
        rel_p = Path(htf_rel)
        if rel_p.is_absolute() or ".." in rel_p.parts:
            raise ValueError(f"{profile_path}: unsafe htf_wav path: {htf_rel!r}")
        base_resolved = profile_path.parent.resolve()
        cand_htf = (base_resolved / rel_p).resolve()
        if not cand_htf.is_relative_to(base_resolved) or not cand_htf.is_file():
            raise FileNotFoundError(f"{profile_path}: missing or escaping htf_wav: {htf_rel!r}")
        htf_path = cand_htf
        htf_sha256 = _sha256_file(cand_htf)

    return {
        "board": str(data.get("board") or raw_board),
        "board_preset": preset_name,
        "calibration_status": str(data.get("calibration_status") or "parametric"),
        "profile_path": profile_path,
        "profile_sha256": _sha256_file(profile_path),
        "htf_path": htf_path,
        "htf_sha256": htf_sha256,
        "external": external,
        "explicit_file": explicit_file,
    }


def export_failing_scene_forensics(
    *,
    out_dir: Path,
    scene_row: dict,
    record: dict,
    speaker_wav: Path | None,
    plan_scene: dict | None = None,
    fixtures_dir: Path | None = None,
    redact: bool = False,
    synthetic_lab: bool = False,
) -> dict[str, str] | None:
    """Materialize `room_mix.wav`, `quack_out.wav`, and `timeline.png` ONLY for failing synthetic scenes.

    Always cleans up temporary `.raw-<scene>.*.wav` files and removes ONLY owned stale failure files
    when a scene passes (never calling `shutil.rmtree`). Never exports on passing scenes, redacted
    runs, or unverified/real household audio. On regrade after `.raw-*` cleanup, preserves verified
    same-run raw-capture forensics instead of overwriting them with synthetic reconstruction.
    """
    sid = validate_safe_scene_id(scene_row.get("scene") or record.get("scene"))
    out_resolved = out_dir.resolve()
    raw_mix = out_resolved / f".raw-{sid}.room_mix.wav"
    raw_aec = out_resolved / f".raw-{sid}.aec_resid.wav"
    failures_root, fail_dir = _owned_failure_dir(out_dir, sid)

    try:
        if synthetic_lab is not True or redact is not False or scene_row.get("status") != "fail":
            _cleanup_owned_failure_dir(fail_dir, failures_root)
            return None

        fail_dir.mkdir(parents=True, exist_ok=True)
        room_mix_dst = fail_dir / "room_mix.wav"
        quack_out_dst = fail_dir / "quack_out.wav"
        timeline_png = fail_dir / "timeline.png"
        meta_path = fail_dir / ".forensics-meta.json"
        for p in (room_mix_dst, quack_out_dst, timeline_png, meta_path):
            if p.is_symlink():
                raise ValueError(f"refusing to write through symlink: {p}")

        run_sig = _record_run_signature(record)
        has_raw_mix = not raw_mix.is_symlink() and raw_mix.is_file()
        has_raw_aec = not raw_aec.is_symlink() and raw_aec.is_file()

        # P2 #1: Preserve verified same-run raw-capture forensics on standalone regrade
        # when `.raw-*` temp files were already cleaned up during the original run.
        if not has_raw_mix and meta_path.is_file():
            try:
                prev_meta = json.loads(meta_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                prev_meta = {}
            if (
                prev_meta.get("source") == "raw_capture"
                and prev_meta.get("run_sig") == run_sig
                and room_mix_dst.is_file()
                and quack_out_dst.is_file()
                and timeline_png.is_file()
            ):
                return {
                    "room_mix_wav": str(room_mix_dst),
                    "quack_out_wav": str(quack_out_dst),
                    "timeline_png": str(timeline_png),
                }

        # 1. room_mix.wav (16 kHz mono mic input mix)
        source_kind = "reconstructed"
        if has_raw_mix:
            shutil.copy2(raw_mix, room_mix_dst)
            room_mix_pcm, room_mix_sr = _read_mono_pcm16(room_mix_dst)
            source_kind = "raw_capture"
        else:
            dur_ms = max(int(record.get("ticks", 0)) * 20, 1000)
            room_mix_pcm = _reconstruct_room_mix(record, plan_scene, fixtures_dir, dur_ms)
            room_mix_sr = 16_000
            _write_mono_pcm16(room_mix_dst, room_mix_pcm, room_mix_sr)

        # 2. quack_out.wav (speaker output)
        if speaker_wav and not speaker_wav.is_symlink() and speaker_wav.is_file():
            shutil.copy2(speaker_wav, quack_out_dst)
            quack_out_pcm, quack_out_sr = _read_mono_pcm16(quack_out_dst)
        else:
            dur_ms = max(int(record.get("ticks", 0)) * 20, 1000)
            quack_out_sr = 24_000
            quack_out_pcm = array("h", [0]) * (dur_ms * quack_out_sr // 1000)
            _write_mono_pcm16(quack_out_dst, quack_out_pcm, quack_out_sr)

        # 3. Optional real AEC3 residual for track 3
        aec_resid_pcm: array | None = None
        aec_resid_sr = 16_000
        if has_raw_aec:
            aec_resid_pcm, aec_resid_sr = _read_mono_pcm16(raw_aec)

        # 4. Dual/tri-track waveform + event timeline PNG
        render_forensics_timeline_png(
            timeline_png,
            scene_row=scene_row,
            record=record,
            room_mix_pcm=room_mix_pcm,
            room_mix_sr=room_mix_sr,
            quack_out_pcm=quack_out_pcm,
            quack_out_sr=quack_out_sr,
            aec_resid_pcm=aec_resid_pcm,
            aec_resid_sr=aec_resid_sr,
        )
        meta_path.write_text(
            json.dumps({"run_sig": run_sig, "source": source_kind}, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        return {
            "room_mix_wav": str(room_mix_dst),
            "quack_out_wav": str(quack_out_dst),
            "timeline_png": str(timeline_png),
        }
    finally:
        if not raw_mix.is_symlink():
            raw_mix.unlink(missing_ok=True)
        if not raw_aec.is_symlink():
            raw_aec.unlink(missing_ok=True)


def compare_lab_runs(
    ref_report: dict,
    cand_report: dict,
    *,
    hard_ux_blockers: frozenset[str],
    allow_spec_diff: bool = False,
) -> dict:
    """Compare a full-path candidate lab report against a reference report with hard UX + board gates."""
    blockers: list[str] = []
    # Grader and ASR provenance must always match; --allow-spec-diff exempts spec/manifest/board.
    required_fields = (
        ("grader_sha256", "asr_sha256")
        if allow_spec_diff
        else (
            "spec_sha256",
            "manifest_sha256",
            "grader_sha256",
            "asr_sha256",
            "board",
            "board_preset",
            "board_profile_sha256",
        )
    )
    for field in required_fields:
        rv, cv = ref_report.get(field), cand_report.get(field)
        if not (isinstance(rv, str) and rv.strip()) or not (isinstance(cv, str) and cv.strip()):
            blockers.append(f"missing:{field}")
        elif rv != cv:
            blockers.append(f"mismatch:{field}")
    if not allow_spec_diff and ref_report.get("board_htf_sha256") != cand_report.get("board_htf_sha256"):
        blockers.append("mismatch:board_htf_sha256")

    ref_by_id = {s["scene"]: s for s in ref_report.get("scenes", [])}
    cand_by_id = {s["scene"]: s for s in cand_report.get("scenes", [])}
    shared = sorted(set(ref_by_id) & set(cand_by_id))
    missing_from_cand = sorted(set(ref_by_id) - set(cand_by_id))
    if not cand_by_id:
        blockers.append("empty_candidate")
    if not shared:
        blockers.append("no_shared_scenes")
    if missing_from_cand:
        blockers.append("missing_scenes")
    lost = [sid for sid in shared if ref_by_id[sid]["status"] == "pass" and cand_by_id[sid]["status"] != "pass"]
    gained = [sid for sid in shared if ref_by_id[sid]["status"] != "pass" and cand_by_id[sid]["status"] == "pass"]
    if lost:
        blockers.append("lost_scene")

    hard_hits: dict[str, list[str]] = {}
    for s in cand_report.get("scenes", []):
        for issue in sorted(set(s.get("issues", [])) & hard_ux_blockers):
            hard_hits.setdefault(issue, []).append(s["scene"])
    for issue in sorted(hard_hits):
        blockers.append(f"hard_ux:{issue}")

    def _delta(metric: str, stat: str) -> int | None:
        a = (ref_report.get(metric) or {}).get(stat)
        b = (cand_report.get(metric) or {}).get(stat)
        return (int(b) - int(a)) if (a is not None and b is not None) else None

    resp_p50_delta = _delta("response_ms", "p50")
    resp_p95_delta = _delta("response_ms", "p95")
    int_p95_delta = _delta("interrupt_ms", "p95")
    if resp_p50_delta is not None and resp_p50_delta > 250:
        blockers.append("slower_response_p50")
    if resp_p95_delta is not None and resp_p95_delta > 400:
        blockers.append("slower_response_p95")
    if int_p95_delta is not None and int_p95_delta > 150:
        blockers.append("slower_interrupt_p95")

    return dict(
        suite="quack-household-lab-compare",
        status="pass" if not blockers else "fail",
        ref_provider=ref_report.get("provider"),
        cand_provider=cand_report.get("provider"),
        ref_passed=f"{ref_report.get('passed', 0)}/{ref_report.get('total', 0)}",
        cand_passed=f"{cand_report.get('passed', 0)}/{cand_report.get('total', 0)}",
        shared_scenes=len(shared),
        gained=gained,
        lost=lost,
        hard_ux_hits=hard_hits,
        response_ms_delta=dict(p50=resp_p50_delta, p95=resp_p95_delta),
        interrupt_ms_delta=dict(p50=_delta("interrupt_ms", "p50"), p95=int_p95_delta),
        blockers=sorted(set(blockers)),
    )


def run_forensics_selftest(repo_root: Path, hard_ux_blockers: frozenset[str] = frozenset()) -> None:
    """Negative & positive controls for P0 containment, raw cleanup, compare_lab_runs, and board resolution."""
    import tempfile
    from unittest import TestCase

    tc = TestCase()
    for bad in (".", "..", "a/b", "a\\b", ".hidden", "../escape", "", "bad\x00id"):
        with tc.assertRaises(ValueError, msg=f"must reject unsafe scene id {bad!r}"):
            validate_safe_scene_id(bad)
    tc.assertEqual(validate_safe_scene_id("interrupt-en"), "interrupt-en")

    with tempfile.TemporaryDirectory(prefix="quack-forensics-st-") as td:
        out_dir = Path(td)
        # 1. Passing scene cleanup must NEVER delete unrelated files or parent dirs.
        fdir = out_dir / "failures" / "cow-he"
        fdir.mkdir(parents=True)
        keep_file = fdir / "keep-me.txt"
        keep_file.write_text("user-owned", encoding="utf-8")
        (fdir / "timeline.png").write_bytes(b"stale")
        export_failing_scene_forensics(
            out_dir=out_dir,
            scene_row={"scene": "cow-he", "status": "pass", "issues": [], "steps": []},
            record={"scene": "cow-he", "ticks": 100, "said": [], "events": []},
            speaker_wav=None,
            redact=False,
            synthetic_lab=True,
        )
        tc.assertFalse((fdir / "timeline.png").exists())
        tc.assertTrue(keep_file.is_file(), "unowned files inside failure dir must never be deleted")

        # 2. Symlink failures/ or scene dir must be rejected before any unlink/write.
        sym_out = out_dir / "sym-case"
        sym_out.mkdir()
        victim = out_dir / "victim"
        victim.mkdir()
        (victim / "room_mix.wav").write_bytes(b"precious")
        (sym_out / "failures").symlink_to(victim)
        with tc.assertRaises(ValueError):
            export_failing_scene_forensics(
                out_dir=sym_out,
                scene_row={"scene": "cow-he", "status": "pass", "issues": [], "steps": []},
                record={"scene": "cow-he", "ticks": 100, "said": [], "events": []},
                speaker_wav=None,
                redact=False,
                synthetic_lab=True,
            )
        tc.assertTrue((victim / "room_mix.wav").is_file())

        # 3. Failing synthetic scene exports raw capture, cleans .raw-*, and preserves on regrade (P2 #1).
        fail_out = out_dir / "regrade"
        fail_out.mkdir()
        raw_mix = fail_out / ".raw-int-en.room_mix.wav"
        raw_aec = fail_out / ".raw-int-en.aec_resid.wav"
        spk = fail_out / "int-en.speaker.wav"
        _write_mono_pcm16(raw_mix, array("h", [1234, -1234] * 4000), 16_000)
        _write_mono_pcm16(raw_aec, array("h", [111, -111] * 4000), 16_000)
        _write_mono_pcm16(spk, array("h", [2222, -2222] * 6000), 24_000)
        rec = {"scene": "int-en", "ticks": 50, "said": [], "events": []}
        row = {"scene": "int-en", "status": "fail", "issues": ["slow_or_missed_interrupt"], "steps": []}
        res1 = export_failing_scene_forensics(
            out_dir=fail_out, scene_row=row, record=rec, speaker_wav=spk, redact=False, synthetic_lab=True
        )
        tc.assertIsNotNone(res1)
        tc.assertFalse(raw_mix.exists())
        tc.assertFalse(raw_aec.exists())
        mix_bytes_orig = Path(res1["room_mix_wav"]).read_bytes()
        png_bytes_orig = Path(res1["timeline_png"]).read_bytes()
        # Regrade after .raw-* cleanup must preserve original raw_capture WAV + PNG verbatim.
        res2 = export_failing_scene_forensics(
            out_dir=fail_out, scene_row=row, record=rec, speaker_wav=spk, redact=False, synthetic_lab=True
        )
        tc.assertEqual(Path(res2["room_mix_wav"]).read_bytes(), mix_bytes_orig)
        tc.assertEqual(Path(res2["timeline_png"]).read_bytes(), png_bytes_orig)

        # 4. Default-deny when synthetic_lab is not True or redact is not strictly False.
        tc.assertIsNone(
            export_failing_scene_forensics(
                out_dir=fail_out, scene_row=row, record=rec, speaker_wav=spk, redact=False
            )
        )
        tc.assertIsNone(
            export_failing_scene_forensics(
                out_dir=fail_out, scene_row=row, record=rec, speaker_wav=spk, redact=None, synthetic_lab=True  # type: ignore[arg-type]
            )
        )
        tc.assertIsNone(
            export_failing_scene_forensics(
                out_dir=fail_out, scene_row=row, record=rec, speaker_wav=spk, redact="false", synthetic_lab=True  # type: ignore[arg-type]
            )
        )
        tc.assertFalse((fail_out / "failures" / "int-en" / "room_mix.wav").exists())

        # 5. Outer raw cleanup sweeps leaked .raw-* WAVs even through a symlinked --out dir,
        # without ever unlinking a symlinked .raw-* file or its target.
        real_out = out_dir / "real-out"
        real_out.mkdir()
        sym_out_link = out_dir / "out-symlink"
        sym_out_link.symlink_to(real_out)
        leaked = real_out / ".raw-crashed.room_mix.wav"
        leaked.write_bytes(b"leak")
        precious = out_dir / "precious.wav"
        precious.write_bytes(b"keep")
        (real_out / ".raw-link.room_mix.wav").symlink_to(precious)
        cleanup_all_raw_forensics(sym_out_link)
        tc.assertFalse(leaked.exists())
        tc.assertTrue(precious.is_file(), "cleanup must never delete target of symlinked .raw-* entry")

        # 6. Board profile resolution (repo board, preset-only env, explicit board_profile + HTF, traversal reject).
        b_def = resolve_lab_board_profile(repo_root, env={})
        tc.assertEqual(b_def["board"], "thinksmart-view")
        tc.assertFalse(b_def["external"])
        tc.assertTrue(bool(b_def["profile_sha256"]))
        b_pre = resolve_lab_board_profile(repo_root, env={"QUACK_BOARD_PRESET": "kitchen_reverberant_75pct"})
        tc.assertEqual(b_pre["board_preset"], "kitchen_reverberant_75pct")
        tc.assertIsNone(b_pre["htf_sha256"])

        ext_dir = out_dir / "ext-board"
        ext_dir.mkdir()
        _write_mono_pcm16(ext_dir / "custom.wav", array("h", [1000] + [0] * 159), 16_000)
        ext_prof = ext_dir / "alt.json"
        ext_prof.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "board": "qemu-virt",
                    "calibration_status": "measured",
                    "default_preset": "p1",
                    "presets": {"p1": {"htf_wav": "custom.wav"}},
                    "measured": {"htf_wav": "custom.wav"},
                }
            ),
            encoding="utf-8",
        )
        b_ext = resolve_lab_board_profile(repo_root, board_profile=ext_prof, env={})
        tc.assertTrue(b_ext["external"])
        tc.assertTrue(b_ext["explicit_file"])
        tc.assertEqual(b_ext["profile_path"], ext_prof.resolve())
        tc.assertEqual(b_ext["profile_sha256"], _sha256_file(ext_prof))
        tc.assertTrue(bool(b_ext["htf_sha256"]))
        with tc.assertRaises(ValueError):
            resolve_lab_board_profile(repo_root, board="../evil", env={})

    # 7. Compare gate: blocks lost/missing scenes, empty candidates, missing ASR/board, and hard UX regressions.
    def _cmp(ref: dict, cand: dict, *, allow_spec_diff: bool = False) -> dict:
        return compare_lab_runs(ref, cand, hard_ux_blockers=hard_ux_blockers, allow_spec_diff=allow_spec_diff)

    base_rep = dict(
        provider="openai_codex", spec_sha256="a", manifest_sha256="b", grader_sha256="c", asr_sha256="d",
        board="thinksmart-view", board_preset="living_room_75pct", board_profile_sha256="p1", board_htf_sha256="h1",
        passed=1, total=1, response_ms=dict(p50=1000, p95=1500), interrupt_ms=dict(p50=250, p95=300),
        scenes=[dict(scene="cow-he", status="pass", issues=[])],
    )
    good_cand = dict(
        provider="xai_grok", spec_sha256="a", manifest_sha256="b", grader_sha256="c", asr_sha256="d",
        board="thinksmart-view", board_preset="living_room_75pct", board_profile_sha256="p1", board_htf_sha256="h1",
        passed=1, total=1, response_ms=dict(p50=800, p95=1200), interrupt_ms=dict(p50=240, p95=280),
        scenes=[dict(scene="cow-he", status="pass", issues=[])],
    )
    tc.assertEqual(_cmp(base_rep, good_cand)["status"], "pass")
    tc.assertIn("mismatch:board_profile_sha256", _cmp(base_rep, dict(good_cand, board_profile_sha256="p2"))["blockers"])
    tc.assertIn("mismatch:board_htf_sha256", _cmp(base_rep, dict(good_cand, board_htf_sha256=None))["blockers"])
    tc.assertEqual(_cmp(base_rep, dict(good_cand, board_profile_sha256="p2", board_htf_sha256=None), allow_spec_diff=True)["status"], "pass")
    bad_cand = json.loads(json.dumps(good_cand))
    bad_cand["scenes"][0] = dict(scene="cow-he", status="fail", issues=["sound_withdrawn"])
    cmp_bad = _cmp(base_rep, bad_cand)
    tc.assertEqual(cmp_bad["status"], "fail")
    tc.assertIn("lost_scene", cmp_bad["blockers"])
    if "sound_withdrawn" in hard_ux_blockers:
        tc.assertIn("hard_ux:sound_withdrawn", cmp_bad["blockers"])
    cmp_empty = _cmp(base_rep, dict(good_cand, passed=0, total=0, scenes=[]))
    tc.assertEqual(cmp_empty["status"], "fail")
    tc.assertIn("empty_candidate", cmp_empty["blockers"])
    tc.assertIn("missing_scenes", cmp_empty["blockers"])
    cmp_disjoint = _cmp(base_rep, dict(good_cand, scenes=[dict(scene="cow-en", status="pass", issues=[])]))
    tc.assertEqual(cmp_disjoint["status"], "fail")
    tc.assertIn("no_shared_scenes", cmp_disjoint["blockers"])
    tc.assertIn("missing_scenes", cmp_disjoint["blockers"])
    no_asr_cand = dict(good_cand, asr_sha256=None)
    tc.assertIn("missing:asr_sha256", _cmp(base_rep, no_asr_cand)["blockers"])
    tc.assertIn("missing:asr_sha256", _cmp(base_rep, no_asr_cand, allow_spec_diff=True)["blockers"])
    tc.assertIn("mismatch:grader_sha256", _cmp(base_rep, dict(good_cand, grader_sha256="x"), allow_spec_diff=True)["blockers"])
    both_no_asr = _cmp(dict(base_rep, asr_sha256=None), no_asr_cand)
    tc.assertEqual(both_no_asr["status"], "fail")
    tc.assertIn("missing:asr_sha256", both_no_asr["blockers"])
    omitted_prov = _cmp(
        dict(provider="xai_grok", passed=1, total=1, scenes=[dict(scene="cow-he", status="pass", issues=[])]),
        dict(provider="xai_grok", passed=1, total=1, scenes=[dict(scene="cow-he", status="pass", issues=[])]),
    )
    tc.assertEqual(omitted_prov["status"], "fail")
    tc.assertIn("missing:spec_sha256", omitted_prov["blockers"])
    ws_prov = _cmp(
        dict(provider="xai_grok", grader_sha256=" ", asr_sha256=" ", passed=1, total=1,
             scenes=[dict(scene="cow-he", status="pass", issues=[])]),
        dict(provider="xai_grok", grader_sha256=" ", asr_sha256=" ", passed=1, total=1,
             scenes=[dict(scene="cow-he", status="pass", issues=[])]),
        allow_spec_diff=True,
    )
    tc.assertEqual(ws_prov["status"], "fail")
    tc.assertIn("missing:grader_sha256", ws_prov["blockers"])
    tc.assertIn("missing:asr_sha256", ws_prov["blockers"])
