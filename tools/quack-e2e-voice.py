# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Silent touch regression for the temporary live conversation surface."""

import base64
from concurrent.futures import ThreadPoolExecutor
from io import BytesIO
import time

from PIL import Image, ImageChops


def run_conversation_checks(client, dispatch, check, grab, record_clip, *,
                            negative_control=False, verify_history=False, history_file_exists=None,
                            legacy_stage_fixture=False):
    def element(label, role):
        elements = client.call("qa.ui_tree")["elements"]
        return next((el for el in elements if el.get("role") == role and el.get("label") == label), None)

    def require_label(label, role="Text"):
        found = element(label, role)
        if found is None:
            raise AssertionError(f"expected visible {role} {label!r}")
        return found

    def tap(label, role="Button"):
        target = require_label(label, role)
        x, y = target["center"]
        client.call("qa.act", action="tap", dispatch=dispatch, x=round(x), y=round(y), settle_ms=100)

    def app_visible(portrait):
        client.call("qa.wait_for", page="quack-settings", portrait=portrait,
                    state="home", settled=True, timeout_ms=4000)
        require_label("Settings")

    def bright_color_pixels(portrait):
        capture = client.call("qa.screenshot", annotate=False, include_base64=True)
        assert capture["snapshot"]["silent_lease_active"], "pixel check requires a silent QA lease"
        with Image.open(BytesIO(base64.b64decode(capture["png_base64"]))) as png:
            bounds = (36, 324, 764, 950) if portrait else (36, 32, 250, 620)
            _, saturation, value = png.crop(bounds).convert("HSV").split()
            strong = saturation.point(lambda n: 255 if n >= 128 else 0)
            bright = value.point(lambda n: 255 if n >= 68 else 0)
            return ImageChops.multiply(strong, bright).histogram()[255]

    def avatar_free_voice(portrait, orientation, size):
        client.call("app.open", app="clock")
        before = client.call("settings.get")["settings"] if legacy_stage_fixture else {}
        legacy_available = "character_visible" in before and "presence_auto_sync" in before
        if legacy_available:
            client.call("settings.patch", character_visible=True, presence_auto_sync=False)
        try:
            client.call("qa.wait_for", page="home", state="home", settled=True, timeout_ms=4000)
            if legacy_available:
                deadline = time.monotonic() + 1.5
                while bright_color_pixels(portrait) <= 100 and time.monotonic() < deadline:
                    time.sleep(0.08)
            idle = bright_color_pixels(portrait)
            grab(f"09-voice-stage-before-{orientation}", annotate=False, expected_size=size)
            client.call("qa.voice", step="start")
            client.call("qa.wait_for", page="home", state="listening", timeout_ms=3000)
            grab(f"09-voice-stage-compact-{orientation}", annotate=False, expected_size=size)
            compact = bright_color_pixels(portrait)
            tap("Read thread")
            require_label("Current conversation")
            grab(f"09-voice-stage-thread-{orientation}", annotate=False, expected_size=size)
            expanded = bright_color_pixels(portrait)
            tap("Stop")
            client.call("qa.wait_for", page="home", state="home", timeout_ms=3000)
        finally:
            if client.call("qa.snapshot")["state"] != "home":
                client.call("qa.voice", step="finish")
            if legacy_available:
                client.call("settings.patch", character_visible=before["character_visible"],
                            presence_auto_sync=before["presence_auto_sync"])
        check(f"09-voice-avatar-free-{orientation}", compact == 0 and expanded == 0,
              f"bright colored stage pixels idle={idle}, compact={compact}, expanded={expanded}; "
              f"legacy fixture={legacy_available}")

    def conversation_history(portrait, orientation, size):
        switch = "Save conversations on this device"
        sample = "The moon reflects sunlight."

        def expect_saving(enabled):
            expected = str(enabled).lower()
            deadline = time.monotonic() + 3
            value = require_label(switch, "Switch").get("value")
            while value != expected and time.monotonic() < deadline:
                time.sleep(0.08)
                value = require_label(switch, "Switch").get("value")
            if value != expected:
                raise AssertionError(f"expected saving enabled={enabled}, got {value!r}")

        def expect_file(exists):
            if history_file_exists is None:
                return
            deadline = time.monotonic() + 3
            while history_file_exists() != exists:
                if time.monotonic() >= deadline:
                    raise AssertionError(f"expected local conversation file exists={exists}")
                time.sleep(0.08)

        def completed_turn():
            client.call("qa.voice_turn", utterance="Why can we see the moon?",
                        reply=sample, speech_ms=180)
            client.call("qa.wait_for", page="chat", state="home", portrait=portrait, timeout_ms=4000)

        client.call("app.open", app="settings")
        app_visible(portrait)
        tap("Conversations")
        client.call("qa.wait_for", page="chat", settled=True, timeout_ms=3000)
        expect_saving(False)
        expect_file(False)
        completed_turn()
        require_label("Conversation history is off.")
        if element(sample, "Text"):
            raise AssertionError("default-off history retained a completed turn")
        expect_file(False)
        grab(f"09-conversation-history-off-{orientation}", annotate=False, expected_size=size)

        tap(switch, "Switch")
        try:
            expect_saving(True)
            completed_turn()
            require_label(sample)
            expect_file(True)
            grab(f"09-conversation-history-on-{orientation}", annotate=False, expected_size=size)

            tap("Clear conversations")
            tap("Clear")
            expect_saving(True)
            if element(sample, "Text"):
                raise AssertionError("Clear left the previous reply in history")
            expect_file(False)
            completed_turn()
            require_label(sample)
            expect_file(True)
        finally:
            if require_label(switch, "Switch").get("value") == "true":
                tap(switch, "Switch")

        expect_saving(False)
        require_label("Conversation history is off.")
        if element(sample, "Text"):
            raise AssertionError("turning saving off left the previous reply in history")
        expect_file(False)
        grab(f"09-conversation-history-deleted-{orientation}", annotate=False, expected_size=size)
        tap("Back")
        app_visible(portrait)
        check(f"09-conversation-history-privacy-{orientation}", True,
              "saving starts off, opt-in saves completed turns, Clear deletes history, and switching off deletes it")

    utterance = "Tell me why the moon changes shape."
    answer = (
        "The moon always has a day side and a night side. As it travels around Earth, "
        "we see different amounts of its sunlit half. That is why a narrow crescent grows "
        "into a full moon and then shrinks again. The shape of the moon itself stays the same."
    )

    try:
        for portrait, orientation, size in ((False, "landscape", (1280, 800)),
                                             (True, "portrait", (800, 1280))):
            client.call("display.orientation_set", mode=orientation)
            client.call("app.open", app="settings")
            app_visible(portrait)
            client.call("qa.lease", action="renew", audible=False, ttl_secs=360)

            with ThreadPoolExecutor(max_workers=1) as executor:
                turn = executor.submit(client.call, "qa.voice_turn", utterance=utterance,
                                       reply=answer, speech_ms=3500)
                try:
                    client.call("qa.wait_for", page="quack-settings", state="speaking", timeout_ms=3500)
                    grab(f"09-voice-compact-{orientation}", annotate=False, expected_size=size)
                    require_label("Settings")
                    require_label(answer)

                    def open_thread():
                        tap("Read thread")
                        require_label(utterance)
                        require_label(answer)
                        if not negative_control:
                            tap("Keep reading")
                        grab(f"09-voice-thread-{orientation}", annotate=False, expected_size=size)

                    record_clip(f"09-voice-thread-{orientation}", f"Voice thread · {orientation}",
                                open_thread, fps=10, max_frames=16)
                finally:
                    result = turn.result()
                if not result["closed"] or result["audio_tap"]["nonzero_frames"] <= 2000:
                    raise AssertionError("scripted voice must close and reach the silent AudioTap")

            app_visible(portrait)
            require_label(answer)
            grab(f"09-voice-kept-{orientation}", annotate=False, expected_size=size)
            tap("Close")
            app_visible(portrait)
            if element(answer, "Text"):
                raise AssertionError("Close left the voice answer visible")

            client.call("qa.voice", step="start")
            try:
                client.call("qa.wait_for", page="quack-settings", state="listening", timeout_ms=3000)
                require_label("Read thread", "Button")
                tap("Read thread")
                tap("Stop")
                app_visible(portrait)
                if element("Read thread", "Button") or element("Keep reading", "Button"):
                    raise AssertionError("Stop left the live voice surface visible")
                grab(f"09-voice-restored-{orientation}", annotate=False, expected_size=size)
            finally:
                if client.call("qa.snapshot")["state"] != "home":
                    client.call("qa.voice", step="finish")

            check(f"09-voice-conversation-{orientation}", True,
                  "underlying Settings stays visible, current thread expands, reading survives completion, "
                  "and Stop and Close restore Settings")
            avatar_free_voice(portrait, orientation, size)
            if verify_history:
                conversation_history(portrait, orientation, size)
    finally:
        client.call("display.orientation_set", mode="landscape")
        client.call("app.open", app="clock")
