#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Canonical ARM64 containerized Cargo wrapper for Project Quack.
# Pins CARGO_HOME=/cargo, CARGO_TARGET_DIR=/target, SCCACHE_DIR=/sccache,
# mold/ld.lld linking, WebRTC AEC3 sysroot, and worktree TFLM mounting so
# scripts and agents never bust Cargo's fingerprint cache across invocations.
#
# Usage:
#   ./tools/quack-cargo.sh build-device [--release|--canary] [--qa] [--with-os]
#   ./tools/quack-cargo.sh test-all                     # nextest/cargo test across workspace
#   ./tools/quack-cargo.sh cargo <cargo-args...>        # arbitrary cargo command
#   ./tools/quack-cargo.sh exec <bash-command-string>   # arbitrary command in builder env
#   ./tools/quack-cargo.sh --self-test                  # host-only cache & VM sizing self-test

set -euo pipefail
REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

# shellcheck source=tools/lib/container-runtime.sh
source "$REPO_ROOT/tools/lib/container-runtime.sh"

usage() {
    cat <<'EOF'
Usage:
  ./tools/quack-cargo.sh build-device [--release|--canary] [--qa] [--with-os]
  ./tools/quack-cargo.sh test-all
  ./tools/quack-cargo.sh export-bins [dest-dir]
  ./tools/quack-cargo.sh prune-target [--all-debug]
  ./tools/quack-cargo.sh cargo <cargo-args...>
  ./tools/quack-cargo.sh exec <shell-command>
  ./tools/quack-cargo.sh --self-test

Environment:
  QUACK_CONTAINER_RUNTIME Override runtime: docker, podman or container (auto-detected)
  QUACK_CONTAINER_MEM     Override Apple container RAM (default: 8G full/quack-ui, 6G non-UI leaf crate, 4G export/prune)
  QUACK_BUILDER_IMAGE     Builder image (default: quack-gate2-builder:trixie)
  QUACK_BUILDER_PLATFORM  Docker/Podman platform (default: linux/arm64; build-device always forces linux/arm64)
  QUACK_CARGO_CACHE       Docker/Podman Cargo cache dir (default: ~/.cache/quack-cargo)
  QUACK_TARGET_CACHE      Docker/Podman Cargo target dir (default: ~/.cache/quack-target)
  QUACK_SCCACHE_CACHE     Docker/Podman sccache dir (default: ~/.cache/quack-sccache)
  QUACK_WEBRTC_CACHE      Docker/Podman WebRTC AEC3 cache (default: ~/.cache/quack-webrtc-aarch64)
  QUACK_WAKE_PACK_DIR     Host WhisperWake pack dir mounted at /wake-pack:ro (default: ~/.cache/quack-wake-pack)
  QUACK_ORT_LIB_DIR       ARM64 Linux ONNX Runtime lib dir mounted at /ort-lib:ro
  QUACK_BIN_CACHE         Host binary export dir for Apple container (default: ~/.cache/quack-bin)
  CARGO_BUILD_JOBS        Parallel rustc jobs (default: 8 on Docker/Podman, 1 on Apple container)
  QUACK_NO_SCCACHE=1      Disable sccache wrapper (default 1 on Apple container, 0 on Docker/Podman)
  QUACK_CARGO_WORK_RO=0   Mount /work read-write (e.g. for cargo update/lockfile)
EOF
}

run_self_test() {
    local td
    td=$(mktemp -d "${TMPDIR:-/tmp}/quack-cargo-selftest.XXXXXX")
    trap 'rm -rf "$td"' RETURN

    local wt_a="$td/wt-a"
    local wt_b="$td/wt-b"
    local target="$td/target"

    _st_make_wt() {
        local dir=$1
        local slint_body=$2
        local brand_body=$3
        local agent_body=$4
        mkdir -p "$dir/crates/quack-ui/src" "$dir/crates/spike-ui/ui/design" \
                 "$dir/crates/quack-agent/src" "$dir/brand"
        printf '[package]\nname = "quack-ui"\n' > "$dir/crates/quack-ui/Cargo.toml"
        printf 'fn main() {}\n' > "$dir/crates/quack-ui/build.rs"
        printf 'pub fn ui() {}\n' > "$dir/crates/quack-ui/src/lib.rs"
        printf '%s\n' "$slint_body" > "$dir/crates/spike-ui/ui/companion.slint"
        printf 'export component Mark { Image { source: @image-url("../../../../brand/quack-mark-gold.svg"); } }\n' \
            > "$dir/crates/spike-ui/ui/design/quack-components.slint"
        printf '%s\n' "$brand_body" > "$dir/brand/quack-mark-gold.svg"
        printf '%s\n' "$agent_body" > "$dir/crates/quack-agent/src/lib.rs"
    }

    _st_seed_target() {
        local prof
        for prof in debug release release-canary; do
            mkdir -p \
                "$target/$prof/build/quack-ui-0123456789abcdef/out" \
                "$target/$prof/.fingerprint/quack-ui-0123456789abcdef" \
                "$target/$prof/build/quack-abcdef0123456789/out" \
                "$target/$prof/.fingerprint/quack-abcdef0123456789" \
                "$target/$prof/build/quack-agent-1111222233334444/out" \
                "$target/$prof/.fingerprint/quack-agent-1111222233334444" \
                "$target/$prof/deps"
            printf 'generated\n' > "$target/$prof/build/quack-ui-0123456789abcdef/out/companion.rs"
            printf 'fp\n' > "$target/$prof/.fingerprint/quack-ui-0123456789abcdef/invoked.timestamp"
            printf 'rlib\n' > "$target/$prof/deps/libquack_ui-0123456789abcdef.rlib"
            printf 'quack-out\n' > "$target/$prof/build/quack-abcdef0123456789/out/env"
            printf 'fp\n' > "$target/$prof/.fingerprint/quack-abcdef0123456789/invoked.timestamp"
            printf 'rlib\n' > "$target/$prof/deps/libquack-abcdef0123456789.rlib"
            printf 'agent-out\n' > "$target/$prof/build/quack-agent-1111222233334444/out/sha"
            printf 'fp\n' > "$target/$prof/.fingerprint/quack-agent-1111222233334444/invoked.timestamp"
            printf 'rlib\n' > "$target/$prof/deps/libquack_agent-1111222233334444.rlib"
        done
    }

    _st_assert_ui_present() {
        local label=$1 prof
        for prof in debug release release-canary; do
            [[ -f "$target/$prof/build/quack-ui-0123456789abcdef/out/companion.rs" ]] || { printf 'FAIL [%s]: missing %s quack-ui build\n' "$label" "$prof" >&2; return 1; }
            [[ -f "$target/$prof/.fingerprint/quack-ui-0123456789abcdef/invoked.timestamp" ]] || { printf 'FAIL [%s]: missing %s quack-ui fingerprint\n' "$label" "$prof" >&2; return 1; }
            [[ -f "$target/$prof/deps/libquack_ui-0123456789abcdef.rlib" ]] || { printf 'FAIL [%s]: missing %s libquack_ui rlib\n' "$label" "$prof" >&2; return 1; }
        done
    }

    _st_assert_ui_cleaned() {
        local label=$1 prof
        for prof in debug release release-canary; do
            [[ ! -e "$target/$prof/build/quack-ui-0123456789abcdef" ]] || { printf 'FAIL [%s]: %s quack-ui build was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/.fingerprint/quack-ui-0123456789abcdef" ]] || { printf 'FAIL [%s]: %s quack-ui fingerprint was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/deps/libquack_ui-0123456789abcdef.rlib" ]] || { printf 'FAIL [%s]: %s libquack_ui rlib was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
        done
    }

    _st_assert_non_ui_cleaned() {
        local label=$1 prof
        for prof in debug release release-canary; do
            [[ ! -e "$target/$prof/build/quack-abcdef0123456789" ]] || { printf 'FAIL [%s]: %s quack build was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/.fingerprint/quack-abcdef0123456789" ]] || { printf 'FAIL [%s]: %s quack fingerprint was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/deps/libquack-abcdef0123456789.rlib" ]] || { printf 'FAIL [%s]: %s libquack rlib was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/build/quack-agent-1111222233334444" ]] || { printf 'FAIL [%s]: %s quack-agent build was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
            [[ ! -e "$target/$prof/deps/libquack_agent-1111222233334444.rlib" ]] || { printf 'FAIL [%s]: %s libquack_agent rlib was NOT cleaned\n' "$label" "$prof" >&2; return 1; }
        done
    }

    _st_make_wt "$wt_a" 'export component App { Text { text: "v1"; } }' '<svg>v1</svg>' 'pub fn a() {}'
    _st_make_wt "$wt_b" 'export component App { Text { text: "v1"; } }' '<svg>v1</svg>' 'pub fn b() {}'
    mkdir -p "$target"

    # 1. Warm build in wt-a -> subsequent same-worktree run keeps both quack-ui and non-UI crates intact.
    _st_seed_target
    quack_record_target_cache "$wt_a" "$target" "$wt_a"
    quack_prepare_target_cache "$wt_a" "$target" "$wt_a"
    _st_assert_ui_present "same-worktree"
    [[ -f "$target/release/deps/libquack_agent-1111222233334444.rlib" ]] || { printf 'FAIL [same-worktree]: non-UI crate unexpectedly cleaned\n' >&2; return 1; }

    # 2. Simulated worktree switch (wt-a -> wt-b) with identical quack-ui inputs:
    #    must preserve quack-ui across all 3 profiles (no quack-* glob collision!) while cleaning non-UI crates.
    quack_prepare_target_cache "$wt_b" "$target" "$wt_b"
    _st_assert_ui_present "worktree-switch-same-ui"
    _st_assert_non_ui_cleaned "worktree-switch-same-ui"
    quack_record_target_cache "$wt_b" "$target" "$wt_b"

    # 3. Genuine Slint UI change invalidates quack-ui across all 3 profiles (even on same worktree).
    _st_seed_target
    quack_record_target_cache "$wt_b" "$target" "$wt_b"
    printf 'export component App { Text { text: "v2"; } }\n' > "$wt_b/crates/spike-ui/ui/companion.slint"
    quack_prepare_target_cache "$wt_b" "$target" "$wt_b"
    _st_assert_ui_cleaned "slint-input-changed"
    quack_record_target_cache "$wt_b" "$target" "$wt_b"

    # 4. External @image-url brand asset change invalidates quack-ui.
    _st_seed_target
    quack_record_target_cache "$wt_b" "$target" "$wt_b"
    printf '<svg>v2</svg>\n' > "$wt_b/brand/quack-mark-gold.svg"
    quack_prepare_target_cache "$wt_b" "$target" "$wt_b"
    _st_assert_ui_cleaned "brand-asset-changed"
    quack_record_target_cache "$wt_b" "$target" "$wt_b"

    # 5. crates/quack-ui/build.rs change invalidates quack-ui.
    _st_seed_target
    quack_record_target_cache "$wt_b" "$target" "$wt_b"
    printf 'fn main() { /* v2 */ }\n' > "$wt_b/crates/quack-ui/build.rs"
    quack_prepare_target_cache "$wt_b" "$target" "$wt_b"
    _st_assert_ui_cleaned "quack-ui-build-rs-changed"
    quack_record_target_cache "$wt_b" "$target" "$wt_b"

    # 6. Legacy unknown worktree switch (missing .quack-ui-inputs.sha256) fails safe and cleans quack-ui once.
    _st_seed_target
    quack_record_target_cache "$wt_b" "$target" "$wt_b"
    rm -f "$target/.quack-ui-inputs.sha256"
    quack_prepare_target_cache "$wt_a" "$target" "$wt_a"
    _st_assert_ui_cleaned "legacy-unknown-worktree-switch"
    quack_record_target_cache "$wt_a" "$target" "$wt_a"

    # 7. Unmanaged external write to quack-ui newer than stamp fails safe and cleans quack-ui.
    _st_seed_target
    quack_record_target_cache "$wt_a" "$target" "$wt_a"
    python3 - "$target/debug/.fingerprint/quack-ui-0123456789abcdef/invoked.timestamp" \
        "$target/.quack-last-work-stamp-v3" <<'PY'
import os, sys
fp, stamp = sys.argv[1], sys.argv[2]
st = os.stat(stamp).st_mtime_ns + 5_000_000_000
os.utime(fp, ns=(st, st))
PY
    quack_prepare_target_cache "$wt_a" "$target" "$wt_a"
    _st_assert_ui_cleaned "external-unmanaged-ui-write"

    # 8. Container VM memory defaults (8G heavy/quack-ui vs 6G non-UI leaf crate vs 4G export/prune).
    local got
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem build-device --release)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem build-device]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem test-all)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem test-all]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked -p quack --lib)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem cargo -p quack]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked -pquack)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem cargo -pquack]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked -p quack-ui)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem cargo -p quack-ui]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --workspace)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem cargo --workspace]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked)
    [[ "$got" == "8G" ]] || { printf 'FAIL [mem cargo default-members]: expected 8G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked -p quack-agent -- --test-threads=8)
    [[ "$got" == "6G" ]] || { printf 'FAIL [mem cargo -p quack-agent]: expected 6G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem cargo test --locked -p audio -p wakeword)
    [[ "$got" == "6G" ]] || { printf 'FAIL [mem cargo -p audio -p wakeword]: expected 6G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem export-bins)
    [[ "$got" == "4G" ]] || { printf 'FAIL [mem export-bins]: expected 4G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM= quack_default_container_mem prune-target)
    [[ "$got" == "4G" ]] || { printf 'FAIL [mem prune-target]: expected 4G, got %s\n' "$got" >&2; return 1; }
    got=$(QUACK_CONTAINER_MEM=10G quack_default_container_mem cargo test -p quack-agent)
    [[ "$got" == "10G" ]] || { printf 'FAIL [mem override]: expected 10G, got %s\n' "$got" >&2; return 1; }

    # 9. Apple target headroom pruning diagnostics go strictly to stderr (never stdout).
    local hr_out="$td/headroom-debug.out" hr_err="$td/headroom-debug.err" hr_pruned="$td/headroom-debug.pruned"
    (
        df() {
            printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
            printf '/dev/mock 16777216 14680064 2097152 88%% /target\n'
        }
        quack_prune_target_debug() {
            printf 'prune:%s\n' "${1:-false}" >> "$hr_pruned"
        }
        quack_ensure_apple_target_headroom debug
    ) >"$hr_out" 2>"$hr_err"
    [[ ! -s "$hr_out" ]] || { printf 'FAIL [headroom-debug stdout]: expected empty stdout, got: %s\n' "$(cat "$hr_out")" >&2; return 1; }
    grep -q 'Pruning stale workspace debug artifacts on /target (2048 MiB free < 4096 MiB)' "$hr_err" \
        || { printf 'FAIL [headroom-debug stderr]: missing pruning diagnostic on stderr, got: %s\n' "$(cat "$hr_err")" >&2; return 1; }
    grep -qx 'prune:false' "$hr_pruned" \
        || { printf 'FAIL [headroom-debug prune]: expected quack_prune_target_debug false\n' >&2; return 1; }

    local hr_rel_out="$td/headroom-rel.out" hr_rel_err="$td/headroom-rel.err" hr_rel_pruned="$td/headroom-rel.pruned"
    (
        df() {
            printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
            printf '/dev/mock 16777216 15728640 1048576 94%% /target\n'
        }
        quack_prune_target_debug() {
            printf 'prune:%s\n' "${1:-false}" >> "$hr_rel_pruned"
        }
        rm() {
            printf 'rm:%s\n' "$*" >> "$hr_rel_pruned"
        }
        quack_ensure_apple_target_headroom release
    ) >"$hr_rel_out" 2>"$hr_rel_err"
    [[ ! -s "$hr_rel_out" ]] || { printf 'FAIL [headroom-release stdout]: expected empty stdout, got: %s\n' "$(cat "$hr_rel_out")" >&2; return 1; }
    grep -q 'Pruning stale workspace debug artifacts on /target (1024 MiB free < 4096 MiB)' "$hr_rel_err" \
        || { printf 'FAIL [headroom-release stderr]: missing stale-debug diagnostic on stderr\n' >&2; return 1; }
    grep -q 'Pruning /target/debug (1024 MiB free < 3072 MiB)' "$hr_rel_err" \
        || { printf 'FAIL [headroom-release stderr]: missing /target/debug diagnostic on stderr\n' >&2; return 1; }
    grep -q 'Pruning /target/release-canary (1024 MiB free < 2048 MiB)' "$hr_rel_err" \
        || { printf 'FAIL [headroom-release stderr]: missing /target/release-canary diagnostic on stderr\n' >&2; return 1; }
    grep -qx 'prune:false' "$hr_rel_pruned" && grep -qx 'prune:true' "$hr_rel_pruned" && grep -qx 'rm:-rf /target/release-canary' "$hr_rel_pruned" \
        || { printf 'FAIL [headroom-release actions]: unexpected prune actions: %s\n' "$(cat "$hr_rel_pruned")" >&2; return 1; }

    printf 'quack-cargo self-test: ok (7 cache-preservation/invalidation controls + 12 VM-memory controls + 2 headroom-stderr controls passed)\n'
}

if (( $# == 0 )) || [[ $1 == -h || $1 == --help ]]; then
    usage
    exit 0
fi

if [[ $1 == --self-test ]]; then
    run_self_test
    exit $?
fi

CONTAINER_RT=$(quack_detect_container_runtime)
BUILDER_IMAGE=${QUACK_BUILDER_IMAGE:-quack-gate2-builder:trixie}
BUILDER_PLATFORM=${QUACK_BUILDER_PLATFORM:-linux/arm64}
CARGO_CACHE=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
TARGET_CACHE=${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target"}
SCCACHE_CACHE=${QUACK_SCCACHE_CACHE:-"$HOME/.cache/quack-sccache"}
WEBRTC_CACHE=${QUACK_WEBRTC_CACHE:-"$HOME/.cache/quack-webrtc-aarch64"}
BIN_CACHE=${QUACK_BIN_CACHE:-"$HOME/.cache/quack-bin"}
WAKE_BENCH_CACHE=${QUACK_WAKE_BENCH_DIR:-"$HOME/.cache/quack-wake-bench"}
WAKE_PACK_DIR=${QUACK_WAKE_PACK_DIR:-"$HOME/.cache/quack-wake-pack"}
ORT_LIB_DIR=${QUACK_ORT_LIB_DIR:-"$WAKE_BENCH_CACHE/ort-1.28.2/onnxruntime-linux-aarch64-glibc2_17-Release-1.28.2/lib"}
if [[ -z "${QUACK_ORT_LIB_DIR:-}" && "$BUILDER_PLATFORM" == "linux/amd64" ]]; then
    for _ort_cand in "$HOME/.cache/quack-ort"/onnxruntime-linux-x64-*/lib; do
        if [[ -f "$_ort_cand/libonnxruntime.so" ]]; then
            ORT_LIB_DIR="$_ort_cand"
            break
        fi
    done
elif [[ -z "${QUACK_ORT_LIB_DIR:-}" && ! -f "$ORT_LIB_DIR/libonnxruntime.so" && -f "$HOME/.cache/quack-speaker/lib/libonnxruntime.so" ]]; then
    ORT_LIB_DIR="$HOME/.cache/quack-speaker/lib"
fi
if [[ "$CONTAINER_RT" == "container" ]]; then
    BUILD_JOBS=${CARGO_BUILD_JOBS:-1}
    NO_SCCACHE=${QUACK_NO_SCCACHE:-1}
else
    BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
    NO_SCCACHE=${QUACK_NO_SCCACHE:-0}
fi
export QUACK_NO_SCCACHE="$NO_SCCACHE"
WORK_RO=${QUACK_CARGO_WORK_RO:-1}
CONTAINER_MEM=$(quack_default_container_mem "$@")

if [[ "$CONTAINER_RT" == "container" ]]; then
    quack_ensure_apple_cache_volumes
    mkdir -p "$BIN_CACHE"
else
    mkdir -p "$CARGO_CACHE" "$TARGET_CACHE" "$SCCACHE_CACHE" "$WEBRTC_CACHE"
fi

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

WAKE_PACK_MOUNT=()
WAKE_PACK_RESOLVED=""
if [[ -f "$WAKE_PACK_DIR/tiny-encoder.int8.onnx" ]]; then
    WAKE_PACK_RESOLVED="$WAKE_PACK_DIR"
elif [[ -z "${QUACK_WAKE_PACK_DIR:-}" && -f "$REPO_ROOT/out/whisper-wake/tiny-encoder.int8.onnx" ]]; then
    WAKE_PACK_RESOLVED="$REPO_ROOT/out/whisper-wake"
elif [[ -f "$WAKE_BENCH_CACHE/models/whisper-tiny/tiny-encoder.int8.onnx" ]]; then
    mkdir -p "$WAKE_PACK_DIR/presets"
    install -m 0644 "$WAKE_BENCH_CACHE/models/whisper-tiny/tiny-encoder.int8.onnx" \
        "$WAKE_PACK_DIR/tiny-encoder.int8.onnx"
    if [[ "${QUACK_WAKE_PACK_AUTO_COMPILE:-0}" == "1" ]] \
        && [[ ! -s "$WAKE_PACK_DIR/presets/hey_quack.qwake" ]] \
        && [[ -f "$REPO_ROOT/packaging/wake-pack/compile_whisper_wake_pack.py" ]] \
        && [[ -f "$WAKE_BENCH_CACHE/data/librispeech_test_other.parquet" ]] \
        && command -v uv >/dev/null 2>&1 && command -v say >/dev/null 2>&1; then
        uv run --with numpy --with onnxruntime --with pyarrow --with soundfile \
            python3 "$REPO_ROOT/packaging/wake-pack/compile_whisper_wake_pack.py" \
            --encoder "$WAKE_PACK_DIR/tiny-encoder.int8.onnx" \
            --out-dir "$WAKE_PACK_DIR" \
            --bench-cache "$WAKE_BENCH_CACHE" \
            --max-neg-hours "${QUACK_WAKE_PACK_MAX_NEG_HOURS:-3.0}" >&2 || \
            printf 'Warning: WhisperWake probe auto-compile failed; mounted staged tiny-encoder.int8.onnx only\n' >&2
    fi
    WAKE_PACK_RESOLVED="$WAKE_PACK_DIR"
fi
if [[ -n "$WAKE_PACK_RESOLVED" ]]; then
    WAKE_PACK_RESOLVED=$(quack_realpath "$WAKE_PACK_RESOLVED")
    WAKE_PACK_MOUNT=(-v "$WAKE_PACK_RESOLVED:/wake-pack:ro")
fi

ORT_LIB_MOUNT=()
if [[ -f "$ORT_LIB_DIR/libonnxruntime.so" ]]; then
    ORT_LIB_RESOLVED=$(quack_realpath "$ORT_LIB_DIR")
    ORT_LIB_MOUNT=(-v "$ORT_LIB_RESOLVED:/ort-lib:ro")
fi

BOARD_RUSTFLAGS=${QUACK_BOARD_RUSTFLAGS:-}
if [[ -z "$BOARD_RUSTFLAGS" && "$BUILDER_PLATFORM" == "linux/arm64" && -f "$REPO_ROOT/os/boards/thinksmart-view/board.env" ]]; then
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

_QUACK_SECRET_ENV_FILES=()
_quack_cleanup_secret_env_files() {
    local _f
    for _f in ${_QUACK_SECRET_ENV_FILES[@]+"${_QUACK_SECRET_ENV_FILES[@]}"}; do
        [[ -n "$_f" ]] && rm -f "$_f"
    done
    _QUACK_SECRET_ENV_FILES=()
}
trap _quack_cleanup_secret_env_files EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

run_in_builder() {
    local script=$1
    shift
    if ! quack_container_image_exists "$CONTAINER_RT" "$BUILDER_IMAGE"; then
        printf 'Missing builder image %s in %s.\nBuild it once with: ./tools/build-builder-image.sh\n' \
            "$BUILDER_IMAGE" "$CONTAINER_RT" >&2
        return 1
    fi
    local rt_args=()
    local extra_env=()
    if [[ "$CONTAINER_RT" == "container" ]]; then
        rt_args=(
            run --rm -i --platform linux/arm64
            -c "${QUACK_CONTAINER_CPUS:-6}"
            -m "$CONTAINER_MEM"
            -v "$WORK_MOUNT"
            -v "${QUACK_CARGO_VOL:-quack-cargo}:/cargo"
            -v "${QUACK_TARGET_VOL:-quack-target}:/target"
            -v "${QUACK_WEBRTC_VOL:-quack-webrtc}:/webrtc-cache"
            -v "$BIN_CACHE:/host-bin"
        )
        if [[ "$NO_SCCACHE" != 1 ]]; then
            rt_args+=(-v "${QUACK_SCCACHE_VOL:-quack-sccache}:/sccache")
        fi
        extra_env=(-e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}")
    else
        rt_args=(
            run --rm -i --platform "$BUILDER_PLATFORM"
            -v "$WORK_MOUNT"
            -v "$CARGO_CACHE:/cargo"
            -v "$TARGET_CACHE:/target"
            -v "$SCCACHE_CACHE:/sccache"
            -v "$WEBRTC_CACHE:/webrtc-cache"
        )
        if [[ -n "${CARGO_INCREMENTAL:-}" ]]; then
            extra_env=(-e "CARGO_INCREMENTAL=$CARGO_INCREMENTAL")
        fi
    fi

    if [[ -n "${QUACK_CARGO_EXTRA_MOUNTS:-}" ]]; then
        IFS=',' read -r -a _extra_mounts <<< "$QUACK_CARGO_EXTRA_MOUNTS"
        for _m in "${_extra_mounts[@]}"; do
            [[ -n "$_m" ]] && rt_args+=(-v "$_m")
        done
    fi
    local secret_env_file=""
    if [[ "${QUACK_CARGO_MOUNT_SECRETS:-0}" == "1" ]]; then
        if [[ -f "$HOME/.config/quack/secrets.env" ]]; then
            rt_args+=(-v "$HOME/.config/quack/secrets.env:/root/.config/quack/secrets.env:ro")
        fi
        if [[ -n "${GEMINI_API_KEY:-}" || -n "${GOOGLE_API_KEY:-}" ]]; then
            local _old_umask
            _old_umask=$(umask)
            umask 077
            secret_env_file=$(mktemp "${TMPDIR:-/tmp}/quack-cargo-secrets.XXXXXX")
            umask "$_old_umask"
            chmod 0600 "$secret_env_file"
            _QUACK_SECRET_ENV_FILES+=("$secret_env_file")
            : > "$secret_env_file"
            if [[ -n "${GEMINI_API_KEY:-}" ]]; then
                printf 'GEMINI_API_KEY=%s\n' "${GEMINI_API_KEY//$'\n'/}" >> "$secret_env_file"
            fi
            if [[ -n "${GOOGLE_API_KEY:-}" ]]; then
                printf 'GOOGLE_API_KEY=%s\n' "${GOOGLE_API_KEY//$'\n'/}" >> "$secret_env_file"
            fi
            rt_args+=(--env-file "$secret_env_file")
        fi
    fi
    # The container cannot resolve a worktree's `.git` file: stamp the host commit (crates/quack-agent/build.rs).
    QUACK_GIT_SHA="${QUACK_GIT_SHA:-$(git -C "$REPO_ROOT" rev-parse --short=12 HEAD 2>/dev/null || true)}"
    for _var in QUACK_GIT_SHA QUACK_0DB_QA QUACK_VOICE_LIVE_EVAL QUACK_VOICE_V2_MANIFEST QUACK_VOICE_V2_OUT QUACK_VOICE_V2_CONCURRENCY QUACK_VOICE_MODEL QUACK_VOICE_NAME QUACK_UI_QA_DIR QUACK_UI_QA_OUT QUACK_PORTRAIT_QA_DIR QUACK_VIDEO_PLAYER_BIN QUACK_MEDIA_UI_QA_DIR; do
        if [[ -n "${!_var:-}" ]]; then
            extra_env+=(-e "${_var}=${!_var}")
        fi
    done

    local run_cmd=(
        "$CONTAINER_RT" "${rt_args[@]}"
        ${TFLM_MOUNT[@]+"${TFLM_MOUNT[@]}"}
        ${WAKE_PACK_MOUNT[@]+"${WAKE_PACK_MOUNT[@]}"}
        ${ORT_LIB_MOUNT[@]+"${ORT_LIB_MOUNT[@]}"}
        -w /work
        -e CARGO_HOME=/cargo
        -e CARGO_TARGET_DIR=/target
        -e SCCACHE_DIR=/sccache
        -e "CARGO_BUILD_JOBS=$BUILD_JOBS"
        -e "QUACK_NO_SCCACHE=$NO_SCCACHE"
        -e "QUACK_CONTAINER_RT=$CONTAINER_RT"
        -e "QUACK_BOARD_RUSTFLAGS=$BOARD_RUSTFLAGS"
        -e "QUACK_WORK_ROOT=$REPO_ROOT"
        -e "QUACK_SKIP_TARGET_CACHE_CHECK=${QUACK_SKIP_TARGET_CACHE_CHECK:-0}"
        -e "OWNER=$(id -u):$(id -g)"
        ${extra_env[@]+"${extra_env[@]}"}
        "$BUILDER_IMAGE" bash -se -- "$@"
    )
    local payload
    payload=$(cat <<EOF
set -euo pipefail
source /work/tools/lib/container-runtime.sh
export QUACK_UI_QA_DIR="\${QUACK_UI_QA_DIR:-/target/quack-ui-qa}"
export QUACK_PORTRAIT_QA_DIR="\${QUACK_PORTRAIT_QA_DIR:-/target/quack-ui-qa}"
if [[ "\${QUACK_SKIP_TARGET_CACHE_CHECK:-0}" != "1" && -w /target ]]; then
    quack_prepare_target_cache /work /target "\${QUACK_WORK_ROOT:-}"
    _quack_record_work_stamp=1
fi
if [[ "\${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then
    export RUSTC_WRAPPER=sccache
fi
if [[ -f "/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1" ]]; then
    export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/lib/x86_64-linux-gnu/pkgconfig"
    export LD_LIBRARY_PATH="/webrtc-cache/prefix/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
    export CXXFLAGS="-I/webrtc-cache/prefix/include\${CXXFLAGS:+ \$CXXFLAGS}"
    export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include\${BINDGEN_EXTRA_CLANG_ARGS:+ \$BINDGEN_EXTRA_CLANG_ARGS}"
fi
if [[ -d "/ort-lib" ]]; then
    export LD_LIBRARY_PATH="/ort-lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
    if [[ -f "/ort-lib/libonnxruntime.so" ]]; then
        export QUACK_ORT_LIB="/ort-lib/libonnxruntime.so"
    fi
fi
if [[ -f "/wake-pack/tiny-encoder.int8.onnx" ]]; then
    export QUACK_WHISPER_WAKE_PACK="/wake-pack"
    export QUACK_WHISPER_WAKE_DIR="/wake-pack"
fi
if [[ "\${QUACK_SKIP_TARGET_CACHE_CHECK:-0}" != "1" && -f "/work/crates/wakeword/build.rs" ]]; then
    _ww_sha=\$(sha256sum /work/crates/wakeword/build.rs | awk '{print \$1}')
    _ww_bs_sha=\$(find /target -maxdepth 7 -path '*/build/wakeword*' -name 'build*script*build' -type f 2>/dev/null | LC_ALL=C sort | xargs -r sha256sum 2>/dev/null | sha256sum | awk '{print \$1}')
    if [[ "\$(cat /target/.wakeword-build-rs.sha256 2>/dev/null || true)" != "\$_ww_sha" ]] || \
       [[ "\$(cat /target/.wakeword-build-script.sha256 2>/dev/null || true)" != "\$_ww_bs_sha" ]]; then
        rm -rf /target/debug/build/wakeword* /target/debug/.fingerprint/wakeword* /target/release/build/wakeword* /target/release/.fingerprint/wakeword* /target/release-canary/build/wakeword* /target/release-canary/.fingerprint/wakeword*
    fi
    _quack_record_ww_stamp=1
fi
_quack_container_exit_trap() {
    if [[ "\${_quack_record_work_stamp:-0}" == "1" ]]; then
        quack_record_target_cache /work /target "\${QUACK_WORK_ROOT:-}"
    fi
    if [[ "\${_quack_record_ww_stamp:-0}" == "1" ]]; then
        printf '%s\n' "\$_ww_sha" > /target/.wakeword-build-rs.sha256 2>/dev/null || true
        find /target -maxdepth 7 -path '*/build/wakeword*' -name 'build*script*build' -type f 2>/dev/null | LC_ALL=C sort | xargs -r sha256sum 2>/dev/null | sha256sum | awk '{print \$1}' > /target/.wakeword-build-script.sha256 2>/dev/null || true
    fi
}
trap _quack_container_exit_trap EXIT
$script
EOF
)
    # Serialize concurrent invocations sharing the same host-mounted Cargo target dir
    # across all runtimes (Apple container, Docker, Podman) to prevent rmeta/temp-dir races.
    local default_lock="$TARGET_CACHE/.quack-cargo.lock"
    if [[ "$CONTAINER_RT" == "container" ]]; then
        default_lock="/tmp/quack-apple-container-cargo.lock"
    fi
    local lock_path=${QUACK_CARGO_LOCK:-$default_lock}
    mkdir -p "$(dirname "$lock_path")"
    local rc=0
    if command -v python3 >/dev/null 2>&1; then
        printf '%s\n' "$payload" | python3 -c '
import fcntl, os, signal, subprocess, sys
lock_path = sys.argv[1]
cmd = sys.argv[2:]
fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
proc = None
cancelled = 0
forwarded = False

def _forward(signum, _frame):
    global cancelled, forwarded
    cancelled = signum
    if proc is not None and proc.poll() is None:
        forwarded = True
        try:
            os.killpg(proc.pid, signum)
        except ProcessLookupError:
            pass
    else:
        raise SystemExit(128 + signum)

signal.signal(signal.SIGTERM, _forward)
signal.signal(signal.SIGINT, _forward)
try:
    fcntl.flock(fd, fcntl.LOCK_EX)
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM, signal.SIGINT})
    try:
        if cancelled:
            raise SystemExit(128 + cancelled)
        proc = subprocess.Popen(
            cmd,
            stdin=sys.stdin,
            start_new_session=True,
            preexec_fn=lambda: signal.pthread_sigmask(
                signal.SIG_UNBLOCK, {signal.SIGTERM, signal.SIGINT}
            ),
        )
    finally:
        signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM, signal.SIGINT})
    if cancelled and not forwarded and proc.poll() is None:
        forwarded = True
        try:
            os.killpg(proc.pid, cancelled)
        except ProcessLookupError:
            pass
    rc = proc.wait()
    if rc < 0:
        raise SystemExit(128 + (-rc))
    raise SystemExit(rc)
finally:
    if proc is not None and proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=5)
        except Exception:
            pass
    os.close(fd)
' "$lock_path" "${run_cmd[@]}" || rc=$?
    else
        printf '%s\n' "$payload" | "${run_cmd[@]}" || rc=$?
    fi
    if [[ -n "$secret_env_file" ]]; then
        rm -f "$secret_env_file"
    fi
    return "$rc"
}

cmd=$1
shift

case "$cmd" in
    build-device)
        if [[ "$BUILDER_PLATFORM" != "linux/arm64" ]]; then
            printf 'build-device requires QUACK_BUILDER_PLATFORM=linux/arm64 (got %s)\n' "$BUILDER_PLATFORM" >&2
            exit 2
        fi
        profile=release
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
if [[ "${QUACK_CONTAINER_RT:-}" == container ]]; then
    source /work/tools/lib/container-runtime.sh
    quack_ensure_apple_target_headroom "$1"
fi
wap_lib="/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1"
if [[ ! -f "$wap_lib" ]]; then
    WEBRTC_WORK_DIR=/webrtc-cache/work WEBRTC_PREFIX=/webrtc-cache/prefix \
        CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
        bash /work/crates/audio/tools/build-webrtc-aarch64.sh
    # Rootless user namespaces (Podman CLI or Docker CLI over a rootless Podman socket)
    # already map container UID 0 to the invoking host user; only chown on real host root.
    if [[ "$QUACK_CONTAINER_RT" != podman && -r /proc/self/uid_map ]]; then
        read -r _uid_in _uid_out _ < /proc/self/uid_map || true
        if [[ "${_uid_in:-}" == 0 && "${_uid_out:-}" == 0 ]]; then
            chown -R "$OWNER" /webrtc-cache || true
        fi
    fi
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
if pkg-config --exists mpv gbm egl glesv2 libdrm; then
    cc -O2 -Wall -Wextra -Werror -o /tmp/quack-video-player.unstripped \
        /work/tools/video/quack-video-player.c -lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm
    strip -o /tmp/quack-video-player /tmp/quack-video-player.unstripped
    install -m 0755 /tmp/quack-video-player "/target/$profile/quack-video-player"
    rm -f /tmp/quack-video-player.unstripped /tmp/quack-video-player
fi
if [[ -d /host-bin ]]; then
    for bin in quack quackctl quack-video-player; do
        if [[ -f "/target/$profile/$bin" ]]; then
            install -m 0755 "/target/$profile/$bin" "/host-bin/$bin"
        fi
    done
    if [[ -f "$wap_lib" ]]; then
        install -m 0644 "$wap_lib" /host-bin/libwebrtc-audio-processing-2.so.1
    fi
fi
' "$profile" "$qa_feat" "$with_os"
        ;;
    export-bins)
        dest=${1:-"$BIN_CACHE"}
        profile=${QUACK_SIM_PROFILE:-release}
        mkdir -p "$dest"
        if [[ "$CONTAINER_RT" == "container" ]]; then
            QUACK_SKIP_TARGET_CACHE_CHECK=1 run_in_builder '
profile=$1
for bin in quack quackctl quack-video-player; do
    if [[ -f "/target/$profile/$bin" ]]; then
        install -m 0755 "/target/$profile/$bin" "/host-bin/$bin"
    fi
done
if [[ -f /webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1 ]]; then
    install -m 0644 /webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1 /host-bin/libwebrtc-audio-processing-2.so.1
fi
' "$profile"
            if [[ "$dest" != "$BIN_CACHE" ]]; then
                cp -f "$BIN_CACHE"/* "$dest/" 2>/dev/null || true
            fi
        else
            for bin in quack quackctl quack-video-player; do
                if [[ -f "$TARGET_CACHE/$profile/$bin" ]]; then
                    install -m 0755 "$TARGET_CACHE/$profile/$bin" "$dest/$bin"
                fi
            done
            if [[ -f "$WEBRTC_CACHE/prefix/lib/libwebrtc-audio-processing-2.so.1" ]]; then
                install -m 0644 "$WEBRTC_CACHE/prefix/lib/libwebrtc-audio-processing-2.so.1" "$dest/libwebrtc-audio-processing-2.so.1"
            fi
        fi
        ;;
    prune-target)
        all_debug=false
        if [[ "${1:-}" == "--all-debug" ]]; then
            all_debug=true
            shift
        fi
        (( $# == 0 )) || { usage >&2; exit 2; }
        QUACK_SKIP_TARGET_CACHE_CHECK=1 run_in_builder '
source /work/tools/lib/container-runtime.sh
quack_prune_target_debug "$1"
df -h /target
' "$all_debug"
        ;;
    test-all)
        run_in_builder '
if [[ "${QUACK_CONTAINER_RT:-}" == container ]]; then
    source /work/tools/lib/container-runtime.sh
    quack_ensure_apple_target_headroom debug
fi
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
if [[ "${QUACK_CONTAINER_RT:-}" == container && "${1:-}" != clean ]]; then
    source /work/tools/lib/container-runtime.sh
    quack_ensure_apple_target_headroom debug
fi
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
cargo "$@"
' "$@"
        ;;
    exec)
        if (( $# != 1 )); then
            printf 'Error: quack-cargo.sh exec requires exactly 1 single-quoted shell string argument (got %d). Example: ./tools/quack-cargo.sh exec '\''<cmd>'\''\n' "$#" >&2
            exit 2
        fi
        run_in_builder '
if [[ "${QUACK_CONTAINER_RT:-}" == container ]]; then
    source /work/tools/lib/container-runtime.sh
    quack_ensure_apple_target_headroom debug
fi
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
bash -c "$1"
' "$1"
        ;;
    *)
        printf 'Unknown subcommand: %s\n' "$cmd" >&2
        usage >&2
        exit 2
        ;;
esac
