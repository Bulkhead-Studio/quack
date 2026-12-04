---
name: quack-visual-qa
description: >-
  Run two-layer 0 dB silent visual agitation, full-app E2E pre-flash gate, inline MP4
  motion proof clips, Slint element-tree inspection, simulated voice + AudioTap
  verification, and live Linux evdev + hardware telemetry validation.
---

# Two-Layer Silent Visual Agitation & E2E Validation Skill

Every UI, gesture, app, media, or voice change MUST pass Layer 1 (Headless Docker Simulator) before touching hardware, and Layer 2 (Live Hardware `evdev` + Telemetry) before handoff. Keep this skill updated whenever new regression checks are added.

## Validating a feature change

Start with the household action the change promises. Drive it through the visible control and check the resulting pixels, audio, or fixture state. For a control sheet, change a value and verify that reopening the sheet shows the new value and that neighboring devices kept their previous values. For a timer, create it in one orientation, rotate, reopen Timers and cancel the visible row by touch. For Clock, inspect the idle face, touch and approach reveals, card clearance, and return to idle in both orientations.

Use at least one fixture or starting state that exercises the changed behavior. For a bug fix, replay the same journey on the failing revision and the candidate. Save the inputs, action trace, assertion and evidence for both outcomes. Record a skipped capability separately from passing checks.

## Guardrails
1. **`0 dB` Speaker Silence by Default:** Never pass `--allow-speaker-audio` unless explicitly requested by the user. `qa.lease` engages digital zeroing in `MixBus` plus hardware amplifier shadow mute while capturing rendered audio in `AudioTap` (`.wav` + `rms_dbfs`).
2. **Simulator Gate Blocks Flashing:** Always pass `./tools/quack-sim.sh e2e` before staging binaries to hardware.
3. **Real Touch Over Teleporting:** Exercise real user journeys with `qa.ui_tree` + `qa.act` (`tap`, `swipe`, `drag`, `long_press`) in both Landscape (`1280×800`) and Portrait (`800×1280`).

## Commands

```bash
# Layer 1: Headless Docker Simulator E2E (fast parallel build, 0 dB, demo fixtures)
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e

# Layer 2: Live hardware 120 Hz evdev E2E & HW telemetry audit (over SSH loopback tunnel)
./tools/quack-e2e.py --unit01 --dispatch evdev
```

## Required Visual & Telemetry Review

- **Boot splash handoff:** Inspect both simulator stances at the first app frame, during the chime and at release. Compare the duck with the decoded firmware and framebuffer assets. The first frame has only the duck, and the later captures keep the duck in place while showing the wordmark. Use an external cold-boot recording to cover the physical stages.
- **Shell navigation:** In each orientation, tap Clock to reveal its controls, open Apps, and open Settings from its tile. Swipe right from the left edge and check that Apps returns. Swipe left from the right edge to reopen Settings. Pull down at a top corner to open the Control Tray, then swipe up from the bottom to dismiss it. Repeat to reach Clock and check that a further upward swipe leaves Clock in place. Inspect both Settings-to-Apps filmstrips for a smooth transition and absence of an overlaid Back arrow.
- **Home controls:** The simulator runs seeds `23` and `101`. They visit Bedroom and Living Room in different orders, start with different thermostat and fan values, and use the Control Tray between real orientation and device-control touches. Compare the observed backend change and the reopened sheet value. Every other entity in the fixture's Home tool listing must retain its state and attributes.
- **Room dimmer:** Drag the Kitchen light's tile slider in both orientations, then reopen that tile's sheet. The simulator's service readback omits room enrichment. Verify the observed brightness, displayed sheet value, and unchanged room order and neighboring entities.
- **Household controls:** Pull down the Control Tray in both orientations and inspect the two aligned rows. Touch Presence to open room-sensing preferences and Settings to open the full page. Reveal the Clock dock, open Apps, and verify Sounds launches from its tile. Check that Apps and Settings have no character management entry, and check Phone Companion serves the Sounds tab without runtime orientation controls.
- **Restart confirmation & persistent timers (`#32`).** In both orientations, open Restart Quack from Settings, inspect the captured dialog, tap where the Settings Back button sits behind the dialog, then cancel and verify Settings stays open. On a disposable silent simulator, create a timer via `timer.set`, confirm Restart Quack, reconnect after relaunch, reacquire the QA lease, verify the Clock, original timer `fires_at` deadline, and active timer glance pill survive (`02-restart-timer-persists`), and verify scheduled alarms similarly before cleaning up.
- **Timers after rotation:** Create a timer in landscape, use the simulator orientation fixture, and reopen Timers in portrait. Hold the visible Cancel control for 1,200 ms so a countdown update occurs during the touch. Verify the row disappears on release. Tap the visible Undo button to restore it, cancel it again with a regular tap, and reopen Timers to verify it stays cleared. Capture the Undo chip so a clipped action cannot pass unnoticed. If the check fails, clean up the simulator timer in landscape and preserve the portrait capture and row bounds.
- **Clock muted-mic clearance (`#55`).** In both `1280×800` and `800×1280`, engage `qa.mic` (`muted: true` with a long localized date string and active weather/timer pills), reveal Clock controls, capture `01c-clock-mic-off-{orientation}.png`, and assert `Microphone off` bottom + `>= 8 px` clears the Clock date top, confirming clean restoration on unmute/lease release.
- **Weather.** In each orientation, open Weather from Apps. Tap a daily row and verify the forecast fills the viewport. Switch days from the week graph. Exercise the Back button and edge swipe on separate visits. Both must restore the Weather overview. Inspect the captured daily page, then step through the hourly detail and exercise the location sheet.
- **Auto Wake:** Isolate the Clock's Near check from Morning Weather, and verify the original weather setting is restored when the QA lease ends.
- **Replays:** Pass `--feature-seed 23` to replay one sequence. With the same seed, add `--feature-negative-control` to make an opposite thermostat touch and require the backend comparison to fail. The report includes the seed and actual touch trace. These scripted decisions enforce repeatable, exact expected effects without involving a provider.
- **Unavailable hardware checks:** A skipped check appears as `status: "skipped"` with a reason in `report.json`. A missing required measurement during a live hardware run still fails.

- **Static Layout Proof:** Inspect `workflow-contact-sheet.png` (text wrapping, non-clipped bounds, 2-size Settings typography, Apps grid bounds).
- **Live conversation & Nest Hub top-bar push-down:** In both orientations, start a scripted long reply over Settings. Verify zero `Read thread` or `Stop` buttons appear on the docked `Voice bar`, and confirm tap or swipe-down (`>= 28 px`) opens the live thread sheet while swipe-up (`>= 28 px`) dismisses the docked bar cleanly (`09-voice-swipe-up-cancel-{orientation}`). Inside the live thread sheet, inspect both speakers' full turns, test backdrop tap / header swipe-up dismissal and `Keep reading`, confirm the thread survives completion and `Close` reveals Settings, and verify `Stop` from inside the thread restores Settings. Check that `Error -> swipe-up dismiss -> Listening` cleanly clears dismissal. Check the rendered Clock region is character-free in compact and expanded Talk, and verify `QuackSoundsOverlay` and `QuackScreensaverOverlay` shift cleanly 1:1 below `y = 76` without cropping (`09-voice-topbar-sounds-{orientation}`, `09-voice-topbar-screensaver-{orientation}`). The feature negative control omits Keep reading and must fail the retention assertion.
- **Quiet dismissal:** Use the closed-loop voice eval to replay a Sounds cache miss with a trailing quiet exit. Verify the entire reply reaches the silent tap and session resumption survives. Replay a standalone baby coo and verify immediate silent closure.
- **Conversation history:** On a disposable simulator, open Settings → Conversations and verify saving starts off. Opt in, complete a synthetic turn, clear it using the visible confirmation, and verify saving stays enabled. Complete another turn, switch saving off, then verify the reply and the local conversation file are gone. Never run this destructive history replay on an appliance with household data.
- **Volume:** Replay a scripted voice tool call in each orientation. Check that setting seven applies 70%, a quieter request steps down, and mute/unmute preserves the level. Inspect the full-width HUD at seven and Muted and check its entry and dismissal. The scripted turn tests the native control path. Live-language recognition requires separate microphone evaluation.
- **Media:** In both orientations open the full music player from the tray artwork, show a lyric line, then reopen a paused replacement track from the card text. For physical receiver acceptance, cast from the phone through the first moving frame, switch screens, reopen, and stop. Exercise elapsed time, duration, scrub, and ±10 seconds on seekable AirPlay HLS and verify raw mirroring exposes zero playback/seek controls (`Pause video`, `Back 10 seconds`, `Forward 10 seconds`, `Video position`) in both `1280×800` and `800×1280` (`06-airplay-mirror-controls-{orientation}`), including top-bar voice push-down while mirroring. Record the sender and receiver observations separately from loopback playback fixtures.
- **Motion Proof Video:** Inspect/embed `motion-proof.mp4` (`![Motion Proof](/tmp/quack-sim-e2e/motion-proof.mp4)`) verifying smooth Control Tray pull-down (including in Sleep Focus), zero Home switch blink or tile reordering on click, direct Sounds "cube"/next swap without grid flash-back, live AirPlay video motion, and smooth orientation transitions.
- **Hardware Telemetry (`--unit01`):** Read `hw-telemetry.json` or `report.json`'s `hw_audit` field. Missing measurements or unreadable journals fail the hardware gate.
  - Frame CPU is Linux thread CPU time around each successful LinuxKMS render/present submission. After the previous orientation transition settles, the gate times the Control Tray entrance and three real slider drags in separate windows. It requires at least 30 slider frames, zero CPU clock errors, and a maximum below 16.6 ms across both windows. The QA driver poll timer still diagnoses UI work in motion clips.
  - If frame CPU exceeds budget, inspect `timings.kms_frame_cpu_workloads` for the entrance and slider samples and `timings.kms_frame_cpu_details` for the overall worst frame. Each sample includes draw, flip-wait, EGL-swap, and present times for its worst frame, independent phase peaks, and GBM framebuffer reuse.
  - Home requires at least one loaded tile within 600 ms. Check both orientation transitions on the device. Measure rotation through submission of the new KMS frame.
  - Pre/post-tour RSS must stay below the 120 MiB budget in the v1 roadmap. The gate checks resource growth, zombie count, and journal errors since the pre-tour journal cursor.

On Clock, exercise a configured face with installed packs and legacy cast settings. Verify the idle face fills both orientations. Tap the glass, use Talk, Apps, and Home, then let the controls expire. Approach reveals controls without a proximity label. Sleep Focus stays dim. When an installed character is explicitly invited into a story, verify its illustration in both orientations and the return to the originating activity.

For the Sounds grid, hold an installed card through a periodic catalog refresh. The same card must open in full bleed on release with the expected title and a nonzero silent AudioTap.

- **Photo Screen Saver, `Photos` Apps Tile & Zero-Typing QR Setup:** Verify the `Photos` tile in the Apps Grid fits within viewport bounds with zero warnings and launches the screen saver in 1 tap (or opens Setup when 0 albums exist). Verify dismissal returns to Apps. Start Photos from Clock and verify dismissal returns to Clock. Open Settings → Screen Saver card via `qa.ui_tree` bounds, verify `QuackScreensaverSetupOverlay` (`screensaver_on_this_day`, `+ Add Album` QR modal opens a valid QR bitmap and closes cleanly), and verify on the simulator that the browser form opens through the Companion listener and the link is revoked on dismiss. Record `06-screensaver-transitions` (`Preview` enter -> left-swipe crossfade -> tap HUD -> exit with `<16.6 ms` max UI tick and zero black frames), verify bidirectional back/forward scrub, Hide/Undo toast (`Photo hidden` -> `Undo`), fuzzy voice `photos` tool match, Landscape Diptych (`1280×800`) & Portrait (`800×1280`) with `"N years ago today"` pill, and Sleep Focus suppression back to the calm Clock. On live hardware with 0 configured albums, verify Setup + QR modal open/close cleanly and explicitly skip demo-photo slide transitions while saving/restoring all `screensaver_*` settings.
- **Design Language & Brand Compliance (`DESIGN.md`):** On any UI, icon, PWA, iOS, or startup change, run `./tools/sync-brand-assets.py --check` and confirm flat single-color Pure Monolith Duck usage (zero eyes/gradients/decorations), `#000000` default glass, Quiet Hardware achromatic Warm Ivory default (`#efe9df`) with curated accent presets (zero legacy gold chrome), stillness in `Sleep` focus, and chime-only startup welcome.

## Unified Option 2.5 + V2 Workflow (`tools/quack-qa.py`)

Use `tools/quack-qa.py` alongside `quack-sim.sh qa-run` and `quack-sim.sh mcp-bridge` for contract-driven `0 dB` multimodal evaluation and strict **Generator ≠ Read-Only Fresh-Context Evaluator** separation:

1. **Strict Evaluator Isolation:** Never grade your own diff inside the generator context. Hand the rendered artifacts (`session.mp4`, `session_duplex.wav`, `contact_sheet.png`, `layout-audit.json`, `timeline.jsonl`) and the story's `## Pedantic Critic Rubric` (plus `DESIGN.md`/`ETHOS.md` anchors) to a fresh blind cross-family multimodal critic (`--critic --critic-providers gemini,openai`). Any `blocker` or `major` from any critic fails the gate.
2. **Discoverable `quack-qa` MCP + `0 dB` Silence:** Every `run` and `explore` session discovers `qa.*` via `tools/list`, acquires silent `0 dB` `qa.lease`, checks `qa.audit_layout` (`blockers == 0`, `majors == 0`), drives `qa.speak_audio` / `qa.act` / media simulators, records A/V via `qa.record_av` (falling back cleanly to `qa.record` + `qa.audio_tap`), and muxes `session.mp4` + untrimmed `session_duplex.wav`. On Apple `container`, run `./tools/quack-sim.sh mcp-bridge` to bridge `127.0.0.1` while keeping `quack` strictly loopback-bound inside the VM.
3. **Real-Pipeline Voice V2 + CAM++ Gate:** Use `python3 tools/quack-qa.py voice-bench` (invoking real Rust `live_native_duplex_v2_suite` + zero-drift 21-tool OpenAI `gpt-realtime-2.1` A/B + CAM++ `quack-speaker` 192-d or explicitly tagged `spectral_fallback` cross-turn consistency) instead of standalone `--bakeoff`.
4. **Ledger, Triage & Sanitized Harvest:** Append summaries to `~/.local/share/quack-qa/runs.jsonl` (`--ledger`), compare regressions via `diff`, inspect locally with self-contained `triage` (`triage.html` + `localStorage` checkboxes), and harvest sanitized anomalies from `voice-traces.jsonl` / journals with `harvest` (stripping all IPs, hostnames, tokens, and transcripts).

```bash
# Single-container story run with optional cross-family critic
./tools/quack-sim.sh qa-run --story 01-portrait-setup-qr --critic --out /tmp/quack-qa-run

# Direct story contract execution + local ledger & diff
python3 tools/quack-qa.py run --story all --mcp-url http://127.0.0.1:18790/mcp --ledger --out /tmp/quack-qa-run
python3 tools/quack-qa.py diff
python3 tools/quack-qa.py triage --run-dir /tmp/quack-qa-run

# Voice V2 messy multilingual + CAM++ gate (or --dry-run offline check)
python3 tools/quack-qa.py voice-bench --provider both --out /tmp/quack-voice-v2

# Budgeted autonomous UX exploration & sanitized regression harvesting
python3 tools/quack-qa.py explore --budget-steps 24 --out /tmp/quack-qa-explore
python3 tools/quack-qa.py harvest --traces-file /tmp/voice-traces.jsonl --out-dir qa/stories/regressions
```
