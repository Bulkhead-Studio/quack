<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Working on Project Quack (`AGENTS.md`)

Read this first. Operate with **high agent autonomy (maintainer-at-the-wheel)**: execute end-to-end through implementation, tests, `0 dB` visual QA, clean `main` merges (coordinating around sibling sessions), and hygiene without asking for routine handoffs. Escalate only for major product/UX choices, architectural pivots, risky ops, or real blockers.

## Markdown = Thesis & Direction · Code = Technical Details

**This repository has NO `docs/` directory and forbids technical manuals or hand-maintained architecture charts.** Enforced by `./tools/check-docs.sh` (`AGENTS.md <= 120` lines, zero `docs/` dir, zero broken links).

**Core rule ("Best part is no part"):**
- **Markdown files capture ONLY general thesis, direction, values, boundaries, rejected dead ends, and repeatable workflows.**
- **Technical details live strictly in code** (Rust types, constants, tests, inline doc-comments, `Cargo.toml`, `brand/tokens.json`, `os/boards/*`, and `quackctl` introspection) because technical details change constantly and rot immediately when copied into prose.
- **Why:** Empirical studies (*Evaluating AGENTS.md*, arXiv:2602.11988) and Harness Engineering show duplicating code details in Markdown drifts on every PR and inflates agent cost >20% without improving accuracy.
- **Knowledge layers by decay rate:**
  - **Roadmap & tasks** → [GitHub Milestones, Issues & Sub-issues](https://github.com/Guydada/quack/issues) (never in Markdown; milestones `v1.x Active`, `V2 / Deferred`; labels `P0`–`P2`, `bug`, `enhancement`, `security`; keep issues & comments 100% free of personal data, private paths, or hostnames).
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
| [`.agents/skills/`](.agents/skills/) | Executable workflows: `quack-setup`, `quack-arch-view`, `quack-visual-qa`, `quack-integrations`, `quack-os-board`, `quack-packs-and-canvas` |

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
cargo test -p home-companion --lib
cargo test -p quack-agent
./tools/quack-eval.py --scope all --json
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e
./tools/verify-release.sh --full
```

ARM64 build: `cargo build --release --target aarch64-unknown-linux-gnu -p home-companion --no-default-features --features fbdev,gpu` (inside `quack-gate2-builder:trixie`).

## Non-Inferable Landmines

- **`0 dB` QA silence:** Never emit physical speaker sound during automated/interactive QA (`--allow-speaker-audio` is human opt-in only, blocked `20:00–09:00`). Always use `qa.lease` + `AudioTap` + visual contact sheet & motion MP4.
- **Slint UI thread & rotation invariants:** Zero blocking I/O or image decoding on the UI thread; never swallow `invoke_sync` errors with `let _ =`; keep `orient-stage` opaque during rotation (parent `opacity` ghosts children); audit both Slint UI and WPE Canvas templates on design token changes.
- **Voice, TLS & SSRF traps:** Install `rustls` ring provider before WSS connects; never use Gemini Live `NON_BLOCKING` scheduling (use Instant-Ack + Rust `VoiceInbox`); check IPv6 `is_loopback`/`is_unspecified` *before* `to_ipv4*` in SSRF guards; run `quackctl eval --compare-facade` on voice tool changes.
- **Device & build traps:** Never share one Cargo target cache across two worktrees at the same `/work` mount; send systemd signals with `--kill-who=main` (otherwise systemd kills `uxplay`).
- **Lead thinker + fast workers:** On frontier models, own direction, diagnosis, and visual review; delegate bounded edits, builds, and tests to faster worker subagents.

## Repo Hygiene

- **English only**, SPDX headers required (`crates/home-companion/` keeps `2026 Andrea Mattera`; character assets CC0). Justify any new dependency with binary size impact.
- **Zero private data:** No real IPs, family names, household entity IDs, or tokens (`ha.example`, `192.0.2.x` only); keep only `characters/alfred/` in public releases (`check-private.sh`).
- **Regression-first:** Every bug fix ships with a failing-then-passing test (and `tools/quack-e2e.py` + `quack-visual-qa/SKILL.md` coverage for UI/UX/hardware bugs).
- **End-of-work hygiene:** Clean `main`-only git (no stale branches/worktrees), all hygiene gates green, `/tmp/quack-*` pruned while keeping persistent Cargo caches, and finished issues closed with commit + proof.
