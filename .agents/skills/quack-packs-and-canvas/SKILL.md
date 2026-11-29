---
name: quack-packs-and-canvas
description: >-
  Work on home-companion-web SOCK_SEQPACKET + v3 Canvas Mode protocol,
  character kits (character.toml v1, rig.json v1 WebP, feet alignment),
  locales, and the Sound Pack v2 media pipeline.
---

# Quack WebView/Canvas Protocol, Character Kits, Locales & Sound Packs

Use this skill when modifying `home-companion-web` IPC, adding/validating character kits or locales, or running the Sound Pack v2 builder.

## 1. `home-companion-web` Socket Protocol v3 (`SOCK_SEQPACKET` + Canvas Mode)

`home-companion` (body) connects to `home-companion-web` (helper) over a single Unix `SOCK_SEQPACKET` socket (`home-companion-web.sock`); dma-buf frame planes travel over `SCM_RIGHTS`.

- **Synced implementations:** `crates/webview-proto` (Rust) and `web/home-companion-web/protocol.h` (C), verified identically by `web/protocol-test.c`:
  ```sh
  cc -std=c11 -Wall -Wextra -Werror -o /tmp/protocol-test web/protocol-test.c && /tmp/protocol-test
  ```
- **Test stand-ins:** `crates/webview-fake` (producer) and `crates/webview-viewer` (KMS viewer).

### Framing & Buffer Lifecycle

- **8-byte little-endian header:** `u16 type`, `u16 flags (0)`, `u32 length` (whole packet size, max **64 KiB**). Timestamps are `CLOCK_MONOTONIC` ns (`u64`); strings are UTF-8 without NUL, `u32` length-prefixed and zero-padded to 4 bytes. Receivers skip unknown message types (closing attached fds) and ignore trailing fields.
- **Messages `1..19`:** `1 hello`, `2 frame` (`FRAME_FDS = 1` sends 1 fd per plane on first use of a buffer id; later frames of that id omit fds), `3 drop` (destroy EGLImage/GL texture, no `release`), `4 release` (body finished sampling), `5 presented` (`PRESENTED_SKIPPED = 1` if never shown; every `frame` gets one), `6 show`, `7 hide`, `8 touch` (`kind` 0 down / 1 motion / 2 up / 3 cancel; 270° panel rotation on ThinkSmart View: `view_x = (1 - raw_y/1279)*1280`, `view_y = raw_x/799*800`), `9 menu`, `10 menu-result`, `11 load`, `12 reload`, `13 back`, `14 state`, `15 confirm`, `16 confirm-result`, `17 guard`, `18 pause` (v2), `19 resume` (v2).
- **Synchronisation:** Implicit via `msm` reservation objects—helper calls `glFlush` before sending; body GPU reads wait for it.

### Version 3 Canvas Mode (`--canvas`, Messages `20..24`)

| Type | Name | Dir | Size | Contract |
|---|---|---|---|---|
| `20` | `resize` | B→H | `20` | `u32 width, u32 height, u32 scale × 1000` (`0` keeps scale); dynamically switches `1280×800` ↔ `800×1280` and calls `window.quack._setViewport(w, h)` |
| `21` | `canvas-load` | B→H | `20 + strings` | `u32 flags, u32 base_url_len, u32 content_len, base_url, content`. Exactly one flag bit: bit 0 (`1`) = inline HTML (≤ 48 KiB recommended), bit 1 (`2`) = canonical staged file path under `--asset-canvas-dir` (≤ 128 KiB). `base_url` defaults to `quack-asset://canvas/` and **must** use `quack-asset://`. Injects offline CSP, Mint CSS tokens, and `window.quack` |
| `22` | `canvas-command` | B→H | `12 + json` | `u32 json_len, json` (`{"command":"...","args":{...},"round_id":1,"viewport":{...}}`) → `window.quack._dispatchCommand(...)` (`<50 ms` Voice → Canvas steering) |
| `23` | `canvas-event` | H→B | `12 + json` | `u32 json_len, json` emitted via `window.webkit.messageHandlers.quack` (`state`, `prompt`, `sfx`, `health`) |
| `24` | `canvas-close` | B→H | `8` | Unloads page (`about:blank`) and exits helper cleanly so idle RAM drops to `0 MiB` |

### Adreno 506 / freedreno DMA-BUF Constraints

- Accepted fourccs: `AR24` (ARGB8888), `XR24` (XRGB8888), `AB24`, `XB24` (alpha ignored).
- On ThinkSmart View (Adreno 506, freedreno, Mesa 25.0.7 / 26.3.0-rc3), `eglQueryDmaBufModifiersEXT` supports **only `DRM_FORMAT_MOD_LINEAR` (`0`)** plus `DRM_FORMAT_MOD_INVALID` (`0x00ffffffffffffff`, omit EGL modifier attributes). GBM allocates linear 1-plane buffers (stride `5120` for `1280` px).

## 2. Character Kits (`characters/<id>/`)

Public releases include only `characters/alfred/` (guarded by `./tools/check-private.sh`). Layout:

```text
characters/<id>/
  character.toml      # format = 1 manifest
  rig.json            # optional Option 1B Cutout Rig v1 + rig/*.webp
  poses/<state>.png   # 8-bit RGB/RGBA, uniform dimensions (1024x1024 for Alfred)
  animations/*.png    # optional vertical-stacked delta sheets (tools/make-animation.py)
  sounds/*.wav        # optional SFX (missing falls back to plain tone)
  stopword/<name>.json + .tflite
  grammar/<lang>.toml # optional offline Vosk reflex grammar
  README.md
```

### `character.toml` (`format = 1`) & Pose Alignment (`THRESHOLD = 24`)

- **Metadata:** `format = 1`, `id` (`[a-z0-9-]`), `name`, `license` (`CC0-1.0` | `CC-BY-4.0` | `CC-BY-SA-4.0`), `authors`, `languages` (English first), `wake_word`, `crop = [x0, y0, x1, y1]`, `mouth = [x0, y0, x1, y1]` (double-tap opens settings), `[crop_override]`, `[colors]` (`background`, `idle`, `listening`, `thinking`, `speaking`, `error` as `#rrggbb`), `[phrases.<lang>]` (Latin-1 `U+0020..U+00FF` + `… – — • «»`), optional `[voice] prefer`.
- **Poses:** Required `idle`, `listening`, `thinking`, `speaking`, `error`; optional `offline`, `muted`, `timer_finished`, `sleeping`, plus optional `poses/dnd.png` (shown 150 px wide at right foot, 55% at night). Background must be flat `colors.background` (or transparent RGBA).
- **Feet alignment rule (`crates/character/src/lib.rs`):** `figure()` classifies foreground pixels with `alpha > 128` and any RGB channel differing from `background` by **`> THRESHOLD` (`24`)**; feet are the lowest **12%** of the figure bounds. Compared with `idle`, height must be within **2%**, and feet bottom & `feet_centre` x within **1.5%** of picture height (exempting `[crop_override]` poses and `sleeping` when `fall_asleep` transitions into it).
- **Delta animation sheets:** Frame 0 opaque; subsequent frames opaque where changed (`> THRESHOLD`) and alpha 0 where unchanged; `tools/make-animation.py` builds sheets and computes `[animations.<name>].rect`.

### `rig.json` v1 WebP Rig Summary (`crates/character/src/rig.rs`)

- Optional Option 1B rig manifest (`version: 1`, `id`, `archetype`, `canvas`, `content_box`, `parts`, `bones`, `clips`) driving lossless/animated transparent `rig/*.webp` clips (`fps_cap`, `duration`, `loop`, `pause_sec`, `fx`, `slots`, `tracks`, `blink`).
- Security bounds enforced at load: `RIG_MAX_MANIFEST_BYTES = 256 KiB`, `RIG_MAX_PART_FILE_BYTES = 2 MiB`, `RIG_MAX_CLIP_FILE_BYTES = 2 MiB`, `RIG_MAX_COMPRESSED_BYTES = 6 MiB`, `RIG_MAX_CLIP_FRAMES = 300`, `RIG_MAX_PARTS = 32`, `RIG_MAX_BONES = 32`, `RIG_MAX_CLIPS = 24`, `RIG_MAX_PART_DIM = 4096`, `RIG_MAX_DECODED_BYTES = 4 MiB`, and strict no-traversal canonicalization inside `kit_dir`.
- **Verify:** `cargo test -p character`.

## 3. Locales (`locales/<code>.toml`)

- One ISO 639-1 file per language (`format = 1`, `name`, 7 `days` starting Sunday, 12 `months`, `[text]`, `[sample]`). Character dialogue lives in `character.toml`, not here.
- `locales/en.toml` is the reference: missing keys fall back to English key-by-key, unknown keys not present in `en.toml` are an error, and missing languages fall back to English. Strings must stay within the screen font set (Latin-1 + `… – — •`).
- **Verify:** `cargo test -p locale` (print missing translations with `cargo test -p locale -- --nocapture`).

## 4. Sound Pack v2 Media Pipeline (`tools/quack-pack-builder`)

Builds external Sound Pack v2 directories from `packs/packs-catalog.toml` (140+ EN/HE/RU entities with collision-free aliases). **Never commit binary images or audio to Git** (default output: `/tmp/quack-sound-packs-v2/`).

- **Requirements:** Python 3.11+ (`tomllib`), Pillow with WebP support, `ffmpeg` (`libopus`, `loudnorm`, `alimiter`, `afade`).
- **Pipeline specs:**
  - **Photos (2–3/pack):** iNaturalist S3, Wikimedia Commons, Openverse (`photograph`); rejects cartoons/SVGs/diagrams/B&W/cutouts/watermarks; 64-bit dHash dedup (`Hamming > 10`); saliency smart-crop to `1280×800` WebP (`q=78`) + `360×225` `thumb.webp`.
  - **Audio (2–3/pack):** Openverse Audio, Wikimedia Commons Audio (excluding spoken pronunciations), optional `FREESOUND_API_KEY`; trims leading silence, `-14 LUFS`, `-2 dBFS` true-peak, `1.5–6.0 s`, `12 ms` fade-in / `25 ms` fade-out, 48 kHz mono Ogg/Opus 64 kbps (or WAV), asserting **max decoded PCM `< 300` counts in first `2 ms`**.
  - **Outputs per `<canonical_id>/`:** `pack.toml` (v2), `ATTRIBUTION.md`, `thumb.webp`, `photos/photo_{1..3}.webp`, `takes/take_{1..3}.{ogg,wav}`.

```sh
./tools/quack-pack-builder/build_packs.py --validate-catalog
./tools/quack-pack-builder/build_packs.py --starter --out /tmp/quack-sound-packs-v2 --format opus --contact-sheet --qa-report
./tools/quack-pack-builder/build_packs.py --ids hammer,jet,duck,cat --out /tmp/quack-sound-packs-v2 --force --contact-sheet --qa-report
FREESOUND_API_KEY=... ./tools/quack-pack-builder/build_packs.py --all --out /tmp/quack-sound-packs-v2 --format opus --qa-report
```
