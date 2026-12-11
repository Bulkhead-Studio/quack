#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Portable host container runtime and macOS/Linux CLI compatibility helpers.
# Supports Docker, rootless Podman, and the Apple `container` CLI.
# Must remain compatible with macOS /bin/bash 3.2 as well as Linux bash 5+.

if [[ "$(uname -s)" == "Darwin" ]]; then
    for _quack_bin_dir in /opt/homebrew/bin /usr/local/bin; do
        if [[ -d "$_quack_bin_dir" && ":$PATH:" != *":$_quack_bin_dir:"* ]]; then
            PATH="$_quack_bin_dir:$PATH"
        fi
    done
    export PATH
    unset _quack_bin_dir
fi

quack_default_build_jobs() {
    local rt=${1:-}
    if [[ "$rt" == "container" ]]; then
        printf '%s\n' "${CARGO_BUILD_JOBS:-1}"
    else
        printf '%s\n' "${CARGO_BUILD_JOBS:-8}"
    fi
}

quack_detect_container_runtime() {
    local requested=${QUACK_CONTAINER_RUNTIME:-}
    if [[ -n "$requested" ]]; then
        case "$requested" in
            docker|podman|container)
                command -v "$requested" >/dev/null 2>&1 || {
                    printf 'Requested QUACK_CONTAINER_RUNTIME=%s not found in PATH\n' "$requested" >&2
                    return 1
                }
                printf '%s\n' "$requested"
                return 0
                ;;
            *)
                printf 'Invalid QUACK_CONTAINER_RUNTIME=%s (expected docker, podman or container)\n' "$requested" >&2
                return 2
                ;;
        esac
    fi

    if [[ "$(uname -s)" == "Darwin" ]] && command -v container >/dev/null 2>&1; then
        printf 'container\n'
        return 0
    fi

    # An installed Docker client may have no access to the daemon socket.
    local rt
    for rt in docker podman; do
        if command -v "$rt" >/dev/null 2>&1 && quack_runtime_info "$rt" >/dev/null 2>&1; then
            printf '%s\n' "$rt"
            return 0
        fi
    done
    # Preserve the native Docker error when no working alternative is available.
    for rt in docker container; do
        if command -v "$rt" >/dev/null 2>&1; then
            printf '%s\n' "$rt"
            return 0
        fi
    done

    printf 'No Docker, Podman or Apple container CLI available in PATH\n' >&2
    return 1
}

quack_runtime_info() {
    if command -v timeout >/dev/null 2>&1; then
        timeout 3 "$1" info
    else
        "$1" info
    fi
}

quack_realpath() {
    python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$1"
}

quack_realpath_e() {
    python3 -c 'import os, sys; p = os.path.realpath(sys.argv[1]); sys.exit(0 if os.path.exists(p) else 1);' "$1" || {
        printf 'Path does not exist: %s\n' "$1" >&2
        return 1
    }
    quack_realpath "$1"
}

quack_stat_size() {
    if stat -c '%s' "$1" >/dev/null 2>&1; then
        stat -c '%s' "$1"
    else
        stat -f '%z' "$1"
    fi
}

quack_stat_sig() {
    if stat -c '%i:%y:%s' "$1" >/dev/null 2>&1; then
        stat -c '%i:%y:%s' "$1"
    else
        stat -f '%i:%m:%z' "$1"
    fi
}

quack_flock_nb() {
    local fd=$1
    if command -v flock >/dev/null 2>&1; then
        flock -n "$fd"
    else
        python3 -c 'import fcntl, sys; fcntl.flock(int(sys.argv[1]), fcntl.LOCK_EX | fcntl.LOCK_NB)' "$fd"
    fi
}

quack_ensure_apple_volume() {
    local name=$1
    local size=$2
    if ! container volume inspect "$name" >/dev/null 2>&1; then
        container volume create -s "$size" "$name" >/dev/null
    fi
}

quack_ensure_apple_cache_volumes() {
    quack_ensure_apple_volume "${QUACK_CARGO_VOL:-quack-cargo}" "${QUACK_CARGO_VOL_SIZE:-4G}"
    quack_ensure_apple_volume "${QUACK_TARGET_VOL:-quack-target}" "${QUACK_TARGET_VOL_SIZE:-16G}"
    if [[ "${QUACK_NO_SCCACHE:-1}" != 1 ]]; then
        quack_ensure_apple_volume "${QUACK_SCCACHE_VOL:-quack-sccache}" "${QUACK_SCCACHE_VOL_SIZE:-4G}"
    fi
    quack_ensure_apple_volume "${QUACK_WEBRTC_VOL:-quack-webrtc}" "${QUACK_WEBRTC_VOL_SIZE:-512M}"
}

quack_prune_target_debug() {
    local all_debug=${1:-false}
    if [[ "$all_debug" == true ]]; then
        rm -rf /target/debug
    else
        rm -rf /target/debug/build/quack-* /target/debug/build/quack_* \
            /target/debug/build/quack*/*/out \
            /target/debug/incremental /target/debug/deps/libquack* \
            /target/debug/deps/quack* /target/debug/deps/quack_* \
            /target/debug/quack /target/debug/quackctl \
            /target/release-canary /target/quack-ui-qa
    fi
}

quack_ensure_apple_target_headroom() {
    local keep_profile=${1:-debug}
    local min_free_mib=${2:-${QUACK_TARGET_MIN_FREE_MIB:-4096}}
    case "$keep_profile" in
        debug|release-canary|release) ;;
        *) keep_profile=debug ;;
    esac
    if [[ ! "$min_free_mib" =~ ^[0-9]+$ ]]; then
        min_free_mib=4096
    fi
    local min_kib=$(( min_free_mib * 1024 ))
    local avail_kib
    avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
    if [[ -n "${avail_kib:-}" ]] && (( avail_kib < min_kib )); then
        printf 'Pruning stale workspace debug artifacts on /target (%s MiB free < %s MiB)...\n' "$(( avail_kib / 1024 ))" "$min_free_mib"
        quack_prune_target_debug false
        avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
        if [[ "$keep_profile" != "debug" && -n "${avail_kib:-}" ]] && (( avail_kib < 3145728 )); then
            printf 'Pruning /target/debug (%s MiB free < 3072 MiB)...\n' "$(( avail_kib / 1024 ))"
            quack_prune_target_debug true
            avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
        fi
        if [[ "$keep_profile" == "release" && -n "${avail_kib:-}" ]] && (( avail_kib < 2097152 )); then
            printf 'Pruning /target/release-canary (%s MiB free < 2048 MiB)...\n' "$(( avail_kib / 1024 ))"
            rm -rf /target/release-canary
        fi
    fi
}

quack_container_image_exists() {
    local rt=$1
    local image=$2
    "$rt" image inspect "$image" >/dev/null 2>&1
}

quack_container_rm_force() {
    local rt=$1
    local name=$2
    if [[ "$rt" == "container" ]]; then
        container delete --force "$name" >/dev/null 2>&1 || true
    else
        "$rt" rm -f "$name" >/dev/null 2>&1 || true
    fi
}

quack_container_logs() {
    local rt=$1
    local name=$2
    "$rt" logs "$name"
}

quack_container_ps_prefix() {
    local rt=$1
    local prefix=$2
    if [[ "$rt" == "container" ]]; then
        container ls 2>/dev/null | awk -v p="$prefix" 'NR == 1 || index($1, p) == 1'
    else
        "$rt" ps --filter "name=^/${prefix}"
    fi
}
