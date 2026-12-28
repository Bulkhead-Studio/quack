#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Builds the release bundle quack-<version>-arm64.tar.gz: the binaries cross-built for arm64 and
# stripped, the locales, wake/stop/quick-phrase models, systemd units, firewall and udev files,
# install.sh and the licences, in one tree that install.sh installs on the device (packaging/INSTALL.md).
#
#   tools/release/build-bundle.sh [version] [out-dir]        # defaults to Cargo.toml version & out/release
#
# Runs on amd64 Debian 13 with the arm64 multiarch libraries, Rust's aarch64-unknown-linux-gnu target and
# aarch64-linux-gnu-gcc, like the device builds. Environment:
#   WEB_HELPER=<file>  the web helper quack-web (web/, C) already built for arm64: it needs
#                      libwpewebkit-2.0-dev 2.54, which an amd64 cross setup does not have; built here with
#                      `make -C web/quack-web` when its pkg-config files are found. The prebuilt
#                      libgstquackaudio.so must be beside it, or set WEB_AUDIO_PLUGIN to its path.
#   SPEAKER_BUNDLE=<dir>  verified prebuilt ARM64 worker bundle from packaging/speaker/build-bundle.sh
#                         (required when cross-building from a non-ARM64 host)
#   UXPLAY=<file>      UxPlay already built by tools/airplay/build-uxplay.sh (else it is built now)
#   VIDEO_PLAYER=<file>  prebuilt arm64 quack-video-player (else built when libmpv-dev is present)
#   SOUND_PACKS_DIR=<dir>  optional directory of prebuilt stock Sound Packs (<id>/pack.toml) to
#                          stage into sound-packs/ inside the bundle (off by default)
#   WHISPER_WAKE_PACK=<dir>  verified WhisperWake pack (auto-discovers out/whisper-wake)
#                           set to build to create out/whisper-wake if it does not exist
#   JOBS=<n>           cargo's jobs (default 6)
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
DEFAULT_VERSION=$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p;}' "$ROOT/Cargo.toml" | head -n 1)
VERSION=${1:-$DEFAULT_VERSION}
[ -n "$VERSION" ] || { echo "usage: build-bundle.sh [version] [out-dir]" >&2; exit 2; }
OUT=$(mkdir -p "${2:-$ROOT/out/release}" && cd "${2:-$ROOT/out/release}" && pwd)
NAME=quack-$VERSION-arm64
STAGE=$OUT/$NAME
TARGET=aarch64-unknown-linux-gnu
REL=$ROOT/target/$TARGET/release
STRIP=aarch64-linux-gnu-strip

case "$VERSION" in *[!0-9A-Za-z.~+-]*) echo "version: letters, digits and . ~ + - only" >&2; exit 2 ;; esac
if [ -z "${SPEAKER_BUNDLE:-}" ] && [ "$(uname -m)" != aarch64 ]; then
    echo "Cross-build requires SPEAKER_BUNDLE=<ARM64 output from packaging/speaker/build-bundle.sh>." >&2
    exit 1
fi
if [ -n "${SPEAKER_BUNDLE:-}" ]; then
    SPEAKER_BUNDLE=$(realpath -es -- "$SPEAKER_BUNDLE")
    "$ROOT/packaging/speaker/verify-bundle.sh" "$SPEAKER_BUNDLE" "$ROOT/tools/speaker/quack-speaker.c"
fi
if [ -n "${SOUND_PACKS_DIR:-}" ]; then
    [ -d "$SOUND_PACKS_DIR" ] || { echo "SOUND_PACKS_DIR not found: $SOUND_PACKS_DIR" >&2; exit 1; }
    SOUND_PACKS_DIR=$(realpath -es -- "$SOUND_PACKS_DIR")
fi
WAKE_PACK_DEFAULT=$ROOT/out/whisper-wake
case "${WHISPER_WAKE_PACK:-}" in
    build)
        if [ ! -e "$WAKE_PACK_DEFAULT" ]; then
            mkdir -p "$ROOT/out"
            "$ROOT/packaging/wake-pack/build-whisper-wake-pack.sh" "$WAKE_PACK_DEFAULT"
        fi
        WHISPER_WAKE_PACK=$WAKE_PACK_DEFAULT
        ;;
    '')
        if [ -d "$WAKE_PACK_DEFAULT" ]; then WHISPER_WAKE_PACK=$WAKE_PACK_DEFAULT; fi
        ;;
    *) WHISPER_WAKE_PACK=$(realpath -es -- "$WHISPER_WAKE_PACK") ;;
esac
# The app ships with the model its release check measured, not with whatever an older pack holds.
if [ -n "${WHISPER_WAKE_PACK:-}" ] && ! cmp -s "$ROOT/packaging/wake-pack/hey_quack.qwake" "$WHISPER_WAKE_PACK/presets/hey_quack.qwake"; then
    echo "$WHISPER_WAKE_PACK does not carry this version's Hey Quack model. Delete it and rebuild it with packaging/wake-pack/build-whisper-wake-pack.sh" >&2
    exit 1
fi
cd "$ROOT"
COMMIT=$(git rev-parse --short HEAD)
DIRTY=
if git status --porcelain --untracked-files=no | grep -q .; then DIRTY=+dirty; fi

export PATH="$HOME/.cargo/bin:$PATH" CARGO_BUILD_JOBS="${JOBS:-6}"
export PKG_CONFIG_SYSROOT_DIR=/ PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig PKG_CONFIG_ALLOW_CROSS=1

echo "== binaries ($TARGET)"
cargo build -q --locked --release --target $TARGET -p quack --no-default-features --features fbdev,gpu
cargo build -q --locked --release --target $TARGET -p quack-agent --bin quackctl

rm -rf "$STAGE" "$OUT/$NAME.tar.gz"
mkdir -p "$STAGE/opt/airplay" "$STAGE/packaging" "$STAGE/licenses" "$STAGE/source"
$STRIP -o "$STAGE/opt/quack" "$REL/quack"
$STRIP -o "$STAGE/opt/quackctl" "$REL/quackctl"

echo "== web helper"
mkdir -p "$STAGE/opt/web-gstreamer"
if [ -n "${WEB_HELPER:-}" ]; then
    install -m 0755 "$WEB_HELPER" "$STAGE/opt/quack-web"
    install -m 0644 "${WEB_AUDIO_PLUGIN:-$(dirname "$WEB_HELPER")/libgstquackaudio.so}" "$STAGE/opt/web-gstreamer/libgstquackaudio.so"
    WEB_FROM="prebuilt ($(basename "$WEB_HELPER"), sha256 $(sha256sum "$WEB_HELPER" | cut -c1-16))"
elif PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig pkg-config --exists wpe-webkit-2.0; then
    make -C web/quack-web CC=aarch64-linux-gnu-gcc \
        PKG_CONFIG="env PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig pkg-config" >/dev/null
    $STRIP -o "$STAGE/opt/quack-web" web/quack-web/quack-web
    $STRIP -o "$STAGE/opt/web-gstreamer/libgstquackaudio.so" web/quack-web/libgstquackaudio.so
    WEB_FROM="built from web/quack-web"
else
    echo "no libwpewebkit-2.0-dev for arm64 here: set WEB_HELPER=<prebuilt quack-web>" >&2
    exit 1
fi
file "$STAGE/opt/quack-web" | grep -q 'ARM aarch64' || { echo "$WEB_HELPER: not an arm64 binary" >&2; exit 1; }
file "$STAGE/opt/web-gstreamer/libgstquackaudio.so" | grep -q 'ARM aarch64' || { echo "quack audio sink: not an arm64 library" >&2; exit 1; }

echo "== UxPlay"
if [ -n "${UXPLAY:-}" ]; then
    install -m 0755 "$UXPLAY" "$STAGE/opt/airplay/uxplay"
else
    tools/airplay/build-uxplay.sh "$OUT/uxplay" >/dev/null
    install -m 0755 "$OUT/uxplay/uxplay" "$STAGE/opt/airplay/uxplay"
fi
file "$STAGE/opt/airplay/uxplay" | grep -q 'ARM aarch64' || { echo "uxplay: not an arm64 binary" >&2; exit 1; }

echo "== video player (libmpv2)"
if [ -n "${VIDEO_PLAYER:-}" ]; then
    install -m 0755 "$VIDEO_PLAYER" "$STAGE/opt/quack-video-player"
elif PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig pkg-config --exists mpv || pkg-config --exists mpv; then
    CC_VIDEO=${CC:-aarch64-linux-gnu-gcc}
    if ! command -v "$CC_VIDEO" >/dev/null 2>&1 && [ "$(uname -m)" = aarch64 ]; then
        CC_VIDEO=cc
    fi
    "$CC_VIDEO" -O2 -Wall -Wextra -Werror -o "$OUT/quack-video-player.unstripped" \
        tools/video/quack-video-player.c -lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm
    $STRIP -o "$STAGE/opt/quack-video-player" "$OUT/quack-video-player.unstripped"
    rm -f "$OUT/quack-video-player.unstripped"
else
    echo "no libmpv-dev for arm64 here: set VIDEO_PLAYER=<prebuilt quack-video-player>" >&2
    exit 1
fi
file "$STAGE/opt/quack-video-player" | grep -q 'ARM aarch64' || { echo "quack-video-player: not an arm64 binary" >&2; exit 1; }
cp tools/video/quack-video-player.c "$STAGE/source/"

echo "== speaker worker"
if [ -n "${SPEAKER_BUNDLE:-}" ]; then
    cp -R -- "$SPEAKER_BUNDLE" "$STAGE/opt/speaker"
else
    packaging/speaker/build-bundle.sh "$STAGE/opt/speaker"
fi
packaging/speaker/verify-bundle.sh "$STAGE/opt/speaker" tools/speaker/quack-speaker.c
mkdir -p "$STAGE/packaging/speaker"
install -m 0755 packaging/speaker/verify-bundle.sh "$STAGE/packaging/speaker/"
install -m 0644 packaging/speaker/sherpa-notices.lock "$STAGE/packaging/speaker/"
cp tools/speaker/quack-speaker.c "$STAGE/source/"

echo "== data, packaging, docs"
cp -R locales "$STAGE/opt/locales"
mkdir -p "$STAGE/opt/wakewords"
if [ -n "${WHISPER_WAKE_PACK:-}" ]; then
    wake_stage=$STAGE/opt/wakewords/whisper-wake
    if [ ! -d "$WHISPER_WAKE_PACK" ] || [ -n "$(find "$WHISPER_WAKE_PACK" ! -type d ! -type f -print)" ]; then
        echo "WHISPER_WAKE_PACK must contain only directories and regular files" >&2
        exit 1
    fi
    cp -R -- "$WHISPER_WAKE_PACK" "$wake_stage"
    (
        cd "$wake_stage"
        for file in tiny-encoder.int8.onnx neg_bank.qnb1 presets/hey_quack.qwake; do
            if [ ! -s "$file" ] || ! awk -v file="$file" '
                $2 == file || $2 == "*" file { found = 1 }
                END { exit !found }
            ' SHA256SUMS; then
                echo "WhisperWake pack is missing a checksummed $file" >&2
                exit 1
            fi
        done
        sha256sum --strict -c SHA256SUMS
    )
fi
mkdir -p "$STAGE/opt/stopwords"
for file in stop.json stop.tflite LICENSE-stop; do
    install -m 0644 "wakewords/en/$file" "$STAGE/opt/stopwords/$file"
done
for file in basta.json basta.tflite README.md; do
    install -m 0644 "wakewords/stopwords/$file" "$STAGE/opt/stopwords/$file"
done
mkdir -p "$STAGE/opt/quickphrases"
for file in snooze.json snooze.tflite LICENSE-snooze; do
    install -m 0644 "wakewords/quickphrases/$file" "$STAGE/opt/quickphrases/$file"
done
if [ -n "${SOUND_PACKS_DIR:-}" ]; then
    echo "== sound packs ($SOUND_PACKS_DIR)"
    mkdir -p "$STAGE/sound-packs"
    _bundled_packs=0
    for _pack in "$SOUND_PACKS_DIR"/*; do
        [ -d "$_pack" ] && [ ! -L "$_pack" ] || continue
        [ -f "$_pack/pack.toml" ] || continue
        _pack_id=$(basename "$_pack")
        case "$_pack_id" in
        "" | .* | *[!A-Za-z0-9_-]*)
            echo "SOUND_PACKS_DIR: unsafe pack directory name '$_pack_id'" >&2
            exit 1
            ;;
        esac
        if find "$_pack" -type l | grep -q .; then
            echo "SOUND_PACKS_DIR: refusing symlink inside pack '$_pack_id'" >&2
            exit 1
        fi
        cp -R -- "$_pack" "$STAGE/sound-packs/$_pack_id"
        chmod -R u+rwX,go+rX,go-w "$STAGE/sound-packs/$_pack_id"
        _bundled_packs=$((_bundled_packs + 1))
    done
    if [ "$_bundled_packs" -eq 0 ]; then
        echo "SOUND_PACKS_DIR has no valid Sound Packs (<id>/pack.toml): $SOUND_PACKS_DIR" >&2
        exit 1
    fi
    install -m 0644 "$SOUND_PACKS_DIR/ATTRIBUTION.md" "$STAGE/sound-packs/ATTRIBUTION.md"
fi
cp packaging/quack.service packaging/quack-web.service packaging/quack-sound-packs.service \
    packaging/quack.nft packaging/btproxy.nft packaging/btproxy-limits.conf \
    packaging/99-quack-backlight.rules packaging/quack-audio-reboot.sh \
    packaging/quack-companion-tailscale.sh packaging/quack.toml.in "$STAGE/packaging/"
cp packaging/70-camera-dma-heap.rules packaging/60-quack-camera.nft \
    packaging/quack-camera-gate packaging/quack-camera-gate.service \
    packaging/quack-camera-demand packaging/quack-camera-publisher \
    packaging/quack-camera-publisher.service packaging/mediamtx.service "$STAGE/packaging/"
mkdir -p "$STAGE/packaging/mediamtx.service.d"
install -m 0644 packaging/mediamtx.service.d/20-quack-log-level.conf \
    "$STAGE/packaging/mediamtx.service.d/20-quack-log-level.conf"
install -m 0755 packaging/install.sh "$STAGE/install.sh"
cp packaging/INSTALL.md "$STAGE/INSTALL.md"
cp LICENSE "$STAGE/LICENSE"
# What the binaries contain or the bundle carries, and under which licence
cp /usr/share/common-licenses/Apache-2.0 "$STAGE/licenses/Apache-2.0.txt"
cp third_party/femtovg/LICENSE-MIT "$STAGE/licenses/femtovg-LICENSE-MIT"
cp crates/wakeword/THIRD_PARTY.md "$STAGE/licenses/wakeword-THIRD_PARTY.md"
cp third_party/femtovg/femtovg-0.27.0-rotation.patch "$STAGE/source/" 2>/dev/null || cp third_party/femtovg-0.27.0-rotation.patch "$STAGE/source/"
cp tools/airplay/uxplay-1.73.7-home-companion.patch tools/airplay/uxplay-1.73.7-transport.patch \
    tools/airplay/build-uxplay.sh "$STAGE/source/"
{
    echo "# Third-party software in quack $VERSION"
    echo
    echo "quack itself is GPL-3.0-or-later (LICENSE)."
    echo "Bundled stop-word and quick-phrase model licences live alongside their models"
    echo "(opt/stopwords/README.md: \"basta\" was trained with"
    echo "synthetic voices that include Piper voices under non-commercial licences)."
    echo
    if [ -n "${WHISPER_WAKE_PACK:-}" ]; then
        echo "- opt/wakewords/whisper-wake: MIT-licensed OpenAI Whisper tiny encoder, exported by sherpa-onnx."
        echo "  See opt/wakewords/whisper-wake/SOURCES and opt/wakewords/whisper-wake/licenses/ATTRIBUTION.txt."
    fi
    echo "- opt/quickphrases/snooze.tflite: Project Quack built-in Snooze microWakeWord v2 quick-phrase model, CC0-1.0 (opt/quickphrases/LICENSE-snooze)."
    echo "- opt/stopwords/stop.tflite: Kevin Ahrendt's Stop beta (https://github.com/OHF-Voice/micro-wake-word/releases/tag/stop), Apache-2.0 (opt/stopwords/LICENSE-stop)."
    echo "- opt/airplay/uxplay: UxPlay 1.73.7 (https://github.com/FDH2/UxPlay, tag v1.73.7), GPL-3.0 (LICENSE), with"
    echo "  source/uxplay-1.73.7-home-companion.patch and source/uxplay-1.73.7-transport.patch, built by source/build-uxplay.sh."
    echo "- TensorFlow Lite Micro, microfrontend, FlatBuffers (Apache-2.0) and KISS FFT (BSD-3-Clause) in
  opt/quack (the wake word): licenses/wakeword-THIRD_PARTY.md.
- femtovg 0.27.0 (in opt/quack): MIT OR Apache-2.0, with source/femtovg-0.27.0-rotation.patch."
    echo "- opt/quack-web links the system's WPE WebKit (LGPL-2.1/BSD) dynamically; nothing of it is in the bundle."
    echo "- opt/quack-video-player links the system's libmpv2 (LGPL-2.1+/GPL-2.0+), libgbm, libEGL, libGLESv2, and libdrm dynamically; nothing of them is in the bundle."
    echo
    echo "- opt/speaker contains the local speaker worker (GPL-3.0-or-later) with CAM++ and Sherpa (Apache-2.0),"
    echo "  and Pyannote segmentation and ONNX Runtime (MIT). See opt/speaker/SOURCES and opt/speaker/licenses/."
    echo
    echo "## Rust crates compiled into the binaries (name version | licence)"
    echo
    cargo tree -p quack --no-default-features --features fbdev,gpu --target $TARGET -e normal --prefix none -f '{p}|{l}' 2>/dev/null \
        | sed -e 's/ (\*)$//' -e 's/ (\/[^)]*)//' -e 's/ (proc-macro)//' | sort -u | sed 's/^/- /'
} >"$STAGE/THIRD-PARTY.md"
printf 'version=%s\ncommit=%s%s\nbuilt=%s\nweb_helper=%s\n' "$VERSION" "$COMMIT" "$DIRTY" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    "$WEB_FROM" | sed "s|$ROOT/||; s|$HOME|~|" >"$STAGE/VERSION"

# Nothing private in the bundle's text files
priv_re='192\.168\.|10\.100\.|\b172\.(1[6-9]|2[0-9]|3[01])\.[0-9]+\.[0-9]+|\b169\.254\.|\bAIza[0-9A-Za-z_-]{35}\b|BEGIN [A-Z ]*PRIVATE KEY|rtsp://[^/[:space:]:@]+:[^/${[:space:]@][^/[:space:]@]*@'
if grep -rIl -E "$priv_re" "$STAGE" >/dev/null; then
    echo "private-looking addresses or secrets in:" >&2
    grep -rIl -E "$priv_re" "$STAGE" >&2
    exit 1
fi

(cd "$STAGE" && find . -type f -print | LC_ALL=C sort | xargs sha256sum >"$OUT/SHA256SUMS.tmp")
mv "$OUT/SHA256SUMS.tmp" "$STAGE/SHA256SUMS"
tar -C "$OUT" --owner=0 --group=0 --numeric-owner --sort=name -czf "$OUT/$NAME.tar.gz" "$NAME"
ls -l "$OUT/$NAME.tar.gz"
du -sh "$STAGE"
