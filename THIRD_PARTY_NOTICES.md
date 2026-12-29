<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Third-Party Notices & Licensing (`THIRD_PARTY_NOTICES.md`)

Project Quack is a dual-zone open-source monorepo:

- **MIT Zone** (`crates/quack-agent/`, `crates/quack-mobile-ffi/`, `ios/`): licensed under the [MIT License](crates/quack-agent/LICENSE-MIT), 100% post-fork clean-boundary code with zero GPL dependencies.
- **GPL-3.0-or-later Zone** (`crates/quack/`, `crates/audio/`, `crates/wakeword/`, `crates/spike-ui/`, `crates/character/`, `crates/locale/`, `crates/webview-proto/`, `os/`, `packaging/`, `tools/`, `web/`): licensed under the [GNU General Public License v3.0 or later](LICENSE).

## Upstream Project Attribution

- **`m0s4ik/home-companion` (v0.3.1)** by Andrea Mattera — GPL-3.0-or-later. Project Quack originally forked `home-companion` (built for `thinksmart-view-debian`) and preserves upstream copyright headers on all inherited appliance files.

## Vendored & Patched Third-Party Source

See [`third_party/README.md`](third_party/README.md) and [`crates/wakeword/THIRD_PARTY.md`](crates/wakeword/THIRD_PARTY.md) for patch summaries and verbatim license notices.

| Component | Version / Ref | License | Location / Notice |
|---|---|---|---|
| **femtovg** (rotation & glyph-atlas patch) | `0.27.0` | MIT OR Apache-2.0 | [`third_party/femtovg/`](third_party/femtovg/LICENSE-MIT) |
| **i-slint-backend-linuxkms** (dynamic rotation patch) | `1.18.1` | GPL-3.0-only (or Slint commercial) | [`third_party/i-slint-backend-linuxkms/`](third_party/i-slint-backend-linuxkms/README.md) |
| **Slint** UI toolkit | `1.18.x` | GPL-3.0-only (or Slint commercial) | Cargo dependency (`crates/quack`, `crates/spike-ui`) |
| **TensorFlow Lite Micro**, **microfrontend**, **FlatBuffers** | pinned in `fetch-tflm.sh` | Apache-2.0 | [`crates/wakeword/THIRD_PARTY.md`](crates/wakeword/THIRD_PARTY.md) |
| **KISS FFT** | `131.2.0` | BSD-3-Clause | [`crates/wakeword/THIRD_PARTY.md`](crates/wakeword/THIRD_PARTY.md) |
| **WebRTC Audio Processing 2** (AEC3 / AGC2) | system / Cargo binding | BSD-3-Clause | Appliance audio pipeline (`crates/audio`) |

## Bundled & Runtime ML Models

| Asset | License | Provenance & Notes |
|---|---|---|
| [`third_party/silero-vad/silero-vad-6.3.onnx`](third_party/silero-vad/LICENSE) | MIT | Silero Team (`snakers4/silero-vad` v6.3), embedded in appliance binary |
| **WhisperWake encoder** (`tiny-encoder.int8.onnx`, downloaded at pack build) | MIT | OpenAI Whisper (`openai/whisper`), INT8 ONNX export via `k2-fsa/sherpa-onnx` |
| [`packaging/wake-pack/hey_quack.qwake`](packaging/wake-pack/hey_quack.sources.json) | GPL-3.0-or-later | Linear probe trained solely on open-licensed datasets pinned in `hey_quack.sources.json` |
| [`wakewords/en/stop.tflite`](wakewords/en/LICENSE-stop) | Apache-2.0 | Kevin Ahrendt / OHF-Voice `micro-wake-word` Stop beta `20241017.5` |
| [`wakewords/quickphrases/snooze.tflite`](wakewords/quickphrases/LICENSE-snooze) | CC0-1.0 | Project Quack synthetic multi-accent microWakeWord v2 model |
| Test fixtures (`okay_nabu`, `okay_alfred`, `hey_quack` WAVs) | Apache-2.0 / MIT / CC BY 4.0 | Test-only fixtures documented in [`crates/wakeword/fixtures/README.md`](crates/wakeword/fixtures/README.md) |

## Bundled Fonts

All bundled UI fonts are licensed under the **SIL Open Font License 1.1 (OFL-1.1)**:

- **DM Sans** — The DM Sans Project Authors ([`DM-Sans-LICENSE.txt`](crates/spike-ui/fixtures/fonts/DM-Sans-LICENSE.txt))
- **Heebo** — The Heebo Project Authors ([`Heebo-LICENSE.txt`](crates/spike-ui/fixtures/fonts/Heebo-LICENSE.txt))
- **Noto Sans (Cyrillic subset)** — Google LLC ([`NotoSans-LICENSE.txt`](crates/spike-ui/fixtures/fonts/NotoSans-LICENSE.txt))

## Appliance System Dependencies & External Releases

- **Device OS / Media / AirPlay / Speaker Worker:** Linux DRM/GBM/EGL/Mesa, `libmpv2` (LGPL-2.1+/GPL-2.0+), WPE WebKit (LGPL-2.1/BSD), `UxPlay` `1.73.7` (GPL-3.0, patches in `tools/airplay/`), `btproxy`, `MediaMTX` (MIT), `ONNX Runtime` (MIT), `sherpa-onnx` / `3D-Speaker CAM++` (Apache-2.0), `Pyannote` segmentation (MIT).
- **Stock Sound Packs (`sound-packs-v3.0` release asset):** 287 curated packs distributed separately as an immutable release tarball containing a complete generated per-asset `ATTRIBUTION.md` (CC0-1.0, CC-BY, CC-BY-SA, and Public Domain assets only).
- **UI Test Fixtures (`crates/spike-ui/fixtures/`):** Synthetic test artwork created for Project Quack visual regression tests ([`crates/spike-ui/fixtures/README.md`](crates/spike-ui/fixtures/README.md), CC0-1.0).
