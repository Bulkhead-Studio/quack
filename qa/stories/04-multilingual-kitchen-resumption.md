<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 04-multilingual-kitchen-resumption
title: Multilingual EN/HE/RU Household Voice & Session Continuity
version: 1
orientations: [landscape]
locales: [en, he, ru]
modalities: [voice, audio, layout, locale]
tags: [multilingual, hebrew, russian, rtl, resumption]
requires_live_voice: false
---

# Multilingual Household Switching & Resumption

Exercises rapid `en -> he -> ru -> en` locale/voice turns across kitchen conditions, verifying RTL Hebrew glyph parity, Cyrillic Russian rendering, and zero layout collisions across the docked Voice bar.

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

- Hebrew RTL labels and Russian Cyrillic glyphs render crisply with Noto Sans / Noto Sans Hebrew / Noto Sans Cyrillic with zero tofu boxes, zero clipping, and proper RTL alignment.
- Spoken/scripted turns answer in the user's matching household language (`en`, `he`, or `ru`) with zero out-of-household language drift, zero `<speech>`/control-token leaks, and concise calm phrasing.
- Top-bar Voice status never obscures Clock typography or leaks ambient character chrome onto the Clock.
