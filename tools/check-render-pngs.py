#!/usr/bin/env -S uv run --script
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
# /// script
# dependencies = ["numpy", "pillow"]
# ///
"""Check the exported Quack render suites, including single-row photo scrim seams."""

import argparse
from pathlib import Path

import numpy as np
from PIL import Image


def gradient_spikes(path: Path) -> list[int]:
    with Image.open(path) as image:
        gray = np.asarray(image.convert("L"), dtype=np.int16)
    # A doubled scanline is darker than BOTH neighbors across most of the photo.
    drop = np.minimum(gray[:-2], gray[2:]) - gray[1:-1]
    spikes = []
    for y in np.flatnonzero((drop > 5).mean(axis=1) > 0.55) + 1:
        above = gray[max(0, y - 16):y]
        below = gray[y + 1:y + 17]
        # Solid borders and horizontal dividers have flat paint on at least one side.
        varying = (np.ptp(above, axis=0) > 0) & (np.ptp(below, axis=0) > 0)
        neighbors_match = abs(above[-1] - below[0]) < np.maximum(3, drop[y - 1])
        if (varying & neighbors_match & (drop[y - 1] > 5)).mean() > 0.48:
            spikes.append(int(y))
    return spikes


def check_export(directory: Path) -> None:
    files = sorted(directory.rglob("*.png"))
    assert files, f"No exported PNGs in {directory}"
    spikes = {p.relative_to(directory): rows for p in files if (rows := gradient_spikes(p))}
    print(f"{len(files)} PNGs scanned, {len(spikes)} PNGs with dark gradient spikes")
    assert not spikes, spikes

    def rgb(name: str) -> np.ndarray:
        with Image.open(directory / name) as image:
            return np.asarray(image.convert("RGB"))

    night = rgb("04-clock-night.png")
    for x, y in [(0, 0), (16, 16), (100, 100)]:
        assert np.all(night[y, x] == 0), (x, y, night[y, x])

    home = rgb("bento-portrait-home-citrus.png")
    for label, start, end, channel in [("hours", 26, 386, 2), ("minutes", 413, 773, 0)]:
        columns = np.where((home[145:399, start:end+1, channel] > 170).any(axis=0))[0]
        margins = (int(columns.min()), int(end - start - columns.max()))
        print(f"Portrait {label} inner margins {margins} px")
        assert len(columns) > 90 and min(margins) >= 16, (label, margins)

    arrow = rgb("portrait-sounds-shell-he.png")[29, :, 0]
    assert arrow[765:774].max() > 140 and arrow[755:763].max() <= 140, "Hebrew Back arrow direction"
    for orientation, top, bottom in [("landscape", 452, 611), ("portrait", 683, 957)]:
        strip = rgb(f"{orientation}-weather-day-shell.png")
        right = strip.shape[1] - 25
        for x in (24, right):
            for y in (top, bottom):
                assert np.array_equal(strip[y, x], [36, 33, 30]), (orientation, x, y)
        cream = np.all(strip[top, 24:right+1] == [255, 249, 220], axis=1)
        solid = np.flatnonzero(cream)
        assert (solid[0], len(cream)-1-solid[-1]) == (22, 22), orientation

    idle = rgb("landscape-sounds.png")[:58, 1080:]
    busy = rgb("19b-sounds-library-jobs.png")[:58, 1080:]
    assert np.all(idle == [166, 159, 150], axis=2).sum() > 100, "Sort label missing"
    assert np.array_equal(busy, idle), "Jobs obscured the Sort key"
    print("Sleep frame, Hebrew Back, Weather corners and Sounds Sort passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    check_export(parser.parse_args().directory)
