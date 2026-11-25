---
name: quack-visual-qa
description: >-
  Run two-layer 0 dB silent visual agitation, full-app E2E pre-flash gate, inline MP4
  motion proof clips, Slint element-tree inspection, simulated voice + AudioTap
  verification, and live Linux evdev + hardware telemetry validation.
---

# Two-Layer Silent Visual Agitation & E2E Validation Skill

Every UI, gesture, app, media, or voice change MUST pass Layer 1 (Headless Docker Simulator) before touching hardware, and Layer 2 (Live Hardware `evdev` + Telemetry) before handoff. Keep this skill updated whenever new regression checks are added.

## Guardrails
1. **`0 dB` Speaker Silence by Default:** Never pass `--allow-speaker-audio` unless explicitly requested by the user. `qa.lease` engages digital zeroing in `MixBus` plus hardware amplifier shadow mute while capturing rendered audio in `AudioTap` (`.wav` + `rms_dbfs`).
2. **Simulator Gate Blocks Flashing:** `./tools/deploy-unit01.sh` enforces `./tools/quack-sim.sh e2e` before staging binaries to hardware.
3. **Real Touch Over Teleporting:** Exercise real user journeys with `qa.ui_tree` + `qa.act` (`tap`, `swipe`, `drag`, `long_press`) in both Landscape (`1280×800`) and Portrait (`800×1280`).

## Commands

```bash
# Layer 1: Headless Docker Simulator E2E (fast parallel build, 0 dB, demo fixtures)
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e

# Layer 2: Simulator-gated hardware deploy + live 120 Hz evdev E2E & HW telemetry audit
./tools/deploy-unit01.sh --qa
```

## Required Visual & Telemetry Review
- **Static Layout Proof:** Inspect `workflow-contact-sheet.png` (text wrapping, non-clipped bounds, 2-size Settings typography, character proportions, Apps grid bounds).
- **Motion Proof Video:** Inspect/embed `motion-proof.mp4` (`![Motion Proof](/tmp/quack-sim-e2e/motion-proof.mp4)`) verifying smooth Control Tray pull-down (including in Sleep Focus), zero Home switch blink or tile reordering on click, direct Sounds "cube"/next swap without grid flash-back, live AirPlay video motion, and smooth orientation transitions.
- **Hardware Telemetry (`--unit01`):** Check `report.json` `hw_telemetry` for `<16.6 ms` frame CPU, `<600 ms` Home load, pre/post-tour `VmRSS` / FD / thread stability, zero zombies, and clean `journalctl` logs (`0` panics, `0` GStreamer `not-negotiated`, `0` ALSA xruns, `0` WebSocket `1007`).
