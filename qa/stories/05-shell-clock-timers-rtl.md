<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 05-shell-clock-timers-rtl
title: Shell Gestures, Clock Controls, Persistent Timers & RTL Parity
version: 1
orientations: [landscape, portrait]
locales: [en, he]
modalities: [touch, visual, layout, locale]
tags: [shell, clock, timers, rtl, gestures]
requires_live_voice: false
---

# Shell Clock, Timers & RTL Layout

Creates a timer, verifies the Clock glance pill and Timers view across both `1280x800` Landscape and `800x1280` Portrait, switches to Hebrew RTL, exercises shell edge navigation, and cleans up the timer cleanly.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "locale", "ui_language": "en", "spoken_languages": ["en", "he", "ru"]},
  {"type": "mcp", "tool": "timer.set", "args": {"label": "QA Tea Timer", "duration_secs": 180}},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "settled": true, "timeout_ms": 3000},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "app.open", "args": {"app": "timers"}},
  {"type": "wait_for", "settled": true, "timeout_ms": 3000},
  {"type": "screenshot", "name": "05-timers-landscape-en"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "orientation", "mode": "portrait"},
  {"type": "locale", "ui_language": "he", "spoken_languages": ["en", "he", "ru"]},
  {"type": "mcp", "tool": "timer.set", "args": {"label": "טיימר תה", "duration_secs": 240}},
  {"type": "wait_for", "portrait": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "05-timers-portrait-he-rtl"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "timer.cancel", "args": {"id": "טיימר תה"}},
  {"type": "mcp", "tool": "timer.cancel", "args": {"id": "QA Tea Timer"}},
  {"type": "locale", "ui_language": "en", "spoken_languages": ["en", "he", "ru"]},
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": false, "settled": true, "timeout_ms": 3500}
]
```

## Pedantic Critic Rubric

- Clock face fills both `1280x800` and `800x1280` cleanly with tabular digits (`Inter Tnum`), active timer glance pill clearly legible, and zero overlap with muted-mic or date strings.
- Timers view in Portrait `800x1280` renders both English (`QA Tea Timer`) and BiDi-isolated Hebrew (`טיימר תה`) timer labels crisply alongside tabular countdown digits (`02:58`, `03:59`) with zero clipping or tofu boxes (UI chrome stays English `en.toml` by design).
- Orientation and locale restoration returns cleanly to English Landscape Clock with zero visual ghosting.
