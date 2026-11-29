<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Working on Project Quack (`AGENTS.md`)

Read this first. Operate with **high agent autonomy (maintainer-at-the-wheel)**: execute end-to-end through implementation, tests, `0 dB` visual QA, clean `main` merges (coordinating around sibling sessions), and hygiene without asking for routine handoffs. Escalate only for major product/UX choices, architectural pivots, risky ops, or real blockers.

## No Prose Docs — Skills-First & Why

**This repository has NO `docs/` directory and forbids hand-written technical manuals or static architecture charts.** Enforced by `./tools/check-docs.sh` (`AGENTS.md <= 120` lines, zero `docs/` dir, zero broken links).

**Why ("Best part is no part"):**
1. **Code & schemas are current truth.** Rust types, `Cargo.toml`, `brand/tokens.json`, `boards/*.toml`, and `quackctl` introspection cannot drift; prose manuals rot on every PR.
2. **Prose bloats context and degrades agents.** Empirical benchmarks (*Evaluating AGENTS.md*, arXiv:2602.11988) and Harness Engineering show overstuffed overviews inflate inference cost >20% without lifting accuracy. Keep auto-loaded context strictly minimal and non-inferable.
3. **Separate knowledge by decay rate:**
   - **Roadmap & tasks** → GitHub Milestones & Issues (never in repo markdown).
   - **Approach & invariants** → Thin root constitutional docs below (loaded **on demand**, never repeated here).
   - **Workflows & contracts** → `.agents/skills/*/SKILL.md` (progressive disclosure: ~50 tokens idle, loaded with scripts/evals only when triggered).
   - **Architecture** → Split into slow boundaries (`ARCHITECTURE.md`), immutable rejected-alternatives memory (`DECISIONS.md`), and **generated / on-demand charts** (`cargo metadata`, `quackctl`, live agent renders—never hand-drawn static charts).

Never create a `docs/` folder or explain *how* current code works in markdown. When a durable rule or dead end emerges, add one line to `DECISIONS.md`, a check in CI, or an executable step in a skill.

## Constitutional Router (Load On Demand)

| File | Load when touching… |
|---|---|
| [`ETHOS.md`](ETHOS.md) | Product/UX trade-offs, household calm, agentic-first decisions (`DecisionProvider`), non-goals, OSS boundary |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | Crate/trait seams, System 1/1.5/2 split, `VoiceFacade`/`VoiceInbox`/`System2Provider`, `BoardProfile`, RAM/FPS budgets |
| [`DECISIONS.md`](DECISIONS.md) | Architectural choices—check the append-only rejected-alternatives graveyard before proposing changes |
| [`DESIGN.md`](DESIGN.md) | Any UI, icon, palette, typography, startup welcome, or brand asset (`brand/tokens.json` + `sync-brand-assets.py`) |
| [`SECURITY.md`](SECURITY.md) | Auth, listeners, outbound fetchers, plugins, tools, camera privacy gates, sandboxing, or parsers |
| [`.agents/skills/`](.agents/skills/) | Executable skills: `quack-setup`, `quack-arch-view`, `quack-visual-qa`, `quack-integrations`, `quack-os-board`, `quack-packs-and-canvas` |

## Commands & Verification Gates

```sh
# Fast hygiene, doc-budget & knowledge-stack gates (always run before commit)
./tools/check-docs.sh
./tools/check-spdx.sh
./tools/check-private.sh
./tools/sync-brand-assets.py --check
./tools/test-knowledge-stack.py

# Compile live llms.txt, crate SVG & run grounded Docs Agent / read-only MCP
./tools/build-knowledge.py --out out/knowledge
./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio

# Rust tests & desktop simulator
cargo test -p home-companion --lib
cargo test -p quack-agent
cargo run -p home-companion -- --simulator

# Unified eval & mandatory Layer-1 0 dB silent visual E2E (blocks hardware flashing)
./tools/quack-eval.py --scope all --json
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e
./tools/verify-release.sh --full
```

ARM64 release build: `cargo build --release --target aarch64-unknown-linux-gnu -p home-companion --no-default-features --features fbdev,gpu` (use `quack-gate2-builder:trixie`; `git checkout Cargo.lock` if a local patch touched it).

## Non-Inferable Gotchas

- **`0 dB` QA silence is mandatory:** Never emit physical speaker audio during automated/interactive QA (`--allow-speaker-audio` is strictly human opt-in with `20:00–09:00` quiet-hours block). Always acquire `qa.lease` and inspect `AudioTap` WAV + `workflow-contact-sheet.png` + `motion-proof.mp4`.
- **Exclusive character ownership:** When `[quack] enabled = true`, `UiOptions::quack_managed_character` stays `true` and `QuackUiDriver::wire_callbacks` runs *after* `Ui::new()`; never let stock `Ui` overwrite stage poses with Alfred (guarded by `scenario_4_quack_character_switch_not_overwritten_by_ui_alfred`).
- **Slint UI thread (`<16.6 ms`):** Zero HTTP, disk I/O, PNG decode, or subprocesses on the UI thread; never swallow `invoke_sync` errors with `let _ =`.
- **Slint rotation & layout traps:** On `changed portrait =>`, snap hidden drawers via `orient-snapping`; pass explicit `width`/`height` on `if`-mounted overlays; set explicit `x: 0px; y: 0px;` on full-width `QuackPageHeader` inside `Rectangle` parents; set `width: self.preferred-width;` on right-aligned `HorizontalLayout`s in clipped rows; keep `orient-stage` opaque with a flat `#000000` settle veil (parent `opacity` ghosts children). Audit both Slint (`crates/spike-ui/ui/`) and WPE Canvas templates on token changes.
- **Voice & TLS traps:** Install `rustls::crypto::ring::default_provider().install_default()` before WSS connects. Never use Gemini Live `NON_BLOCKING` wire scheduling (`WS 1007`, hallucinations)—use Instant-Ack + `JobRegistry` + Rust `VoiceInbox` (`WHEN_IDLE`). Run `quackctl eval --compare-facade` after any voice tool change (`<= 6,800 B` ceiling, `"confirmed"` stripped).
- **IPv6 SSRF trap:** In `is_blocked_ipv6`, check `is_loopback()` / `is_unspecified()` *before* `to_ipv4_mapped()` / `to_ipv4()` (`::1.to_ipv4()` returns `Some(0.0.0.1)`).
- **Build & signals:** Never share one Cargo target cache across two worktrees mounted at the same `/work` path. Keep `rusqlite` aligned (`0.37`). Always send device signals with `systemctl kill --kill-who=main` (without it, systemd kills `uxplay`).
- **Lead thinker + fast workers:** On frontier models, own architecture, diagnosis, and visual review; delegate bounded edits, builds, and test runs to faster worker subagents.

## Repo Hygiene Rules

- **English only**, SPDX headers required (`crates/home-companion/` keeps `2026 Andrea Mattera`; character assets CC0). Justify any new dependency with binary size impact.
- **Zero private data:** No real IPs, family names, household entity IDs, or tokens (`ha.example`, `192.0.2.x` only). Keep only `characters/alfred/` in public releases (`check-private.sh`).
- **Regression-first:** Every bug fix ships with a failing-then-passing regression test (and `tools/quack-e2e.py` + `quack-visual-qa/SKILL.md` entry for UI/UX/hardware bugs).
- **End-of-work hygiene:** Clean `main`-only git (no stale branches/worktrees), all 4 hygiene gates green, temp `/tmp/quack-*` cleaned while preserving persistent Cargo caches, and completed issues closed with commit + verification proof.
