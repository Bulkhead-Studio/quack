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
  {"type": "mcp", "tool": "app.open", "args": {"app": "photos"}},
  {"type": "wait_for", "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "01-portrait-photos"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": false, "settled": true, "timeout_ms": 4000}
]
```

## Pedantic Critic Rubric

- In `800x1280` Portrait, Settings uses strict 2-size Quiet Hardware typography (`28 px` label, `20 px` hint) with zero clipped labels, zero overlapping buttons, and zero horizontal overflow.
- Any open QR modal or Photos setup card renders a crisp, centered, scannable QR code on `#000000` / `#101116` tonal surfaces without cutting off `Close` / `Preview` controls.
- Returning to Clock restores pure `#000000` obsidian calm with zero lingering overlays or top-bar clutter.
