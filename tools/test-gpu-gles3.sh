#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Live Mesa OpenGL ES 3.2 (llvmpipe surfaceless EGL 1.5) GPU parity verifier.
# Builds inside quack-gate2-builder:trixie into an isolated target directory
# (/tmp/quack-target-gles3 by default, cleaned up automatically on exit) and
# verifies:
#   1. Standalone direct `femtovg::renderer::OpenGl` ES 3.2 parity across all
#      eager & lazy shaders, GL_R8 Gray8 upload, glyph atlas path, offscreen FBO
#      stencil + Gaussian blur + ColorMatrix filters, glInvalidateFramebuffer,
#      200-command state-cache stress, and pixel-accurate screenshot/glReadPixels
#   2. Cargo test compilation + Slint FemtoVGRenderer parity (`--features gpu`)
#   3. No-gpu feature compilation parity (`--features fbdev`)

set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck source=tools/lib/container-runtime.sh
source "$PWD/tools/lib/container-runtime.sh"

CONTAINER_RT=$(quack_detect_container_runtime)
CARGO_CACHE=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
TARGET_DIR=${QUACK_GLES3_TARGET_CACHE:-/tmp/quack-target-gles3}
KEEP_TARGET=${QUACK_GLES3_KEEP_TARGET:-0}

TFLM_MOUNT=()
if [[ ! -f "crates/wakeword/third_party/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
    for candidate in "${QUACK_TFLM_THIRD_PARTY:-}" "$PWD/../../quack/crates/wakeword/third_party"; do
        if [[ -n "$candidate" && -f "$candidate/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
            TFLM_MOUNT=(-v "$(quack_realpath "$candidate"):/tflm-ro:ro")
            break
        fi
    done
fi

cleanup() {
    if [[ "$KEEP_TARGET" != "1" ]]; then
        rm -rf "$TARGET_DIR" 2>/dev/null || true
    fi
}
trap cleanup EXIT

if [[ "$CONTAINER_RT" == "container" ]]; then
    CARGO_JOBS=${QUACK_CARGO_JOBS:-2}
    quack_ensure_apple_volume "${QUACK_CARGO_VOL:-quack-cargo}" "${QUACK_CARGO_VOL_SIZE:-4G}"
    quack_ensure_apple_volume "${QUACK_TARGET_VOL:-quack-target}" "${QUACK_TARGET_VOL_SIZE:-16G}"
    INNER_TARGET_DIR="/target-root/gles3"
    rt_args=(
        run --rm -i --platform linux/arm64
        -c "${QUACK_CONTAINER_CPUS:-6}"
        -m "${QUACK_CONTAINER_MEM:-8G}"
        -v "$PWD:/work:ro"
        -v "${QUACK_CARGO_VOL:-quack-cargo}:/cargo"
        -v "${QUACK_TARGET_VOL:-quack-target}:/target-root"
        -e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}"
        -e "CARGO_BUILD_JOBS=$CARGO_JOBS"
        -e "QUACK_CARGO_JOBS=$CARGO_JOBS"
    )
else
    CARGO_JOBS=${QUACK_CARGO_JOBS:-4}
    INNER_TARGET_DIR="/target"
    mkdir -p "$CARGO_CACHE" "$TARGET_DIR"
    rt_args=(
        run --rm -i --platform linux/arm64
        -v "$PWD:/work:ro"
        -v "$CARGO_CACHE:/cargo"
        -v "$TARGET_DIR:/target"
        -e "CARGO_BUILD_JOBS=$CARGO_JOBS"
        -e "QUACK_CARGO_JOBS=$CARGO_JOBS"
    )
fi

printf '==> Running live Mesa GLES 3.2 GPU parity verification in quack-gate2-builder:trixie...\n'
"$CONTAINER_RT" "${rt_args[@]}" \
    ${TFLM_MOUNT[@]+"${TFLM_MOUNT[@]}"} \
    -w /work \
    -e CARGO_HOME=/cargo \
    -e CARGO_TARGET_DIR="$INNER_TARGET_DIR" \
    -e EGL_PLATFORM=surfaceless \
    -e LIBGL_ALWAYS_SOFTWARE=1 \
    -e QUACK_MESA_GLES3=1 \
    -e KEEP_TARGET="$KEEP_TARGET" \
    quack-gate2-builder:trixie bash -se <<'RUNNER'
set -euo pipefail

mkdir -p "$CARGO_TARGET_DIR"
cleanup_container() {
    if [[ "${KEEP_TARGET:-0}" != "1" ]]; then
        if [[ "$CARGO_TARGET_DIR" == "/target" ]]; then
            rm -rf /target/* /target/.rustc_info.json /target/CACHEDIR.TAG 2>/dev/null || true
        else
            rm -rf "${CARGO_TARGET_DIR:?}" 2>/dev/null || true
        fi
    fi
}
trap cleanup_container EXIT
JOBS="${QUACK_CARGO_JOBS:-4}"

if command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi

# Shadow workspace in /tmp so /work stays strictly read-only.
WS=/tmp/quack-gles3-ws
rm -rf "$WS"
mkdir -p "$WS"
for entry in /work/* /work/.[!.]*; do
    [[ -e "$entry" ]] || continue
    base="${entry##*/}"
    [[ "$base" == Cargo.lock || "$base" == target ]] && continue
    ln -s "$entry" "$WS/$base"
done
cp /work/Cargo.lock "$WS/Cargo.lock"

HAS_TFLM=0
if [[ -f "$WS/crates/wakeword/third_party/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
    HAS_TFLM=1
elif [[ -f "/tflm-ro/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
    rm -rf "$WS/crates"
    mkdir -p "$WS/crates"
    for c in /work/crates/*; do
        cb="${c##*/}"
        [[ "$cb" == wakeword ]] && continue
        ln -s "$c" "$WS/crates/$cb"
    done
    mkdir -p "$WS/crates/wakeword"
    for w in /work/crates/wakeword/*; do
        wb="${w##*/}"
        [[ "$wb" == third_party ]] && continue
        ln -s "$w" "$WS/crates/wakeword/$wb"
    done
    ln -s /tflm-ro "$WS/crates/wakeword/third_party"
    HAS_TFLM=1
fi

echo "==> [1/3] Building femtovg + running direct OpenGl Mesa GLES 3.2 parity suite..."
HARNESS=/tmp/quack-gles3-harness
rm -rf "$HARNESS"
mkdir -p "$HARNESS/src"
cat > "$HARNESS/Cargo.toml" <<'TOML'
[package]
name = "quack-gles3-harness"
version = "0.1.0"
edition = "2024"
publish = false

[dependencies]
femtovg = { path = "/work/third_party/femtovg", default-features = false, features = ["swash"] }
imgref = "1.11.0"
rgb = "0.8.50"
TOML
ln -s /work/crates/quack/tests/mesa_gles3_parity.rs "$HARNESS/src/main.rs"
cp /work/Cargo.lock "$HARNESS/Cargo.lock"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR}/standalone" \
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--cfg mesa_gles3_standalone" \
    cargo run --offline -j "$JOBS" --manifest-path "$HARNESS/Cargo.toml"

if [[ "$HAS_TFLM" == "1" ]]; then
    echo "==> [2/3] Building + running Slint FemtoVGRenderer Mesa GLES 3.2 parity (--features gpu)..."
    cd "$WS"
    cargo test --offline -j "$JOBS" \
        -p quack --no-default-features --features fbdev,gpu \
        --test mesa_gles3_parity -- --nocapture

    echo "==> [3/3] Verifying clean compilation WITHOUT --features gpu (--features fbdev)..."
    cargo test --offline -j "$JOBS" \
        -p quack --no-default-features --features fbdev \
        --test mesa_gles3_parity
else
    echo "==> [2/3] & [3/3] Skipping quack Cargo test (crates/wakeword/third_party missing; run fetch-tflm.sh)"
fi
RUNNER

printf '==> Live Mesa GLES 3.2 GPU parity verification PASSED\n'
