# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Feature-driven touch journeys against the silent simulator's Home fixture."""

from copy import deepcopy
import random
import time


DEFAULT_FEATURE_SEEDS = (23, 101)
CLIMATE = "climate.hall_thermostat"
FAN = "fan.bedroom_ceiling"
LIGHT = "light.kitchen_island"
COVER = "cover.living_blinds"
KELVIN_PRESETS = (2200, 3025, 3850, 4675, 5500)
RGB_BUTTONS = ("Amber", "Coral", "Pink", "Purple", "Blue", "Green")
RGB_PRESETS = (
    [255, 180, 80],
    [255, 112, 92],
    [236, 112, 168],
    [168, 130, 255],
    [96, 176, 255],
    [110, 214, 168],
)


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


class TouchJourney:
    def __init__(self, client, capture, trace):
        self.call = client.call
        self.capture = capture
        self.trace = trace

    def wait(self, **expected):
        return self.call("qa.wait_for", timeout_ms=2500, **expected)["snapshot"]

    def open_page(self, app, page):
        # Position the fixture. Assertions exercise the real in-page touch controls.
        self.trace.append({"setup_page": page})
        self.call("app.open", app=app)
        self.wait(page=page)
        time.sleep(0.3)

    def elements(self):
        return self.call("qa.ui_tree")["elements"]

    def tap(self, name, *, label=None, element_id=None, role=None, point=None, offset=(0.5, 0.5), hold_ms=None):
        if point is None:
            target = next(
                (element for element in self.elements()
                 if (label is None or element.get("label") == label)
                 and (role is None or element.get("role") == role)
                 and (element_id is None or element.get("id") == element_id)),
                None,
            )
            require(target is not None, f"missing touch target {name!r}")
            x, y, width, height = target["bounds"]
            point = (round(x + width * offset[0]), round(y + height * offset[1]))
        entry = {"tap": name, "point": list(point)}
        action = "tap"
        options = {}
        if hold_ms is not None:
            entry["hold_ms"] = hold_ms
            action = "long_press"
            options["hold_ms"] = hold_ms
        self.trace.append(entry)
        self.call("qa.act", action=action, dispatch="slint", x=point[0], y=point[1], settle_ms=325, **options)

    def rotate(self, portrait):
        orientation = "Portrait" if portrait else "Landscape"
        self.call("display.orientation_set", mode="portrait" if portrait else "landscape")
        self.wait(portrait=portrait, settled=True)
        self.trace.append({"orientation": orientation})

    def open_sheet(self, room, name, entity):
        if self.call("qa.snapshot").get("home_room") != room:
            self.tap("Rooms", label="Rooms", role="Button")
            self.tap(room, label=room, role="Button")
        self.wait(home_room=room)
        self.tap(f"{name} tile body", label=name, role="Button", offset=(0.75, 0.55))
        self.wait(home_sheet_open=True, home_sheet_entity_id=entity)

    def close_sheet(self):
        self.tap("control sheet close", label="Close", role="Button")
        self.wait(page="home-app", home_sheet_open=False)

    def entities(self):
        return {entity["entity_id"]: entity for entity in self.call("home.list")["entities"]}

    def visible_value(self, value, element_id=None, *, min_height=0):
        return any(
            e.get("label") == value and (element_id is None or e.get("id") == element_id)
            and e["bounds"][3] >= min_height
            for e in self.elements()
        )

    def selected(self, label):
        return any(
            e.get("role") == "Button" and e.get("label", "").casefold() == label.casefold()
            and e.get("checked") is True for e in self.elements()
        )

    def button_row(self, labels):
        buttons = sorted(
            (e for e in self.elements() if e.get("role") == "Button" and e.get("label") in labels),
            key=lambda e: e["bounds"][0],
        )
        observed = tuple(e["label"] for e in buttons)
        require(observed == tuple(labels), f"expected controls {labels}, found {observed}")
        return buttons

    def tap_element(self, name, element, *, hold_ms=None):
        x, y, width, height = element["bounds"]
        point = (round(x + width * 0.5), round(y + height * 0.5))
        self.tap(name, point=point, hold_ms=hold_ms)

    def poll_entity(self, entity, predicate, detail, *, timeout_s=2.0):
        deadline = time.monotonic() + timeout_s
        current = self.call("home.get", entity_id=entity)["entity"]
        while not predicate(current) and time.monotonic() < deadline:
            time.sleep(0.10)
            current = self.call("home.get", entity_id=entity)["entity"]
        require(predicate(current), f"{detail}; observed={current}")
        return current

    def assert_neighbors_unchanged(self, baseline, target_entity):
        observed = self.entities()
        changed = sorted(
            key for key in (observed.keys() | baseline.keys())
            if key != target_entity and observed.get(key) != baseline.get(key)
        )
        require(not changed, f"unexpected neighboring fixture entity changes: {changed}")

    def change_and_verify(self, entity, field, expected, action, visible, **readout):
        baseline = self.entities()
        previous = baseline[entity]["attributes"][field]
        require(previous != expected, f"{entity} {field} already at {expected} before the touch")
        expected_entities = deepcopy(baseline)
        expected_entities[entity]["attributes"][field] = expected
        action()
        deadline = time.monotonic() + 2.0
        current = self.call("home.get", entity_id=entity)["entity"]["attributes"].get(field)
        while current != expected and time.monotonic() < deadline:
            time.sleep(0.10)
            current = self.call("home.get", entity_id=entity)["entity"]["attributes"].get(field)
        self.trace.append({
            "entity": entity, "field": field, "before": previous,
            "expected": expected, "observed": current,
        })
        require(current == expected, f"{entity} {field}: expected {expected}, observed {current}")
        observed = self.entities()
        changed = sorted(key for key in observed.keys() | expected_entities.keys()
                         if observed.get(key) != expected_entities.get(key))
        require(not changed, f"unexpected fixture entity changes: {changed}")
        require(self.visible_value(visible, **readout), f"control sheet did not show {visible!r}")

    def check_tray(self):
        self.open_page("clock", "home")
        snap = self.call("qa.snapshot")
        x = snap["viewport_width"] // 2
        points = [[x, 18], [x, 310]]
        self.trace.append({"swipe": "open Control Tray", "points": points})
        self.call("qa.act", action="swipe", dispatch="slint", points=points, duration_ms=260, settle_ms=260)
        self.wait(control_open=True, silent_lease_active=True)
        close = (x, snap["viewport_height"] - 50)
        self.tap("dismiss Control Tray", point=close)
        self.wait(control_open=False)


def home_control_sequence(journey, seed, negative_control=False):
    rng = random.Random(seed)
    order = ["climate", "fan"]
    rng.shuffle(order)
    starting_portrait = rng.choice((False, True))
    temperature = rng.choice((19.5, 21, 23, 24.5))
    initial_fan = rng.choice((25, 50, 75, 100))
    delta = rng.choice((-0.5, 0.5))
    fan_target = rng.choice([speed for speed in (25, 50, 75, 100) if speed != initial_fan])
    preset_target = rng.choice(("breeze", "sleep"))
    baseline = journey.entities()
    require(CLIMATE in baseline and FAN in baseline and len(baseline) > 2,
            "Home fixture must include thermostat, ceiling fan, and non-target entities")
    journey.trace.append({
        "fixture": {"temperature": temperature, "fan_percentage": initial_fan, "fan_preset": "normal"},
        "order": order,
        "start": "portrait" if starting_portrait else "landscape",
    })
    for entity, action, fields in (
        (CLIMATE, "set_temperature", {"temperature": temperature}),
        (FAN, "set_percentage", {"percentage": initial_fan}),
        (FAN, "set_fan_mode", {"fan_mode": "normal"}),
    ):
        status = journey.call("home.set", entity_id=entity, action=action, **fields)["status"]
        require(status == "applied", f"fixture initialization for {entity}: {status}")
    seeded = journey.entities()
    require(
        seeded[CLIMATE]["attributes"]["temperature"] == temperature
        and seeded[FAN]["attributes"]["percentage"] == initial_fan
        and seeded[FAN]["attributes"].get("preset_mode") == "normal",
        "backend does not match the seeded thermostat and fan values",
    )

    for index, feature in enumerate(order):
        portrait = starting_portrait if index == 0 else not starting_portrait
        journey.rotate(portrait)
        journey.check_tray()
        journey.open_page("home", "home-app")
        size = (800, 1280) if portrait else (1280, 800)
        if feature == "climate":
            target = temperature + delta
            direction = "plus" if delta > 0 else "minus"
            if negative_control:
                direction = "minus" if delta > 0 else "plus"
                journey.trace.append({"negative_control": "opposite thermostat step"})
            journey.open_sheet("Living Room", "Thermostat", CLIMATE)
            journey.change_and_verify(
                CLIMATE, "temperature", target,
                lambda: journey.tap(f"thermostat {direction}", element_id=f"MintDeviceSheet::{direction}-touch"),
                # Match the 68px target dial readout to exclude the 40px room temperature.
                f"{target:g}°", min_height=60,
            )
            journey.capture(f"feature-{seed}-climate", annotate=True, expected_size=size)
            journey.close_sheet()
            journey.open_sheet("Living Room", "Thermostat", CLIMATE)
            require(journey.visible_value(f"{target:g}°", min_height=60), "thermostat value lost on reopen")
        else:
            percentage = f"{fan_target}%"
            journey.open_sheet("Bedroom", "Bedroom Ceiling Fan", FAN)
            journey.change_and_verify(
                FAN, "percentage", fan_target,
                lambda: journey.tap(f"fan speed {percentage}", label=percentage, role="Button"),
                percentage, element_id="MintDeviceSheet::status-txt",
            )
            require(journey.selected(percentage), "fan speed selection not indicated")
            pre_preset = journey.entities()
            preset = next((e for e in journey.elements() if e.get("role") == "Button"
                           and e.get("label", "").casefold() == preset_target), None)
            require(preset is not None, f"missing preset {preset_target}")
            journey.tap_element(f"fan preset {preset_target}", preset)
            observed_fan = journey.poll_entity(
                FAN,
                lambda e: e["attributes"].get("preset_mode") == preset_target,
                f"{FAN} preset_mode: expected {preset_target!r}",
            )
            journey.trace.append({
                "entity": FAN,
                "field": "preset_mode",
                "before": pre_preset[FAN]["attributes"].get("preset_mode"),
                "expected": preset_target,
                "observed": observed_fan["attributes"].get("preset_mode"),
            })
            journey.assert_neighbors_unchanged(pre_preset, FAN)
            require(journey.selected(preset_target), f"fan sheet did not show preset {preset_target!r}")
            journey.capture(f"feature-{seed}-fan", annotate=True, expected_size=size)
            journey.close_sheet()
            journey.open_sheet("Bedroom", "Bedroom Ceiling Fan", FAN)
            require(journey.visible_value(percentage, "MintDeviceSheet::status-txt"), "fan speed lost on reopen")
            reopened_fan = journey.call("home.get", entity_id=FAN)["entity"]
            require(
                reopened_fan["attributes"].get("preset_mode") == preset_target
                and journey.selected(preset_target),
                f"fan preset {preset_target!r} lost on reopen: {reopened_fan}",
            )
        journey.close_sheet()

    status = journey.call("home.set", entity_id=FAN, action="set_fan_mode", fan_mode="normal")["status"]
    require(status == "applied", f"failed to restore fan preset_mode: {status}")

    # Fixture setup may vary only the two controls exercised above.
    observed = journey.entities()
    for entity in (CLIMATE, FAN):
        baseline.pop(entity)
        observed.pop(entity)
    require(observed == baseline, "non-target fixture entities changed across the sequence")
    journey.rotate(False)


def home_light_and_cover_sequence(journey, seed):
    """Exercise Light warmth/RGB swatches and Cover Open/Stop/Close across Landscape and Portrait."""
    rng = random.Random(seed)
    order = ["light", "cover"]
    rng.shuffle(order)
    starting_portrait = rng.choice((False, True))
    kelvin_idx = rng.randrange(len(KELVIN_PRESETS))
    kelvin_target = KELVIN_PRESETS[kelvin_idx]
    rgb_idx = rng.randrange(len(RGB_PRESETS))
    rgb_target = RGB_PRESETS[rgb_idx]

    baseline = journey.entities()
    require(LIGHT in baseline and len(baseline) > 2,
            "Home fixture must include kitchen light and non-target entities")
    for entity, action, fields in (
        (LIGHT, "on", {"color_temp_kelvin": 3200}),
        (LIGHT, "on", {"rgb_color": [255, 214, 170]}),
    ):
        status = journey.call("home.set", entity_id=entity, action=action, **fields)["status"]
        require(status == "applied", f"fixture initialization for {entity}: {status}")
    baseline = journey.entities()
    require(
        baseline[LIGHT]["attributes"].get("color_temp_kelvin") == 3200
        and baseline[LIGHT]["attributes"].get("rgb_color") == [255, 214, 170],
        f"unexpected light baseline: light={baseline[LIGHT]}",
    )
    journey.trace.append({
        "fixture": {"kelvin_target": kelvin_target, "rgb_target": rgb_target},
        "order": order,
        "start": "portrait" if starting_portrait else "landscape",
    })

    for index, feature in enumerate(order):
        portrait = starting_portrait if index == 0 else not starting_portrait
        journey.rotate(portrait)
        journey.open_page("home", "home-app")
        size = (800, 1280) if portrait else (1280, 800)
        if feature == "light":
            journey.open_sheet("Kitchen", "Kitchen Island", LIGHT)
            elements = journey.elements()
            require(any(e.get("role") == "Button" and e.get("label") == "Turn off" for e in elements),
                    "light sheet missing the power button")
            require(any(e.get("role") == "Slider" and e.get("label") == "Brightness" for e in elements),
                    "light sheet missing the brightness slider")
            k_touches = journey.button_row(tuple(f"{k} K" for k in KELVIN_PRESETS))
            pre_k = journey.entities()
            journey.tap_element(f"light warmth {kelvin_target}K", k_touches[kelvin_idx])
            obs_k = journey.poll_entity(
                LIGHT,
                lambda e: e["attributes"].get("color_temp_kelvin") == kelvin_target,
                f"{LIGHT} color_temp_kelvin: expected {kelvin_target}",
            )
            journey.trace.append({
                "entity": LIGHT, "field": "color_temp_kelvin",
                "before": pre_k[LIGHT]["attributes"].get("color_temp_kelvin"),
                "expected": kelvin_target,
                "observed": obs_k["attributes"].get("color_temp_kelvin"),
            })
            journey.assert_neighbors_unchanged(pre_k, LIGHT)

            require(journey.selected(f"{kelvin_target} K"), "light warmth selection not indicated")
            rgb_touches = journey.button_row(RGB_BUTTONS)
            pre_rgb = journey.entities()
            journey.tap_element(f"light color {rgb_target}", rgb_touches[rgb_idx])
            obs_rgb = journey.poll_entity(
                LIGHT,
                lambda e: e["attributes"].get("rgb_color") == rgb_target,
                f"{LIGHT} rgb_color: expected {rgb_target}",
            )
            journey.trace.append({
                "entity": LIGHT, "field": "rgb_color",
                "before": pre_rgb[LIGHT]["attributes"].get("rgb_color"),
                "expected": rgb_target,
                "observed": obs_rgb["attributes"].get("rgb_color"),
            })
            journey.assert_neighbors_unchanged(pre_rgb, LIGHT)
            require(journey.selected(RGB_BUTTONS[rgb_idx]) and not journey.selected(f"{kelvin_target} K"),
                    "light color selection did not replace the warmth selection")

            journey.capture(f"feature-{seed}-light", annotate=True, expected_size=size)
            journey.close_sheet()
            journey.open_sheet("Kitchen", "Kitchen Island", LIGHT)
            reopened_light = journey.call("home.get", entity_id=LIGHT)["entity"]
            require(journey.selected(RGB_BUTTONS[rgb_idx]) and not journey.selected(f"{kelvin_target} K"),
                    "light color selection lost on reopen")
            require(
                reopened_light["attributes"].get("color_temp_kelvin") == kelvin_target
                and reopened_light["attributes"].get("rgb_color") == rgb_target,
                f"light swatches lost on reopen: {reopened_light}",
            )
            journey.close_sheet()
            for restore_fields in ({"rgb_color": [255, 214, 170]}, {"color_temp_kelvin": 3200}):
                status = journey.call("home.set", entity_id=LIGHT, action="on", **restore_fields)["status"]
                require(status == "applied", f"failed to restore {LIGHT}: {status}")
        else:
            # Cover entities are intentionally excluded from the default voice/MCP allowlist
            # (safety boundary) and controlled via TouchUi. Verify all transitions through the
            # real touch sheet UI and neighbor immutability via home.list.
            journey.open_sheet("Living Room", "Window Blinds", COVER)
            cov_touches = journey.button_row(("Open", "Stop", "Close Window Blinds"))

            def wait_cover_status(expected_pct, expected_word):
                deadline = time.monotonic() + 2.0
                while not (
                    journey.visible_value(expected_pct, "MintDeviceSheet::status-txt", min_height=50)
                    and journey.visible_value(expected_word)
                ) and time.monotonic() < deadline:
                    time.sleep(0.10)
                require(
                    journey.visible_value(expected_pct, "MintDeviceSheet::status-txt", min_height=50)
                    and journey.visible_value(expected_word),
                    f"cover sheet did not show {expected_pct!r} / {expected_word!r}",
                )

            pre_close = journey.entities()
            journey.tap_element("cover Close", cov_touches[2])
            wait_cover_status("0%", "Closed")
            require(journey.selected("Close Window Blinds"), "closed position not indicated")
            journey.trace.append({"entity": COVER, "action": "close", "visible": "0%"})
            journey.assert_neighbors_unchanged(pre_close, COVER)

            pre_open = journey.entities()
            journey.tap_element("cover Open", cov_touches[0])
            wait_cover_status("100%", "Fully open")
            require(journey.selected("Open"), "fully open position not indicated")
            journey.trace.append({"entity": COVER, "action": "open", "visible": "100%"})
            journey.assert_neighbors_unchanged(pre_open, COVER)

            pre_stop = journey.entities()
            journey.tap_element("cover Stop", cov_touches[1])
            wait_cover_status("100%", "Fully open")
            journey.trace.append({"entity": COVER, "action": "stop", "visible": "100%"})
            journey.assert_neighbors_unchanged(pre_stop, COVER)

            journey.capture(f"feature-{seed}-cover", annotate=True, expected_size=size)
            journey.close_sheet()
            journey.open_sheet("Living Room", "Window Blinds", COVER)
            wait_cover_status("100%", "Fully open")
            journey.close_sheet()

    observed = journey.entities()
    for entity in (LIGHT, COVER):
        baseline.pop(entity, None)
        observed.pop(entity, None)
    require(observed == baseline, "non-target fixture entities changed across light/cover sequence")
    journey.rotate(False)


def timer_cancel_target(elements):
    for row in elements:
        if row.get("type") != "TimerLine":
            continue
        x, y, width, height = row["bounds"]
        for button in elements:
            if button.get("role") != "Button" or button.get("label") != f"Cancel · {row.get('label')}":
                continue
            cx, cy = button["center"]
            if x <= cx <= x + width and y <= cy <= y + height:
                return button
    return None


def portrait_timer_sequence(journey):
    """Create a touch timer, rotate, exercise Cancel and Undo, then reopen."""
    journey.rotate(False)
    journey.open_page("timers", "timers")
    require(journey.call("qa.snapshot")["timer_count"] == 0, "portrait timer fixture requires an empty timer list")
    journey.tap("new timer", label="New timer")
    journey.tap("start timer", label="Start")
    journey.wait(timer_count=1)
    try:
        journey.rotate(True)
        journey.open_page("timers", "timers")
        snap = journey.wait(timer_count=1, portrait=True)
        journey.capture("feature-timer-portrait-reopen", annotate=False, expected_size=(800, 1280))
        elements = journey.elements()
        button = timer_cancel_target(elements)
        rows = tuple(dict.fromkeys(tuple(e["bounds"]) for e in elements if e.get("type") == "TimerLine"))
        journey.trace.append({"viewport": [snap["viewport_width"], snap["viewport_height"]], "timer_rows": rows})
        require(bool(rows), "timer row did not render after portrait reopen")
        require(all(x >= 0 and x + w <= snap["viewport_width"] for x, _, w, _ in rows),
                f"timer row extends past the portrait viewport; row bounds={rows}")
        require(button is not None, "timer row has no visible Cancel touch target")
        # Cross a one-second countdown update while the real Cancel target is held.
        journey.tap("cancel timer in portrait", point=button["center"], hold_ms=1200)
        journey.wait(timer_count=0)
        journey.capture("feature-timer-portrait-undo", annotate=False, expected_size=(800, 1280))
        journey.tap("undo cancellation in portrait", label="Undo")
        journey.wait(timer_count=1)
        restored_cancel = timer_cancel_target(journey.elements())
        require(restored_cancel is not None, "restored timer has no visible Cancel touch target")
        journey.capture("feature-timer-portrait-restored", annotate=False, expected_size=(800, 1280))
        journey.tap("recancel restored timer in portrait", point=restored_cancel["center"])
        journey.wait(timer_count=0)
        journey.open_page("clock", "home")
        journey.open_page("timers", "timers")
        journey.wait(timer_count=0, portrait=True)
        journey.capture("feature-timer-portrait-cancelled", annotate=False, expected_size=(800, 1280))
    finally:
        journey.rotate(False)
        journey.open_page("timers", "timers")
        if journey.call("qa.snapshot")["timer_count"] == 1:
            button = timer_cancel_target(journey.elements())
            require(button is not None, "cannot clean up the fixture timer in landscape")
            journey.tap("clean up fixture timer in landscape", point=button["center"])
            journey.wait(timer_count=0)
