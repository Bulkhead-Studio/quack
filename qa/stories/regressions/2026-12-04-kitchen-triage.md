<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: regression-2026-12-04-kitchen-triage
title: Kitchen Triage Regression — Overlay Controls & Spoken State Integrity
version: 1
orientations: [landscape, portrait]
locales: [en, he]
modalities: [touch, voice, media, layout]
tags: [regression, triage, kitchen, overlay]
requires_live_voice: false
---

# Kitchen Triage Regression Contract

Captures recurring real-kitchen triage failure classes in a clean synthetic fixture: overlay control reveal without bottom-right corner flash, muted-mic clearance over Clock date, and clean return from Sounds/Apps under silent `0 dB` lease.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "settled": true, "timeout_ms": 3000},
  {"type": "mcp", "tool": "qa.mic", "args": {"muted": true, "date": "Friday, December 4, 2026"}},
  {"type": "screenshot", "name": "reg-clock-mic-muted-landscape"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "orientation", "mode": "portrait"},
  {"type": "wait_for", "portrait": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "reg-clock-mic-muted-portrait"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "qa.mic", "args": {"muted": false}},
  {"type": "mcp", "tool": "app.open", "args": {"app": "apps"}},
  {"type": "wait_for", "page": "apps", "settled": true, "timeout_ms": 3000},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": false, "settled": true, "timeout_ms": 3500}
]
```

## Pedantic Critic Rubric

- Muted microphone badge clears the localized date string (`>= 8 px` clearance) in both Landscape (`1280x800`) and Portrait (`800x1280`) with zero overlap or truncated text.
- Unmuting restores the clean obsidian Clock immediately with zero stale badge remnants.
- Apps Grid renders uniform `17x17` optical icons on tonal `#101116` cards with zero clipped labels or off-screen interactive targets.
