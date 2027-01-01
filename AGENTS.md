<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Project Quack (`AGENTS.md`)

Code, Rust types, tests, `brand/tokens.json`, `os/boards/*`, and `tools/check-invariants.py` are the source of truth.

## Commands

```sh
./tools/check-invariants.py && ./tools/check-invariants.py --self-test
./tools/check-spdx.sh && ./tools/check-private.sh
python3 tools/test-deploy-tiers.py && python3 tools/test-quack-paired-trials.py && python3 tools/quack-routine-ui.py --self-test --json
./tools/build-builder-image.sh                               # one-time ARM64 Docker builder image
./tools/quack-cargo.sh cargo test --locked -p quack-agent
./tools/quack-cargo.sh cargo test --locked -p quack --lib --no-default-features --features fbdev,gpu,qa,webrtc-system
python3 tools/quack-eval.py --scope <os|voice|spatial|media|ui|all> --json
python3 tools/quack-eval.py --gate household --voice-target "$complaint" --voice-evidence "$evidence" --json
python3 tools/quack-eval.py --gate soak --unit "$unit" --since 6h --json
uv run --script tools/quack-audio-judge.py packs|classify|ingest --json   # 0 dB local audio QA & baby/kitchen triage
quackctl traces --last 10 --json && quackctl health --since 24h --json    # inspect TurnTrace / wake telemetry
```

## Daily feedback

Start with the smallest reproducible issue and a working neighboring case. For a local diagnostic pipe `quackctl traces --last 2000 --json` into `python3 tools/quack-field-eval.py --brief --since 30m` on the device. Keep raw traces and history local. Check build, model, flagged turns, cue counts and the timing comparison. Missing measurements stay unknown.

For fast development run `python3 tools/quack-eval.py --gate regressions --activity voice-feedback` for chimes or the activity suggested by the trace summary. Repeat `--activity` for related cases. Run before and after a fix. A focused result has no release authority.

## Deployment tiers

Default to **zero new provider calls**. Test each fix locally, then validate a committed batch once. Use the fleet planner or `python3 tools/quack-deploy.py --inventory "$inventory"` for a verified inventory array. Uncommitted edits get a provisional preview only. Add `--validate` on a clean commit to run the selected checks offline. The planner compares every installed revision and active route. Unknown impact or conflicting references block promotion.

- **0** Use readback and backup for supported settings. Skip device builds for docs and controller-only changes.
- **1** For isolated visual edits, verify both orientations and the focused UI tests. Reuse only proven unchanged checks.
- **2** For device behavior, audio, packaging or OS changes, run silent local checks and the relevant recovery tests. Include `--with-os` for overlays.
- **3** For replayed voice behavior, re-score existing paired evidence for the active providers. When a required family comparison is missing and credits suffice, run bounded paired trials (up to 390 turns per active provider across all devices) autonomously without pausing to ask for approval—only when genuinely needed.
- **4** Only an explicit `--full-release` requests all models, profiles and targets. From scratch that covers 2,440 turns; run only when needed and credits suffice.

Keep all required receipt checks. The fleet controller deploys verified UI-only updates in parallel by default. Keep per-device boot checks and rollback. For other builds or `--rolling`, verify the canary before continuing. Never automatically sign in, switch providers, retry failed trials blindly, or request paid review. Follow [household validation](.agents/skills/quack-diagnostics/SKILL.md#household-validation) for the preflight budget preview, bounded execution, and stop conditions.

## Rules Automated Checks Cannot Catch

- Follow BPINP (Best Part Is No Part) — keep changes clean and minimal, and research SOTA / existing solutions outside the repo before reinventing the wheel.
- Keep automated QA strictly `0 dB` silent (`--allow-speaker-audio` is human opt-in only, blocked `20:00–09:00`).
- Before changing voice behavior, reproduce the failure and a working neighbor with [household validation](.agents/skills/quack-diagnostics/SKILL.md#household-validation). Require a verified release receipt before promotion. An explicitly permitted canary stays labeled `canary-degraded`.
- Ship regression tests for behavior changes and inspect Landscape (`1280×800`) + Portrait (`800×1280`) visual output for UI edits.
- Treat observability as part of done: ship zero-PII `log::kv` events (`event="..."`), `TurnTrace`/`device.diagnostics` telemetry, and `tools/quack-eval.py` scorecards with behavior changes, and load [`.agents/skills/quack-diagnostics/SKILL.md`](.agents/skills/quack-diagnostics/SKILL.md) whenever diagnosing voice, wake, audio, or Sound Pack issues.
- Keep commits English-only with zero private data (`ha.example`, `192.0.2.x` only); never merge/rebase upstream `m0s4ik/home-companion`.
- **Git:** Work directly on `main` with linear commits (no feature branches, worktrees, or PRs); run the fast gate before pushing.
