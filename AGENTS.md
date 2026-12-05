<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Project Quack (`AGENTS.md`)

Code, Rust types, tests, `brand/tokens.json`, `os/boards/*`, and `tools/check-invariants.py` are the source of truth.

## Commands

```sh
./tools/check-invariants.py && ./tools/check-invariants.py --self-test
./tools/check-docs.sh && ./tools/check-spdx.sh && ./tools/check-private.sh
./tools/quack-cargo.sh cargo test --locked -p quack-agent
./tools/quack-cargo.sh cargo test --locked -p quack --lib --no-default-features --features fbdev,gpu,qa,webrtc-system
```

## Rules Automated Checks Cannot Catch

- Keep automated QA strictly `0 dB` silent (`--allow-speaker-audio` is human opt-in only, blocked `20:00–09:00`).
- Ship regression tests for behavior changes and inspect Landscape (`1280×800`) + Portrait (`800×1280`) visual output for UI edits.
- Keep commits English-only with zero private data (`ha.example`, `192.0.2.x` only); never merge/rebase upstream `m0s4ik/home-companion`.
