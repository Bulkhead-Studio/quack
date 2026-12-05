#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
set -euo pipefail
umask 022

if [[ $# != 1 || $(uname -m) != aarch64 ]]; then
    echo "Usage on Linux ARM64: $0 <new-output-directory>" >&2
    exit 2
fi
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$script_dir/../.." && pwd)
dest=$(realpath -ms -- "$1")
if [[ -e "$dest" || -L "$dest" || ! -d $(dirname -- "$dest") ]]; then
    echo "Output must be a new directory with an existing parent." >&2
    exit 2
fi
scratch=$(mktemp -d --tmpdir="$(dirname -- "$dest")" .quack-speaker.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
cd -- "$scratch"

fetch() {
    local output=$1 hash=$2 url=$3
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 2 --max-time 180 \
        -o "$output" "$url"
    printf '%s  %s\n' "$hash" "$output" | sha256sum -c -
    printf '%s  %s  %s\n' "$hash" "$output" "$url" >> bundle/SOURCES
}

mkdir -p bundle/lib bundle/licenses/sherpa-dependencies
install -m 0644 "$repo/tools/speaker/quack-speaker.c" quack-speaker.c
printf '%s  quack-speaker.c  local-source\n' "$(sha256sum < quack-speaker.c | cut -d' ' -f1)" > bundle/SOURCES
sherpa_repo=https://github.com/k2-fsa/sherpa-onnx
sherpa_version=v2.0.3
sherpa_build=sherpa-onnx-${sherpa_version}-linux-aarch64-shared-cpu-lib
sherpa_raw=https://raw.githubusercontent.com/k2-fsa/sherpa-onnx/${sherpa_version}
ort_build=onnxruntime-linux-aarch64-glibc2_17-Release-1.28.2
campplus_card='https://modelscope.cn/api/v1/models/iic/speech_campplus_sv_zh_en_16k-common_advanced/repo?Revision=v1.0.0&FilePath=README.md'
segment_build=sherpa-onnx-pyannote-segmentation-3-0

fetch "${sherpa_build}.tar.bz2" e67c22b1d06a20cd5e1577d14be2d80d9be7cf555dc0732b9af3dbc37843a5dc \
    "$sherpa_repo/releases/download/$sherpa_version/${sherpa_build}.tar.bz2"
fetch c-api.h 1f738de63a206328253ff471edda96b011fa1bd6f2a028f82967a7761abc2edd \
    "$sherpa_raw/sherpa-onnx/c-api/c-api.h"
fetch bundle/licenses/sherpa-onnx-APACHE-2.0 cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30 \
    "$sherpa_raw/LICENSE"
fetch "${ort_build}.zip" 28083273643f40fa6477ef9d53986fe216304710c4b1c743b217a4effd016339 \
    "https://github.com/csukuangfj/onnxruntime-libs/releases/download/v1.28.2/${ort_build}.zip"
fetch bundle/campplus.onnx 53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b \
    "$sherpa_repo/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx"
fetch bundle/licenses/campplus-upstream-model-card.md 5cc4c68f2f5afc255564493686f2a22370ac86f86ba02117989fc5a39a6aff0a \
    "$campplus_card"
fetch "${segment_build}.tar.bz2" 24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488 \
    "$sherpa_repo/releases/download/speaker-segmentation-models/${segment_build}.tar.bz2"

while read -r name hash url; do
    if [[ "$name" == \#* ]]; then
        continue
    fi
    fetch "bundle/licenses/sherpa-dependencies/$name" "$hash" "$url"
done < "$script_dir/sherpa-notices.lock"

tar -xjf "${sherpa_build}.tar.bz2"
tar -xjf "${segment_build}.tar.bz2" "$segment_build/model.onnx" "$segment_build/LICENSE"
if command -v unzip >/dev/null 2>&1; then
    unzip -q "${ort_build}.zip"
else
    python3 -m zipfile -e "${ort_build}.zip" .
fi
cmp -- "$sherpa_build/lib/libonnxruntime.so" "$ort_build/lib/libonnxruntime.so"
install -m 0644 "$sherpa_build/lib/libsherpa-onnx-c-api.so" "$ort_build/lib/libonnxruntime.so" bundle/lib/
install -m 0644 "$repo/LICENSE" bundle/licenses/quack-GPL-3.0
install -m 0644 "$ort_build/LICENSE" bundle/licenses/onnxruntime-MIT
install -m 0644 "$ort_build/ThirdPartyNotices.txt" bundle/licenses/onnxruntime-ThirdPartyNotices
install -m 0644 "$ort_build/GIT_COMMIT_ID" bundle/licenses/onnxruntime-source-commit
install -m 0644 bundle/licenses/sherpa-onnx-APACHE-2.0 bundle/licenses/campplus-APACHE-2.0
install -m 0644 "$segment_build/LICENSE" bundle/licenses/pyannote-segmentation-3.0-MIT
install -m 0644 "$segment_build/model.onnx" bundle/segmentation.onnx

"${CC:-cc}" -O2 -Wall -Wextra -Werror -std=c11 \
    -I . -I "$ort_build/include" quack-speaker.c -L bundle/lib \
    '-Wl,-rpath,$ORIGIN/lib' -Wl,-z,relro,-z,now \
    -lsherpa-onnx-c-api -lonnxruntime -lm -o bundle/quack-speaker
(
    cd bundle
    sha256sum SOURCES quack-speaker campplus.onnx segmentation.onnx lib/*.so > SHA256SUMS
    find licenses -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >> SHA256SUMS
)
chmod 0755 bundle
mv -T --no-clobber -- bundle "$dest"
if [[ -d bundle ]]; then
    echo "Output already exists." >&2
    exit 2
fi
printf 'Built %s/quack-speaker\n' "$dest"
