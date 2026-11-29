# Validation & Alignment Checklist (`crates/character`)

Every built-in pack under `characters/<id>/` is checked by `cargo test -p character` (`crates/character/src/lib.rs`, `crates/character/src/rig.rs`). Run `tools/character_kit.py validate` and `tools/rig_character.py validate` on both built-in and BYOC packs.

## Canonical Directory Layout

```text
<id>/
  character.toml          # required
  README.md               # recommended (SPDX + summary)
  persona.md              # recommended (single language-neutral spoken-voice persona; no persona.<lang>.md)
  poses/
    idle.png              # required, 1024x1024 8-bit RGB/RGBA on #03050d
    listening.png         # required, 1024x1024
    thinking.png          # required, 1024x1024
    speaking.png          # required, 1024x1024
    error.png             # required, 1024x1024
    muted.png             # optional, 1024x1024
    offline.png           # optional, 1024x1024 (usually has [crop_override])
    sleeping.png          # optional, 1024x1024 (dimmed ~60%)
    music_pose.png        # optional, 1024x1024 (integrated instrument / music stance)
  rig.json                # v1 zero-slicing manifest (parts={}, bones=[])
  rig/
    idle.webp             # transparent WebP still or Animated WebP loop
    listening.webp
    thinking.webp
    speaking.webp
    music.webp
    error.webp
    dnd.webp              # MUST be fps_cap = 0 (single-frame still)
    sleep.webp            # MUST be fps_cap = 0 (single-frame still)
```

**Do not include in installed packs:** `poses/*_raw.png`, legacy localized `persona.<lang>.md` files (use unified `persona.md`), retired floating props (`poses/dnd.png`, `poses/music.png`), legacy delta sheets (`animations/*.png`), or unshipped concept art (`art/`). System-default `grammar/`, `sounds/`, `wakeword/`, and `stopword/` live strictly on `characters/alfred/`.

## Exact Pose Alignment Rules (`check_alignment`)

- **Foreground detection:** Pixels where `max(|R - bgR|, |G - bgG|, |B - bgB|) > 24` (and `alpha > 128` for RGBA), with `bg = #03050d` (`[3, 5, 13]`).
- **Feet band:** Lowest `12%` of the figure height (`feet_from = bottom - (bottom - top) * 12 / 100`).
- **Feet center:** `(left + right) / 2.0` across foreground pixels in the feet band.
- **Tolerances vs `idle.png`:**
  - Height (`bottom - top`): within **`<= 2.0%`** of `idle` height.
  - Feet bottom (`bottom`): within **`<= 1.5%`** of image height (`<= 15.36 px` at 1024).
  - Feet center (`feet_centre`): within **`<= 1.5%`** of image height (`<= 15.36 px` at 1024).
- **Exempt poses:** Any pose listed in `[crop_override]` (e.g. `offline`, wide `music_pose`, or curled-up `sleeping`).

## `character.toml` Rules

- `format = 1`, `id` matches directory name (`a-z`, `0-9`, `-`).
- `license` is one of `CC0-1.0`, `CC-BY-4.0`, or `CC-BY-SA-4.0`.
- `mouth` rectangle lies completely inside `crop`.
- Every `[crop_override.<state>]` rectangle has the **exact same height** as `crop` (`y1 - y0 == 1024`).
- `[colors]` defines `background`, `idle`, `listening`, `thinking`, `speaking`, `error` as `"#rrggbb"`.
- Phrases and `wake_word` use Latin-1 (`U+0020..U+00FF`) plus `…`, `–`, `—`, `•` (avoid curly quotes).
- `[voice]` sets `prefer = [...]` with preferred provider voice names (include at least one Gemini Live voice from `Puck, Charon, Kore, Fenrir, Aoede, Leda, Orus, Zephyr` and optional OpenAI Realtime names); matched case-insensitively at voice-turn start when this character is the Main / Lead Voice Agent (`lead_character_id`).
- `[presence]` sets `role` (`adult` 140–210 cm, `child` 50–150 cm, `pet` 25–160 cm, `extra` 100–280 cm), integer `height_cm`, and optional `sleep_scale` (`0 < s <= 1`).

## Streaming Transparent WebP Rig Rules (`rig.json` + `rig/*.webp`)

- `version = 1`, `id` matches directory name, `canvas = [512, 512]`, `parts = {}`, `bones = []`.
- All 8 clips (`idle`, `listening`, `thinking`, `speaking`, `music`, `error`, `dnd`, `sleep`) present under `rig/*.webp` with zero unreferenced files in `rig/`.
- `sleep` and `dnd` must have `fps_cap = 0` and exactly 1 frame (0 CPU wakeups).
- **Budgets:** `<= 768 KB` per WebP clip, `<= 4.0 MiB` estimated active RAM (`sum(clip_bytes) + 2 * max_frame_rgba`), transparent image corners (`max_alpha < 32`), opaque core figure fill (`>= 0.22`).
