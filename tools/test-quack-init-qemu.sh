#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Live ARM64 QEMU kernel boot proof for the native Rust quack-init initramfs.
# Builds a 16 MiB ext4 rootfs with a tiny static /sbin/init test binary, packs
# quack-initramfs.cpio.gz (< 600 KiB), boots qemu-system-aarch64 -M virt, and
# verifies UUID scan, noatime,commit=60 mount options, initramfs reclamation,
# switch_root execution, and real kernel-to-/sbin/init boot timing.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# shellcheck source=tools/lib/container-runtime.sh
source "$REPO_ROOT/tools/lib/container-runtime.sh"

TARGET_CACHE="${QUACK_TARGET_CACHE:-$HOME/.cache/quack-target}"
INIT_BIN="${TARGET_CACHE}/release/quack-init"
KERNEL_PATH="${QUACK_QEMU_KERNEL:-}"
TIMEOUT_SECS=30
DRY_RUN=0
QEMU_IMAGE="${QUACK_QEMU_IMAGE:-quack-thinksmart-qemu:trixie}"
FIXED_TEST_UUID="6d2b6c2e-5f4a-4b1e-9d3c-7a8b9c0d1e2f"
MAX_INITRAMFS_BYTES=$((600 * 1024))
WORK_DIR=""

usage() {
    cat <<'EOF'
Usage: test-quack-init-qemu.sh [options]

Options:
  --kernel <path>     Path to ARM64 Linux kernel Image/vmlinuz (auto-detected if omitted)
  --init-bin <path>   Path to compiled quack-init binary
                      (default: ${QUACK_TARGET_CACHE:-$HOME/.cache/quack-target}/release/quack-init)
  --timeout <secs>    QEMU boot timeout in seconds (default: 30)
  --dry-run           Stage initramfs + rootfs, verify size budget, print QEMU cmd, and exit
  -h, --help          Show this help text
EOF
}

log() {
    printf '[test-quack-init-qemu] %s\n' "$*"
}

die() {
    printf '[test-quack-init-qemu] ERROR: %s\n' "$*" >&2
    exit "${2:-1}"
}

cleanup() {
    if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR"
    fi
}
trap cleanup EXIT

while [ $# -gt 0 ]; do
    case "$1" in
        --kernel)
            [ $# -ge 2 ] || die "--kernel requires a value" 2
            KERNEL_PATH="$2"
            shift 2
            ;;
        --kernel=*)
            KERNEL_PATH="${1#*=}"
            shift
            ;;
        --init-bin)
            [ $# -ge 2 ] || die "--init-bin requires a value" 2
            INIT_BIN="$2"
            shift 2
            ;;
        --init-bin=*)
            INIT_BIN="${1#*=}"
            shift
            ;;
        --timeout)
            [ $# -ge 2 ] || die "--timeout requires a value" 2
            TIMEOUT_SECS="$2"
            shift 2
            ;;
        --timeout=*)
            TIMEOUT_SECS="${1#*=}"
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

case "$TIMEOUT_SECS" in
    ''|*[!0-9]*)
        die "--timeout must be a positive integer (got: $TIMEOUT_SECS)" 2
        ;;
esac
[ "$TIMEOUT_SECS" -gt 0 ] || die "--timeout must be > 0" 2

[ -f "$INIT_BIN" ] || die "quack-init binary not found: $INIT_BIN"
BUILD_INITRAMFS="$REPO_ROOT/os/boards/thinksmart-view/build-initramfs.sh"
[ -x "$BUILD_INITRAMFS" ] || die "build-initramfs.sh not executable: $BUILD_INITRAMFS"

detect_kernel() {
    local candidate
    for candidate in /boot/vmlinuz-*-arm64 /boot/vmlinuz* /boot/Image; do
        if [ -f "$candidate" ] && [ -r "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

if [ -z "$KERNEL_PATH" ]; then
    if ! KERNEL_PATH="$(detect_kernel)"; then
        die "no ARM64 kernel image found in /boot (pass --kernel <path>)"
    fi
fi
[ -f "$KERNEL_PATH" ] || die "kernel image not found: $KERNEL_PATH"
[ -r "$KERNEL_PATH" ] || die "kernel image not readable: $KERNEL_PATH"

find_mkfs_ext4() {
    if command -v mkfs.ext4 >/dev/null 2>&1; then
        command -v mkfs.ext4
        return 0
    fi
    if [ -x /usr/sbin/mkfs.ext4 ]; then
        printf '/usr/sbin/mkfs.ext4\n'
        return 0
    fi
    return 1
}

find_arm64_cc() {
    local arch
    arch="$(uname -m)"
    if command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then
        command -v aarch64-linux-gnu-gcc
        return 0
    fi
    if [ "$arch" = "aarch64" ] && command -v gcc >/dev/null 2>&1; then
        command -v gcc
        return 0
    fi
    return 1
}

USE_NATIVE_QEMU=0
CONTAINER_RT=""
if command -v qemu-system-aarch64 >/dev/null 2>&1; then
    USE_NATIVE_QEMU=1
else
    CONTAINER_RT="$(quack_detect_container_runtime 2>/dev/null || true)"
    [ -n "$CONTAINER_RT" ] || die "neither qemu-system-aarch64 nor docker/container is available"
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-init-qemu.XXXXXX")"
INITRAMFS_OUT="$WORK_DIR/quack-initramfs.cpio.gz"
ROOTFS_DIR="$WORK_DIR/rootfs"
ROOTFS_IMG="$WORK_DIR/rootfs.ext4"
SERIAL_LOG="$WORK_DIR/serial.log"

log "kernel: $KERNEL_PATH"
log "init-bin: $INIT_BIN"

"$BUILD_INITRAMFS" --init-bin "$INIT_BIN" --out "$INITRAMFS_OUT" >/dev/null
INITRAMFS_BYTES="$(wc -c < "$INITRAMFS_OUT" | tr -d ' ')"
INITRAMFS_KIB="$(( (INITRAMFS_BYTES + 1023) / 1024 ))"
log "initramfs size: ${INITRAMFS_BYTES} bytes (${INITRAMFS_KIB} KiB, budget < $((MAX_INITRAMFS_BYTES / 1024)) KiB)"
if [ "$INITRAMFS_BYTES" -ge "$MAX_INITRAMFS_BYTES" ]; then
    die "initramfs exceeds 600 KiB budget ($INITRAMFS_BYTES >= $MAX_INITRAMFS_BYTES bytes)"
fi

mkdir -p "$ROOTFS_DIR/sbin" "$ROOTFS_DIR/dev" "$ROOTFS_DIR/proc" "$ROOTFS_DIR/sys"

cat > "$WORK_DIR/test-init.c" <<'EOF'
/* SPDX-License-Identifier: GPL-3.0-or-later */
/* SPDX-FileCopyrightText: 2026 Andrea Mattera */

#include <fcntl.h>
#include <linux/reboot.h>
#include <stdio.h>
#include <string.h>
#include <sys/reboot.h>
#include <unistd.h>

int main(void) {
    int cfd = open("/dev/console", O_RDWR);
    if (cfd >= 0) {
        dup2(cfd, 0);
        dup2(cfd, 1);
        dup2(cfd, 2);
        if (cfd > 2) {
            close(cfd);
        }
    }

    printf("QUACK_INIT_SWITCH_ROOT_OK\n");

    FILE *mounts = fopen("/proc/mounts", "r");
    if (mounts) {
        char line[512];
        while (fgets(line, sizeof(line), mounts)) {
            char dev[128], mnt[128];
            if (sscanf(line, "%127s %127s", dev, mnt) == 2 && strcmp(mnt, "/") == 0) {
                printf("ROOT_MOUNT=%s", line);
                break;
            }
        }
        fclose(mounts);
    }

    printf("OLD_INIT_PRESENT=%s\n", access("/init", F_OK) == 0 ? "yes" : "no");

    FILE *uptime = fopen("/proc/uptime", "r");
    if (uptime) {
        char buf[128];
        if (fgets(buf, sizeof(buf), uptime)) {
            printf("UPTIME=%s", buf);
        }
        fclose(uptime);
    }

    int kfd = open("/dev/kmsg", O_RDONLY | O_NONBLOCK);
    if (kfd >= 0) {
        char kbuf[1024];
        ssize_t n;
        while ((n = read(kfd, kbuf, sizeof(kbuf) - 1)) > 0) {
            kbuf[n] = '\0';
            if (strstr(kbuf, "quack-init:") != NULL) {
                char *semi = strchr(kbuf, ';');
                printf("KMSG_QUACK_INIT=%s", semi ? (semi + 1) : kbuf);
            }
        }
        close(kfd);
    }

    fflush(stdout);
    sync();
    reboot(LINUX_REBOOT_CMD_POWER_OFF);
    return 0;
}
EOF

if CC_BIN="$(find_arm64_cc)"; then
    "$CC_BIN" -Os -s -static "$WORK_DIR/test-init.c" -o "$ROOTFS_DIR/sbin/init"
else
    die "no ARM64 static C compiler found (install gcc on aarch64 or aarch64-linux-gnu-gcc)"
fi

truncate -s 16M "$ROOTFS_IMG"
if MKFS_EXT4_BIN="$(find_mkfs_ext4)"; then
    "$MKFS_EXT4_BIN" -q -F -U "$FIXED_TEST_UUID" -d "$ROOTFS_DIR" "$ROOTFS_IMG"
else
    [ -n "$CONTAINER_RT" ] || CONTAINER_RT="$(quack_detect_container_runtime)"
    "$CONTAINER_RT" run --rm -v "$WORK_DIR:/work/run" "$QEMU_IMAGE" \
        /usr/sbin/mkfs.ext4 -q -F -U "$FIXED_TEST_UUID" -d /work/run/rootfs /work/run/rootfs.ext4
fi
log "staged 16 MiB ext4 rootfs (UUID=$FIXED_TEST_UUID)"

QEMU_APPEND="console=ttyAMA0 quiet pmos_root_uuid=$FIXED_TEST_UUID pmos_rootfsopts=defaults"
QEMU_ARGS=(
    -M virt
    -cpu cortex-a53
    -m 512
    -nographic
    -no-reboot
    -nic none
    -kernel /work/kernel
    -initrd /work/run/quack-initramfs.cpio.gz
    -drive file=/work/run/rootfs.ext4,if=virtio,format=raw
    -append "$QEMU_APPEND"
)

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$USE_NATIVE_QEMU" -eq 1 ]; then
        log "dry-run command: timeout $TIMEOUT_SECS qemu-system-aarch64 -M virt -cpu cortex-a53 -m 512 -nographic -no-reboot -nic none -kernel $KERNEL_PATH -initrd $INITRAMFS_OUT -drive file=$ROOTFS_IMG,if=virtio,format=raw -append \"$QEMU_APPEND\""
    else
        log "dry-run command: $CONTAINER_RT run --rm -v $KERNEL_PATH:/work/kernel:ro -v $WORK_DIR:/work/run $QEMU_IMAGE timeout $TIMEOUT_SECS qemu-system-aarch64 ${QEMU_ARGS[*]}"
    fi
    log "dry-run succeeded"
    exit 0
fi

log "booting qemu-system-aarch64 (timeout=${TIMEOUT_SECS}s)..."
set +e
if [ "$USE_NATIVE_QEMU" -eq 1 ]; then
    timeout "$TIMEOUT_SECS" qemu-system-aarch64 \
        -M virt -cpu cortex-a53 -m 512 -nographic -no-reboot -nic none \
        -kernel "$KERNEL_PATH" \
        -initrd "$INITRAMFS_OUT" \
        -drive "file=$ROOTFS_IMG,if=virtio,format=raw" \
        -append "$QEMU_APPEND" > "$SERIAL_LOG" 2>&1
    qemu_rc=$?
else
    "$CONTAINER_RT" run --rm \
        -v "$KERNEL_PATH:/work/kernel:ro" \
        -v "$WORK_DIR:/work/run" \
        "$QEMU_IMAGE" \
        timeout "$TIMEOUT_SECS" qemu-system-aarch64 "${QEMU_ARGS[@]}" > "$SERIAL_LOG" 2>&1
    qemu_rc=$?
fi
set -e

# Normalize CRLF from serial UART output for clean regex matching and display.
tr -d '\r' < "$SERIAL_LOG" > "${SERIAL_LOG}.lf"
mv "${SERIAL_LOG}.lf" "$SERIAL_LOG"

cat "$SERIAL_LOG"

if [ "$qemu_rc" -ne 0 ]; then
    die "QEMU exited with status $qemu_rc" "$qemu_rc"
fi

grep -qx 'QUACK_INIT_SWITCH_ROOT_OK' "$SERIAL_LOG" \
    || die "missing QUACK_INIT_SWITCH_ROOT_OK in serial output"

root_mount_line="$(grep -m1 '^ROOT_MOUNT=' "$SERIAL_LOG" || true)"
[ -n "$root_mount_line" ] || die "missing ROOT_MOUNT= in serial output"
printf '%s\n' "$root_mount_line" | grep -qw 'noatime' \
    || die "ROOT_MOUNT missing 'noatime': $root_mount_line"
printf '%s\n' "$root_mount_line" | grep -q 'commit=60' \
    || die "ROOT_MOUNT missing 'commit=60': $root_mount_line"

grep -qx 'OLD_INIT_PRESENT=no' "$SERIAL_LOG" \
    || die "expected OLD_INIT_PRESENT=no in serial output"

uptime_line="$(grep -m1 '^UPTIME=' "$SERIAL_LOG" || true)"
[ -n "$uptime_line" ] || die "missing UPTIME= in serial output"
boot_secs="$(printf '%s\n' "$uptime_line" | awk '{ gsub(/^UPTIME=/, "", $1); print $1 }')"
boot_ms="$(awk -v s="$boot_secs" 'BEGIN { printf "%.0f", s * 1000 }')"

log "PASS: switch_root succeeded ($root_mount_line)"
log "PASS: kernel -> /sbin/init boot time = ${boot_secs}s (${boot_ms} ms)"
