#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Reproducible builder for the zero-training multilingual Open-Vocabulary wake pack
# (`ZIPA-small-crctc-multi-lang-int8`, CC-BY-4.0, Zhu et al., ACL 2025).
#
# Installs into `<output-dir>` (typically `/opt/quack/wakewords/zipa`), where Quack's
# `wakeword::find_zipa_model` discovers `model.int8.onnx` automatically and runs via
# the existing `/opt/quack/speaker/lib/libonnxruntime.so` (`dlopen`, zero link deps).

set -euo pipefail
umask 022

if [[ $# != 1 ]]; then
    echo "Usage: $0 <new-output-directory>" >&2
    exit 2
fi

dest=$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$1")
parent=$(dirname -- "$dest")
if [[ -e "$dest" || -L "$dest" || ! -d "$parent" ]]; then
    echo "Output must be a new directory with an existing parent." >&2
    exit 2
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha_cmd=(sha256sum)
else
    sha_cmd=(shasum -a 256)
fi

scratch=$(mktemp -d "$parent/.quack-zipa.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
cd -- "$scratch"

pkg="sherpa-onnx-zipa-small-crctc-multi-lang-int8-2026-02-12"
url="https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/${pkg}.tar.bz2"
archive_sha="2f8bae9c638dc828231ccc49a806bc7684c5b3d0c1e40893266789ecd88b8e0a"
model_sha="d22fa851fccab37d19dd04f3adf40bbccd984cba66efffbe1d29c431ce24e61a"
tokens_sha="f8e042a0c9130532b22d03ec7cae2f75a23fbec70c450c31a8efb51787b2b8fe"

curl --proto '=https' --proto-redir '=https' -fsSL --retry 2 --max-time 300 \
    -o "${pkg}.tar.bz2" "$url"

# Authenticate archive SHA-256 strictly BEFORE invoking tar.
printf '%s  %s.tar.bz2\n' "$archive_sha" "$pkg" | "${sha_cmd[@]}" -c -

tar -xjf "${pkg}.tar.bz2" "${pkg}/model.int8.onnx" "${pkg}/tokens.txt" "${pkg}/README.md"

printf '%s  %s/model.int8.onnx\n' "$model_sha" "$pkg" | "${sha_cmd[@]}" -c -
printf '%s  %s/tokens.txt\n' "$tokens_sha" "$pkg" | "${sha_cmd[@]}" -c -

mkdir -p bundle/licenses
install -m 0644 "${pkg}/model.int8.onnx" bundle/model.int8.onnx
install -m 0644 "${pkg}/tokens.txt" bundle/tokens.txt
install -m 0644 "${pkg}/README.md" bundle/licenses/zipa-README.md

cat > bundle/licenses/ATTRIBUTION.txt <<'EOF'
Model: zipa-small-crctc-multi-lang-int8 (sherpa-onnx export 2026-02-12)
Upstream: https://github.com/lingjzhu/zipa
Checkpoint: https://huggingface.co/anyspeech/zipa-small-crctc-500k
Paper: Jian Zhu et al., "ZIPA: A Family of Efficient Models for Multilingual Phone Recognition" (ACL 2025)
License: CC-BY-4.0 (https://creativecommons.org/licenses/by/4.0/)
EOF

printf '%s  %s.tar.bz2  %s\n' "$archive_sha" "$pkg" "$url" > bundle/SOURCES
printf '%s  model.int8.onnx  extracted\n' "$model_sha" >> bundle/SOURCES
printf '%s  tokens.txt  extracted\n' "$tokens_sha" >> bundle/SOURCES

(
    cd bundle
    "${sha_cmd[@]}" SOURCES model.int8.onnx tokens.txt licenses/zipa-README.md licenses/ATTRIBUTION.txt > SHA256SUMS
)

chmod 0755 bundle
mv -n -- bundle "$dest"
[[ -f "$dest/model.int8.onnx" ]] || { echo "Failed to move bundle into $dest" >&2; exit 1; }
printf 'Built %s/model.int8.onnx\n' "$dest"
