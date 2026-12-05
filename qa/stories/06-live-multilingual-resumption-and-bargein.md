<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
---
id: 06-live-multilingual-resumption-and-bargein
title: Live multilingual timer recall and interruption during playback
version: 1
orientations: [landscape]
locales: [en, he, ru]
modalities: [audio, voice]
tags: [resumption, barge-in, multilingual]
requires_live_voice: true
---

# Live multilingual recall and interruption

Run the recorded speech through the silent appliance. After the idle gap, the Hebrew reply must recall the timer from the English turn. In a second encounter the wake detector hears its wake phrase over music. Interrupt the Russian counting reply with an English request to stop playback.

## Steps

```json
[
  {"type":"live_voice_session","session":{"id":"live_timer_recall","turns":[
    {"id":"set","expected_lang":"en","prompt_text":"Set a seven minute timer called pasta.","expected_tool":"timer","expected_tool_args":{"action":"set","duration_secs":420}},
    {"id":"recall","expected_lang":"he","prompt_text":"איך קראתי לטיימר וכמה דקות ביקשתי?","idle_gap_ms_before":12000,"reconnect_with_resume":true,"require_expected_lang_script":true,"expected_output_contains_all_groups":[["פסטה","pasta"],["שבע","7"]]}
  ]}},
  {"type":"live_voice_session","session":{"id":"live_media_interrupt","background_media":true,"expected_wake":true,"pre_wake_silence_ms":500,"wake_wav_path":"crates/wakeword/fixtures/nabu/okay_nabu_lessac_plain.wav","wake_manifest_path":"crates/wakeword/fixtures/okay_nabu/okay_nabu.json","turns":[
    {"id":"count","expected_lang":"ru","prompt_text":"Посчитай медленно от одного до двенадцати вслух.","require_expected_lang_script":true},
    {"id":"stop","expected_lang":"en","prompt_text":"Stop the music.","expect_barge_in":true,"expect_silent_ack":true,"expected_tool":"media_stop"}
  ]}}
]
```

## Pedantic Critic Rubric

- Listen for the timer name and duration in the resumed reply. Check that the assistant follows the switch to Hebrew.
- Check the mixed recording for ducked music during speech, the cutoff of the counting voice on interruption, and silence after the stop. Flag any return of the interrupted speech.
- Use the continuous stereo recording to assess what reached the mixer. Isolated voice clips support comparison of accent, timbre and clipping.
