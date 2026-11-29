<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Project Quack Architecture (`ARCHITECTURE.md`)

Enduring architectural thesis, system boundaries, and design direction. **All volatile technical details—exact structs, tool lists, byte ceilings, timeouts, ports, config keys, and tuning constants—live strictly in Rust code, tests, `Cargo.toml`, `brand/tokens.json`, and `os/boards/*`.** Never duplicate implementation specs here.

---

## 1. Bird's-Eye System Direction

```mermaid
flowchart LR
    subgraph appliance["Linux Touchscreen Appliance · 2 GB RAM"]
        direction TB
        s1("System 1 · Instant Local<br/>Audio · Wake/Stop · 60 fps Touch · Offline Packs")
        s15("System 1.5 · Direct Duplex Voice<br/>Direct WS Transport · Slim VoiceFacade")
        rt("QuackRuntime + QuackPolicyPlugin<br/>Single Governed Registry · Local Store · VoiceInbox")
        s2("System 2 · Off-Hot-Path Async<br/>JobRegistry · Pluggable System2 · On-Demand Canvas")
        os("BoardProfile & Standard Linux Subsystems<br/>DRM/KMS · ALSA · evdev · IIO · HCI · libcamera")
    end
    subgraph ext["Optional Declarative Integrations"]
        cloud("Voice & Reasoning LLMs")
        ha("Home Assistant")
        media("Cameras · Music · Photos · AirPlay")
        phone("Embedded Companion PWA · Thin iOS Shell")
    end
    s1 <--> rt
    s15 <--> rt
    rt <--> s2
    rt <--> os
    s15 <--> cloud
    s2 <--> cloud
    rt <--> ha
    rt <--> media
    rt <--> phone
```

---

## 2. Three-Speed Execution Thesis

- **System 1 (instant, offline, local):** Wake/Stop, hardware mute/volume, Slint touchscreen controls, pinned Sound Packs, and offline Canvas templates respond instantaneously with zero cloud dependency and zero utterance buffering.
- **System 1.5 (direct duplex voice):** Stream audio directly to native duplex voice models over a slim consolidated `VoiceFacade` (avoiding cascaded STT→LLM→TTS latency and avoiding bloated tool schemas). Never block the live audio/WebSocket hot path on slow I/O.
- **System 2 (off-hot-path async):** Slow generation, creative Canvas, and complex reasoning return an immediate acknowledgment, execute in bounded background jobs behind a pluggable `System2Provider`, and deliver results via `VoiceInbox` strictly when the appliance is idle, awake, and still on the matching turn.

---

## 3. Single Registry & Deterministic Principal Boundaries

Every capability is implemented once inside `QuackRuntime` (`crates/quack-agent`) and gated deterministically in Rust by `QuackPolicyPlugin` before any side effect runs—never relying on prompts or tool hiding for safety:

- **`FamilyVoice`** calls the consolidated `VoiceFacade` (maps onto canonical tools; model-supplied confirmation flags are always stripped).
- **`TouchUi`** serves the on-device Slint UI and the paired Local Web Companion (narrow household-safe tool surface).
- **`MaintainerCli` (`quackctl`) & `ExternalMcp`** expose the full granular registry, diagnostics, evals, and `--features qa` controls (loopback-first).
- **`FamilyPeer`** isolates linked household units strictly to shared events/notes with zero actuator or admin access.

---

## 4. Module, Provider & Hardware Seams

- **Dependency direction:** The appliance binary (`crates/home-companion`) orchestrates domain crates (`quack-agent`, `audio`, `character`, `wakeword`, `locale`, `webview-proto`) and compiles its Slint UI directly from `crates/spike-ui/ui/`. Core crates stay free of board-specific GPIOs, vendor SDKs, and private household identifiers.
- **Declarative pluggable providers:** External domains (`cameras`, `music`, `photos`, `system2`, `decisions`, `backups`, `calendar`) share one pattern: narrow Rust trait, declarative multi-source private TOML (`[[quack.<domain>.sources]]`), `${ENV_VAR}`-only secrets, isolated failure domains, fallback/dedup aggregation, and open HTTP/MCP plugin contracts.
- **Linux-first multi-board OS boundary:** Hardware quirks live strictly in declarative board profiles and idempotent OS overlays/migrations (`os/boards/`, `os/migrations/`), keeping core Rust portable across Linux touchscreen hardware.

---

## 5. Appliance Discipline (Enforced by Tests & Evals)

- **2 GB RAM & flash longevity:** Keep steady-state footprint tight, stream WebP character rigs through a bounded LRU, tear down on-demand WPE WebKit to zero idle RAM, cap local Pack storage with LRU + pinned reserve, and use atomic durable writes + encrypted backups.
- **60 fps touch & calm glass:** Maintain smooth frame pacing (`0 fps` still in Sleep focus) with zero-restart orientation transitions and `0 dB` silent visual QA gates.
- **Exact budgets live in code:** Inspect crate constants, unit tests (`crates/quack-agent`, `crates/character`), and `quackctl eval` rather than maintaining numbers in prose.

---

## 6. Live Introspection & Generated Views

Never hand-edit static diagrams or tool tables. Inspect truth directly from code or compile live projections:
- **Live crate graph, tool inventory & `/llms.txt`:** `./tools/build-knowledge.py --out out/knowledge`
- **Read-only Docs MCP & grounded Q&A:** `./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio`
- **Live voice/prompt schemas & evals:** `quackctl eval --compare-facade` · `quackctl prompt preview`
- **Visual tokens & board profiles:** [`brand/tokens.json`](brand/tokens.json) · `os/boards/*` · `./tools/quack-eval.py --scope os --json`
