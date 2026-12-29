<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Contributing to Project Quack (`CONTRIBUTING.md`)

Project Quack is a local-first, multilingual family voice hub built in pure Rust, Slint, and native SwiftUI. Code, Rust types, tests, [`brand/tokens.json`](brand/tokens.json), and [`tools/check-invariants.py`](tools/check-invariants.py) are the source of truth—please check [`AGENTS.md`](AGENTS.md) and [`DECISIONS.md`](DECISIONS.md) before opening large changes.

## Licensing & License Firewall

This repository enforces a strict dual-zone license boundary verified in CI:

| Scope | License | Enforcement |
|---|---|---|
| `crates/quack-agent/`, `crates/quack-mobile-ffi/`, `ios/` | **MIT** ([`LICENSE-MIT`](crates/quack-agent/LICENSE-MIT)) | Zero GPL code or GPL transitive dependencies; `SPDX-License-Identifier: MIT` required |
| `crates/quack/`, `crates/audio/`, `crates/wakeword/`, `crates/spike-ui/`, `os/`, `packaging/`, `tools/`, `web/` | **GPL-3.0-or-later** ([`LICENSE`](LICENSE)) | `SPDX-License-Identifier: GPL-3.0-or-later` required |

Every source, script, config, and YAML file must carry valid `SPDX-License-Identifier` and `SPDX-FileCopyrightText` headers (`./tools/check-spdx.sh`). Never copy GPL code or upstream `m0s4ik/home-companion` code into the MIT zone.

## Local Development & Verification

Run the hygiene and unit suites locally before opening a pull request:

```sh
./tools/check-docs.sh
./tools/check-dead-code.sh
./tools/check-invariants.py && ./tools/check-invariants.py --self-test
./tools/check-spdx.sh
./tools/check-license-firewall.py --require-cargo-metadata
./tools/check-private.sh
uv run --script tools/sync-brand-assets.py --check
./tools/test-knowledge-stack.py

# Native host Rust unit suites (fast inner loop on Linux/macOS):
# Fetch TFLite Micro once (`crates/wakeword/tools/fetch-tflm.sh`) and point
# `QUACK_ORT_LIB` at ONNX Runtime (`libonnxruntime.so`/`.dylib`) for Silero VAD tests.
cargo test --locked -p quack-agent
cargo test --locked -p quack --lib --features qa
cargo test --locked -p audio -p wakeword -p character -p locale -p webview-proto

# Containerized Debian 13 ARM64 device builds, 0 dB simulator E2E & release verification:
# Auto-detects Docker first (override with `QUACK_CONTAINER_RUNTIME=docker|podman|container`).
# On x86_64 Linux hosts, `linux/arm64` runs via `qemu-user-static-binfmt` (`qemu-aarch64`).
./tools/build-builder-image.sh                                # builds `quack-gate2-builder:trixie` once
./tools/quack-cargo.sh build-device --release                 # ARM64 ThinkSmart binaries + WebRTC AEC3
./tools/quack-sim.sh e2e                                      # 0 dB headless visual E2E (landscape + portrait)
./tools/verify-release.sh                                     # containerized release test matrix
```

Notes for Linux workstations:
- `tools/quack-cargo.sh`, `tools/quack-sim.sh`, `tools/verify-release.sh`, and `tools/quack-eval.py` share persistent caches under `~/.cache/quack-{cargo,target,sccache,webrtc-aarch64,wake-pack}`.
- Native iOS companion builds (`ios/QuackCompanion`) still require macOS + Xcode.

For UI changes, render and inspect both Landscape (`1280x800`) and Portrait (`800x1280`) output (for example via `./tools/quack-sim.sh e2e` or headless `--renderer headless --screenshot`). Keep all automated tests strictly `0 dB` silent.

## Pull Request Guidelines

- **Small, focused diffs with regression tests:** Ship tests covering edge and error paths alongside behavior changes; include zero-PII `log::kv` (`event="..."`) telemetry when altering voice, audio, or wake behavior.
- **No prose `docs/` sprawl:** Keep technical specs in code/doc-comments, architectural choices and rejected alternatives in [`DECISIONS.md`](DECISIONS.md), and runbooks in `.agents/skills/`.
- **English-only & privacy-clean:** Use only RFC 2606 / RFC 5737 placeholders (`ha.example`, `192.0.2.x`) and zero personal paths, tokens, or household recordings.
- **Detached fork:** Do not merge or rebase upstream `m0s4ik/home-companion` branches.
- **Security issues:** Report vulnerabilities privately per [`SECURITY.md`](SECURITY.md).
