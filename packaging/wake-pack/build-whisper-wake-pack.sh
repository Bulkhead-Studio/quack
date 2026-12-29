#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Reproducible builder for the 12 MB MIT WhisperWake pack (`whisper-tiny` INT8 encoder +
# compiled `.qwake` hyperplanes + `neg_bank.qnb1` quantized background bank).
#
# Installs into `<output-dir>` (typically `/usr/share/quack/wakewords/whisper-wake`), where
# Quack's `wakeword::find_whisper_wake_pack` discovers `tiny-encoder.int8.onnx` and `presets/*.qwake`
# automatically and runs via the existing `/opt/quack/speaker/lib/libonnxruntime.so` (`dlopen`).

set -euo pipefail
umask 022

if [[ $# -lt 1 || $# -gt 2 ]]; then
    echo "Usage: $0 <new-output-directory> [--skip-compile]" >&2
    exit 2
fi

dest=$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$1")
skip_compile=0
if [[ "${2:-}" == "--skip-compile" ]]; then
    skip_compile=1
elif [[ $# == 2 ]]; then
    echo "Unknown option: $2" >&2
    exit 2
fi

parent=$(dirname -- "$dest")
if [[ -e "$dest" || -L "$dest" || ! -d "$parent" ]]; then
    echo "Output must be a new directory with an existing parent." >&2
    exit 2
fi

script_dir=$(cd -- "$(dirname -- "$0")" && pwd)

if command -v sha256sum >/dev/null 2>&1; then
    sha_cmd=(sha256sum)
else
    sha_cmd=(shasum -a 256)
fi

scratch=$(mktemp -d "$parent/.quack-whisper-wake.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
cd -- "$scratch"

pkg="sherpa-onnx-whisper-tiny"
url="https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/${pkg}.tar.bz2"
archive_sha="c46116994e539aa165266d96b325252728429c12535eb9d8b6a2b10f129e66b1"
encoder_sha="d24fb083ae3b1041fc24e97971d60e280c9342201fbb67b0ab428a8b4a51a434"

curl --proto '=https' --proto-redir '=https' -fsSL --retry 2 --max-time 300 \
    -o "${pkg}.tar.bz2" "$url"

# Authenticate archive SHA-256 strictly BEFORE invoking tar.
printf '%s  %s.tar.bz2\n' "$archive_sha" "$pkg" | "${sha_cmd[@]}" -c -

tar -xjf "${pkg}.tar.bz2" "${pkg}/tiny-encoder.int8.onnx"
printf '%s  %s/tiny-encoder.int8.onnx\n' "$encoder_sha" "$pkg" | "${sha_cmd[@]}" -c -

mkdir -p bundle/licenses bundle/presets
install -m 0644 "${pkg}/tiny-encoder.int8.onnx" bundle/tiny-encoder.int8.onnx

cat > bundle/licenses/ATTRIBUTION.txt <<'EOF'
Model: whisper-tiny INT8 ONNX encoder (sherpa-onnx export)
Upstream: https://github.com/openai/whisper
Export: https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models
Paper: Alec Radford et al., "Robust Speech Recognition via Large-Scale Weak Supervision" (ICML 2023)
License: MIT (https://opensource.org/licenses/MIT)

Model: presets/hey_quack.qwake (packaging/wake-pack/train_hey_quack.py)
Trained exclusively on open-licensed speech from Piper voices built on LibriTTS-R, VCTK, ARU, Alba, and
Hi-Fi TTS Cori (CC BY 4.0) plus CC0 / Public Domain English and Russian voices (Joe, Kristin, Denis, Dmitri),
and on open-licensed background audio from FLEURS and LibriSpeech (CC BY 4.0) plus MUSAN FreeSound,
SoundBible, and RFM subsets (Public Domain / CC BY 3.0; OpenSLR SLR17 CC BY 4.0).
Every source with its licence: licenses/hey_quack.sources.json
EOF
install -m 0644 "$script_dir/hey_quack.sources.json" bundle/licenses/hey_quack.sources.json

if [[ "$skip_compile" == 0 ]]; then
    if command -v uv >/dev/null 2>&1; then
        uv run --with numpy --with onnxruntime --with pyarrow --with soundfile \
            python3 "$script_dir/compile_whisper_wake_pack.py" \
            --encoder "$scratch/bundle/tiny-encoder.int8.onnx" \
            --out-dir "$scratch/bundle"
        uv run --with numpy --with scipy --with onnxruntime --with pyarrow --with soundfile \
            python3 "$script_dir/compile_whisper_probes.py" \
            --encoder "$scratch/bundle/tiny-encoder.int8.onnx" \
            --out-dir "$scratch/bundle"
    else
        python3 "$script_dir/compile_whisper_wake_pack.py" \
            --encoder "$scratch/bundle/tiny-encoder.int8.onnx" \
            --out-dir "$scratch/bundle"
        python3 "$script_dir/compile_whisper_probes.py" \
            --encoder "$scratch/bundle/tiny-encoder.int8.onnx" \
            --out-dir "$scratch/bundle"
    fi
fi

printf '%s  %s.tar.bz2  %s\n' "$archive_sha" "$pkg" "$url" > bundle/SOURCES
printf '%s  tiny-encoder.int8.onnx  extracted\n' "$encoder_sha" >> bundle/SOURCES

(
    cd bundle
    files=(SOURCES tiny-encoder.int8.onnx licenses/ATTRIBUTION.txt licenses/hey_quack.sources.json)
    if [[ -f neg_bank.qnb1 ]]; then
        files+=(neg_bank.qnb1)
    fi
    shopt -s nullglob
    for p in presets/*.qwake probes/*.qturn probes/*.qcmd; do
        files+=("$p")
    done
    "${sha_cmd[@]}" "${files[@]}" > SHA256SUMS
)

chmod 0755 bundle
mv -n -- bundle "$dest"
[[ -f "$dest/tiny-encoder.int8.onnx" ]] || { echo "Failed to move bundle into $dest" >&2; exit 1; }
printf 'Built %s/tiny-encoder.int8.onnx\n' "$dest"
