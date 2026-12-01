#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Canonical ARM64 Docker Cargo wrapper for Project Quack.
# Pins CARGO_HOME=/cargo, CARGO_TARGET_DIR=/target, SCCACHE_DIR=/sccache,
# mold/ld.lld linking, WebRTC AEC3 sysroot, and worktree TFLM mounting so
# scripts and agents never bust Cargo's fingerprint cache across invocations.
#
# Usage:
#   ./tools/quack-cargo.sh build-device [--canary|--release] [--qa] [--with-os]
#   ./tools/quack-cargo.sh test-all                     # nextest/cargo test across workspace
#   ./tools/quack-cargo.sh cargo <cargo-args...>        # arbitrary cargo command
#   ./tools/quack-cargo.sh exec <bash-command-string>   # arbitrary command in builder env

set -euo pipefail
REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

BUILDER_IMAGE=${QUACK_BUILDER_IMAGE:-quack-gate2-builder:trixie}
CARGO_CACHE=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
TARGET_CACHE=${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target"}
SCCACHE_CACHE=${QUACK_SCCACHE_CACHE:-"$HOME/.cache/quack-sccache"}
WEBRTC_CACHE=${QUACK_WEBRTC_CACHE:-"$HOME/.cache/quack-webrtc-aarch64"}
BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
NO_SCCACHE=${QUACK_NO_SCCACHE:-0}
WORK_RO=${QUACK_CARGO_WORK_RO:-1}

usage() {
    cat <<'EOF'
Usage:
  ./tools/quack-cargo.sh build-device [--canary|--release] [--qa] [--with-os]
  ./tools/quack-cargo.sh test-all
  ./tools/quack-cargo.sh cargo <cargo-args...>
  ./tools/quack-cargo.sh exec <shell-command>

Environment:
  QUACK_BUILDER_IMAGE   Docker image (default: quack-gate2-builder:trixie)
  QUACK_CARGO_CACHE     Cargo registry cache (default: ~/.cache/quack-cargo)
  QUACK_TARGET_CACHE    Cargo target dir (default: ~/.cache/quack-target)
  QUACK_SCCACHE_CACHE   sccache dir (default: ~/.cache/quack-sccache)
  QUACK_WEBRTC_CACHE    WebRTC AEC3 ARM64 cache (default: ~/.cache/quack-webrtc-aarch64)
  CARGO_BUILD_JOBS      Parallel rustc jobs (default: 8)
  QUACK_NO_SCCACHE=1    Disable sccache wrapper
  QUACK_CARGO_WORK_RO=0 Mount /work read-write (e.g. for cargo update/lockfile)
EOF
}

if (( $# == 0 )) || [[ $1 == -h || $1 == --help ]]; then
    usage
    exit 0
fi

mkdir -p "$CARGO_CACHE" "$TARGET_CACHE" "$SCCACHE_CACHE" "$WEBRTC_CACHE"

TFLM_MOUNT=()
if [[ ! -f "$REPO_ROOT/crates/wakeword/third_party/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
    git_common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
    if [[ -n "$git_common" ]]; then
        primary_tp=$(dirname "$git_common")/crates/wakeword/third_party
        if [[ -f "$primary_tp/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
            mkdir -p "$REPO_ROOT/crates/wakeword/third_party"
            TFLM_MOUNT=(-v "$primary_tp:/work/crates/wakeword/third_party:ro")
        fi
    fi
fi

BOARD_RUSTFLAGS=${QUACK_BOARD_RUSTFLAGS:-}
if [[ -z "$BOARD_RUSTFLAGS" && -f "$REPO_ROOT/os/boards/thinksmart-view/board.env" ]]; then
    BOARD_RUSTFLAGS=$(
        set -a
        # shellcheck disable=SC1091
        source "$REPO_ROOT/os/boards/thinksmart-view/board.env"
        printf '%s' "${CARGO_TARGET_RUSTFLAGS:-}"
    )
fi

WORK_MOUNT="$REPO_ROOT:/work:ro"
if [[ "$WORK_RO" == "0" ]]; then
    WORK_MOUNT="$REPO_ROOT:/work"
fi

run_in_builder() {
    local script=$1
    shift
    docker run --rm -i --platform linux/arm64 \
        -v "$WORK_MOUNT" \
        -v "$CARGO_CACHE:/cargo" \
        -v "$TARGET_CACHE:/target" \
        -v "$SCCACHE_CACHE:/sccache" \
        -v "$WEBRTC_CACHE:/webrtc-cache" \
        "${TFLM_MOUNT[@]}" \
        -w /work \
        -e CARGO_HOME=/cargo \
        -e CARGO_TARGET_DIR=/target \
        -e SCCACHE_DIR=/sccache \
        -e "CARGO_BUILD_JOBS=$BUILD_JOBS" \
        -e "QUACK_NO_SCCACHE=$NO_SCCACHE" \
        -e "QUACK_BOARD_RUSTFLAGS=$BOARD_RUSTFLAGS" \
        -e "OWNER=$(id -u):$(id -g)" \
        "$BUILDER_IMAGE" bash -se -- "$@" <<EOF
set -euo pipefail
if [[ "\${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then
    export RUSTC_WRAPPER=sccache
fi
if [[ -f "/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1" ]]; then
    export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
    export LD_LIBRARY_PATH="/webrtc-cache/prefix/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
    export CXXFLAGS="-I/webrtc-cache/prefix/include\${CXXFLAGS:+ \$CXXFLAGS}"
    export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include\${BINDGEN_EXTRA_CLANG_ARGS:+ \$BINDGEN_EXTRA_CLANG_ARGS}"
fi
$script
EOF
}

cmd=$1
shift

case "$cmd" in
    build-device)
        profile=release-canary
        qa_feat=
        with_os=false
        while (( $# > 0 )); do
            case "$1" in
                --canary) profile=release-canary; shift ;;
                --release) profile=release; shift ;;
                --qa) qa_feat=,quack/qa; shift ;;
                --with-os) with_os=true; shift ;;
                *) printf 'Unknown build-device option: %s\n' "$1" >&2; exit 2 ;;
            esac
        done
        run_in_builder '
wap_lib="/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1"
if [[ ! -f "$wap_lib" ]]; then
    WEBRTC_WORK_DIR=/webrtc-cache/work WEBRTC_PREFIX=/webrtc-cache/prefix \
        CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
        bash /work/crates/audio/tools/build-webrtc-aarch64.sh
    chown -R "$OWNER" /webrtc-cache || true
    export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
    export LD_LIBRARY_PATH="/webrtc-cache/prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export CXXFLAGS="-I/webrtc-cache/prefix/include"
    export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include"
fi
if [[ -n "${QUACK_BOARD_RUSTFLAGS:-}" ]]; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }${QUACK_BOARD_RUSTFLAGS}"
fi
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,\$ORIGIN"
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
profile=$1
qa_feat=$2
with_os=$3
cargo build --locked --profile "$profile" -j "${CARGO_BUILD_JOBS:-8}" \
    -p quack -p quack-agent --bin quack --bin quackctl \
    --no-default-features --features "quack/fbdev,quack/gpu,quack/webrtc-system${qa_feat}"
if [[ "$with_os" == true ]]; then
    cargo build --locked --profile "$profile" -j "${CARGO_BUILD_JOBS:-8}" \
        -p quack-boot-splash -p quack-fw-loader
fi
' "$profile" "$qa_feat" "$with_os"
        ;;
    test-all)
        run_in_builder '
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
if command -v cargo-nextest >/dev/null; then
    cargo nextest run --locked --build-jobs "${CARGO_BUILD_JOBS:-8}" -j "${CARGO_BUILD_JOBS:-8}" \
        -p wakeword -p audio -p character -p locale -p webview-proto -p quack-agent -p quack \
        --no-default-features --features quack/fbdev,quack/gpu,quack/webrtc-system,quack/qa \
        --lib --bins --test quack_voice_closed_loop_eval --test detection --test integration \
        -E "not test(live_closed_loop_voice_eval)"
else
    cargo test --locked -j "${CARGO_BUILD_JOBS:-8}" -p quack-agent -- --test-threads=8
    cargo test --locked -j "${CARGO_BUILD_JOBS:-8}" \
        -p wakeword -p audio -p character -p locale -p webview-proto -p quack \
        --no-default-features --features quack/fbdev,quack/gpu,quack/webrtc-system,quack/qa \
        --lib -- --test-threads=1
fi
'
        ;;
    cargo)
        run_in_builder '
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
exec cargo "$@"
' "$@"
        ;;
    exec)
        (( $# >= 1 )) || { usage >&2; exit 2; }
        run_in_builder '
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
exec bash -c "$1"
' "$1"
        ;;
    *)
        printf 'Unknown subcommand: %s\n' "$cmd" >&2
        usage >&2
        exit 2
        ;;
esac
