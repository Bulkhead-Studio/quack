# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Silent touch regression for the temporary live conversation surface."""

import base64
from concurrent.futures import ThreadPoolExecutor
from io import BytesIO
import time

from PIL import Image, ImageChops


def run_conversation_checks(client, dispatch, check, grab, record_clip, *,
                            skip=None, negative_control=False, verify_history=False,
                            history_file_exists=None, unit01=False):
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

    def app_visible(portrait, title="Settings"):
        client.call("qa.wait_for", page="quack-settings", portrait=portrait,
                    state="home", settled=True, timeout_ms=4000)
        require_label(title)

    def capture_image():
        capture = client.call("qa.screenshot", annotate=False, include_base64=True)
        assert capture["snapshot"]["silent_lease_active"], "pixel check requires a silent QA lease"
        with Image.open(BytesIO(base64.b64decode(capture["png_base64"]))) as png:
            return png.convert("RGB"), capture["snapshot"]

    def mean_band_diff(img_a, box_a, img_b, box_b):
        crop_a = img_a.crop(box_a)
        crop_b = img_b.crop(box_b)
        diff = ImageChops.difference(crop_a, crop_b)
        hist = diff.histogram()
        channels = max(1, crop_a.size[0] * crop_a.size[1] * 3)
        return sum((idx % 256) * count for idx, count in enumerate(hist)) / channels

    def assert_topbar_bounds(label_to_check=None, role="Text"):
        if element("Read thread", "Button") is not None:
            raise AssertionError("docked voice bar must not expose Read thread button")
        snap = client.call("qa.snapshot")
        voice_bar = require_label("Voice bar", "Button")
        bar_top = voice_bar["bounds"][1]
        bar_bottom = bar_top + voice_bar["bounds"][3]
        if snap.get("page") == "home" and snap.get("voice_bar_height", 0) == 0:
            # Active Bento Home renders live turns inline in its integrated bottom ShellVoiceBar.
            if bar_top < 0 or bar_bottom > snap["viewport_height"] or (bar_bottom - bar_top) < 72.0:
                raise AssertionError(
                    f"integrated home voice bar bounds out of viewport: y={bar_top:.1f}, bottom={bar_bottom:.1f}"
                )
            return bar_bottom
        if bar_top < -0.5 or bar_top > 1.5:
            raise AssertionError(
                f"docked voice bar must anchor at top edge (y={bar_top:.1f}, bottom={bar_bottom:.1f})"
            )
        if bar_bottom < 72.0 or bar_bottom > 124.0:
            raise AssertionError(
                f"docked voice bar height outside 72..124px top band: bar_bottom={bar_bottom:.1f}"
            )
        if label_to_check is not None:
            under = require_label(label_to_check, role)
            under_y = under["bounds"][1]
            if under_y < 72.0 or under_y < bar_bottom:
                raise AssertionError(
                    f"underlying {label_to_check!r} (y={under_y:.1f}) overlaps docked top bar "
                    f"(bar_bottom={bar_bottom:.1f})"
                )
        return bar_bottom

    def nest_hub_topbar_sounds(portrait, orientation, size):
        client.call("app.open", app="sounds")
        library_snap = client.call(
            "qa.wait_for",
            page="sounds-library",
            portrait=portrait,
            state="home",
            voice_bar_height=0.0,
            settled=True,
            timeout_ms=4000,
        )["snapshot"]
        fullbleed = False
        if library_snap.get("sounds_packs_count", 0) > 0:
            client.call("sounds.play", subject="duck", auto_create=False)
            client.call(
                "qa.wait_for",
                sounds_fullbleed=True,
                sounds_image_ready=True,
                state="home",
                voice_bar_height=0.0,
                settled=True,
                timeout_ms=4000,
            )
            deadline_play = time.monotonic() + 0.7
            while time.monotonic() < deadline_play:
                if client.call("qa.snapshot").get("sound_playing"):
                    break
                time.sleep(0.04)
            client.call(
                "qa.wait_for",
                sounds_fullbleed=True,
                sounds_image_ready=True,
                sound_playing=False,
                state="home",
                voice_bar_height=0.0,
                settled=True,
                timeout_ms=4000,
            )
            time.sleep(0.06)
            fullbleed = True
        try:
            before_img, _ = capture_image() if fullbleed else (None, None)
            client.call("qa.voice", step="start")
            during_snap = client.call("qa.wait_for", state="listening", settled=True, timeout_ms=3000)["snapshot"]
            bar_bottom = assert_topbar_bounds(
                None if fullbleed else "Sounds", "Text"
            )
            shift_detail = ""
            push_ok = True
            if fullbleed and before_img is not None:
                after_img, after_snap = capture_image()
                shift = round(after_snap.get("voice_bar_height") or during_snap.get("voice_bar_height") or 76)
                if shift < 74:
                    raise AssertionError(f"expected >=74px voice bar during listening, got {shift}")
                box_before = (100, 168, size[0] - 100, 260)
                box_shifted = (100, 168 + shift, size[0] - 100, 260 + shift)
                shifted_diff = mean_band_diff(before_img, box_before, after_img, box_shifted)
                stationary_diff = mean_band_diff(before_img, box_before, after_img, box_before)
                push_ok = (
                    bool(after_snap.get("sounds_fullbleed"))
                    and shifted_diff <= 8.0
                    and (stationary_diff <= 2.0 or shifted_diff < stationary_diff * 0.6)
                )
                shift_detail = (
                    f" active={after_snap.get('sounds_fullbleed')} shift={shift}px "
                    f"shifted_diff={shifted_diff:.2f} stationary_diff={stationary_diff:.2f}"
                )
            grab(f"09-voice-topbar-sounds-{orientation}", annotate=False, expected_size=size)
            check(
                f"09-voice-topbar-sounds-{orientation}",
                push_ok,
                f"docked top bar pushed Sounds cleanly (bar_bottom={bar_bottom:.1f}, "
                f"fullbleed={fullbleed}{shift_detail})",
            )
        finally:
            if client.call("qa.snapshot")["state"] != "home":
                client.call("qa.voice", step="finish")
            if fullbleed:
                client.call("media.stop")
            client.call("app.open", app="clock")

    def nest_hub_topbar_screensaver(portrait, orientation, size):
        client.call("app.open", app="clock")
        client.call("qa.wait_for", page="home", portrait=portrait, state="home", settled=True, timeout_ms=4000)
        if unit01:
            status = client.call("screensaver.status")
            has_playable = any(
                a.get("enabled") and int(a.get("photo_count", 0)) > 0
                for a in (status.get("albums") or [])
            )
            if not has_playable:
                reason = "unit01 has no enabled screensaver photos ready"
                if skip is not None:
                    skip(f"09-voice-topbar-screensaver-{orientation}", reason)
                return
        try:
            gen_before = int(client.call("qa.snapshot").get("screensaver_slide_gen", 0))
            client.call("screensaver.start", style="classic")
            deadline_gen = time.monotonic() + 4.0
            while time.monotonic() < deadline_gen:
                snap_now = client.call("qa.snapshot")
                if snap_now.get("screensaver_active") and int(snap_now.get("screensaver_slide_gen", 0)) > gen_before:
                    break
                time.sleep(0.08)
            client.call("screensaver.pause", paused=True)
            saver_snap = client.call(
                "qa.wait_for",
                screensaver_active=True,
                screensaver_paused=True,
                state="home",
                voice_bar_height=0.0,
                settled=True,
                timeout_ms=4000,
            )["snapshot"]
            before_img, before_snap = capture_image()
            slide_gen_before = int(before_snap.get("screensaver_slide_gen") or saver_snap.get("screensaver_slide_gen") or 0)
            if slide_gen_before <= gen_before:
                raise AssertionError(
                    f"Photo Screensaver did not publish a rendered slide before voice wake "
                    f"(slide_gen {gen_before} -> {slide_gen_before})"
                )
            client.call("qa.voice", step="start")
            # Active voice over Photo Screensaver takes Full Voice Display (voice_bar_height == 0),
            # keeping the active photo slide underneath and restoring it cleanly on Stop.
            during_snap = client.call(
                "qa.wait_for",
                state="listening",
                screensaver_active=True,
                voice_bar_height=0.0,
                settled=True,
                timeout_ms=3000,
            )["snapshot"]
            require_label("Stop", "Button")
            if element("Voice bar", "Button") is not None:
                raise AssertionError("Photo Screensaver voice wake must use Full Voice Display, not docked Voice bar")
            if element("Current conversation", "Text") is not None:
                raise AssertionError("Full Voice Display over Photo Screensaver must remain text-free")
            after_img, after_snap = capture_image()
            box_center = (120, 140, size[0] - 120, size[1] - 140)
            wake_diff = mean_band_diff(before_img, box_center, after_img, box_center)
            grab(f"09-voice-topbar-screensaver-{orientation}", annotate=False, expected_size=size)
            tap("Stop", "Button")
            restored_snap = client.call(
                "qa.wait_for",
                state="home",
                screensaver_active=True,
                voice_bar_height=0.0,
                settled=True,
                timeout_ms=3000,
            )["snapshot"]
            restored_img, restored_cap_snap = capture_image()
            restored_diff = mean_band_diff(before_img, box_center, restored_img, box_center)
            full_wake_ok = (
                bool(during_snap.get("screensaver_active"))
                and bool(after_snap.get("screensaver_active"))
                and after_snap.get("voice_bar_height") == 0
                and after_snap.get("character_visible") is False
                and after_snap.get("family_sprites") == []
                and wake_diff >= 8.0
                and bool(restored_snap.get("screensaver_active"))
                and bool(restored_cap_snap.get("screensaver_active"))
                and int(restored_cap_snap.get("screensaver_slide_gen") or 0) == slide_gen_before
                and restored_diff <= 2.0
            )
            check(
                f"09-voice-topbar-screensaver-{orientation}",
                full_wake_ok,
                f"active={after_snap.get('screensaver_active')} voice_bar_height={after_snap.get('voice_bar_height')} "
                f"wake_diff={wake_diff:.2f} restored_diff={restored_diff:.2f} "
                f"restored_active={restored_cap_snap.get('screensaver_active')} "
                f"slide_gen={slide_gen_before}->{restored_cap_snap.get('screensaver_slide_gen')} "
                f"started={saver_snap.get('screensaver_active')}",
            )
        finally:
            if client.call("qa.snapshot")["state"] != "home":
                client.call("qa.voice", step="finish")
            client.call("screensaver.pause", paused=False)
            client.call("screensaver.stop")
            client.call("qa.wait_for", screensaver_active=False, timeout_ms=3000)

    def avatar_free_voice(portrait, orientation, size):
        client.call("app.open", app="clock")
        try:
            client.call("qa.wait_for", page="home", state="home", settled=True, timeout_ms=4000)
            grab(f"09-voice-stage-before-{orientation}", annotate=False, expected_size=size)
            client.call("qa.voice", step="start")
            full_snap = client.call("qa.wait_for", page="home", state="listening",
                                    voice_bar_height=0.0, settled=True, timeout_ms=3000)["snapshot"]
            require_label("Stop", "Button")
            if element("Current conversation", "Text") is not None:
                raise AssertionError("Full Voice Display must remain text-free")
            grab(f"09-voice-stage-compact-{orientation}", annotate=False, expected_size=size)
            tap("Stop", "Button")
            client.call("qa.wait_for", page="home", state="home", settled=True, timeout_ms=3000)
        finally:
            if client.call("qa.snapshot")["state"] != "home":
                client.call("qa.voice", step="finish")
        check(
            f"09-voice-avatar-free-{orientation}",
            full_snap.get("character_visible") is False
            and full_snap.get("family_sprites") == []
            and full_snap.get("voice_bar_height") == 0,
            f"Home Full Voice Display stayed avatar-free (voice_bar_height={full_snap.get('voice_bar_height')})",
        )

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
        tap("Voice")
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
        app_visible(portrait, title="Voice")
        require_label("Conversations", "Button")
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
                    bar_snap = client.call("qa.wait_for", page="quack-settings", state="speaking",
                                           timeout_ms=3500)["snapshot"]
                    grab(f"09-voice-compact-{orientation}", annotate=False, expected_size=size)
                    require_label("Settings")
                    if bar_snap.get("voice_bar_height", 0) < 100:
                        raise AssertionError(f"Settings must keep 112px docked Voice Top Bar, got {bar_snap}")
                    if element(answer, "Text") or element(utterance, "Text"):
                        raise AssertionError("live voice surface must remain text-free during active turn")

                    def probe_app_bar():
                        tap("Voice bar")
                        after_tap = client.call("qa.snapshot")
                        if after_tap.get("voice_bar_height", 0) < 100:
                            raise AssertionError("tapping in-app Voice Top Bar must not expand Full Voice Display")
                        if element(answer, "Text") or element(utterance, "Text"):
                            raise AssertionError("tapping in-app Voice Top Bar leaked live transcript text")
                        grab(f"09-voice-thread-{orientation}", annotate=False, expected_size=size)

                    record_clip(f"09-voice-thread-{orientation}", f"Voice top bar · {orientation}",
                                probe_app_bar, fps=10, max_frames=16)
                finally:
                    result = turn.result()
                if not result["closed"] or result["audio_tap"]["nonzero_frames"] <= 2000:
                    raise AssertionError("scripted voice must close and reach the silent AudioTap")

            app_visible(portrait)
            if element(answer, "Text"):
                raise AssertionError("completed voice turn left live answer text visible over Settings")
            grab(f"09-voice-kept-{orientation}", annotate=False, expected_size=size)

            client.call("qa.voice", step="start")
            try:
                client.call("qa.wait_for", page="quack-settings", state="listening", settled=True, timeout_ms=3000)
                assert_topbar_bounds("Settings", "Text")
                client.call("qa.act", action="swipe", dispatch=dispatch,
                            points=[[size[0] // 2, 18], [size[0] // 2, 66]],
                            duration_ms=180, settle_ms=240)
                after_down = client.call("qa.snapshot")
                if after_down.get("voice_bar_height", 0) < 100:
                    raise AssertionError("downward swipe on in-app Voice Top Bar must not expand Full Voice Display")
                tap("Stop")
                app_visible(portrait)
                if element("Voice bar", "Button") or element("Keep reading", "Button") or element("Stop", "Button"):
                    raise AssertionError("Stop left the live voice surface visible")
                grab(f"09-voice-restored-{orientation}", annotate=False, expected_size=size)
            finally:
                if client.call("qa.snapshot")["state"] != "home":
                    client.call("qa.voice", step="finish")

            # Home keeps voice in the center tile, with no top bar or full-screen overlay.
            client.call("app.open", app="clock")
            client.call("qa.wait_for", page="home", settled=True, timeout_ms=3000)
            client.call("qa.voice", step="start")
            try:
                home_voice = client.call("qa.wait_for", page="home", state="listening",
                                         voice_bar_height=0.0, settled=True, timeout_ms=3000)["snapshot"]
                if home_voice.get("voice_bar_height", -1) != 0:
                    raise AssertionError(f"Home voice must leave the header in place, got {home_voice}")
                require_label("Stop", "Button")
                if require_label("Voice bar", "Button")["center"][1] < size[1] * 0.7:
                    raise AssertionError("Home must keep voice in the bottom dock")
                require_label("Apps", "Button")
                grab(f"09-voice-home-dock-{orientation}", annotate=False, expected_size=size)
                tap("Stop", "Button")
                client.call("qa.wait_for", page="home", state="home", settled=True, timeout_ms=3000)
            finally:
                if client.call("qa.snapshot")["state"] != "home":
                    client.call("qa.voice", step="finish")
            client.call("app.open", app="settings")
            app_visible(portrait)

            check(f"09-voice-conversation-{orientation}", True,
                  "Settings keeps the text-free 112px Voice Top Bar across taps/swipes, Home keeps the dock, and Stop restores cleanly")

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

            # Issue #47 (UI): Brightness receipt omits noisy Undo; Focus receipt preserves 1-tap Undo with zero stage overlap.
            saved_brightness = client.call("settings.get")["settings"]["brightness"]
            target_brightness = 65 if saved_brightness != 65 else 45
            with ThreadPoolExecutor(max_workers=1) as executor:
                tool_turn = executor.submit(
                    client.call,
                    "qa.voice_turn",
                    utterance=f"Set brightness to {target_brightness} percent",
                    reply="",
                    speech_ms=1400,
                    tool_call={"name": "device_control",
                               "arguments": {"action": "brightness", "level": target_brightness}},
                )
                try:
                    pill_snap = client.call("qa.wait_for", page="quack-settings",
                                            voice_tool_pill_visible=True, settled=True,
                                            timeout_ms=4000)["snapshot"]
                    pill_tree = client.call("qa.ui_tree")["elements"]
                    settings_hdr = require_label("Settings", "Text")
                    pill_el = next(
                        (el for el in pill_tree
                         if (el.get("type") in ("ShellVoiceBar", "QuackVoiceToolPill")
                             or el.get("label") == "Voice bar")
                         and el["bounds"][1] <= 104.0),
                        None,
                    )
                    undo_el = element("Undo", "Button")
                    no_overlap = (
                        pill_el is not None
                        and pill_el["bounds"][1] + pill_el["bounds"][3] <= settings_hdr["bounds"][1] + 4.0
                    )
                    grab(f"09-voice-tool-pill-{orientation}", annotate=False, expected_size=size)
                    check(f"09-voice-tool-pill-{orientation}",
                          pill_snap.get("voice_tool_pill_visible") is True
                          and "Brightness" in (pill_snap.get("voice_tool_text") or "")
                          and no_overlap and undo_el is None,
                          f"pill={pill_snap.get('voice_tool_text')!r} undo={undo_el is not None} "
                          f"pill_bounds={pill_el['bounds'] if pill_el else None} hdr_y={settings_hdr['bounds'][1]}")
                finally:
                    tool_turn.result()
                    client.call("settings.patch", brightness=saved_brightness)

            with ThreadPoolExecutor(max_workers=1) as executor:
                focus_turn = executor.submit(
                    client.call,
                    "qa.voice_turn",
                    utterance="Turn on Do Not Disturb",
                    reply="Do Not Disturb is on.",
                    speech_ms=2400,
                    tool_call={"name": "device_control",
                               "arguments": {"action": "focus", "mode": "do_not_disturb"}},
                )
                try:
                    focus_pill_snap = client.call("qa.wait_for", page="quack-settings",
                                                  focus_mode="do_not_disturb",
                                                  voice_tool_pill_visible=True, settled=True,
                                                  timeout_ms=4000)["snapshot"]
                    focus_tree = client.call("qa.ui_tree")["elements"]
                    focus_hdr = require_label("Settings", "Text")
                    focus_pill_el = next(
                        (el for el in focus_tree
                         if (el.get("type") in ("ShellVoiceBar", "QuackVoiceToolPill")
                             or el.get("label") == "Voice bar")
                         and el["bounds"][1] <= 104.0),
                        None,
                    )
                    focus_undo_el = element("Undo", "Button")
                    focus_no_overlap = (
                        focus_pill_el is not None
                        and focus_pill_el["bounds"][1] + focus_pill_el["bounds"][3] <= focus_hdr["bounds"][1] + 4.0
                    )
                    focus_undone_ok = False
                    if focus_undo_el is not None:
                        tap("Undo", "Button")
                        focus_undone_ok = client.call(
                            "qa.wait_for", focus_mode="off", timeout_ms=2500
                        )["snapshot"].get("focus_mode") == "off"
                    check(f"09-voice-tool-undo-{orientation}",
                          focus_pill_snap.get("voice_tool_pill_visible") is True
                          and "Focus" in (focus_pill_snap.get("voice_tool_text") or "")
                          and focus_no_overlap and focus_undo_el is not None and focus_undone_ok,
                          f"pill={focus_pill_snap.get('voice_tool_text')!r} undo={focus_undo_el is not None} undone={focus_undone_ok}")
                finally:
                    focus_turn.result()
                    client.call("focus.set", mode="off")
                    client.call("qa.wait_for", state="home", settled=True, timeout_ms=3000)

            nest_hub_topbar_sounds(portrait, orientation, size)
            nest_hub_topbar_screensaver(portrait, orientation, size)
            avatar_free_voice(portrait, orientation, size)
            if verify_history:
                conversation_history(portrait, orientation, size)
    finally:
        client.call("display.orientation_set", mode="landscape")
        client.call("app.open", app="clock")
