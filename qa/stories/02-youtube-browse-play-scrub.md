<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 02-youtube-browse-play-scrub
title: YouTube Playback Surface, Scrubbing & Orientation Continuity
version: 1
orientations: [landscape, portrait]
locales: [en]
modalities: [touch, media, visual, layout]
tags: [youtube, video, media, scrub]
requires_live_voice: false
---

# YouTube Playback & Orientation Continuity

Exercises the native YouTube surface (`qa.youtube_sim`) across Landscape and Portrait, verifying clean layout bounds, responsive transport chrome without HA webview flash-through, and complete restoration on stop.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "play_external_media", "kind": "youtube", "action": "start"},
  {"type": "wait_for", "settled": true, "timeout_ms": 3000},
  {"type": "screenshot", "name": "02-youtube-landscape"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "orientation", "mode": "portrait"},
  {"type": "wait_for", "portrait": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "02-youtube-portrait"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "play_external_media", "kind": "youtube", "action": "stop"},
  {"type": "orientation", "mode": "landscape"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "portrait": false, "settled": true, "timeout_ms": 3500}
]
```

## Pedantic Critic Rubric

- YouTube video stage occupies the viewport cleanly in both `1280x800` Landscape and `800x1280` Portrait with zero Home Assistant dashboard flash-through (`wpe_tv` retired).
- Transport/playback controls remain unobscured, properly aligned inside safe margins, and cleanly dismissed when playback stops.
- AudioTap stays strictly under the `0 dB` silent QA lease with zero clipping or stalled frame artifacts.
