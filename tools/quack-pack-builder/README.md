# Quack Sound Pack v2 Builder

Deterministic open-licensed media pipeline that builds **Sound Pack v2** directories from the declarative text catalog in [`packs/packs-catalog.toml`](../../packs/packs-catalog.toml).

**Zero binary images or audio are committed to git.** All downloaded and mastered assets are written to an external output directory (default `/tmp/quack-sound-packs-v2/`).

## Features

- **Declarative EN / HE / RU Catalog (`packs/packs-catalog.toml`):** 140+ canonical entities across Pets, Farm, Safari/Wild, Birds, Ocean, Forest, Reptiles/Insects, Dinosaurs, Vehicles/Construction, Musical Instruments, Nature/Weather, and Household/Tools with strict exact-subject alias partitioning (zero cross-species collisions).
- **Real Landscape Photographs (2–3 per pack):**
  - Sources: iNaturalist open-data S3 (CC0 / CC-BY / CC-BY-SA research-grade observations), Wikimedia Commons (JPEG photographs), and Openverse (`category=photograph`).
  - Rejects cartoons, SVGs, diagrams, B&W/grayscale sketches, white-background cutouts, blurry frames, and watermarked stock domains.
  - Deduplicates candidates with 64-bit dHash (Hamming distance > 10) and saliency smart-crops to exact `1280×800` WebP (`q=78`) plus `360×225` `thumb.webp`.
- **Click-Free Mastered Audio Takes (2–3 per pack):**
  - Sources: Openverse Audio (CC0 / CC-BY / CC-BY-SA), Wikimedia Commons Audio (filtering out Wiktionary/Lingua Libre spoken word pronunciations), and optional Freesound API v2 (when `FREESOUND_API_KEY` is set).
  - Locates the active sound window, trims leading silence, normalizes to `-14 LUFS` with a `-2 dBFS` true-peak ceiling, clamps duration to `1.5–6.0 s`, applies a `12 ms` fade-in and `25 ms` fade-out, encodes 48 kHz mono Ogg/Opus 64 kbps (`--format opus`, default) and/or PCM16 WAV (`--format wav` / `--format both`), and verifies decoded PCM has **max sample `< 300` counts in the first `2 ms`**.
- **Attribution & Manifest:** Writes `pack.toml` (schema v2) and `ATTRIBUTION.md` in every pack folder.

## Requirements

- Python 3.11+ (`tomllib` stdlib)
- Pillow with WebP support (`python3 -c "from PIL import features; assert features.check('webp')"`)
- `ffmpeg` with `libopus`, `loudnorm`, `alimiter`, `afade`

## Usage

```bash
# 1. Validate catalog schema and EN/HE/RU alias collision invariants
./tools/quack-pack-builder/build_packs.py --validate-catalog

# 2. Build the 40-pack everyday/kids starter set + contact sheet + full QA audit
./tools/quack-pack-builder/build_packs.py \
  --starter \
  --out /tmp/quack-sound-packs-v2 \
  --format opus \
  --contact-sheet \
  --qa-report

# 3. Rebuild specific packs (e.g. after tuning a query)
./tools/quack-pack-builder/build_packs.py \
  --ids hammer,jet,duck,cat \
  --out /tmp/quack-sound-packs-v2 \
  --force \
  --contact-sheet \
  --qa-report

# 4. Build the entire catalog (optional Freesound API key for extra SFX diversity)
FREESOUND_API_KEY=... ./tools/quack-pack-builder/build_packs.py \
  --all \
  --out /tmp/quack-sound-packs-v2 \
  --format opus \
  --qa-report
```

## Output Layout

```text
/tmp/quack-sound-packs-v2/
├── packs-contact-sheet.png
└── <canonical_id>/
    ├── pack.toml
    ├── ATTRIBUTION.md
    ├── thumb.webp          # 360x225 WebP
    ├── photos/
    │   ├── photo_1.webp    # 1280x800 WebP (q=78)
    │   ├── photo_2.webp
    │   └── photo_3.webp
    └── takes/
        ├── take_1.ogg      # 48 kHz mono Ogg/Opus 64 kbps (or .wav)
        ├── take_2.ogg
        └── take_3.ogg
```
