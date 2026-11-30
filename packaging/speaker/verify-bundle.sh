#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
set -eu

if [ "$#" -ne 2 ] || [ ! -d "$1" ] || [ -L "$1" ] || [ ! -f "$2" ]; then
    echo "Usage: $0 <speaker-bundle-directory> <worker-source-file>" >&2
    exit 2
fi
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
source_hash=$(sha256sum < "$2" | cut -d' ' -f1)
cd -- "$1"

# Accept only this package's layout. Check the names before letting sha256sum
# parse a prebuilt manifest and reject symlinks, devices, and extra payloads.
expected=$(
    {
        cat <<'FILES'
SOURCES
SHA256SUMS
campplus.onnx
lib
lib/libonnxruntime.so
lib/libsherpa-onnx-c-api.so
licenses
licenses/campplus-APACHE-2.0
licenses/campplus-upstream-model-card.md
licenses/onnxruntime-MIT
licenses/onnxruntime-ThirdPartyNotices
licenses/onnxruntime-source-commit
licenses/pyannote-segmentation-3.0-MIT
licenses/quack-GPL-3.0
licenses/sherpa-dependencies
licenses/sherpa-onnx-APACHE-2.0
quack-speaker
segmentation.onnx
FILES
        awk '!/^#/ && NF == 3 {print "licenses/sherpa-dependencies/" $1}' \
            "$script_dir/sherpa-notices.lock"
    } | LC_ALL=C sort
)
actual=$(find . -mindepth 1 -printf '%P\n' | LC_ALL=C sort)
if [ "$actual" != "$expected" ] || [ -n "$(find . ! -type f ! -type d -print -quit)" ] ||
    [ -n "$(find . -perm /7000 -print -quit)" ] || [ ! -x quack-speaker ]; then
    echo "Unexpected files or non-executable worker in speaker bundle." >&2
    exit 1
fi
manifest=$(sed -nE 's/^[0-9a-f]{64}  ([a-zA-Z0-9._/-]+)$/\1/p' SHA256SUMS)
listed=$(printf '%s\n' "$manifest" | LC_ALL=C sort)
required=$(find . -type f ! -path ./SHA256SUMS -printf '%P\n' | LC_ALL=C sort)
if [ "$listed" != "$required" ] || [ "$(awk 'END { print NR }' SHA256SUMS)" -ne "$(printf '%s\n' "$manifest" | wc -l)" ]; then
    echo "The speaker checksum manifest must cover the exact payload." >&2
    exit 1
fi
sha256sum --check --strict --quiet SHA256SUMS
if ! grep -Fqx "$source_hash  quack-speaker.c  local-source" SOURCES; then
    echo "The speaker bundle must be built from the release's worker source." >&2
    exit 1
fi

# SHA256SUMS also validates the build-specific executable, which must be
# supplied by a trusted builder. Third-party bytes must match our source pins.
sha256sum --check --strict --quiet <<'ASSETS'
53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b  campplus.onnx
220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079  segmentation.onnx
cfc800d4438f15e8d9017521326776ca7117d8783cb847ccccc2fc61ac4d540f  lib/libonnxruntime.so
8e7deb7c9ffbf51193ae08acb1346e9afb20e23044892fa5ef65a391e5918bb8  lib/libsherpa-onnx-c-api.so
ASSETS
# ELF64 / little-endian / EM_AARCH64 (ELF header begins at byte 0).
header=$(od -An -v -tx1 -N20 quack-speaker | tr -d '[:space:]')
case "$header" in
    7f454c460201????????????????????????b700) ;;
    *) echo "Speaker executable is not Linux ARM64 ELF." >&2; exit 1 ;;
esac
