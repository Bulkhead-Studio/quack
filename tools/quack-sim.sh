#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

set -euo pipefail
cd "$(dirname "$0")/.."

CONTAINER=${QUACK_SIM_CONTAINER:-quack-sim}
PORT=${QUACK_SIM_PORT:-18765}
CARGO_CACHE=${QUACK_CARGO_CACHE:-"$HOME/.cache/quack-cargo"}
TARGET_CACHE=${QUACK_SIM_TARGET_CACHE:-${QUACK_TARGET_CACHE:-"$HOME/.cache/quack-target-sim"}}
IPC_DIR=${QUACK_SIM_IPC_DIR:-${XDG_RUNTIME_DIR:-/tmp}/quack-sim-ipc-$UID}
SIM_CHARACTERS=${QUACK_SIM_CHARACTERS:-}

usage() {
    cat <<'EOF'
Usage:
  ./tools/quack-sim.sh build
  ./tools/quack-sim.sh start [--port PORT] [--ipc-dir DIR] [--skip-build]
  ./tools/quack-sim.sh stop
  ./tools/quack-sim.sh status
  ./tools/quack-sim.sh e2e [--out DIR] [--port PORT] [--ipc-dir DIR] [--skip-build] [--keep-alive]
                          [--feature-seed N ...] [--feature-negative-control]
EOF
}

cmd=${1:-e2e}
shift || true

out_dir=/tmp/quack-sim-e2e
keep_alive=false
skip_build=false
qa_args=()
while (( $# > 0 )); do
    case "$1" in
        --port) PORT=$2; shift 2 ;;
        --out) out_dir=$2; shift 2 ;;
        --ipc-dir) IPC_DIR=$2; shift 2 ;;
        --skip-build) skip_build=true; shift ;;
        --keep-alive) keep_alive=true; shift ;;
        --feature-seed) qa_args+=("$1" "$2"); shift 2 ;;
        --feature-negative-control) qa_args+=("$1"); shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown argument: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

build_sim() {
    mkdir -p "$CARGO_CACHE" "$TARGET_CACHE"
    docker run --rm -i --platform linux/arm64 \
        -v "$PWD:/work:ro" -v "$CARGO_CACHE:/cargo" -v "$TARGET_CACHE:/target" -w /work \
        -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
        -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-12}" \
        -e CARGO_PROFILE_RELEASE_LTO=off -e CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
        quack-gate2-builder:trixie bash -se <<'BUILDER'
set -euo pipefail
if command -v ld.lld >/dev/null; then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
cargo build --locked --release -j "${CARGO_BUILD_JOBS:-12}" -p quack -p quack-agent \
    --bin quack --bin quackctl --no-default-features \
    --features quack/fbdev,quack/qa
BUILDER
}

stop_sim() {
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
}

start_sim() {
    if ! "$skip_build"; then
        build_sim
    fi
    if [[ ! -x "$TARGET_CACHE/release/quack" ]]; then
        printf 'Missing simulator binary at %s/release/quack\n' "$TARGET_CACHE" >&2
        exit 1
    fi
    stop_sim

    # Do not let a different process on the host satisfy our readiness probe.
    # Host networking is required by the media fixture, so the port is shared.
    if python3 -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(s.connect_ex(("127.0.0.1", int(sys.argv[1]))))' "$PORT"; then
        printf 'MCP port %s is already in use\n' "$PORT" >&2
        exit 1
    fi

    install -d -m 0700 "$IPC_DIR" "$IPC_DIR/airplay"
    rm -f "$IPC_DIR/airplay/video.sock"

    local character_mount=()
    if [[ -n "$SIM_CHARACTERS" ]]; then
        if [[ ! -d "$SIM_CHARACTERS" ]]; then
            printf 'Missing character fixtures directory: %s\n' "$SIM_CHARACTERS" >&2
            exit 2
        fi
        character_mount=(-v "$(realpath "$SIM_CHARACTERS"):/sim-character-fixtures:ro")
    fi

    # Headless simulator inside Docker: NO /dev/snd and NO X11/Wayland sockets mounted -> physically 0 dB.
    local sim_script
    sim_script=$(cat <<'SIM'
set -euo pipefail
mkdir -p /tmp/sim-state/packs /tmp/sim-state/screenshots /tmp/sim-chars /tmp/sim-backlight
echo 650 > /tmp/sim-backlight/brightness
echo 4095 > /tmp/sim-backlight/max_brightness
cp -r /work/characters/alfred /tmp/sim-chars/alfred
# Synthetic cast covers calibrated heights, the four pinned members plus two arrivals,
# and portrait library overflow. Share the read-only reference art among the cloned kits.
for extra in atlas nova pip bark ember wren; do
    mkdir "/tmp/sim-chars/$extra"
    for asset in /work/characters/alfred/*; do
        base="${asset##*/}"
        if [[ "$base" == character.toml || "$base" == rig.json || "$base" == rig ]]; then
            continue
        fi
        ln -s "$asset" "/tmp/sim-chars/$extra/"
    done
    sed "s/Alfred/${extra^}/g; s/alfred/$extra/g" /work/characters/alfred/character.toml > "/tmp/sim-chars/$extra/character.toml"
    if [[ -f /work/characters/alfred/rig.json && -d /work/characters/alfred/rig ]]; then
        sed "s/\"id\": \"alfred\"/\"id\": \"$extra\"/" /work/characters/alfred/rig.json > "/tmp/sim-chars/$extra/rig.json"
        cp -r /work/characters/alfred/rig "/tmp/sim-chars/$extra/rig"
    fi
done
for pack in /sim-character-fixtures/*; do
    if [[ -f "$pack/character.toml" ]]; then
        if [[ -e "/tmp/sim-chars/${pack##*/}" ]]; then
            printf 'Character fixture uses a reserved directory name: %s\n' "${pack##*/}" >&2
            exit 2
        fi
        cp -r "$pack" /tmp/sim-chars/
    fi
done
# Prepare writable copies only. Synthetic aliases deliberately exercise PNG fallback.
for pack in /tmp/sim-chars/*; do
    if [[ ! -L "$pack/poses" ]]; then
        /target/release/quack prepare-stage "$pack"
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
model = "/work/characters/alfred/wakeword/okay_alfred.json"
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

exec /target/release/quack --config /tmp/sim.toml
SIM
)
    docker run -d --name "$CONTAINER" --platform linux/arm64 \
        --network host \
        --env-file <(sed -En 's/^Environment=((MALLOC_ARENA_MAX|MALLOC_MMAP_THRESHOLD_)=[0-9]+)$/\1/p' packaging/quack.service) \
        -v "$PWD:/work:ro" -v "$TARGET_CACHE:/target:ro" -v "$IPC_DIR:$IPC_DIR" \
        "${character_mount[@]}" -w /work \
        -e QUACK_QA_FIXTURES=1 \
        -e QUACK_REPO_ROOT=/work \
        -e QUACK_SIM_PORT="$PORT" \
        -e QUACK_SIM_IPC_DIR="$IPC_DIR" \
        quack-gate2-builder:trixie bash -c "$sim_script" >/dev/null

    local ready=false
    for ((i = 0; i < 40; i++)); do
        local snapshot
        snapshot=$(curl -fsS --max-time 2 -H 'Content-Type: application/json' \
            --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"qa.snapshot","arguments":{}}}' \
            "http://127.0.0.1:${PORT}/mcp" 2>/dev/null) || snapshot=
        if [[ -n "$snapshot" ]] && python3 -c 'import json,sys; r=json.load(sys.stdin)["result"]; assert not r["isError"] and isinstance(r["structuredContent"]["page"], str)' <<<"$snapshot" 2>/dev/null; then
            ready=true
            break
        fi
        sleep 0.2
    done
    if ! "$ready"; then
        docker logs "$CONTAINER" >&2 || true
        stop_sim
        printf 'Headless simulator failed to start MCP on 127.0.0.1:%s\n' "$PORT" >&2
        exit 1
    fi
    printf 'Headless simulator running (0 dB silent) at http://127.0.0.1:%s/mcp (IPC: %s)\n' "$PORT" "$IPC_DIR"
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
        docker ps --filter "name=^/${CONTAINER}$"
        ;;
    e2e)
        start_sim
        if ! "$keep_alive"; then
            cleanup_sim() {
                local rc=$?
                if (( rc != 0 )); then
                    printf 'Simulator diagnostics (exit %s):\n' "$rc" >&2
                    docker logs "$CONTAINER" >&2 || true
                fi
                stop_sim
                return "$rc"
            }
            trap cleanup_sim EXIT
        fi
        rm -f "$out_dir/sim-attestation.json"
        ./tools/quack-e2e.py --mcp "http://127.0.0.1:${PORT}/mcp" --out "$out_dir" --ipc-dir "$IPC_DIR" \
            --presence-fixture "${qa_args[@]}"
        python3 - "$PWD" "$out_dir" <<'ATTEST'
import datetime, hashlib, json, subprocess, sys
from pathlib import Path

repo, out_dir = Path(sys.argv[1]), Path(sys.argv[2])
report_path = out_dir / "report.json"
if not report_path.is_file():
    sys.exit(0)
report = json.loads(report_path.read_text(encoding="utf-8"))
head = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())
attest = {
    "git_head": head,
    "git_dirty": dirty,
    "report_sha256": hashlib.sha256(report_path.read_bytes()).hexdigest(),
    "ok": bool(report.get("ok") is True and not report.get("failures")),
    "unit01": bool(report.get("unit01")),
    "audible": bool(report.get("audible")),
    "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}
(out_dir / "sim-attestation.json").write_text(json.dumps(attest, indent=2) + "\n", encoding="utf-8")
ATTEST
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
