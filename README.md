<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

<p align="center">
  <img src="brand/quack-banner.svg" width="820" alt="Quack — Open-source family voice hub" />
</p>

<p align="center">
  <a href="#quick-start"><img src="https://img.shields.io/badge/Rust-1.85%2B-efe9df?style=flat-square&logo=rust&logoColor=efe9df&labelColor=101116" alt="Rust 1.85+" /></a>
  <a href="brand/tokens.json"><img src="https://img.shields.io/badge/UI-Slint_60_fps-efe9df?style=flat-square&labelColor=101116" alt="Slint 60 fps UI" /></a>
  <a href="os/boards/"><img src="https://img.shields.io/badge/Linux-ARM64-efe9df?style=flat-square&logo=linux&logoColor=efe9df&labelColor=101116" alt="Linux ARM64" /></a>
  <a href="DECISIONS.md"><img src="https://img.shields.io/badge/Local--First-Zero_Lock--In-3f9972?style=flat-square&labelColor=101116" alt="Local-First, Zero Lock-In" /></a>
  <a href="SECURITY.md"><img src="https://img.shields.io/badge/Security-SECURITY.md-3f9972?style=flat-square&labelColor=101116" alt="Security Policy" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-efe9df?style=flat-square&labelColor=101116" alt="GPL-3.0-or-later License" /></a>
</p>

---

**Project Quack** turns affordable 2 GB Linux touchscreens (Reference Board #1: Lenovo ThinkSmart View on Debian 13 ARM64) into a calm, local-first, multilingual (**EN / HE / RU**) family voice hub—**pure Rust + 60 fps Slint** with **WhisperWake v2** (`12 MB MIT`) wake detection, dual-mic **STFT MVDR+CDR + WebRTC AEC3** spatial audio, optional Home Assistant (with Flock-wide sync), RTSP/HTTP cameras, AirPlay, Music, native `libmpv` YouTube, curated `v3.0` Sound Packs, Photo Screen Saver, encrypted backups, and a Phone Companion PWA + **100% native SwiftUI iOS Companion app** (`ios/QuackCompanion`).

## Quick Start

```sh
git clone https://github.com/Bulkhead-Studio/quack.git
cd quack

# 1. Interactive desktop simulator
cargo run -p quack -- --simulator

# 2. Headless screenshot check (desktop simulator config, no window)
cargo run -p quack -- --simulator --renderer headless --state home --exit-after 3 --screenshot /tmp/quack-home.png

# 3. Full 0 dB Docker simulator visual E2E suite (landscape + portrait)
./tools/build-builder-image.sh   # one-time build of quack-gate2-builder:trixie (linux/arm64)
./tools/quack-sim.sh e2e
```

Minimal private config (`/etc/quack/quack.toml`, secrets in `0600` `/etc/quack/quack-secrets.env`):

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
```

Validate config: `cargo run -p quack -- check-config --config /etc/quack/quack.toml`.
Build ARM64 release: `./tools/quack-cargo.sh build-device --release` (or `./tools/release/build-bundle.sh [version]` for full device bundles; see [`packaging/INSTALL.md`](packaging/INSTALL.md)).

## Source-First Knowledge Map (No Prose `docs/`)

Code, Rust schemas, [`brand/tokens.json`](brand/tokens.json), [`os/boards/`](os/boards/), and [`tools/check-invariants.py`](tools/check-invariants.py) are the source of truth. Only minimal root docs remain:

| Path | Role |
|---|---|
| [`AGENTS.md`](AGENTS.md) | Minimal contributor/agent commands and non-automatable rules |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Contributor setup, MIT/GPL license firewall, and PR checklist |
| [`DECISIONS.md`](DECISIONS.md) | Append-only ledger of architectural decisions and rejected alternatives |
| [`SECURITY.md`](SECURITY.md) | Security control pointers and vulnerability reporting policy |
| [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) | Consolidated licenses, upstream attribution, models, and fonts |
| [`packaging/INSTALL.md`](packaging/INSTALL.md) | Release bundle installation, pairing, and upgrade steps |
| [Voice diagnostics](.agents/skills/quack-diagnostics/SKILL.md) | Reproduce a field issue with [turn counters](tools/quack-field-eval.py), [room audio](tools/quack-room-eval.py) and [spoken dialogues](tools/quack-dialogue-eval.py) in English, Hebrew and Russian |

Compile live `/llms.txt`, crate SVG, and launch the read-only Docs MCP / grounded Q&A agent directly from Git:

```sh
./tools/build-knowledge.py --out out/knowledge
./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio
```

## Upstream Attribution & License

Project Quack originally forked Andrea Mattera's [**`m0s4ik/home-companion`**](https://github.com/m0s4ik/home-companion) (at `v0.3.1`, built for [**`thinksmart-view-debian`**](https://github.com/m0s4ik/thinksmart-view-debian)). Since then, Project Quack has detached and diverged onto its own independent path—replacing the voice/AI stack, UX, companion layer, and OS tooling while remaining deeply grateful for the original appliance foundation.

- **Quack Core Agent & Native iOS App (`crates/quack-agent/`, `crates/quack-mobile-ffi/`, `ios/`):** [**MIT**](crates/quack-agent/LICENSE-MIT) (100% post-fork clean-boundary code, zero GPL dependencies, App Store compatible; enforced by [`tools/check-spdx.sh`](tools/check-spdx.sh) and [`tools/check-license-firewall.py`](tools/check-license-firewall.py)).
- **Linux Touchscreen Appliance & inherited `home-companion` code (`crates/quack/`, `audio/`, `spike-ui/`, `wakeword/`, etc.):** [**GPL-3.0-or-later**](LICENSE) (honoring upstream `m0s4ik/home-companion` and Slint GPLv3 on embedded Linux; links MIT `quack-agent`).
- **Wake / Stop / Quick-Phrase Models:** `wakewords/quickphrases/snooze.tflite` is CC0-1.0; `wakewords/en/stop.tflite` is Apache-2.0; full component, model, and font attribution lives in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).
- **Core OSS Components:** Slint (GPL-3.0), femtovg (MIT/Apache-2.0), libmpv (YouTube native playback), WPE WebKit, UxPlay (GPL-3.0), WhisperWake v2 (`whisper-tiny` INT8 ONNX, MIT) + TensorFlow Lite Micro (Apache-2.0, stopwords/quickphrases), WebRTC Audio Processing 2 (AEC3/AGC2), `btproxy`, MediaMTX, and modular `adk-rust` + `tokio-tungstenite`/`rustls` voice crates.

<p align="center">
  <img src="brand/quack-mark-gold.svg" alt="Quack" width="36">
</p>
<p align="center"><sub>An independent open-source project, not affiliated with Home Assistant, Lenovo, Google, or Apple.</sub></p>
