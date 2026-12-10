#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Compile the MIT-licensed `quack-mobile-ffi` Rust harness into `QuackAgentFFI.xcframework`
# for native iOS (`aarch64-apple-ios`) and Apple Silicon iOS Simulator (`aarch64-apple-ios-sim`).
#
# Usage:
#   ./tools/build-ios-ffi.sh               # Build device + simulator XCFramework (release)
#   ./tools/build-ios-ffi.sh --debug       # Fast debug XCFramework (device + simulator)
#   ./tools/build-ios-ffi.sh --sim-only    # Fast simulator-only XCFramework for rapid UI iteration
#   ./tools/build-ios-ffi.sh --device-only # Release device-only XCFramework (halves disk & build time)

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FFI_CRATE_DIR="$ROOT_DIR/crates/quack-mobile-ffi"
OUT_XCFRAMEWORK="$ROOT_DIR/ios/QuackCompanion/Frameworks/QuackAgentFFI.xcframework"

PROFILE="release"
CARGO_PROFILE_FLAG="--release"
SIM_ONLY=0
DEVICE_ONLY=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug)
            PROFILE="debug"
            CARGO_PROFILE_FLAG=""
            shift
            ;;
        --sim-only)
            SIM_ONLY=1
            shift
            ;;
        --device-only)
            DEVICE_ONLY=1
            shift
            ;;
        -h|--help)
            sed -n '2,13p' "$0"
            exit 0
            ;;
        *)
            echo "error: unknown flag '$1'" >&2
            exit 2
            ;;
    esac
done

if [[ "$SIM_ONLY" -eq 1 && "$DEVICE_ONLY" -eq 1 ]]; then
    echo "error: --sim-only and --device-only are mutually exclusive" >&2
    exit 2
fi

CARGO_BIN="$(command -v cargo || true)"
if [[ -z "$CARGO_BIN" ]] && command -v rustup >/dev/null 2>&1; then
    CARGO_BIN="$(rustup which cargo)"
fi
if [[ -z "$CARGO_BIN" ]]; then
    echo "error: cargo not found (install Rust via rustup)" >&2
    exit 1
fi
export PATH="$(dirname "$CARGO_BIN"):$PATH"
# Match project.yml IPHONEOS_DEPLOYMENT_TARGET so bundled C objects (ring, sqlite3) link with 0 warnings.
export IPHONEOS_DEPLOYMENT_TARGET="17.0"

# Verify MIT license firewall before emitting any App Store binary artifact!
python3 "$ROOT_DIR/tools/check-license-firewall.py" --root "$ROOT_DIR" --require-cargo-metadata

TARGETS=()
if [[ "$DEVICE_ONLY" -eq 0 ]]; then
    TARGETS+=("aarch64-apple-ios-sim")
fi
if [[ "$SIM_ONLY" -eq 0 ]]; then
    TARGETS+=("aarch64-apple-ios")
fi

for target in "${TARGETS[@]}"; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo "==> Installing Rust target $target"
        rustup target add "$target"
    fi
done

echo "==> Building quack-mobile-ffi ($PROFILE) for: ${TARGETS[*]}"
for target in "${TARGETS[@]}"; do
    # shellcheck disable=SC2086
    cargo build --manifest-path "$ROOT_DIR/Cargo.toml" -p quack-mobile-ffi --target "$target" $CARGO_PROFILE_FLAG
done

mkdir -p "$(dirname "$OUT_XCFRAMEWORK")"
rm -rf "$OUT_XCFRAMEWORK"

XC_ARGS=()
for target in "${TARGETS[@]}"; do
    LIB_PATH="$ROOT_DIR/target/$target/$PROFILE/libquack_mobile_ffi.a"
    if [[ ! -f "$LIB_PATH" ]]; then
        echo "error: expected staticlib missing: $LIB_PATH" >&2
        exit 1
    fi
    XC_ARGS+=(-library "$LIB_PATH" -headers "$FFI_CRATE_DIR/include")
done

echo "==> Packaging $OUT_XCFRAMEWORK"
xcodebuild -create-xcframework "${XC_ARGS[@]}" -output "$OUT_XCFRAMEWORK"
echo "build-ios-ffi: ok -> $OUT_XCFRAMEWORK"
