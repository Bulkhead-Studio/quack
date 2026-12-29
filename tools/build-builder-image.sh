#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Build the reproducible Debian 13 (trixie) linux/arm64 builder & 0 dB simulator
# container image (`quack-gate2-builder:trixie`) used by `quack-cargo.sh`,
# `quack-sim.sh`, `verify-release.sh`, `test-gpu-gles3.sh`, and `quack-eval.py`.

set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

# shellcheck source=tools/lib/container-runtime.sh
source "$REPO_ROOT/tools/lib/container-runtime.sh"

DOCKERFILE="$REPO_ROOT/tools/docker/quack-gate2-builder.Dockerfile"
IMAGE_TAG=${QUACK_BUILDER_IMAGE:-quack-gate2-builder:trixie}
PLATFORM=${QUACK_BUILDER_PLATFORM:-linux/arm64}
BASE_IMAGE=${QUACK_BUILDER_BASE_IMAGE:-rust:1-trixie}
NO_CACHE=0
PULL=0
DRY_RUN=0
SKIP_SMOKE=0

usage() {
    cat <<'EOF'
Usage: ./tools/build-builder-image.sh [options]

Build the Debian 13 (trixie) linux/arm64 builder image (`quack-gate2-builder:trixie`).

Options:
  --tag <image>        Output image tag (default: $QUACK_BUILDER_IMAGE or quack-gate2-builder:trixie)
  --platform <plat>    Target platform (default: linux/arm64)
  --base <image>       Base Rust image (default: rust:1-trixie)
  --no-cache           Rebuild all layers without cache
  --pull               Always pull a newer base image
  --skip-smoke         Skip post-build toolchain/pkg-config smoke test
  --dry-run            Print the resolved build command without executing it
  -h, --help           Show this help text
EOF
}

while (( $# > 0 )); do
    case "$1" in
        --tag) IMAGE_TAG=$2; shift 2 ;;
        --tag=*) IMAGE_TAG=${1#*=}; shift ;;
        --platform) PLATFORM=$2; shift 2 ;;
        --platform=*) PLATFORM=${1#*=}; shift ;;
        --base) BASE_IMAGE=$2; shift 2 ;;
        --base=*) BASE_IMAGE=${1#*=}; shift ;;
        --no-cache) NO_CACHE=1; shift ;;
        --pull) PULL=1; shift ;;
        --skip-smoke) SKIP_SMOKE=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown argument: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

[[ -f "$DOCKERFILE" ]] || { printf 'Missing Dockerfile: %s\n' "$DOCKERFILE" >&2; exit 1; }

CONTAINER_RT=$(quack_detect_container_runtime)

if [[ "$(uname -s)" == "Linux" && "$PLATFORM" == "linux/arm64" && "$(uname -m)" != "aarch64" ]]; then
    if [[ ! -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ]]; then
        printf 'Error: building %s on %s requires qemu-aarch64 binfmt_misc support.\n' "$PLATFORM" "$(uname -m)" >&2
        printf 'Install qemu-user-static + qemu-user-static-binfmt (or run tonistiigi/binfmt --install arm64).\n' >&2
        exit 1
    fi
fi

extra_flags=()
if [[ "$NO_CACHE" == "1" ]]; then
    extra_flags+=(--no-cache)
fi
if [[ "$PULL" == "1" ]]; then
    extra_flags+=(--pull)
fi

build_cmd=()
if [[ "$CONTAINER_RT" == "docker" ]] && docker buildx version >/dev/null 2>&1; then
    build_cmd=(
        docker buildx build
        --platform "$PLATFORM"
        --load
        --build-arg "BASE_IMAGE=$BASE_IMAGE"
        -f "$DOCKERFILE"
        -t "$IMAGE_TAG"
        ${extra_flags[@]+"${extra_flags[@]}"}
        "$REPO_ROOT/tools/docker"
    )
elif [[ "$CONTAINER_RT" == "container" ]]; then
    build_cmd=(
        container build
        --arch arm64
        --os linux
        --build-arg "BASE_IMAGE=$BASE_IMAGE"
        -f "$DOCKERFILE"
        -t "$IMAGE_TAG"
        ${extra_flags[@]+"${extra_flags[@]}"}
        "$REPO_ROOT/tools/docker"
    )
else
    build_cmd=(
        "$CONTAINER_RT" build
        --platform "$PLATFORM"
        --build-arg "BASE_IMAGE=$BASE_IMAGE"
        -f "$DOCKERFILE"
        -t "$IMAGE_TAG"
        ${extra_flags[@]+"${extra_flags[@]}"}
        "$REPO_ROOT/tools/docker"
    )
fi

printf '==> Runtime: %s | Image: %s (%s) | Base: %s\n' "$CONTAINER_RT" "$IMAGE_TAG" "$PLATFORM" "$BASE_IMAGE"
if [[ "$DRY_RUN" == "1" ]]; then
    printf 'DRY-RUN:'
    printf ' %q' "${build_cmd[@]}"
    printf '\n'
    exit 0
fi

"${build_cmd[@]}"

if [[ "$SKIP_SMOKE" != "1" ]]; then
    printf '==> Verifying %s toolchain and libraries...\n' "$IMAGE_TAG"
    "$CONTAINER_RT" run --rm --platform "$PLATFORM" "$IMAGE_TAG" bash -euo pipefail -c '
        echo "arch=$(uname -m)"
        rustc --version
        cargo --version
        mold --version
        sccache --version
        pkg-config --exists mpv gbm egl glesv2 libdrm alsa libudev xkbcommon opus sqlite3 openssl
        python3 -c "import PIL, numpy; print(\"python3 PIL+numpy ok\")"
    '
fi

printf '==> Built and verified %s (%s)\n' "$IMAGE_TAG" "$PLATFORM"
