#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan

set -euo pipefail
cd "$(dirname "$0")/.."

# shellcheck source=tools/lib/container-runtime.sh
source "$PWD/tools/lib/container-runtime.sh"

CONTAINER_RT=$(quack_detect_container_runtime)

# Return "uid:gid" for in-container chown only when container UID 0 maps to host root.
# Under Apple `container` and rootless Docker/Podman, container UID 0 already maps to
# the host user; chowning to host uid:gid would remap files to an unreadable subuid.
sim_host_owner() {
    case "$CONTAINER_RT" in
        container)
            return 0
            ;;
        docker)
            if docker info --format '{{.SecurityOptions}}' 2>/dev/null | grep -q 'name=rootless'; then
                return 0
            fi
            ;;
        podman)
            if podman info --format '{{.Host.Security.Rootless}}' 2>/dev/null | grep -qi '^true$'; then
                return 0
            fi
            ;;
    esac
    printf '%s:%s' "$(id -u)" "$(id -g)"
}
BUILDER_IMAGE=${QUACK_BUILDER_IMAGE:-quack-gate2-builder:trixie}
CONTAINER=${QUACK_SIM_CONTAINER:-quack-sim}
PORT=${QUACK_SIM_PORT:-18765}
CARGO_CACHE=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
# Build Once: share the unified ARM64 target cache (overridable via QUACK_SIM_TARGET_CACHE).
TARGET_CACHE=${QUACK_SIM_TARGET_CACHE:-${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target"}}
SCCACHE_CACHE=${QUACK_SCCACHE_CACHE:-"$HOME/.cache/quack-sccache"}
WEBRTC_CACHE=${QUACK_WEBRTC_CACHE:-"$HOME/.cache/quack-webrtc-aarch64"}
BIN_CACHE=${QUACK_BIN_CACHE:-"$HOME/.cache/quack-bin"}
IPC_DIR=${QUACK_SIM_IPC_DIR:-${XDG_RUNTIME_DIR:-/tmp}/quack-sim-ipc-$UID}
SIM_CHARACTERS=${QUACK_SIM_CHARACTERS:-}
SIM_SOUND_PACKS=${QUACK_SIM_SOUND_PACKS:-}
SIM_PROFILE=${QUACK_SIM_PROFILE:-release}
if [[ "$CONTAINER_RT" == "container" ]]; then
    BUILD_JOBS=${CARGO_BUILD_JOBS:-1}
    NO_SCCACHE=${QUACK_NO_SCCACHE:-1}
else
    BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
    NO_SCCACHE=${QUACK_NO_SCCACHE:-0}
fi
export QUACK_NO_SCCACHE="$NO_SCCACHE"

usage() {
    cat <<'EOF'
Usage:
  ./tools/quack-sim.sh build [--profile release|release-canary]
  ./tools/quack-sim.sh start [--port PORT] [--ipc-dir DIR] [--skip-build] [--binary PATH] [--profile PROFILE]
  ./tools/quack-sim.sh stop
  ./tools/quack-sim.sh status
  ./tools/quack-sim.sh e2e [--out DIR] [--port PORT] [--ipc-dir DIR] [--skip-build] [--binary PATH]
                          [--profile release|release-canary] [--shards N] [--keep-alive]
                          [--feature-seed N ...] [--feature-negative-control]
  ./tools/quack-sim.sh qa-run [--story <glob|all>] [--only <story>] [--critic] [--out DIR]
                             [--port PORT] [--ipc-dir DIR] [--skip-build] [--binary PATH]
                             [--profile release|release-canary]
  ./tools/quack-sim.sh mcp-bridge [--port PORT] [--container NAME]
EOF
}

cmd=${1:-e2e}
shift || true

out_dir=/tmp/quack-sim-e2e
keep_alive=false
skip_build=false
explicit_binary=
explicit_port=false
shards=${QUACK_SIM_SHARDS:-}
story_arg=all
qa_critic=false
qa_args=()
while (( $# > 0 )); do
    case "$1" in
        --port) PORT=$2; explicit_port=true; shift 2 ;;
        --out) out_dir=$2; shift 2 ;;
        --ipc-dir) IPC_DIR=$2; shift 2 ;;
        --container) CONTAINER=$2; shift 2 ;;
        --story|--only) story_arg=$2; shift 2 ;;
        --critic) qa_critic=true; shift ;;
        --skip-build) skip_build=true; shift ;;
        --binary) explicit_binary=$2; skip_build=true; shift 2 ;;
        --profile)
            case "$2" in
                canary|release-canary) SIM_PROFILE=release-canary ;;
                release) SIM_PROFILE=release ;;
                *) printf 'Unknown --profile %s (expected release-canary or release)\n' "$2" >&2; exit 2 ;;
            esac
            shift 2
            ;;
        --shards) shards=$2; shift 2 ;;
        --keep-alive) keep_alive=true; shift ;;
        --feature-seed) qa_args+=("$1" "$2"); shift 2 ;;
        --feature-negative-control) qa_args+=("$1"); shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown argument: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

# Default to parallel shards on full `e2e` unless single-container flags were passed
# (4 shards on Linux Docker, 2 shards on Apple container for 16 GiB RAM headroom).
if [[ -z "$shards" ]]; then
    if [[ "$cmd" == "e2e" ]] && ! "$keep_alive" && ! "$explicit_port" && (( ${#qa_args[@]} == 0 )); then
        if [[ "$CONTAINER_RT" == "container" ]]; then
            shards=2
        else
            shards=4
        fi
    else
        shards=1
    fi
fi
if ! [[ "$shards" =~ ^[1-4]$ ]]; then
    printf '--shards must be an integer between 1 and 4 (got %q)\n' "$shards" >&2
    exit 2
fi

resolve_tflm_mount() {
    TFLM_MOUNT=()
    if [[ ! -f "$PWD/crates/wakeword/third_party/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
        local git_common primary_tp
        git_common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
        if [[ -n "$git_common" ]]; then
            primary_tp=$(dirname "$git_common")/crates/wakeword/third_party
            if [[ -f "$primary_tp/tflite-micro/tensorflow/lite/micro/micro_interpreter.cc" ]]; then
                mkdir -p "$PWD/crates/wakeword/third_party"
                TFLM_MOUNT=(-v "$primary_tp:/work/crates/wakeword/third_party:ro")
            fi
        fi
    fi
}

resolved_host_binary() {
    if [[ -n "$explicit_binary" ]]; then
        quack_realpath_e "$explicit_binary"
    elif [[ "$CONTAINER_RT" == "container" ]]; then
        printf '%s/quack' "$BIN_CACHE"
    else
        printf '%s/%s/quack' "$TARGET_CACHE" "$SIM_PROFILE"
    fi
}

build_sim() {
    if ! quack_container_image_exists "$CONTAINER_RT" "$BUILDER_IMAGE"; then
        printf 'Missing builder image %s in %s.\nBuild it once with: ./tools/build-builder-image.sh\n' \
            "$BUILDER_IMAGE" "$CONTAINER_RT" >&2
        exit 1
    fi
    resolve_tflm_mount
    local board_rustflags=${QUACK_BOARD_RUSTFLAGS:-}
    if [[ -z "$board_rustflags" && -f os/boards/thinksmart-view/board.env ]]; then
        board_rustflags=$(
            set -a
            # shellcheck disable=SC1091
            source os/boards/thinksmart-view/board.env
            printf '%s' "${CARGO_TARGET_RUSTFLAGS:-}"
        )
    fi
    local rt_args=()
    local extra_env=()
    if [[ "$CONTAINER_RT" == "container" ]]; then
        quack_ensure_apple_cache_volumes
        mkdir -p "$BIN_CACHE"
        local build_mem
        build_mem=$(quack_default_container_mem heavy)
        rt_args=(
            run --rm -i --platform linux/arm64
            -c "${QUACK_CONTAINER_CPUS:-6}"
            -m "$build_mem"
            -v "$PWD:/work:ro"
            -v "${QUACK_CARGO_VOL:-quack-cargo}:/cargo"
            -v "${QUACK_TARGET_VOL:-quack-target}:/target"
            -v "${QUACK_WEBRTC_VOL:-quack-webrtc}:/webrtc-cache"
            -v "$BIN_CACHE:/host-bin"
        )
        if [[ "$NO_SCCACHE" != 1 ]]; then
            rt_args+=(-v "${QUACK_SCCACHE_VOL:-quack-sccache}:/sccache")
        fi
        extra_env=(-e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}")
    else
        mkdir -p "$CARGO_CACHE" "$TARGET_CACHE" "$SCCACHE_CACHE" "$WEBRTC_CACHE"
        rt_args=(
            run --rm -i --platform linux/arm64
            -v "$PWD:/work:ro"
            -v "$CARGO_CACHE:/cargo"
            -v "$TARGET_CACHE:/target"
            -v "$SCCACHE_CACHE:/sccache"
            -v "$WEBRTC_CACHE:/webrtc-cache"
        )
        if [[ -n "${CARGO_INCREMENTAL:-}" ]]; then
            extra_env=(-e "CARGO_INCREMENTAL=$CARGO_INCREMENTAL")
        fi
    fi

    "$CONTAINER_RT" "${rt_args[@]}" \
        ${TFLM_MOUNT[@]+"${TFLM_MOUNT[@]}"} \
        -w /work \
        -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
        -e SCCACHE_DIR=/sccache \
        -e "CARGO_BUILD_JOBS=$BUILD_JOBS" \
        -e "QUACK_NO_SCCACHE=$NO_SCCACHE" \
        -e "QUACK_CONTAINER_RT=$CONTAINER_RT" \
        -e "QUACK_SIM_PROFILE=$SIM_PROFILE" \
        -e "QUACK_WORK_ROOT=$PWD" \
        -e "QUACK_BOARD_RUSTFLAGS=$board_rustflags" \
        -e "OWNER=$(sim_host_owner)" \
        ${extra_env[@]+"${extra_env[@]}"} \
        "$BUILDER_IMAGE" bash -se <<'BUILDER'
set -euo pipefail
source /work/tools/lib/container-runtime.sh
if [[ -w /target ]]; then
    quack_prepare_target_cache /work /target "${QUACK_WORK_ROOT:-}"
    trap 'quack_record_target_cache /work /target "${QUACK_WORK_ROOT:-}"' EXIT
fi
if [[ "${QUACK_CONTAINER_RT:-}" == container ]]; then
    quack_ensure_apple_target_headroom "${QUACK_SIM_PROFILE:-release}"
fi
wap_lib="/webrtc-cache/prefix/lib/libwebrtc-audio-processing-2.so.1"
if [[ ! -f "$wap_lib" ]]; then
    WEBRTC_WORK_DIR=/webrtc-cache/work WEBRTC_PREFIX=/webrtc-cache/prefix \
        CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
        bash /work/crates/audio/tools/build-webrtc-aarch64.sh
    if [[ -n "${OWNER:-}" ]]; then
        chown -R "$OWNER" /webrtc-cache || true
    fi
fi
export PKG_CONFIG_PATH="/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig"
export CXXFLAGS="-I/webrtc-cache/prefix/include"
export BINDGEN_EXTRA_CLANG_ARGS="-I/webrtc-cache/prefix/include"
if [[ "${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then
    export RUSTC_WRAPPER=sccache
fi
if [[ -n "${QUACK_BOARD_RUSTFLAGS:-}" ]]; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }${QUACK_BOARD_RUSTFLAGS}"
fi
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,\$ORIGIN"
if command -v mold >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
elif command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
# Build Once: exact ARM64 device feature set (fbdev,gpu,webrtc-system,qa); headless mode is
# selected at runtime via sim.toml so the tested bytes match what flashes to ThinkSmart units.
cargo build --locked --profile "${QUACK_SIM_PROFILE:-release}" \
    -j "${CARGO_BUILD_JOBS:-8}" -p quack -p quack-agent \
    --bin quack --bin quackctl --no-default-features \
    --features quack/fbdev,quack/gpu,quack/webrtc-system,quack/qa
if [[ -d /host-bin ]]; then
    prof=${QUACK_SIM_PROFILE:-release}
    install -m 0755 "/target/$prof/quack" /host-bin/quack
    if [[ -f "/target/$prof/quackctl" ]]; then
        install -m 0755 "/target/$prof/quackctl" /host-bin/quackctl
    fi
    if [[ -f "$wap_lib" ]]; then
        install -m 0644 "$wap_lib" /host-bin/libwebrtc-audio-processing-2.so.1
    fi
fi
BUILDER
}

stop_container() {
    quack_container_rm_force "$CONTAINER_RT" "$1"
}

stop_sim() {
    stop_container "$CONTAINER"
    for s in 1 2 3 4; do
        stop_container "${CONTAINER}-s${s}"
    done
}

sim_setup_script() {
    cat <<'SIM'
set -euo pipefail
mkdir -p /tmp/sim-state/packs /tmp/sim-state/screenshots /tmp/sim-chars /tmp/sim-backlight
echo 650 > /tmp/sim-backlight/brightness
echo 4095 > /tmp/sim-backlight/max_brightness
python3 - <<'PY'
import pathlib, struct, zlib

def make_png(w: int, h: int, bg: tuple[int, int, int], fg: tuple[int, int, int]) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    bg_px = bytes([bg[0], bg[1], bg[2], 255])
    fg_px = bytes([fg[0], fg[1], fg[2], 255])
    rows = bytearray()
    cx, cy = w / 2.0, h * 0.575
    rx, ry = w * 0.225, h * 0.38125
    for y in range(h):
        rows.append(0)
        dy = (y - cy) / ry
        dy2 = dy * dy
        if dy2 >= 1.0:
            rows.extend(bg_px * w)
        else:
            half_x = int(rx * ((1.0 - dy2) ** 0.5))
            x0 = max(0, int(cx) - half_x)
            x1 = min(w, int(cx) + half_x)
            rows.extend(bg_px * x0)
            rows.extend(fg_px * max(0, x1 - x0))
            rows.extend(bg_px * max(0, w - x1))
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 1))
        + chunk(b"IEND", b"")
    )

root = pathlib.Path("/tmp/sim-chars")
specs = [
    ("alfred", "Alfred", "adult", (0x58, 0x82, 0xb8)),
    ("atlas", "Atlas", "adult", (0x6b, 0x8e, 0x7b)),
    ("nova", "Nova", "adult", (0x8b, 0x7a, 0xa8)),
    ("pip", "Pip", "child", (0xe0, 0xc1, 0x58)),
    ("bark", "Bark", "pet", (0xe7, 0x90, 0x6c)),
    ("ember", "Ember", "adult", (0xd9, 0x77, 0x57)),
    ("wren", "Wren", "adult", (0x5c, 0xa4, 0xa9)),
]
poses = ("idle", "sleeping", "listening", "speaking", "thinking", "muted", "offline", "error")
for cid, name, role, fg in specs:
    pack = root / cid
    pdir = pack / "poses"
    pdir.mkdir(parents=True, exist_ok=True)
    png = make_png(480, 640, (3, 5, 13), fg)
    for pose in poses:
        (pdir / f"{pose}.png").write_bytes(png)
    (pack / "character.toml").write_text(
        f'''format = 1
id = "{cid}"
name = "{name}"
role = "{role}"
license = "CC0-1.0"
languages = ["en"]
wake_word = "Hey Quack"
crop = [0, 0, 480, 640]
mouth = [220, 182, 260, 210]

[crop_override]
offline = [20, 0, 460, 640]

[colors]
background = "#03050d"
idle = "#{fg[0]:02x}{fg[1]:02x}{fg[2]:02x}"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Hey Quack"
listening = "Listening"
thinking = "Thinking"
error = "Please try again"
offline = "Offline"
''',
        encoding="utf-8",
    )
PY
# Optional read-only factory packs exercise the real manifest, image and Opus
# paths. The normal offline simulator needs no downloaded media to run.
if [[ -d /sim-sound-fixtures ]]; then
    for pack in /sim-sound-fixtures/*; do
        if [[ -f "$pack/pack.toml" && ! -L "$pack" ]]; then
            cp -r "$pack" /tmp/sim-state/packs/
        fi
    done
fi
if compgen -G "/sim-character-fixtures/*" >/dev/null; then
    for pack in /sim-character-fixtures/*; do
        if [[ -f "$pack/character.toml" ]]; then
            if [[ -e "/tmp/sim-chars/${pack##*/}" ]]; then
                printf 'Character fixture uses a reserved directory name: %s\n' "${pack##*/}" >&2
                exit 2
            fi
            cp -r "$pack" /tmp/sim-chars/
        fi
    done
fi
for pack in /tmp/sim-chars/*; do
    if [[ ! -L "$pack/poses" ]]; then
        /sim-bin/quack prepare-stage "$pack"
    fi
done

cat > /tmp/sim.toml <<TOML
[paths]
state_dir = "/tmp/sim-state"
locales_dir = "/work/locales"

[satellite]
bind = "127.0.0.1:0"

[character]
dir = "/tmp/sim-chars/alfred"
language = "en"

[wake_word]
model = "off"
stop_model = "off"

[audio]
backend = "null"
volume_control = ""

[screen]
backlight = "/tmp/sim-backlight"
animations = true
keys = false
auto_brightness = false
motion_threshold = 0.0

[ui]
renderer = "headless"
rotation = "0"
touch = ""
fps = 60
screenshot_dir = "/tmp/sim-state/screenshots"

[airplay]
enabled = false

[reflexes]
enabled = false

[quack]
enabled = true
mcp_bind = "127.0.0.1:${QUACK_SIM_PORT}"
companion_enabled = true
companion_bind = "127.0.0.1:0"
packs_dir = "/tmp/sim-state/packs"
characters_dir = "/tmp/sim-chars"

[quack.locale]
ui_language = "en"
spoken_languages = ["en", "he", "ru"]
follow_spoken_language = true

[quack.presence]
max_members = 6
heartbeat_min_secs = 4
heartbeat_max_secs = 4

[quack.presence.roles]
atlas = "adult"
nova = "adult"
pip = "child"
bark = "pet"

[quack.presence.heights]
atlas = 180
nova = 155
pip = 105
bark = 45
TOML
SIM
}

service_env_args() {
    local kv
    SERVICE_ENV_ARGS=()
    while IFS= read -r kv; do
        [[ -n "$kv" ]] || continue
        SERVICE_ENV_ARGS+=(-e "$kv")
    done < <(sed -En 's/^Environment=((MALLOC_ARENA_MAX|MALLOC_MMAP_THRESHOLD_)=[0-9]+)$/\1/p' packaging/quack.service)
}

start_one_container() {
    local cname=$1
    local cport=$2
    local cipc=$3
    local host_bin=$4

    stop_container "$cname"

    if [[ "$CONTAINER_RT" == "docker" || "$CONTAINER_RT" == "podman" ]]; then
        if python3 -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(s.connect_ex(("127.0.0.1", int(sys.argv[1]))))' "$cport"; then
            printf 'MCP port %s is already in use\n' "$cport" >&2
            exit 1
        fi
    fi

    install -d -m 0700 "$cipc" "$cipc/airplay"
    rm -f "$cipc/airplay/video.sock"

    local fixture_mount=()
    if [[ -n "$SIM_CHARACTERS" ]]; then
        if [[ ! -d "$SIM_CHARACTERS" ]]; then
            printf 'Missing character fixtures directory: %s\n' "$SIM_CHARACTERS" >&2
            exit 2
        fi
        fixture_mount=(-v "$(quack_realpath "$SIM_CHARACTERS"):/sim-character-fixtures:ro")
    fi

    if [[ -n "$SIM_SOUND_PACKS" ]]; then
        [[ -d "$SIM_SOUND_PACKS" ]] || { printf 'Missing simulator sound fixtures\n' >&2; exit 2; }
        fixture_mount+=(-v "$(quack_realpath "$SIM_SOUND_PACKS"):/sim-sound-fixtures:ro")
    fi

    local webrtc_mount=()
    local webrtc_env=()
    if [[ "$CONTAINER_RT" == "container" ]]; then
        quack_ensure_apple_volume "${QUACK_WEBRTC_VOL:-quack-webrtc}" "${QUACK_WEBRTC_VOL_SIZE:-512M}"
        webrtc_mount=(-v "${QUACK_WEBRTC_VOL:-quack-webrtc}:/webrtc-cache:ro")
        webrtc_env=(-e "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib")
    elif [[ -d "$WEBRTC_CACHE/prefix/lib" ]]; then
        webrtc_mount=(-v "$WEBRTC_CACHE:/webrtc-cache:ro")
        webrtc_env=(-e "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib")
    fi

    service_env_args
    local sim_script
    sim_script="$(sim_setup_script)"$'\nexec /sim-bin/quack --config /tmp/sim.toml'

    local extra_mount=()
    if [[ -n "${QUACK_SIM_OUT_MOUNT:-}" ]]; then
        extra_mount=(-v "$QUACK_SIM_OUT_MOUNT")
    fi

    if [[ "$CONTAINER_RT" == "container" ]]; then
        container run -d --name "$cname" --platform linux/arm64 \
            -c "${QUACK_SIM_CONTAINER_CPUS:-4}" \
            -m "${QUACK_SIM_CONTAINER_MEM:-3G}" \
            ${SERVICE_ENV_ARGS[@]+"${SERVICE_ENV_ARGS[@]}"} \
            -v "$PWD:/work:ro" \
            -v "$host_bin:/sim-bin/quack:ro" \
            ${extra_mount[@]+"${extra_mount[@]}"} \
            ${webrtc_mount[@]+"${webrtc_mount[@]}"} \
            ${fixture_mount[@]+"${fixture_mount[@]}"} -w /work \
            ${webrtc_env[@]+"${webrtc_env[@]}"} \
            -e QUACK_QA_FIXTURES=1 \
            -e QUACK_REPO_ROOT=/work \
            -e QUACK_SIM_PORT="$cport" \
            -e QUACK_SIM_IPC_DIR="$cipc" \
            "$BUILDER_IMAGE" bash -c "$sim_script" >/dev/null
    else
        # Headless simulator inside Docker/Podman: NO /dev/snd and NO X11/Wayland sockets mounted -> physically 0 dB.
        "$CONTAINER_RT" run -d --name "$cname" --platform linux/arm64 \
            --network host \
            ${SERVICE_ENV_ARGS[@]+"${SERVICE_ENV_ARGS[@]}"} \
            -v "$PWD:/work:ro" \
            -v "$host_bin:/sim-bin/quack:ro" \
            -v "$cipc:$cipc" \
            ${extra_mount[@]+"${extra_mount[@]}"} \
            ${webrtc_mount[@]+"${webrtc_mount[@]}"} \
            ${fixture_mount[@]+"${fixture_mount[@]}"} -w /work \
            ${webrtc_env[@]+"${webrtc_env[@]}"} \
            -e QUACK_QA_FIXTURES=1 \
            -e QUACK_REPO_ROOT=/work \
            -e QUACK_SIM_PORT="$cport" \
            -e QUACK_SIM_IPC_DIR="$cipc" \
            "$BUILDER_IMAGE" bash -c "$sim_script" >/dev/null
    fi
}

wait_one_container() {
    local cname=$1
    local cport=$2
    local cipc=$3
    local ready=false
    local probe_py='import json,sys; r=json.load(sys.stdin)["result"]; assert not r["isError"] and isinstance(r["structuredContent"]["page"], str)'
    for ((i = 0; i < 60; i++)); do
        local snapshot=
        if [[ "$CONTAINER_RT" == "container" ]]; then
            snapshot=$(container exec "$cname" curl -fsS --max-time 2 -H 'Content-Type: application/json' \
                --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"qa.snapshot","arguments":{}}}' \
                "http://127.0.0.1:${cport}/mcp" 2>/dev/null) || snapshot=
        else
            snapshot=$(curl -fsS --max-time 2 -H 'Content-Type: application/json' \
                --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"qa.snapshot","arguments":{}}}' \
                "http://127.0.0.1:${cport}/mcp" 2>/dev/null) || snapshot=
        fi
        if [[ -n "$snapshot" ]] && python3 -c "$probe_py" <<<"$snapshot" 2>/dev/null; then
            ready=true
            break
        fi
        sleep 0.2
    done
    if ! "$ready"; then
        quack_container_logs "$CONTAINER_RT" "$cname" >&2 || true
        stop_container "$cname"
        printf 'Headless simulator %s failed to start MCP on 127.0.0.1:%s\n' "$cname" "$cport" >&2
        exit 1
    fi
    printf 'Headless simulator %s running (0 dB silent) at http://127.0.0.1:%s/mcp (IPC: %s)\n' "$cname" "$cport" "$cipc"
}

run_container_e2e_shard() {
    local cname=$1
    local cport=$2
    local shard_out=$3
    local host_bin=$4
    local shard_spec=${5:-}

    stop_container "$cname"
    mkdir -p "$shard_out"

    local fixture_mount=()
    if [[ -n "$SIM_CHARACTERS" ]]; then
        if [[ ! -d "$SIM_CHARACTERS" ]]; then
            printf 'Missing character fixtures directory: %s\n' "$SIM_CHARACTERS" >&2
            exit 2
        fi
        fixture_mount=(-v "$(quack_realpath "$SIM_CHARACTERS"):/sim-character-fixtures:ro")
    fi

    if [[ -n "$SIM_SOUND_PACKS" ]]; then
        [[ -d "$SIM_SOUND_PACKS" ]] || { printf 'Missing simulator sound fixtures\n' >&2; exit 2; }
        fixture_mount+=(-v "$(quack_realpath "$SIM_SOUND_PACKS"):/sim-sound-fixtures:ro")
    fi

    local webrtc_mount=()
    local webrtc_env=()
    if [[ "$CONTAINER_RT" == "container" ]]; then
        quack_ensure_apple_volume "${QUACK_WEBRTC_VOL:-quack-webrtc}" "${QUACK_WEBRTC_VOL_SIZE:-512M}"
        webrtc_mount=(-v "${QUACK_WEBRTC_VOL:-quack-webrtc}:/webrtc-cache:ro")
        webrtc_env=(-e "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib")
    elif [[ -d "$WEBRTC_CACHE/prefix/lib" ]]; then
        webrtc_mount=(-v "$WEBRTC_CACHE:/webrtc-cache:ro")
        webrtc_env=(-e "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib")
    fi
    service_env_args

    local shard_args=(--mcp "http://127.0.0.1:${cport}/mcp" --out /sim-out --ipc-dir /tmp/sim-ipc --presence-fixture)
    if [[ -n "$shard_spec" ]]; then
        shard_args+=(--shard "$shard_spec")
    fi
    shard_args+=(${qa_args[@]+"${qa_args[@]}"})

    local runner_script
    runner_script="$(sim_setup_script)"$'\n'
    runner_script+=$(cat <<'RUNNER'
mkdir -p /tmp/sim-ipc/airplay
/sim-bin/quack --config /tmp/sim.toml >/tmp/quack-sim.log 2>&1 &
sim_pid=$!
cleanup_in_container() {
    local rc=$?
    if (( rc != 0 )); then
        printf 'In-container simulator tail (exit %s):\n' "$rc" >&2
        tail -n 60 /tmp/quack-sim.log >&2 || true
    fi
    kill "$sim_pid" 2>/dev/null || true
    wait "$sim_pid" 2>/dev/null || true
    if [[ -n "${QUACK_SIM_HOST_OWNER:-}" ]]; then
        chown -R "$QUACK_SIM_HOST_OWNER" /sim-out 2>/dev/null || true
    fi
    return "$rc"
}
trap cleanup_in_container EXIT

ready=0
for _ in $(seq 1 60); do
    snap=$(curl -fsS --max-time 2 -H 'Content-Type: application/json' \
        --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"qa.snapshot","arguments":{}}}' \
        "http://127.0.0.1:${QUACK_SIM_PORT}/mcp" 2>/dev/null || true)
    if [[ -n "$snap" ]] && python3 -c 'import json,sys; r=json.load(sys.stdin)["result"]; assert not r["isError"] and isinstance(r["structuredContent"]["page"], str)' <<<"$snap" 2>/dev/null; then
        ready=1
        break
    fi
    if ! kill -0 "$sim_pid" 2>/dev/null; then
        break
    fi
    sleep 0.2
done
if [[ "$ready" != "1" ]]; then
    echo "Headless simulator failed to start MCP inside container" >&2
    exit 1
fi

python3 /work/tools/quack-e2e.py "$@"
RUNNER
)

    local rt_limits=()
    local owner_env=()
    local host_owner
    host_owner="$(sim_host_owner)"
    if [[ "$CONTAINER_RT" == "container" ]]; then
        rt_limits=(-c "${QUACK_SIM_CONTAINER_CPUS:-4}" -m "${QUACK_SIM_CONTAINER_MEM:-3G}")
    elif [[ -n "$host_owner" ]]; then
        owner_env=(-e "QUACK_SIM_HOST_OWNER=$host_owner")
    fi
    "$CONTAINER_RT" run --rm --name "$cname" --platform linux/arm64 \
        ${rt_limits[@]+"${rt_limits[@]}"} \
        ${SERVICE_ENV_ARGS[@]+"${SERVICE_ENV_ARGS[@]}"} \
        -v "$PWD:/work:ro" \
        -v "$host_bin:/sim-bin/quack:ro" \
        ${webrtc_mount[@]+"${webrtc_mount[@]}"} \
        -v "$(quack_realpath "$shard_out"):/sim-out" \
        ${fixture_mount[@]+"${fixture_mount[@]}"} \
        -w /work \
        ${webrtc_env[@]+"${webrtc_env[@]}"} \
        ${owner_env[@]+"${owner_env[@]}"} \
        -e QUACK_QA_FIXTURES=1 \
        -e QUACK_REPO_ROOT=/work \
        -e QUACK_SIM_PORT="$cport" \
        -e QUACK_SIM_IPC_DIR=/tmp/sim-ipc \
        "$BUILDER_IMAGE" bash -c "$runner_script" -- "${shard_args[@]}"
}

start_sim() {
    if ! "$skip_build"; then
        build_sim
    fi
    local host_bin
    host_bin=$(resolved_host_binary)
    if [[ ! -x "$host_bin" ]]; then
        printf 'Missing simulator binary at %s\n' "$host_bin" >&2
        exit 1
    fi
    start_one_container "$CONTAINER" "$PORT" "$IPC_DIR" "$host_bin"
    wait_one_container "$CONTAINER" "$PORT" "$IPC_DIR"
}

run_mcp_bridge() {
    local cname=$1
    local port=$2
    if [[ "$CONTAINER_RT" != "container" ]]; then
        printf 'Host-loopback mcp-bridge is only required for Apple container; %s already binds 127.0.0.1:%s\n' "$CONTAINER_RT" "$port"
        return 0
    fi
    exec python3 - "$cname" "$port" <<'BRIDGE'
import asyncio, sys

CNAME = sys.argv[1]
PORT = int(sys.argv[2])
INNER_PY = (
    "import socket,sys,threading\n"
    "s=socket.create_connection(('127.0.0.1',int(sys.argv[1])),timeout=5)\n"
    "def r():\n"
    " try:\n"
    "  while True:\n"
    "   d=s.recv(65536)\n"
    "   if not d: break\n"
    "   sys.stdout.buffer.write(d); sys.stdout.buffer.flush()\n"
    " except Exception: pass\n"
    "threading.Thread(target=r,daemon=True).start()\n"
    "try:\n"
    " while True:\n"
    "  d=sys.stdin.buffer.read1(65536)\n"
    "  if not d: break\n"
    "  s.sendall(d)\n"
    "except Exception: pass\n"
    "finally: s.close()\n"
)

async def handle(reader, writer):
    proc = await asyncio.create_subprocess_exec(
        "container", "exec", "-i", CNAME, "python3", "-u", "-c", INNER_PY, str(PORT),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.DEVNULL,
    )
    async def c2p():
        try:
            while True:
                data = await reader.read(65536)
                if not data:
                    break
                proc.stdin.write(data)
                await proc.stdin.drain()
        except Exception:
            pass
        finally:
            try:
                proc.stdin.close()
            except Exception:
                pass
    async def p2c():
        try:
            while True:
                data = await proc.stdout.read(65536)
                if not data:
                    break
                writer.write(data)
                await writer.drain()
        except Exception:
            pass
        finally:
            try:
                writer.close()
            except Exception:
                pass
    await asyncio.gather(c2p(), p2c())
    await proc.wait()

async def main():
    srv = await asyncio.start_server(handle, "127.0.0.1", PORT)
    print(f"MCP loopback bridge listening on http://127.0.0.1:{PORT}/mcp -> container:{CNAME}", flush=True)
    async with srv:
        await srv.serve_forever()

asyncio.run(main())
BRIDGE
}

write_attestation() {
    local host_bin=$1
    python3 - "$PWD" "$out_dir" "$host_bin" "$shards" "$SIM_PROFILE" <<'ATTEST'
import datetime, fnmatch, hashlib, json, subprocess, sys
from pathlib import Path

repo = Path(sys.argv[1])
out_dir = Path(sys.argv[2])
host_bin = Path(sys.argv[3])
shards = int(sys.argv[4])
profile = sys.argv[5]

report_path = out_dir / "report.json"
if not report_path.is_file():
    sys.exit(0)
report = json.loads(report_path.read_text(encoding="utf-8"))
head = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())

def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()

def compute_assets_sha256(root: Path) -> str:
    entries: list[tuple[str, Path]] = []
    for p in sorted((root / "locales").glob("*.toml")):
        if p.is_file():
            entries.append((p.relative_to(root).as_posix(), p))
    stop_src = root / "wakewords" / "en"
    for name in ("stop.json", "stop.tflite", "LICENSE-stop"):
        p = stop_src / name
        if p.is_file():
            entries.append((f"stopwords/{name}", p))
    for sub in ("stopwords", "quickphrases"):
        sdir = root / "wakewords" / sub
        if not sdir.is_dir():
            continue
        for p in sorted(sdir.iterdir()):
            if p.is_file() and not p.is_symlink():
                entries.append((f"{sub}/{p.name}", p))
    entries.sort(key=lambda item: item[0])
    h = hashlib.sha256()
    for rel_posix, fpath in entries:
        h.update(rel_posix.encode("utf-8"))
        h.update(b"\0")
        h.update(sha256_file(fpath).encode("ascii"))
        h.update(b"\n")
    return h.hexdigest()

attest = {
    "git_head": head,
    "git_dirty": dirty,
    "quack_bin_sha256": sha256_file(host_bin),
    "assets_sha256": compute_assets_sha256(repo),
    "profile": profile,
    "shards": shards,
    "report_sha256": sha256_file(report_path),
    "ok": bool(report.get("ok") is True and not report.get("failures")),
    "unit01": bool(report.get("unit01")),
    "audible": bool(report.get("audible")),
    "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
(out_dir / "sim-attestation.json").write_text(json.dumps(attest, indent=2) + "\n", encoding="utf-8")
ATTEST
}

case "$cmd" in
    build)
        build_sim
        ;;
    start)
        start_sim
        ;;
    stop)
        stop_sim
        printf 'Stopped %s\n' "$CONTAINER"
        ;;
    status)
        quack_container_ps_prefix "$CONTAINER_RT" "$CONTAINER"
        ;;
    e2e)
        if ! "$skip_build"; then
            build_sim
        elif [[ "$CONTAINER_RT" == "container" && -z "$explicit_binary" && ! -x "$BIN_CACHE/quack" ]]; then
            QUACK_SIM_PROFILE="$SIM_PROFILE" "$PWD/tools/quack-cargo.sh" export-bins "$BIN_CACHE"
        fi
        host_bin=$(resolved_host_binary)
        if [[ ! -x "$host_bin" ]]; then
            printf 'Missing simulator binary at %s\n' "$host_bin" >&2
            exit 1
        fi
        mkdir -p "$out_dir"
        rm -f "$out_dir/sim-attestation.json"

        use_in_container_e2e=false
        if [[ "$CONTAINER_RT" == "container" ]] || [[ "${QUACK_SIM_IN_CONTAINER:-0}" == "1" ]]; then
            use_in_container_e2e=true
        elif ! gst-inspect-1.0 vp9enc >/dev/null 2>&1 || ! python3 -c 'from PIL import Image' >/dev/null 2>&1; then
            use_in_container_e2e=true
        fi

        if "$use_in_container_e2e" && ! "$keep_alive"; then
            if (( shards == 1 )); then
                run_container_e2e_shard "$CONTAINER" "$PORT" "$out_dir" "$host_bin"
            else
                mkdir -p "$out_dir/shards"
                shard_pids=()
                shard_dirs=()
                container_shard_dirs=()
                cleanup_apple_shards() {
                    local rc=$?
                    for ((s = 1; s <= shards; s++)); do
                        stop_container "${CONTAINER}-s${s}"
                    done
                    return "$rc"
                }
                trap cleanup_apple_shards EXIT

                for ((s = 1; s <= shards; s++)); do
                    sdir="$out_dir/shards/s${s}"
                    rm -rf "$sdir"
                    mkdir -p "$sdir"
                    shard_dirs+=("$sdir")
                    container_shard_dirs+=("/sim-out/shards/s${s}")
                    cname="${CONTAINER}-s${s}"
                    cport=$((PORT + s - 1))
                    run_container_e2e_shard "$cname" "$cport" "$sdir" "$host_bin" "${s}/${shards}" >"$sdir/shard.log" 2>&1 &
                    shard_pids+=($!)
                done

                shard_rc=0
                for idx in "${!shard_pids[@]}"; do
                    s=$((idx + 1))
                    if ! wait "${shard_pids[$idx]}"; then
                        printf 'Simulator shard %d/%d FAILED:\n' "$s" "$shards" >&2
                        tail -n 60 "${shard_dirs[$idx]}/shard.log" >&2 || true
                        shard_rc=1
                    fi
                done

                all_reports_present=true
                for sdir in "${shard_dirs[@]}"; do
                    if [[ ! -f "$sdir/report.json" ]]; then
                        all_reports_present=false
                    fi
                done
                if "$all_reports_present"; then
                    if [[ "$CONTAINER_RT" == "container" ]]; then
                        container run --rm --platform linux/arm64 \
                            -c 4 -m 2G \
                            -v "$PWD:/work:ro" \
                            -v "$(quack_realpath "$out_dir"):/sim-out" \
                            -w /work \
                            "$BUILDER_IMAGE" \
                            python3 /work/tools/quack-e2e.py --merge-shards "${container_shard_dirs[@]}" --out /sim-out || shard_rc=1
                    else
                        merge_owner_env=()
                        merge_host_owner="$(sim_host_owner)"
                        if [[ -n "$merge_host_owner" ]]; then
                            merge_owner_env=(-e "QUACK_SIM_HOST_OWNER=$merge_host_owner")
                        fi
                        "$CONTAINER_RT" run --rm --platform linux/arm64 \
                            -v "$PWD:/work:ro" \
                            -v "$(quack_realpath "$out_dir"):/sim-out" \
                            -w /work \
                            ${merge_owner_env[@]+"${merge_owner_env[@]}"} \
                            "$BUILDER_IMAGE" \
                            bash -c 'python3 /work/tools/quack-e2e.py "$@" ; rc=$?; if [[ -n "${QUACK_SIM_HOST_OWNER:-}" ]]; then chown -R "$QUACK_SIM_HOST_OWNER" /sim-out 2>/dev/null || true; fi; exit $rc' -- \
                            --merge-shards "${container_shard_dirs[@]}" --out /sim-out || shard_rc=1
                    fi
                fi
                if (( shard_rc != 0 )); then
                    exit "$shard_rc"
                fi
            fi
        elif (( shards == 1 )); then
            start_one_container "$CONTAINER" "$PORT" "$IPC_DIR" "$host_bin"
            wait_one_container "$CONTAINER" "$PORT" "$IPC_DIR"
            if ! "$keep_alive"; then
                cleanup_sim() {
                    local rc=$?
                    if (( rc != 0 )); then
                        printf 'Simulator diagnostics (exit %s):\n' "$rc" >&2
                        quack_container_logs "$CONTAINER_RT" "$CONTAINER" >&2 || true
                    fi
                    stop_container "$CONTAINER"
                    return "$rc"
                }
                trap cleanup_sim EXIT
            fi
            ./tools/quack-e2e.py --mcp "http://127.0.0.1:${PORT}/mcp" --out "$out_dir" --ipc-dir "$IPC_DIR" \
                --presence-fixture ${qa_args[@]+"${qa_args[@]}"}
        else
            mkdir -p "$out_dir/shards"
            shard_containers=()
            cleanup_shards() {
                local rc=$?
                for cname in ${shard_containers[@]+"${shard_containers[@]}"}; do
                    if (( rc != 0 )); then
                        printf 'Shard container %s diagnostics (exit %s):\n' "$cname" "$rc" >&2
                        quack_container_logs "$CONTAINER_RT" "$cname" 2>&1 | tail -n 40 >&2 || true
                    fi
                    stop_container "$cname"
                done
                return "$rc"
            }
            trap cleanup_shards EXIT

            # Start all N shard containers concurrently.
            for ((s = 1; s <= shards; s++)); do
                cname="${CONTAINER}-s${s}"
                cport=$((PORT + s - 1))
                cipc="${IPC_DIR}-s${s}"
                shard_containers+=("$cname")
                start_one_container "$cname" "$cport" "$cipc" "$host_bin"
            done
            for ((s = 1; s <= shards; s++)); do
                wait_one_container "${CONTAINER}-s${s}" $((PORT + s - 1)) "${IPC_DIR}-s${s}"
            done

            # Run all N E2E shards in parallel.
            shard_pids=()
            shard_dirs=()
            for ((s = 1; s <= shards; s++)); do
                sdir="$out_dir/shards/s${s}"
                rm -rf "$sdir"
                mkdir -p "$sdir"
                shard_dirs+=("$sdir")
                cport=$((PORT + s - 1))
                cipc="${IPC_DIR}-s${s}"
                ./tools/quack-e2e.py \
                    --mcp "http://127.0.0.1:${cport}/mcp" \
                    --out "$sdir" \
                    --ipc-dir "$cipc" \
                    --presence-fixture \
                    --shard "${s}/${shards}" \
                    ${qa_args[@]+"${qa_args[@]}"} >"$sdir/shard.log" 2>&1 &
                shard_pids+=($!)
            done

            shard_rc=0
            for idx in "${!shard_pids[@]}"; do
                s=$((idx + 1))
                if ! wait "${shard_pids[$idx]}"; then
                    printf 'Simulator shard %d/%d FAILED:\n' "$s" "$shards" >&2
                    tail -n 60 "${shard_dirs[$idx]}/shard.log" >&2 || true
                    shard_rc=1
                fi
            done
            # Stop containers before merge to reclaim RAM immediately.
            for cname in ${shard_containers[@]+"${shard_containers[@]}"}; do
                stop_container "$cname"
            done
            shard_containers=()

            all_reports_present=true
            for sdir in "${shard_dirs[@]}"; do
                if [[ ! -f "$sdir/report.json" ]]; then
                    all_reports_present=false
                fi
            done
            if "$all_reports_present"; then
                ./tools/quack-e2e.py --merge-shards "${shard_dirs[@]}" --out "$out_dir" || shard_rc=1
            fi
            if (( shard_rc != 0 )); then
                exit "$shard_rc"
            fi
        fi

        write_attestation "$host_bin"
        ;;
    mcp-bridge)
        run_mcp_bridge "$CONTAINER" "$PORT"
        ;;
    qa-run)
        if ! "$skip_build"; then
            build_sim
        elif [[ "$CONTAINER_RT" == "container" && -z "$explicit_binary" && ! -x "$BIN_CACHE/quack" ]]; then
            QUACK_SIM_PROFILE="$SIM_PROFILE" "$PWD/tools/quack-cargo.sh" export-bins "$BIN_CACHE"
        fi
        host_bin=$(resolved_host_binary)
        if [[ ! -x "$host_bin" ]]; then
            printf 'Missing simulator binary at %s\n' "$host_bin" >&2
            exit 1
        fi
        if [[ "$out_dir" == /tmp/quack-sim-e2e ]]; then
            out_dir=/tmp/quack-qa-run
        fi
        mkdir -p "$out_dir"
        qa_cname="${CONTAINER}-qa"
        bridge_pid=
        cleanup_qa_run() {
            local rc=$?
            if [[ -n "$bridge_pid" ]]; then
                kill "$bridge_pid" 2>/dev/null || true
                wait "$bridge_pid" 2>/dev/null || true
            fi
            stop_container "$qa_cname"
            return "$rc"
        }
        trap cleanup_qa_run EXIT

        QUACK_SIM_OUT_MOUNT="$(quack_realpath "$out_dir"):$out_dir" \
            start_one_container "$qa_cname" "$PORT" "$IPC_DIR" "$host_bin"
        wait_one_container "$qa_cname" "$PORT" "$IPC_DIR"

        if [[ "$CONTAINER_RT" == "container" ]]; then
            run_mcp_bridge "$qa_cname" "$PORT" >/dev/null 2>&1 &
            bridge_pid=$!
            for _ in $(seq 1 30); do
                if curl -fsS --max-time 1 -H 'Content-Type: application/json' \
                    --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"qa.snapshot","arguments":{}}}' \
                    "http://127.0.0.1:${PORT}/mcp" >/dev/null 2>&1; then
                    break
                fi
                sleep 0.15
            done
        fi

        qa_run_cmd=(python3 "$PWD/tools/quack-qa.py" run --story "$story_arg" --mcp-url "http://127.0.0.1:${PORT}/mcp" --out "$out_dir")
        if "$qa_critic"; then
            qa_run_cmd+=(--critic)
        fi
        "${qa_run_cmd[@]}"
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
