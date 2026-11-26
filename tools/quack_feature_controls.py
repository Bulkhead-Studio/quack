# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Feature-driven touch journeys against the silent simulator's Home fixture."""

from copy import deepcopy
import random
import time


DEFAULT_FEATURE_SEEDS = (23, 101)
CLIMATE = "climate.hall_thermostat"
FAN = "fan.bedroom_ceiling"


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

    def tap(self, name, *, label=None, element_id=None, point=None, offset=(0.5, 0.5), hold_ms=None):
        if point is None:
            target = next(
                (element for element in self.elements()
                 if (label is None or element.get("label") == label)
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
        self.open_page("settings", "quack-settings")
        orientation = "Portrait" if portrait else "Landscape"
        self.tap(orientation, label=orientation)
        self.wait(portrait=portrait, settled=True)
        self.trace.append({"orientation": orientation})

    def open_sheet(self, room, name, entity):
        self.tap(room, label=room)
        self.wait(home_room=room)
        self.tap(f"{name} tile body", label=name, offset=(0.75, 0.55))
        self.wait(home_sheet_open=True, home_sheet_entity_id=entity)

    def close_sheet(self):
        self.tap("control sheet close", element_id="MintDeviceSheet::close-touch")
        self.wait(page="home-app", home_sheet_open=False)

    def entities(self):
        return {entity["entity_id"]: entity for entity in self.call("home.list")["entities"]}

    def visible_value(self, value, element_id=None, *, min_height=0):
        return any(
            e.get("label") == value and (element_id is None or e.get("id") == element_id)
            and e["bounds"][3] >= min_height
            for e in self.elements()
        )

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
        close = (x, snap["viewport_height"] - 100) if snap["portrait"] else (12, 400)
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
    baseline = journey.entities()
    require(CLIMATE in baseline and FAN in baseline and len(baseline) > 2,
            "Home fixture must include thermostat, ceiling fan, and non-target entities")
    journey.trace.append({
        "fixture": {"temperature": temperature, "fan_percentage": initial_fan},
        "order": order,
        "start": "portrait" if starting_portrait else "landscape",
    })
    for entity, action, fields in (
        (CLIMATE, "set_temperature", {"temperature": temperature}),
        (FAN, "set_percentage", {"percentage": initial_fan}),
    ):
        status = journey.call("home.set", entity_id=entity, action=action, **fields)["status"]
        require(status == "applied", f"fixture initialization for {entity}: {status}")
    seeded = journey.entities()
    require(
        seeded[CLIMATE]["attributes"]["temperature"] == temperature
        and seeded[FAN]["attributes"]["percentage"] == initial_fan,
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
                lambda: journey.tap(f"fan speed {percentage}", label=percentage),
                percentage, element_id="MintDeviceSheet::status-txt",
            )
            journey.capture(f"feature-{seed}-fan", annotate=True, expected_size=size)
            journey.close_sheet()
            journey.open_sheet("Bedroom", "Bedroom Ceiling Fan", FAN)
            require(journey.visible_value(percentage, "MintDeviceSheet::status-txt"), "fan speed lost on reopen")
        journey.close_sheet()

    # Fixture setup may vary only the two controls exercised above.
    observed = journey.entities()
    for entity in (CLIMATE, FAN):
        baseline.pop(entity)
        observed.pop(entity)
    require(observed == baseline, "non-target fixture entities changed across the sequence")
    journey.rotate(False)


def timer_cancel_target(elements):
    rows = [el["bounds"] for el in elements if el.get("type") == "TimerLine"]
    return next((
        el for el in elements
        if el.get("id") == "GlyphButton::touch" and el.get("type") == "TouchArea"
        and any(x <= el["center"][0] <= x + w and y <= el["center"][1] <= y + h
                for x, y, w, h in rows)
    ), None)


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
