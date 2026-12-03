<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Working on Project Quack (`AGENTS.md`)

Project-specific rules, verification gates, and non-inferable invariants for contributors and coding agents.

## Markdown = Thesis & Direction · Code = Technical Details

**This repository has NO `docs/` directory and forbids technical manuals or hand-maintained architecture charts.** Enforced by `./tools/check-docs.sh` (`AGENTS.md <= 120` lines, zero `docs/` dir, zero broken links).

**Core rule ("Best part is no part"):**
- **Markdown files capture ONLY enduring thesis, direction, values, boundaries, rejected dead ends, and repeatable workflows.**
- **Technical details live strictly in code** (Rust types, constants, tests, inline doc-comments, `Cargo.toml`, `brand/tokens.json`, `os/boards/*`, and `quackctl` introspection) so specs never drift from source.
- **Knowledge layers by decay rate:**
  - **Roadmap & tasks** → [GitHub Issues & Milestones](https://github.com/Guydada/quack/issues) (never in Markdown; keep issues & comments 100% free of personal data, private paths, or hostnames).
  - **Thesis & direction** → Thin root constitutional docs below (loaded **on demand**, never repeated here).
  - **Workflows & verification** → `.agents/skills/*/SKILL.md` (progressive disclosure; point to code for exact schemas/constants).
  - **Architecture maps & `/llms.txt`** → Compiled from live code via `./tools/build-knowledge.py` or rendered on demand—never hand-drawn.

When changing structs, flags, ports, limits, schemas, or tuning knobs, update code, tests, and comments beside the code—**do NOT copy implementation specs into Markdown.**

## Constitutional Router (Load On Demand)

| File | Load when touching… |
|---|---|
| [`ETHOS.md`](ETHOS.md) | Product thesis, household calm bar, agentic-first decisions (`DecisionProvider`), non-goals, OSS boundary |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | System boundaries, 3-speed execution thesis, single-registry/principal model, pluggable traits, budgets |
| [`DECISIONS.md`](DECISIONS.md) | Architectural choices—check the append-only rejected-alternatives graveyard before proposing changes |
| [`DESIGN.md`](DESIGN.md) | Visual, motion, typography, and brand thesis (`brand/tokens.json` + `sync-brand-assets.py`) |
| [`SECURITY.md`](SECURITY.md) | Threat model, defense-in-depth boundaries, privacy fail-closed rules, vulnerability policy |
| [`.agents/skills/`](.agents/skills/) | Executable workflows: `quack-setup`, `quack-arch-view`, `quack-visual-qa`, `quack-integrations`, `quack-os-board`, `quack-packs-and-canvas`, `quack-character-kit` |

## Commands & Verification Gates

```sh
# Fast hygiene, doc-budget & knowledge-stack gates (run before commit)
./tools/check-docs.sh
./tools/check-spdx.sh
./tools/check-private.sh
./tools/sync-brand-assets.py --check
./tools/test-knowledge-stack.py

# Compile live llms.txt + crate SVG & run read-only Docs MCP / Q&A
./tools/build-knowledge.py --out out/knowledge
./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio

# Rust tests, unified eval & mandatory Layer-1 0 dB silent visual E2E
cargo test -p quack --lib
cargo test -p quack-agent
./tools/quack-eval.py --scope all --json
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e
./tools/verify-release.sh --full
```

ARM64 build: `cargo build --release --target aarch64-unknown-linux-gnu -p quack --no-default-features --features fbdev,gpu` (Debian 13 ARM64 cross-build toolchain/container).

## Non-Inferable Landmines

- **`0 dB` QA silence:** Never emit physical speaker sound during automated/interactive QA (`--allow-speaker-audio` is human opt-in only, blocked `20:00–09:00`). Always use `qa.lease` + `AudioTap` + visual contact sheet & motion MP4.
- **Slint UI thread & rotation invariants:** Zero blocking I/O or image decoding on the UI thread; never swallow `invoke_sync` errors with `let _ =`; keep `orient-stage` opaque during rotation (parent `opacity` ghosts children); animate float `controls-reveal` properties rather than zero-dimension sizing on overlay buttons to prevent bottom-right flashes; audit both Slint UI and WPE Canvas templates on design token changes.
- **Voice, TLS & SSRF traps:** Install `rustls` ring provider before WSS connects and reuse the shared `ClientConfig` (TLS 1.3 resumption); keep Gemini Live on `v1beta` (`v1alpha` fields like `enableAffectiveDialog`/`proactivity` throw `1007`) and never use `NON_BLOCKING` scheduling (use Instant-Ack + Rust `VoiceInbox`); never block Tokio workers on `Stream::push` or `TurnComplete` audio drain (breaks barge-in); stay on `webrtc-system` (never enable `experimental-aec3-config` or `HighPassFilter::default()` in `Aec3`) and keep `VadConfig::for_speaking_barge_in()` at `220 ms` (longer windows miss short `"Stop!"` double-talk); check IPv6 `is_loopback`/`is_unspecified` *before* `to_ipv4*` in SSRF guards; run `quackctl eval --compare-facade` on voice tool changes.
- **Evidence-based SOTA model selection:** Prefer current SOTA models when possible—newer tiers are often both cheaper/faster and higher quality than legacy or retiring defaults—but always base choices on empirical evidence. Verify current provider catalogs (e.g., live `/v1beta/models`, official docs), pin explicit model IDs instead of floating `-latest` aliases, and live-verify quality, latency, cost, and wire/schema compatibility before switching defaults.
- **Security & `panic = "abort"` traps:** Never byte-slice untrusted UTF-8 without char-boundary checks or hold `RefCell` borrows in a `match` scrutinee / across re-entrant callbacks (`take_due_pending_with` pattern)—panics abort the whole appliance; authenticate and enforce `DeviceRole::Owner` **before** reading HTTP request bodies (`companion.rs`); spawn child processes with `env_clear()` + an explicit allowlist (never leak `GEMINI_API_KEY`/`HA_TOKEN`); keep `/run/quack-camera` root-owned `0755` and private secret reads (`backup.rs`) on `read_private_regular_file` (`0600` + `O_NOFOLLOW`).
- **Device & build traps:** Use an isolated `CARGO_TARGET_DIR` per concurrent worktree; send systemd signals with `--kill-who=main` (otherwise systemd kills `uxplay`).

## Repo Hygiene

- **Upstream lineage (`m0s4ik/home-companion`):** Project Quack is a detached independent hard fork of [`m0s4ik/home-companion`](https://github.com/m0s4ik/home-companion) (`v0.3.1`). Never merge or rebase upstream; keep GPL-3.0-or-later attribution on inherited files, and check `m0s4ik/home-companion` periodically (last reviewed: `v0.4.0`) strictly for ThinkSmart View hardware, ALSA, DRM/KMS, or HA WebSocket reliability fixes to backport selectively.
- **English only**, SPDX headers required (inherited upstream files preserve `2026 Andrea Mattera`; character assets CC0). Justify any new dependency with binary size impact.
- **Zero private data:** No real IPs, family names, household entity IDs, or tokens (`ha.example`, `192.0.2.x` only); keep only built-in `characters/{alfred,bramble,truffle,tumble}/` in public releases (`check-private.sh`).
- **Regression-first:** Every bug fix ships with a failing-then-passing test (and `tools/quack-e2e.py` + `quack-visual-qa/SKILL.md` coverage for UI/UX/hardware bugs).
- **Pre-merge bar:** All hygiene, test, and `0 dB` visual gates green with concrete verification proof on referenced issues/PRs.
