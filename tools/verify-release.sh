#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
    ''|--full) ;;
    -h|--help) printf 'Usage: %s [--full]\n' "$0"; exit 0 ;;
    *) printf 'Usage: %s [--full]\n' "$0" >&2; exit 2 ;;
esac
(( $# <= 1 )) || exit 2

full=false
qa_mount=()
if [[ ${1:-} == --full ]]; then
    full=true
    matrix=${QUACK_QA_MATRIX_DIR:-/tmp/quack-qa-matrix}
    install -d -m 0700 "$matrix"
    matrix=$(realpath -- "$matrix")
    qa_mount=(-v "$matrix:/tmp/quack-qa-matrix")
fi
git_dir=$(git rev-parse --absolute-git-dir)
git_common_dir=$(git rev-parse --path-format=absolute --git-common-dir)
cargo_cache=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
target_cache=${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target"}
mkdir -p "$cargo_cache" "$target_cache"
status=0
docker run --rm -i --platform linux/arm64 \
    -v "$PWD:/work:ro" -v "$cargo_cache:/cargo" \
    -v "$git_dir:/quack-git:ro" -v "$git_common_dir:/quack-git-common:ro" \
    -v "$target_cache:/target" "${qa_mount[@]}" -w /work \
    -e "QUACK_FULL=$full" -e "QUACK_ARTIFACT_OWNER=$(id -u):$(id -g)" \
    -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
    -e GIT_DIR=/quack-git -e GIT_COMMON_DIR=/quack-git-common -e GIT_WORK_TREE=/work \
    -e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0=/work \
    quack-gate2-builder:trixie bash -se <<'BUILDER' || status=$?
set -euo pipefail

failed=0
check() {
    if ! "$@"; then
        printf 'Release check failed: %s\n' "$*" >&2
        failed=1
    fi
}

reject_pattern() {
    local status
    if grep -nIEr -- "$1" "$2"; then
        printf 'Banned pattern in %s\n' "$2" >&2
        return 1
    else
        status=$?
        [ "$status" -eq 1 ]
    fi
}

check_private() {
    local output
    if output=$(./tools/check-private.sh); then
        printf '%s\n' "$output"
    else
        # Report locations without copying matched private values into build logs.
        printf '%s\n' "$output" | cut -d: -f1,2
        return 1
    fi
}

check reject_pattern 'let _ = .*invoke_sync' crates/home-companion/src/quack_bridge.rs
check reject_pattern 'TV code: 482-910' crates/spike-ui/ui/
check reject_pattern 'satellite:[[:space:]]*true' crates/spike-ui/ui/design/quack-components.slint
check ./tools/check-spdx.sh
check check_private

export LD_LIBRARY_PATH="/work/crates/spike-native/third_party/vosk/aarch64${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export QUACK_UI_QA_DIR=/target/quack-ui-qa
# The workspace includes wall-clock latency checks alongside CPU-intensive renders.
check cargo test --locked --no-fail-fast --workspace --no-default-features --features home-companion/fbdev -- --test-threads=1
if "$QUACK_FULL"; then
    check cargo test --locked --no-default-features --features home-companion/fbdev,home-companion/qa \
        --no-fail-fast -p audio -p home-companion --test app_visibility --test sound_pcm_qa --test quack_visual_matrix \
        --test quack_touch_navigation --test quack_voice_multiturn_e2e -- --nocapture --test-threads=1
    chown -- "$QUACK_ARTIFACT_OWNER" /tmp/quack-qa-matrix/{manifest.json,[0-9][0-9]-*.png} 2>/dev/null || true
    chown -R -- "$QUACK_ARTIFACT_OWNER" /tmp/quack-qa-matrix/portrait 2>/dev/null || true
fi
exit "$failed"
BUILDER
if "$full"; then
    ./tools/qa-audit-screens.py "$matrix" || status=1
fi
exit "$status"
