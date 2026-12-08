#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# 0 dB automated media pipeline E2E checks (AirPlay H.264 mirroring, AirPlay HLS VP9
# GST_PLUGIN_FEATURE_RANK enforcement, Cameras HLS -> 960x540 RGBA fallback, and shipped
# quack-video-player --test-audio-prebuffer + 0 dB loopback HTTP WAV decode). Never emits audio.

set -euo pipefail
unset QUACK_ALLOW_SPEAKER_AUDIO
export QUACK_0DB_QA=1
repo_root=$(cd "$(dirname "$0")/.." && pwd)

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

echo "[1/4] AirPlay H.264 -> NV12 GStreamer decode pipeline (0 dB)..."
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

echo "[2/4] AirPlay HLS VP9 GST_PLUGIN_FEATURE_RANK enforcement (0 dB)..."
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

echo "[3/4] Cameras HLS -> 960x540 RGBA fallback E2E over local loopback HTTP (0 dB)..."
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

echo "[4/4] Shipped quack-video-player --test-audio-prebuffer + 0 dB loopback HTTP WAV decode..."
video_player_bin=""
for cand in "${QUACK_VIDEO_PLAYER_BIN:-}" "/target/debug/quack-video-player" "/usr/local/bin/quack-video-player"; do
    if [ -n "$cand" ] && [ -x "$cand" ]; then
        video_player_bin="$cand"
        break
    fi
done
if [ -z "$video_player_bin" ]; then
    if command -v cc >/dev/null 2>&1 \
        && command -v pkg-config >/dev/null 2>&1 \
        && pkg-config --exists mpv gbm egl glesv2 libdrm \
        && [ -f "$repo_root/tools/video/quack-video-player.c" ]; then
        cc -O2 -Wall -Wextra -Werror -DQUACK_VIDEO_PLAYER_TEST \
            -o "$tmpdir/quack-video-player" \
            "$repo_root/tools/video/quack-video-player.c" \
            -lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm
        video_player_bin="$tmpdir/quack-video-player"
    else
        echo "qa-media-e2e: quack-video-player binary unavailable and cannot compile from source (need cc + pkg-config mpv gbm egl glesv2 libdrm)" >&2
        exit 1
    fi
fi

prebuf_out=$(timeout 15s "$video_player_bin" --test-audio-prebuffer </dev/null 2>&1) || {
    echo "qa-media-e2e: quack-video-player --test-audio-prebuffer failed: $prebuf_out" >&2
    exit 1
}
if printf '%s' "$prebuf_out" | grep -q '"event":"ready"'; then
    if command -v cc >/dev/null 2>&1 \
        && command -v pkg-config >/dev/null 2>&1 \
        && pkg-config --exists mpv gbm egl glesv2 libdrm \
        && [ -f "$repo_root/tools/video/quack-video-player.c" ]; then
        cc -O2 -Wall -Wextra -Werror -DQUACK_VIDEO_PLAYER_TEST \
            -o "$tmpdir/quack-video-player-test" \
            "$repo_root/tools/video/quack-video-player.c" \
            -lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm
        prebuf_test_out=$(timeout 15s "$tmpdir/quack-video-player-test" --test-audio-prebuffer </dev/null 2>&1) || {
            echo "qa-media-e2e: compiled quack-video-player-test --test-audio-prebuffer failed: $prebuf_test_out" >&2
            exit 1
        }
        if printf '%s' "$prebuf_test_out" | grep -q '"event":"ready"'; then
            echo "qa-media-e2e: compiled test binary did not execute --test-audio-prebuffer" >&2
            exit 1
        fi
    else
        echo "qa-media-e2e: $video_player_bin was built without -DQUACK_VIDEO_PLAYER_TEST and cannot compile test binary" >&2
        exit 1
    fi
fi

python3 - "$video_player_bin" <<'PY'
import http.server
import json
import math
import os
import queue
import struct
import subprocess
import sys
import threading
import time

bin_path = sys.argv[1]

# Synthesize deterministic 4.0 s 48 kHz stereo S16LE 440 Hz sine WAV in memory.
sample_rate = 48_000
channels = 2
bits_per_sample = 16
num_frames = sample_rate * 4
pcm_buf = bytearray(num_frames * channels * 2)
for i in range(num_frames):
    val = int(round(math.sin(2.0 * math.pi * 440.0 * i / sample_rate) * 12_000.0))
    struct.pack_into("<hh", pcm_buf, i * 4, val, val)

data_bytes = len(pcm_buf)
wav_header = struct.pack(
    "<4sI4s4sIHHIIHH4sI",
    b"RIFF",
    36 + data_bytes,
    b"WAVE",
    b"fmt ",
    16,
    1,
    channels,
    sample_rate,
    sample_rate * channels * (bits_per_sample // 8),
    channels * (bits_per_sample // 8),
    bits_per_sample,
    b"data",
    data_bytes,
)
wav_bytes = wav_header + bytes(pcm_buf)


class RangeWavHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _serve(self, send_body: bool) -> None:
        if self.path != "/track.wav":
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            return
        total = len(wav_bytes)
        rng = self.headers.get("Range")
        start = 0
        end = total - 1
        status = 200
        if rng and rng.startswith("bytes="):
            spec = rng[len("bytes="):].split(",", 1)[0].strip()
            if "-" in spec:
                s_part, e_part = spec.split("-", 1)
                if s_part:
                    start = int(s_part)
                    end = int(e_part) if e_part else total - 1
                elif e_part:
                    suffix = int(e_part)
                    start = max(0, total - suffix)
                    end = total - 1
                if start >= total or end < start:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{total}")
                    self.send_header("Content-Length", "0")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    return
                end = min(end, total - 1)
                status = 206
        payload = wav_bytes[start : end + 1]
        self.send_response(status)
        self.send_header("Content-Type", "audio/wav")
        self.send_header("Accept-Ranges", "bytes")
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        if send_body:
            try:
                self.wfile.write(payload)
            except BrokenPipeError:
                pass

    def do_HEAD(self) -> None:
        self._serve(send_body=False)

    def do_GET(self) -> None:
        self._serve(send_body=True)


httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), RangeWavHandler)
port = httpd.server_address[1]
srv_thread = threading.Thread(target=httpd.serve_forever, daemon=True)
srv_thread.start()

pcm_r, pcm_w = os.pipe()
pcm_thread_started = False
proc = None
try:
    os.set_inheritable(pcm_w, True)
    proc = subprocess.Popen(
        [bin_path, "--audio-only", "--audio-fd", str(pcm_w)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        close_fds=True,
        pass_fds=(pcm_w,),
    )
    os.close(pcm_w)
    pcm_w = -1

    pcm_lock = threading.Lock()
    pcm_stats = {
        "total_bytes": 0,
        "nonzero_samples": 0,
        "max_abs": 0,
        "after_seek_bytes": 0,
        "after_seek_nonzero": 0,
        "seek_marked": False,
    }

    def _drain_pcm() -> None:
        rem = b""
        try:
            while True:
                chunk = os.read(pcm_r, 8192)
                if not chunk:
                    break
                buf = rem + chunk
                aligned = (len(buf) // 2) * 2
                rem = buf[aligned:]
                samples = struct.unpack(f"<{aligned // 2}h", buf[:aligned]) if aligned else ()
                nz = sum(1 for s in samples if s != 0)
                peak = max((abs(s) for s in samples), default=0)
                with pcm_lock:
                    pcm_stats["total_bytes"] += len(chunk)
                    pcm_stats["nonzero_samples"] += nz
                    if peak > pcm_stats["max_abs"]:
                        pcm_stats["max_abs"] = peak
                    if pcm_stats["seek_marked"]:
                        pcm_stats["after_seek_bytes"] += len(chunk)
                        pcm_stats["after_seek_nonzero"] += nz
        finally:
            os.close(pcm_r)

    events: queue.Queue[dict] = queue.Queue()

    def _read_stdout() -> None:
        assert proc.stdout is not None
        for raw in proc.stdout:
            line = raw.decode("utf-8", errors="replace").strip()
            if line.startswith("@yt "):
                try:
                    events.put(json.loads(line[4:]))
                except json.JSONDecodeError:
                    pass

    pcm_thread = threading.Thread(target=_drain_pcm, daemon=True)
    stdout_thread = threading.Thread(target=_read_stdout, daemon=True)
    pcm_thread_started = True
    pcm_thread.start()
    stdout_thread.start()

    def wait_event(pred, timeout_s: float, label: str) -> dict:
        deadline = time.monotonic() + timeout_s
        seen = []
        while time.monotonic() < deadline:
            rem = max(0.01, deadline - time.monotonic())
            try:
                ev = events.get(timeout=min(0.1, rem))
            except queue.Empty:
                continue
            seen.append(ev)
            if ev.get("event") == "error":
                raise AssertionError(f"quack-video-player emitted error while waiting for {label}: {ev}")
            if pred(ev):
                return ev
        raise AssertionError(f"timed out waiting for {label}; seen={seen}")

    wait_event(lambda e: e.get("event") == "ready", 10.0, "ready")

    assert proc.stdin is not None
    load_payload = json.dumps(
        {
            "audio_url": f"http://127.0.0.1:{port}/track.wav",
            "audio_only": True,
            "start_pos": 0,
        }
    )
    proc.stdin.write(f"load {load_payload}\n".encode("utf-8"))
    proc.stdin.flush()

    wait_event(
        lambda e: e.get("event") == "state" and e.get("state") == "playing",
        10.0,
        "state=playing",
    )

    pcm_deadline = time.monotonic() + 10.0
    while time.monotonic() < pcm_deadline:
        with pcm_lock:
            if pcm_stats["total_bytes"] >= 19_200 and pcm_stats["nonzero_samples"] > 0:
                break
        time.sleep(0.02)
    with pcm_lock:
        assert pcm_stats["total_bytes"] >= 19_200, f"expected >=19200 PCM bytes, got {pcm_stats}"
        assert pcm_stats["nonzero_samples"] > 0, f"expected non-zero PCM samples, got {pcm_stats}"
        assert pcm_stats["max_abs"] >= 1000, f"expected strong 440 Hz PCM peak, got {pcm_stats}"
        pcm_stats["seek_marked"] = True

    # Rapid consecutive seeks: stale seek A must not emit bogus seek_done or leak pre-B PCM.
    proc.stdin.write(b"seek 0.400\nseek 0.600\n")
    proc.stdin.flush()
    seek_ev = wait_event(lambda e: e.get("event") == "seek_done", 10.0, "seek_done")
    seek_pos = float(seek_ev.get("position", -1.0))
    assert 0.45 <= seek_pos <= 2.0, f"expected rapid seek_done near 0.600s, got {seek_ev}"

    post_seek_deadline = time.monotonic() + 5.0
    while time.monotonic() < post_seek_deadline:
        with pcm_lock:
            if pcm_stats["after_seek_bytes"] >= 4096 and pcm_stats["after_seek_nonzero"] > 0:
                break
        time.sleep(0.02)
    with pcm_lock:
        assert pcm_stats["after_seek_bytes"] >= 4096 and pcm_stats["after_seek_nonzero"] > 0, (
            f"expected post-seek non-zero PCM, got {pcm_stats}"
        )
        pcm_stats["after_seek_bytes"] = 0
        pcm_stats["after_seek_nonzero"] = 0

    # pause -> seek -> immediate resume must keep mpv paused until PLAYBACK_RESTART and deliver post-seek PCM.
    proc.stdin.write(b"pause\nseek 0.500\nresume\n")
    proc.stdin.flush()
    seek_ev2 = wait_event(lambda e: e.get("event") == "seek_done", 10.0, "seek_done_after_pause_resume")
    seek_pos2 = float(seek_ev2.get("position", -1.0))
    assert 0.0 <= seek_pos2 <= 2.0, f"unexpected pause->seek->resume seek_done: {seek_ev2}"
    post_seek2_deadline = time.monotonic() + 5.0
    while time.monotonic() < post_seek2_deadline:
        with pcm_lock:
            if pcm_stats["after_seek_bytes"] >= 4096 and pcm_stats["after_seek_nonzero"] > 0:
                break
        time.sleep(0.02)
    with pcm_lock:
        assert pcm_stats["after_seek_bytes"] >= 4096 and pcm_stats["after_seek_nonzero"] > 0, (
            f"expected post-pause-seek-resume non-zero PCM, got {pcm_stats}"
        )

    proc.stdin.write(b"quit\n")
    proc.stdin.flush()
    proc.stdin.close()

    rc = proc.wait(timeout=5.0)
    stderr_text = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
    assert rc == 0, f"quack-video-player exited rc={rc} after quit; stderr={stderr_text}"
    pcm_thread.join(timeout=2.0)
    stdout_thread.join(timeout=2.0)

    with pcm_lock:
        assert pcm_stats["total_bytes"] % 4 == 0, f"unaligned stereo S16LE PCM: {pcm_stats}"
        print(
            f"qa-media-e2e: verified quack-video-player --test-audio-prebuffer + 0 dB loopback WAV "
            f"({pcm_stats['total_bytes']} PCM bytes, peak={pcm_stats['max_abs']}, "
            f"seek_done={seek_pos:.3f}s, quit rc=0)"
        )
finally:
    if pcm_w >= 0:
        os.close(pcm_w)
    if not pcm_thread_started:
        os.close(pcm_r)
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=5.0)
    httpd.shutdown()
    httpd.server_close()
PY

echo "qa-media-e2e: ALL CHECKS PASSED (0 dB)"
