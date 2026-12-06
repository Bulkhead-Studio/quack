<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 03-airplay-music-voice-bargein
title: AirPlay Music Playback, Voice Barge-In & Clean Stop
version: 1
orientations: [landscape, portrait]
locales: [en]
modalities: [touch, media, voice, audio, layout]
tags: [airplay, music, bargein, duplex]
requires_live_voice: false
---

# AirPlay Music + Voice Barge-In

Simulates active AirPlay/music playback (`qa.music_sim` with synced lyrics), triggers a voice session + interruption/finish cycle while media is playing, and verifies zero layout collisions, zero audio clipping, and clean teardown.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "play_external_media", "kind": "music", "action": "play", "title": "Midnight Counter", "artist": "Quack Quartet", "remote_controls": true, "lyrics_open": true},
  {"type": "wait_for", "page": "airplay", "music_active": true, "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "03-music-airplay-landscape"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "qa.voice", "args": {"step": "start"}},
  {"type": "wait_for", "state": "listening", "settled": true, "timeout_ms": 3000},
  {"type": "screenshot", "name": "03-music-voice-listening"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "qa.voice", "args": {"step": "finish"}},
  {"type": "wait_for", "settled": true, "timeout_ms": 3000},
  {"type": "play_external_media", "kind": "music", "action": "stop"},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "settled": true, "timeout_ms": 3500},
  {"type": "screenshot", "name": "03-music-stopped-clock"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true}
]
```

## Pedantic Critic Rubric

- Artwork and metadata share the butter Bento card. In Lyrics mode check the current line, split layout in landscape and stacked layout in portrait. The squared volume key shows the percentage until the shared HUD opens.
- While music plays, the voice and volume bands push the player down together. Check DM Sans labels and tabular readouts for clipping, jumps or overlap. AudioTap records the interaction with the physical speaker silent.
- Stop playback and finish the voice turn. Clock returns in its selected Citrus, Alabaster, Lagoon or Night palette with the player controls dismissed.
