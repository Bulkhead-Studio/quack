#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan

set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck source=tools/lib/container-runtime.sh
source "$PWD/tools/lib/container-runtime.sh"

CONTAINER_RT=$(quack_detect_container_runtime)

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
    matrix=$(quack_realpath "$matrix")
    qa_mount=(-v "$matrix:/tmp/quack-qa-matrix")
fi
git_dir=$(git rev-parse --absolute-git-dir)
git_common_dir=$(git rev-parse --path-format=absolute --git-common-dir)
builder_image=${QUACK_BUILDER_IMAGE:-quack-gate2-builder:trixie}
cargo_cache=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
target_cache=${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target"}
sccache_cache=${QUACK_SCCACHE_CACHE:-"$HOME/.cache/quack-sccache"}
webrtc_cache=${QUACK_WEBRTC_CACHE:-"$HOME/.cache/quack-webrtc-aarch64"}
wake_bench_cache=${QUACK_WAKE_BENCH_DIR:-"$HOME/.cache/quack-wake-bench"}
wake_pack_dir=${QUACK_WAKE_PACK_DIR:-"$HOME/.cache/quack-wake-pack"}
ort_lib_dir=${QUACK_ORT_LIB_DIR:-"$wake_bench_cache/ort-1.28.2/onnxruntime-linux-aarch64-glibc2_17-Release-1.28.2/lib"}
if [[ -z "${QUACK_ORT_LIB_DIR:-}" && ! -f "$ort_lib_dir/libonnxruntime.so" && -f "$HOME/.cache/quack-speaker/lib/libonnxruntime.so" ]]; then
    ort_lib_dir="$HOME/.cache/quack-speaker/lib"
fi
if [[ "$CONTAINER_RT" == "container" ]]; then
    build_jobs=${CARGO_BUILD_JOBS:-1}
    no_sccache=${QUACK_NO_SCCACHE:-1}
    export QUACK_NO_SCCACHE="$no_sccache"
    quack_ensure_apple_cache_volumes
else
    build_jobs=${CARGO_BUILD_JOBS:-8}
    no_sccache=${QUACK_NO_SCCACHE:-0}
    export QUACK_NO_SCCACHE="$no_sccache"
    mkdir -p "$cargo_cache" "$target_cache" "$sccache_cache" "$webrtc_cache"
fi

tflm_mount=()
if [[ ! -f "$PWD/crates/wakeword/third_party/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
    primary_tp=$(dirname "$git_common_dir")/crates/wakeword/third_party
    if [[ -f "$primary_tp/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
        mkdir -p "$PWD/crates/wakeword/third_party"
        tflm_mount=(-v "$primary_tp:/work/crates/wakeword/third_party:ro")
    fi
fi

webrtc_mount=()
if [[ "$CONTAINER_RT" == "container" ]]; then
    webrtc_mount=(-v "${QUACK_WEBRTC_VOL:-quack-webrtc}:/webrtc-cache:ro")
elif [[ -d "$webrtc_cache/prefix/lib" ]]; then
    webrtc_mount=(-v "$webrtc_cache:/webrtc-cache:ro")
fi

wake_pack_mount=()
wake_pack_resolved=""
if [[ -f "$wake_pack_dir/tiny-encoder.int8.onnx" ]]; then
    wake_pack_resolved="$wake_pack_dir"
elif [[ -z "${QUACK_WAKE_PACK_DIR:-}" && -f "$PWD/out/whisper-wake/tiny-encoder.int8.onnx" ]]; then
    wake_pack_resolved="$PWD/out/whisper-wake"
elif [[ -f "$wake_bench_cache/models/whisper-tiny/tiny-encoder.int8.onnx" ]]; then
    mkdir -p "$wake_pack_dir/presets"
    install -m 0644 "$wake_bench_cache/models/whisper-tiny/tiny-encoder.int8.onnx" \
        "$wake_pack_dir/tiny-encoder.int8.onnx"
    if [[ "${QUACK_WAKE_PACK_AUTO_COMPILE:-1}" == "1" ]] \
        && [[ ! -s "$wake_pack_dir/presets/hey_quack.qwake" ]] \
        && [[ -f "$PWD/packaging/wake-pack/compile_whisper_wake_pack.py" ]] \
        && [[ -f "$wake_bench_cache/data/librispeech_test_other.parquet" ]] \
        && command -v uv >/dev/null 2>&1 && command -v say >/dev/null 2>&1; then
        uv run --with numpy --with onnxruntime --with pyarrow --with soundfile \
            python3 "$PWD/packaging/wake-pack/compile_whisper_wake_pack.py" \
            --encoder "$wake_pack_dir/tiny-encoder.int8.onnx" \
            --out-dir "$wake_pack_dir" \
            --bench-cache "$wake_bench_cache" >&2 || \
            printf 'Warning: WhisperWake probe auto-compile failed; mounted staged tiny-encoder.int8.onnx only\n' >&2
    fi
    wake_pack_resolved="$wake_pack_dir"
fi
if [[ -n "$wake_pack_resolved" ]]; then
    wake_pack_resolved=$(quack_realpath "$wake_pack_resolved")
    wake_pack_mount=(-v "$wake_pack_resolved:/wake-pack:ro")
fi

ort_lib_mount=()
if [[ -f "$ort_lib_dir/libonnxruntime.so" ]]; then
    ort_lib_resolved=$(quack_realpath "$ort_lib_dir")
    ort_lib_mount=(-v "$ort_lib_resolved:/ort-lib:ro")
fi

rt_args=()
extra_env=()
if [[ "$CONTAINER_RT" == "container" ]]; then
    rt_args=(
        run --rm -i --platform linux/arm64
        -c "${QUACK_CONTAINER_CPUS:-6}"
        -m "${QUACK_CONTAINER_MEM:-8G}"
        -v "$PWD:/work:ro"
        -v "${QUACK_CARGO_VOL:-quack-cargo}:/cargo"
        -v "$git_dir:/quack-git:ro"
        -v "$git_common_dir:/quack-git-common:ro"
        -v "${QUACK_TARGET_VOL:-quack-target}:/target"
    )
    if [[ "$no_sccache" != 1 ]]; then
        rt_args+=(-v "${QUACK_SCCACHE_VOL:-quack-sccache}:/sccache")
    fi
    extra_env=(-e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}")
else
    rt_args=(
        run --rm -i --platform linux/arm64
        -v "$PWD:/work:ro"
        -v "$cargo_cache:/cargo"
        -v "$git_dir:/quack-git:ro"
        -v "$git_common_dir:/quack-git-common:ro"
        -v "$target_cache:/target"
        -v "$sccache_cache:/sccache"
    )
fi

status=0
"$CONTAINER_RT" "${rt_args[@]}" \
    ${webrtc_mount[@]+"${webrtc_mount[@]}"} ${tflm_mount[@]+"${tflm_mount[@]}"} \
    ${wake_pack_mount[@]+"${wake_pack_mount[@]}"} ${ort_lib_mount[@]+"${ort_lib_mount[@]}"} \
    ${qa_mount[@]+"${qa_mount[@]}"} -w /work \
    -e "QUACK_FULL=$full" -e "QUACK_ARTIFACT_OWNER=$(id -u):$(id -g)" \
    -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e SCCACHE_DIR=/sccache \
    -e "CARGO_BUILD_JOBS=$build_jobs" -e "QUACK_NO_SCCACHE=$no_sccache" \
    -e "QUACK_CONTAINER_RT=$CONTAINER_RT" \
    -e GIT_DIR=/quack-git -e GIT_COMMON_DIR=/quack-git-common -e GIT_WORK_TREE=/work \
    -e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0=/work \
    ${extra_env[@]+"${extra_env[@]}"} \
    "$builder_image" bash -se <<'BUILDER' || status=$?
set -euo pipefail
export QUACK_0DB_QA=1
if [[ "${QUACK_CONTAINER_RT:-}" == container ]]; then
    source /work/tools/lib/container-runtime.sh
    quack_ensure_apple_target_headroom debug
fi

if [[ "${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then
    export RUSTC_WRAPPER=sccache
fi
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
EXTRA_WEBRTC=
if [[ -f "/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1" ]]; then
    export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
    export LD_LIBRARY_PATH="/webrtc-cache/prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export CXXFLAGS="-I/webrtc-cache/prefix/include"
    export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include"
    EXTRA_WEBRTC=",quack/webrtc-system"
fi
if [[ -d "/ort-lib" ]]; then
    export LD_LIBRARY_PATH="/ort-lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    if [[ -f "/ort-lib/libonnxruntime.so" ]]; then
        export QUACK_ORT_LIB="/ort-lib/libonnxruntime.so"
    fi
fi
if [[ -f "/wake-pack/tiny-encoder.int8.onnx" ]]; then
    export QUACK_WHISPER_WAKE_PACK="/wake-pack"
    export QUACK_WHISPER_WAKE_DIR="/wake-pack"
fi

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

check_video_player_c_tests() {
    if ! pkg-config --exists mpv gbm egl glesv2 libdrm; then
        echo "Video player tests require builder packages: libmpv-dev libgbm-dev libegl-dev libgles2-mesa-dev libdrm-dev" >&2
        return 1
    fi
    cc -O2 -Wall -Wextra -Werror -DQUACK_VIDEO_PLAYER_TEST \
        -o /tmp/quack-video-player-test tools/video/quack-video-player.c \
        -lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm || return 1
    /tmp/quack-video-player-test --test-audio-prebuffer
}

check check_video_player_c_tests
check ./tools/check-invariants.py
check ./tools/check-invariants.py --self-test
check ./tools/check-spdx.sh
check check_private

export QUACK_UI_QA_DIR=/target/quack-ui-qa
# Unified feature set (`fbdev,gpu,qa[,webrtc-system]`) avoids rebuilding quack/audio across stages.
UNIFIED_FEATURES="quack/fbdev,quack/gpu,quack/qa${EXTRA_WEBRTC}"
if command -v cargo-nextest >/dev/null; then
    check cargo nextest run --locked --no-fail-fast --build-jobs "${CARGO_BUILD_JOBS:-8}" -j "${CARGO_BUILD_JOBS:-8}" -p quack-agent
    check cargo nextest run --locked --no-fail-fast --build-jobs "${CARGO_BUILD_JOBS:-8}" -j 4 \
        --workspace --exclude quack-agent --no-default-features --features "$UNIFIED_FEATURES" \
        -E 'not binary(quack_visual_matrix) & not binary(quack_touch_navigation) & not binary(quack_voice_multiturn_e2e) & not binary(quack_voice_closed_loop_eval) & not binary(mesa_gles3_parity) & not binary(app_visibility) & not binary(sound_pcm_qa)'
    # Run fast virtual-clock voice closed-loop tests on EVERY default run (0 dB).
    check cargo nextest run --locked --no-fail-fast --build-jobs "${CARGO_BUILD_JOBS:-8}" -j 1 \
        -p quack --no-default-features --features "$UNIFIED_FEATURES" \
        --test quack_voice_closed_loop_eval -E 'test(/^fast_/)'
else
    check cargo test --locked --no-fail-fast -j "${CARGO_BUILD_JOBS:-8}" -p quack-agent -- --test-threads=8
    check cargo test --locked --no-fail-fast -j "${CARGO_BUILD_JOBS:-8}" \
        --workspace --exclude quack-agent --no-default-features --features "$UNIFIED_FEATURES" --lib --bins -- --test-threads=1
    # Run fast virtual-clock voice closed-loop tests on EVERY default run (0 dB).
    check cargo test --locked --no-fail-fast -j "${CARGO_BUILD_JOBS:-8}" \
        -p quack --no-default-features --features "$UNIFIED_FEATURES" \
        --test quack_voice_closed_loop_eval fast_ -- --test-threads=1
fi
if "$QUACK_FULL"; then
    check cargo test --locked --no-default-features --features "$UNIFIED_FEATURES" \
        --no-fail-fast -j "${CARGO_BUILD_JOBS:-8}" -p audio -p quack \
        --test spatial_eval_scorecard --test app_visibility --test sound_pcm_qa --test quack_visual_matrix \
        --test quack_touch_navigation --test quack_voice_multiturn_e2e --test quack_voice_closed_loop_eval -- --nocapture --test-threads=1
    chown -- "$QUACK_ARTIFACT_OWNER" /tmp/quack-qa-matrix/{manifest.json,[0-9][0-9]-*.png} 2>/dev/null || true
    chown -R -- "$QUACK_ARTIFACT_OWNER" /tmp/quack-qa-matrix/portrait 2>/dev/null || true
fi
exit "$failed"
BUILDER
if "$full"; then
    ./tools/qa-audit-screens.py "$matrix" || status=1
fi
exit "$status"
