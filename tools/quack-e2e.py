#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow"]
# ///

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
import concurrent.futures
import contextlib
import fcntl
import http.client
import importlib.util
import io
import json
import math
import operator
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


def open_home_grid(client, launch_from_grid, grab, check, timings, *, unit01):
    """Measure opening latency separately from the grid visible just before the action."""
    home_snap, t0 = launch_from_grid("Home", "home-app")
    deadline = time.monotonic() + 2.0
    while home_snap["home_tile_count"] == 0 and time.monotonic() < deadline:
        time.sleep(0.04)
        home_snap = client.call("qa.snapshot")
    home_ms = (time.monotonic() - t0) * 1000.0
    if home_snap["page"] == "home-app" and home_snap["home_tile_count"] > 0:
        timings["home_open_ms"] = home_ms
    client.call("qa.wait_for", page="home-app", settled=True, timeout_ms=3000)
    frame, _ = grab("09-home-app", annotate=False, expect_non_black=0.01)
    tiles = frame.get("home_tiles") or []
    home_budget = 600.0 if unit01 else 1500.0
    check("04-gate3-home-open", "home_open_ms" in timings and home_ms < home_budget
          and frame["page"] == "home-app" and bool(tiles),
          f"tiles={len(tiles)} open_ms={home_ms:.0f}")
    return tiles, client.call("qa.ui_tree")


def same_tile_order(before, after):
    return [tile["id"] for tile in before] == [tile["id"] for tile in after]


def run_shell_gesture_checks(client, dispatch, check, grab, record_clip):
    def touch(action, **kwargs):
        client.call("qa.act", action=action, dispatch=dispatch, settle_ms=320, **kwargs)

    def swipe(start, end):
        touch("swipe", points=[start, end], duration_ms=260)

    try:
        for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
            width, height = size
            client.call("display.orientation_set", mode=orientation)
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", portrait=orientation == "portrait",
                        settled=True, timeout_ms=4000)
            touch("tap", x=width // 2, y=height // 2)
            touch("tap", label="Apps")
            client.call("qa.wait_for", page="apps", timeout_ms=3000)
            touch("tap", label="Settings")
            client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000)

            def observe(step, page, control_open=False):
                snap = client.call("qa.snapshot")
                check(f"01-shell-{orientation}-{step}",
                      snap["page"] == page and snap["control_open"] == control_open,
                      f"page={snap['page']} tray={snap['control_open']} expected={page}/{control_open}")

            def back():
                swipe([32, height // 2], [240, height // 2])

            record_clip(f"01-shell-back-{orientation}", f"Settings back to Apps · {orientation}",
                        back, fps=24, max_frames=24,
                        filmstrip_name=f"01-shell-back-{orientation}-filmstrip.png")
            observe("back-to-source", "apps")
            grab(f"01-shell-apps-source-{orientation}", annotate=False, expected_size=size)

            swipe([width - 32, height // 2], [width - 240, height // 2 + 260])
            observe("diagonal-keeps-source", "apps")
            swipe([width - 32, height // 2], [width - 240, height // 2])
            observe("forward", "quack-settings")
            swipe([32, 26], [32, 240])
            observe("tray-down", "quack-settings", True)
            swipe([width // 2, height - 32], [width // 2, height - 240])
            observe("tray-dismiss", "quack-settings")
            swipe([width // 2, height - 32], [width // 2, height - 240])
            observe("clock-up", "home")
            swipe([32, height // 2], [240, height // 2])
            observe("home-back-stays-home", "home")
            swipe([width - 32, height // 2], [width - 240, height // 2])
            observe("home-forward-stays-home", "home")
            swipe([width // 2, height - 32], [width // 2, height - 240])
            observe("clock-up-no-op", "home")
    finally:
        client.call("display.orientation_set", mode="landscape")
        client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", portrait=False, timeout_ms=4000)


def run_clock_face_checks(client, dispatch, check, grab, record_clip, *, seed_timer):
    settings = client.call("settings.get")["settings"]
    timer_id = None
    mic_overridden = False
    standby_controls = {"Voice", "Home", "Apps"}
    bento_dock = {"Home", "Voice", "Apps"}
    label = "Clock test timer"
    try:
        if seed_timer:
            timer_id = client.call("timer.set", label=label, duration_secs=180)["timer"]["id"]
        for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
            width, height = size
            client.call("display.orientation_set", mode=orientation)

            def tree():
                return client.call("qa.ui_tree")["elements"]

            def labels(elements):
                return {e.get("label") for e in elements}

            # Bottom-edge up enters full-screen Standby from Bento Home even if revealed.
            def dismiss():
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[width // 2, height - 6], [width // 2, height - 220]],
                            duration_ms=220, settle_ms=300)

            def reveal():
                client.call("qa.act", action="tap", dispatch=dispatch,
                            x=width // 2, y=height // 2, settle_ms=320)

            # Bug #55 regression: muted-mic status row must clear long localized date & weather.
            client.call("settings.patch", clock_face="minimal")
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", portrait=orientation == "portrait", settled=True, timeout_ms=4000)
            dismiss()
            reveal()
            mic_overridden = True
            for _ in range(2):
                # Retry once if a minute boundary between qa.mic and tree() restores the live date.
                client.call("qa.mic", muted=True, line="Microphone off", date="Wednesday 30 September")
                mic_elements = tree()
                mic_el = next((e for e in mic_elements if e.get("role") == "Text" and e.get("label") == "Microphone off"), None)
                date_el = next((e for e in mic_elements if e.get("role") == "Text" and e.get("label") == "Wednesday 30 September"), None)
                if date_el is not None:
                    break
            mic_bounds, date_bounds = (mic_el["bounds"] if mic_el else None), (date_el["bounds"] if date_el else None)
            mic_clear = (
                mic_bounds is not None and date_bounds is not None and (
                    mic_bounds[1] + mic_bounds[3] + 8.0 <= date_bounds[1]
                    or date_bounds[1] + date_bounds[3] + 8.0 <= mic_bounds[1]
                    or date_bounds[0] + date_bounds[2] + 8.0 <= mic_bounds[0]
                    or mic_bounds[0] + mic_bounds[2] + 8.0 <= date_bounds[0]
                )
            )
            check(f"01-clock-mic-off-{orientation}", mic_clear, f"mic={mic_bounds} date={date_bounds}")
            grab(f"01c-clock-mic-off-{orientation}", annotate=False, expected_size=size)
            client.call("qa.mic", muted=False)
            mic_overridden = False

            client.call("settings.patch", clock_face="flip")
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", portrait=orientation == "portrait", settled=True, timeout_ms=4000)

            dismiss()
            elements = tree()
            idle = labels(elements)
            face = next((e for e in elements if e.get("type") == "QuackFlipClock"), {})
            bounds = face.get("bounds", [0, 0, 0, 0])
            check(f"clock-flip-idle-{orientation}",
                  standby_controls <= idle
                  and not ({"Sounds", "YouTube", "Music"} & idle)
                  and (not seed_timer or label in idle)
                  and bounds[2] >= width * 0.85 and bounds[3] >= height * 0.62,
                  f"face={bounds}, visible dock={sorted(bento_dock & idle)}")
            grab(f"clock-flip-idle-{orientation}", annotate=False, expected_size=size)
            record_clip(f"clock-reveal-{orientation}", f"Clock control reveal · {orientation}", reveal,
                        fps=18, max_frames=16, filmstrip_name=f"clock-reveal-{orientation}-filmstrip.png")
            shown = labels(tree())
            check(f"clock-reveal-{orientation}", bento_dock <= shown
                  and "Near" not in shown and (not seed_timer or label in shown),
                  f"dock={sorted(bento_dock & shown)}, timer={label in shown}")
            grab(f"clock-flip-revealed-{orientation}", annotate=False, expected_size=size)

            client.call("app.open", app="settings")
            open_settings_group(client, dispatch, "Display")
            client.call("qa.act", action="tap", dispatch=dispatch, label="Analog", settle_ms=300)
            selected = client.call("settings.get")["settings"]["clock_face"]
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", settled=True, timeout_ms=3500)
            dismiss()
            check(f"clock-analog-choice-{orientation}", selected == "analog"
                  and any(e.get("type") == "QuackAnalogClock" for e in tree()),
                  f"persisted face={selected}")
            grab(f"clock-analog-idle-{orientation}", annotate=False, expected_size=size)
            record_clip(f"clock-analog-reveal-{orientation}", f"Analog reveal on touch · {orientation}", reveal,
                        fps=20, max_frames=16, filmstrip_name=f"clock-analog-reveal-{orientation}-filmstrip.png")
            grab(f"clock-analog-revealed-{orientation}", annotate=False, expected_size=size)
            if orientation == "portrait":
                dismiss()
                after_standby = tree()
                after_labels = labels(after_standby)
                analog_idle = next((e for e in after_standby if e.get("type") == "QuackAnalogClock"), None)
                check("clock-controls-expire",
                      "Sounds" not in after_labels
                      and analog_idle is not None
                      and analog_idle["bounds"][2] >= width * 0.85,
                      "swipe up returns from Bento Home to full-screen Standby")
    finally:
        if mic_overridden:
            try:
                client.call("qa.mic", muted=False)
            except Exception:
                pass
        if timer_id:
            client.call("timer.cancel", id=timer_id)
        client.call("settings.patch", clock_face=settings["clock_face"])
        client.call("display.orientation_set", mode="landscape")
        client.call("app.open", app="clock")


def open_settings_group(client, dispatch, group):
    """Target the full-width settings row after the outgoing page has left."""
    client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3500)
    buttons = [e for e in client.call("qa.ui_tree")["elements"] if e.get("role") == "Button"]
    # Rotating while viewing Home preserves the current section.
    if group == "Home" and any(e.get("label") == "Presence" for e in buttons):
        return
    target = max((e for e in buttons if e.get("label") == group),
                 key=lambda e: e["bounds"][2], default=None)
    if target is None:
        raise RuntimeError(f"Missing Settings group {group!r}")
    client.call("qa.act", action="tap", dispatch=dispatch, ref=target["ref"], settle_ms=200)


def open_tray_updates(client, dispatch, width):
    client.call("qa.act", action="swipe", dispatch=dispatch,
                points=[[width // 2, 18], [width // 2, 310]], duration_ms=220, settle_ms=300)
    client.call("qa.wait_for", control_open=True, settled=True, timeout_ms=3000)
    client.call("qa.act", action="tap", dispatch=dispatch, label="Updates", settle_ms=200)


def open_now_playing(client, dispatch, width, artwork):
    open_tray_updates(client, dispatch, width)
    items = client.call("qa.ui_tree")["elements"]
    card = next((e for e in items if e.get("label") == "Open Now Playing"), None)
    if card is None:
        raise RuntimeError("Now Playing card missing from tray Updates")
    x, y, w, h = card["bounds"]
    client.call("qa.act", action="tap", dispatch=dispatch,
                x=int(x + (52 if artwork else w / 2)), y=int(y + h / 2), settle_ms=350)
    client.call("qa.wait_for", page="airplay", control_open=False, timeout_ms=3000)


def run_music_player_checks(client, dispatch, grab, check):
    try:
        client.call("qa.audio_tap", action="clear")
        for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
            client.call("display.orientation_set", mode=orientation)
            client.call("qa.wait_for", portrait=orientation == "portrait", settled=True, timeout_ms=4000)
            client.call("qa.music_sim", action="play", title="Golden Hour", lyrics_open=False)
            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", music_active=True, settled=True, timeout_ms=3000)
            open_now_playing(client, dispatch, size[0], artwork=True)
            grab(f"14-player-{orientation}", annotate=False, expected_size=size)
            client.call("qa.act", action="tap", dispatch=dispatch, label="Lyrics", settle_ms=350)
            snap, _ = grab(f"14-music-synced-lyrics-{orientation}", annotate=False, expected_size=size)
            line = snap.get("music_lyric_current")
            visible = any(e.get("label") == line for e in client.call("qa.ui_tree")["elements"])
            check(f"07-player-lyrics-{orientation}", bool(line) and visible and snap["music_lyrics_open"]
                  and snap["audio_tap"]["nonzero_frames"] > 1000, f"artwork opened player; visible line={line!r}")

            # Clean lyrics empty state when track has no synced lyrics.
            client.call("qa.music_sim", action="update", title="Instrumental Echo",
                        lyrics_open=True, lyrics_empty=True)
            client.call("qa.wait_for", page="airplay", music_lyrics_open=True,
                        music_lyric_current="", timeout_ms=3000)
            empty_tree = client.call("qa.ui_tree")["elements"]
            empty_label_ok = any(
                e.get("label") == "Lyrics unavailable for this track" for e in empty_tree
            )
            grab(f"14c-lyrics-empty-{orientation}", annotate=False, expected_size=size)
            check(f"07-player-lyrics-empty-{orientation}", empty_label_ok,
                  f"empty lyrics state visible={empty_label_ok}")

            # Issue #50: Background Now Playing Mini-Pill on sub-pages (Near only, hidden Away & Sleep).
            client.call("qa.music_sim", action="update", title="Golden Hour",
                        artist="Quack Quartet", lyrics_open=False)
            client.call("app.open", app="settings")
            client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000)
            client.call("qa.presence", action="inject", zone="away")
            away_np = client.call("qa.wait_for", page="quack-settings", presence_near=False,
                                  now_playing_mini_pill_visible=False, timeout_ms=3000)["snapshot"]
            client.call("qa.presence", action="inject", zone="near", distance_m=0.72)
            near_np = client.call("qa.wait_for", page="quack-settings", presence_near=True,
                                  now_playing_mini_pill_visible=True, timeout_ms=3000)["snapshot"]
            grab(f"14b-now-playing-mini-pill-{orientation}", annotate=False, expected_size=size)
            np_tree = client.call("qa.ui_tree")["elements"]
            np_pill_el = next((e for e in np_tree if e.get("type") == "QuackNowPlayingMiniPill"), None)
            if np_pill_el is not None:
                client.call("qa.act", action="tap", dispatch=dispatch,
                            x=round(np_pill_el["center"][0]), y=round(np_pill_el["center"][1]),
                            settle_ms=300)
                opened_player = client.call("qa.wait_for", page="airplay", timeout_ms=3000)["snapshot"]
            else:
                opened_player = {"page": ""}
            client.call("qa.presence", action="reset")
            check(f"07-now-playing-mini-pill-{orientation}",
                  away_np.get("now_playing_mini_pill_visible") is False
                  and near_np.get("now_playing_mini_pill_visible") is True
                  and near_np.get("now_playing_mini_pill_text") == "Golden Hour · Quack Quartet"
                  and opened_player.get("page") == "airplay",
                  f"away={away_np.get('now_playing_mini_pill_visible')} "
                  f"near={near_np.get('now_playing_mini_pill_text')!r} "
                  f"opened={opened_player.get('page')}")
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", timeout_ms=3000)
            client.call("qa.music_sim", action="update", title="Second Track", paused=True, lyrics_open=False)
            client.call("qa.wait_for", page="home", music_active=True, timeout_ms=3000)
            open_now_playing(client, dispatch, size[0], artwork=False)
            snap, _ = grab(f"14-player-paused-{orientation}", annotate=False, expected_size=size)
            visible = any(e.get("label") == "Second Track" for e in client.call("qa.ui_tree")["elements"])
            check(f"07-player-pause-track-{orientation}", visible and snap["music_paused"],
                  "paused replacement track reopened from the center of the card")
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", music_active=True, timeout_ms=3000)
            open_tray_updates(client, dispatch, size[0])
            client.call("qa.act", action="tap", dispatch=dispatch, label="Stop Second Track", settle_ms=350)
            stopped = client.call("qa.wait_for", music_active=False, timeout_ms=3000)["snapshot"]
            if stopped.get("control_open"):
                client.call("qa.act", action="tap", dispatch=dispatch,
                            x=size[0] // 2, y=size[1] - 50, settle_ms=260)
                client.call("qa.wait_for", control_open=False, timeout_ms=2500)
            check(f"07-player-home-close-{orientation}", not stopped["music_active"],
                  "One tap on Stop Second Track cleared playback from the tray")
    finally:
        client.call("qa.music_sim", action="stop")
        client.call("display.orientation_set", mode="landscape")
        client.call("qa.wait_for", portrait=False, timeout_ms=4000)


def game_frame(client, predicate=lambda _frame: True, timeout=5):
    """Gate input on a rendered frame, never on the previous game's handles."""
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        frame = client.call("qa.snapshot")
        if frame.get("canvas_game_ready") and predicate(frame):
            return frame
        time.sleep(.05)
    raise AssertionError("game did not present the expected frame")


def game_command(client, frame, command):
    return client.call("canvas.interact", command=command, args={},
                       session_id=frame["canvas_session_id"], round_id=frame["canvas_round_id"])


def spoken_game_move(client, phrase, frame):
    # A mismatched model reply must never count as a local selection.
    trial = client.call("qa.voice_turn", utterance=phrase, reply="Waiting.", speech_ms=180, end_conversation=True)
    if not trial.get("closed") or trial.get("tool_responses"):
        raise RuntimeError("spoken game move did not retire speculative voice output")
    return game_frame(client, lambda s: s["canvas_session_id"] == frame["canvas_session_id"]
                      and s["canvas_round_id"] > frame["canvas_round_id"])


def quiz_labels_clear(elements, photos):
    """Check the actual rendered art, answer and number bounds, including RTL."""
    def boxes(name):
        return [e["bounds"] for e in elements if e.get("id", "").endswith("::" + name)]

    def separate(a, b):
        ax, ay, aw, ah = a
        bx, by, bw, bh = b
        # The captured UI tree rounds coordinates to tenths of a pixel.
        return (ax + aw <= bx + .2 or bx + bw <= ax + .2 or
                ay + ah <= by + .2 or by + bh <= ay + .2)

    labels, numbers, images = boxes("answer-label"), boxes("answer-number"), boxes("quiz-photo")
    n = len(boxes("opt-touch"))
    if n < 2 or len(labels) != n or len(numbers) != n or len(images) != photos:
        return False
    return (all(w >= 24 and h >= 24 for _, _, w, h in labels + numbers + images)
            and all(separate(a, b) for a in labels for b in numbers + images)
            and all(separate(a, b) for a in numbers for b in images))


def check_game_choices(client, dispatch, check, grab, prior):
    frame = game_frame(client, lambda s: s.get("canvas_template_kind") == "choice_quiz"
                       and s["canvas_clue_starts"] > prior.get("canvas_clue_starts", 0),
                       timeout=8)
    deadline = time.monotonic() + 4
    while True:
        samples = client.call("qa.audio_tap", action="status").get("nonzero_frames", 0)
        if samples > 0 or time.monotonic() > deadline:
            break
        time.sleep(.05)
    check("10d-quiz-clue-audio", samples > 0 and not frame.get("canvas_clue_unavailable"),
          f"recordings={frame['canvas_clue_starts']} frames={samples}")
    def layout(frame, orientation):
        elements = client.call("qa.ui_tree")["elements"]
        check(f"10d-quiz-label-clear-{orientation}",
              quiz_labels_clear(elements, frame["canvas_face_assets"]),
              f"image_count={frame['canvas_face_assets']}")

    layout(frame, "landscape")
    if frame["canvas_face_assets"]:
        # Verify the real recorded animal clue renders non-zero audio frames.
        time.sleep(.35)
        clue = client.call("qa.audio_tap", action="status")
        check("10d-animal-recording", clue["nonzero_frames"] > 1000,
              f"frames={clue['nonzero_frames']}")
    else:
        # With no installed animals the picker offers a real counting game.
        # A replay must issue exactly one melody.
        count = frame["canvas_clue_starts"]
        client.call("qa.audio_tap", action="clear")
        game_command(client, frame, "replay_sound")
        again = game_frame(client, lambda s: s["canvas_clue_starts"] > count)
        time.sleep(.65)
        replay = client.call("qa.audio_tap", action="status")
        check("10d-single-musical-clue", game_frame(client)["canvas_clue_starts"] == count + 1
              and again["canvas_round_index"] == frame["canvas_round_index"]
              and replay.get("nonzero_frames", 0) > 0,
              f"clue_count={count} replay_frames={replay.get('nonzero_frames',0)}")
        frame = again
    client.call("display.orientation_set", mode="portrait")
    try:
        client.call("qa.wait_for", portrait=True, viewport_width=800, viewport_height=1280,
                    canvas_active=True, settled=True, timeout_ms=5000)
        layout(game_frame(client), "portrait")
        grab("29a-portrait-quiz", annotate=False, expected_size=(800, 1280), expect_non_black=.03)
    finally:
        client.call("display.orientation_set", mode="landscape")
        client.call("qa.wait_for", portrait=False, viewport_width=1280, viewport_height=800,
                    canvas_active=True, settled=True, timeout_ms=5000)
    grab("30-canvas-choice-quiz", annotate=True, expect_non_black=0.01)
    initial = frame
    def visible():
        return [el for el in client.call("qa.ui_tree")["elements"] if str(el.get("id", "")).endswith("opt-touch")]
    count = len(visible())
    if not 2 <= count <= 6:
        raise AssertionError(f"expected 2 to 6 displayed choices, got {count}")
    for position in range(count):
        # A wrong answer changes the revision too. Only a fresh score proves that the selected answer counted.
        ref = visible()[position]["ref"]
        client.call("qa.act", action="tap", dispatch=dispatch, ref=ref, settle_ms=190)
        previous = frame
        frame = game_frame(client, lambda s: s["canvas_session_id"] == initial["canvas_session_id"]
                           and s["canvas_round_id"] > previous["canvas_round_id"])
        if frame["canvas_score"] > initial["canvas_score"]:
            break
    # The right answer is celebrated on its own question. The next one then arrives without a touch.
    cheer, frame = frame, game_frame(client, lambda s: s["canvas_round_index"] > initial["canvas_round_index"])
    gained = [[f[k] - initial[k] for k in ("canvas_score", "canvas_round_index")] for f in (cheer, frame)]
    check("10d-canvas-quiz-touch-and-sfx", gained == [[1, 0], [1, 1]] and samples > 0, f"gained={gained} frames={samples}")
    stale = game_command(client, initial, "show_hint")
    hint = game_command(client, frame, "show_hint")
    advanced = game_frame(client, lambda s: s["canvas_round_id"] > frame["canvas_round_id"])
    check("10d-canvas-voice-interact", stale.get("status") == "stale_round"
          and hint.get("status") == "hint_shown" and advanced["canvas_round_id"] == frame["canvas_round_id"] + 1,
          f"ignored_stale={stale.get('status') == 'stale_round'} revision={advanced['canvas_round_id']}")


def run_volume_hud_checks(client, check, grab, record_clip, *, simulator):
    saved = client.call("speaker.volume", action="status")

    def volume_turn(utterance, arguments, percent, muted):
        turn = client.call(
            "qa.voice_turn", utterance=utterance, speech_ms=180,
            reply="Done.", tool_call={"name": "device_control",
                                      "arguments": {"action": "volume", **arguments}},
        )
        response = dict(turn["tool_responses"]).get("device_control")
        expected = {"percent": percent, "level": (percent + 9) // 10, "muted": muted}
        if simulator:
            expected["reply_lang"] = "en"
        elif response and "reply_lang" in response:
            # A physical device uses its owner's configured spoken languages.
            response = {k: v for k, v in response.items() if k != "reply_lang"}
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
    switch = next(e for e in elements() if e.get("role") == "Button"
                  and (e.get("label") == "Daily" or e.get("label", "").endswith(" days")))
    tap(switch["label"])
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

    tap("Hourly")
    hours = [e for e in elements() if e.get("role") == "Text"
             and e.get("label", "").startswith("Hourly forecast, ")]
    assert len(hours) >= 2, "Need two hourly forecast entries for touch replay"
    x, y = hours[0]["center"]
    client.call("qa.act", action="tap", dispatch=dispatch, x=round(x), y=round(y), settle_ms=160)
    assert not visible("Done") and not visible("Next"), "Hourly forecast tile must not open a modal popup"
    assert not forecast_rows(day_prefix), "Tapping an hour switched to daily forecasts"
    grab(f"weather-{orientation}-hourly", annotate=False, expected_size=size)

    location = next(e["label"].removeprefix("Forecast location, ") for e in elements()
                    if e.get("role") == "Button" and e.get("label", "").startswith("Forecast location, "))
    tap("Forecast location, ")
    assert visible("Weather location") and location and visible(location), "location sheet lost its city"
    assert any(e.get("role") == "Button" and e.get("label") == "Ask Quack" for e in elements())
    grab(f"weather-{orientation}-location", annotate=False, expected_size=size)
    tap("Open companion")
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
    peak_reversals = 0
    dip_reversals = 0
    for idx in range(1, len(lums) - 1):
        d1 = lums[idx] - lums[idx - 1]
        d2 = lums[idx + 1] - lums[idx]
        if d1 > 5.0 and d2 < -5.0:
            peak_reversals += 1
        elif d1 < -5.0 and d2 > 5.0:
            dip_reversals += 1
    flicker_reversals = peak_reversals + dip_reversals

    return {
        "frames": len(lums),
        "black_dips": black_dips,
        "bright_spikes": bright_spikes,
        "flicker_reversals": flicker_reversals,
        "peak_reversals": peak_reversals,
        "dip_reversals": dip_reversals,
        "min_lum": round(min(lums), 2),
        "max_lum": round(max(lums), 2),
        "ok": black_dips == 0 and bright_spikes == 0 and flicker_reversals == 0,
    }


def _estimate_translation_step(a: Image.Image, b: Image.Image) -> tuple[int, int]:
    """Find the shift from a to b on an 80x50 grayscale grid using overlap-normalized error."""
    width, height = a.size

    def score(step: tuple[int, int]):
        dx, dy = step
        x, y = max(0, -dx), max(0, -dy)
        w, h = width - abs(dx), height - abs(dy)
        prev = a.crop((x, y, x + w, y + h))
        curr = b.crop((x + dx, y + dy, x + dx + w, y + dy + h))
        histogram = ImageChops.difference(prev, curr).histogram()
        error = sum(map(operator.mul, range(256), histogram)) / (w * h)
        return error, dx * dx + dy * dy

    # These bounds retain at least 52x28 pixels of common content.
    # Project each axis first: a horizontal shift preserves row means and a
    # vertical shift preserves column means, apart from entering content.
    def candidates(size, limit):
        prev = a.resize(size, Image.Resampling.BOX).tobytes()
        curr = b.resize(size, Image.Resampling.BOX).tobytes()

        def projection_error(d):
            start, end = max(0, -d), min(len(prev), len(prev) - d)
            error = sum(abs(x - y) for x, y in zip(prev[start:end], curr[start + d:end + d]))
            return error / (end - start), abs(d)

        return {0, *sorted(range(-limit, limit + 1, 2), key=projection_error)[:4]}

    shifts_x = candidates((width, 1), 28)
    shifts_y = candidates((1, height), 22)
    coarse = ((x, y) for x in shifts_x for y in shifts_y)
    cx, cy = min(coarse, key=score)
    fine_x = range(max(-28, cx - 1), min(28, cx + 1) + 1)
    fine_y = range(max(-22, cy - 1), min(22, cy + 1) + 1)
    return min(((x, y) for x in fine_x for y in fine_y), key=score)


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
    grids = [img.convert("L").resize((80, 50), Image.Resampling.BILINEAR) for img in imgs]
    translations = {}

    def translation(i):
        if i not in translations:
            translations[i] = _estimate_translation_step(grids[i], grids[i + 1])
        return translations[i]

    path_len = sum(step_diffs)
    denom = max(0.01, path_len)
    step_shares = [s / denom for s in step_diffs]
    active_idx = [i for i, sh in enumerate(step_shares) if sh >= 0.025]
    active_steps = len(active_idx)
    max_step_val = max(step_shares)
    top2_val = sum(sorted(step_shares, reverse=True)[:2])
    if len(active_idx) >= 2:
        span = active_idx[-1] - active_idx[0] + 1
        mid = active_idx[0] + span // 2
        first_half_share = sum(step_shares[active_idx[0]:mid])
        if span % 2 == 1:
            first_half_share += 0.5 * step_shares[mid]
    else:
        first_half_share = 0.0

    oscillations = 0
    for i in range(1, len(imgs) - 1):
        dp = step_diffs[i - 1]
        dn = step_diffs[i]
        if dp >= 0.8 and dn >= 0.8:
            dskip = mean_abs_pixel_diff(imgs[i - 1], imgs[i + 1])
            if dskip < 0.80 * max(dp, dn):
                # A moving tray can obscure a bright clock and reverse the luminance
                # centroid even while every visible tile continues moving down.
                if dskip < 0.45 * min(dp, dn):
                    oscillations += 1
                    continue
                dx, dy = translation(i - 1)
                ex, ey = translation(i)
                norms = math.hypot(dx, dy) * math.hypot(ex, ey)
                if norms and dx * ex + dy * ey < 0.25 * norms:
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


def check_ordinary_page(snapshot: dict, tree: dict, page: str):
    """Inspect the rendered Clock or Apps page for remnants of the retired character UI."""
    if snapshot["page"] != page:
        raise RuntimeError(f"expected {page}, saw {snapshot['page']}")
    if (snapshot["character_visible"] is not False or snapshot["family_gathering"] is not False
            or snapshot["family_sprites"] != []):
        raise RuntimeError(f"{page} is showing a character or household cast")

    elements = tree["elements"]
    types = {el.get("type") for el in elements}
    labels = {el.get("label", "") for el in elements}
    if page == "home" and not types.intersection(
        {"QuackMinimalClock", "QuackAnalogClock", "QuackFlipClock"}
    ):
        raise RuntimeError("Clock face missing from the visible tree")
    if page == "apps" and not any(el.get("label") == "Sounds" and el.get("role") == "Button" for el in elements):
        raise RuntimeError("Apps grid missing from the visible tree")

    retired = {"QuackFamilyStage", "FamilyMember", "QuackCharacterLibrary"}
    if page == "home":
        retired.add("QuackCornerButton")  # The old Clock character switch had no accessible label.
    if (retired.intersection(types) or labels.intersection({"Characters", "Show Character", "Makers", "Library & Group"})
            or any(label.startswith("stage-sprite:") for label in labels)):
        raise RuntimeError(f"{page} contains a visible character, switcher or library control")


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
whisper_wake=0
if grep -q 'libonnxruntime\.so' "/proc/$pid/maps" 2>/dev/null; then
    whisper_wake=1
fi
echo "WHISPER_WAKE=$whisper_wake"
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
    whisper_wake_ort = False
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
            elif line.startswith("WHISPER_WAKE="):
                whisper_wake_ort = line.split("=", 1)[1].strip() == "1"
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
        "whisper_wake_ort": whisper_wake_ort,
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
UNIT01_RSS_LIMIT_MIB = 120  # v1 roadmap and auto-portrait hardware gate (microWakeWord-only).
# In-process WhisperWake INT8 ONNX wake engine adds resident ORT + 12 MB encoder weights
# (`libonnxruntime.so`) on 2 GiB ThinkSmart View RAM; only applies when `/proc/$pid/maps`
# proves `libonnxruntime.so` is loaded in `quack`.
UNIT01_RSS_LIMIT_WHISPER_WAKE_MIB = 260


def audit_unit01_hw_health(
    pre: dict,
    post: dict,
    journal: list[dict],
    timings: dict,
    require_home: bool = True,
) -> list[str]:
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
        rss_limit = (
            UNIT01_RSS_LIMIT_WHISPER_WAKE_MIB
            if snapshot.get("whisper_wake_ort") is True
            else UNIT01_RSS_LIMIT_MIB
        )
        if rss_mib >= rss_limit:
            issues.append(f"{label} VmRSS={rss_mib:.1f} MiB (requires < {rss_limit} MiB)")
        if snapshot["zombies"]:
            issues.append(f"{label} detected {snapshot['zombies']} zombie processes")

    timing_budgets = [
        ("max_frame_cpu_ms", 16.6),
        ("rotation_to_portrait_ms", 250.0),
        ("rotation_to_landscape_ms", 250.0),
    ]
    if require_home:
        timing_budgets.insert(1, ("home_open_ms", 600.0))
    for name, limit in timing_budgets:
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


_FFMPEG_LIBX264_CACHE: dict[str, bool] = {}


def _default_ffmpeg_bin() -> str:
    return shutil.which("ffmpeg") or "/usr/bin/ffmpeg"


def _ffmpeg_has_libx264(ffmpeg_bin: str) -> bool:
    cached = _FFMPEG_LIBX264_CACHE.get(ffmpeg_bin)
    if cached is not None:
        return cached
    if not shutil.which(ffmpeg_bin):
        result = False
    else:
        probe = subprocess.run(
            [ffmpeg_bin, "-hide_banner", "-encoders"],
            capture_output=True,
            text=True,
            timeout=5,
        )
        result = probe.returncode == 0 and "libx264" in probe.stdout
    _FFMPEG_LIBX264_CACHE[ffmpeg_bin] = result
    return result


def _pipe_rgb24_frames(cmd: list[str], frames: list[Image.Image], width: int, height: int, tool_label: str, dest: Path):
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    assert proc.stdin is not None
    try:
        for frame in frames:
            rgb = frame if frame.mode == "RGB" else frame.convert("RGB")
            if rgb.size != (width, height):
                rgb = rgb.resize((width, height), Image.Resampling.LANCZOS)
            proc.stdin.write(rgb.tobytes())
        proc.stdin.close()
    except BrokenPipeError:
        pass
    stderr_bytes = proc.stderr.read() if proc.stderr else b""
    rc = proc.wait(timeout=60)
    if rc != 0:
        err = stderr_bytes.decode("utf-8", errors="replace")
        raise RuntimeError(f"{tool_label} failed ({rc}) encoding {dest}: {err[-500:]}")


def _encode_png_frames_to_mp4(frames: list[Image.Image], dest: Path, ffmpeg_bin: str, framerate: int = 12):
    if not frames:
        raise ValueError(f"cannot encode empty frame list to {dest}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    w, h = frames[0].size
    if _ffmpeg_has_libx264(ffmpeg_bin):
        cmd = [
            ffmpeg_bin,
            "-y",
            "-f", "rawvideo",
            "-pix_fmt", "rgb24",
            "-s", f"{w}x{h}",
            "-framerate", str(framerate),
            "-i", "-",
            "-c:v", "libx264",
            "-preset", "ultrafast",
            "-crf", "23",
            "-pix_fmt", "yuv420p",
            "-movflags", "+faststart",
            str(dest),
        ]
        _pipe_rgb24_frames(cmd, frames, w, h, "ffmpeg", dest)
        return

    if not shutil.which("gst-launch-1.0"):
        raise RuntimeError(f"Neither {ffmpeg_bin} (with libx264) nor gst-launch-1.0 is available to encode {dest}")

    cmd = [
        "gst-launch-1.0", "-q",
        "fdsrc",
        "!", "rawvideoparse", "format=rgb", f"width={w}", f"height={h}", f"framerate={framerate}/1",
        "!", "videoconvert",
        "!", "video/x-raw,format=I420",
        "!", "x264enc", "tune=zerolatency", "speed-preset=ultrafast",
        "!", "h264parse",
        "!", "mp4mux", "faststart=true",
        "!", "filesink", f"location={dest}",
    ]
    _pipe_rgb24_frames(cmd, frames, w, h, "gst-launch-1.0", dest)


def encode_motion_proof_mp4(
    out_dir: Path,
    clips: list[dict],
    audible: bool = False,
    ffmpeg_bin: str | None = None,
    encode_individual_clips: bool = True,
) -> dict:
    """Encode individual clip MP4s and stitched motion-proof.mp4 with HUD overlays."""
    ffmpeg_bin = ffmpeg_bin or _default_ffmpeg_bin()
    if encode_individual_clips:
        clips_dir = out_dir / "clips"
        clips_dir.mkdir(parents=True, exist_ok=True)
    else:
        clips_dir = out_dir / "clips"

    # Pre-warm encoder probe before spawning worker threads.
    _ffmpeg_has_libx264(ffmpeg_bin)

    def _process_clip(clip: dict):
        raw_frames = clip.get("frames_png_base64") or []
        if not raw_frames:
            return None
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

        record = None
        if encode_individual_clips:
            clip_path = clips_dir / f"{clip_id}.mp4"
            _encode_png_frames_to_mp4(rendered, clip_path, ffmpeg_bin=ffmpeg_bin, framerate=clip_fps)
            record = {
                "id": clip_id,
                "title": title,
                "path": str(clip_path),
                "frames": len(rendered),
                "fps": clip_fps,
            }
        return rendered, record

    stitched_frames: list[Image.Image] = []
    clip_records = []
    if clips:
        workers = min(4, max(1, len(clips)))
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as executor:
            for item in executor.map(_process_clip, clips):
                if item is None:
                    continue
                rendered, record = item
                if record is not None:
                    clip_records.append(record)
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


def _h264_hls_cache_key(
    width: int,
    height: int,
    fps: int,
    segment_count: int,
    seg_prefix: str,
    has_raw: bool,
) -> str:
    return f"h264-v1-{width}x{height}-{fps}fps-{segment_count}s-{seg_prefix}-raw{int(has_raw)}"


def _build_h264_hls_fixture_direct(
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
    hls_dir.mkdir(parents=True, exist_ok=True)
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
        raw_path.parent.mkdir(parents=True, exist_ok=True)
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
    """Return a finite SMPTE H.264 MPEG-TS HLS playlist, using a locked content-keyed cache."""
    cache_dir = Path(
        os.environ.get("QUACK_E2E_FIXTURE_CACHE")
        or (Path.home() / ".cache" / "quack-e2e-fixtures")
    ).expanduser()
    cache_key = _h264_hls_cache_key(width, height, fps, segment_count, seg_prefix, raw_path is not None)
    entry_dir = cache_dir / cache_key
    lock_path = cache_dir.parent / f"{cache_dir.name}.lock"

    def _is_cache_hit() -> bool:
        cached_playlist = entry_dir / playlist_name
        cached_mp4 = entry_dir / f"{seg_prefix}.mp4"
        cached_ts = sorted(entry_dir.glob(f"{seg_prefix}-*.ts"))
        cached_raw = entry_dir / "raw.h264"
        return (
            cached_playlist.is_file()
            and cached_mp4.is_file()
            and len(cached_ts) == segment_count
            and all(seg.stat().st_size > 0 for seg in cached_ts)
            and (raw_path is None or (cached_raw.is_file() and cached_raw.stat().st_size > 0))
        )

    def _copy_from_cache() -> Path:
        hls_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(entry_dir / playlist_name, hls_dir / playlist_name)
        shutil.copy2(entry_dir / f"{seg_prefix}.mp4", hls_dir / f"{seg_prefix}.mp4")
        for seg in sorted(entry_dir.glob(f"{seg_prefix}-*.ts")):
            shutil.copy2(seg, hls_dir / seg.name)
        if raw_path is not None:
            raw_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(entry_dir / "raw.h264", raw_path)
        return hls_dir / playlist_name

    try:
        cache_dir.mkdir(parents=True, exist_ok=True)
        with open(lock_path, "a+") as lock_file:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
            try:
                if not _is_cache_hit():
                    stage_dir = Path(tempfile.mkdtemp(prefix=f".tmp-{cache_key}-", dir=cache_dir))
                    try:
                        stage_raw = (stage_dir / "raw.h264") if raw_path is not None else None
                        _build_h264_hls_fixture_direct(
                            stage_dir,
                            width=width,
                            height=height,
                            fps=fps,
                            segment_count=segment_count,
                            playlist_name=playlist_name,
                            seg_prefix=seg_prefix,
                            raw_path=stage_raw,
                            timeout_s=timeout_s,
                        )
                        if entry_dir.exists():
                            shutil.rmtree(entry_dir, ignore_errors=True)
                        os.replace(stage_dir, entry_dir)
                    except Exception:
                        shutil.rmtree(stage_dir, ignore_errors=True)
                        raise
                return _copy_from_cache()
            finally:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
    except OSError:
        return _build_h264_hls_fixture_direct(
            hls_dir,
            width=width,
            height=height,
            fps=fps,
            segment_count=segment_count,
            playlist_name=playlist_name,
            seg_prefix=seg_prefix,
            raw_path=raw_path,
            timeout_s=timeout_s,
        )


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


SHARD_GROUPS: tuple[str, ...] = (
    "shell-clock",
    "home-media",
    "voice-photos-companion",
    "presence-swipe",
)

SHARED_WORKFLOW_NAMES: frozenset[str] = frozenset({
    "00-silence-guard",
    "00-qa-pre-release-restoration",
    "00-qa-lease-settings-restored",
    "10-unit01-hw-telemetry",
    "08-gate5-cameras-wall-unit01",
})


def parse_shard_spec(spec: str) -> tuple[int, int]:
    """Parse `--shard K/N` where 1 <= K <= N <= len(SHARD_GROUPS)."""
    match = re.fullmatch(r"\s*(\d+)\s*/\s*(\d+)\s*", spec)
    if not match:
        raise ValueError(f"invalid --shard spec {spec!r}; expected K/N (e.g. 1/4)")
    idx, total = int(match.group(1)), int(match.group(2))
    if total < 1 or total > len(SHARD_GROUPS) or idx < 1 or idx > total:
        raise ValueError(
            f"invalid --shard {idx}/{total}; expected 1 <= K <= N <= {len(SHARD_GROUPS)}"
        )
    return idx, total


def groups_for_shard(shard_idx: int, shard_total: int) -> tuple[str, ...]:
    """Deterministically map shard (K, N) onto SHARD_GROUPS."""
    if shard_total < 1 or shard_total > len(SHARD_GROUPS) or shard_idx < 1 or shard_idx > shard_total:
        raise ValueError(f"invalid shard {shard_idx}/{shard_total}")
    return tuple(group for i, group in enumerate(SHARD_GROUPS) if (i % shard_total) + 1 == shard_idx)


def expected_clips_for_groups(
    groups: tuple[str, ...],
    *,
    unit01: bool,
    home_skipped: bool,
    profile: str = "full",
) -> set[str]:
    """Return required recorded clip IDs for the active workflow groups/profile."""
    if unit01 and profile == "hw-smoke":
        expected = {"01-control-tray-swipe", "05-portrait-flip"}
        if not home_skipped:
            expected.add("02-home-readonly-stability")
        return expected

    expected_home_clip = "02-home-readonly-stability" if unit01 else "02-home-switch-noblink"
    if unit01:
        expected = {
            "01-control-tray-swipe",
            "03-sounds-dice-swap",
            "05-portrait-flip",
            "07-play-canvas-interactive",
        }
        if not home_skipped:
            expected.add(expected_home_clip)
        return expected

    group_set = set(groups)
    expected: set[str] = set()
    if "shell-clock" in group_set:
        expected.add("01-control-tray-swipe")
    if "home-media" in group_set:
        expected.update({"03-sounds-dice-swap", "04-airplay-live-video"})
        if not home_skipped:
            expected.add(expected_home_clip)
    if "voice-photos-companion" in group_set:
        expected.update({"05-portrait-flip", "06-screensaver-transitions", "07-play-canvas-interactive"})
    return expected


def _link_or_copy(src: Path, dst: Path):
    if dst.exists():
        return
    dst.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


def merge_shard_outputs(
    shard_dirs: list[Path],
    out_dir: Path,
    audible: bool = False,
    ffmpeg_bin: str | None = None,
) -> dict:
    """Merge completed simulator shard directories into one unified report, contact sheet, and motion proof."""
    ffmpeg_bin = ffmpeg_bin or _default_ffmpeg_bin()
    if not shard_dirs:
        raise ValueError("at least one shard directory is required")
    out_dir.mkdir(parents=True, exist_ok=True)

    loaded: list[tuple[int, int, Path, dict]] = []
    for pos, sdir in enumerate(shard_dirs):
        report_path = sdir / "report.json"
        if not report_path.is_file():
            raise FileNotFoundError(f"shard directory missing report.json: {sdir}")
        data = json.loads(report_path.read_text(encoding="utf-8"))
        shard_meta = data.get("shard") or {}
        shard_idx = int(shard_meta.get("index", pos + 1))
        loaded.append((shard_idx, pos, sdir, data))
    loaded.sort(key=lambda item: (item[0], item[1]))

    merged_captures: list[dict] = []
    merged_workflows: list[dict] = []
    shared_seen: dict[str, int] = {}
    status_rank = {"skipped": 1, "passed": 2, "failed": 3}
    merged_failures: list[str] = []
    merged_feature_journeys: list[dict] = []
    merged_clips: list[dict] = []
    merged_timings: dict = {"max_ui_tick_ms": 0.0}
    merged_reaction: dict = {}

    for _, _, sdir, data in loaded:
        for item in sdir.iterdir():
            if not item.is_file() or item.name == "workflow-contact-sheet.png":
                continue
            if item.suffix.lower() in (".png", ".wav"):
                _link_or_copy(item, out_dir / item.name)

        for cap in data.get("captures") or []:
            merged_captures.append(cap)
            cap_file = cap.get("file")
            if cap_file and (sdir / cap_file).is_file():
                _link_or_copy(sdir / cap_file, out_dir / cap_file)

        for wf in data.get("workflows") or []:
            wf_name = str(wf.get("workflow", ""))
            if wf_name in SHARED_WORKFLOW_NAMES:
                if wf_name not in shared_seen:
                    shared_seen[wf_name] = len(merged_workflows)
                    merged_workflows.append(dict(wf))
                else:
                    existing = merged_workflows[shared_seen[wf_name]]
                    new_rank = status_rank.get(wf.get("status"), 0)
                    old_rank = status_rank.get(existing.get("status"), 0)
                    if new_rank > old_rank:
                        merged_workflows[shared_seen[wf_name]] = dict(wf)
                    elif new_rank == old_rank == 3 and wf.get("detail") and wf["detail"] != existing.get("detail"):
                        existing["detail"] = f"{existing.get('detail', '')} | {wf['detail']}"
            else:
                merged_workflows.append(dict(wf))

        merged_failures.extend(data.get("failures") or [])
        merged_feature_journeys.extend(data.get("feature_journeys") or [])

        t = data.get("timings") or {}
        tick = float(t.get("max_ui_tick_ms", 0.0) or 0.0)
        if tick > merged_timings["max_ui_tick_ms"]:
            merged_timings["max_ui_tick_ms"] = tick
        if isinstance(t.get("reaction_ms"), dict):
            merged_reaction.update(t["reaction_ms"])
        for key, val in t.items():
            if key not in ("max_ui_tick_ms", "reaction_ms"):
                merged_timings[key] = val

        clips_json = sdir / "clips-frames.json"
        if clips_json.is_file():
            shard_clips = json.loads(clips_json.read_text(encoding="utf-8"))
            if isinstance(shard_clips, list):
                merged_clips.extend(shard_clips)

    if merged_reaction:
        merged_timings["reaction_ms"] = merged_reaction

    home_skipped = any(bool(data.get("home_skipped")) for _, _, _, data in loaded)
    expected_clips = expected_clips_for_groups(
        SHARD_GROUPS, unit01=False, home_skipped=home_skipped, profile="full"
    )
    present_clips = {clip.get("id") for clip in merged_clips}
    missing_clips = sorted(expected_clips - present_clips)
    if missing_clips:
        merged_failures.append(f"[motion-proof] missing required recorded clips: {', '.join(missing_clips)}")

    merged_audible = audible or any(bool(data.get("audible")) for _, _, _, data in loaded)
    merged_dispatch = str(loaded[0][3].get("dispatch") or "slint")
    sheet = build_contact_sheet(out_dir, merged_captures)
    motion_info = {"motion_video": None, "clips": []}
    encoder_available = bool(_ffmpeg_has_libx264(ffmpeg_bin) or shutil.which("gst-launch-1.0"))
    if not encoder_available:
        merged_failures.append("[motion-proof] neither ffmpeg nor gst-launch-1.0 is available")
    elif merged_clips:
        try:
            motion_info = encode_motion_proof_mp4(
                out_dir, merged_clips, audible=merged_audible, ffmpeg_bin=ffmpeg_bin
            )
            if not motion_info.get("motion_video") or not Path(motion_info["motion_video"]).is_file():
                merged_failures.append("[motion-proof] encoder did not produce stitched motion-proof.mp4")
            produced = {str(c.get("id", "")) for c in motion_info.get("clips", [])}
            for clip_id in expected_clips:
                if clip_id not in produced:
                    merged_failures.append(f"[motion-proof] missing encoded clip for {clip_id}")
        except Exception as exc:
            merged_failures.append(f"[motion-proof] encoding failed: {type(exc).__name__}: {exc}")

    report = {
        "ok": len(merged_failures) == 0,
        "dispatch": merged_dispatch,
        "audible": merged_audible,
        "unit01": False,
        "profile": "full",
        "shards": len(loaded),
        "contact_sheet": str(sheet),
        "motion_video": motion_info["motion_video"],
        "clips": motion_info["clips"],
        "timings": merged_timings,
        "hw_audit": None,
        "feature_journeys": merged_feature_journeys,
        "workflows": merged_workflows,
        "captures": merged_captures,
        "failures": merged_failures,
    }
    (out_dir / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def run_workflows(
    client: McpClient,
    out_dir: Path,
    dispatch: str,
    audible: bool,
    unit01: bool = False,
    ipc_dir: Path | None = None,
    ssh_ctx: tuple[list[str], str] | None = None,
    presence_fixture: bool = False,
    feature_seeds: tuple[int, ...] = DEFAULT_FEATURE_SEEDS,
    feature_negative_control: bool = False,
    expect_no_ha: bool = False,
    profile: str = "full",
    shard: tuple[int, int] | None = None,
) -> dict:
    """Run all 12 Quack app workflows and Gates 1-5 at 0 dB default silence."""
    if profile not in ("full", "hw-smoke"):
        raise ValueError(f"Unsupported profile {profile!r}")
    if profile == "hw-smoke" and not unit01:
        raise ValueError("--profile hw-smoke requires --unit01")
    if shard is not None:
        if unit01:
            raise ValueError("--shard is supported only for the simulator")
        shard_idx, shard_total = shard
        active_groups = groups_for_shard(shard_idx, shard_total)
    else:
        shard_idx, shard_total = 1, 1
        active_groups = SHARD_GROUPS
    if presence_fixture and (unit01 or audible):
        raise ValueError("Presence arrival requires the silent simulator")
    if unit01 and dispatch != "evdev":
        raise ValueError("Unit 01 E2E requires kernel evdev touch dispatch")
    out_dir.mkdir(parents=True, exist_ok=True)
    ipc_root = ipc_dir or Path(os.environ.get("QUACK_SIM_IPC_DIR", "/tmp/quack-sim-ipc"))
    captures = []
    workflow_results = []
    failures = []
    recorded_clips = []
    feature_journeys = []
    timings = {"max_ui_tick_ms": 0.0}
    home_skipped = False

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
                "clock-and-tray", "home", "sounds", "airplay-video",
                "youtube", "timers", "cameras", "voice-and-portrait", "screensaver-and-setup",
                "unit01-frame-cpu",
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
            client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000)
            client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", timeout_ms=3000)

    def tap_grid_tile(label: str, page: str):
        tree = client.call("qa.ui_tree")
        matches = [
            element for element in tree["elements"]
            if element.get("label") == label and element.get("role") == "Button"
        ]
        tile = max(matches, key=lambda el: el.get("z_index", -1), default=None)
        if tile is None:
            raise RuntimeError(f"Apps grid has no visible {label} button")
        started = time.monotonic()
        client.call("qa.act", action="tap", dispatch=dispatch, ref=tile["ref"], settle_ms=0)
        opened = client.call("qa.wait_for", page=page, timeout_ms=3000)
        return opened["snapshot"], started

    def open_apps_from_clock():
        snap = client.call("qa.snapshot")
        els = client.call("qa.ui_tree")["elements"]
        if not any(e.get("role") == "Button" and e.get("label") == "Apps" for e in els):
            client.call("qa.act", action="tap", dispatch=dispatch,
                        x=snap["viewport_width"] // 2, y=snap["viewport_height"] // 2, settle_ms=240)
        client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=320)
        return client.call("qa.wait_for", page="apps", settled=True, timeout_ms=3000)["snapshot"]

    def launch_from_grid(label: str, page: str):
        reset_clock()
        open_apps_from_clock()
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

    def check_control_grid(snap, orientation):
        elements = client.call("qa.ui_tree")["elements"]
        buttons = {el["label"]: el["bounds"] for el in elements if el.get("role") == "Button"}
        sliders = {el["label"]: el["bounds"] for el in elements if el.get("role") == "Slider"}
        keys = ["Settings", "Mic", "Focus", "Brightness", "Updates",
                "Decrease brightness", "Increase brightness"]
        levels = ["Volume", "Brightness", "Alarm volume"]
        aligned = all(key in buttons for key in keys) and all(key in sliders for key in levels)
        if aligned:
            settings, mic, focus, auto, updates, minus, plus = (buttons[key] for key in keys)
            volume, brightness, alarm = (sliders[key] for key in levels)
            aligned = (
                settings[1] + settings[3] <= mic[1] and abs(mic[1] - focus[1]) <= 2.0
                and updates[1] + updates[3] <= mic[1] and mic[0] + mic[2] < focus[0]
                and mic[1] + mic[3] <= auto[1] and auto[1] + auto[3] <= brightness[1]
                and minus[0] + minus[2] <= brightness[0] and brightness[0] + brightness[2] <= plus[0]
                and brightness[1] + brightness[3] <= min(volume[1], alarm[1])
                and (volume[1] + volume[3] <= alarm[1] if orientation == "portrait"
                     else abs(volume[1] - alarm[1]) <= 2 and volume[0] + volume[2] < alarm[0])
            )
        check(f"01-control-grid-{orientation}", aligned, f"buttons={buttons} sliders={sliders}")

    def check_app_inventory(tree, orientation):
        buttons = {el.get("label") for el in tree["elements"] if el.get("role") == "Button"}
        expected_apps = {"Sounds", "YouTube", "Music", "Games", "Weather", "Photos", "Settings"}
        hidden_apps = {"AirPlay", "Characters"}
        check(f"02-app-inventory-{orientation}",
              expected_apps <= buttons and not (hidden_apps & buttons),
              f"buttons={sorted(label for label in buttons if label)}")

    def tap_clock_timer_card(label: str):
        client.call("qa.wait_for", page="home", settled=True, timeout_ms=3000)
        cards = client.call("qa.ui_tree")["elements"]
        if not any(el.get("role") == "Button" and el.get("label") == "Open Timers" for el in cards):
            snap = client.call("qa.snapshot")
            client.call("qa.act", action="tap", dispatch=dispatch, x=snap["viewport_width"] // 2,
                        y=snap["viewport_height"] // 2, settle_ms=320)
            client.call("qa.wait_for", page="home", settled=True, timeout_ms=3000)
            cards = client.call("qa.ui_tree")["elements"]
        # The soonest running timer owns the status row and shows a count for the rest.
        if client.call("qa.snapshot")["timer_count"] == 1 and not any(
            el.get("role") == "Text" and el.get("label") == label for el in cards
        ):
            raise RuntimeError("missing timer label on the Clock")
        client.call("qa.act", action="tap", dispatch=dispatch, label="Open Timers", settle_ms=300)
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

    def _ensure_clean_group_start():
        client.call("display.orientation_set", mode="landscape")
        client.call("focus.set", mode="off")
        client.call("qa.wait_for", portrait=False, focus_mode="off", timeout_ms=4000)
        reset_clock()

    def _run_home_workflow():
        nonlocal home_skipped
        # ---- 4. Gate 3: Home App UX Invariants (2-Line, Zero-Blink, Stable Order, Sheet) ---
        home_skipped = False
        with collect_workflow("home"):
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            pre_home_snap = client.call("qa.snapshot")
            if unit01 and expect_no_ha and pre_home_snap.get("ha_configured") is False:
                reset_clock()
                open_apps_from_clock()
                apps_labels = {
                    el.get("label")
                    for el in client.call("qa.ui_tree")["elements"]
                    if el.get("role") == "Button"
                }
                check("04-home-hidden-when-unconfigured", "Home" not in apps_labels, f"buttons={sorted(l for l in apps_labels if l)}")
                skip("04-gate3-home-open", "HA unconfigured on bench canary (--expect-no-ha)")
                home_skipped = True
                reset_clock()
            else:
                tiles, home_tree = open_home_grid(
                    client, launch_from_grid, grab, check, timings, unit01=unit01,
                )

                def open_home_room(room_name: str):
                    els = client.call("qa.ui_tree").get("elements", [])
                    room_btn = next(
                        (el for el in els if el.get("role") == "Button" and el.get("label") == room_name),
                        None,
                    )
                    if room_btn is None:
                        rooms_toggle = next(
                            (el for el in els if el.get("role") == "Button" and el.get("label") == "Rooms"),
                            None,
                        )
                        if rooms_toggle is not None:
                            client.call("qa.act", action="tap", dispatch=dispatch, ref=rooms_toggle["ref"], settle_ms=220)
                        room_btn = next(
                            (el for el in client.call("qa.ui_tree")["elements"]
                             if el.get("role") == "Button" and el.get("label") == room_name),
                            None,
                        )
                    if room_btn is None:
                        raise RuntimeError(f"no visible room button for {room_name!r}")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=room_btn["ref"], settle_ms=260)

                def tap_home_badge(tree, tile):
                    button = next((el for el in tree.get("elements", [])
                                   if tile and el.get("role") == "Button" and el.get("label") == tile["name"]), None)
                    if button:
                        bx, by, bw, _ = button["bounds"]
                        client.call("qa.act", action="tap", dispatch=dispatch,
                                    x=round(bx + bw - 44), y=round(by + 48), settle_ms=320)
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
                    order_same = same_tile_order(tiles, after_tiles)
                    states_after = {t["id"]: t.get("on") for t in after_tiles if isinstance(t.get("on"), bool)}
                    check(
                        "04-gate3-home-readonly-stability",
                        int(film_home.get("frame_count", 0)) >= 2
                        and bool(tiles)
                        and states_after == states_before
                        and film_home.get("home_blink_count") == 0
                        and float(film_home["max_ui_tick_ms"]) < 16.6
                        and order_same,
                        f"frames={film_home['frame_count']} state/order stable={states_after == states_before and order_same} "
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
                    order_same = same_tile_order(tiles, after_toggle_snap.get("home_tiles") or [])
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
                        and order_same,
                        f"frames={film_home['frame_count']} state_changed={state_changed} "
                        f"blink={film_home.get('home_blink_count')} tick={film_home['max_ui_tick_ms']}ms "
                        f"order_same={order_same}",
                    )

                # Verify Room tab stability & Scene/Climate/Light control in Simulator.
                if not unit01:
                    selected_room = "Kitchen"
                    open_home_room(selected_room)
                    kitchen_tree = client.call("qa.ui_tree")
                    room_el = next((el for el in kitchen_tree.get("elements", [])
                                    if el.get("label") == "Rooms" and el.get("role") == "Button"), None)
                    if room_el:
                        rx, ry, rw, rh = room_el["bounds"]
                        name_visible = any(
                            el.get("label") == selected_room and el.get("role") == "Text"
                            and rx <= el["center"][0] <= rx + rw and ry <= el["center"][1] <= ry + rh
                            for el in kitchen_tree["elements"]
                        )
                        before = client.call("qa.snapshot")
                        room_tiles = before.get("home_tiles", [])
                        switch = next((t for t in room_tiles if t.get("kind") == "switch"), None)
                        if switch:
                            tap_home_badge(kitchen_tree, switch)
                        after = client.call("qa.snapshot")
                        after_tiles = after.get("home_tiles", [])
                        changed = any(switch and t["id"] == switch["id"] and t["on"] != switch["on"] for t in after_tiles)
                        order_same = [t["id"] for t in after_tiles] == [t["id"] for t in room_tiles]
                        check("04-gate3-room-tab-order",
                              name_visible and room_el.get("checked") is True
                              and before.get("home_room") == after.get("home_room") == selected_room
                              and changed and order_same,
                              f"room={before.get('home_room')} visible={name_visible} tiles={len(room_tiles)} "
                              f"changed={changed} order_same={order_same}")
                    else:
                        check("04-gate3-room-tab-order", False, "Kitchen room tab has no visible touch target")

                    climate_ready = "home_sheet_open" in client.call("qa.snapshot")
                    if climate_ready:
                        for orientation in ("landscape", "portrait"):
                            portrait = orientation == "portrait"
                            client.call("display.orientation_set", mode=orientation)
                            client.call("qa.wait_for", portrait=portrait, settled=True, timeout_ms=4000)
                            open_home_room("Kitchen")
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
                            open_home_room("Living Room")
                            tree = client.call("qa.ui_tree")
                            if not portrait:
                                lr_tiles = client.call("qa.snapshot").get("home_tiles") or []
                                long_tile = next((t for t in lr_tiles if "Living Room Ceiling Chandelier" in t.get("name", "")), None)
                                long_el = next((el for el in tree.get("elements", [])
                                                if el.get("role") == "Text"
                                                and el.get("label") == "Living Room Ceiling Chandelier"), None)
                                bounds_ok = long_el is not None and long_el["bounds"][3] >= 44
                                check(
                                    "04-gate3-home-2line-names",
                                    long_tile is not None and bounds_ok,
                                    f"found={long_tile is not None} bounds={long_el.get('bounds') if long_el else None}",
                                )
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
                                                points=[[400, 380], [400, 620]],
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

                    # Long-press directly on a device tile's trailing icon badge opens its detail sheet
                    # without toggling power, and left-to-right edge-swipe dismisses the sheet 1 level back.
                    open_home_room("Kitchen")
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
                        bx, by, bw, _ = lp_tile["bounds"]
                        client.call(
                            "qa.act",
                            action="long_press",
                            dispatch=dispatch,
                            x=round(bx + bw - 44),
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

                    # The whole tile above the dimmer now opens details. Probe the
                    # trailing edge immediately above the slider's touch target.
                    targets = client.call("qa.ui_tree")["elements"]
                    slider = next((el for el in targets if el.get("role") == "Slider"
                                   and el.get("label") == "Kitchen Island"), None)
                    detail_opened = False
                    before = client.call("home.get", entity_id=lp_entity_id)["entity"]
                    if slider is not None:
                        sx, sy, sw, sh = slider["bounds"]
                        client.call(
                            "qa.act",
                            action="tap",
                            dispatch=dispatch,
                            x=round(sx + sw - 22),
                            y=round(sy - 8),
                            settle_ms=300,
                        )
                        detail = client.call("qa.snapshot")
                        detail_opened = (
                            sh >= 64
                            and detail.get("home_sheet_open") is True
                            and detail.get("home_sheet_entity_id") == lp_entity_id
                            and client.call("home.get", entity_id=lp_entity_id)["entity"] == before
                        )
                        if detail.get("home_sheet_open"):
                            client.call(
                                "qa.act",
                                action="swipe",
                                dispatch=dispatch,
                                points=[[30, 400], [230, 400]],
                                duration_ms=200,
                                settle_ms=240,
                            )
                            client.call("qa.wait_for", home_sheet_open=False, timeout_ms=3000)
                    check("04-gate3-dimmer-chevron-no-steal", detail_opened,
                          f"slider={slider and slider['bounds']} opened_without_changing_light={detail_opened}")

                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=260)

    def _run_unit01_kms_and_cpu():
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
                for start_x, end_x in ((160, 520), (520, 160), (160, 520)):
                    client.call("qa.act", action="drag", dispatch=dispatch,
                                points=[[start_x, 305], [end_x, 305]], duration_ms=760, settle_ms=100)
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

    def _run_hw_smoke_tour():
        nonlocal test_sound_active
        # 1. Warm idle Clock + verify real evdev Clock -> Apps -> Settings -> edge-swipe back
        with collect_workflow("launcher-and-settings"):
            grab("01-idle-clock", annotate=False, expect_non_black=0.002)
            verify_touch_entry("02-dock-apps-entry", "Clock → Apps", open_apps_from_clock, "apps", "apps")
            tap_grid_tile("Settings", "quack-settings")
            client.call("qa.act", action="swipe", dispatch=dispatch,
                        points=[[32, 400], [240, 400]], duration_ms=260, settle_ms=320)
            back_snap = client.call("qa.wait_for", page="apps", timeout_ms=3000)["snapshot"]
            check("01-shell-landscape-back-to-source",
                  back_snap["page"] == "apps" and not back_snap["control_open"],
                  f"page={back_snap['page']} tray={back_snap['control_open']}")
            reset_clock()
            client.call("qa.wait_for", page="home", portrait=False, control_open=False, settled=True, timeout_ms=4000)
            time.sleep(0.35)

        # 2. Real evdev Control Tray swipe & smoothness check (with explicit dismissal)
        with collect_workflow("clock-and-tray"):
            film_tray = record_clip(
                "01-control-tray-swipe",
                "01 · Control Tray Pull-Down (0 dB)",
                lambda: client.call(
                    "qa.act", action="swipe", dispatch=dispatch,
                    points=[[640, 18], [640, 440]], duration_ms=960, settle_ms=260,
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
            if client.call("qa.snapshot")["control_open"]:
                client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=750, settle_ms=240)
            client.call("qa.wait_for", page="home", control_open=False, settled=True, timeout_ms=3000)

        # 3. Real Home App check (read-only HA tiles or hidden when unconfigured)
        _run_home_workflow()

        # 4. Real 0 dB Sounds AudioTap verification
        with collect_workflow("sounds"):
            client.call("qa.lease", action="renew", audible=audible, ttl_secs=360)
            client.call("qa.audio_tap", action="clear")
            launch_from_grid("Sounds", "sounds-library")
            time.sleep(0.25)
            grab("10-sounds-library", annotate=False, expect_non_black=0.01)
            client.call("sounds.play", subject="duck")
            test_sound_active = True
            client.call("qa.wait_for", sounds_fullbleed=True, sounds_image_ready=True, timeout_ms=4000)
            time.sleep(0.25)
            grab("11-sounds-duck-take1", annotate=False, expect_non_black=0.02)
            tap_stats = client.call("qa.audio_tap", action="status")
            wav_export = client.call("qa.audio_tap", action="save_wav", path="/tmp/quack-qa-duck-tap.wav", include_base64=True)
            (out_dir / "duck-output-tap.wav").write_bytes(base64.b64decode(wav_export["wav_base64"]))
            check(
                "05-gate4-sounds-silent-audiotap",
                tap_stats["nonzero_frames"] > 1000 and (audible or tap_stats["silent_gate_active"]),
                f"nonzero={tap_stats['nonzero_frames']} rms={tap_stats['rms_dbfs']:.1f}dBFS",
            )
            client.call("media.stop")
            test_sound_active = False

        # 5 & 6. Real silent voice turn + portrait orientation flip & evdev touch
        with collect_workflow("voice-and-portrait"):
            reset_clock()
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
            client.call("display.orientation_set", mode="landscape")
            client.call("qa.wait_for", portrait=False, timeout_ms=4000)
            if client.call("qa.snapshot").get("control_open"):
                client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=750, settle_ms=240)
            client.call("qa.wait_for", portrait=False, control_open=False, settled=True, timeout_ms=3000)

        # 7. Real WPE Canvas / quack-web IPC check (if present on unit01)
        with collect_workflow("play-and-canvas"):
            apps = client.call("app.list").get("apps", [])
            if "play" not in apps:
                skip("10d-play-library-loaded", "Play / WPE Canvas not present on Unit 01")
            else:
                client.call("app.open", app="play")
                play_snap = client.call("qa.wait_for", page="play", timeout_ms=3500)["snapshot"]
                deadline = time.monotonic() + 3.0
                while int(play_snap.get("play_cards_count", 0)) < 3 and time.monotonic() < deadline:
                    time.sleep(0.1)
                    play_snap = client.call("qa.snapshot")
                if int(play_snap.get("play_cards_count", 0)) < 3:
                    skip("10d-play-library-loaded", f"Play library unavailable on Unit 01 (cards={play_snap.get('play_cards_count')})")
                else:
                    grab("29-play-library", annotate=True, expect_non_black=0.01)
                    check(
                        "10d-play-library-loaded",
                        play_snap.get("page") == "play" and int(play_snap.get("play_cards_count", 0)) >= 3,
                        f"page={play_snap.get('page')} cards={play_snap.get('play_cards_count')}",
                    )
                    client.call("canvas.show", pack_id="builtin-guess-sound")
                    client.call("qa.wait_for", canvas_active=True, timeout_ms=4000)
                    hint_res = game_command(client, game_frame(client), "show_hint")
                    check("10d-canvas-voice-interact", bool(hint_res.get("ok", True)), f"hint={hint_res.get('ok', True)}")
                    client.call("focus.set", mode="sleep")
                    sleep_canvas = client.call(
                        "qa.wait_for",
                        focus_mode="sleep",
                        canvas_active=False,
                        canvas_wpe_active=False,
                        timeout_ms=4000,
                    )["snapshot"]
                    check(
                        "10d-canvas-sleep-suppression-and-idle-teardown",
                        sleep_canvas.get("canvas_active") is False and sleep_canvas.get("canvas_wpe_active") is False,
                        f"active={sleep_canvas.get('canvas_active')} wpe_active={sleep_canvas.get('canvas_wpe_active')}",
                    )
                    client.call("focus.set", mode="off")
                    client.call("qa.wait_for", focus_mode="off", timeout_ms=4000)
                reset_clock()

        # 8. Real KMS rotation latency & DRM/KMS/GLES frame CPU workload
        _run_unit01_kms_and_cpu()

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

        # Normalize clean starting surface: landscape Minimal Clock with Focus off.
        client.call("display.orientation_set", mode="landscape")
        client.call("focus.set", mode="off")
        client.call("settings.patch", clock_face="minimal", launcher="grid", accent="ivory")
        client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=4000)

        run_full = not (unit01 and profile == "hw-smoke")
        if not run_full:
            _run_hw_smoke_tour()

        # ---- Shard Group 1: shell-clock ----------------------------------------------------
        if run_full and "shell-clock" in active_groups:
            with collect_workflow("clock-faces"):
                run_clock_face_checks(client, dispatch, check, grab, record_clip, seed_timer=not unit01)

            with collect_workflow("shell-gestures"):
                run_shell_gesture_checks(client, dispatch, check, grab, record_clip)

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

            # ---- 1. Clock & Control Tray (including Sleep Focus pull-down regression) -------
            with collect_workflow("clock-and-tray"):
                snap, _ = grab("01-idle-clock", annotate=False, expect_non_black=0.002)
                check_ordinary_page(snap, client.call("qa.ui_tree"), "home")
                check("01-idle-clock", True, "Clock face visible with no ambient cast or switcher")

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
                p_flip_el = next((el for el in p_flip_tree if el.get("type") == "QuackFlipClock"), None)
                p_flip_centered = (
                    p_flip_el is not None
                    and abs((p_flip_el["bounds"][1] + p_flip_el["bounds"][3] / 2) - 640.0) <= 24.0
                    and p_flip_el["bounds"][1] + p_flip_el["bounds"][3] <= 1220.0
                )
                check("01-portrait-flip-clock",
                      p_flip_snap["page"] == "home" and p_flip_snap["portrait"] is True and p_flip_centered,
                      f"portrait={p_flip_snap['portrait']} flip_bounds={p_flip_el['bounds'] if p_flip_el else None}")

                client.call("display.orientation_set", mode="landscape")
                client.call("settings.patch", clock_face="minimal")
                client.call("qa.wait_for", page="home", portrait=False, settled=True, timeout_ms=4000)
                time.sleep(0.35)

                film_tray = record_clip(
                    "01-control-tray-swipe",
                    "01 · Control Tray Pull-Down (0 dB)",
                    lambda: client.call(
                        "qa.act", action="swipe", dispatch=dispatch,
                        points=[[640, 18], [640, 440]], duration_ms=960, settle_ms=260,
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
                check_control_grid(snap, "landscape")

                before_vol = snap["volume"]
                before_bri = snap["brightness"]
                def auto_button():
                    return next(el for el in client.call("qa.ui_tree")["elements"]
                                if el.get("role") == "Button" and el.get("label") == "Brightness")

                was_auto_bri = auto_button()["checked"]
                slider_tree = client.call("qa.ui_tree")["elements"]
                bri_slider = next(
                    (el for el in slider_tree if el.get("role") == "Slider" and el.get("label") == "Brightness"),
                    None,
                )
                vol_slider = next(
                    (el for el in slider_tree if el.get("role") == "Slider" and el.get("label") == "Volume"),
                    None,
                )
                if bri_slider is not None:
                    bx, by, bw, bh = bri_slider["bounds"]
                    sy = round(by + bh * 0.66)
                    client.call("qa.act", action="drag", dispatch=dispatch,
                                points=[[round(bx + bw * 0.72), sy], [round(bx + bw * 0.28), sy]],
                                duration_ms=240, settle_ms=160)
                if vol_slider is not None:
                    vx, vy, vw, vh = vol_slider["bounds"]
                    sy = round(vy + vh * 0.66)
                    client.call("qa.act", action="drag", dispatch=dispatch,
                                points=[[round(vx + vw * 0.28), sy], [round(vx + vw * 0.72), sy]],
                                duration_ms=240, settle_ms=160)
                after_sliders = client.call("qa.snapshot")
                auto = auto_button()
                if was_auto_bri and not auto["checked"]:
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=auto["ref"], settle_ms=180)
                check(
                    "01-control-sliders",
                    bri_slider is not None and vol_slider is not None
                    and not auto["checked"] and auto_button()["checked"] == was_auto_bri
                    and after_sliders["brightness"] != before_bri
                    and after_sliders["volume"] != before_vol
                    and not after_sliders["volume_shown"]
                    and (audible or after_sliders["audio_tap"]["silent_gate_active"]),
                    f"bri {before_bri}->{after_sliders['brightness']}, vol {before_vol}->{after_sliders['volume']}, hud={after_sliders['volume_shown']}",
                )

                # Cycle Focus Off -> Do Not Disturb -> Sleep -> Off and verify Sleep top-edge pull-down!
                seen_modes = []
                sleep_pulldown_ok = False
                for expected_mode in ("do_not_disturb", "sleep", "off"):
                    if not client.call("qa.snapshot")["control_open"]:
                        client.call("qa.act", action="swipe", dispatch=dispatch,
                                    points=[[640, 18], [640, 310]], duration_ms=240, settle_ms=240)
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Focus", settle_ms=240)
                    waited = client.call("qa.wait_for", focus_mode=expected_mode, timeout_ms=3000)
                    seen_modes.append(waited["snapshot"]["focus_mode"])
                    if expected_mode == "sleep":
                        if waited["snapshot"]["control_open"]:
                            client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=750, settle_ms=240)
                        client.call("qa.wait_for", night=True, page="home", control_open=False, timeout_ms=3000)
                        sleep, _ = grab("03-focus-sleep-clock", annotate=False, expect_non_black=0.002)
                        check("01-sleep-clock", sleep["night"] and sleep["character_visible"] is False
                              and sleep["family_gathering"] is False and sleep["family_sprites"] == [],
                              "Sleep Focus should show the dim Clock")
                        client.call("qa.act", action="swipe", dispatch=dispatch,
                                    points=[[640, 18], [640, 310]], duration_ms=240, settle_ms=240)
                        sleep_pulldown_ok = client.call("qa.snapshot").get("control_open") is True
                    elif expected_mode == "do_not_disturb":
                        if waited["snapshot"]["control_open"]:
                            client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=750, settle_ms=240)
                        client.call("qa.wait_for", page="home", control_open=False, dnd=True, timeout_ms=3000)
                        dnd, _ = grab("04-focus-dnd-clock", annotate=False, expect_non_black=0.002)
                        check_ordinary_page(dnd, client.call("qa.ui_tree"), "home")
                        check("01-dnd-clock", dnd["dnd"] is True, "Do Not Disturb on Clock")
                if client.call("qa.snapshot")["control_open"]:
                    client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=750, settle_ms=240)
                    client.call("qa.wait_for", page="home", control_open=False, settled=True, timeout_ms=3000)
                check("01-sleep-focus-pulldown", sleep_pulldown_ok, f"control_open_in_sleep={sleep_pulldown_ok}")
                check("01-focus-tile-cycle", seen_modes == ["do_not_disturb", "sleep", "off"], f"modes={seen_modes}")

            # ---- 2. Apps Grid, Settings & Wake Word Hygiene ---------------------------------------
            with collect_workflow("launcher-and-settings"):
                verify_touch_entry("02-dock-apps-entry", "Clock → Apps", open_apps_from_clock, "apps", "apps")
                grab("05-apps-grid", annotate=True, expect_non_black=0.01)
                apps_tree = client.call("qa.ui_tree")
                check_app_inventory(apps_tree, "landscape")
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
                client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3500)
                grab("06-settings", annotate=True, expect_non_black=0.015)
                settings_elements = client.call("qa.ui_tree")["elements"]
                settings_labels = {el.get("label") for el in settings_elements}
                groups = {"Voice", "Display", "Home", "Focus"}
                settings_buttons = {e.get("label") for e in settings_elements if e.get("role") == "Button"}
                check("02-settings-groups", groups <= settings_buttons,
                      f"missing groups={groups - settings_buttons}")

                def settings_buttons_on_screen():
                    return {e.get("label") for e in client.call("qa.ui_tree")["elements"]
                            if e.get("role") == "Button"}

                open_settings_group(client, dispatch, "Display")
                display_buttons = settings_buttons_on_screen()
                client.call("qa.act", action="tap", dispatch=dispatch, label="Back", settle_ms=200)
                hidden_character_controls = {"Characters", "Library & Group", "Makers", "Show Character"}
                check("02-settings-no-character-controls",
                      not (hidden_character_controls & settings_labels),
                      f"found={hidden_character_controls & settings_labels}")

                # Anti-gold regression guard on default ivory non-semantic screens (`brand/tokens.json`).
                anti_gold_targets = (
                    "01-idle-clock",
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

                # Bento v3 Color Palettes visual round-trip (citrus -> alabaster -> lagoon -> citrus).
                if not unit01:
                    palettes = ("citrus", "alabaster", "lagoon")
                    try:
                        baseline_shot = client.call("qa.screenshot", annotate=False, include_base64=True)
                        citrus_img = _to_rgb(base64.b64decode(baseline_shot["png_base64"]))
                        preset_results = {}
                        for palette_id in palettes:
                            client.call("settings.patch", palette=palette_id)
                            deadline = time.monotonic() + 3.0
                            while client.call("settings.get")["settings"].get("accent") != palette_id and time.monotonic() < deadline:
                                time.sleep(0.05)
                            client.call("qa.wait_for", settled=True, timeout_ms=3000)
                            time.sleep(0.22)
                            shot = client.call("qa.screenshot", annotate=False, include_base64=True)
                            png_bytes = base64.b64decode(shot["png_base64"])
                            if palette_id in ("alabaster", "lagoon"):
                                grab(f"06b-palette-{palette_id}", annotate=False, expect_non_black=0.015)
                            diff_vs_citrus = mean_abs_pixel_diff(citrus_img, png_bytes)
                            cur_pal = client.call("settings.get")["settings"].get("accent")
                            preset_results[palette_id] = {
                                "palette": cur_pal,
                                "diff": round(diff_vs_citrus, 3),
                            }
                        all_presets_ok = all(
                            preset_results[p]["palette"] == p
                            and (p == "citrus" or preset_results[p]["diff"] > 0.5)
                            for p in palettes
                        )
                    finally:
                        client.call("settings.patch", palette="citrus")
                        client.call("qa.wait_for", settled=True, timeout_ms=3000)
                    restored_pal = client.call("settings.get")["settings"].get("accent")
                    check(
                        "02-accent-presets-visual",
                        all_presets_ok and restored_pal == "citrus",
                        f"palettes={preset_results} restored={restored_pal}",
                    )

                with collect_workflow("02-restart-cancel-landscape"):
                    check_restart_cancellation(client, dispatch, grab, portrait=False)
                    check("02-restart-cancel-landscape", True, "outside tap blocked and Cancel returned to Settings")

                settings_tree = client.call("qa.ui_tree")
                check("02-settings-no-legacy-code", "482-910" not in json.dumps(settings_tree), "no legacy code in UI tree")

                open_settings_group(client, dispatch, "Focus")
                focus_buttons = settings_buttons_on_screen()
                orientation_buttons = {"Orientation", "Portrait", "Landscape", "Auto-rotate"}
                unexpected = orientation_buttons & (settings_buttons | display_buttons | focus_buttons)
                check("02-settings-no-runtime-orientation",
                      not unexpected and {"Flip", "Minimal", "Analog", "Night"} <= display_buttons
                      and {"Off", "DND", "Sleep"} <= focus_buttons,
                      f"orientation={unexpected}, display={display_buttons}, focus={focus_buttons}")
                client.call("qa.act", action="tap", dispatch=dispatch, label="Sleep", settle_ms=220)
                s_sleep = client.call("qa.wait_for", focus_mode="sleep", timeout_ms=2500)["snapshot"]
                client.call("qa.act", action="tap", dispatch=dispatch, label="Off", settle_ms=220)
                s_off = client.call("qa.wait_for", focus_mode="off", timeout_ms=2500)["snapshot"]
                check("02-settings-focus-segments", s_sleep["night"] is True and s_off["focus_mode"] == "off", "Focus segments OK")
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=260)
                assert any(e.get("label") == "Display" and e.get("role") == "Button"
                           for e in client.call("qa.ui_tree")["elements"]), "Focus swipe should return to Settings"

                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[24, 400], [220, 400]], duration_ms=220, settle_ms=260)
                back_snap = client.call("qa.wait_for", page="apps", timeout_ms=3000)["snapshot"]
                check("02-settings-edge-swipe-back", back_snap["page"] == "apps", f"page={back_snap['page']}")

            with collect_workflow("ordinary-app-routes"):
                apps = client.call("app.list")["apps"]
                check("03-native-app-routes", "apps" in apps and "clock" in apps
                      and not {"characters", "character-library", "makers"}.intersection(apps),
                      f"available apps={apps}")

            if presence_fixture:
                with collect_workflow("household-arrival"):
                    client.call("qa.lease", action="renew", audible=False, ttl_secs=360)
                    before = client.call("qa.snapshot").get("fixture_atlas_home")
                    if type(before) is not bool:
                        raise RuntimeError("simulator household fixture roster is unavailable")
                    try:
                        for app, page in (("clock", "home"), ("apps", "apps")):
                            client.call("app.open", app=app)
                            client.call("qa.wait_for", page=page, settled=True, timeout_ms=4000)
                            client.call("qa.stage_fixture", id="atlas", home=False)
                            client.call("qa.wait_for", fixture_atlas_home=False, page=page, timeout_ms=6000)
                            client.call("qa.stage_fixture", id="atlas", home=True)
                            arrived = client.call("qa.wait_for", fixture_atlas_home=True, timeout_ms=6000)["snapshot"]
                            check_ordinary_page(arrived, client.call("qa.ui_tree"), page)
                            client.call("qa.wait_for", page=page, settled=True, timeout_ms=4000)
                            label = f"03-arrival-on-{app}"
                            shown, _ = grab(label, annotate=False)
                            check_ordinary_page(shown, client.call("qa.ui_tree"), page)
                            check(label, shown["fixture_atlas_home"] is True,
                                  f"household roster updated while {app} stayed in the foreground")
                    finally:
                        client.call("qa.stage_fixture", id="atlas", home=before)
                        client.call("qa.wait_for", fixture_atlas_home=before, timeout_ms=6000)

            # Bug #32 regression: confirmed Restart Quack on disposable simulator preserves timer.set deadline.
            if not unit01:
                with collect_workflow("02-restart-timer-persists"):
                    persisted_tid = None
                    try:
                        baseline_patch = {
                            k: settings_before[k]
                            for k in ("volume", "brightness", "focus_mode", "clock_face", "accent", "launcher", "muted")
                            if settings_before and k in settings_before
                        }
                        if baseline_patch:
                            client.call("settings.patch", **baseline_patch)
                        if settings_before and "orientation_mode" in settings_before:
                            client.call("display.orientation_set", mode=settings_before["orientation_mode"])
                        created = client.call("timer.set", label="Restart Persist", duration_secs=240)["timer"]
                        persisted_tid = created["id"]
                        launch_from_grid("Settings", "quack-settings")
                        client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000)
                        settings_els = client.call("qa.ui_tree")["elements"]
                        restart_btn = next(
                            el for el in settings_els
                            if el.get("role") == "Button" and el.get("label") == "Restart Quack"
                        )
                        client.call("qa.act", action="tap", dispatch=dispatch, ref=restart_btn["ref"], settle_ms=250)
                        dialog_els = client.call("qa.ui_tree")["elements"]
                        confirm_btn = next(
                            el for el in dialog_els
                            if el.get("role") == "Button" and el.get("label") == "Restart"
                        )
                        try:
                            client.call("qa.act", action="tap", dispatch=dispatch, ref=confirm_btn["ref"],
                                        settle_ms=100, timeout=4.0)
                        except (urllib.error.URLError, OSError, TimeoutError, http.client.HTTPException, RuntimeError):
                            pass
                        deadline = time.monotonic() + 15.0
                        restarted = False
                        while time.monotonic() < deadline:
                            time.sleep(0.25)
                            try:
                                post_snap = client.call("qa.snapshot", timeout=2.0)
                            except (urllib.error.URLError, OSError, TimeoutError, http.client.HTTPException, RuntimeError):
                                continue
                            if not post_snap.get("silent_lease_active"):
                                restarted = True
                                break
                        if not restarted:
                            raise RuntimeError("disposable Restart Quack did not relaunch within 15s")
                        client.call("qa.lease", action="acquire", audible=audible, ttl_secs=360)
                        client.call("app.open", app="clock")
                        _ = client.call("qa.wait_for", page="home",
                                        timer_count=1, settled=True,
                                        timeout_ms=5000)["snapshot"]
                        home_els = client.call("qa.ui_tree")["elements"]
                        timers_after = client.call("timer.list")["timers"]
                        persisted = next(
                            (t for t in timers_after
                             if t.get("id") == persisted_tid and t.get("label") == "Restart Persist"),
                            None,
                        )
                        visible_on_home = any("Restart Persist" in (el.get("label") or "") for el in home_els)
                        grab("06b-after-restart-timer", annotate=False, expected_size=(1280, 800))
                        check(
                            "02-restart-timer-persists",
                            persisted is not None
                            and persisted.get("fires_at") == created.get("fires_at")
                            and visible_on_home,
                            f"restarted={restarted} persisted={persisted} visible_on_home={visible_on_home}",
                        )
                    finally:
                        if persisted_tid:
                            try:
                                client.call("timer.cancel", id=persisted_tid)
                            except Exception:
                                pass
                        client.call("settings.patch", clock_face="minimal", launcher="grid", accent="ivory")
                        client.call("focus.set", mode="off")
                        client.call("display.orientation_set", mode="landscape")
                        client.call("app.open", app="clock")
                        client.call("qa.wait_for", page="home", timer_count=0, settled=True, timeout_ms=4000)

        # ---- Shard Group 2: home-media -----------------------------------------------------
        if run_full and "home-media" in active_groups:
            if shard_total > 1:
                _ensure_clean_group_start()
            _run_home_workflow()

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
                    # A live filter or background job may already have opened the catalog.
                    if any(el.get("role") == "Button" and el.get("label") == "All sounds"
                           for el in client.call("qa.ui_tree")["elements"]):
                        client.call("qa.act", action="tap", dispatch=dispatch, label="All sounds", settle_ms=220)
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
                    # Center of Different in the floating action row.
                    vw, vh = sounds_tree["viewport"]
                    dx, dy = (316, 90) if vw < vh else (309, 87)
                    dice_bounds = [vw - dx - 30, vh - dy - 30, 60, 60]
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
                if not unit01:
                    client.call("qa.act", action="swipe", dispatch=dispatch,
                                points=[[32, 400], [240, 400]], duration_ms=260, settle_ms=320)
                    library = client.call("qa.snapshot")
                    check("05-sound-back-to-library",
                          library["page"] == "sounds-library" and not library["sounds_title"],
                          f"page={library['page']} title={library['sounds_title']!r}")
                    reset_clock()
                    client.call("sounds.play", subject="duck", auto_create=False)
                    test_sound_active = True
                    client.call("qa.wait_for", sounds_fullbleed=True, sounds_image_ready=True, timeout_ms=4000)
                    client.call("qa.act", action="swipe", dispatch=dispatch,
                                points=[[32, 400], [240, 400]], duration_ms=260, settle_ms=320)
                    clock = client.call("qa.snapshot")
                    check("05-sound-back-to-clock",
                          clock["page"] == "home" and not clock["sounds_title"],
                          f"page={clock['page']} title={clock['sounds_title']!r}")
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
                        h264_segment_count = 12
                        vp9_segment_count = 5
                        h264_hls = _build_h264_hls_fixture(
                            hls_dir,
                            width=1280,
                            height=720,
                            fps=fps,
                            segment_count=h264_segment_count,
                            playlist_name="h264.m3u8",
                            seg_prefix="h264",
                            raw_path=raw_path,
                        )
                        vp9_source = [
                            "videotestsrc", f"num-buffers={fps * vp9_segment_count}", "pattern=smpte", "horizontal-speed=12",
                            "!", f"video/x-raw,format=I420,width=640,height=360,framerate={fps}/1",
                        ]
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

                                    if variant == "h264-hls":
                                        def find_mirror_el(label, role="Button", els=None):
                                            if els is None:
                                                els = client.call("qa.ui_tree")["elements"]
                                            return next(
                                                (e for e in els if e.get("role") == role and e.get("label") == label),
                                                None,
                                            )

                                        def ensure_mirror_chrome(size, require_seek=False):
                                            for _ in range(3):
                                                els = client.call("qa.ui_tree")["elements"]
                                                close_btn = find_mirror_el("Stop AirPlay", "Button", els)
                                                probe = (
                                                    find_mirror_el("Pause video", "Button", els)
                                                    if require_seek
                                                    else find_mirror_el("QA iPhone", "Text", els)
                                                )
                                                if (
                                                    close_btn is not None
                                                    and close_btn.get("opacity", 1.0) >= 0.9
                                                    and probe is not None
                                                    and 0.0 <= probe["bounds"][1]
                                                    and probe["bounds"][1] + probe["bounds"][3] <= size[1]
                                                ):
                                                    return els
                                                client.call("qa.act", action="tap", dispatch=dispatch,
                                                            x=size[0] // 2, y=size[1] // 2, settle_ms=280)
                                            return client.call("qa.ui_tree")["elements"]

                                        try:
                                            for m_orient, m_portrait, m_size in (
                                                ("landscape", False, (1280, 800)),
                                                ("portrait", True, (800, 1280)),
                                            ):
                                                client.call("display.orientation_set", mode=m_orient)
                                                client.call("qa.wait_for", page="mirror", portrait=m_portrait,
                                                            settled=True, timeout_ms=4000)

                                                # Seekable HLS transport shows Play/Pause, Back/Forward 10s, and Video position.
                                                client.call("qa.mirror", action="video-state", state="1002 34 180 0 180 1")
                                                deadline_ctl = time.monotonic() + 2.5
                                                while time.monotonic() < deadline_ctl:
                                                    if find_mirror_el("Pause video", "Button") is not None:
                                                        break
                                                    time.sleep(0.08)
                                                seek_tree = ensure_mirror_chrome(m_size, require_seek=True)
                                                seek_els = (
                                                    find_mirror_el("Pause video", "Button", seek_tree),
                                                    find_mirror_el("Back 10 seconds", "Button", seek_tree),
                                                    find_mirror_el("Forward 10 seconds", "Button", seek_tree),
                                                    find_mirror_el("Video position", "Slider", seek_tree),
                                                )
                                                seek_ok = all(
                                                    el is not None
                                                    and 0.0 <= el["bounds"][1]
                                                    and el["bounds"][1] + el["bounds"][3] <= m_size[1]
                                                    for el in seek_els
                                                )
                                                grab(f"13-airplay-seekable-{m_orient}", annotate=False, expected_size=m_size)

                                                # Raw screen mirroring (`video-state = off`) hides playback/seek transport.
                                                client.call("qa.mirror", action="video-state", state="off")
                                                deadline_raw = time.monotonic() + 2.5
                                                while time.monotonic() < deadline_raw:
                                                    if find_mirror_el("Pause video", "Button") is None:
                                                        break
                                                    time.sleep(0.08)
                                                raw_tree = ensure_mirror_chrome(m_size, require_seek=False)
                                                raw_ok = (
                                                    find_mirror_el("Stop AirPlay", "Button", raw_tree) is not None
                                                    and find_mirror_el("Pause video", "Button", raw_tree) is None
                                                    and find_mirror_el("Play video", "Button", raw_tree) is None
                                                    and find_mirror_el("Back 10 seconds", "Button", raw_tree) is None
                                                    and find_mirror_el("Forward 10 seconds", "Button", raw_tree) is None
                                                    and find_mirror_el("Video position", "Slider", raw_tree) is None
                                                )
                                                check(
                                                    f"06-airplay-mirror-controls-{m_orient}",
                                                    seek_ok and raw_ok,
                                                    f"seek_ok={seek_ok} raw_ok={raw_ok} size={m_size}",
                                                )
                                        finally:
                                            try:
                                                client.call("qa.mirror", action="video-state", state="off")
                                            except Exception:
                                                pass
                                            client.call("display.orientation_set", mode="landscape")
                                            client.call("qa.wait_for", portrait=False, settled=True, timeout_ms=4000)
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
            with collect_workflow("music"):
                reset_clock()
                open_apps_from_clock()
                apps_labels = {
                    el.get("label")
                    for el in client.call("qa.ui_tree")["elements"]
                    if el.get("role") == "Button"
                }
                check("07-airplay-hidden-from-apps", "AirPlay" not in apps_labels, f"buttons={sorted(l for l in apps_labels if l)}")
                if not unit01:
                    run_music_player_checks(client, dispatch, grab, check)
                elif client.call("qa.snapshot").get("music_active"):
                    reset_clock()
                    open_now_playing(client, dispatch, 1280, artwork=True)
                    grab("14-player-live", annotate=False)
                    check("07-player-live-entry", True, "active music session opened via tray artwork")
                else:
                    skip("07-player-live-entry", "no sender supplied an active music session")

            with collect_workflow("youtube"):
                # YouTube tile is restored on Apps Launcher alongside voice/DIAL entry once
                # native libmpv2 + GPU DMA-BUF playback replaced WPE YouTube TV.
                reset_clock()
                open_apps_from_clock()
                apps_labels = {
                    el.get("label")
                    for el in client.call("qa.ui_tree")["elements"]
                    if el.get("role") == "Button"
                }
                check("07-youtube-in-apps", "YouTube" in apps_labels,
                      f"buttons={sorted(l for l in apps_labels if l)}")
                verify_touch_entry("07-youtube-touch-entry", "Apps → YouTube tile",
                                   lambda: tap_grid_tile("YouTube", "youtube"), "youtube", "youtube")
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
                    # Match the named Cancel button in its timer row, excluding alarms and Pause.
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

                    # Issue #48: Persistent Glanceable Multi-Timer Pill (1 timer, 3 timers urgent, Screensaver, Sleep hide, tap -> timers).
                    t_ids = []
                    try:
                        for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
                            client.call("display.orientation_set", mode=orientation)
                            client.call("qa.wait_for", portrait=orientation == "portrait", settled=True, timeout_ms=4000)
                            reset_clock()
                            client.call("qa.act", action="standby", standby=False)
                            zero_snap = client.call("qa.wait_for", page="home", standby=False, timer_count=0,
                                                    active_timer_glance_visible=False, settled=True, timeout_ms=3000)["snapshot"]
                            t1 = client.call("timer.set", label="Pasta", duration_secs=462)["timer"]["id"]
                            t_ids.append(t1)
                            one_clock = client.call("qa.wait_for", page="home", standby=False, timer_count=1,
                                                    settled=True, timeout_ms=3000)["snapshot"]
                            home_timer_visible = False
                            deadline_home_timer = time.monotonic() + 1.5
                            while time.monotonic() < deadline_home_timer:
                                if any(e.get("label") == "Pasta" for e in client.call("qa.ui_tree")["elements"]):
                                    home_timer_visible = True
                                    break
                                time.sleep(0.06)
                            client.call("app.open", app="apps")
                            one_sub = client.call("qa.wait_for", page="apps",
                                                  active_timer_glance_visible=True, settled=True,
                                                  timeout_ms=3000)["snapshot"]
                            sub_tree = client.call("qa.ui_tree")["elements"]
                            pill_1 = next((e for e in sub_tree if e.get("type") == "QuackTimerGlancePill"), None)
                            hdr_1 = next(
                                (
                                    e for e in sub_tree
                                    if e.get("label") == "Apps"
                                    and e.get("role") == "Text"
                                    and (e.get("id") == "AppHeader::heading" or e["bounds"][1] < 80.0)
                                ),
                                None,
                            )
                            no_hdr_overlap = (
                                pill_1 is not None and hdr_1 is not None
                                and hdr_1["bounds"][0] <= 100.0
                                and pill_1["bounds"][0] >= hdr_1["bounds"][0] + hdr_1["bounds"][2]
                            )
                            grab(f"16b-timer-glance-single-{orientation}", annotate=False, expected_size=size)

                            t2 = client.call("timer.set", label="Tea", duration_secs=180)["timer"]["id"]
                            t3 = client.call("timer.set", label="Eggs", duration_secs=45)["timer"]["id"]
                            t_ids.extend([t2, t3])
                            multi_sub = client.call("qa.wait_for", page="apps", timer_count=3,
                                                    active_timer_glance_urgent=True,
                                                    active_timer_glance_visible=True, timeout_ms=3000)["snapshot"]
                            grab(f"16c-timer-glance-multi-{orientation}", annotate=False, expected_size=size)

                            # Hidden on timers page itself and in Sleep focus.
                            if pill_1 is not None:
                                pill_now = next(
                                    (e for e in client.call("qa.ui_tree")["elements"]
                                     if e.get("type") == "QuackTimerGlancePill"),
                                    None,
                                )
                                if pill_now is not None:
                                    client.call("qa.act", action="tap", dispatch=dispatch,
                                                x=round(pill_now["center"][0]), y=round(pill_now["center"][1]),
                                                settle_ms=260)
                            on_timers = client.call("qa.wait_for", page="timers",
                                                    active_timer_glance_visible=False, timeout_ms=3000)["snapshot"]

                            client.call("app.open", app="clock")
                            client.call("focus.set", mode="sleep")
                            in_sleep = client.call("qa.wait_for", page="home", focus_mode="sleep",
                                                   active_timer_glance_visible=False, timeout_ms=3000)["snapshot"]
                            client.call("focus.set", mode="off")
                            client.call("qa.wait_for", focus_mode="off", timeout_ms=3000)

                            # Visible in Photo Screensaver HUD timer badge.
                            client.call("screensaver.start", style="diptych")
                            on_saver = client.call("qa.wait_for", screensaver_active=True, settled=True, timeout_ms=4000)["snapshot"]
                            saver_els = client.call("qa.ui_tree")["elements"]
                            saver_timer_ok = any("+2" in (e.get("label") or "") for e in saver_els)
                            grab(f"16d-timer-glance-screensaver-{orientation}", annotate=False, expected_size=size)
                            client.call("screensaver.stop")
                            client.call("qa.wait_for", screensaver_active=False, timeout_ms=3000)

                            for tid in t_ids:
                                client.call("timer.cancel", id=tid)
                            t_ids.clear()
                            client.call("qa.wait_for", timer_count=0, active_timer_glance_visible=False, timeout_ms=3000)

                            check(
                                f"07-timer-glance-pill-{orientation}",
                                zero_snap.get("active_timer_glance_text") == ""
                                and one_clock["active_timer_glance_text"].startswith("Pasta · ")
                                and home_timer_visible
                                and one_sub["active_timer_glance_visible"] is True
                                and no_hdr_overlap
                                and multi_sub["active_timer_glance_text"].endswith(" +2")
                                and multi_sub["active_timer_glance_urgent"] is True
                                and on_timers["active_timer_glance_visible"] is False
                                and in_sleep["active_timer_glance_visible"] is False
                                and on_saver["screensaver_active"] is True
                                and saver_timer_ok,
                                f"1={one_clock.get('active_timer_glance_text')!r} "
                                f"home_timer={home_timer_visible} "
                                f"3={multi_sub.get('active_timer_glance_text')!r} "
                                f"urgent={multi_sub.get('active_timer_glance_urgent')} "
                                f"no_hdr_overlap={no_hdr_overlap} saver_timer={saver_timer_ok}",
                            )
                    finally:
                        for tid in t_ids:
                            client.call("timer.cancel", id=tid)
                        client.call("screensaver.stop")
                        client.call("focus.set", mode="off")
                        client.call("display.orientation_set", mode="landscape")
                        reset_clock()

            if not unit01 and not audible:
                with collect_workflow("simulator-feature-fixtures"):
                    client.call("qa.lease", action="renew", audible=False, ttl_secs=360)
                    fixture = client.call("qa.snapshot")
                    if fixture["silent_lease_active"] is not True or type(fixture.get("fixture_atlas_home")) is not bool:
                        raise RuntimeError("Home control replays require the silent simulator Home fixture")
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
                    reset_clock()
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
                        client.call("qa.act", action="tap", dispatch=dispatch, x=960, y=400, settle_ms=300)
                        focused = client.call("cameras.list")
                        grab("17c-camera-single", annotate=False, expect_non_black=0.10)
                        check("08-gate5-camera-focus-gesture",
                              focused.get("layout") == 1 and focused.get("slots") == ["garden_go2rtc"],
                              f"layout={focused.get('layout')} slots={focused.get('slots')}")
                        client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=300)
                        restored = client.call("cameras.list")
                        check("08-camera-fit-tap-returns-to-grid",
                              restored.get("layout") == 2 and restored.get("slots") == info["slots"],
                              f"layout={restored.get('layout')} slots={restored.get('slots')}")
                        client.call("qa.act", action="tap", dispatch=dispatch, x=960, y=400, settle_ms=300)
                        for expected_page, expected_open in (("cameras", True), ("home", False)):
                            client.call("qa.act", action="swipe", dispatch=dispatch,
                                        points=[[32, 400], [240, 400]], duration_ms=260, settle_ms=320)
                            back = client.call("qa.snapshot")
                            grid = client.call("cameras.list")
                            check(f"08-camera-back-to-{expected_page}",
                                  back["page"] == expected_page and grid["open"] == expected_open
                                  and (not expected_open or grid["layout"] == 2),
                                  f"page={back['page']} open={grid['open']} layout={grid['layout']}")
                        # Home is the shell root: swiping Forward or Back from Home must NOT jump back into old apps/cameras.
                        client.call("qa.act", action="swipe", dispatch=dispatch,
                                    points=[[1248, 400], [1040, 400]], duration_ms=260, settle_ms=320)
                        stayed_home = client.call("qa.snapshot")
                        check("08-camera-home-forward-stays-home",
                              stayed_home["page"] == "home" and not stayed_home["camera_wall_open"],
                              f"page={stayed_home['page']} open={stayed_home['camera_wall_open']}")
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

        # ---- Shard Group 3: voice-photos-companion -----------------------------------------
        if run_full and "voice-photos-companion" in active_groups:
            if shard_total > 1:
                _ensure_clean_group_start()

            # ---- 9. Voice Multi-Stage + Barge-In & Portrait (800x1280) Recorded Flip -------------
            with collect_workflow("voice-and-portrait"):
                reset_clock()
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
                    skip=skip, negative_control=feature_negative_control, verify_history=not unit01,
                    unit01=unit01,
                )

                run_volume_hud_checks(client, check, grab, record_clip, simulator=not unit01)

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
                check_control_grid(p_tray, "portrait")
                client.call("qa.act", action="tap", dispatch=dispatch, label="Settings", settle_ms=320)
                client.call("qa.wait_for", page="quack-settings", portrait=True, control_open=False, settled=True, timeout_ms=3000)
                check("09-portrait-settings-touch-entry", True, "Portrait Control Tray opened Settings")
                reset_clock()
                open_apps_from_clock()
                check_app_inventory(client.call("qa.ui_tree"), "portrait")
                tap_grid_tile("Settings", "quack-settings")
                client.call("qa.wait_for", page="quack-settings", portrait=True, settled=True, timeout_ms=3000)
                grab("20-portrait-settings", annotate=False, expect_non_black=0.015, expected_size=(800, 1280))
                with collect_workflow("02-restart-cancel-portrait"):
                    check_restart_cancellation(client, dispatch, grab, portrait=True)
                    check("02-restart-cancel-portrait", True, "outside tap blocked and Cancel returned to Settings")

                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[24, 640], [210, 640]], duration_ms=220, settle_ms=260)
                p_back = client.call("qa.wait_for", page="apps", timeout_ms=3000)["snapshot"]
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[24, 640], [210, 640]], duration_ms=220, settle_ms=260)
                p_home = client.call("qa.wait_for", page="home", timeout_ms=3000)["snapshot"]
                check("09-portrait-edge-swipe-back", p_back["page"] == "apps" and p_home["page"] == "home",
                      f"back={p_back['page']} home={p_home['page']}")

                client.call("display.orientation_set", mode="landscape")
                client.call("qa.wait_for", portrait=False, timeout_ms=4000)

            with collect_workflow("weather-forecast-details"):
                for portrait in (False, True):
                    client.call("display.orientation_set", mode="portrait" if portrait else "landscape")
                    client.call("qa.wait_for", portrait=portrait, settled=True, timeout_ms=5000)
                    launch_from_grid("Weather", "weather")
                    client.call("qa.wait_for", page="weather", portrait=portrait, settled=True, timeout_ms=3000)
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
                open_settings_group(client, dispatch, "Display")
                client.call("qa.act", action="tap", dispatch=dispatch, label="Screen Saver / Photos", settle_ms=300)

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

                def tap_photo_setup(label):
                    element = next(
                        (el for el in reversed(client.call("qa.ui_tree").get("elements", []))
                         if el.get("label") == label and el.get("role") == "Button"),
                        None,
                    )
                    if element is None:
                        raise RuntimeError(f"Photo setup has no {label!r} button")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=element["ref"], settle_ms=300)

                tap_photo_setup("Add album")
                client.call("qa.wait_for", screensaver_qr_open=False, timeout_ms=1000)
                tap_photo_setup("Show browser QR")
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
                    tap_photo_setup("Slideshow")
                    setup_tree = client.call("qa.ui_tree")
                    diptych_el = next(
                        (el for el in setup_tree.get("elements", []) if el.get("label") in ("Split", "Diptych")),
                        None,
                    )
                    check("10-screensaver-layout-split-control", diptych_el is not None, f"found={diptych_el is not None}")
                    if diptych_el is not None:
                        client.call("qa.act", action="tap", dispatch=dispatch, ref=diptych_el["ref"], settle_ms=200)
                    else:
                        client.call("settings.patch", screensaver_style="diptych")

                    setup_tree = client.call("qa.ui_tree")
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
                    client.call("qa.wait_for", page="apps", settled=True, timeout_ms=3000)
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
                        back_snap.get("screensaver_transition_ms") in (0, 320)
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
                        screensaver_toast="Hidden from screen saver",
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
                        and hidden_snap.get("screensaver_toast") == "Hidden from screen saver"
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
                    def leave_photo_overlay(label):
                        def exit_target():
                            return next(
                                (el for el in client.call("qa.ui_tree")["elements"]
                                 if el.get("role") == "Button" and el.get("label") == label
                                 and el["center"][1] < 110 and el["center"][0] < 120),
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

                    page = leave_photo_overlay("Done")
                    check("10-photos-return-to-apps", page == "apps", f"page={page}")
                    if not unit01:
                        client.call("screensaver.restore_hidden")
                        client.call("screensaver.set_albums", album_ids=[])
                    client.call("app.open", app="clock")
                    client.call("qa.wait_for", page="home", screensaver_active=False, timeout_ms=3000)
                    client.call("app.open", app="photos")
                    client.call("qa.wait_for", screensaver_active=True, timeout_ms=3000)
                    page = leave_photo_overlay("Clock")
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
                open_settings_group(client, dispatch, "Home")
                comp_btn = find_ui_el("companion-card", ("Pair a phone", "Companion QR", "Phone Companion", "Phone"))
                if comp_btn is None:
                    comp_btn = find_ui_el("companion-touch", ("Pair a phone", "Companion QR", "Phone Companion", "Phone"))
                if comp_btn is None:
                    raise RuntimeError("'Phone Companion' button not found in qa.ui_tree")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=comp_btn["ref"], settle_ms=300)

                comp_snap = client.call(
                    "qa.wait_for", companion_open=True, companion_qr_ready=True, timeout_ms=4000
                )["snapshot"]
                comp_port = int(comp_snap.get("companion_port", 0) or 0)
                comp_addr = str(comp_snap.get("companion_address", "")).strip()
                grab("23-companion-app", annotate=True, expect_non_black=0.05)
                browser = find_ui_el("browser-touch", ("Show Browser QR Code",))
                if browser is None:
                    raise RuntimeError("Browser pairing action missing")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=browser["ref"], settle_ms=200)
                grab("23-companion-qr", annotate=True, expect_non_black=0.05)
                iphone = find_ui_el("iphone-touch", ("Back to iPhone App Pairing",))
                if iphone is None:
                    raise RuntimeError("Return to iPhone action missing")
                client.call("qa.act", action="tap", dispatch=dispatch, ref=iphone["ref"], settle_ms=200)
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
                    st_js, _, body_js = companion_http(comp_port, "GET", "/app.js")
                    check(
                        "10b-companion-household-controls",
                        st_idx == st_js == 200
                        and b'id="tab-sounds"' in body_idx
                        and b'id="sounds-query"' in body_idx
                        and b'data-tab="sounds"' in body_idx
                        and b'name === "sounds"' in body_js
                        and all(marker not in body_idx for marker in
                                (b"toggle-char-visible", b"characters-grid", b"data-orient"))
                        and b"renderCharacters" not in body_js
                        and b"display.orientation_set" not in body_js,
                        "Phone Companion serves Sounds with household display controls",
                    )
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

                        st_ev_sync, _, _ = companion_http(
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
                        client.call(
                            "qa.act",
                            action="tap",
                            dispatch=dispatch,
                            x=bday_snap["viewport_width"] // 2,
                            y=bday_snap["viewport_height"] // 2,
                            settle_ms=260,
                        )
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
                        # Family Notes share the tray's Updates view with media and timers.
                        vw = note_snap["viewport_width"]
                        vh = note_snap["viewport_height"]
                        open_tray_updates(client, dispatch, vw)
                        grab("27-clock-family-note", annotate=True, expect_non_black=0.05)

                        dismiss_title = f"Dismiss {note_snap.get('calendar_glance_title', '')}".strip()
                        dismiss_el = find_ui_el("note-dismiss-touch", (dismiss_title, "Dismiss note"))
                        if dismiss_el is None:
                            raise RuntimeError(f"{dismiss_title!r} not found in qa.ui_tree")
                        client.call("qa.act", action="tap", dispatch=dispatch, ref=dismiss_el["ref"], settle_ms=300)
                        after_dismiss = client.call(
                            "qa.wait_for",
                            page="home",
                            calendar_glance_shown=True,
                            calendar_glance_kind="celebration",
                            timeout_ms=4000,
                        )["snapshot"]
                        client.call(
                            "qa.act",
                            action="tap",
                            dispatch=dispatch,
                            x=vw // 2,
                            y=vh - 40,
                            settle_ms=240,
                        )
                        client.call("qa.wait_for", control_open=False, timeout_ms=3000)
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
                        open_settings_group(client, dispatch, "Home")
                        reopen_comp = find_ui_el("companion-touch", ("Pair a phone", "Companion QR", "Phone Companion", "Phone"))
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
                    confirm_unpair = find_ui_el("confirm-unpair", ("Confirm unpair all",))
                    if confirm_unpair is None:
                        raise RuntimeError("Missing confirmation before unpairing phones")
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=confirm_unpair["ref"], settle_ms=300)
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
                    open_settings_group(client, dispatch, "Home")
                    p_comp_btn = find_ui_el("companion-touch", ("Pair a phone", "Companion QR", "Phone Companion", "Phone"))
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
                client.call("app.open", app="play")
                play_snap = client.call("qa.wait_for", page="play", timeout_ms=3500)["snapshot"]
                deadline = time.monotonic() + 3.0
                while int(play_snap.get("play_cards_count", 0)) < 3 and time.monotonic() < deadline:
                    time.sleep(0.1)
                    play_snap = client.call("qa.snapshot")
                grab("29-play-library", annotate=True, expect_non_black=0.01)
                check(
                    "10d-play-library-loaded",
                    play_snap.get("page") == "play" and int(play_snap.get("play_cards_count", 0)) >= 3,
                    f"page={play_snap.get('page')} cards={play_snap.get('play_cards_count')}",
                )

                client.call("qa.audio_tap", action="clear")

                def _play_canvas_journey():
                    prior = client.call("qa.snapshot")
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
                    check_game_choices(client, dispatch, check, grab, prior)

                    # Branch by approximate label and advance by position using real
                    # headless voice turns. The game must stay on its own session.
                    client.call("canvas.show", pack_id="builtin-duck-story", lang="en")
                    start = game_frame(client, lambda s: s["canvas_template_kind"] == "spotlight_story")
                    branch = spoken_game_move(client, "meaddow", start)
                    ending = spoken_game_move(client, "one", branch)
                    check("10d-story-voice-choices", branch["canvas_round_index"] == 2
                          and ending["canvas_round_index"] == 3, "meadow to ending")
                    grab("30a-canvas-story", annotate=False, expect_non_black=0.03)

                    # Flip by speech, then tap a different, freshly located card.
                    client.call("canvas.show", pack_id="builtin-sound-memory", lang="en")
                    memory = game_frame(client, lambda s: s["canvas_template_kind"] == "memory_grid")
                    flipped = spoken_game_move(client, "card number two", memory)
                    check("10d-memory-spoken-position", flipped.get("canvas_last_card") == 1,
                          f"selected_index={flipped.get('canvas_last_card')}")
                    first = next(el for el in client.call("qa.ui_tree")["elements"]
                                 if str(el.get("id", "")).endswith("opt-touch"))
                    client.call("qa.act", action="tap", dispatch=dispatch, ref=first["ref"], settle_ms=180)
                    game_frame(client, lambda s: s["canvas_round_id"] > flipped["canvas_round_id"])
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

        # ---- Shard Group 4: presence-swipe -------------------------------------------------
        if run_full and "presence-swipe" in active_groups:
            if shard_total > 1:
                _ensure_clean_group_start()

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
                open_settings_group(client, dispatch, "Home")
                settings_tree = client.call("qa.ui_tree")
                auto_wake_btn = (
                    next(
                        (el for el in settings_tree.get("elements", [])
                         if "presence-card" in el.get("id", "") or "presence-setup-touch" in el.get("id", "")),
                        None,
                    )
                    or next(
                        (el for el in settings_tree.get("elements", [])
                         if el.get("label") in ("Presence", "Auto Wake")),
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

                # 2. Approach reveals the dock without placing a proximity label on Clock,
                # and smoothly morphs all 3 daytime clock faces (Far <-> Near) in Landscape & Portrait.
                saved_face = client.call("settings.get")["settings"]["clock_face"]
                try:
                    for orientation, size in (("landscape", (1280, 800)), ("portrait", (800, 1280))):
                        client.call("display.orientation_set", mode=orientation)
                        client.call("qa.wait_for", portrait=orientation == "portrait", settled=True, timeout_ms=4000)
                        for face_id, slint_type in (("minimal", "QuackMinimalClock"),
                                                    ("flip", "QuackFlipClock"),
                                                    ("analog", "QuackAnalogClock")):
                            client.call("settings.patch", clock_face=face_id)
                            reset_clock()
                            client.call("qa.presence", action="inject", zone="away")
                            client.call("focus.set", mode="off")
                            client.call("qa.wait_for", page="home", focus_mode="off",
                                        presence_near=False, settled=True, timeout_ms=3000)
                            expand_btn = next(
                                (e for e in client.call("qa.ui_tree")["elements"]
                                 if e.get("label") == "Expand clock" and e.get("role") == "Button"),
                                None,
                            )
                            if expand_btn is not None:
                                client.call("qa.act", action="tap", dispatch=dispatch, ref=expand_btn["ref"], settle_ms=240)
                            client.call("qa.act", action="standby", standby=True)
                            client.call("qa.wait_for", page="home", standby=True, focus_mode="off",
                                        presence_near=False, settled=True, timeout_ms=3000)
                            far_el = next(
                                (e for e in client.call("qa.ui_tree")["elements"] if e.get("type") == slint_type),
                                None,
                            )
                            client.call("qa.presence", action="inject", zone="near", distance_m=0.72)
                            near_snap = client.call(
                                "qa.wait_for",
                                page="home",
                                standby=False,
                                presence_near=True,
                                presence_zone="near",
                                settled=True,
                                timeout_ms=3000,
                            )["snapshot"]
                            time.sleep(0.32)  # allow 240 ms spring morph to settle cleanly
                            near_tree = client.call("qa.ui_tree")["elements"]
                            near_el = next(
                                (e for e in near_tree if e.get("type") == slint_type),
                                None,
                            )
                            near_face_labels = {e.get("label") for e in near_tree}
                            grab(f"24b-clock-morph-{face_id}-{orientation}", annotate=False, expected_size=size)
                            if face_id == "flip":
                                morphed = (
                                    far_el is not None and near_el is not None
                                    and (near_el["bounds"][2] < far_el["bounds"][2] - 2.0
                                         or near_el["bounds"][3] < far_el["bounds"][3] - 2.0)
                                )
                            else:
                                morphed = (
                                    far_el is not None
                                    and near_snap.get("standby") is False
                                    and {"Home", "Voice", "Apps"} <= near_face_labels
                                )
                            check(
                                f"11-clock-morph-{face_id}-{orientation}",
                                morphed and near_snap.get("presence_near") is True,
                                f"far={far_el['bounds'] if far_el else None} "
                                f"near={near_el['bounds'] if near_el else None} "
                                f"standby={near_snap.get('standby')}",
                            )
                finally:
                    client.call("settings.patch", clock_face=saved_face)
                    client.call("display.orientation_set", mode="landscape")
                    client.call("qa.wait_for", portrait=False, settled=True, timeout_ms=4000)

                reset_clock()
                client.call("qa.presence", action="inject", zone="away")
                client.call("qa.act", action="standby", standby=True)
                client.call("qa.wait_for", page="home", standby=True, presence_near=False, settled=True, timeout_ms=3000)
                client.call("qa.presence", action="inject", zone="near", distance_m=0.72)
                near_snap = client.call(
                    "qa.wait_for",
                    page="home",
                    standby=False,
                    presence_near=True,
                    presence_zone="near",
                    settled=True,
                    timeout_ms=3000,
                )["snapshot"]
                time.sleep(0.32)  # allow 2-phase 240 ms spring morph to settle cleanly
                grab("24-presence-near-clock", annotate=True, expect_non_black=0.02)
                near_labels = {e.get("label") for e in client.call("qa.ui_tree")["elements"]}
                check(
                    "11-presence-near-reveals-dock",
                    near_snap.get("presence_near") is True
                    and near_snap.get("standby") is False
                    and {"Home", "Voice", "Apps"} <= near_labels
                    and "Near" not in near_labels,
                    f"near={near_snap.get('presence_near')} zone={near_snap.get('presence_zone')} standby={near_snap.get('standby')}",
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
                    client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=220)
                    t0 = time.monotonic()
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=0)
                    client.call("qa.wait_for", page="apps", timeout_ms=3500)
                    reaction_ms["tap_clock_to_apps"] = round((time.monotonic() - t0) * 1000.0, 1)
                    swipe_back("apps_corner", y=48, expect={"page": "home"})

                    # 2. Apps -> Settings tap latency + mid-edge swipe-back.
                    client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=220)
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Apps", settle_ms=260)
                    client.call("qa.wait_for", page="apps", settled=True, timeout_ms=3000)
                    t0 = time.monotonic()
                    tap_grid_tile("Settings", "quack-settings")
                    reaction_ms["tap_apps_to_settings"] = round((time.monotonic() - t0) * 1000.0, 1)
                    swipe_back("settings_mid", y=400, expect={"page": "apps"})

                    # App pages: Home (top-left corner), Sounds, AirPlay, YouTube, Timers.
                    for app_name, page_name, y_pos in (
                        ("home", "home-app", 48),
                        ("sounds", "sounds-library", 400),
                        ("airplay", "airplay", 400),
                        ("youtube", "youtube", 400),
                        ("timers", "timers", 400),
                    ):
                        reset_clock()
                        client.call("app.open", app=app_name)
                        client.call("qa.wait_for", page=page_name, timeout_ms=3000)
                        time.sleep(0.15)
                        swipe_back(app_name, y=y_pos, expect={"page": "home"})

                    # 9. Play library steps back 1 level to Apps.
                    client.call("app.open", app="apps")
                    client.call("qa.wait_for", page="apps", timeout_ms=3000)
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
                    open_settings_group(client, dispatch, "Home")
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Pair a phone", settle_ms=240)
                    client.call("qa.wait_for", companion_open=True, timeout_ms=3500)
                    swipe_back("companion_overlay", y=400, expect={"companion_open": False, "page": "quack-settings"})
                    client.call("qa.wait_for", settled=True, timeout_ms=3000)
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Back", settle_ms=200)
                    open_settings_group(client, dispatch, "Display")
                    client.call("qa.act", action="tap", dispatch=dispatch, label="Screen Saver / Photos", settle_ms=240)
                    client.call("qa.wait_for", screensaver_setup_open=True, timeout_ms=3500)
                    swipe_back("screensaver_setup_overlay", y=400, expect={"screensaver_setup_open": False, "page": "quack-settings"})

                    # 13. Portrait top-left corner swipe-back from Apps -> Clock.
                    reset_clock()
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
                        len(swipe_results) == 12 and not failed_swipes,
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
                    client.call("qa.act", action="tap", dispatch=dispatch, x=640, y=400, settle_ms=220)
                    hop_audits = {}
                    hop_ok = True
                    edge_smooth = None
                    for hop_id, hop_title, hop_fps, hop_max_frames, hop_setup, hop_fn in (
                        (
                            "08a-transition-clock-to-apps",
                            "08a · Transition Clock -> Apps (Zero-Flash)",
                            20,
                            24,
                            None,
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
                            None,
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
                                reset_clock(),
                                client.call("app.open", app="settings"),
                                client.call("qa.wait_for", page="quack-settings", settled=True, timeout_ms=3000),
                                time.sleep(0.15),
                            ),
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
                        if hop_setup is not None:
                            hop_setup()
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

                    # Long-press opens all four face choices. Leave the household clock unchanged.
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
                        choices = {
                            el.get("label") for el in ed_tree.get("elements", [])
                            if el.get("role") == "Button" and el.get("enabled", True)
                        }
                        missing = {"Flip", "Minimal", "Analog", "Night"} - choices
                        check("12-clock-editor-faces", not missing, f"missing={sorted(missing)}")
                        client.call("qa.act", action="tap", dispatch=dispatch, ref=ed_done["ref"], settle_ms=240)
                        ed_after_tree = client.call("qa.ui_tree")
                        ed_closed = not any(
                            el.get("role") == "Button" and el.get("label") == "Done"
                            for el in ed_after_tree.get("elements", [])
                        )
                    else:
                        check("12-clock-editor-faces", False, "clock editor did not open")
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
                    # Listening, Thinking and Speaking each have a different surface.
                    # From Clock to voice and back, allow one brightness peak. A dip
                    # followed by a second rise can indicate a stale phase on exit.
                    check(
                        "12-voice-mode-no-flash",
                        film_voice.get("black_frames", 1) == 0
                        and float(film_voice.get("max_ui_tick_ms", 99.0)) < 16.6
                        and v_audit["black_dips"] == 0
                        and v_audit.get("dip_reversals", v_audit["flicker_reversals"]) == 0
                        and v_audit.get("peak_reversals", v_audit["flicker_reversals"]) <= 1,
                        f"black_frames={film_voice.get('black_frames')} tick={film_voice.get('max_ui_tick_ms')}ms audit={v_audit}",
                    )

        if run_full and unit01:
            _run_unit01_kms_and_cpu()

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
                        "volume", "brightness", "clock_face", "accent", "launcher", "muted",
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
                        "launcher", "muted", "active_app", "orientation_mode",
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
        hw_issues = telemetry_errors + audit_unit01_hw_health(
            pre_hw or {}, post_hw or {}, journal, timings, require_home=not home_skipped
        )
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

    expected_clips = expected_clips_for_groups(
        active_groups, unit01=unit01, home_skipped=home_skipped, profile=profile
    )
    present_clips = {clip.get("id") for clip in recorded_clips}
    missing_clips = sorted(expected_clips - present_clips)
    if missing_clips:
        failures.append(f"[motion-proof] missing required recorded clips: {', '.join(missing_clips)}")

    sheet = None
    motion_info = {"motion_video": None, "clips": []}
    if shard_total > 1:
        (out_dir / "clips-frames.json").write_text(json.dumps(recorded_clips), encoding="utf-8")
    else:
        sheet = build_contact_sheet(out_dir, captures)
        ffmpeg_bin = _default_ffmpeg_bin()
        encoder_available = bool(_ffmpeg_has_libx264(ffmpeg_bin) or shutil.which("gst-launch-1.0"))
        if not encoder_available:
            failures.append("[motion-proof] neither ffmpeg nor gst-launch-1.0 is available")
        elif recorded_clips:
            try:
                motion_info = encode_motion_proof_mp4(
                    out_dir, recorded_clips, audible=audible, ffmpeg_bin=ffmpeg_bin
                )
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
        "profile": profile,
        "home_skipped": home_skipped,
        "contact_sheet": str(sheet) if sheet is not None else None,
        "motion_video": motion_info["motion_video"],
        "clips": motion_info["clips"],
        "timings": timings,
        "hw_audit": hw_audit,
        "feature_journeys": feature_journeys,
        "workflows": workflow_results,
        "captures": captures,
        "failures": failures,
    }
    if shard is not None:
        report["shard"] = {
            "index": shard_idx,
            "total": shard_total,
            "groups": list(active_groups),
        }
    (out_dir / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def run_self_test() -> int:
    """Run offline unit checks for telemetry auditing, pixel diffs, contact sheet, and MP4 encoding."""
    cards = [dict(id=f"QuackCanvasStage::{kind}", bounds=[x + dx, y, w, h])
             for x in (0, 220) for kind, dx, y, w, h in (
                 ("opt-touch", 0, 0, 200, 300), ("quiz-photo", 0, 0, 200, 218),
                 ("answer-number", 12, 228, 48, 48), ("answer-label", 70, 218, 120, 82))]
    assert quiz_labels_clear(cards, 2)
    cards[-1]["bounds"][1] -= 18
    assert not quiz_labels_clear(cards, 2), "label straddling the photo must fail"
    assert not quiz_labels_clear(cards[:4], 2), "missing picture must fail"
    # Home can expose the three clock shortcuts before projecting the full grid.
    from unittest.mock import Mock, patch
    grid = [{"id": str(i)} for i in range(11)]
    opening = {"page": "home-app", "home_tile_count": 3, "home_tiles": grid[:3]}
    captured = {**opening, "home_tile_count": len(grid), "home_tiles": grid}
    timings, client, check = {}, Mock(), Mock()
    with patch.object(time, "monotonic", return_value=0.125) as clock:
        def capture(*args, **kwargs):
            clock.return_value = 2.0
            return captured, {}

        tiles, _ = open_home_grid(client, lambda *_: (opening, 0), capture, check, timings, unit01=False)
    assert timings["home_open_ms"] == 125 and check.call_args.args[1] is True
    assert tiles == grid, f"Home compared {len(tiles)} opening tiles against {len(grid)} displayed tiles"
    assert same_tile_order(tiles, grid)
    assert not same_tile_order(tiles, grid[:-2] + grid[-2:][::-1]), "Missed a reorder beyond the shortcuts"

    # Open Rooms first, then select the button instead of the matching header text.
    trace = []
    client.call.return_value = {"snapshot": {}, "elements": [
        {"label": "Rooms", "role": "Button", "bounds": [956, 18, 160, 64]},
        {"label": "Living Room", "role": "Text", "bounds": [500, 20, 150, 48]},
        {"label": "Living Room", "role": "Button", "bounds": [556, 96, 106, 44]},
        {"label": "Window Blinds", "role": "Text", "bounds": [430, 520, 185, 48]},
        {"label": "Window Blinds", "role": "Button", "bounds": [420, 500, 340, 320]},
    ]}
    TouchJourney(client, None, trace).open_sheet("Living Room", "Window Blinds", "cover.living_blinds")
    assert [tap["point"] for tap in trace] == [[1036, 50], [609, 118], [675, 676]]
    # Reopening the same device skips the room sheet entirely.
    client.call.return_value["home_room"] = "Living Room"
    trace.clear()
    TouchJourney(client, None, trace).open_sheet("Living Room", "Window Blinds", "cover.living_blinds")
    assert [tap["point"] for tap in trace] == [[675, 676]]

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
        "max_frame_cpu_ms": 8.4, "home_open_ms": 220.0,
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
    assert any("rotation_to_portrait_ms measurement" in x for x in missing)
    assert any("post-tour fds measurement" in x for x in missing)
    assert audit_unit01_hw_health(clean_pre, clean_post, [], clean_timings) == []
    no_home_timings = {k: v for k, v in clean_timings.items() if k != "home_open_ms"}
    assert any("home_open_ms measurement" in x for x in audit_unit01_hw_health(clean_pre, clean_post, clean_journal, no_home_timings))
    assert audit_unit01_hw_health(clean_pre, clean_post, clean_journal, no_home_timings, require_home=False) == []
    edge = {**clean_timings, "max_frame_cpu_ms": 16.6, "kms_rendered_frames": MIN_RENDERED_FRAMES - 1}
    edge_issues = audit_unit01_hw_health(clean_pre, clean_post, clean_journal, edge)
    assert any("max_frame_cpu_ms" in x for x in edge_issues)
    assert any("successful frames" in x for x in edge_issues)

    rss_leak = {**clean_post, "rss_kb": 150 * 1024}
    assert any("VmRSS grew" in x for x in audit_unit01_hw_health(clean_pre, rss_leak, clean_journal, clean_timings))
    rss_high = {**clean_post, "rss_kb": UNIT01_RSS_LIMIT_MIB * 1024}
    assert any("post-tour VmRSS=" in x for x in audit_unit01_hw_health(clean_pre, rss_high, clean_journal, clean_timings))
    ww_pre = {**clean_pre, "rss_kb": 198 * 1024, "whisper_wake_ort": True}
    ww_post = {**clean_post, "rss_kb": 202 * 1024, "whisper_wake_ort": True}
    assert audit_unit01_hw_health(ww_pre, ww_post, clean_journal, clean_timings) == []
    ww_high = {**ww_post, "rss_kb": UNIT01_RSS_LIMIT_WHISPER_WAKE_MIB * 1024}
    assert any("post-tour VmRSS=" in x for x in audit_unit01_hw_health(ww_pre, ww_high, clean_journal, clean_timings))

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

    # Odd active-step span (5 steps): steady ramp passes true 50% split; late-teleport still fails.
    odd_smooth = audit_drag_smoothness([_rect_b64(x) for x in (10, 22, 36, 54, 74, 96)])
    assert odd_smooth["ok"] and odd_smooth["active_steps"] == 5 and odd_smooth["first_half_share"] >= 0.22, odd_smooth
    odd_late_jump = audit_drag_smoothness([_rect_b64(x) for x in (10, 14, 18, 22, 60, 104)])
    assert not odd_late_jump["ok"] and odd_late_jump["first_half_share"] < 0.22, odd_late_jump

    drag_jitter = audit_drag_smoothness([_rect_b64(x) for x in (10, 70, 15, 80, 20, 90)])
    assert not drag_jitter["ok"] and drag_jitter["oscillations"] > 0, drag_jitter

    # Monotonic periodic bright/dark/bright tray sliding at coarse hardware capture cadence must
    # not false-positive when bright top tiles slide into the band vacated by bright bottom sliders;
    # a real bounce-back of the same striped tray must still fail.
    def _striped_tray_b64(y_offset: int) -> str:
        img = Image.new("RGB", (160, 120), (8, 10, 14))
        d = ImageDraw.Draw(img)
        top = y_offset - 92
        d.rectangle([16, top, 144, top + 92], fill=(20, 24, 32))
        d.rectangle([22, top + 4, 138, top + 28], fill=(242, 238, 230))
        d.rectangle([22, top + 32, 138, top + 58], fill=(24, 28, 36))
        d.rectangle([22, top + 62, 138, top + 88], fill=(242, 238, 230))
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        return base64.b64encode(buf.getvalue()).decode("ascii")

    striped_smooth = audit_drag_smoothness([_striped_tray_b64(y) for y in (0, 8, 24, 50, 86, 98)])
    assert striped_smooth["ok"] and striped_smooth["oscillations"] == 0, striped_smooth
    striped_bounce = audit_drag_smoothness([_striped_tray_b64(y) for y in (0, 24, 86, 30, 98)])
    assert not striped_bounce["ok"] and striped_bounce["oscillations"] > 0, striped_bounce

    def _striped_tray_over_clock_b64(y_offset):
        clock = Image.new("RGB", (40, 24), (9, 11, 14))
        ImageDraw.Draw(clock).text((5, 7), "15:39", fill=(248, 248, 238))
        img = clock.resize((160, 96), Image.Resampling.NEAREST)
        draw = ImageDraw.Draw(img)
        top = y_offset - 76
        draw.rectangle((24, top, 135, top + 75), fill=(21, 24, 30))
        draw.rectangle((29, top + 3, 63, top + 20), fill=(240, 236, 227))
        draw.rectangle((69, top + 3, 113, top + 19), fill=(190, 193, 190))
        draw.rectangle((29, top + 52, 122, top + 65), fill=(241, 237, 229))
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        return base64.b64encode(buf.getvalue()).decode("ascii")

    clock_pull = audit_drag_smoothness([_striped_tray_over_clock_b64(y) for y in range(0, 71, 14)])
    assert clock_pull["ok"] and clock_pull["oscillations"] == 0, clock_pull

    clean_clock = {"page": "home", "character_visible": False, "family_gathering": False, "family_sprites": []}
    face = {"type": "QuackMinimalClock"}
    check_ordinary_page(clean_clock, {"elements": [face]}, "home")
    for dirty, elements in (
        ({"character_visible": True}, [face]),
        ({"family_gathering": True}, [face]),
        ({"family_sprites": [{"id": "atlas"}]}, [face]),
        ({}, [face, {"type": "QuackCornerButton"}]),
        ({}, [face, {"label": "stage-sprite:atlas"}]),
        ({}, []),
        ({"page": "apps"}, [{"label": "Sounds", "role": "Button"}, {"type": "QuackCharacterLibrary"}]),
    ):
        snap = {**clean_clock, **dirty}
        try:
            check_ordinary_page(snap, {"elements": elements}, snap["page"])
        except RuntimeError:
            pass
        else:
            raise AssertionError(f"accepted a broken ordinary page: {snap}, {elements}")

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

        # 1. SHARD_GROUPS partition completeness & shard spec parsing
        assert len(SHARD_GROUPS) == 4 and len(set(SHARD_GROUPS)) == 4
        full_sim_clips = {
            "01-control-tray-swipe", "02-home-switch-noblink", "03-sounds-dice-swap",
            "04-airplay-live-video", "05-portrait-flip", "06-screensaver-transitions",
            "07-play-canvas-interactive",
        }
        for total in (1, 2, 3, 4):
            seen_groups: list[str] = []
            seen_clips: set[str] = set()
            for idx in range(1, total + 1):
                grp = groups_for_shard(idx, total)
                assert grp, f"shard {idx}/{total} must own at least one group"
                seen_groups.extend(grp)
                seen_clips |= expected_clips_for_groups(grp, unit01=False, home_skipped=False)
            assert len(seen_groups) == len(SHARD_GROUPS)
            assert set(seen_groups) == set(SHARD_GROUPS)
            assert seen_clips == full_sim_clips
        assert parse_shard_spec("1/4") == (1, 4) and parse_shard_spec(" 2 / 2 ") == (2, 2)
        for bad_spec in ("0/4", "5/4", "2/5", "1/0", "abc", "1/2/3"):
            try:
                parse_shard_spec(bad_spec)
            except ValueError:
                pass
            else:
                raise AssertionError(f"accepted invalid shard spec: {bad_spec!r}")

        # 2. Cached HLS fixture key, cache-hit copy (including raw_path), and fallback
        assert _h264_hls_cache_key(640, 360, 15, 5, "seg", False) == "h264-v1-640x360-15fps-5s-seg-raw0"
        assert _h264_hls_cache_key(1280, 720, 24, 5, "h264", True) == "h264-v1-1280x720-24fps-5s-h264-raw1"
        prev_cache_env = os.environ.get("QUACK_E2E_FIXTURE_CACHE")
        try:
            fake_cache = tmp_dir / "hls-cache"
            cache_key = _h264_hls_cache_key(640, 360, 15, 5, "seg", True)
            entry_dir = fake_cache / cache_key
            entry_dir.mkdir(parents=True)
            (entry_dir / "cam.m3u8").write_text("#EXTM3U\n#EXT-X-ENDLIST\n", encoding="utf-8")
            (entry_dir / "seg.mp4").write_bytes(b"mp4-sentinel")
            (entry_dir / "raw.h264").write_bytes(b"raw-h264-sentinel")
            for seg_i in range(5):
                (entry_dir / f"seg-{seg_i:05d}.ts").write_bytes(f"ts-{seg_i}".encode())
            os.environ["QUACK_E2E_FIXTURE_CACHE"] = str(fake_cache)
            hls_dest = tmp_dir / "hls-out"
            raw_dest = tmp_dir / "mirror.h264"
            playlist_out = _build_h264_hls_fixture(
                hls_dest, width=640, height=360, fps=15, segment_count=5,
                playlist_name="cam.m3u8", seg_prefix="seg", raw_path=raw_dest,
            )
            assert playlist_out == hls_dest / "cam.m3u8"
            assert playlist_out.read_text(encoding="utf-8") == "#EXTM3U\n#EXT-X-ENDLIST\n"
            assert (hls_dest / "seg.mp4").read_bytes() == b"mp4-sentinel"
            assert (hls_dest / "seg-00004.ts").read_bytes() == b"ts-4"
            assert raw_dest.read_bytes() == b"raw-h264-sentinel"
            assert (fake_cache.parent / f"{fake_cache.name}.lock").is_file()

            # Unwritable cache path must fall back gracefully to direct build.
            if shutil.which("gst-launch-1.0"):
                unwritable_file = tmp_dir / "not-a-dir"
                unwritable_file.write_text("blocker", encoding="utf-8")
                os.environ["QUACK_E2E_FIXTURE_CACHE"] = str(unwritable_file / "cache")
                fb_dir = tmp_dir / "hls-fallback"
                fb_pl = _build_h264_hls_fixture(
                    fb_dir, width=160, height=120, fps=10, segment_count=1,
                    playlist_name="fb.m3u8", seg_prefix="fb",
                )
                assert fb_pl.is_file() and (fb_dir / "fb-00000.ts").is_file()
        finally:
            if prev_cache_env is None:
                os.environ.pop("QUACK_E2E_FIXTURE_CACHE", None)
            else:
                os.environ["QUACK_E2E_FIXTURE_CACHE"] = prev_cache_env

        # 3. Raw-RGB24 ffmpeg MP4 encoding, parallel clip order, & encode_individual_clips=False
        fake_ffmpeg_dir = tmp_dir / "fake-ffmpeg"
        fake_ffmpeg_dir.mkdir()
        fake_ffmpeg = fake_ffmpeg_dir / "ffmpeg"
        ffmpeg_log = tmp_dir / "fake-ffmpeg.json"
        fake_ffmpeg.write_text(
            "#!/usr/bin/env python3\n"
            "import json, pathlib, sys\n"
            "if '-encoders' in sys.argv:\n"
            "    print(' V....D libx264 libx264 H.264')\n"
            "    sys.exit(0)\n"
            "raw = sys.stdin.buffer.read()\n"
            f"pathlib.Path({str(ffmpeg_log)!r}).write_text(json.dumps({{'argv': sys.argv[1:], 'bytes': len(raw)}}))\n"
            "out = pathlib.Path(sys.argv[-1])\n"
            "out.parent.mkdir(parents=True, exist_ok=True)\n"
            "out.write_bytes(b'ftypmp4-mock')\n",
            encoding="utf-8",
        )
        fake_ffmpeg.chmod(0o755)
        raw_test_frames = [
            Image.new("RGB", (64, 48), (10, 20, 30)),
            Image.new("RGBA", (32, 24), (40, 50, 60, 255)),
            Image.new("RGB", (64, 48), (70, 80, 90)),
        ]
        raw_mp4 = tmp_dir / "raw-rgb24.mp4"
        _encode_png_frames_to_mp4(raw_test_frames, raw_mp4, str(fake_ffmpeg), framerate=15)
        logged = json.loads(ffmpeg_log.read_text(encoding="utf-8"))
        assert logged["bytes"] == 3 * 64 * 48 * 3, f"unexpected RGB24 byte count: {logged}"
        expected_flags = [
            "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "64x48",
            "-framerate", "15", "-i", "-", "-c:v", "libx264", "-preset", "ultrafast",
            "-crf", "23", "-pix_fmt", "yuv420p", "-movflags", "+faststart", str(raw_mp4),
        ]
        assert logged["argv"] == expected_flags, f"unexpected ffmpeg argv: {logged['argv']}"

        no_indiv_dir = tmp_dir / "no-indiv"
        no_indiv = encode_motion_proof_mp4(
            no_indiv_dir,
            [
                {"id": "c1", "title": "C1", "frames_png_base64": frames_b64[:4],
                 "frame_rms_dbfs": [-90.0] * 4, "frame_pages": ["home"] * 4, "frame_elapsed_ms": [i * 80 for i in range(4)]},
                {"id": "c2", "title": "C2", "frames_png_base64": frames_b64[:4],
                 "frame_rms_dbfs": [-90.0] * 4, "frame_pages": ["apps"] * 4, "frame_elapsed_ms": [i * 80 for i in range(4)]},
            ],
            ffmpeg_bin=str(fake_ffmpeg),
            encode_individual_clips=False,
        )
        assert no_indiv["clips"] == [] and Path(no_indiv["motion_video"]).is_file()
        assert not (no_indiv_dir / "clips").exists()

        # 4. --merge-shards merge logic, shared workflow deduplication, & missing-clip detection
        s1_dir = tmp_dir / "shard1"
        s2_dir = tmp_dir / "shard2"
        s1_dir.mkdir()
        s2_dir.mkdir()
        cap_img.save(s1_dir / "cap-s1.png")
        cap_img.save(s2_dir / "cap-s2.png")
        clip_tpl = lambda cid: {
            "id": cid, "title": cid, "fps": 12,
            "frames_png_base64": frames_b64[:3],
            "frame_rms_dbfs": [-90.0] * 3,
            "frame_pages": ["home"] * 3,
            "frame_elapsed_ms": [0, 80, 160],
        }
        (s2_dir / "report.json").write_text(json.dumps({
            "ok": True, "dispatch": "slint", "audible": False, "unit01": False,
            "shard": {"index": 2, "total": 2, "groups": ["home-media", "presence-swipe"]},
            "timings": {"max_ui_tick_ms": 7.5, "reaction_ms": {"b": 95.0}},
            "feature_journeys": [{"workflow": "j2"}],
            "workflows": [
                {"workflow": "00-silence-guard", "status": "passed", "ok": True, "detail": "ok2"},
                {"workflow": "04-gate3-home-open", "status": "passed", "ok": True, "detail": "ok"},
            ],
            "captures": [{"id": "cap-s2", "file": "cap-s2.png", "size": [640, 400], "issues": []}],
            "failures": [],
        }), encoding="utf-8")
        (s1_dir / "report.json").write_text(json.dumps({
            "ok": True, "dispatch": "slint", "audible": False, "unit01": False,
            "shard": {"index": 1, "total": 2, "groups": ["shell-clock", "voice-photos-companion"]},
            "timings": {"max_ui_tick_ms": 4.2, "reaction_ms": {"a": 120.0}},
            "feature_journeys": [{"workflow": "j1"}],
            "workflows": [
                {"workflow": "00-silence-guard", "status": "passed", "ok": True, "detail": "ok1"},
                {"workflow": "01-idle-clock", "status": "passed", "ok": True, "detail": "ok"},
            ],
            "captures": [{"id": "cap-s1", "file": "cap-s1.png", "size": [640, 400], "issues": []}],
            "failures": [],
        }), encoding="utf-8")
        (s1_dir / "clips-frames.json").write_text(json.dumps([clip_tpl("01-control-tray-swipe")]), encoding="utf-8")
        (s2_dir / "clips-frames.json").write_text(json.dumps([clip_tpl("03-sounds-dice-swap")]), encoding="utf-8")

        merged_missing = merge_shard_outputs([s2_dir, s1_dir], tmp_dir / "merged-missing", ffmpeg_bin=str(fake_ffmpeg))
        assert not merged_missing["ok"]
        assert any("missing required recorded clips" in f for f in merged_missing["failures"])

        (s1_dir / "clips-frames.json").write_text(json.dumps([
            clip_tpl("01-control-tray-swipe"),
            clip_tpl("05-portrait-flip"),
            clip_tpl("06-screensaver-transitions"),
            clip_tpl("07-play-canvas-interactive"),
        ]), encoding="utf-8")
        (s2_dir / "clips-frames.json").write_text(json.dumps([
            clip_tpl("02-home-switch-noblink"),
            clip_tpl("03-sounds-dice-swap"),
            clip_tpl("04-airplay-live-video"),
        ]), encoding="utf-8")
        merged_ok = merge_shard_outputs([s2_dir, s1_dir], tmp_dir / "merged-ok", ffmpeg_bin=str(fake_ffmpeg))
        assert merged_ok["ok"], merged_ok["failures"]
        assert merged_ok["shards"] == 2
        assert Path(merged_ok["contact_sheet"]).is_file()
        assert Path(merged_ok["motion_video"]).is_file()
        assert len(merged_ok["clips"]) == 7
        assert sum(1 for w in merged_ok["workflows"] if w["workflow"] == "00-silence-guard") == 1
        assert merged_ok["timings"]["max_ui_tick_ms"] == 7.5
        assert merged_ok["timings"]["reaction_ms"] == {"a": 120.0, "b": 95.0}
        assert [c["id"] for c in merged_ok["captures"]] == ["cap-s1", "cap-s2"]

        # Shared failure in one shard must fail the deduplicated workflow in merged report.
        s2_fail = json.loads((s2_dir / "report.json").read_text(encoding="utf-8"))
        s2_fail["ok"] = False
        s2_fail["workflows"][0] = {"workflow": "00-silence-guard", "status": "failed", "ok": False, "detail": "bad lease"}
        s2_fail["failures"] = ["[00-silence-guard] bad lease"]
        (s2_dir / "report.json").write_text(json.dumps(s2_fail), encoding="utf-8")
        merged_fail = merge_shard_outputs([s1_dir, s2_dir], tmp_dir / "merged-fail", ffmpeg_bin=str(fake_ffmpeg))
        assert not merged_fail["ok"]
        guard_wfs = [w for w in merged_fail["workflows"] if w["workflow"] == "00-silence-guard"]
        assert len(guard_wfs) == 1 and guard_wfs[0]["status"] == "failed"

        # 5. --profile hw-smoke & CLI flag validation
        assert expected_clips_for_groups((), unit01=True, home_skipped=False, profile="hw-smoke") == {
            "01-control-tray-swipe", "02-home-readonly-stability", "05-portrait-flip"
        }
        assert expected_clips_for_groups((), unit01=True, home_skipped=True, profile="hw-smoke") == {
            "01-control-tray-swipe", "05-portrait-flip"
        }
        for bad_argv in (
            ["--profile", "hw-smoke"],
            ["--unit01", "--shard", "1/2"],
            ["--merge-shards", str(s1_dir)],
            ["--shard", "5/4"],
        ):
            try:
                with contextlib.redirect_stderr(io.StringIO()):
                    parse_and_validate_args(bad_argv)
            except SystemExit as exc:
                assert exc.code != 0
            else:
                raise AssertionError(f"CLI accepted invalid args: {bad_argv}")

    print("self-test OK: sharding, merge, fixture cache, raw-RGB24 ffmpeg, and hw-smoke validation passed")
    return 0


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mcp", default="http://127.0.0.1:18765/mcp", help="Target MCP URL (Simulator)")
    parser.add_argument("--unit01", action="store_true", help="Tunnel to Live Unit 01 over SSH and use kernel evdev touch")
    parser.add_argument(
        "--profile",
        choices=["full", "hw-smoke"],
        default="full",
        help="Workflow profile (hw-smoke runs hardware-unique gates on --unit01)",
    )
    parser.add_argument(
        "--shard",
        default=None,
        help="Run simulator workflow shard K/N (1 <= K <= N <= 4)",
    )
    parser.add_argument(
        "--merge-shards",
        nargs="+",
        type=Path,
        default=None,
        metavar="DIR",
        help="Merge completed shard output directories into --out",
    )
    parser.add_argument(
        "--expect-no-ha",
        action="store_true",
        help="Allow an unconfigured bench canary (--unit01) with ha_configured=false to skip the Home workflow after verifying Home is hidden",
    )
    parser.add_argument("--presence-fixture", "--stage-fixtures", action="store_true",
                        help="Inject a simulated household arrival on Clock and Apps")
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
    return parser


def parse_and_validate_args(argv: list[str] | None = None) -> tuple[argparse.Namespace, tuple[int, int] | None]:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return args, None

    shard: tuple[int, int] | None = None
    if args.shard is not None:
        try:
            shard = parse_shard_spec(args.shard)
        except ValueError as exc:
            parser.error(str(exc))

    if args.merge_shards is not None:
        if args.out is None:
            parser.error("--merge-shards requires --out")
        if args.unit01:
            parser.error("--merge-shards cannot be combined with --unit01")
        if shard is not None:
            parser.error("--merge-shards cannot be combined with --shard")
        if args.profile != "full":
            parser.error("--merge-shards cannot be combined with --profile")
        return args, None

    if args.profile == "hw-smoke" and not args.unit01:
        parser.error("--profile hw-smoke requires --unit01")
    if shard is not None and args.unit01:
        parser.error("--shard requires the simulator (cannot be combined with --unit01)")
    if args.presence_fixture and (args.unit01 or args.allow_speaker_audio):
        parser.error("--presence-fixture requires the silent simulator")
    if args.expect_no_ha and not args.unit01:
        parser.error("--expect-no-ha requires --unit01")
    if (args.feature_seed or args.feature_negative_control) and (args.unit01 or args.allow_speaker_audio):
        parser.error("feature replay requires the silent simulator")
    if args.feature_negative_control and len(args.feature_seed or []) != 1:
        parser.error("--feature-negative-control requires exactly one --feature-seed")
    return args, shard


def main() -> int:
    args, shard = parse_and_validate_args()

    if args.self_test:
        return run_self_test()

    if args.merge_shards is not None:
        report = merge_shard_outputs(
            args.merge_shards,
            args.out,
            audible=args.allow_speaker_audio,
        )
    elif args.unit01:
        parser = build_arg_parser()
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
                expect_no_ha=args.expect_no_ha,
                profile=args.profile,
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
            presence_fixture=args.presence_fixture,
            feature_seeds=tuple(args.feature_seed or DEFAULT_FEATURE_SEEDS),
            feature_negative_control=args.feature_negative_control,
            profile=args.profile,
            shard=shard,
        )

    if report.get("contact_sheet"):
        print(f"Contact sheet: {report['contact_sheet']}")
    if report.get("motion_video"):
        print(f"Motion proof:  {report['motion_video']}")
    if report.get("shard"):
        shard_info = report["shard"]
        print(f"Shard:         {shard_info['index']}/{shard_info['total']} ({', '.join(shard_info['groups'])})")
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
