#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Portable host container runtime and macOS/Linux CLI compatibility helpers.
# Supports Docker (Linux) and Apple `container` CLI (macOS ARM64) cleanly.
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

quack_detect_container_runtime() {
    local requested=${QUACK_CONTAINER_RUNTIME:-}
    if [[ -n "$requested" ]]; then
        case "$requested" in
            docker|container)
                command -v "$requested" >/dev/null 2>&1 || {
                    printf 'Requested QUACK_CONTAINER_RUNTIME=%s not found in PATH\n' "$requested" >&2
                    return 1
                }
                printf '%s\n' "$requested"
                return 0
                ;;
            *)
                printf 'Invalid QUACK_CONTAINER_RUNTIME=%s (expected docker or container)\n' "$requested" >&2
                return 2
                ;;
        esac
    fi

    if [[ "$(uname -s)" == "Darwin" ]]; then
        if command -v container >/dev/null 2>&1; then
            printf 'container\n'
            return 0
        fi
        if command -v docker >/dev/null 2>&1; then
            printf 'docker\n'
            return 0
        fi
    else
        if command -v docker >/dev/null 2>&1; then
            printf 'docker\n'
            return 0
        fi
        if command -v container >/dev/null 2>&1; then
            printf 'container\n'
            return 0
        fi
    fi

    printf 'Neither docker nor Apple container CLI is available in PATH\n' >&2
    return 1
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
        container volume create --size "$size" "$name" >/dev/null
    fi
}

quack_ensure_apple_cache_volumes() {
    quack_ensure_apple_volume "${QUACK_CARGO_VOL:-quack-cargo}" "${QUACK_CARGO_VOL_SIZE:-4G}"
    quack_ensure_apple_volume "${QUACK_TARGET_VOL:-quack-target}" "${QUACK_TARGET_VOL_SIZE:-16G}"
    quack_ensure_apple_volume "${QUACK_SCCACHE_VOL:-quack-sccache}" "${QUACK_SCCACHE_VOL_SIZE:-4G}"
    quack_ensure_apple_volume "${QUACK_WEBRTC_VOL:-quack-webrtc}" "${QUACK_WEBRTC_VOL_SIZE:-512M}"
}

quack_container_image_exists() {
    local rt=$1
    local image=$2
    if [[ "$rt" == "container" ]]; then
        container image inspect "$image" >/dev/null 2>&1
    else
        docker image inspect "$image" >/dev/null 2>&1
    fi
}

quack_container_rm_force() {
    local rt=$1
    local name=$2
    if [[ "$rt" == "container" ]]; then
        container delete --force "$name" >/dev/null 2>&1 || true
    else
        docker rm -f "$name" >/dev/null 2>&1 || true
    fi
}

quack_container_logs() {
    local rt=$1
    local name=$2
    if [[ "$rt" == "container" ]]; then
        container logs "$name"
    else
        docker logs "$name"
    fi
}

quack_container_ps_prefix() {
    local rt=$1
    local prefix=$2
    if [[ "$rt" == "container" ]]; then
        container ls 2>/dev/null | awk -v p="$prefix" 'NR == 1 || index($1, p) == 1'
    else
        docker ps --filter "name=^/${prefix}"
    fi
}
