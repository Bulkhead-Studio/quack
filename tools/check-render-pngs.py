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
    # A doubled scanline is darker than BOTH neighbors across a full photo row or a 300px tile.
    h, w = gray.shape
    win = min(300, max(120, int(w * 0.35)))
    drop = np.minimum(gray[:-2], gray[2:]) - gray[1:-1]
    drop_hit = drop > 5
    full_cand = drop_hit.mean(axis=1) > 0.25
    if w >= win:
        drop_cs = np.concatenate(
            [np.zeros((drop_hit.shape[0], 1), dtype=np.int32), np.cumsum(drop_hit, axis=1)],
            axis=1,
        )
        win_cand = ((drop_cs[:, win:] - drop_cs[:, :-win]).max(axis=1) / win) > 0.72
        candidates = np.flatnonzero(full_cand | win_cand) + 1
    else:
        candidates = np.flatnonzero(full_cand) + 1
    spikes = []
    for y in candidates:
        neighbors_match = np.abs(gray[y - 1] - gray[y + 1]) <= np.maximum(3, drop[y - 1] // 2)
        base = neighbors_match & drop_hit[y - 1]
        above = gray[max(0, y - 4):y]
        below = gray[y + 1:min(h, y + 5)]
        vert_varying = (np.ptp(above, axis=0) > 0) & (np.ptp(below, axis=0) > 0)
        if (base & vert_varying).mean() > 0.48:
            spikes.append(int(y))
            continue
        if w >= win:
            cs = np.concatenate(([0], np.cumsum(base)))
            win_means = (cs[win:] - cs[:-win]) / win
            best_x = int(np.argmax(win_means))
            if win_means[best_x] > 0.72:
                sl = slice(best_x, best_x + win)
                m = base[sl]
                # Opaque solid UI line (e.g. split-flap hinge) flattens dropped pixels on row y to <=2 levels over textured neighbors.
                opaque_rule = len(np.unique(gray[y, sl][m])) <= 2 and len(np.unique(gray[y - 1, sl][m])) >= 5
                horiz_photo = (
                    (np.abs(np.diff(gray[y - 1, sl])) > 0).mean() > 0.08
                    and (np.abs(np.diff(gray[y + 1, sl])) > 0).mean() > 0.08
                    and len(np.unique(gray[y, sl][m])) >= 3
                )
                vert_grad = vert_varying[sl].mean() > 0.35
                if not opaque_rule and (horiz_photo or vert_grad):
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
    # Portrait stacks the two clock cards above the dock. Skip the expand icon.
    for label, top, bottom, channel in [("hours", 126, 563, 2), ("minutes", 581, 1018, 0)]:
        digits = home[top+64:bottom, 32:768, channel] > 170
        columns = np.flatnonzero(digits.any(axis=0))
        rows = np.flatnonzero(digits.any(axis=1))
        assert len(columns) > 320 and len(rows) > 220, label
        margins = (int(columns.min()), int(digits.shape[1] - 1 - columns.max()))
        print(f"Portrait {label} inner margins {margins} px")
        assert min(margins) >= 80 and min(rows.min(), len(digits) - 1 - rows.max()) >= 8, (label, margins)

    for orientation, top, bottom in [("landscape", 452, 611), ("portrait", 683, 957)]:
        # Sample the arrowhead just above the shaft in the 108px Sounds header.
        arrow = rgb(f"{orientation}-sounds-shell-he.png")[51, :, 0]
        assert arrow[-35:-26].max() > 140 and arrow[-45:-37].max() <= 140, (orientation, "Hebrew Back")

        strip = rgb(f"{orientation}-weather-day-shell.png")
        right = strip.shape[1] - 25
        for x in (24, right):
            for y in (top, bottom):
                assert np.array_equal(strip[y, x], [36, 33, 30]), (orientation, x, y)
        cream = np.all(strip[top, 24:right+1] == [255, 249, 220], axis=1)
        solid = np.flatnonzero(cream)
        assert (solid[0], len(cream)-1-solid[-1]) == (22, 22), orientation

    idle = rgb("landscape-sounds.png")
    busy = rgb("19b-sounds-library-jobs.png")
    for label, left, right in [("Filters", 680, 920), ("Surprise me", 955, 1170)]:
        key = idle[18:90, left:right]
        assert np.all(key == [45, 41, 37], axis=2).sum() > 7000, f"{label} key missing"
        assert np.all(key == 255, axis=2).sum() > 250, f"{label} text missing"
    assert np.array_equal(busy[:108, 680:], idle[:108, 680:]), "Jobs obscured the Sounds tools"
    # A running creation occupies the first grid cell, with progress at 50%.
    assert np.array_equal(busy[144, 72], [99, 215, 239]), "Missing creation tile"
    filled = np.all(busy[306] == [38, 51, 55], axis=1)
    assert filled[152] and not filled[300], "Creation progress should fill from the left"
    print("Sleep frame, Hebrew Back, Weather corners and Sounds tools and progress passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    check_export(parser.parse_args().directory)
