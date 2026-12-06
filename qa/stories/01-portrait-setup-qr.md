<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 01-portrait-setup-qr
title: Portrait Setup, Screen Saver QR Modal & Clean Restore
version: 1
orientations: [portrait, landscape]
locales: [en]
modalities: [touch, visual, layout]
tags: [portrait, screensaver, qr, settings, regression]
requires_live_voice: false
---

# Portrait Setup & Zero-Typing QR Modal

Verifies that navigating from Clock to Apps -> Settings -> Screen Saver in `800x1280` Portrait renders the `+ Add Album` QR modal with zero clipped buttons, returns cleanly to Clock/Settings on dismiss, and remains blocker/major-free across orientation flips.

## Steps

```json
[
  {"type": "orientation", "mode": "portrait"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": true, "settled": true, "timeout_ms": 4000},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "app.open", "args": {"app": "settings"}},
  {"type": "wait_for", "page": "quack-settings", "portrait": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "01-portrait-settings"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "act", "action": "tap", "label": "Set Up"},
  {"type": "wait_for", "screensaver_setup_open": true, "settled": true, "timeout_ms": 3500},
  {"type": "act", "action": "tap", "label": "+ Add Album"},
  {"type": "wait_for", "screensaver_qr_open": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "01-portrait-qr-modal"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "act", "action": "tap", "label": "Done"},
  {"type": "wait_for", "screensaver_qr_open": false, "settled": true, "timeout_ms": 3500},
  {"type": "act", "action": "tap", "label": "Back"},
  {"type": "wait_for", "screensaver_setup_open": false, "settled": true, "timeout_ms": 3500},
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": false, "settled": true, "timeout_ms": 4000},
  {"type": "screenshot", "name": "01-landscape-clock-restored"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true}
]
```

## Pedantic Critic Rubric

- At 800×1280 the Settings Bento cards fit the viewport. DM Sans labels and hints fit inside their squared Zero-Pill keys.
- On Add Album, the centered white QR plate retains a clear quiet zone on Citrus (`#24211e`), Alabaster, Lagoon and Night. The instructions and Done key stay visible.
- Dismiss setup and check that the chosen Clock face, date and Home Dock return. A voice or volume band pushes the content down and retracts cleanly.
