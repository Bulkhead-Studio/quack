---
name: quack-packs-and-canvas
description: >-
  Workflows, invariants, and source pointers for quack-web Canvas IPC,
  character kits and Streaming WebP rigs, locales, and the Sound Pack v2 media
  builder.
---

# WebView/Canvas IPC, Character Kits, Locales & Sound Packs

**Thesis:** Keep protocol headers, rig security bounds, locale keys, and media specs authoritative in code—never copy struct layouts or byte constants into Markdown.

## 1. `quack-web` Socket Protocol & Canvas Mode

- **Authoritative code:** `crates/webview-proto/src/lib.rs` (Rust) and `web/quack-web/protocol.h` (C), kept in lockstep by `web/protocol-test.c`.
- **Non-inferable invariants:**
  - Single Unix `SOCK_SEQPACKET` socket with dma-buf fds over `SCM_RIGHTS`.
  - Canvas Mode loads strictly under `quack-asset://` with offline CSP and exits cleanly on close so idle WPE RAM drops to `0 MiB`.
  - On Adreno 506 / freedreno, `eglQueryDmaBufModifiersEXT` supports linear modifiers only (`DRM_FORMAT_MOD_LINEAR` / `INVALID`)—check `protocol.h` and renderer code before adding modifier negotiation.
- **Verify:**
  ```sh
  cc -std=c11 -Wall -Wextra -Werror -o /tmp/protocol-test web/protocol-test.c && /tmp/protocol-test
  cargo test -p webview-proto
  ```

## 2. Character Kits & Streaming Transparent WebP Rigs

- **Authoritative code:** `crates/character/src/lib.rs` (`character.toml` loader, foreground/feet alignment math) and `crates/character/src/rig.rs` (`rig.json` v1 schema & all `RIG_MAX_*` security/RAM bounds).
- **Direction:** Ship cohesive, zero-slicing transparent WebP / Animated WebP clips in `rig/` (`sleep`/`dnd` always `0 fps` stills); cutout body-part slicing is retired. Keep only built-in `characters/{alfred,bramble,truffle,tumble}/` in public releases (`./tools/check-private.sh`); see [`quack-character-kit`](../quack-character-kit/SKILL.md) for creating built-in and BYOC character packs.
- **Verify:** `cargo test -p character`

## 3. Locales

- **Authoritative source:** `locales/en.toml` is the canonical key reference (`crates/locale/src/lib.rs` enforces unknown-key errors and English fallback). Character dialogue lives in `character.toml`, not `locales/`.
- **Verify:** `cargo test -p locale` (`-- --nocapture` prints missing translations).

## 4. Sound Pack v2 Pipeline (`tools/quack-pack-builder`)

- **Authoritative code:** `packs/packs-catalog.toml`, `tools/quack-pack-builder/build_packs.py`, `tools/quack-pack-builder/audit_packs.py`, and `tools/quack-pack-builder/eval_sounds_agent.py`.
- **Rule:** Never commit generated binary images or audio to Git (default output goes to `/tmp/quack-sound-packs-v2/`). Keep all QA strictly `0 dB` silent and prefer rich photorealistic scenes (dual-orientation center-safe framing for generated visuals, zero engravings/diagrams/white cutouts).
- **Verify catalog & multimodal QA:**
  ```sh
  ./tools/quack-pack-builder/build_packs.py --validate-catalog
  ./tools/quack-pack-builder/audit_packs.py --packs-dir /tmp/quack-sound-packs-v2 --out /tmp/sounds-audit.json
  ./tools/quack-pack-builder/eval_sounds_agent.py --out /tmp/sounds-voice-eval.json
  ```
