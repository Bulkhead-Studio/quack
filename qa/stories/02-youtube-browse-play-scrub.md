<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 02-youtube-browse-play-scrub
title: YouTube Browse, Playback, Double-Tap Seek, Scrub & Back-to-Browse
version: 3
orientations: [landscape, portrait]
locales: [en]
modalities: [touch, media, video, layout]
tags: [youtube, browse, seek, scrub, hud, gestures, regression]
requires_live_voice: false
---

# YouTube Browse, Interactive Scrubbing & Back-to-Browse

Exercises real touch and swipe gestures across the native YouTube surface: 12-card Browse grid, category filtering, vertical grid scroll, card tap to play, center-tap HUD toggle, double-tap `+10s` seek chip auto-clear, scrubber drag, `800x1280` Portrait `Up Next` & transport, Clock `Now Playing` return without pausing, and `Back` to Browse.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "play_external_media", "kind": "youtube", "browse": true},
  {"type": "wait_for", "page": "youtube", "youtube_playing": false, "youtube_browse_count": {"$gte": 12}, "settled": true, "timeout_ms": 4000},
  {"type": "screenshot", "name": "02-youtube-browse"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},

  {"type": "act", "action": "tap", "label": "Kids"},
  {"type": "wait_for", "youtube_category": "Kids", "youtube_browse_count": {"$gte": 1}, "settled": true, "timeout_ms": 3500},
  {"type": "act", "action": "tap", "label": "All"},
  {"type": "wait_for", "youtube_category": "All", "youtube_browse_count": {"$gte": 12}, "settled": true, "timeout_ms": 3500},

  {"type": "act", "action": "swipe", "from": [640, 620], "to": [640, 260], "duration_ms": 260},
  {"type": "wait_for", "page": "youtube", "settled": true, "timeout_ms": 2500},
  {"type": "act", "action": "tap", "label": "Crispy Roast Potatoes & Herb Oil — Kitchen Guide"},
  {"type": "wait_for", "page": "youtube", "youtube_title": "Crispy Roast Potatoes & Herb Oil — Kitchen Guide", "youtube_playing": true, "youtube_paused": false, "settled": true, "timeout_ms": 4000},

  {"type": "act", "action": "tap", "x": 640, "y": 380},
  {"type": "wait_for", "youtube_hud_shown": false, "settled": true, "timeout_ms": 2500},
  {"type": "act", "action": "tap", "x": 640, "y": 380},
  {"type": "wait_for", "youtube_hud_shown": true, "settled": true, "timeout_ms": 2500},

  {"type": "act", "action": "double_tap", "x": 1040, "y": 380},
  {"type": "wait_for", "youtube_seek_flash": 10, "timeout_ms": 600},
  {"type": "wait_for", "youtube_position_secs": {"$gte": 10, "$lte": 14}, "youtube_seek_flash": 0, "settled": true, "timeout_ms": 2500},

  {"type": "act", "action": "double_tap", "x": 1040, "y": 380},
  {"type": "wait_for", "youtube_seek_flash": 10, "timeout_ms": 600},
  {"type": "wait_for", "youtube_position_secs": {"$gte": 20, "$lte": 25}, "youtube_seek_flash": 0, "settled": true, "timeout_ms": 2500},

  {"type": "act", "action": "tap", "label": "Forward 10 seconds"},
  {"type": "wait_for", "youtube_position_secs": {"$gte": 30}, "settled": true, "timeout_ms": 2500},

  {"type": "act", "action": "drag", "from": [400, 596], "to": [640, 596], "duration_ms": 300},
  {"type": "wait_for", "youtube_position_secs": {"$gte": 269, "$lte": 272}, "settled": true, "timeout_ms": 3000},
  {"type": "screenshot", "name": "02-youtube-landscape-playing"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},

  {"type": "orientation", "mode": "portrait"},
  {"type": "wait_for", "page": "youtube", "portrait": true, "youtube_playing": true, "settled": true, "timeout_ms": 4000},
  {"type": "act", "action": "tap", "x": 400, "y": 225},
  {"type": "wait_for", "youtube_hud_shown": false, "timeout_ms": 1200},
  {"type": "act", "action": "tap", "x": 400, "y": 225},
  {"type": "wait_for", "youtube_hud_shown": true, "timeout_ms": 1200},
  {"type": "act", "action": "tap", "label": "Forward 10 seconds"},
  {"type": "wait_for", "youtube_position_secs": {"$gte": 279, "$lte": 286}, "settled": true, "timeout_ms": 2500},
  {"type": "screenshot", "name": "02-youtube-portrait-playing"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},

  {"type": "act", "action": "tap", "label": "Five Little Ducks — Kids Sing-Along"},
  {"type": "wait_for", "youtube_title": "Five Little Ducks — Kids Sing-Along", "youtube_playing": true, "youtube_position_secs": {"$lte": 3}, "settled": true, "timeout_ms": 3500},

  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "youtube_playing": true, "youtube_receiver_active": true, "settled": true, "timeout_ms": 3500},
  {"type": "act", "action": "tap", "label": "YouTube on TV"},
  {"type": "wait_for", "page": "youtube", "youtube_playing": true, "youtube_paused": false, "youtube_hud_shown": true, "settled": true, "timeout_ms": 3500},

  {"type": "act", "action": "tap", "label": "Back"},
  {"type": "wait_for", "page": "youtube", "youtube_playing": false, "youtube_browse_count": {"$gte": 12}, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "02-youtube-back-to-browse"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},

  {"type": "orientation", "mode": "landscape"},
  {"type": "play_external_media", "kind": "youtube", "action": "stop"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "youtube_playing": false, "settled": true, "timeout_ms": 3500}
]
```

## Pedantic Critic Rubric

- Browse view renders the 12-card thumbnail grid inside a vertically scrollable viewport on `#000000` canvas (lower rows legitimately peek and fade softly into the bottom scroll edge before scrolling) with non-overlapping category tabs (`All`, `Kids`, `Music`, `Nature`) and top-left Back button (top-right Stop appears only when playback is active).
- Landscape playback renders the active 16:9 video stage (using a deterministic synthetic gradient test frame in offline headless QA) with zero lingering `+10s` seek-flash pill once settled, cleanly separated top Back/Stop/title HUD, and bottom scrubber, timestamps, circular transport buttons (`y < 748`), and Autoplay pill above the bottom swipe zone.
- Portrait `800x1280` playback renders the stacked 16:9 video stage, responsive scrubber/transport row, and legible scrollable `Up Next` queue cleanly without overlap or clipping, and returning from Back shows the scrollable Browse grid while Stop restores pure obsidian Clock.
