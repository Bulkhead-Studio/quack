#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Validate the projected QA matrix and write a labeled PNG contact sheet (Pillow)."""

import argparse
import json
import re
import sys
from pathlib import Path

from PIL import Image, ImageDraw

SCREENS = """
01-clock-default 02-clock-character 03-control-tray-open 04-settings
05-characters-picker 06-home-128-entities 07-sounds-grid 08-sounds-active
09-voice-listening 10-voice-thinking 11-voice-speaking 12-apps-grid
13-youtube 14-night-mode 15-dnd-mode
""".split()
CONTENT = set(SCREENS[3:8] + SCREENS[11:13])
FORBIDDEN = re.compile(r"\btake[ -]1\b|482-910", re.IGNORECASE)


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, list):
        for child in value:
            yield from strings(child)
    elif isinstance(value, dict):
        for child in value.values():
            yield from strings(child)


def audit(directory, manifest):
    data = json.loads((directory / manifest).read_text(encoding="utf-8"))
    entries = data["screens"]
    failures = list(data.get("health_failures", []))
    if [entry["id"] for entry in entries] != SCREENS:
        failures.append(f"expected the exact {len(SCREENS)} screen IDs in capture order")
    by_id = {entry["id"]: entry for entry in entries}
    sheet = Image.new("RGB", (1320, 1050), "#101416")
    draw = ImageDraw.Draw(sheet)
    for i, label in enumerate(SCREENS):
        x, y = 12 + (i % 4) * 326, 12 + (i // 4) * 207
        draw.text((x, y), label, fill="#e6dbb7")
        entry = by_id.get(label, {})
        for message in entry.get("mismatches", []):
            failures.append(f"{label}: {message}")
        snap = entry.get("snapshot", {})
        if not snap:
            failures.append(f"{label}: missing snapshot")
        # The QA-only take ID identifies the audio asset. Titles and subtitles
        # are projected separately and remain in the forbidden-text scan.
        presentation_entry = {**entry, "snapshot": {k: v for k, v in snap.items() if k != "sounds_take_id"}}
        if any(FORBIDDEN.search(value) for value in strings(presentation_entry)):
            failures.append(f"{label}: visible take label or hardcoded TV code")
        if "{" in snap.get("voice_answer", ""):
            failures.append(f"{label}: raw JSON in voice answer")
        presentation = " ".join(snap.get(key, "") for key in ("sounds_title", "sounds_subtitle", "voice_answer"))
        if re.search(r"\bcat\b", entry.get("requested_subject", snap.get("voice_heard", "")), re.I) and re.search(r"\blion\b", presentation, re.I):
            failures.append(f"{label}: cat request substituted lion")
        if label == "06-home-128-entities":
            names = snap.get("presence_names", [])
            normalized = [re.sub(r"\s+home$", "", name.strip(), flags=re.I).casefold() for name in names]
            if len(set(normalized)) != len(names) or any(re.search(r"\s+home$", name.strip(), re.I) for name in names):
                failures.append(f"{label}: duplicate presence name or Home suffix")
            if snap.get("home_room") == "" and (
                snap.get("home_tile_count", 0) > 36 or "sensor" in snap.get("home_entity_types", [])
            ):
                failures.append(f"{label}: default Favorites has {snap['home_tile_count']} tiles or contains sensor diagnostics")

        if label == "03-control-tray-open":
            keys = snap.get("control_tiles", [])
            if keys.count("focus") != 1 or {"night", "dnd"}.intersection(keys):
                failures.append(f"{label}: expected one Focus tile, got {keys}")
        focus = {
            "04-settings": ("off", False, False, "idle"),
            "14-night-mode": ("sleep", True, True, "sleep"),
            "15-dnd-mode": ("do_not_disturb", False, True, "dnd"),
        }.get(label)
        if focus is not None:
            observed = tuple(snap.get(key) for key in ("focus_mode", "night", "dnd", "stage_mood"))
            if observed != focus:
                failures.append(f"{label}: expected Focus state {focus}, got {observed}")
        if label == "15-dnd-mode" and (
            snap.get("stage_mood") != "dnd" or snap.get("stage_pose") != "Muted"
            or not snap.get("stage_sprites")
        ):
            failures.append(f"{label}: expected a visible stage sprite in the integrated Muted pose")

        expected_file = f"{label}.png"
        try:
            if entry.get("file") != expected_file:
                raise ValueError("missing or incorrect PNG filename")
            with Image.open(directory / expected_file) as source:
                frame = source.convert("RGB")
            if frame.size != (1280, 800):
                failures.append(f"{label}: expected 1280×800, got {frame.size}")
            if label in CONTENT:
                center = frame.crop((160, 160, 1120, 640))
                lit = sum(max(pixel) > 24 for pixel in center.getdata())
                if lit < center.width * center.height * 0.005:
                    failures.append(f"{label}: near-black center ({lit} lit pixels)")
            sheet.paste(frame.resize((310, 194), Image.Resampling.LANCZOS), (x, y + 13))
        except (OSError, ValueError) as error:
            failures.append(f"{label}: {error}")

    output = directory / "contact-sheet.png"
    sheet.save(output)
    print(output)
    for failure in failures:
        print(f"FAIL {failure}", file=sys.stderr)
    return bool(failures)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", nargs="?", type=Path, default=Path("/tmp/quack-qa-matrix"))
    parser.add_argument("--manifest", default="manifest.json")
    args = parser.parse_args()
    return audit(args.directory, args.manifest)


if __name__ == "__main__":
    sys.exit(main())
