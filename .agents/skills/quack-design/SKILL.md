---
name: quack-design
description: Design, prototype, implement or review Quack touchscreen, iOS and web companion UI. Use for visual hierarchy, screen flows, gestures, feedback, motion, localization, palette contrast and before/after comparisons. For voice or playback diagnostics, follow quack-diagnostics.
---

<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2027 Guy Dahan -->

# Quack Design System

Start with the task a family member is trying to complete. Identify the information they need across the room, the control they reach for up close and the result they expect. Respect the requested stage. When the user asks for concepts before approval, keep proposals separate from the application. Design approval alone gives no deployment authority.

## Anchor the work

- Read `brand/tokens.json`, then the relevant components under `crates/spike-ui/ui/design/`. Use `tokens.slint` for Grid, type roles and motion, `quack-primitives.slint` and `quack-components.slint` for established controls. Trace actual routes, gesture priority, overlay visibility and dismissal in `crates/spike-ui/ui/companion.slint`. Check the Rust state producer before promising an interaction.
- For iPhone read `ios/QuackCompanion/Sources/Views/`, `Sources/DesignSystem/` in that app and `Packages/QuackKit/Sources/QuackKit/Design/`. For web use `crates/quack-agent/src/companion_web/`. Share names, device scope and state semantics across clients. Keep native navigation, text scaling and focus behavior on each platform.
- Preserve the colorful app drawer. The saturated app tiles in `QuackAppsLauncher` have a different job from the quiet Home dock. Check both orientations with `apps_use_the_citrus_shell_and_bento_tiles` and compare the full launcher in `native_app_gallery`.
- Treat existing product choices as the baseline. Apple guidance below is a lens for evaluating tradeoffs. A proposed layout, particular accent or timing in a design study stays a proposal until adopted.

## Start shared interactions with the iPhone app

For every display or web change, find the matching SwiftUI view and inspect it with its backing coordinator. Start with `QuackComponents.swift` for destination rows, segmented choices, primary buttons, slider rows and inline feedback. Carry the same meaning and visual emphasis through each client. When changing iOS, check the corresponding display state in the same pass.

| Shared task | What should feel familiar | What stays specific to the surface |
|---|---|---|
| Choose a room or setting | Leading symbol, short name, reported value, trailing chevron for navigation or checkmark for selection. Show the affected display or household before saving. | Use a sheet or a reachable list on the display and native navigation on iPhone. A read-only value needs no chevron. |
| Change a level | Keep label, value and track together. Use butter for brightness and sky for audio. Give mute its own action and respect the supported range. | Use the native iPhone slider and accessible increments. Make taps and drags easy on the larger display. |
| Talk and recover | Use a waveform and a written phase. Listening uses sky, Thinking uses butter, Speaking uses orange. Keep Stop in place and put Undo next to the confirmed outcome. | Keep captions private to the phone. Label an interruption differently if it keeps the session open. Never infer an action succeeded from a pending request. |
| Link a display | Match the room name, code grouping, expiry and next step on both ends. Use the current session and show how to recover from an expired code. | For tap pairing, show the same two groups of three digits on both screens. Approve on the display. Read digits individually, including leading zeroes. Keep QR pairing available as a separate path. |

Compare matching states side by side before calling a shared flow complete. Trace the same start, pending state, confirmation, Undo or recovery on each client that supports them. Verify the landscape and portrait display next to a phone at a narrow width with large text. Distinguish native captures from prototypes and record any platform checks that are still unavailable.

## Make the principles observable

| Principle | Quack application | Check |
|---|---|---|
| [Hierarchy and disclosure](https://developer.apple.com/design/human-interface-guidelines/layout) | Give each state one dominant reading or task. Keep the flip clock, duck and warm palettes recognizable. Group related controls and reserve strong fills for meaningful emphasis. | At thumbnail size, can you identify the task and its primary state? Are secondary actions still discoverable? |
| [Continuity](https://developer.apple.com/design/human-interface-guidelines/live-activities) | Keep the same active item identifiable across approach, rotation, overlay, dismissal and return. Preserve the selected device, media position, timer identity and scroll position. | Track a named timer alongside music, a voice reply and a second timer. Verify the intended target after their priority changes. |
| [Direct manipulation and consistency](https://developer.apple.com/design/human-interface-guidelines/gestures) | Let the finger control progress. Offer a visible alternative to hidden gestures. Use the same symbol for the same destination. | Check taps, drag cancellation, accidental side motion, back and a presence change during touch. Preserve hit areas when reducing visual weight. |
| [Feedback and recovery](https://developer.apple.com/design/human-interface-guidelines/feedback) | Distinguish pending, confirmed, unavailable and failed. Name the affected room or object. Prefer undo for reversible actions and specific confirmation for consequential ones. | Exercise a slow request, lost connection, denied action, retry and cancellation. Keep privacy, pairing and physical control safeguards visible. |
| [Adaptation](https://developer.apple.com/design/human-interface-guidelines/right-to-left) | Reflow by available width. Mirror reading order, navigation and text alignment for Hebrew. Keep time, numbers and media progression semantically ordered. | Check long Russian labels, Hebrew with embedded numbers, an empty state and the fullest supported state. |
| [Legibility](https://developer.apple.com/design/human-interface-guidelines/accessibility) | Pair a foreground with the actual surface under it. Supplement color with text or shape. Use tabular timer digits, DM Sans, Heebo and Cyrillic fallbacks on the display. | Check Citrus, Alabaster, Lagoon and Night. Test photo extremes and disabled, pressed and selected states. |
| [Motion](https://developer.apple.com/design/human-interface-guidelines/motion) | Show the origin and destination of a change. Prefer existing Motion tokens and cheap transforms. Honor still, Night, Sleep and reduced motion. | Inspect start, interrupted middle and settled frames. For live content, check that the panels have reached their final bounds while the waveform or countdown keeps updating. Verify the same final state with motion off. Measure on hardware before claiming frame rate. |

## Verify actions while the screen changes

- Start a press, refresh the data, then release. A normal clock tick or level update should preserve the gesture. If a different device, timer, track or action moves under the finger, cancel the tap. Use the same test with enough rows to scroll. Slint can delay delivering the press while a Flickable distinguishes a tap from a drag.
- Keep Undo and Cancel attached to the action the person saw. Try two similar actions in succession. Check that an expired timer loses Cancel and that releasing an old press leaves the new action alone. Check a normal tap as well. In Talk, stopping speech should leave the timer running. Ending the conversation should preserve the last useful confirmation and its Undo action.
- Check every item across a page boundary. Tapping Next and scrolling one screen should reach the same first row. Check both reading directions and leave space for the last row above fixed actions.
- Verify the controls against what the device can do now. When the sender owns playback, keep local Stop available in the player and tray. Hide Play, Pause and Seek if the sender cannot accept them. A lock needs current permission and explicit confirmation.

## Layout and contrast

Derive safe areas from the active screen. Mark physical edges, gesture regions, persistent actions and temporary overlays in each orientation. Test a pull from the bezel and a tap on Back at the same horizontal position, with and without Talk configured. On iPhone account for the system insets and keyboard. On the display, check the intersection of voice, volume and timer controls. Keep Stop reachable at the same coordinates while volume changes. Let artwork extend to the edge where it cannot obscure actions.

Work from the nearest functioning screen. Prefer existing Grid gaps, padding and nested radii. The clock shell uses 36 px landscape and 32 px portrait margins with 18 px gaps. Preserve deliberate optical corrections. Use the display's 64 px minimum touch target as the starting point and 96 px for primary actions where practical. Keep the visible icon and the touch bounds separate. These are Quack display units. Follow native sizing conventions on phones.

Run this helper from the repository root for opaque foreground/background pairs across every palette. Choose the actual color roles from the binding. For example, `Theme.timer-ink` and `Theme.level-ink` switch from fill to foreground roles in Night and Alabaster. The second and third commands check those bindings. Use 4.5 for normal text and 3 for large text or meaningful graphics as review baselines. Check composited photos, transparency and dimming on rendered frames separately.

```sh
python3 .agents/skills/quack-design/scripts/contrast.py ink_white:screen_bg butter_ink:butter
python3 .agents/skills/quack-design/scripts/contrast.py --palette citrus --palette lagoon butter:screen_bg sky:screen_bg
python3 .agents/skills/quack-design/scripts/contrast.py --palette night --palette alabaster butter_ink:screen_bg sky_ink:screen_bg
```

Exit status 1 flags a contrast failure. Exit status 2 indicates invalid input. Verify the actual countdown and pause glyph in `render_bento_shell_reference_states` as well.

## Show the change and verify

1. Inventory user-visible routes and branches for the requested scope. Include transient controls, first use, permissions, interruptions, errors and recovery where they change the decision. Group equivalent fixtures. Mark gaps explicitly.
2. Compare matching synthetic states. Label a fresh native capture, saved QA capture, source reconstruction and proposed render separately. Avoid real pairing codes, family photos, transcripts or hardware actions. For each change show what happens today, what the person would do next, the principle and the observable improvement or tradeoff.
3. Inspect display output at 1280×800 and 800×1280. Use the relevant offline tests in `crates/quack/tests/quack_ui_render.rs`, `quack_ui_v3_apps_render.rs` and `quack_touch_navigation.rs`. For the routine subset, `python3 tools/quack-routine-ui.py --out /tmp --json` saves both orientations. Check which cases it actually ran. Check the clock digits, timer progress, pause icon and title separately. Replay drags and taps on the actual widgets, including a press during a countdown update and a state change while a sheet is open.
4. In a disposable iOS Simulator, use the demo launch arguments `--demo-mode --demo-screen display --demo-palette citrus`. Repeat for the matching room, pairing or Talk state. The QuackCompanion scheme’s `-only-testing:QuackCompanionUITests` runs room, pairing and Talk journeys with demo data. Check a small screen, large text, clipped action names, keyboard reach and the lowest visible control above the tab bar. On iPad, rotate while a room edit is pending. Keep labels close to values and preserve the draft across changes in column count. Use synthetic permission states for camera, Photos and calendars.
5. For the companion website, use `node tools/test-companion-web.mjs 390 /tmp/quack-web` with local `playwright-core` and `CHROMIUM_BIN`. Repeat at 320, 800 and 1280 CSS pixels. The test intercepts requests and checks that cancelling, losing permission or letting a code expire makes no unintended change. For Board, run `board_projects_same_rows_and_steps_on_native_and_web` with `QUACK_UI_QA_DIR` set, then `node tools/test-quack-board.mjs FIXTURE_DIR CAPTURE_DIR` against its output.
6. For implementation follow the repository's AGENTS.md testing, observability and release instructions. Keep automated QA silent and offline. State what was inspected and what still needs a device. Preserve the user's current task boundary.
