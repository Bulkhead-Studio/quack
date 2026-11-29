<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

<p align="center">
  <a href="DESIGN.md">
    <img src="brand/quack-banner.png" width="820" alt="Quack — Open-source family voice hub" />
  </a>
</p>

<p align="center">
  <em>Quack!</em>
</p>

<p align="center">
  <a href="#quick-start"><img src="https://img.shields.io/badge/Rust-1.85%2B-efe9df?style=flat-square&logo=rust&logoColor=efe9df&labelColor=101116" alt="Rust 1.85+" /></a>
  <a href="DESIGN.md"><img src="https://img.shields.io/badge/UI-Slint_60_fps-efe9df?style=flat-square&labelColor=101116" alt="Slint 60 fps UI" /></a>
  <a href="ARCHITECTURE.md"><img src="https://img.shields.io/badge/Linux-ARM64-efe9df?style=flat-square&logo=linux&logoColor=efe9df&labelColor=101116" alt="Linux ARM64" /></a>
  <a href="ETHOS.md"><img src="https://img.shields.io/badge/Local--First-Zero_Cloud_Lock--In-6ec49c?style=flat-square&labelColor=101116" alt="Local-First, Zero Cloud Lock-In" /></a>
  <a href="SECURITY.md"><img src="https://img.shields.io/badge/Security-SECURITY.md-6ec49c?style=flat-square&labelColor=101116" alt="Security Architecture" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-efe9df?style=flat-square&labelColor=101116" alt="GPL-3.0-or-later License" /></a>
</p>

---

**Project Quack** turns affordable 2 GB Linux touchscreens (Reference Board #1: Lenovo ThinkSmart View on Debian 13 ARM64) into a calm, local-first, multilingual (**EN / HE / RU**) family voice hub—**pure Rust + 60 fps Slint**, standalone out of the box, with optional Home Assistant, RTSP/HTTP cameras, AirPlay, Music, YouTube, Photo Screen Saver, interactive kid Games, encrypted backups, and an embedded Phone Companion PWA + thin iOS shell.

## Quick Start

```sh
git clone https://github.com/Guydada/quack.git
cd quack

# 1. Interactive desktop simulator
cargo run -p home-companion -- --simulator

# 2. Headless 0 dB screenshot check
cargo run -p home-companion -- --renderer headless --state home --exit-after 3 --screenshot /tmp/quack-home.png

# 3. Full 0 dB Docker simulator visual E2E suite (landscape + portrait)
./tools/quack-sim.sh e2e
```

Minimal private config (`/etc/home-companion/home-companion.toml`, secrets in `0600` `/etc/home-companion/quack-secrets.env`):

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

Validate config: `cargo run -p home-companion -- check-config --config /etc/home-companion/home-companion.toml`.
Build ARM64 release: `cargo build --release --target aarch64-unknown-linux-gnu -p home-companion --no-default-features --features fbdev,gpu` (`./tools/release/build-bundle.sh` for device bundles; see [`packaging/INSTALL.md`](packaging/INSTALL.md)).

## Agent-First Knowledge Map (No Prose `docs/`)

Code, Rust schemas, `brand/tokens.json`, and `os/boards/*` are the source of truth for *how* Quack works. Everything non-inferable lives in five thin root files and on-demand skills:

| Path | Role |
|---|---|
| [`AGENTS.md`](AGENTS.md) | Entry router for coding agents, build/eval gates, non-inferable gotchas |
| [`ETHOS.md`](ETHOS.md) | Product philosophy, household calm bar, agentic-first decisions, non-goals |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | System skeleton, crate/trait seams, System 1/1.5/2 split, RAM/FPS budgets |
| [`DECISIONS.md`](DECISIONS.md) | Append-only ledger of rejected alternatives and why |
| [`DESIGN.md`](DESIGN.md) | Visual, typography, motion, and brand standards (`brand/tokens.json`) |
| [`SECURITY.md`](SECURITY.md) | Threat model, 5-layer defense-in-depth architecture, vulnerability reporting |
| [`.agents/skills/`](.agents/skills/) | Executable skills: `quack-setup`, `quack-arch-view`, `quack-visual-qa`, `quack-integrations`, `quack-os-board`, `quack-packs-and-canvas` |

Compile live `/llms.txt`, crate SVG, and launch the read-only Docs MCP / grounded Q&A agent directly from Git:

```sh
./tools/build-knowledge.py --out out/knowledge
./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio
```

## Upstream Attribution & License

Project Quack originally forked Andrea Mattera's [**`m0s4ik/home-companion`**](https://github.com/m0s4ik/home-companion) (at `v0.3.1`, built for [**`thinksmart-view-debian`**](https://github.com/m0s4ik/thinksmart-view-debian)). Since then, Project Quack has detached and diverged onto its own independent path—replacing the voice/AI stack, UX, companion layer, and OS tooling while remaining deeply grateful for the original appliance foundation.

- **Project Quack & inherited `home-companion` code:** [**GPL-3.0-or-later**](LICENSE).
- **Reference Character (`characters/alfred`):** CC0-1.0 (see [`characters/alfred/stopword/README.md`](characters/alfred/stopword/README.md) for the upstream non-commercial Piper dataset note on `basta`/`stop_alfred`).
- **Core OSS Components:** Slint (GPL-3.0), femtovg (MIT/Apache-2.0), WPE WebKit, UxPlay (GPL-3.0), TensorFlow Lite Micro (Apache-2.0) + Rustpotter (pluggable wakeword), `btproxy`, MediaMTX, and modular `adk-rust` + `tokio-tungstenite`/`rustls` voice crates.

<p align="center">
  <img src="brand/quack-mark-gold.svg" alt="Quack" width="36">
</p>
<p align="center"><sub>An independent open-source project, not affiliated with Home Assistant, Lenovo, Google, or Apple.</sub></p>
