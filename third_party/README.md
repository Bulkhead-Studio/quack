<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->

# Third-party code

## femtovg 0.27.0 (MIT OR Apache-2.0), patched

`femtovg/` is the crates.io release of [femtovg](https://github.com/femtovg/femtovg) 0.27.0, Slint's OpenGL
renderer, with `femtovg-0.27.0-rotation.patch` applied (the patch is kept next to it, so the change is easy to
read and to re-apply on a newer release). The workspace uses it through `[patch.crates-io]` in `Cargo.toml`.

Why: the device's panel is mounted sideways, so the whole UI is drawn rotated by 270 degrees. Upstream femtovg
draws text through its glyph atlas only when the transform is a uniform scale plus a translation; under a
rotation it falls back to filled paths, which on this GPU come out blurred and slow, and glyphs above 92 px
never use the atlas. The patch:

- treats a rotation by a right angle with unit scale like a translation (the atlas is used, glyphs stay crisp);
- raises the atlas' largest glyph size from 92 to 160 px (the clock on the home screen).

Licence: femtovg's own (`femtovg/LICENSE-MIT`, `femtovg/LICENSE-APACHE`); the patch is under the same terms.
Proposing it upstream is planned.

## i-slint-backend-linuxkms 1.18.1 (GPL-3.0-only OR Slint commercial), patched

`i-slint-backend-linuxkms/` is the crates.io release of `i-slint-backend-linuxkms` 1.18.1 with
`i-slint-backend-linuxkms-1.18.1-dynamic-rotation.patch` applied via `[patch.crates-io]`.

Why: upstream `FullscreenWindowAdapter` reads `SLINT_KMS_ROTATION` once at startup into an
immutable field, even though `FemtoVGRenderer` already applies rotation and translation per frame on
the fixed native DRM/GBM/EGL framebuffer. The patch adds `set_runtime_rotation(degrees)` and makes
`FullscreenWindowAdapter.rotation` a `Cell<RenderingRotation>`, updating the transform and
dispatching `WindowEvent::Resized` in-place on the next frame with zero DRM modeset, zero EGL
recreation, and zero audio/voice interruption. It also drains pending page flips and retries
transient DRM `EBUSY` (`os error 16`) inside `DrmOutput::present` so Freedreno/msm displays never
drop out of the event loop during rapid screenshot readbacks or wake bursts.
