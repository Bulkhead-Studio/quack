<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack OS design system

Quack OS v3 Slint design tokens, canonical taste primitives, and screen components:
`tokens.slint` (palettes, Bento surfaces, typography, radii, scrims, motion),
`quack-primitives.slint` (`QuackBentoCard`, `QuackPhotoCard`, `QuackSegmentedTrack`,
`QuackTopPushBar`), `components.slint`, `icons.slint`, and `icons/<size>/<name>.svg`
(written by `tools/make-icons.py`).

Licences of the assets:

- `icons/`: Material Design Icons, Apache-2.0 (`icons/LICENSE`).
- `cover-sample.png`: an original drawing, CC0-1.0 (the music page's placeholder cover).
- `qr-setup.png`: a QR code of Home Assistant's default local address (mDNS name, port 8123;
  tools/make-icons.py does not write it), CC0-1.0: the link page's picture until the body draws the real code.
- The fonts (`../../fixtures/fonts/`):
  - **DM Sans** (weights 400, 500, 700), SIL Open Font License 1.1 (`DM-Sans-LICENSE.txt`).
    `DMSans-*-tnum-subset.ttf` are derived subsets with tabular fixed-width digits (`0`–`9`)
    and zero digit kerning under the family name `"DM Sans Tnum"` (permitted under OFL 1.1).
  - **Heebo** (weights 400, 700, Hebrew script subset), SIL Open Font License 1.1
    (`Heebo-LICENSE.txt`).
  - **Noto Sans Cyrillic** (weights 400, 700, Cyrillic script subset), SIL Open Font License 1.1
    (`NotoSans-LICENSE.txt`).
  - **Inter** (`Inter-Regular-subset.ttf`, `Inter-SemiBold-subset.ttf`), SIL Open Font License 1.1
    (`Inter-LICENSE.txt`), retained for `tools/sync-brand-assets.py` banner generation.
