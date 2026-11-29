<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Architectural Decisions & Rejected Graveyard (`DECISIONS.md`)

**Append-only institutional memory ("why, not how").** Code shows what we built; this ledger records **what we explicitly rejected and why** so stateless agents never re-introduce settled dead ends. Never rewrite historical entries for refactors—append a new line only when a settled decision is reversed or a major alternative is ruled out.

---

## Voice, AI & Agentic Decisions

- **Direct Rust voice (`TungsteniteGeminiLiveSession` primary + `adk-realtime` fallback) over Wyoming / HA Assist / Vosk reflexes:** Rejected Wyoming/HA Assist (3.4–5.8 s latency, HA lock-in), Vosk utterance buffering (adds latency, breaks EN/HE/RU switching, ~100–300 MiB RAM), and `adk-rust` `"enterprise"`/`"full"` features (LiveKit/RAG/browser bloat). *(2026-11-25, 2026-11-28)*
- **Feature-gated legacy `adk-realtime-legacy` (off by default) over bundling `adk-realtime`:** Eliminated dual TLS (`aws-lc-rs`/`aws-lc-sys`), dual `reqwest 0.12`, `async-openai`, and `adk-gemini` from default builds (−1.75 MiB `home-companion`, −17.2% `quackctl`); direct `TungsteniteGeminiLiveSession` is the sole default voice transport. *(2026-11-29)*
- **Native duplex audio over cascaded STT → LLM → TTS:** Rejected cascaded pipelines for primary voice (adds 1.0–3.5 s latency and degrades EN/HE/RU code-switching and barge-in prosody). *(2026-11-28)*
- **Consolidated `VoiceFacade` (`<= 6,800 B`) + Rust `VoiceInbox` (`WHEN_IDLE`) over `NON_BLOCKING` / `defer_loading`:** Rejected Gemini Live `NON_BLOCKING` scheduling (WS `1007` on preview models, premature hallucinations, cannot carry Canvas touch taps) and Anthropic-style `defer_loading` tool search (500–1500 ms discovery latency unnecessary when 18–19 tools fit in `<6.8 KB`). *(2026-11-28)*
- **Single governed `QuackRuntime` registry over split voice/UI/CLI/MCP handlers:** Rejected parallel handlers (causes state drift and policy bypasses). *(2026-11-25)*
- **Bounded `DecisionProvider` under Rust gates over sprawling rule trees or unconstrained LLM plans:** Rejected fragile hardcoded decision trees and unvalidated free-form model plans. *(2026-11-26)*
- **No coding-agent CLI or Python/Node runtime on-device:** Rejected `claude`/`codex`/`agy`/Pipecat/OVOS on 2 GB ARM64 (RAM bloat, 2.5–6 s latency, wrong security defaults). Off-device brains integrate via MCP / `http_plugin`. *(2026-11-25, 2026-11-28)*
- **API keys for v1 over first-party CLI OAuth impersonation:** Rejected embedding/impersonating Codex/Claude/Gemini CLI OAuth clients (ToS/ban risk), OpenRouter for live voice (no duplex WS), and ChatGPT OAuth (drops native duplex to cascade). Revisit only via sanctioned third-party flows. *(2026-11-28)*
- **Pluggable `microWakeWord v2` + lean `Rustpotter` over `sherpa-onnx` / `openWakeWord` / single combined model:** Rejected `onnxruntime` (15–30 MiB, no few-shot HE/RU), unpatched `rustpotter 3.0.2` (`candle` bloat + per-10 ms FFT/DTW spikes), single combined multilingual TFLite model (55 KiB capacity dilution, loses `language_hint`), and averaging adult/child embeddings (breaks `ScoreMode::Median`). *(2026-11-25)*
- **Cached TLS 1.3 resumption + tuned `v1beta` VAD + non-blocking duplex audio over `v1alpha` flags / persistent idle WebSockets:** Rejected `v1alpha`-only Gemini Live fields (`enableAffectiveDialog`, `proactivity` — WS `1007` on `v1beta`), persistent 24/7 idle Gemini WebSockets (stale `systemInstruction`, 10-min server drop churn), blocking Tokio workers on `Stream::push`/`drain_voice_audio` (freezes barge-in during TTS bursts), and closing the WebSocket on `VoiceEvent::Interrupted`. Instead cache one `rustls::ClientConfig` (`webpki-roots` + TLS 1.3 tickets), gate connect/uplink on `setupComplete` with stale-resume and `1007`-VAD fallbacks, coalesce 256-frame (`5.12 s`) one-shot buffers, push/drain playback asynchronously, keep `Interrupted` live with AEC3 full-duplex speaking, and preserve `ResumeToken` across quiet idle timeouts (15-min TTL). *(2026-11-29)*

## UI, Shell, Characters & Brand

- **Exclusive `QuackUiDriver` stage ownership over stock `Ui` Alfred ownership:** Rejected letting stock `Ui` own poses/sheets in Quack mode (wasted ~40 MiB RAM and overwrote runtime character switches with Alfred). *(2026-11-25)*
- **Zero-slicing Streaming Transparent Animated WebP (`rig.json` v1) + Veo first-last-frame loops over cutout rigs / 4-frame cels / MP4s:** Rejected sliced `legs`/`torso`/`head` cutout rigs (visible seams, robotic nodding), 4-frame `2×2` cel flipbooks (mechanical slideshow), on-device MP4/WebM playback (contends with Venus decoder, no clean alpha), and simultaneously decoding all family 16 fps sheets (`5 × 19 MiB` blows RAM). *(2026-11-25, 2026-11-28)*
- **Integrated mood poses over standalone floating props (`dnd.png`/`music.png`):** Rejected floating props (collision/ownership ambiguity), fixed role rows, animating >1 cast member at once, and tracking pets as HA `person.*` (breaks HA "Everyone Left" automations). *(2026-11-25)*
- **Pure Monolith Duck (`DESIGN.md` + `brand/tokens.json`) & chime-only boot over illustrated logos / spoken greetings:** Rejected multi-color/eyed marks (unreadable at 16 px), spoken boot TTS (startles quiet rooms), and inlining full design specs into `AGENTS.md` (context rot). *(2026-11-28)*
- **Quiet Hardware tonal surfaces + Warm Ivory default + 5 curated presets over Alfred gold / freeform RGB / persistent dock:** Rejected keeping Alfred `#d4ab63` default, freeform color pickers (clutter, contrast bugs), bottom dock on sub-apps (steals ~150 px in portrait), and Night/Sleep ambient motion. *(2026-11-28)*
- **On-demand WPE WebKit Canvas (`0 MiB` idle) over resident 24/7 WebKit or separate Slint game engine:** Rejected 24/7 WPE (100–160 MiB continuous RAM) and building a parallel Slint mini-game framework. *(2026-11-28)*
- **GLES 3.0 + lazy FemtoVG shader compilation + `glInvalidateFramebuffer` + event-driven `UiDirtyWake` over eager GLES 2.0 / polling:** Compiles 5 core shaders at startup (vs 15 eager), discards tiled Adreno depth/stencil buffers to avoid system-RAM writeback, shadows GL state, and wakes Slint via `invoke_from_event_loop` instead of 100 ms polling. *(2026-11-29)*
- **Direct smooth `QuackFamilyStage` entrance glide over Corner Peek bust overlay:** Retired the fixture-only top-left 44% bust crop (`extract_bust_rgba`), `128×128` upscale, and bordered `"Hi everyone!"` greeting pill (BPINP); reclaimed the per-sprite bust cache reservation and fixed `FamilyMember` ID-preserving row diffing + 60 fps `anim-left`/`anim-top`/`enter-dy` springs so Home Assistant arrivals glide directly onto the stage. *(2026-11-29)*

## Hardware, OS & Sensors

- **Standard Debian 13 + declarative `BoardProfile` (`os/boards/*`) over Yocto/Buildroot/Android HAL or hardcoded GPIOs:** Rejected custom OS/kernel maintenance burden, heavy Binder/HAL layers, and board-specific branches in core crates. *(2026-11-25, 2026-11-28)*
- **Zero-restart dynamic KMS rotation over process re-exec / `.slint`-only rotation / `iio-sensor-proxy`:** Rejected re-exec (1.5–2.5 s black flash killing live audio/streams), Slint-only rotation (limited to `Image`), and adding D-Bus `iio-sensor-proxy` over existing `sensors.rs` IIO polling. *(2026-11-25)*
- **Dual-modality VCNL4200 IR + pulsed FMCW ultrasonic sonar over CW ultrasound / camera CV / external mmWave:** Rejected CW Doppler (misses stationary people, harsher on pets), always-on camera CV (fails in dark/shutter-closed rooms, breaks green-dot trust), and extra external mmWave parts. *(2026-11-28)*
- **Unsigned `SPLASH!!` RLE24 + `/dev/fb0` oneshot over Plymouth:** Rejected Plymouth daemon/initramfs bloat for boot continuity. *(2026-11-28)*
- **Stock `mesa-freedreno` + `libcamera` SoftISP + MediaMTX over GStreamer `v4l2h264enc` / bare `h264_v4l2m2m`:** Rejected replacing `mesa-freedreno` (breaks GPU), GStreamer `v4l2h264enc` on `qcom-venus` (stepwise 1×1 caps loop), and bare `h264_v4l2m2m` without repeated SPS/PPS (drops late-joining RTSP clients). *(2026-11-25)*
- **Layered Debian 13 derivative OS (QuackOS overlay + idempotent `0001..0008` migrations) over immutable A/B custom distro:** Preserves upstream Debian security/Mesa/kernel updates without maintaining a custom package repo while owning PID-1 initramfs (`quack-init`, 500 KiB), zero-fork Rust `quack-boot-splash` (5.1 ms), parallel `quack-fw-loader`, `quack-perf-tune`, `defer-boot.conf`, and out-of-tree `quack_input_boost.ko`. *(2026-11-29)*

## Integrations, Media, Companion & Durability

- **Declarative multi-source providers (`[[quack.<domain>.sources]]`) + open HTTP/MCP plugins over vendor SDKs or single-source configs:** Rejected single-backend assumptions, raw protocol knobs in touch Settings, and HA Lovelace embedded webviews (~250+ MiB RAM). *(2026-11-25)*
- **`yuzi-co/btproxy` over kernel HCI (no BlueZ) + AirPlay/Music Providers over Bluetooth A2DP:** Rejected installing `bluez`/`bluetoothd` (D-Bus overhead, HCI contention), `denvera/bt-proxy`/custom Rust BT proxy, and Bluetooth toggles in UI. *(2026-11-25)*
- **Thin Rust adapters (`UxPlay`, `LRCLIB`, `librespot`, WPE) over Chromium/Widevine/Electron/Google Cast:** Rejected Electron/Chromium (exceeds 2 GB RAM) and Google Cast V2 emulation (blocked by `Eureka Root CA` attestation). *(2026-11-25)*
- **Direct iCloud Shared Albums (`PhotoProvider`) over Mac mini `osxphotos` / primary Apple ID `icloudpd`:** Rejected Mac-mini runtime dependency and primary Apple ID cookies (ADP breakage, 60-day expiry, wide blast radius). *(2026-11-27)*
- **Embedded Local Web Companion PWA (`:8080`) + razor-thin iOS bridge shell over full native app or cloud SaaS:** Rejected duplicating UI in SwiftUI/React Native, browser-only PWA (lacks PhotoKit/Bonjour/EventKit), FaceTime Web (blocked on Linux/WPE), and cloud relays. *(2026-11-27)*
- **Scoped `same_home` / `family_home` peer tokens (`CallerPrincipal::FamilyPeer`) over flat peer trust or bundled calling:** Rejected flat trust (remote home could mutate local focus/settings) and coupling WebRTC/LiveKit calling into v1 linking. *(2026-11-28)*
- **Atomic writes + WAL + encrypted `.quack-backup` (`ETag` HA pull) over `overlayroot`/A-B rootfs or SSH backup scripts:** Rejected Mender/RAUC OTA friction on small fleets, overprivileged root SSH pull scripts, and pushing blobs to stock HA REST. *(2026-11-28)*

## Security, Release, QA & Docs

- **Two-layer `0 dB` silent visual agitation (`quack-sim.sh` + `evdev` `quack-e2e.py`) over `trycua/cua-linux` X11 / strict pixel hashing:** Rejected multi-GB Xvfb/XFCE desktops (incompatible with DRM/KMS, no `AudioTap`/`evdev`), standalone `slint/mcp`, and brittle pixel-hash assertions (breaks on clock/font hinting). *(2026-11-25)*
- **Size-optimized ARM64 (`opt-level = "s"`, `lto = "thin"`, `ring`-only TLS) + `rsync` delta OTA over speed-opt + SCP:** Rejected 40+ MiB dual-TLS binaries and full SCP deploys. *(2026-11-25)*
- **Zero prose `docs/` — constitutional root files + progressive-disclosure `.agents/skills/` + generated/on-demand charts:** Rejected hand-maintained technical manuals and static diagrams (drift every PR, inflate agent token cost >20% per arXiv:2602.11988). *(2026-11-29)*
