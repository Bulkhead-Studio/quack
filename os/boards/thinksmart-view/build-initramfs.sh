#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Package a minimal ~1 MB native Rust initramfs (quack-init) for ThinkSmart View
# and print safe RAM-only `fastboot boot` verification commands (never touches /boot).

set -euo pipefail

INIT_BIN=""
OUT_PATH=""
SPLASH_PATH=""
DMSETUP_PATH=""
DRY_RUN=0
STAGE_DIR=""
TARGET_MAX_BYTES=$((2 * 1024 * 1024))

usage() {
    cat <<'EOF'
Usage: build-initramfs.sh --init-bin <path> --out <file-or-dir> [options]

Options:
  --init-bin <path>   Path to compiled quack-init binary (staged as /init)
  --out <file|dir>    Output .cpio.gz file path, or directory for quack-initramfs.cpio.gz
  --splash <path>     Optional early framebuffer splash (.bgrx or .bgrx.gz -> /splash.bgrx)
  --dmsetup <path>    Optional dmsetup binary (staged as /sbin/dmsetup)
  --dry-run           Stage and validate layout without writing the output archive
  -h, --help          Show this help text
EOF
}

die() {
    printf '[build-initramfs] ERROR: %s\n' "$*" >&2
    exit "${2:-1}"
}

log() {
    printf '[build-initramfs] %s\n' "$*"
}

cleanup() {
    if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
        rm -rf "$STAGE_DIR"
    fi
}
trap cleanup EXIT

stage_shared_libs() {
    local bin="$1"
    local stage="$2"
    local ldd_out=""

    if ! command -v ldd >/dev/null 2>&1; then
        return 0
    fi

    if ! ldd_out="$(ldd "$bin" 2>&1)"; then
        return 0
    fi
    if printf '%s\n' "$ldd_out" | grep -qE 'not a dynamic executable|statically linked'; then
        return 0
    fi

    while IFS= read -r line; do
        local lib_path=""
        if [[ "$line" =~ =\>[[:space:]]+(/[^[:space:]]+) ]]; then
            lib_path="${BASH_REMATCH[1]}"
        elif [[ "$line" =~ ^[[:space:]]*(/[^[:space:]]+) ]]; then
            lib_path="${BASH_REMATCH[1]}"
        fi

        if [ -n "$lib_path" ] && [ -f "$lib_path" ]; then
            local rel_path="${lib_path#/}"
            mkdir -p "$stage/$(dirname "$rel_path")"
            cp -L "$lib_path" "$stage/$rel_path"
            chmod 0755 "$stage/$rel_path"
        fi
    done <<< "$ldd_out"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --init-bin)
            [ $# -ge 2 ] || die "--init-bin requires a value" 2
            INIT_BIN="$2"
            shift 2
            ;;
        --init-bin=*)
            INIT_BIN="${1#*=}"
            shift
            ;;
        --out)
            [ $# -ge 2 ] || die "--out requires a value" 2
            OUT_PATH="$2"
            shift 2
            ;;
        --out=*)
            OUT_PATH="${1#*=}"
            shift
            ;;
        --splash)
            [ $# -ge 2 ] || die "--splash requires a value" 2
            SPLASH_PATH="$2"
            shift 2
            ;;
        --splash=*)
            SPLASH_PATH="${1#*=}"
            shift
            ;;
        --dmsetup)
            [ $# -ge 2 ] || die "--dmsetup requires a value" 2
            DMSETUP_PATH="$2"
            shift 2
            ;;
        --dmsetup=*)
            DMSETUP_PATH="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1" 2
            ;;
    esac
done

[ -n "$INIT_BIN" ] || { usage >&2; die "--init-bin is required" 2; }
[ -f "$INIT_BIN" ] || die "quack-init binary not found: $INIT_BIN"

if [ -n "$SPLASH_PATH" ] && [ ! -f "$SPLASH_PATH" ]; then
    die "splash asset not found: $SPLASH_PATH"
fi

if [ -n "$DMSETUP_PATH" ] && [ ! -f "$DMSETUP_PATH" ]; then
    die "dmsetup binary not found: $DMSETUP_PATH"
fi

if [ "$DRY_RUN" -eq 0 ]; then
    [ -n "$OUT_PATH" ] || { usage >&2; die "--out is required unless --dry-run is set" 2; }
    if [ -d "$OUT_PATH" ] || [[ "$OUT_PATH" == */ ]]; then
        OUT_FILE="${OUT_PATH%/}/quack-initramfs.cpio.gz"
    else
        OUT_FILE="$OUT_PATH"
    fi
else
    OUT_FILE="${OUT_PATH:-/tmp/quack-initramfs.cpio.gz}"
fi

for cmd in cpio gzip find sort; do
    command -v "$cmd" >/dev/null 2>&1 || die "required tool '$cmd' not found in PATH"
done

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-initramfs.XXXXXX")"
mkdir -p "$STAGE_DIR/dev" "$STAGE_DIR/proc" "$STAGE_DIR/sys" "$STAGE_DIR/newroot"
chmod 0755 "$STAGE_DIR/dev" "$STAGE_DIR/newroot"
chmod 0555 "$STAGE_DIR/proc" "$STAGE_DIR/sys"

install -m 0755 "$INIT_BIN" "$STAGE_DIR/init"
stage_shared_libs "$INIT_BIN" "$STAGE_DIR"

if [ -n "$SPLASH_PATH" ]; then
    if [[ "$SPLASH_PATH" == *.gz ]]; then
        gzip -dc "$SPLASH_PATH" > "$STAGE_DIR/splash.bgrx"
    else
        cp "$SPLASH_PATH" "$STAGE_DIR/splash.bgrx"
    fi
    chmod 0644 "$STAGE_DIR/splash.bgrx"
fi

if [ -n "$DMSETUP_PATH" ]; then
    mkdir -p "$STAGE_DIR/sbin"
    chmod 0755 "$STAGE_DIR/sbin"
    install -m 0755 "$DMSETUP_PATH" "$STAGE_DIR/sbin/dmsetup"
    stage_shared_libs "$DMSETUP_PATH" "$STAGE_DIR"
fi

staged_count="$(find "$STAGE_DIR" -mindepth 1 | wc -l | tr -d ' ')"
log "staged $staged_count initramfs entries (init=$(wc -c < "$STAGE_DIR/init") bytes)"

if [ "$DRY_RUN" -eq 1 ]; then
    log "dry-run validation succeeded; no archive written"
    exit 0
fi

mkdir -p "$(dirname "$OUT_FILE")"
TMP_OUT="${OUT_FILE}.tmp.$$"

cpio_flags=(-o -H newc --owner=0:0)
if cpio --help 2>&1 | grep -q -- '--reproducible'; then
    cpio_flags+=(--reproducible)
fi

(
    cd "$STAGE_DIR"
    find . -mindepth 1 -print0 \
        | LC_ALL=C sort -z \
        | cpio --null "${cpio_flags[@]}" 2>/dev/null \
        | gzip -9 -n > "$TMP_OUT"
)
mv "$TMP_OUT" "$OUT_FILE"

archive_bytes="$(wc -c < "$OUT_FILE" | tr -d ' ')"
archive_kib=$(( (archive_bytes + 1023) / 1024 ))
log "wrote $OUT_FILE ($archive_bytes bytes / ${archive_kib} KiB)"

if [ "$archive_bytes" -ge "$TARGET_MAX_BYTES" ]; then
    die "initramfs exceeds 2 MiB budget ($archive_bytes >= $TARGET_MAX_BYTES bytes)"
fi

cat <<EOF

Safe RAM-only ThinkSmart View fastboot test (NEVER flashes or modifies /boot):
  1. Reboot unit into fastboot (e.g. hold Vol- on power-on or 'adb reboot bootloader').
  2. Boot kernel + this initramfs strictly in RAM:
       fastboot boot /path/to/Image.gz-dtb "$OUT_FILE"
  3. Inspect boot speed & /dev/kmsg:
       ssh <unit> 'dmesg | grep -E "quack-init|Freeing initrd" && systemd-analyze'
EOF
