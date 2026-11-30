<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Project Quack Ethos & Operating Philosophy (`ETHOS.md`)

Non-inferable product taste, decision hierarchy, and boundaries for humans and agents working on Project Quack. Read on demand when making product, UX, architecture, or scope decisions.

---

## 1. Core Design Philosophy

1. **Best part is no part.** Delete unnecessary layers, flags, toggles, and prose docs. Reuse proven upstream Linux and open-source primitives (`DRM/KMS`, ALSA, `evdev`, `libcamera`, `UxPlay`, `btproxy`, `adk-rust`, WPE WebKit) instead of reinventing them.
2. **Invisible until it matters, unmistakable when it does.** Countertop glass defaults to pure `#000000` obsidian with a calm clock and zero idle chrome. Indicators exist strictly for live physical reality (green dot only while the camera streams, mute badge only when hardware mics are cut, running timer glance). Boot plays a soft chime—never a spoken greeting.
3. **Zero-coaching household calm.** Any adult, child, or guest walks up, speaks naturally, and succeeds on the first try. Never expose protocols, IP addresses, API keys, language pickers, Bluetooth toggles, or debug switches on the touchscreen or Phone Companion.
4. **Plain household vocabulary.** Every user-facing surface uses only four concepts: **App**, **Tool**, **Pack**, **Integration**.
5. **Engineering excellence & evaluation-driven craft.** Never settle for brittle hacks or unverified code. Back every agentic, visual, or performance claim with deterministic evals (`quackctl eval`, `./tools/quack-eval.py`, two-layer `0 dB` visual E2E, hardware frame/RSS budgets).

---

## 2. Household Experience Bar

The household clock, Talk, and Home work on a fresh unit with no art packs. A creator can supply art for an invited activity. When the activity ends, the appliance returns to the previous screen and keeps its usual voice.

- **Seamless multilingual voice (EN / HE / RU):** Automatic language detection and code-switching with zero language toggle. Must handle short words, accented speech, child voices, and full Hebrew RTL layouts cleanly.
- **Latency feel:** Immediate wake feedback; **p95 < 2 s** end-of-speech to ordinary home action or cached sound; warm generation target **5 s** (surface calm progress if longer).
- **Unified Picture + Sound contract:** One canonical subject across image, label, and audio. Always render **first frame before audio starts** and keep the visual up during playback/replay. Newer requests preempt in-flight work. `"Again"` replays exact clip; `"different"` swaps take (or creates if none left); `"make a new one"` bypasses cache. Never silently substitute a wrong subject on miss—ask one short clarification. Prefer real photos for real-world subjects, illustrations for fictional ones, and mark generated takes (`✦`).
- **Offline resilience:** Local **Stop**, **Mute**, **Replay**, timers, pinned Sound Packs, offline Games templates, and touch controls must work even when Wi-Fi or cloud voice is down, with a calm offline indicator and automatic reconnect.
- **Audio ownership:** Stop or duck spoken voice before playing effects; never talk over active effects or leave orphaned playback after barge-in.
- **Strict family safety & privacy:** Local wake detection; cloud audio opens only on wake or tap; no raw recordings or verbatim transcripts persisted by default; strict deterministic family-safe gates across voice, search, and generated media.
- **Multi-unit isolation:** Units in one home may opt into wake arbitration or Pack sharing; units in separate homes (e.g., relatives without Home Assistant) stay strictly isolated and boot cleanly straight from Wi-Fi to Clock.

---

## 3. Agentic-First Workflow Decisions

- For new or materially changed workflows, start from **goal + current authoritative facts + eligible actions**. Consider letting a configurable `DecisionProvider` choose, observe the result, and choose again rather than growing brittle rule trees.
- **Defend every hardcoded workflow rule** in the commit/PR rationale: state what it decides and why code owns it (safety/policy guarantee, explicit user instruction, single eligible action, offline/latency constraint, or measured accuracy/cost superiority).
- **Deterministic Rust owns execution & safety:** Permissions, caller principals, consent, state transitions, resource/time bounds, readback, and cancellation stay in Rust. Models exercise judgment only among already-eligible actions with a bounded budget and deterministic local fallback.
- Send current facts once (never ask a model to reconcile stale preferences). Evaluate every workflow or provider change with `quackctl eval` and `./tools/quack-eval.py`, counting wrong accepted actions—including high-confidence mistakes.

---

## 4. Open-Source Decoupling & Pluggable Core

- **Public `quack` stays 100% clean:** Zero personal data, family names, household entity IDs, real LAN IPs, or homelab paths in code, tests, fixtures, or skills (enforced by `./tools/check-private.sh`). Keep only generic `characters/alfred/` in public releases.
- **Protocol-first, pluggable traits:** Never hardcode vendor SDKs or single-backend assumptions in core crates. Define narrow Rust traits (`CameraProvider`, `MusicProvider`, `PhotoProvider`, `BackupProvider`, `System2Provider`, `HomeAdapter`, `BoardProfile`), declare sources in private TOML (`[[quack.<domain>.sources]]` with `${ENV_VAR}` secrets), and expose open HTTP/MCP plugin contracts.
- **Linux-first multi-board target:** Treat Lenovo ThinkSmart View as Reference Board #1 behind `BoardProfile` and standard Linux ABIs—never hardcode board GPIOs or paths into core app crates.

---

## 5. Explicit Non-Goals (Do Not Re-Introduce)

- **No WhatsApp or personal chat digests** on a shared household countertop screen.
- **No Bluetooth UI toggles or A2DP audio casting** (`btproxy` runs silently on kernel HCI; AirPlay + Music Providers handle audio).
- **No impersonating first-party AI CLI OAuth clients** (Codex, Claude Code, Gemini CLI) or building a general multi-Google-account OAuth stack (use HA calendars / `.ics` feeds; isolate Google Drive strictly to optional `drive.file` backups).
- **No Home Assistant lock-in** (no Wyoming/HA Assist in Quack voice loop, no required add-ons, no MQTT, no Lovelace webview bloat).
- **No standalone Alarm keypad, Home Assistant dashboard clone, Internet Radio/Sendspin player, or Shopping List app** in core v1.
- **No prose `docs/` directory or static hand-maintained charts:** If Quack ships as a product, human docs are compiled automatically from Git (code + schemas + root constitutional files + skills) and served via a grounded Quack Docs Agent, auto-compiled `/llms.txt` static reference, and installable `SKILL.md` / MCP surfaces.
