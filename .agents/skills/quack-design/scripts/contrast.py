#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2027 Guy Dahan
"""Check opaque sRGB text or icon roles against Quack palette surfaces."""

import argparse
import json
from pathlib import Path
import re

TOKENS = Path(__file__).resolve().parents[4] / "brand" / "tokens.json"


def luminance(color):
    if not re.fullmatch(r"#[0-9a-fA-F]{6}", color):
        raise ValueError(f"Expected opaque #RRGGBB, got {color!r}")
    channels = (int(color[i:i + 2], 16) / 255 for i in (1, 3, 5))
    linear = (v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4
              for v in channels)
    return sum(c * w for c, w in zip(linear, (0.2126, 0.7152, 0.0722)))


def ratio(foreground, background):
    low, high = sorted(map(luminance, (foreground, background)))
    return (high + 0.05) / (low + 0.05)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pairs", metavar="foreground:background", nargs="+")
    parser.add_argument("--minimum", type=float, default=4.5)
    parser.add_argument("--palette", action="append", help="Limit to named palette, repeatable")
    args = parser.parse_args()
    if not 1 <= args.minimum <= 21:
        parser.error("minimum must be in [1, 21]")
    palettes = json.loads(TOKENS.read_text())["palettes"]
    failed = False
    for pair in args.pairs:
        names = pair.replace("-", "_").split(":")
        if len(names) != 2 or not all(names):
            parser.error(f"Expected foreground:background, got {pair!r}")
        for name in args.palette or palettes:
            if name not in palettes:
                parser.error(f"Unknown palette {name!r}")
            try:
                value = ratio(*(palettes[name][key] for key in names))
            except KeyError as error:
                parser.error(f"Unknown role {error} in {name}")
            except ValueError as error:
                parser.error(str(error))
            ok = value >= args.minimum
            print(f"{name:10} {pair:30} {value:6.2f}:1  {'PASS' if ok else 'FAIL'}")
            failed |= not ok
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
