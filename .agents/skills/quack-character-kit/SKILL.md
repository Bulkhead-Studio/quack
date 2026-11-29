---
name: quack-character-kit
description: >-
  Create, normalize, pack (zero-slicing Streaming Transparent WebP & Animated
  WebP rig.json + rig/*.webp, plus optional First-Last-Frame Veo loops),
  validate, and install Project Quack built-in and BYOC (custom) character
  packs.
---

# Quack Character Kit

Build drop-in character packs for **Project Quack** that match Alfred's 2D hand-drawn ink-and-cel storybook aesthetic and pass `cargo test -p character`.

**Authoritative code:**
- Pose schema, alignment math (`THRESHOLD = 24`, lowest-12% `feet_centre`), and manifest rules: `crates/character/src/lib.rs`
- Rig v1 schema and security/RAM bounds (`RIG_MAX_*`): `crates/character/src/rig.rs`
- Pipeline scripts: `tools/character_kit.py` and `tools/rig_character.py`

## Built-in OSS vs. BYOC (Custom) Boundary

- **Built-in OSS cast (`characters/{alfred,bramble,truffle,tumble}/`):** Ships in the public repository (`CC0-1.0`, zero personal names or household data). Enforced by `./tools/check-private.sh` and `tools/character_kit.py install --builtin`.
- **BYOC / Custom packs:** Author in a private staging directory outside `characters/` (default `install` output is `out/characters/<id>`). Deploy to the device's custom packs directory (`[quack.characters].custom_dir`, default `/var/lib/home-companion/packs/characters/<id>/`) or upload via the Web Companion. Keep personal traits, voice presets, stage-height overrides, and custom Veo prompts in a private `--spec <spec.json>` file—never in this repository.

## Canonical Pack Layout

```text
<pack-id>/
  character.toml        # format = 1, [colors], [phrases.<lang>], [voice], [presence]
  README.md             # SPDX header + pose/clip summary
  persona.md            # single language-neutral spoken-voice persona (used live by quack-agent)
  poses/
    idle.png            # required 1024x1024 RGB on #03050d
    listening.png       # required
    thinking.png        # required
    speaking.png        # required
    error.png           # required
    muted.png           # optional
    offline.png         # optional (different-scene break pose + [crop_override])
    sleeping.png        # optional (dimmed ~60% for night mode)
    music_pose.png      # optional (character holding instrument / music stance)
  rig.json              # v1 zero-slicing manifest (parts={}, bones=[])
  rig/
    {idle,listening,thinking,speaking,music,error,dnd,sleep}.webp
```

Retired formats (do **not** generate): standalone floating RGBA props (`poses/dnd.png`, `poses/music.png`), sliced cutout body parts, and legacy PNG delta sheets (`animations/*.png`). System-default `grammar/`, `sounds/`, `wakeword/`, and `stopword/` live on `characters/alfred/` only—do not duplicate them on other packs.

## Workflow

### 1. Generate and approve the base `idle` pose
- Anchor style, linework, shading, and framing on `characters/alfred/poses/idle.png` (see [references/prompts.md](references/prompts.md)).
- Save `poses/idle_raw.png` in your staging directory, normalize, and inspect visually before generating derived poses:
  ```bash
  uv run --with numpy --with pillow python tools/character_kit.py normalize \
    /path/to/staging/<id> --write-toml --role adult --height-cm 180
  ```

### 2. Derive remaining poses from `poses/idle.png`
Pass the approved `poses/idle.png` as the primary reference so face, outfit, scale, and foot placement stay locked:
- **Required (4):** `listening`, `thinking`, `speaking`, `error`
- **Optional (4):** `muted`, `offline` (different-scene break pose), `sleeping` (dimmed ~60% matching `characters/alfred/poses/sleeping.png`), `music_pose` (character holding an instrument or adopting a musical stance at character scale)

Save raw outputs as `poses/<state>_raw.png`. Keep concurrent image-generation workers to 2–3 to avoid API rate-limit bursts.

### 3. Author `persona.md`, `[voice]`, and `README.md`, then normalize
- Add a single language-neutral `persona.md` (3–5 spoken sentences in English, no language suffix, no lists, `<!-- SPDX-License-Identifier: CC0-1.0 -->`) and `README.md`. Do **not** create per-language `persona.<lang>.md` copies—multilingual voice models follow one brief in any household language.
- Set `[voice] prefer = [...]` in `character.toml` (include at least one Gemini Live voice from `Puck, Charon, Kore, Fenrir, Aoede, Leda, Orus, Zephyr` alongside OpenAI Realtime voices like `cedar, onyx, ash, echo, shimmer, coral, sage, ballad, verse, alloy`). When this character is the **Main / Lead Voice Agent** (`lead_character_id`, independent of who stands on stage in Group/Auto-Presence mode), `quack-agent` injects `persona.md` into the system prompt and automatically selects the first matching provider voice.
- Re-run normalization (passing `--spec /path/to/spec.json` for private overrides, or `--builtin` for allowlisted OSS built-ins). For curled/wide sleep poses that need smaller stage framing, add `[presence] sleep_scale` (e.g. `0.48`) after visual review; reruns preserve it.
  ```bash
  uv run --with numpy --with pillow python tools/character_kit.py normalize \
    /path/to/staging/<id> --write-toml --spec /path/to/spec.json
  ```

### 4. Pack Streaming Transparent WebP Rig (`rig.json` + `rig/*.webp`)
Pack zero-slicing transparent WebP clips (`sleep` and `dnd` **must** remain `fps_cap: 0` stills):
```bash
uv run --with numpy --with pillow python tools/rig_character.py pack \
  /path/to/staging/<id> --spec /path/to/spec.json
```

### 5. Optional: Upgrade clips with First-Last-Frame Veo Loops (`veo-loop`)
Upgrade static clips (`idle`, `speaking`, `music`) into seamless looping Animated WebPs via `fal.ai` (`FAL_KEY` from env, `--key-file`, or `~/.config/quack/secrets.env`). Preview with `--dry-run` first:
```bash
uv run --with numpy --with pillow python tools/rig_character.py veo-loop \
  /path/to/staging/<id> --clips idle,speaking,music --spec /path/to/spec.json --dry-run
```

### 6. Validate, inspect visually, and install
Check alignment, retired-asset rejection, and rig budgets (`<= 768 KB` per clip, `<= 4.0 MiB` active RAM, transparent corners, opaque figure fill):
```bash
uv run --with numpy --with pillow python tools/rig_character.py validate /path/to/staging/<id>
uv run --with numpy --with pillow python tools/character_kit.py validate /path/to/staging/<id>

# Install BYOC pack (default out/characters/<id>, or custom device staging root):
uv run --with numpy --with pillow python tools/character_kit.py install \
  /path/to/staging/<id> --target-root /path/to/custom-packs

# Built-in OSS cast only (allowlisted IDs only):
uv run --with numpy --with pillow python tools/character_kit.py install \
  /path/to/staging/<id> --builtin
```
Inspect a rendered contact sheet across orientations and run `cargo test -p character` (plus `./tools/check-private.sh` for built-ins). See [references/validation-checklist.md](references/validation-checklist.md) when Cargo is unavailable on the current host.
