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
            # Inspect the Clock stage below the docked 76px top voice bar (whose left cyan
            # waveform occupies y=24..52 in landscape).
            bounds = (36, 324, 764, 950) if portrait else (36, 84, 250, 620)
            _, saturation, value = png.crop(bounds).convert("HSV").split()
            strong = saturation.point(lambda n: 255 if n >= 128 else 0)
            bright = value.point(lambda n: 255 if n >= 68 else 0)
            return ImageChops.multiply(strong, bright).histogram()[255]

    def assert_topbar_bounds(label_to_check=None, role="Text"):
        read_btn = require_label("Read thread", "Button")
        stop_btn = require_label("Stop", "Button")
        read_top = read_btn["bounds"][1]
        stop_top = stop_btn["bounds"][1]
        read_bottom = read_top + read_btn["bounds"][3]
        stop_bottom = stop_top + stop_btn["bounds"][3]
        if read_top < 8.0 or stop_top < 8.0:
            raise AssertionError(
                f"docked voice bar controls clipped above top bezel (bar not settled): "
                f"read_top={read_top:.1f}, stop_top={stop_top:.1f}"
            )
        if read_bottom > 124.0 or stop_bottom > 124.0:
            raise AssertionError(
                f"docked voice bar controls overflow 124px top band: "
                f"read_bottom={read_bottom:.1f}, stop_bottom={stop_bottom:.1f}"
            )
        bar_bottom = max(read_bottom, stop_bottom)
        if label_to_check is not None:
            under = require_label(label_to_check, role)
            under_y = under["bounds"][1]
            if under_y < 72.0 or under_y < bar_bottom:
                raise AssertionError(
                    f"underlying {label_to_check!r} (y={under_y:.1f}) overlaps docked top bar "
                    f"(bar_bottom={bar_bottom:.1f})"
                )
        return read_bottom, stop_bottom

    def nest_hub_topbar_sounds(portrait, orientation, size):
        snap = client.call("qa.snapshot")
        fullbleed = False
        if snap.get("sounds_packs_count", 0) > 0:
            client.call("sounds.play", subject="duck", auto_create=False)
            client.call("qa.wait_for", sounds_fullbleed=True, sounds_image_ready=True, timeout_ms=4000)
            fullbleed = True
        else:
            client.call("app.open", app="sounds")
            client.call("qa.wait_for", page="sounds-library", portrait=portrait, settled=True, timeout_ms=4000)
        try:
            client.call("qa.voice", step="start")
            client.call("qa.wait_for", state="listening", settled=True, timeout_ms=3000)
            read_bottom, stop_bottom = assert_topbar_bounds(
                None if fullbleed else "Sounds", "Text"
            )
            grab(f"09-voice-topbar-sounds-{orientation}", annotate=False, expected_size=size)
            check(
                f"09-voice-topbar-sounds-{orientation}",
                True,
                f"docked top bar controls fit cleanly (read_bottom={read_bottom:.1f}, "
                f"stop_bottom={stop_bottom:.1f}, fullbleed={fullbleed})",
            )
        finally:
            if client.call("qa.snapshot")["state"] != "home":
                client.call("qa.voice", step="finish")
            if fullbleed:
                client.call("media.stop")
            client.call("app.open", app="clock")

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
            client.call("qa.wait_for", page="home", state="listening", settled=True, timeout_ms=3000)
            assert_topbar_bounds()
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
                client.call("qa.wait_for", page="quack-settings", state="listening", settled=True, timeout_ms=3000)
                assert_topbar_bounds("Settings", "Text")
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
                  "underlying Settings stays visible with zero top-bar occlusion, current thread expands, "
                  "reading survives completion, and Stop and Close restore Settings")

            # Issue #47 (UI): Docked voice bar swipe-up-to-cancel (>= 28px) returns cleanly to Idle.
            client.call("qa.voice", step="start")
            try:
                client.call("qa.wait_for", page="quack-settings", state="listening", settled=True, timeout_ms=3000)
                assert_topbar_bounds("Settings", "Text")
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[size[0] // 2, 58], [size[0] // 2, 16]],
                            duration_ms=180, settle_ms=260)
                swipe_snap = client.call("qa.wait_for", page="quack-settings", state="home",
                                         voice_bar_height=0.0, settled=True, timeout_ms=3000)["snapshot"]
                grab(f"09-voice-swipe-cancel-{orientation}", annotate=False, expected_size=size)
                check(f"09-voice-swipe-up-cancel-{orientation}",
                      swipe_snap["state"] == "home" and swipe_snap["voice_bar_height"] == 0,
                      f"swipe up on docked bar cancelled voice cleanly: state={swipe_snap['state']}")
            finally:
                if client.call("qa.snapshot")["state"] != "home":
                    client.call("qa.voice", step="finish")

            # Issue #47 (UI): QuackVoiceToolPill + 1-tap Undo with zero stage overlap.
            saved_brightness = client.call("settings.get")["settings"]["brightness"]
            target_brightness = 65 if saved_brightness != 65 else 45
            with ThreadPoolExecutor(max_workers=1) as executor:
                tool_turn = executor.submit(
                    client.call,
                    "qa.voice_turn",
                    utterance=f"Set brightness to {target_brightness} percent",
                    reply=f"Brightness set to {target_brightness}%.",
                    speech_ms=2400,
                    tool_call={"name": "device_control",
                               "arguments": {"action": "brightness", "level": target_brightness}},
                )
                try:
                    pill_snap = client.call("qa.wait_for", page="quack-settings",
                                            voice_tool_pill_visible=True, settled=True,
                                            timeout_ms=4000)["snapshot"]
                    pill_tree = client.call("qa.ui_tree")["elements"]
                    settings_hdr = require_label("Settings", "Text")
                    pill_el = next((el for el in pill_tree if el.get("type") == "QuackVoiceToolPill"), None)
                    undo_el = element("Undo", "Button")
                    no_overlap = (
                        pill_el is not None
                        and pill_el["bounds"][1] + pill_el["bounds"][3] <= settings_hdr["bounds"][1] + 4.0
                    )
                    grab(f"09-voice-tool-pill-{orientation}", annotate=False, expected_size=size)
                    check(f"09-voice-tool-pill-{orientation}",
                          pill_snap.get("voice_tool_pill_visible") is True
                          and bool(pill_snap.get("voice_tool_text"))
                          and no_overlap and undo_el is not None,
                          f"pill={pill_snap.get('voice_tool_text')!r} undo={undo_el is not None} "
                          f"pill_bounds={pill_el['bounds'] if pill_el else None} hdr_y={settings_hdr['bounds'][1]}")
                    if undo_el is not None:
                        tap("Undo", "Button")
                finally:
                    tool_turn.result()
                    client.call("settings.patch", brightness=saved_brightness)

            nest_hub_topbar_sounds(portrait, orientation, size)
            avatar_free_voice(portrait, orientation, size)
            if verify_history:
                conversation_history(portrait, orientation, size)
    finally:
        client.call("display.orientation_set", mode="landscape")
        client.call("app.open", app="clock")
