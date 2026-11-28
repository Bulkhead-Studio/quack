# Working on home-companion

Read this first; it is written for coding assistants (Claude Code, Codex, Gemini CLI…) and for people. The
maintainer's time is the scarce resource: work from these files, do not ask what they already answer.
Operate with **high agent autonomy (maintainer-at-the-wheel)**: once direction is clear, execute end-to-end
through implementation, tests, visual verification, clean fast-forward merges to `main` (coordinating around
any active sibling session/dirty checkout), worktree cleanup, and issue tracking without asking permission for
routine handoffs. Escalate to the human **only** for major product/UX choices, architectural pivots,
destructive/risky ops, or genuine blockers/problems.

## Engineering Excellence, SOTA Craft & End-of-Work Hygiene

- **Flag of engineering excellence:** Project Quack carries a flag of **coding and engineering excellence** and strives to use **SOTA architecture, latest agentic-leaning design, evaluation-driven engineering, security, performance, visual craft, and software engineering best practices** on every change. Always build for **"the best part is no part"** (delete unnecessary layers, reuse proven upstream/OSS primitives), back agentic and workflow changes with measurable evaluations (`quackctl eval`, `0 dB` visual/behavioral gates), and prefer clean narrow traits, declarative configuration, bounded-memory Rust, 60 fps `<16.6 ms` UI budgets, and deterministic security guardrails.
- **Mandatory End-of-Work Hygiene (standard method of work):** Before finishing any milestone or handing back:
  1. **Clean git (local & remote, `main`-only):** Fast-forward/merge onto `main`, push `origin/main`, delete merged/stale local and remote branches and worktrees so only `main` remains (coordinating around any active sibling session), and keep `./tools/check-spdx.sh`, `./tools/check-private.sh`, and `./tools/sync-brand-assets.py --check` green.
  2. **Updated docs & issues:** Sync handoff/living QA docs with as-built reality and close completed issues with commit + verification proof.
  3. **Clean local builds & redundant files:** Prune stale `/tmp/quack-*` temp build targets, redundant QA outputs, and empty worktree directories while preserving persistent Cargo/target caches.

## What this is

A light voice companion "body" for small Linux devices with a microphone, a speaker and a screen (first
device: Lenovo ThinkSmart View with [thinksmart-view-debian](https://github.com/m0s4ik/thinksmart-view-debian);
first character: Alfred). The body hears its wake word on the device, shows an animated character, runs
timers and simple commands ("reflexes") by itself, and is a Wyoming satellite for Home Assistant. The
thinking is Home Assistant's: its pipeline (speech-to-text, conversation agent, voice) as the user set it up;
`home-companion-brain` lends that agent tools over MCP (memory, reminders, shopping list, the house with safety gates).
**Lightness first**: RAM, CPU and dependencies are measured on a 2 GB arm64 device.

How it is built and why: [docs/design.md](docs/design.md); the screen: [docs/ui.md](docs/ui.md); brand identity & cross-surface design language: **[DESIGN.md](DESIGN.md)**. A ready task for a
contributor or a coding assistant: [docs/android-port.md](docs/android-port.md).

## Design Language & Brand Standards

**[DESIGN.md](DESIGN.md)** and **[brand/tokens.json](brand/tokens.json)** are the single source of truth for Project Quack's visual, motion, and sonic identity across Slint, WPE Canvas, Companion PWA, iOS, and GitHub:

- **Pure Monolith Duck (`brand/quack-mark.svg`):** Always one flat solid color—Warm Ivory (`#efe9df`) default on Obsidian (`#000000`), Ink (`#111216`) on Light/Print (`#f6f4ef`), or Warm Amber (`#dfb46c`) for celebratory stamps. Never add gradients, drop shadows, outlines, eye dots, water lines, or multi-color fills to the mark.
- **Quiet Hardware restraint:** Keep pure `#000000` default glass (`#03050d` only when characters are visible), tonal surface elevation (`#101116` / `#191b22` / `#242730`) over decorative `1px` borders, **Warm Ivory (`#efe9df`)** default primary UI accent (with 5 curated contrast-tested presets `ivory` · `sage` · `glacier` · `amber` · `terracotta` configurable via `settings.patch` / Phone Companion), semantic color strictly where reality has color (warm lamp amber, cool fan/voice blue, coral heat/stop, sage live camera), unified `QuackPageHeader` (`‹ Title`, Clock-only bottom dock), uniform `17×17` optical Apps Grid stroke icons, and architectural `10–16px` radii (reserving `999px` capsules strictly for switches, status dots, and the Talk mic).
- **Motion & chime-only boot:** Target 60 fps (`<16.6 ms` UI-thread budget, still in `FocusMode::Sleep`). Startup welcome (`brand/startup/rig.json` + `brand/startup/chime.wav`) runs via `QuackRigPlayer` v1 with a quiet chime only—no spoken boot greeting.
- **Zero asset drift:** Never hand-edit derived icons (`companion_web/icon*`, `favicon.ico`, iOS `AppIcon`, `brand/quack-banner.*`). Edit `brand/tokens.json` and run `./tools/sync-brand-assets.py` + `./tools/sync-brand-assets.py --check`.

## Open-Source Decoupling

- Keep Quack's public code, tests and docs free of personal data, family names, household entity IDs,
  and hardcoded homelab paths or hostnames. Tests use synthetic fixtures.
- **Declarative, abstract, pluggable provider architecture (default pattern for all integrations):**
  Never hardcode vendor SDKs, single-backend assumptions, or homelab specifics in core Rust crates.
  Define narrow, testable provider traits (`CameraProvider`, `MusicProvider`, `HomeAdapter`,
  `BoardProfile`), declare multiple simultaneous sources in private TOML
  (`[[quack.<domain>.sources]]` with priorities, overrides, and `${ENV_VAR}`-only secrets),
  aggregate/deduplicate cleanly with isolated failure domains and fallback chains, expose tiny open
  HTTP/MCP plugin contracts for third-party bridges (e.g., Scrypted, Frigate, UniFi Protect, custom
  NVRs — see [docs/cameras-plugins.md](docs/cameras-plugins.md)), and keep the counter touchscreen
  strictly household-friendly (rooms, friendly names, 1-tap presets — zero protocol/nerd knobs).
- Build a protocol-first, plugin-friendly core and provide an opinionated reference setup that
  other households and their agents can adapt to their own stack.
- Keep household state in private on-device configuration (`/etc/home-companion/*.toml` and
  `quack-secrets.env`) and external private packs or repositories. Pass environment-specific
  deployment paths through `QUACK_UNIT_DIR`, `QUACK_UNIT_HOST_KEY_ALIAS`, `QUACK_CARGO_CACHE`
  and `QUACK_TARGET_CACHE`. Set optional Home Assistant helpers, kit roles, and entity-to-kit
  aliases in the private `[quack.presence]` configuration.
- **Linux-first, similar-hardware-facing & multi-board testable:** Target Linux touchscreen appliances broadly, treating Lenovo ThinkSmart View (`msm8953` / Adreno 506) as **Reference Board #1** behind a declarative `BoardProfile` (`boards/*.toml`) and standard Linux subsystem abstractions (`DRM/KMS`/`fbdev`, ALSA, `evdev`, `sysfs`/IIO, kernel HCI `btproxy`, `libcamera`/V4L2, `SLINT_SCALE_FACTOR`) so Quack can be generalized and tested cleanly on other Linux touchscreens, SBCs, and desktops without hardcoded GPIOs or board-specific branches in core app logic.
- **Mandatory pre-public gate (remove personal character kits before going public):** Keep only the generic reference kit (`characters/alfred/`) in public `quack`. Before making this repository public, remove any personal household character kits tracked in `characters/`, move them to private storage (`/var/lib/home-companion/packs/characters/`), scrub those paths from git history (`git filter-repo`), and enforce the `characters/` allowlist in `./tools/check-private.sh`.

## Agentic-First Workflow Design

For any new or materially changed workflow, consider whether a configurable `DecisionProvider`
can choose the next eligible action from the goal and current facts. Consider replacing a whole
rule tree with an agent that observes each result and chooses again when the state changes.
For every new or materially changed hardcoded workflow rule, record what it decides and why code
should make that choice in the change or PR rationale. Cite the guarantee, explicit instruction,
single eligible action, offline or latency requirement, or measured accuracy and cost that justify it.

For model-driven choices, document the facts and actions supplied, the fallback, and evaluation of
representative outcomes and failures. Rust owns permissions, explicit user choices, state transitions,
resource and time bounds, execution, readback, and cancellation.

## Cybersecurity & Privacy (First-Class Priority)

This runs as an **always-on in-home appliance with a live microphone, camera, AI voice/agentic tools,
smart-home control, Bluetooth radio, and API credentials**. Cybersecurity and household privacy are
first-class engineering priorities on every change—see **[SECURITY.md](SECURITY.md)** for the full
threat model, 5-layer defense-in-depth architecture, and contributor checklist:

- **Deterministic Rust guardrails over untrusted AI/voice input:** Treat LLM tool arguments, voice
  transcripts, external metadata, and plugin responses as untrusted. Enforce `CallerPrincipal`
  restrictions, `Gate::Never` security domains (`lock.*`, `alarm_control_panel.*`, `security.*`,
  `camera.*`, door/garage keywords), and family-safe checks in `QuackPolicyPlugin::before_tool_call`
  (never rely solely on hiding tools from `list_tools()`). Strip model-supplied `"confirmed"` fields
  on `FamilyVoice` calls so the model can never self-confirm `Gate::Confirm` actions.
- **No SSRF, secret expansion, or DNS rebinding:** Never expand `${ENV_VAR}` placeholders on URLs
  returned by remote plugins (`expand_url_secrets` is for trusted local TOML config only). Pin
  `Authorization`/`Bearer` headers strictly to the configured provider origin, disable or validate
  every redirect hop, and reject loopback/link-local/unspecified/multicast SSRF targets. Bind
  local MCP/control listeners to loopback unless explicitly protected by `mcp_allow_ips` or
  `mcp_bearer_token_env` (fail-closed on non-loopback), reject browser `Origin` headers and
  unexpected `Host` headers (`403`), cap headers/I/O timeouts/concurrency, and constrain `qa.*`
  file output paths to `/tmp`, `$XDG_RUNTIME_DIR`, or `<state_dir>`.
- **Least privilege, sandboxing & fail-closed privacy gates:** Keep `nftables` default-drop and
  systemd services sandboxed (`NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome=yes`,
  `PrivateTmp=yes`, `UMask=0077`, `RestrictNamespaces=yes`, `SystemCallArchitectures=native`). Root
  scripts (such as `packaging/home-companion-update.sh`) must never write, follow symlinks, or
  `chown` inside directories owned by unprivileged users—drop privileges (`runuser`) or stage
  strictly in `0700 root:root` dirs and unpack archives with `--no-same-owner`. Camera privacy gates
  (`SW_CAMERA_LENS_COVER`, `quack-camera-demand`, `camera-disabled`) must **fail closed** whenever
  state is missing or unreadable.
- **Secret redaction & 2 GB RAM parser safety:** Create secret/config files under `umask 077`
  (`0600` files), use OS CSPRNG (`/dev/urandom`) and constant-time comparison for OAuth `state`/tokens,
  verify `Sec-WebSocket-Accept`, redact credentials and `?key=` query params from `Debug`, logs,
  traces, and errors, and keep verbatim spoken transcripts out of `INFO` logs. Check image header
  dimensions (`ImageReader::into_dimensions()`, `<= 12000 px`, `<= 64 MP`) before pixel decode,
  enforce canonical path containment inside pack/staging dirs, and reject control characters
  (`\r`, `\n`, `\0`) in subprocess/header arguments.
- **Security tests required:** Every new listener, outbound fetcher, plugin, tool, privileged
  script, or parser must ship with security regression tests alongside `./tools/check-spdx.sh` and
  `./tools/check-private.sh`.

## Map

| Crate | What |
|---|---|
| `crates/home-companion` | the body: state machine (`core.rs`), Wyoming satellite, reflexes, timers, the screen (`ui/`: `screen.rs` controller, `cards.rs`, renderers fbdev/GPU/window/headless, `webview/` for the Home Assistant view) |
| `crates/spike-ui/ui/*.slint` | the screen layout (Slint), used by `home-companion` |
| `crates/audio` | one owner of speaker and microphone (ALSA on Linux, `cpal` elsewhere) |
| `crates/wakeword` | microWakeWord models on TensorFlow Lite Micro |
| `crates/reflex` | the closed Vosk grammar (`characters/*/grammar/<lang>.toml`) and the `home-companion-reflex` helper |
| `crates/wyoming` | Wyoming protocol, the satellite server and a fake Home Assistant for tests |
| `crates/brain` | `home-companion-brain`: MCP tools for Home Assistant's agent, memory (SQLite FTS5), reminders, gates |
| `crates/quack-agent` | Project Quack modular `adk-rust` voice runtime, 37-tool governed registry, SQLite FTS5 Pack/memory store, loopback HTTP MCP (`127.0.0.1:8765`), `quackctl` |
| `crates/character`, `crates/locale` | character packages (`characters/` includes the Alfred reference kit), the body's words (`locales/`) |
| `crates/webview-*` | the protocol and test tools of the Home Assistant view helper (`web/`, C) |
| `crates/spike-*` | M0 experiments, kept for measurements |

## Commands

```sh
PATH=$HOME/.cargo/bin:$PATH
cargo test -p home-companion --lib            # the body (127+ tests, ~1 s)
cargo test -p brain                # the brain
cargo test -p home-companion --tests          # against the fake Home Assistant
cargo run -p home-companion -- --simulator    # the screen in a window with the laptop's microphone (default features)
cargo run -p home-companion -- --renderer headless --state home --exit-after 3 --screenshot /tmp/home.png
```

Device build (arm64, from an amd64 Debian with the arm64 multiarch libraries): `cargo build --release --target aarch64-unknown-linux-gnu -p home-companion
--no-default-features --features fbdev,gpu`. `git checkout Cargo.lock` afterwards if a local patch changed it.

## Visual-First Validation & Release Gate (Key to Success)

Because this appliance is a touch-first visual companion, compiling and passing unit tests is never enough—every UI, gesture, app, media, or voice change MUST be visually exercised and verified **silently (`0 dB` default)** across two layers before hardware deployment (see [.agents/skills/quack-visual-qa/SKILL.md](.agents/skills/quack-visual-qa/SKILL.md)):

1. **Zero Speaker Noise (`0 dB` Default):** Automated and interactive QA must never emit physical speaker sound unless `--allow-speaker-audio` is explicitly requested by a human (with an extra `20:00–09:00` quiet-hours interlock). Always acquire `qa.lease` (`MixBus` digital zero + hardware amplifier shadow mute at `0`) and verify speech/sound output via **`AudioTap`** (`.wav` + `rms_dbfs`).
2. **Layer 1 — Headless Docker Simulator Gate Blocks Hardware Flashing (`./tools/quack-sim.sh e2e`):**
   - Never flash a physical unit until all apps (`Clock/Stage`, `Control Tray`, `Apps Grid`, `Home`, `Sounds`, `Characters`, `AirPlay/Music`, `YouTube`, `Cameras`, `Timers`, `Settings`, `Voice`, and `Portrait 800×1280`) pass end-to-end with demo fixtures via real frame-paced touches/swipes (`qa.ui_tree` + `qa.act`).
   - Visually inspect both `workflow-contact-sheet.png` (layout, text wrapping, bounds, proportions) and `motion-proof.mp4` (flicker, switch blink, tile-order stability, transition animations).
3. **Layer 2 — Live Hardware `evdev` + Telemetry Gate (`./tools/quack-e2e.py --unit01`):**
   - After Layer 1 passes, `./tools/deploy-unit01.sh --qa` and `./tools/quack-e2e.py --unit01` run the same app journeys on hardware via `120 Hz` kernel `evdev` touch (`0 dB`), asserting `<16.6 ms` frame CPU, action timings, pre/post-tour `VmRSS` / FD / thread leak checks, zero zombie helpers, and clean `journalctl` logs.
4. **Lead Thinker + Fast Worker Subagents & Living Skill:** When running on a high-reasoning model, do architecture, root-cause analysis, and final visual review yourself while delegating mechanical coding, builds, and test runs to faster/cheaper subagent workers. Whenever a new bug is found, add its workflow check to `tools/quack-e2e.py` and update [.agents/skills/quack-visual-qa/SKILL.md](.agents/skills/quack-visual-qa/SKILL.md).

## Rules

- Code, comments, commit messages and docs in **English**; every new source file starts with
  `// SPDX-License-Identifier: GPL-3.0-or-later` and `// SPDX-FileCopyrightText: 2026 Andrea Mattera`
  (character assets: CC0). No new dependency without saying why and what it costs in size.
- **No private data** anywhere: no IP addresses of a real network, host or room names, tokens, Wi-Fi names.
  Examples use `ha.example`, `192.0.2.x`.
- Every change comes with tests where the logic is testable (pure functions are preferred for that reason);
  `cargo test` green before a commit. UI changes come with a headless screenshot.
- Home Assistant is used only through what a normal installation has (WebSocket/REST with the user's token,
  Wyoming, its built-in MCP client, `ai_task`): no add-ons, no MQTT, no second API key on the device.
- Never control locks, alarms, doors, gates or garage doors by voice; covers and valves only after a yes.
- Commits small and described (what and why). Do not change the design, the licenses or the public repos'
  history; open a question instead.
- **Project Quack v0 invariants:** When `[quack] enabled = true`, `UiOptions::quack_managed_character` must stay `true` so `QuackUiDriver` + `CharacterSwitcher` (wired *after* `Ui::new()`) exclusively own stage poses/props without Alfred overwrites (guarded by `quack_appliance_e2e` scenario 4). Always install `rustls::crypto::ring::default_provider()` before WSS connects. Run `./tools/check-spdx.sh` and `./tools/check-private.sh` before every commit. Keep `rusqlite` aligned across workspace crates (`0.37`).
