#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Run the offline Tier 1 UI smoke tests and check fresh native captures in both orientations."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
TESTS = (
    "test_left_edge_swipe_back_from_every_screen",
    "test_settings_focus_segments_select_each_mode",
    "test_wake_enrollment_from_settings_in_both_orientations",
    "render_voice_feedback",
    "render_bento_shell_reference_states",
    "native_app_gallery",
    "native_app_bound_inputs",
    "apps_use_the_citrus_shell_and_bento_tiles",
)
SIZES = {"landscape": (1280, 800), "portrait": (800, 1280)}
# Require the whole smoke gallery even if a test passes without writing either orientation.
REQUIRED = """
bento-{}-home-alabaster bento-{}-home-citrus bento-{}-home-he bento-{}-home-idle bento-{}-home-lagoon
bento-{}-home-music bento-{}-home-night bento-{}-home-timer-music bento-{}-home-voice-reply
bento-{}-home-volume-voice bento-{}-saver-diptych bento-{}-saver-hud bento-{}-saver-night
bento-{}-saver-photo bento-{}-saver-volume-voice bento-{}-settings-alabaster-en
bento-{}-settings-citrus-en bento-{}-settings-citrus-ru bento-{}-settings-display bento-{}-settings-focus
bento-{}-settings-home bento-{}-settings-restart bento-{}-settings-voice
bento-{}-standby-night-volume-voice bento-{}-standby-volume-voice bento-{}-standby bento-{}-tray-1
bento-{}-tray-2 bento-{}-tray-controls bento-{}-tray-he-night bento-{}-tray-updates
{}-apps-alabaster {}-apps-night {}-apps {}-cameras-expanded {}-cameras-split {}-climate {}-launcher
{}-music-cover {}-music-hud {}-music-lyrics {}-smart-home-scene {}-smart-home {}-sound-stage-he
{}-sound-stage-shell-he {}-sound-stage {}-sound-stage-controls {}-sounds-home
{}-sounds-framed {}-sounds-shell-he {}-sounds {}-video
{}-weather-daily {}-weather-day-limited {}-weather-day-shell {}-weather-day {}-weather
{}-youtube-categories {}-youtube voice-feedback-{}-he voice-feedback-{}-ru voice-feedback-{}
""".split()


def check(directory, started_ns, log):
    passed = re.findall(r"^test (\w+) \.\.\. ok$", log, re.M)
    if sorted(passed) != sorted(TESTS):
        raise ValueError(f"Expected {len(TESTS)} UI tests, missing {sorted(set(TESTS) - set(passed))}")
    for orientation, size in SIZES.items():
        for screen in REQUIRED:
            path = directory / (screen.format(orientation) + ".png")
            if path.is_symlink() or not path.is_file():
                raise ValueError(f"Missing regular capture {path.name}")
            if path.stat().st_mtime_ns < started_ns:
                raise ValueError(f"Found stale capture {path.name}")
            with Image.open(path, formats=("PNG",)) as image:
                if image.size != size:
                    raise ValueError(f"Incorrect dimensions for {path.name}")
                rgba = image.convert("RGBA").getextrema()
                if not rgba[3][1] or all(lo == hi for lo, hi in rgba[:3]):
                    raise ValueError(f"Blank capture {path.name}")
    count = len(REQUIRED)
    return dict(tests=len(passed), captures=count * 2, landscape=count, portrait=count)


def run(directory):
    # Each run gets an empty private mount. Never use cached screenshots or credentials.
    started_ns = directory.stat().st_mtime_ns
    if any(c in str(directory) for c in ",:\n"):
        raise ValueError("Output path cannot contain commas, colons or newlines")
    env = dict(os.environ, QUACK_0DB_QA="1", QUACK_CARGO_WORK_RO="1", QUACK_WAKE_PACK_AUTO_COMPILE="0",
               QUACK_CARGO_EXTRA_MOUNTS=f"{directory}:/routine-ui", QUACK_UI_QA_DIR="/routine-ui")
    for key in ("QUACK_CARGO_MOUNT_SECRETS", "QUACK_ALLOW_SPEAKER_AUDIO", "QUACK_VOICE_LIVE_EVAL",
                "QUACK_UI_QA_OUT", "QUACK_SKIP_TARGET_CACHE_CHECK"):
        env.pop(key, None)
    cmd = ["./tools/quack-cargo.sh", "cargo", "test", "--locked", "--offline", "-p", "quack",
           "--no-default-features", "--features", "fbdev,gpu,qa,webrtc-system",
           "--test", "quack_touch_navigation", "--test", "quack_ui_render", "--test", "quack_ui_v3_apps_render",
           "--", "--test-threads=1", "--exact", *TESTS]
    return check(directory, started_ns, cargo_output(directory, cmd, env))


def cargo_output(directory, cmd, env):
    # Native libraries can warn on stderr between libtest's test name and its verdict.
    log = directory / "cargo.log"
    with log.open("x") as stream, (directory / "cargo.stderr.log").open("x") as diagnostics:
        subprocess.run(cmd, cwd=ROOT, env=env, stdout=stream, stderr=diagnostics, check=True)
    return log.read_text(errors="replace")


def self_test():
    from unittest import TestCase
    from unittest.mock import patch

    test = TestCase()
    with tempfile.TemporaryDirectory() as tmp, patch.dict(SIZES, landscape=(128, 80), portrait=(80, 128)):
        out = Path(tmp)
        log = "\n".join(f"test {name} ... ok" for name in TESTS)
        for name, size in SIZES.items():
            image = Image.new("RGB", size)
            image.putpixel((10, 10), (255, 255, 255))
            for screen in REQUIRED:
                image.save(out / (screen.format(name) + ".png"))
        prefix, verdict = log.split(" ... ", 1)
        noisy = ("import sys\n"
                 "print(sys.argv[1], end='', flush=True)\n"
                 "print('runtime warning', file=sys.stderr, flush=True)\n"
                 "print(sys.argv[2], end='')\n")
        captured = cargo_output(out, [sys.executable, "-c", noisy, prefix + " ... ", verdict], os.environ)
        test.assertEqual(captured, log)
        test.assertIn("runtime warning", (out / "cargo.stderr.log").read_text())
        result = check(out, 0, captured)
        test.assertEqual(result["captures"], 2 * len(REQUIRED))
        with test.assertRaises(ValueError):
            check(out, 0, log.replace("ok", "FAILED", 1))
        frame = out / "portrait-launcher.png"
        os.utime(frame, (1, 1))
        with test.assertRaisesRegex(ValueError, "stale"):
            check(out, 2_000_000_000, log)
        for defect, size in (("dimensions", SIZES["landscape"]), ("Blank", SIZES["portrait"])):
            Image.new("RGB", size).save(frame)
            with test.assertRaisesRegex(ValueError, defect):
                check(out, 0, log)
        frame.unlink()
        with test.assertRaisesRegex(ValueError, "Missing"):
            check(out, 0, log)
        frame.write_bytes(b"invalid png")
        with test.assertRaises(OSError):
            check(out, 0, log)
    return {"self_test": "passed"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, help="Parent directory for a fresh run with PNGs, cargo.log and cargo.stderr.log")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    result = dict(status="pass")
    try:
        if args.self_test:
            result.update(self_test())
        else:
            if args.out:
                args.out.mkdir(parents=True, exist_ok=True)
            out = Path(tempfile.mkdtemp(prefix="quack-routine-ui-", dir=args.out)).resolve()
            result["out"] = str(out)
            result.update(run(out))
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        result.update(status="fail", error=str(exc))
    print(json.dumps(result) if args.json else " ".join(f"{k}={v}" for k, v in result.items()))
    return int(result["status"] != "pass")


if __name__ == "__main__":
    raise SystemExit(main())
