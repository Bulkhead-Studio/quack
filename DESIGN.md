<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack Design Language & Brand Standards

**Single source of truth** for how Project Quack looks, moves, and sounds across every surface: the native Slint touchscreen (`1280×800` Landscape & `800×1280` Portrait), on-demand WPE WebKit Canvas, Local Web Companion PWA, iOS Companion shell, and public GitHub repository.

Machine-readable tokens and canonical vector geometry live in [`brand/tokens.json`](brand/tokens.json). Derived assets (PWA icons, favicons, iOS AppIcon, GitHub banner, and startup rig assets) are generated deterministically by [`tools/sync-brand-assets.py`](tools/sync-brand-assets.py).

---

## 1. Core Design Ethos

1. **Invisible until it matters, unmistakable when it does.** Idle countertop glass stays pure `#000000` obsidian with zero top-bar status chrome, no branding wordmarks over the clock, and no decorative clutter. Indicators appear only for real live states (e.g., green dot only while the camera streams, muted indicator only when the hardware mic switch is off).
2. **Best part is no part.** Strip every surface, icon, and workflow down to its essential form. Never add a toggle, badge, gradient, or divider when pure space and hierarchy already communicate the state.
3. **Household-first clarity.** Speak in calm, plain words (**App**, **Tool**, **Pack**, **Integration**). Keep protocol names, IPs, and debug controls out of household touchscreens and Companion UI.

---

## 2. Brand Mark — The Pure Monolith Duck

Quack's mark is a **single unbroken, flat monochrome duck silhouette** constructed from smooth circular curves (`brand/quack-mark.svg`, canonical path in `brand/tokens.json`).

| Asset | Path | Finish | Usage |
|---|---|---|---|
| Primary Mark (Dark) | `brand/quack-mark.svg` | Warm Ivory `#efe9df` | Default mark on `#000000` OLED, banners, startup screen |
| Gold Stamp | `brand/quack-mark-gold.svg` | Warm Amber `#dfb46c` | Special accents, celebratory badges, active emblems |
| Light / Print Mark | `brand/quack-mark-dark.svg` | Ink `#111216` | Light paper `#f6f4ef`, GitHub light mode, docs, print |
| Square App / Repo Icon | `brand/quack-icon.svg` | Ivory on `#000000` (`0.76` scale) | GitHub repo avatar, PWA icons, browser favicons, iOS AppIcon |
| GitHub Repo Banner | `brand/quack-banner.svg` · `.png` | `1280×640` (`2:1`) | GitHub social preview & README hero |

### Non-Negotiable Mark Rules
- **Always one flat solid color.** Never apply gradients, drop shadows, bevels, strokes/outlines, or multi-color fills to the duck mark.
- **Zero added details.** Never add an eye dot, separately colored bill, water ripples, wings/feathers, hats, or sound-wave arcs onto the canonical brand mark.
- **Clear space & maskable safe zone.** Inside square icons (`quack-icon.svg`, PWA, iOS, repo avatar), scale the mark to `0.76` centered inside `#000000` so every circular crop and W3C `80%` maskable safe zone preserves generous breathing room.
- **Minimum legibility.** The monolith silhouette must remain recognizable down to `16×16` px browser favicons without redrawing or adding stroke compensation.

---

## 3. Wordmark & Typography

- **Wordmark:** Title-case **`Quack`** set in **`Inter` SemiBold (`600`)**, tight `-0.035em` letter spacing (`#efe9df` on dark, `#111216` on light). Never stretch, outline, or set in harsh all-caps on household surfaces.
- **Device Type Scale (`crates/spike-ui/ui/design/tokens.slint`):**
  - Primary family: **`Inter`** (`Inter Tnum` for tabular digits on clocks, timers, and countdowns).
  - Multilingual parity: bundle **Noto Sans** + **Noto Sans Hebrew** (full RTL layout support) + **Noto Sans Cyrillic** across Slint and WPE Canvas so English, Hebrew, and Russian render seamlessly without missing glyphs.
  - **Default Home Clock:** Borderless oversized **`Inter` Light** (`QuackMinimalClock`) with circular optical colon dots and calm eyebrow date/weather above, paired with the symmetric obsidian hairline pill dock (`QuackHomeDock`). Alternative clock faces (`Flip`, `Analog`, `Night`) remain available in Settings & Companion.
  - **Settings restraint:** Strict 2-size typography (`28 px` label, `20 px` hint), tray-only volume/brightness sliders, zero protocol toggles.

---

## 4. Color System & Quiet Hardware Geometry (`brand/tokens.json`)

Every UI surface pulls semantically from one palette:

| Token | Hex | Role |
|---|---|---|
| `obsidian` | `#000000` | Default idle screen, clock, full-bleed Sounds, PWA/icon canvas |
| `stage` | `#03050d` | Character stage backdrop (only when a character cast is visible) |
| `surface` | `#101116` | Quiet tonal cards, grouped lists, tiles, sheets, Companion cards |
| `surface_elevated` | `#191b22` | Elevated / active neutral surface, hover states |
| `surface_pressed` | `#242730` | Pressed / strong neutral surface |
| `hairline` | `#1f222b` | Subtle cool-neutral 1 px separators (never decorative card borders) |
| `ivory` / `accent_default` | `#efe9df` | Primary typography, Pure Duck mark, and default achromatic accent |
| `muted` / `dim` | `#9e9a92` / `#6f6d68` | Secondary labels, timestamps, metadata |
| `gold` | `#dfb46c` | Clean amber preset (`amber`) & warm accent highlight |
| `lamp` / `cool` / `heat` | `#e5b869` / `#84b8e8` / `#e07a5f` | Invariant semantic reality tokens (lights, cooling, heating/danger) |
| `ok` / `warn` | `#6ec49c` / `#e6c15a` | Active connection, live camera dot, Ready confirmation, caution |
| `listening_cyan` | `#74c7ec` | Voice listening wave accent |
| `night` | `#5c5750` | Bedroom-safe Sleep focus clock dimming |

### Quiet Hardware Rules
- **Achromatic Warm Ivory default + 5 curated accent presets:** Surfaces default to Warm Ivory `#efe9df` on obsidian (`#000000` / `#101116`). Settings & Companion offer five curated accent presets (`ivory` `#efe9df`, `sage` `#7cc4a0`, `glacier` `#84b8e8`, `amber` `#dfb46c`, `terracotta` `#e0866c`) with matched `on-accent`, `accent-deep`, and `accent-pressed` fills.
- **Tonal elevation over decorative borders:** Separate grouped cards and tiles using tonal step contrast (`#000000` → `#101116` → `#191b22` → `#242730`) rather than heavy outlines; reserve `#1f222b` hairlines for subtle structural dividers.
- **Semantic color only for real state:** Never tint idle chrome. Use `lamp` (`#e5b869`), `cool` (`#84b8e8`), `heat`/`danger` (`#e07a5f`), `ok` (`#6ec49c`), and `warn` (`#e6c15a`) strictly for live physical or system states.
- **Architectural radii & zero pill overload:** Cards use `14 px`, App tiles use `16 px`, and action buttons use crisp `12 px` corners (never `999 px` pill overload across standard buttons).
- **Uniform `17×17` optical icon grid:** All Apps Grid vectors share `viewBox="0 0 24 24"`, `stroke-width="1.8"`, rounded caps/joins, and an optical safe box of `3.5..20.5` (`17×17` units centered at `12,12`) so every tile carries equal visual weight.

---

## 5. Motion, Rig Runtime & Startup Welcome

- **60 fps standard & `<16.6 ms` UI-thread budget:** Use smooth spring deceleration (`cubic-bezier(0.22, 1.0, 0.36, 1.0)`) across Slint transitions, character/cast choreography, and orientation flips (`1280×800 ↔ 800×1280`). Offload all I/O, network calls, and image decodes off the Slint UI thread.
- **`Sleep` focus is still:** Entering `FocusMode::Sleep` halts all motion immediately—clock, characters, screen saver, and animations stay still and dim.
- **Startup Welcome → Main Screen Choreography (`brand/startup/`, `< 1.8 s` total):**
  - Driven by Quack's native Option 1B rig engine (`crates/character/src/rig.rs` + `web/rig-player.js`, manifest `brand/startup/rig.json` with lossless transparent WebP layers `rig/duck.webp` & `rig/glow.webp`) paired exclusively with `brand/startup/chime.wav` (**chime-only, zero spoken greeting**).
  - Never hard-cut or leave a dead-black pause between startup and the home screen. Every main-screen group enters on overlapping `cubic-bezier(0.22, 1.0, 0.36, 1.0)` springs so boot-to-ready feels effortless and lightning fast:
    - `0–420 ms` (**Ignite**): Pure `#000000` wakes; radial glow + Warm Ivory Pure Duck lift in (`scale 0.90 → 1.0`, `dy +18 px → 0`) right on the chime's first note.
    - `220–1120 ms` (**Poise**): Title-case `Quack` rises cleanly underneath (`dy +10 px → 0`); `QuackRigPlayer` holds a subtle chime-reactive breath.
    - `1120–1440 ms` (**Release**): Startup mark + wordmark glide upward and dissolve (`dy 0 → -24 px`, `scale 1.0 → 0.94`, `opacity 1 → 0`).
    - `1180–1720 ms` (**Staggered Main Screen Entrance**, overlapping the dissolve with zero dead frame):
      1. `+0 ms` (`1180 ms`): Eyebrow date/weather slides down gently (`dy -14 px → 0`, `320 ms`).
      2. `+50 ms` (`1230 ms`): Borderless `QuackMinimalClock` scales and lifts cleanly (`scale 0.94 → 1.0`, `dy +22 px → 0`, `380 ms`).
      3. `+95 ms` (`1275 ms`): Active context card (if present) lifts softly (`dy +24 px → 0`, `360 ms`).
      4. `+135 ms` (`1315 ms`): Bottom obsidian pill dock (`QuackHomeDock`) rises from the lower bezel (`dy +36 px → 0`, `380 ms`).
      5. `+165 ms` (`1345 ms`): Quiet top-right stage toggle fades in (`280 ms`).

---

## 6. Sonic Identity

- **Quiet luxury acoustics:** Short, warm harmonic cues synthesized with soft partial decay, a `5 kHz` one-pole low-pass filter, and a subtle short room tail at `-9 dBFS` peak (`PEAK = 0.35`, consistent with `tools/make-sounds.py`).
- **Startup Chime (`brand/startup/chime.wav`):** `48 kHz` 16-bit mono velvet bell-glass fifth bloom (`G3 → D4 → A4 → D5`). **Chime only, never spoken words**, so reboots and power recoveries never startle a quiet room.
- **`0 dB` QA invariant:** Automated simulator and hardware QA runs always acquire `qa.lease` (`MixBus` digital zero + hardware amp shadow mute) and verify audio strictly through `AudioTap`.

---

## 7. Cross-Surface Parity & Sync Workflow

Never hand-edit derived brand icons or duplicate palette values across surfaces.

| Surface | Consumes | Synced By |
|---|---|---|
| Canonical Brand Kit | `brand/tokens.json` -> `brand/*.svg`, `quack-banner.png`, `repo-avatar-512.png`, `brand/startup/*` | `./tools/sync-brand-assets.py` |
| Companion PWA | `crates/quack-agent/src/companion_web/{icon.svg,manifest.json,favicon.ico,apple-touch-icon.png,icon-192.png,icon-512.png}` | `./tools/sync-brand-assets.py` |
| iOS Companion Shell | `ios/QuackCompanion/Resources/Assets.xcassets/AppIcon.appiconset/AppIcon-1024.png` | `./tools/sync-brand-assets.py` |
| Native Slint UI | `crates/spike-ui/ui/design/tokens.slint`, `quack-components.slint`, `quack-icons.slint` | Tokens aligned with `brand/tokens.json` |
| WPE HTML Canvas | `crates/quack-agent/assets/canvas/quack-base.css` | CSS variables aligned with `brand/tokens.json` |

After changing `brand/tokens.json` or `tools/sync-brand-assets.py`:
```sh
./tools/sync-brand-assets.py
./tools/sync-brand-assets.py --check
```
