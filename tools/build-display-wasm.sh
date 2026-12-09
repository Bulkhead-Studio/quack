#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Builds Project Quack's Slint-WASM CompanionWindow bundle (`crates/quack-display-wasm`)
# into `out/display-wasm/` (or `$1`) with pre-compressed `.wasm.gz` for `/display`.

set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT_DIR=${1:-"$REPO_ROOT/out/display-wasm"}
MANIFEST="$REPO_ROOT/crates/quack-display-wasm/Cargo.toml"

mkdir -p "$OUT_DIR"

cargo build --manifest-path "$MANIFEST" --target wasm32-unknown-unknown --release

TARGET_DIR=${CARGO_TARGET_DIR:-"$REPO_ROOT/crates/quack-display-wasm/target"}
WASM_PATH="$TARGET_DIR/wasm32-unknown-unknown/release/quack_display_wasm.wasm"

wasm-bindgen --target web --no-typescript --out-dir "$OUT_DIR" "$WASM_PATH"
gzip -9 -k -f "$OUT_DIR/quack_display_wasm_bg.wasm"
cp "$REPO_ROOT/crates/quack-display-wasm/web/"* "$OUT_DIR/"
ls -lh "$OUT_DIR"
