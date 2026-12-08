#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck source=tools/lib/container-runtime.sh
source "$PWD/tools/lib/container-runtime.sh"

CONTAINER_RT=$(quack_detect_container_runtime)

usage() {
    cat <<'EOF'
Usage: build-pgo-arm64.sh [OPTIONS]

Automated 3-stage ARM64 Profile-Guided Optimization (PGO) + LTO release build
pipeline inside quack-gate2-builder:trixie:
  Stage 1: Build instrumented home-companion + quackctl (-C profile-generate)
  Stage 2: Run representative training workloads (quackctl eval/tools/prompt,
           home-companion config/presence-probe, optional --sim-train 0 dB E2E)
  Stage 3: Merge .profraw with llvm-profdata and rebuild with
           -C profile-use + -C lto=<fat|thin> -C codegen-units=1

Options:
  --board <name>   Board profile under os/boards/<name>/board.env (default: thinksmart-view)
  --lto <fat|thin> LTO mode for Stage 3 final link (default: fat)
  --out <dir>      Output directory for final ARM64 artifacts (default: /tmp/quack-pgo-out)
  --sim-train      Also run headless 0 dB simulator E2E tour during Stage 2
  --dry-run        Print resolved Stage 1/2/3 pipeline plan without running Docker
  -h, --help       Show this help text
EOF
}

board="thinksmart-view"
lto_mode="fat"
out_dir="/tmp/quack-pgo-out"
sim_train=false
dry_run=false

while (( $# > 0 )); do
    case "$1" in
        --board)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            board="$2"
            shift 2
            ;;
        --lto)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            lto_mode="$2"
            shift 2
            ;;
        --out)
            [[ $# -ge 2 ]] || { usage >&2; exit 2; }
            out_dir="$2"
            shift 2
            ;;
        --sim-train)
            sim_train=true
            shift
            ;;
        --dry-run)
            dry_run=true
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'Unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$lto_mode" in
    fat|thin) ;;
    *)
        printf 'Invalid --lto value %q (expected fat or thin)\n' "$lto_mode" >&2
        exit 2
        ;;
esac

board_env="os/boards/${board}/board.env"
[[ -f "$board_env" ]] || {
    printf 'Missing board profile: %s\n' "$board_env" >&2
    exit 1
}

board_rustflags=${QUACK_BOARD_RUSTFLAGS:-}
if [[ -z "$board_rustflags" ]]; then
    board_rustflags=$(
        set -a
        # shellcheck disable=SC1090
        source "$board_env"
        printf '%s' "${CARGO_TARGET_RUSTFLAGS:-}"
    )
fi

cargo_cache=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
target_cache=${QUACK_PGO_TARGET_CACHE:-"/tmp/quack-target-pgo-${board}"}
webrtc_cache=${QUACK_WEBRTC_CACHE:-"$HOME/.cache/quack-webrtc-aarch64"}
prof_dir=${QUACK_PGO_PROF_DIR:-"/tmp/quack-pgo-prof-${board}"}
builder_image=${QUACK_BUILDER_IMAGE:-"quack-gate2-builder:trixie"}

qa_feature=
if "$sim_train"; then
    qa_feature=",quack/qa"
fi
features="quack/fbdev,quack/gpu,quack/webrtc-system${qa_feature}"

if "$dry_run"; then
    cat <<EOF
[dry-run] ARM64 PGO + LTO pipeline
  board            : ${board} (${board_env})
  builder image    : ${builder_image} (linux/arm64)
  board RUSTFLAGS  : ${board_rustflags:-<none>}
  lto mode         : -C lto=${lto_mode} -C codegen-units=1
  features         : ${features}
  cargo cache      : ${cargo_cache}
  target cache     : ${target_cache}
  webrtc cache     : ${webrtc_cache}
  profile dir      : ${prof_dir}
  output dir       : ${out_dir}
  sim train (0 dB) : ${sim_train}

Stage 1 (profile-generate):
  RUSTFLAGS="${board_rustflags} -C link-arg=-Wl,-rpath,\$ORIGIN -C link-arg=-fuse-ld=lld -C profile-generate=/pgo-prof"
  cargo build --locked --release -p quack -p quack-agent --bin quack --bin quackctl --no-default-features --features "${features}"

Stage 2 (profile training, LLVM_PROFILE_FILE=/pgo-prof/quack-%p-%m.profraw):
  /target/release/quackctl eval --compare-facade
  /target/release/quackctl prompt preview --mock-home --query "turn on kitchen light"
  /target/release/quackctl tools --mock-home --principal family
  /target/release/quack --version
  /target/release/quack --simulator --print-config >/dev/null
  /target/release/quack check-config --simulator
  /target/release/quack presence-probe --simulate --samples 5
  cargo test --locked --release -p character -- neon
  $(if "$sim_train"; then printf '%s' "QUACK_SIM_TARGET_CACHE=${target_cache} ./tools/quack-sim.sh e2e --skip-build"; fi)

Stage 3 (llvm-profdata merge + profile-use + LTO=${lto_mode}):
  llvm-profdata merge -o /pgo-prof/merged.profdata /pgo-prof/*.profraw
  RUSTFLAGS="${board_rustflags} -C link-arg=-Wl,-rpath,\$ORIGIN -C link-arg=-fuse-ld=lld -C profile-use=/pgo-prof/merged.profdata -C lto=${lto_mode} -C codegen-units=1"
  cargo build --locked --release -p quack -p quack-agent --bin quack --bin quackctl --no-default-features --features "${features}"
  install -> ${out_dir}/{quack,quackctl,libwebrtc-audio-processing-2.so.1,merged.profdata}
EOF
    exit 0
fi

mkdir -p "$prof_dir" "$out_dir"
if [[ "$CONTAINER_RT" == "container" ]]; then
    quack_ensure_apple_cache_volumes
    cargo_vol=${QUACK_CARGO_VOL:-quack-cargo}
    target_vol=${QUACK_PGO_TARGET_VOL:-${QUACK_TARGET_VOL:-quack-target}}
    webrtc_vol=${QUACK_WEBRTC_VOL:-quack-webrtc}
    rt_common=(
        run --rm -i --platform linux/arm64
        -c "${QUACK_CONTAINER_CPUS:-6}"
        -m "${QUACK_CONTAINER_MEM:-8G}"
        -v "$PWD:/work:ro"
        -v "$cargo_vol:/cargo"
        -v "$target_vol:/target"
        -v "$webrtc_vol:/webrtc-cache"
        -v "$prof_dir:/pgo-prof"
        -e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}"
        -e "CARGO_BUILD_JOBS=$(quack_default_build_jobs "$CONTAINER_RT")"
    )
else
    mkdir -p "$cargo_cache" "$target_cache" "$webrtc_cache"
    rt_common=(
        run --rm -i --platform linux/arm64
        -v "$PWD:/work:ro"
        -v "$cargo_cache:/cargo"
        -v "$target_cache:/target"
        -v "$webrtc_cache:/webrtc-cache"
        -v "$prof_dir:/pgo-prof"
    )
fi
rm -f -- "$prof_dir"/*.profraw "$prof_dir"/merged.profdata

run_stage1_and_2() {
    "$CONTAINER_RT" "${rt_common[@]}" \
        -w /work \
        -e CARGO_HOME=/cargo \
        -e CARGO_TARGET_DIR=/target \
        -e "OWNER=$(id -u):$(id -g)" \
        -e "QUACK_BOARD_RUSTFLAGS=$board_rustflags" \
        -e "QUACK_FEATURES=$features" \
        "$builder_image" bash -se <<'BUILDER'
set -euo pipefail

wap_lib="/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1"
if [[ ! -f "$wap_lib" ]]; then
    WEBRTC_WORK_DIR=/webrtc-cache/work WEBRTC_PREFIX=/webrtc-cache/prefix \
        CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
        bash /work/crates/audio/tools/build-webrtc-aarch64.sh
    chown -R "$OWNER" /webrtc-cache || true
fi

export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
export CXXFLAGS="-I/webrtc-cache/prefix/include"
export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include"

base_flags="${QUACK_BOARD_RUSTFLAGS:+$QUACK_BOARD_RUSTFLAGS }-C link-arg=-Wl,-rpath,\$ORIGIN"
if command -v ld.lld >/dev/null; then
    base_flags="$base_flags -C link-arg=-fuse-ld=lld"
fi

echo "==> [Stage 1/3] Building PGO-instrumented binaries (-C profile-generate)"
export RUSTFLAGS="$base_flags -C profile-generate=/pgo-prof"
cargo build --locked --release -p quack -p quack-agent \
    --bin quack --bin quackctl --no-default-features \
    --features "$QUACK_FEATURES"

echo "==> [Stage 2/3] Running ARM64 PGO training workloads"
export LLVM_PROFILE_FILE="/pgo-prof/quack-%p-%m.profraw"
export LD_LIBRARY_PATH="/webrtc-cache/prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export QUACK_DATA_DIR="/tmp/quack-pgo-train-data"
mkdir -p "$QUACK_DATA_DIR"

/target/release/quackctl eval --compare-facade >/dev/null
/target/release/quackctl prompt preview --mock-home --query "turn on kitchen light" >/dev/null
/target/release/quackctl tools --mock-home --principal family >/dev/null
/target/release/quack --version >/dev/null
/target/release/quack --simulator --print-config >/dev/null
/target/release/quack check-config --simulator >/dev/null
/target/release/quack presence-probe --simulate --samples 5 >/dev/null || true
cargo test --locked --release -p character -- neon >/dev/null

chown -R "$OWNER" /pgo-prof || true
BUILDER
}

run_stage1_and_2

if "$sim_train"; then
    echo "==> [Stage 2b/3] Running headless 0 dB simulator E2E training tour"
    sim_out=$(mktemp -d /tmp/quack-pgo-sim.XXXXXX)
    LLVM_PROFILE_FILE=/pgo-prof/sim-%p-%m.profraw \
        QUACK_SIM_TARGET_CACHE="$target_cache" \
        ./tools/quack-sim.sh e2e --skip-build --out "$sim_out" || {
        printf 'Warning: --sim-train tour returned non-zero (see %s)\n' "$sim_out" >&2
    }
    rm -rf -- "$sim_out"
fi

"$CONTAINER_RT" "${rt_common[@]}" \
    -v "$out_dir:/artifacts" \
    -w /work \
    -e CARGO_HOME=/cargo \
    -e CARGO_TARGET_DIR=/target \
    -e "OWNER=$(id -u):$(id -g)" \
    -e "QUACK_BOARD_RUSTFLAGS=$board_rustflags" \
    -e "QUACK_FEATURES=$features" \
    -e "QUACK_LTO=$lto_mode" \
    "$builder_image" bash -se <<'BUILDER'
set -euo pipefail

find_llvm_profdata() {
    local sysroot host_triple candidate
    sysroot=$(rustc --print sysroot)
    host_triple=$(rustc -vV | awk '/^host:/{print $2}')
    candidate="$sysroot/lib/rustlib/$host_triple/bin/llvm-profdata"
    if [[ -x "$candidate" ]]; then
        printf '%s' "$candidate"
        return 0
    fi
    if command -v llvm-profdata >/dev/null 2>&1; then
        command -v llvm-profdata
        return 0
    fi
    candidate=$(ls -1 /usr/bin/llvm-profdata* /usr/lib/llvm-*/bin/llvm-profdata* 2>/dev/null | sort -V | tail -n 1 || true)
    if [[ -n "$candidate" && -x "$candidate" ]]; then
        printf '%s' "$candidate"
        return 0
    fi
    return 1
}

llvm_profdata=$(find_llvm_profdata || true)
if [[ -z "$llvm_profdata" ]]; then
    echo "Attempting to install rustup llvm-tools for llvm-profdata..." >&2
    rustup component add llvm-tools >/dev/null 2>&1 || true
    llvm_profdata=$(find_llvm_profdata || true)
fi
if [[ -z "$llvm_profdata" ]]; then
    printf 'Error: llvm-profdata not found (install rustup component llvm-tools or llvm-19)\n' >&2
    exit 1
fi

shopt -s nullglob
profraws=(/pgo-prof/*.profraw)
(( ${#profraws[@]} > 0 )) || {
    printf 'Error: no .profraw files captured in /pgo-prof\n' >&2
    exit 1
}

echo "==> [Stage 3/3] Merging ${#profraws[@]} profile(s) with $llvm_profdata"
"$llvm_profdata" merge -o /pgo-prof/merged.profdata "${profraws[@]}"

export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
export CXXFLAGS="-I/webrtc-cache/prefix/include"
export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include"

base_flags="${QUACK_BOARD_RUSTFLAGS:+$QUACK_BOARD_RUSTFLAGS }-C link-arg=-Wl,-rpath,\$ORIGIN"
if command -v ld.lld >/dev/null; then
    base_flags="$base_flags -C link-arg=-fuse-ld=lld"
fi

echo "==> [Stage 3/3] Building PGO + LTO=${QUACK_LTO} release binaries"
export RUSTFLAGS="$base_flags -C profile-use=/pgo-prof/merged.profdata -C lto=${QUACK_LTO} -C codegen-units=1"
cargo build --locked --release -p quack -p quack-agent \
    --bin quack --bin quackctl --no-default-features \
    --features "$QUACK_FEATURES"

for bin in quack quackctl; do
    install -m 0755 "/target/release/$bin" "/artifacts/$bin"
    chown "$OWNER" "/artifacts/$bin"
    stat -c '%s' "/artifacts/$bin" |
        awk -v name="$bin" '{ printf "%s %.4f MiB (%d bytes)\n", name, $1 / 1048576, $1 }'
done
install -m 0644 /webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1 /artifacts/libwebrtc-audio-processing-2.so.1
install -m 0644 /pgo-prof/merged.profdata /artifacts/merged.profdata
chown "$OWNER" /artifacts/libwebrtc-audio-processing-2.so.1 /artifacts/merged.profdata
BUILDER

printf 'PGO + LTO (%s) artifacts ready in %s\n' "$lto_mode" "$out_dir"
