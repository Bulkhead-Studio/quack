#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# 0 dB automated media pipeline E2E checks (AirPlay H.264 mirroring, AirPlay HLS VP9
# GST_PLUGIN_FEATURE_RANK enforcement, and Cameras HLS -> 960x540 RGBA fallback). Never emits audio.

set -euo pipefail

for bin in gst-launch-1.0 gst-inspect-1.0 python3 timeout; do
    if ! command -v "$bin" >/dev/null 2>&1; then
        echo "qa-media-e2e: missing required tool: $bin" >&2
        exit 1
    fi
done

tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/quack-media-e2e.XXXXXX")
server_pid=""

cleanup() {
    if [ -n "$server_pid" ]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    rm -rf "$tmpdir"
}
trap cleanup EXIT

echo "[1/3] AirPlay H.264 -> NV12 GStreamer decode pipeline (0 dB)..."
if gst-inspect-1.0 x264enc >/dev/null 2>&1; then
    h264_enc="x264enc tune=zerolatency speed-preset=ultrafast"
elif gst-inspect-1.0 openh264enc >/dev/null 2>&1; then
    h264_enc="openh264enc"
else
    echo "qa-media-e2e: neither x264enc nor openh264enc is available" >&2
    exit 1
fi

# shellcheck disable=SC2086
gst-launch-1.0 -q \
    videotestsrc num-buffers=15 pattern=smpte \
    ! "video/x-raw,format=I420,width=1280,height=720,framerate=30/1" \
    ! $h264_enc \
    ! "video/x-h264,profile=constrained-baseline,stream-format=byte-stream" \
    ! filesink location="$tmpdir/airplay.h264"

if gst-inspect-1.0 avdec_h264 >/dev/null 2>&1; then
    h264_dec="avdec_h264 max-threads=4"
elif gst-inspect-1.0 openh264dec >/dev/null 2>&1; then
    h264_dec="openh264dec"
else
    echo "qa-media-e2e: neither avdec_h264 nor openh264dec is available" >&2
    exit 1
fi

# shellcheck disable=SC2086
gst-launch-1.0 -q \
    filesrc location="$tmpdir/airplay.h264" \
    ! h264parse \
    ! $h264_dec \
    ! videoconvert \
    ! "video/x-raw,format=NV12" \
    ! fakesink

echo "[2/3] AirPlay HLS VP9 GST_PLUGIN_FEATURE_RANK enforcement (0 dB)..."
gst-launch-1.0 -q \
    videotestsrc num-buffers=15 pattern=smpte \
    ! "video/x-raw,width=640,height=360,framerate=15/1" \
    ! vp9enc \
    ! webmmux \
    ! filesink location="$tmpdir/hls_vp9.webm"

FEATURE_RANK="v4l2h264dec:NONE,v4l2vp9dec:NONE,v4l2h265dec:NONE,v4l2vp8dec:NONE,v4l2mpeg4dec:NONE,v4l2mpeg2dec:NONE,v4l2h263dec:NONE,v4l2vc1dec:NONE"
GST_PLUGIN_FEATURE_RANK="$FEATURE_RANK" \
GST_DEBUG="GST_ELEMENT_FACTORY:4" \
GST_DEBUG_NO_COLOR=1 \
gst-launch-1.0 -q playbin \
    uri="file://$tmpdir/hls_vp9.webm" \
    video-sink="videoconvert ! video/x-raw,format=NV12 ! fakesink" \
    audio-sink=fakesink \
    >"$tmpdir/vp9.stdout" 2>"$tmpdir/vp9.stderr"

if grep -qE "creating element.*(v4l2vp9dec|v4l2h264dec)" "$tmpdir/vp9.stderr"; then
    echo "qa-media-e2e: forbidden V4L2 decoder instantiated during VP9 playbin!" >&2
    grep -E "creating element.*(v4l2vp9dec|v4l2h264dec)" "$tmpdir/vp9.stderr" >&2
    exit 1
fi
if ! grep -qE "creating element \"(vp9dec|avdec_vp9)\"" "$tmpdir/vp9.stderr"; then
    echo "qa-media-e2e: expected software VP9 decoder element was not instantiated" >&2
    cat "$tmpdir/vp9.stderr" >&2
    exit 1
fi

echo "[3/3] Cameras HLS -> 960x540 RGBA fallback E2E over local loopback HTTP (0 dB)..."
mkdir -p "$tmpdir/hls"
# shellcheck disable=SC2086
gst-launch-1.0 -q \
    videotestsrc num-buffers=30 pattern=smpte \
    ! "video/x-raw,format=I420,width=1280,height=720,framerate=15/1" \
    ! $h264_enc \
    ! "video/x-h264,profile=constrained-baseline" \
    ! h264parse \
    ! mpegtsmux \
    ! hlssink location="$tmpdir/hls/seg%05d.ts" playlist-location="$tmpdir/hls/index.m3u8" target-duration=1 max-files=0 playlist-length=0

python3 - "$tmpdir/hls" "$tmpdir/server_port" >"$tmpdir/http.log" 2>&1 <<'PY' &
import functools
import http.server
import pathlib
import socketserver
import sys

root = sys.argv[1]
port_file = pathlib.Path(sys.argv[2])

class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

handler = functools.partial(QuietHandler, directory=root)
with socketserver.TCPServer(("127.0.0.1", 0), handler) as httpd:
    port_file.write_text(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
server_pid=$!

port=""
for _ in $(seq 1 50); do
    if [ -s "$tmpdir/server_port" ]; then
        port=$(cat "$tmpdir/server_port")
        break
    fi
    sleep 0.05
done
if [ -z "$port" ]; then
    echo "qa-media-e2e: local HTTP server did not start" >&2
    exit 1
fi

if command -v ffmpeg >/dev/null 2>&1 \
    && ffmpeg -hide_banner -demuxers 2>/dev/null | grep -qE '\bhls\b' \
    && ffmpeg -hide_banner -filters 2>/dev/null | grep -qE '\bscale\b' \
    && ffmpeg -hide_banner -protocols 2>/dev/null | grep -qE '\bhttp\b'; then
    timeout 30s ffmpeg -nostdin -loglevel error \
        -reconnect 1 -reconnect_streamed 1 -reconnect_delay_max 2 \
        -i "http://127.0.0.1:${port}/index.m3u8" \
        -map 0:v:0 \
        -vf "fps=10,scale=960:540:force_original_aspect_ratio=decrease,pad=960:540:(ow-iw)/2:(oh-ih)/2" \
        -frames:v 15 \
        -pix_fmt rgba -f rawvideo pipe:1 >"$tmpdir/cam_rgba.bin"
else
    decode_status=0
    GST_PLUGIN_FEATURE_RANK="${FEATURE_RANK},nvv4l2decoder:NONE" \
    timeout 30s gst-launch-1.0 -q \
        souphttpsrc location="http://127.0.0.1:${port}/index.m3u8" \
        ! hlsdemux \
        ! decodebin force-sw-decoders=true \
        ! queue \
        ! videorate drop-only=true max-rate=10 \
        ! videoscale add-borders=true \
        ! videoconvert \
        ! "video/x-raw,format=RGBA,width=960,height=540,pixel-aspect-ratio=1/1" \
        ! identity eos-after=16 \
        ! fdsink fd=1 sync=false async=false >"$tmpdir/cam_rgba.bin" || decode_status=$?
    if [ "$decode_status" -ne 0 ] && [ "$decode_status" -ne 124 ]; then
        exit "$decode_status"
    fi
fi

python3 - "$tmpdir/cam_rgba.bin" <<'PY'
import math
import pathlib
import sys

data = pathlib.Path(sys.argv[1]).read_bytes()
frame_bytes = 960 * 540 * 4
assert len(data) >= 2 * frame_bytes, f"expected >= {2 * frame_bytes} bytes, got {len(data)}"

for idx in range(2):
    frame = data[idx * frame_bytes : (idx + 1) * frame_bytes]
    # Sample every 16th pixel for fast RGB variance validation.
    rs = frame[0::64]
    gs = frame[1::64]
    bs = frame[2::64]
    for name, vals in (("R", rs), ("G", gs), ("B", bs)):
        mean = sum(vals) / len(vals)
        std = math.sqrt(sum((v - mean) ** 2 for v in vals) / len(vals))
        assert std > 20.0, f"frame {idx} channel {name} stddev too low ({std:.2f})"
print(f"qa-media-e2e: verified {len(data) // frame_bytes} RGBA frames ({len(data)} bytes)")
PY

echo "qa-media-e2e: ALL CHECKS PASSED (0 dB)"
