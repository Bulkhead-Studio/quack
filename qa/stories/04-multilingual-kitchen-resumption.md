<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 04-multilingual-kitchen-resumption
title: Docked Voice Bar Layout in English, Hebrew and Russian
version: 1
orientations: [landscape]
locales: [en, he, ru]
modalities: [layout, locale]
tags: [multilingual, hebrew, russian, rtl, scripted]
requires_live_voice: false
---

# Scripted multilingual Voice bar

The offline script supplies both sides of each conversation through `qa.voice_turn`. Inspect the docked Voice bar at each locale change and compare the captured Hebrew and Russian captions.

## Steps

```json
[
  {"type": "orientation", "mode": "landscape"},
  {"type": "locale", "ui_language": "en", "spoken_languages": ["en", "he", "ru"]},
  {"type": "mcp", "tool": "app.open", "args": {"app": "clock"}},
  {"type": "wait_for", "page": "home", "settled": true, "timeout_ms": 3000},
  {"type": "speak_audio", "text": "Are there any active kitchen timers?", "reply": "No active timers in the kitchen right now.", "lang": "en"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "locale", "ui_language": "he", "spoken_languages": ["en", "he", "ru"]},
  {"type": "speak_audio", "text": "יש טיימרים פעילים במטבח?", "reply": "אין טיימרים פעילים במטבח כרגע.", "lang": "he", "end_conversation": false},
  {"type": "screenshot", "name": "04-multilingual-he"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "qa.voice", "args": {"step": "finish"}},
  {"type": "wait_for", "state": "home", "settled": true, "timeout_ms": 2500},
  {"type": "locale", "ui_language": "ru", "spoken_languages": ["en", "he", "ru"]},
  {"type": "speak_audio", "text": "Есть активные таймеры на кухне?", "reply": "Сейчас на кухне нет активных таймеров.", "lang": "ru", "end_conversation": false},
  {"type": "screenshot", "name": "04-multilingual-ru"},
  {"type": "audit_layout", "assert_zero_blockers": true, "assert_zero_majors": true},
  {"type": "mcp", "tool": "qa.voice", "args": {"step": "finish"}},
  {"type": "locale", "ui_language": "en", "spoken_languages": ["en", "he", "ru"]},
  {"type": "wait_for", "state": "home", "settled": true, "timeout_ms": 2500}
]
```

## Pedantic Critic Rubric

- Check the supplied Hebrew reply in Heebo, aligned to the right, and the Russian reply in DM Sans. Mixed-language names and DM Sans Tnum digits keep their reading order without clipping or missing glyphs.
- The docked voice band pushes the Bento Clock down throughout both turns. Captions, squared action keys and Clock digits stay legible on Citrus (`#24211e`), Alabaster, Lagoon and Night.
- Returning to the kitchen session restores its language, leaves the Clock unobscured and retracts the voice band without a flash.
