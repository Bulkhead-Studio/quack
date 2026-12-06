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
