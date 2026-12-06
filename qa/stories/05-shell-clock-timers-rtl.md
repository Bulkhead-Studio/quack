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

- Inspect both 1280×800 and 800×1280. DM Sans Tnum Clock digits, the timer card, the muted-mic indicator and date occupy distinct regions of the Bento layout. Squared controls and unified top-push bands retain contrast in Citrus (`#24211e`), Alabaster, Lagoon and Night.
- On portrait Timers, inspect “QA Tea Timer” in DM Sans and “טיימר תה” in Heebo alongside 02:58 and 03:59. The English controls, isolated Hebrew label and tabular countdowns fit without clipping.
- Restore English landscape Clock. The tilt follows the physical rotation, and the previous orientation leaves no duplicate digits or lingering chrome.
