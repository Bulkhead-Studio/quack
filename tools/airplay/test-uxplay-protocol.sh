#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
UXPLAY_VERSION=v1.73.7
HOME_PATCH="$HERE/uxplay-1.73.7-home-companion.patch"
TRANSPORT_PATCH="$HERE/uxplay-1.73.7-transport.patch"
TRACK_DIR="$HERE/test-uxplay-protocol"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/quack-uxplay-proto.XXXXXX")
trap 'rm -rf -- "$WORK"' EXIT

if [[ -n "${UXPLAY_SRC_DIR:-}" ]]; then
    [[ -d "$UXPLAY_SRC_DIR/.git" ]] || {
        printf 'UXPLAY_SRC_DIR does not look like a git checkout: %s\n' "$UXPLAY_SRC_DIR" >&2
        exit 1
    }
    cp -a "$UXPLAY_SRC_DIR" "$WORK/uxplay"
else
    git -c advice.detachedHead=false clone -q --depth 1 -b "$UXPLAY_VERSION" \
        https://github.com/FDH2/UxPlay.git "$WORK/uxplay"
fi

cd "$WORK/uxplay"
git apply --check "$HOME_PATCH"
git apply "$HOME_PATCH"
git apply --check "$TRANSPORT_PATCH"
git apply "$TRANSPORT_PATCH"
git diff --check

CC_BIN=${CC:-cc}
PLIST_CFLAGS=()
PLIST_LIBS=()
if [[ -n "${LIBPLIST_PREFIX:-}" ]]; then
    PLIST_CFLAGS=("-I$LIBPLIST_PREFIX/include")
    PLIST_LIBS=("-L$LIBPLIST_PREFIX/lib" "-Wl,-rpath,$LIBPLIST_PREFIX/lib" "-lplist-2.0")
elif command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libplist-2.0; then
    read -r -a PLIST_CFLAGS <<<"$(pkg-config --cflags libplist-2.0)"
    read -r -a PLIST_LIBS <<<"$(pkg-config --libs libplist-2.0)"
elif command -v pkgconf >/dev/null 2>&1 && pkgconf --exists libplist-2.0; then
    read -r -a PLIST_CFLAGS <<<"$(pkgconf --cflags libplist-2.0)"
    read -r -a PLIST_LIBS <<<"$(pkgconf --libs libplist-2.0)"
else
    printf 'Neither LIBPLIST_PREFIX nor pkg-config libplist-2.0 found\n' >&2
    exit 1
fi

CRYPTO_CFLAGS=()
CRYPTO_LIBS=()
if [[ -n "${OPENSSL_PREFIX:-}" ]]; then
    CRYPTO_CFLAGS=("-I$OPENSSL_PREFIX/include")
    CRYPTO_LIBS=("-L$OPENSSL_PREFIX/lib" "-Wl,-rpath,$OPENSSL_PREFIX/lib" "-lcrypto")
elif command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libcrypto; then
    read -r -a CRYPTO_CFLAGS <<<"$(pkg-config --cflags libcrypto)"
    read -r -a CRYPTO_LIBS <<<"$(pkg-config --libs libcrypto)"
else
    for pfx in /opt/homebrew/opt/openssl@3 /usr/local/opt/openssl@3 /opt/homebrew/opt/openssl /usr/local/opt/openssl; do
        if [[ -d "$pfx/include" && -d "$pfx/lib" ]]; then
            CRYPTO_CFLAGS=("-I$pfx/include")
            CRYPTO_LIBS=("-L$pfx/lib" "-Wl,-rpath,$pfx/lib" "-lcrypto")
            break
        fi
    done
    if (( ${#CRYPTO_LIBS[@]} == 0 )); then
        CRYPTO_LIBS=("-lcrypto")
    fi
fi

EXTRA_LIBS=("-lpthread")
if [[ "$(uname -s)" != "Darwin" ]]; then
    EXTRA_LIBS+=("-lm")
    if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists avahi-compat-libdns_sd; then
        read -r -a DNSSD_CFLAGS <<<"$(pkg-config --cflags avahi-compat-libdns_sd)"
        read -r -a DNSSD_LIBS <<<"$(pkg-config --libs avahi-compat-libdns_sd)"
        PLIST_CFLAGS+=("${DNSSD_CFLAGS[@]}")
        EXTRA_LIBS+=("${DNSSD_LIBS[@]}")
    else
        EXTRA_LIBS+=("-ldl")
    fi
fi

COMMON_INC=("-Ilib" "-Ilib/llhttp" "-Ilib/playfair" "-I$TRACK_DIR" ${PLIST_CFLAGS[@]+"${PLIST_CFLAGS[@]}"} ${CRYPTO_CFLAGS[@]+"${CRYPTO_CFLAGS[@]}"})
COMMON_DEFS=("-DOPENSSL_API_COMPAT=0x10101000L" "-DNOHOLD")

SYNTAX_SRCS=(
    lib/airplay_video.c
    lib/byteutils.c
    lib/compat.c
    lib/crypto.c
    lib/dnssd.c
    lib/fairplay_playfair.c
    lib/http_request.c
    lib/http_response.c
    lib/httpd.c
    lib/logger.c
    lib/mirror_buffer.c
    lib/netutils.c
    lib/pairing.c
    lib/raop.c
    lib/raop_buffer.c
    lib/raop_ntp.c
    lib/raop_rtp.c
    lib/raop_rtp_mirror.c
    lib/srp.c
    lib/utils.c
)

for src in "${SYNTAX_SRCS[@]}"; do
    "$CC_BIN" -std=gnu11 -Wall -Wextra -fsyntax-only "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" -DPLIST_210 -DPLIST_230 "$src" 2>"$WORK/syntax.err" || {
        cat "$WORK/syntax.err" >&2
        exit 1
    }
done
"$CC_BIN" -std=gnu11 -Wall -Wextra -fsyntax-only "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" -DPLIST_210 lib/raop.c 2>"$WORK/syntax210.err" || {
    cat "$WORK/syntax210.err" >&2
    exit 1
}
"$CC_BIN" -std=gnu11 -Wall -Wextra -fsyntax-only "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" lib/raop.c 2>"$WORK/syntax200.err" || {
    cat "$WORK/syntax200.err" >&2
    exit 1
}

LIB_SRCS=(
    lib/airplay_video.c
    lib/byteutils.c
    lib/compat.c
    lib/crypto.c
    lib/fairplay_playfair.c
    lib/http_request.c
    lib/http_response.c
    lib/httpd.c
    lib/logger.c
    lib/mirror_buffer.c
    lib/netutils.c
    lib/pairing.c
    lib/raop_buffer.c
    lib/raop_ntp.c
    lib/raop_rtp.c
    lib/raop_rtp_mirror.c
    lib/srp.c
    lib/utils.c
    lib/playfair/hand_garble.c
    lib/playfair/modified_md5.c
    lib/playfair/omg_hax.c
    lib/playfair/playfair.c
    lib/playfair/sap_hash.c
)
LLHTTP_SRCS=(
    lib/llhttp/api.c
    lib/llhttp/http.c
    lib/llhttp/llhttp.c
)

build_and_run() {
    local mode=$1
    local obj_dir="$WORK/obj-$mode"
    local bin="$WORK/harness-$mode"
    local cflags=("-std=gnu11" "-Wall" "-Wextra" "-Wno-unused-parameter")
    local llhttp_flags=("-std=gnu11")
    local link_san=()

    if [[ "$mode" == "debug" ]]; then
        cflags+=("-O1" "-g" "-fsanitize=address,undefined" "-fno-omit-frame-pointer")
        llhttp_flags+=("-O1" "-g" "-fsanitize=address" "-fno-omit-frame-pointer")
        link_san=("-fsanitize=address,undefined")
    else
        cflags+=("-O2" "-DNDEBUG")
        llhttp_flags+=("-O2" "-DNDEBUG")
    fi

    mkdir -p "$obj_dir"
    local objs=()
    local idx=0
    for src in "${LIB_SRCS[@]}"; do
        local obj="$obj_dir/lib_${idx}.o"
        "$CC_BIN" "${cflags[@]}" "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" -DPLIST_210 -DPLIST_230 -c "$src" -o "$obj" 2>>"$WORK/build-$mode.err"
        objs+=("$obj")
        idx=$((idx + 1))
    done
    # Compile vendored llhttp without UBSan due to upstream ARM64 NEON __builtin_ctzll(0).
    for src in "${LLHTTP_SRCS[@]}"; do
        local obj="$obj_dir/llhttp_${idx}.o"
        "$CC_BIN" "${llhttp_flags[@]}" -Ilib/llhttp -c "$src" -o "$obj" 2>>"$WORK/build-$mode.err"
        objs+=("$obj")
        idx=$((idx + 1))
    done

    "$CC_BIN" "${cflags[@]}" "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" -DPLIST_210 -DPLIST_230 \
        -c "$TRACK_DIR/plist_track.c" -o "$obj_dir/plist_track.o"
    "$CC_BIN" "${cflags[@]}" "${COMMON_INC[@]}" "${COMMON_DEFS[@]}" -DPLIST_210 -DPLIST_230 \
        -c "$TRACK_DIR/harness.c" -o "$obj_dir/harness.o"

    "$CC_BIN" ${link_san[@]+"${link_san[@]}"} "$obj_dir/harness.o" "$obj_dir/plist_track.o" "${objs[@]}" \
        ${PLIST_LIBS[@]+"${PLIST_LIBS[@]}"} ${CRYPTO_LIBS[@]+"${CRYPTO_LIBS[@]}"} ${EXTRA_LIBS[@]+"${EXTRA_LIBS[@]}"} -o "$bin"

    UBSAN_OPTIONS="print_stacktrace=1:halt_on_error=1" \
        "$bin" >"$WORK/out-$mode.txt" 2>"$WORK/err-$mode.txt" || {
        cat "$WORK/err-$mode.txt" >&2
        cat "$WORK/out-$mode.txt" >&2
        exit 1
    }
    if [[ -s "$WORK/err-$mode.txt" ]]; then
        printf 'Unexpected stderr output in %s run:\n' "$mode" >&2
        cat "$WORK/err-$mode.txt" >&2
        exit 1
    fi
}

build_and_run debug
build_and_run release

if ! cmp -s "$WORK/out-debug.txt" "$WORK/out-release.txt"; then
    printf 'Debug and Release harness outputs differ!\n' >&2
    diff -u "$WORK/out-debug.txt" "$WORK/out-release.txt" >&2 || true
    exit 1
fi

cat "$WORK/out-debug.txt"
printf 'REPO_ROOT=%s\n' "$REPO" >/dev/null
