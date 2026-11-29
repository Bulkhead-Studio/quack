<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Project Quack Architecture (`ARCHITECTURE.md`)

Enduring system skeleton, module boundaries, and hard budgets (matklad-style). **Code, `Cargo.toml`, `boards/*.toml`, `brand/tokens.json`, and `quackctl` schemas are authoritative for exact structs, tool lists, and config keys**—this file captures only slow-moving boundaries and invariants.

---

## 1. Bird's-Eye Topology

```mermaid
flowchart LR
    subgraph appliance["Linux Touchscreen Appliance · 2 GB RAM"]
        direction TB
        s1("System 1 · Local <100 ms<br/>MixBus · Wake/Stop · Slint 60 fps · Tier-0 Canvas")
        s15("System 1.5 · Direct Voice<br/>TungsteniteGeminiLive · Slim VoiceFacade")
        rt("QuackRuntime + QuackPolicyPlugin<br/>Single Governed Registry · SQLite FTS5 · VoiceInbox")
        s2("System 2 · Off-Hot-Path Async<br/>JobRegistry · System2Provider · On-Demand WPE")
        os("BoardProfile & Linux Subsystems<br/>DRM/KMS · ALSA · evdev · IIO · HCI btproxy · libcamera")
    end
    subgraph ext["Optional Declarative Integrations"]
        cloud("Gemini Live / System-2 LLMs")
        ha("Home Assistant REST/OAuth")
        media("RTSP/go2rtc/HTTP Cams · Music · Photos · AirPlay")
        phone("Embedded Companion PWA :8080 · Thin iOS Shell")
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

## 2. Three-Speed Execution Split

| Tier | Path | Contract |
|---|---|---|
| **System 1** *(instant, offline)* | `microWakeWord` Wake/Stop, hardware mute/volume, Slint touch controls, Tier-0 offline Canvas templates, pinned Sound Packs | **<100 ms, zero buffering, zero cloud.** Skip blocking Vosk reflex buffering when `[quack] enabled = true`. |
| **System 1.5** *(direct duplex voice)* | Immediate audio stream over `TungsteniteGeminiLiveSession` (`adk-realtime` fallback behind `VoiceSession`) calling consolidated `VoiceFacade` | Stream immediately on wake with cached prompt preview; `thinkingBudget = 0`; never block WebSocket read loop on slow I/O. |
| **System 2** *(async off-hot-path)* | Bounded Tokio jobs routed via `[[quack.system2.sources]]` (`System2Provider`) → `JobRegistry` broadcast → Rust `VoiceInbox` (`WHEN_IDLE`) | **Instant-Ack (`<5 ms`)**; max-2 concurrency (`Semaphore`), `25 s` timeout, `128 KiB` cap; deliver results strictly when idle, awake (`FocusMode != Sleep`), and matching monotonic `turn_id`. |

---

## 3. Single Registry, Two Exposure Layers, Four Principals

Every capability is implemented once inside `QuackRuntime` (`crates/quack-agent`) and gated deterministically by `QuackPolicyPlugin::before_tool_call` before any side effect runs:

- **`FamilyVoice`** → Consolidated **`VoiceFacade`** (`voice_facade.rs`, Gemini Live JSON Schema subset, unit-tested **`<= 6,800 B`** wire ceiling, `"confirmed"` always stripped). Maps 1-to-1 onto canonical `QuackRuntime` tools.
- **`TouchUi`** → In-process Slint UI and paired Local Web Companion (`:8080`, narrow safe tool allowlist).
- **`MaintainerCli` (`quackctl`) & `ExternalMcp` (`127.0.0.1:8765/mcp`)** → Full granular registry plus `agent.turn`, `device.snapshot`, `device.diagnostics`, `qa.*` (`--features qa`), and `quackctl eval --compare-facade`.
- **`FamilyPeer`** → Isolated linked-unit principal (read-only shared events/notes; zero local state or actuator access).

---

## 4. Workspace & Hardware Boundaries

- **Crate dependency direction:**
  - `crates/home-companion` (body binary) orchestrates `crates/quack-agent` (runtime/tools/voice/companion), `crates/spike-ui` (Slint screens & Quiet Hardware tokens), `crates/audio` (single-owner `MixBus` + `AudioTap` + ultrasonic sonar), `crates/character` (streaming transparent Animated WebP `rig.rs` + poses), `crates/wakeword`, `crates/locale`, and `crates/webview-proto` (WPE v3 IPC).
  - Core crates never depend on board-specific GPIO numbers, hardcoded vendor SDKs, or private household identifiers.
- **Declarative pluggable providers:** Every external domain (`cameras`, `music`, `photos`, `system2`, `decisions`, `backups`, `calendar`) follows one pattern: narrow Rust trait + `[[quack.<domain>.sources]]` in private TOML + `${ENV_VAR}`-only secrets + isolated failure domains + multi-source dedup/fallback + open `http_plugin` contract.
- **Linux `BoardProfile` & QuackOS (`os/`):** Hardware quirks (rotation mount matrices, DRM/KMS/fbdev, ALSA, `evdev`, IIO `bma253`/`VCNL4200`, `btproxy` kernel HCI, `libcamera`, boot splash, initramfs) live in declarative `boards/*.toml` and `os/boards/<board>/` + idempotent `os/migrations/NNNN-*.sh` scripts—never inside core Rust UI/agent logic.

---

## 5. Hard Appliance Budgets (Mechanically Gated)

- **RAM ceiling (2 GB device):** Target `<120 MiB` steady-state resident for `home-companion`; `<= 12 MiB` WebP character rig LRU (`RIG_CACHE_BUDGET_BYTES`); `0 MiB` WPE WebKit Canvas idle teardown; at most 1 active Sound Pack decoded (`~4–8 MiB`); `<= 64 MiB` `btproxy`.
- **Frame & latency budgets:** `60 fps` Slint (`<16.6 ms` frame CPU, `0 fps` still in `FocusMode::Sleep`); `<600 ms` Home load; `<250 ms` cold character switch & zero-restart KMS rotation (`1280×800 ↔ 800×1280`).
- **Storage & durability:** `128 MiB` eMMC Sounds Pack quota (`16 MiB` staging, `112 MiB` installed, `32 MiB` reserved pins, SQLite FTS5 `<2 ms` search); atomic temp+`fsync`+dir-sync writes, SQLite WAL/`FULL`, encrypted `.quack-backup` (`HKDF-SHA256` + `AES-256-GCM`).
- **QA silence:** Triple-locked `0 dB` (`qa.lease`: `MixBus` digital zero + hardware amp shadow mute + `AudioTap` verification).

---

## 6. Live Maps, `/llms.txt` & Docs Agent (Generated or On-Demand)

Never hand-edit static diagrams of volatile internals. Compile or inspect live views directly from truth:
- **All projections (`llms.txt`, `llms-full.txt`, `knowledge.json`, `crates.svg`, `architecture.mmd`, `skills.json`):** `./tools/build-knowledge.py --out out/knowledge`
- **Grounded Quack Docs Agent & read-only Docs MCP:** `./tools/quack-docs-agent.py --bundle out/knowledge` (`--mcp-stdio` or HTTP `/api/ask` + `/mcp`)
- **Voice & tool schemas:** `quackctl eval --compare-facade` and `quackctl prompt preview`
- **Brand tokens:** [`brand/tokens.json`](brand/tokens.json) (`./tools/sync-brand-assets.py --check`)
- **Boards & OS migrations:** `os/boards/*`, `os/migrations/*`, `./tools/quack-eval.py --scope os --json`
