<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

<p align="center">
  <a href="DESIGN.md">
    <img src="brand/quack-banner.png" width="820" alt="Quack — Open-source family voice hub" />
  </a>
</p>

<p align="center">
  <em>Invisible until it matters, and unmistakable when it does.</em>
</p>

<p align="center">
  <a href="#how-to-start"><img src="https://img.shields.io/badge/Rust-1.85%2B-dab46e?style=flat-square&logo=rust&logoColor=efe9df&labelColor=0e1016" alt="Rust 1.85+" /></a>
  <a href="docs/ui.md"><img src="https://img.shields.io/badge/UI-Slint_60_fps-efe9df?style=flat-square&labelColor=0e1016" alt="Slint 60 fps UI" /></a>
  <a href="#target-audience--reference-hardware"><img src="https://img.shields.io/badge/Linux-ARM64-efe9df?style=flat-square&logo=linux&logoColor=efe9df&labelColor=0e1016" alt="Linux ARM64" /></a>
  <a href="#main-features"><img src="https://img.shields.io/badge/Voice-Gemini_Live-dab46e?style=flat-square&logo=googlegemini&logoColor=d4ab63&labelColor=0e1016" alt="Gemini Live Voice" /></a>
  <br />
  <a href="#ethos--why-quack"><img src="https://img.shields.io/badge/Local--First-Zero_Cloud_Lock--In-82cfa9?style=flat-square&labelColor=0e1016" alt="Local-First, Zero Cloud Lock-In" /></a>
  <a href="DESIGN.md"><img src="https://img.shields.io/badge/Design-DESIGN.md-dab46e?style=flat-square&labelColor=0e1016" alt="Design Language" /></a>
  <a href="SECURITY.md"><img src="https://img.shields.io/badge/Security-SECURITY.md-82cfa9?style=flat-square&labelColor=0e1016" alt="Security Architecture" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-efe9df?style=flat-square&labelColor=0e1016" alt="GPL-3.0-or-later License" /></a>
</p>

<p align="center">
  <a href="#ethos--why-quack">Ethos</a> &nbsp;&middot;&nbsp;
  <a href="#target-audience--reference-hardware">Hardware</a> &nbsp;&middot;&nbsp;
  <a href="#project-index">Index</a> &nbsp;&middot;&nbsp;
  <a href="#main-features">Features</a> &nbsp;&middot;&nbsp;
  <a href="#how-to-start">Quick Start</a> &nbsp;&middot;&nbsp;
  <a href="#upstream-attribution--license">Upstream &amp; License</a>
</p>

---

## Ethos & Why Quack

> **Best part is no part.** Calm obsidian glass, plain household words, and local-first ownership—turning affordable Linux touchscreens into a multilingual family voice hub without cloud lock-in or noisy smart-display ads.

- **Obsidian restraint:** Idle glass stays pure `#000000` with a borderless `Inter` Light clock and zero top-bar status chrome. Indicators appear only for real live states (live camera dot, hardware mic mute, running timers). Boot plays a soft harmonic chime—never a spoken greeting.
- **Household-first clarity:** Every screen speaks in plain words (**App**, **Tool**, **Pack**, **Integration**). Protocol knobs, IP addresses, and debug switches stay off the countertop touchscreen and Phone Companion.
- **Local-first, pluggable core:** Timers, alarms, wake words, offline reflexes, Sound Packs, Photo Screen Saver, Phone Companion PWA, and encrypted backups run on the device. Voice models, cameras, music, calendars, and Home Assistant plug in through narrow Rust traits configured in private TOML with `${ENV_VAR}` secrets.
- **Deterministic Rust guardrails:** Voice transcripts and AI tool calls are treated as untrusted input. Rust enforces caller principals, family-safe checks, and smart-home safety gates (`Gate::Never` on locks, alarms, doors, gates, and cameras; `Gate::Confirm` on covers and valves) before any action runs.

```mermaid
flowchart LR
    subgraph device["Linux Touchscreen Appliance · 2 GB RAM"]
        direction TB
        agent("Quack Agent · 18 Tools<br/>Rust Gates · SQLite")
        audio("MixBus · Wake · Reflexes<br/>100% Local Audio")
        ui("Slint UI · 60 fps<br/>1280×800 / 800×1280")
        media("WPE Canvas · Companion<br/>AirPlay · btproxy")
    end

    subgraph external["Optional Integrations"]
        direction TB
        voice("Gemini Live / System-2")
        ha("Home Assistant")
        cams("RTSP / go2rtc / HTTP NVR")
        phone("Phone Companion<br/>LAN PWA · iOS")
    end

    agent <--> voice
    agent <--> ha
    ui <--> cams
    media <--> phone

    classDef core fill:#0e1016,stroke:#d4ab63,stroke-width:1.5px,color:#efe9df
    classDef opt fill:#171920,stroke:#6ec49c,stroke-width:1.25px,color:#efe9df
    class agent,audio,ui,media core
    class voice,ha,cams,phone opt
    style device fill:transparent,stroke:#8a8479,stroke-width:1.2px
    style external fill:transparent,stroke:#8a8479,stroke-width:1.2px,stroke-dasharray:4 3
```

---

## Target Audience & Reference Hardware

Quack is built for families, self-hosters, and hardware tinkerers who want a fast, private countertop voice appliance that works immediately out of the box—**standalone with no Home Assistant required**, or **paired with Home Assistant** via standard WebSocket/REST, Wyoming, and built-in MCP (zero add-ons, zero MQTT).

- **Linux-first, multi-board architecture:** Targets Linux touchscreen appliances broadly over standard kernel subsystems (`DRM/KMS` / `fbdev`, ALSA, `evdev`, `sysfs` / IIO, kernel HCI `btproxy`, `libcamera` / V4L2, `SLINT_SCALE_FACTOR`) and a declarative `[quack.orientation]` (`BoardOrientationProfile`) config—no vendor SDKs or board-specific branches in core crates.
- **Reference Board #1 — Lenovo ThinkSmart View (`CD-18781Y`):** Snapdragon `msm8953` / Adreno 506, 2 GB RAM, 8″ `800×1280` panel, Bosch `bma253` accelerometer, `VCNL4200` proximity & ambient sensor, hardware mic switch, and physical camera shutter (`SW_CAMERA_LENS_COVER`) running [thinksmart-view-debian](https://github.com/m0s4ik/thinksmart-view-debian).

| Mode | Requirements | Best For |
|---|---|---|
| **Standalone Counter Hub** | Linux touchscreen + private TOML + optional voice API key | Instant clock, voice, timers, Sound Packs, Play games, AirPlay, Photos, Cameras |
| **Home Assistant Companion** | Add `[home_assistant] url` or scan on-screen QR | Governed smart-home voice control, dashboards, calendars, presence, nightly backups |
| **Desktop & Docker Simulator** | Rust 1.85+ (or Docker for `./tools/quack-sim.sh e2e`) | Developing, theming, and running 0 dB automated visual QA without physical hardware |

---

## Project Index

| Path | Description |
|---|---|
| [`DESIGN.md`](DESIGN.md) | Visual, typography, color, motion, startup choreography, and sonic brand standards |
| [`SECURITY.md`](SECURITY.md) | Threat model, 5-layer defense-in-depth architecture, and contributor security checklist |
| [`brand/`](brand/) | Canonical [`tokens.json`](brand/tokens.json), Pure Monolith Duck SVGs, hero banner, avatar, and startup rig |
| [`docs/design.md`](docs/design.md) | Core body architecture, audio pipeline, and 2 GB RAM resource discipline |
| [`docs/ui.md`](docs/ui.md) | Quiet-desk screen layout, typography scale, and UI state specification |
| [`docs/cameras-plugins.md`](docs/cameras-plugins.md) | Declarative multi-source Cameras and open HTTP plugin contract (Scrypted, Frigate, UniFi Protect) |
| [`docs/companion-tailscale.md`](docs/companion-tailscale.md) | Optional end-to-end HTTPS Phone Companion access via `tailscale serve` |
| [`docs/ha-backup-automation.md`](docs/ha-backup-automation.md) | Client-side encrypted `.quack-backup` archives with zero-churn `ETag` Home Assistant pulls |
| [`ios/QuackCompanion/README.md`](ios/QuackCompanion/README.md) | Thin native iOS 17+ Companion shell (Bonjour discovery, iCloud PhotoKit, EventKit, Keychain) |
| [`packaging/README.md`](packaging/README.md) | Device installer, systemd sandboxing, `nftables` rules, `btproxy`, and OTA updates |
| [`AGENTS.md`](AGENTS.md) | Contributor & coding-assistant handbook, architecture invariants, and 0 dB visual QA workflow |

### Workspace Crate Map

| Crate | Responsibility |
|---|---|
| `crates/home-companion` | Body: state machine, Slint UI driver (`fbdev`/`gpu`/`window`/`headless`), auto-presence, auto-orientation, timers, AirPlay, WPE webview/canvas bridge |
| `crates/quack-agent` | Pure-Rust `adk-rust` voice runtime, Slim Voice Facade, governed Tool Registry, SQLite FTS5 Pack index, Web Companion PWA, backups, loopback MCP (`:8765`), `quackctl` |
| `crates/spike-ui` | Native Slint screens, obsidian tokens, and 60 fps components (`1280×800` & `800×1280`) |
| `crates/audio` | Single-owner `MixBus`, ALSA/`cpal` I/O, 0 dB `AudioTap` QA lease, pulsed FMCW ultrasonic sonar |
| `crates/character`, `crates/locale` | Character Packs, Option 1B streaming Animated WebP rig engine (`rig.rs`), UI locales |
| `crates/wakeword`, `crates/reflex` | On-device multi-slot wake-word engine (`microWakeWord` / `rustpotter`) and offline Vosk reflexes |
| `crates/brain`, `crates/wyoming` | Optional Home Assistant Wyoming satellite server and MCP brain bridge |
| `crates/webview-proto`, `webview-viewer`, `webview-fake` | WPE WebKit helper protocol (v3 Canvas + Home Assistant view) |

---

## Main Features

### Calm Glass, Auto-Portrait & Built-In Presence
- **Borderless clocks & obsidian dock:** `Inter` Light default clock (`QuackMinimalClock`) with a hairline obsidian pill dock, plus 60 fps animated `Flip` split-flap, `Analog`, and bedroom-safe still `Night` faces.
- **Auto-Portrait (`1280×800` ↔ `800×1280`):** Pure-Rust accelerometer stance classifier (`BoardOrientationProfile`) with hysteresis, dwell, and flat/shake rejection for UI and front camera.
- **Camera-free Auto-Presence:** Combines 16-bit `VCNL4200` IR Active Force sensing with pure-Rust pulsed FMCW ultrasonic sonar (`18.5–21.5 kHz` via `MixBus`) for 4-state `Away` / `Room` / `Near` / `Wave` wake, approach glance, and Sleep lockout.

### Multilingual Voice & Offline Reflexes
- **Gemini Live + Slim Voice Facade:** Direct **English, Hebrew (RTL), and Russian** voice through an 18-tool consolidated Voice Facade (`~6.1 KB` wire schema) with concurrent tool cancellation, `VoiceInbox` idle delivery, and pluggable System-2 providers (`Gemini`, `OpenAI`-compatible, `Anthropic`, HTTP plugin).
- **Local Wake Words & Reflexes:** Multi-slot on-device wake words and offline Vosk grammar handle timers, alarms, time, volume, and media instantly—even without Wi-Fi.

### Characters, Packs & Interactive Play
- **Option 1B Streaming WebP Character Rigs:** Security-hardened rig engine (`crates/character/src/rig.rs` + `web/rig-player.js`) streaming transparent Animated WebP clips within 2 GB RAM budgets, presence-driven Family Gathering scenes, and `< 1.8 s` chime-only boot choreography.
- **Quack Voices & Sounds Packs:** Local SQLite FTS5 catalog (`packs/packs-catalog.toml`) for ambient soundscapes, kid audio, and custom packs by tap or voice.
- **Interactive WPE Canvas & Play Mini-Games:** On-demand sandboxed WPE WebKit Canvas (`0 MiB` idle teardown, strict CSP) running offline Mint kid mini-games (quizzes, memory grids, spotlight stories) plus creative generation.

### Home Control, Cameras, Photos & Media
- **Governed Home Control:** Optional Home Assistant integration with deterministic Rust safety gates (`Gate::Never` on locks, alarms, doors, gates, and cameras; `Gate::Confirm` on covers and valves; `Undo` cards for lights and switches).
- **Multi-Source Cameras & Photo Screen Saver:** Declarative camera wall across RTSP/ONVIF, Home Assistant, `go2rtc`, and open HTTP plugins ([`docs/cameras-plugins.md`](docs/cameras-plugins.md)) with `MixBus` Solo/Hold-to-Mix audio and fail-closed hardware shutter gates, plus a multi-source Photo Screen Saver with EXIF stripping, Hide/Undo, and *On This Day*.
- **AirPlay, Music & YouTube:** AirPlay audio and hardware-decoded screen mirroring (`UxPlay`), multi-source Music with synced lyrics, and YouTube TV (`wpe_tv` / DIAL).

### Phone Companion, Linked Units, Backups & BLE Proxy
- **Embedded Local Web Companion PWA (`:8080`) + Thin iOS 17+ Shell:** Zero-cloud LAN companion with QR tap-to-approve pairing and optional `tailscale serve` HTTPS ([`docs/companion-tailscale.md`](docs/companion-tailscale.md)). The native iOS shell ([`ios/QuackCompanion`](ios/QuackCompanion/README.md)) adds Bonjour discovery, incremental iCloud PhotoKit sync, EventKit calendar/birthday sync, and Keychain auth.
- **Linked Units & Encrypted Backups:** Connect displays across **My Home** and **Linked Homes** for shared family events, and protect settings, accounts, and packs with client-side `AES-256-GCM` `.quack-backup` archives and zero-churn `ETag` pulls ([`docs/ha-backup-automation.md`](docs/ha-backup-automation.md)).
- **Always-On `btproxy` (BLE / Matter-BLE):** Sandboxed kernel HCI Bluetooth proxy (`TCP 6053`, LAN-scoped `nftables`) running continuously on `hci0`.

---

## How to Start

### 1. Clone & Run the Simulator

```sh
git clone https://github.com/Guydada/quack.git
cd quack

# Interactive desktop window (uses your machine's mic and speaker)
cargo run -p home-companion -- --simulator

# Headless render check (zero audio, writes a single frame and exits)
cargo run -p home-companion -- --renderer headless --state home --exit-after 3 --screenshot /tmp/quack-home.png

# Full 0 dB Docker simulator E2E suite (all Apps, landscape + portrait)
./tools/quack-sim.sh e2e
```

### 2. Configure Private TOML & Secrets

Keep household configuration in `/etc/home-companion/home-companion.toml` (or `~/.config/home-companion/home-companion.toml` in simulator mode) and credentials strictly in a `0600` environment file (`/etc/home-companion/quack-secrets.env`):

```sh
umask 077
cat <<'EOF' > /etc/home-companion/quack-secrets.env
GEMINI_API_KEY=replace-with-your-key
EOF
```

```toml
version = 1

[quack]
enabled = true
api_key_env = "GEMINI_API_KEY"
companion_enabled = true
companion_bind = "0.0.0.0:8080"
companion_name = "Kitchen"

[quack.locale]
ui_language = "en"
spoken_languages = ["en", "he", "ru"]
follow_spoken_language = true

# Optional: omit for standalone operation, or connect an existing Home Assistant
# [home_assistant]
# url = "http://ha.example:8123"
```

Validate your configuration at any time:

```sh
cargo run -p home-companion -- check-config --config /etc/home-companion/home-companion.toml
```

### 3. Build for ARM64 & Deploy

Cross-compile for a 64-bit ARM Linux appliance (such as the Lenovo ThinkSmart View on Debian 13 arm64):

```sh
cargo build --release --target aarch64-unknown-linux-gnu \
  -p home-companion --no-default-features --features fbdev,gpu

# Package a full device release bundle (see packaging/README.md)
./tools/release/build-bundle.sh 0.3.1
```

### 4. Pair Your Phone Companion

1. On the Quack touchscreen, open **Settings → Phone Companion** to display the pairing QR code.
2. Scan it from your phone browser on the same Wi-Fi (or open `http://192.0.2.10:8080`)—or open [`ios/QuackCompanion`](ios/QuackCompanion/README.md) for automatic Bonjour discovery.
3. Confirm the 6-digit code and tap **Approve** on the display. Add to Home Screen for the full-screen PWA, or follow [`docs/companion-tailscale.md`](docs/companion-tailscale.md) for optional remote HTTPS.

---

## Upstream Attribution & License

Project Quack is a fork and evolution of Andrea Mattera's [**`m0s4ik/home-companion`**](https://github.com/m0s4ik/home-companion) and builds on [**`thinksmart-view-debian`**](https://github.com/m0s4ik/thinksmart-view-debian). We are grateful to Andrea Mattera for pioneering the lightweight Rust body, Slint UI foundation, Wyoming satellite, offline Vosk reflexes, AirPlay integration, and the reference Alfred character kit.

- **Project Quack & `home-companion`:** Licensed under [**GPL-3.0-or-later**](LICENSE).
- **Reference Character (`characters/alfred`):** CC0-1.0. Note the upstream Piper dataset caveat on the `basta` and `stop_alfred` stop-word models (non-commercial use only; see [`characters/alfred/stopword/README.md`](characters/alfred/stopword/README.md) if retraining for commercial builds).
- **Core Open-Source Components:** [Slint](https://slint.dev) (GPL-3.0), [UxPlay](https://github.com/FDH2/UxPlay) (GPL-3.0), [femtovg](https://github.com/femtovg/femtovg) (MIT/Apache-2.0), [Vosk](https://alphacephei.com/vosk) (Apache-2.0), TensorFlow Lite Micro (Apache-2.0), [`btproxy`](https://github.com/yuzi-co/btproxy), and modular `adk-rust` crates.

<br />

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="brand/quack-mark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="brand/quack-mark-dark.svg" />
    <img src="brand/quack-mark.svg" alt="Quack" width="36" />
  </picture>
</p>

<p align="center">
  <sub>An independent open-source project, not affiliated with Home Assistant, Lenovo, Google, or Apple.</sub>
</p>
