<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Project Quack (`AGENTS.md`)

Code, Rust types, tests, `brand/tokens.json`, `os/boards/*`, and `tools/check-invariants.py` are the source of truth.

## Commands

```sh
./tools/check-invariants.py && ./tools/check-invariants.py --self-test
./tools/check-spdx.sh && ./tools/check-private.sh
./tools/build-builder-image.sh                               # one-time ARM64 Docker builder image
./tools/quack-cargo.sh cargo test --locked -p quack-agent
./tools/quack-cargo.sh cargo test --locked -p quack --lib --no-default-features --features fbdev,gpu,qa,webrtc-system
python3 tools/quack-eval.py --scope <os|voice|spatial|media|ui|all> --json
python3 tools/quack-eval.py --gate household --voice-target "$complaint" --voice-evidence "$evidence" --json
python3 tools/quack-eval.py --gate soak --unit "$unit" --since 6h --json
uv run --script tools/quack-audio-judge.py packs|classify|ingest --json   # 0 dB local audio QA & baby/kitchen triage
quackctl traces --last 10 --json && quackctl health --since 24h --json    # inspect TurnTrace / wake telemetry
```

## Rules Automated Checks Cannot Catch

- Follow BPINP (Best Part Is No Part) — keep changes clean and minimal, and research SOTA / existing solutions outside the repo before reinventing the wheel.
- Keep automated QA strictly `0 dB` silent (`--allow-speaker-audio` is human opt-in only, blocked `20:00–09:00`).
- Before changing voice behavior, reproduce the failure and a working neighbor with [household validation](.agents/skills/quack-diagnostics/SKILL.md#household-validation). Require a passing release receipt before promotion.
- Ship regression tests for behavior changes and inspect Landscape (`1280×800`) + Portrait (`800×1280`) visual output for UI edits.
- Treat observability as part of done: ship zero-PII `log::kv` events (`event="..."`), `TurnTrace`/`device.diagnostics` telemetry, and `tools/quack-eval.py` scorecards with behavior changes, and load [`.agents/skills/quack-diagnostics/SKILL.md`](.agents/skills/quack-diagnostics/SKILL.md) whenever diagnosing voice, wake, audio, or Sound Pack issues.
- Keep commits English-only with zero private data (`ha.example`, `192.0.2.x` only); never merge/rebase upstream `m0s4ik/home-companion`.
- **Git:** Work directly on `main` with linear commits (no feature branches, worktrees, or PRs); run the fast gate before pushing.
