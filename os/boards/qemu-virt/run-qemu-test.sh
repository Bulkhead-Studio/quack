#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Disposable QEMU arm64 VM boot verification harness for QuackOS (Omarchy ci-vm pattern).
# Creates a throwaway QCOW2 overlay (never modifying the base image), injects an
# ephemeral Ed25519 SSH key via SMBIOS Type 11 systemd credential (tmpfiles.extra),
# boots qemu-system-aarch64, runs in-guest QuackOS checks, and captures logs.

set -euo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

BASE_IMAGE="${QUACK_QEMU_BASE_IMAGE:-}"
SSH_PORT=22295
TIMEOUT_SECS=120
OUT_DIR=""
DRY_RUN=0

WORK_DIR=""
QEMU_PID=""

usage() {
    cat <<'EOF'
Usage: run-qemu-test.sh [options]

Options:
  --base-image <path>  Debian 13 ARM64 .qcow2 base image (or QUACK_QEMU_BASE_IMAGE);
                       never modified (a disposable overlay is used)
  --ssh-port <port>    Loopback SSH forward port on 127.0.0.1 (default: 22295)
  --timeout <secs>     SSH boot readiness timeout in seconds (default: 120)
  --out <dir>          Artifact output directory (boot.txt, kernel.txt, guest-check.txt)
  --dry-run            Validate keygen, SMBIOS Type 11 credential encoding, and QEMU
                       command assembly without booting QEMU
  -h, --help           Show this help text
EOF
}

log() {
    printf '[qemu-virt-test] %s\n' "$*"
}

die() {
    printf '[qemu-virt-test] ERROR: %s\n' "$1" >&2
    exit "${2:-1}"
}

validate_no_ctl() {
    local name="$1"
    local val="$2"
    if [[ "$val" == *$'\n'* || "$val" == *$'\r'* ]]; then
        die "$name contains illegal control characters" 2
    fi
}

cleanup() {
    local rc=$?
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        for _ in 1 2 3 4 5; do
            if ! kill -0 "$QEMU_PID" 2>/dev/null; then
                break
            fi
            sleep 0.5
        done
        if kill -0 "$QEMU_PID" 2>/dev/null; then
            kill -9 "$QEMU_PID" 2>/dev/null || true
        fi
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR"
    fi
    exit "$rc"
}
trap cleanup EXIT INT TERM

while [ $# -gt 0 ]; do
    case "$1" in
        --base-image)
            [ $# -ge 2 ] || die "--base-image requires a value" 2
            BASE_IMAGE="$2"
            shift 2
            ;;
        --base-image=*)
            BASE_IMAGE="${1#*=}"
            shift
            ;;
        --ssh-port)
            [ $# -ge 2 ] || die "--ssh-port requires a value" 2
            SSH_PORT="$2"
            shift 2
            ;;
        --ssh-port=*)
            SSH_PORT="${1#*=}"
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
        --out)
            [ $# -ge 2 ] || die "--out requires a value" 2
            OUT_DIR="$2"
            shift 2
            ;;
        --out=*)
            OUT_DIR="${1#*=}"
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

validate_no_ctl "BASE_IMAGE" "$BASE_IMAGE"
validate_no_ctl "OUT_DIR" "$OUT_DIR"

if ! [[ "$SSH_PORT" =~ ^[0-9]+$ ]] || [ "$SSH_PORT" -lt 1 ] || [ "$SSH_PORT" -gt 65535 ]; then
    die "invalid --ssh-port '$SSH_PORT' (expected 1..65535)" 2
fi

if ! [[ "$TIMEOUT_SECS" =~ ^[0-9]+$ ]] || [ "$TIMEOUT_SECS" -lt 1 ]; then
    die "invalid --timeout '$TIMEOUT_SECS' (expected positive integer)" 2
fi

command -v base64 >/dev/null 2>&1 || die "required command not found: base64" 127

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-qemu-virt.XXXXXX")"
chmod 0700 "$WORK_DIR"

KEY_FILE="$WORK_DIR/id_ed25519"
PUBKEY_FILE="$WORK_DIR/id_ed25519.pub"
OVERLAY_FILE="$WORK_DIR/overlay.qcow2"

# Generate one-time ephemeral Ed25519 keypair (or mock public key in --dry-run if ssh-keygen absent)
KEY_SOURCE="ssh-keygen"
if command -v ssh-keygen >/dev/null 2>&1; then
    ssh-keygen -q -t ed25519 -N "" -C "quack-qemu-virt-test" -f "$KEY_FILE"
    chmod 0600 "$KEY_FILE"
    chmod 0644 "$PUBKEY_FILE"
elif [ "$DRY_RUN" -eq 1 ]; then
    KEY_SOURCE="mock"
    printf 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl quack-qemu-virt-dry-run\n' > "$PUBKEY_FILE"
else
    die "required command not found: ssh-keygen" 127
fi

PUBKEY_LINE="$(tr -d '\r\n' < "$PUBKEY_FILE")"
[ -n "$PUBKEY_LINE" ] || die "generated public key is empty"

# Encode authorized_keys payload and systemd tmpfiles.extra credential for SMBIOS Type 11
PUBKEY_B64="$(printf '%s\n' "$PUBKEY_LINE" | base64 | tr -d '\r\n')"
TMPFILES_EXTRA="$(printf 'd /root/.ssh 0700 root root -\nf~ /root/.ssh/authorized_keys 0600 root root - %s\n' "$PUBKEY_B64")"
CRED_B64="$(printf '%s' "$TMPFILES_EXTRA" | base64 | tr -d '\r\n')"
SMBIOS_CRED="io.systemd.credential.binary:tmpfiles.extra=${CRED_B64}"

if [[ "$SMBIOS_CRED" == *","* ]]; then
    die "SMBIOS credential unexpectedly contains a comma"
fi

# Verify base64 round-trip integrity of both layers
DECODED_TMPFILES="$(printf '%s' "$CRED_B64" | base64 -d)"
if ! printf '%s\n' "$DECODED_TMPFILES" | grep -q "^f~ /root/.ssh/authorized_keys 0600 root root - ${PUBKEY_B64}$"; then
    die "SMBIOS tmpfiles.extra base64 round-trip verification failed"
fi

# Select KVM acceleration on aarch64 hosts when /dev/kvm is accessible; otherwise TCG cortex-a53
HOST_ARCH="$(uname -m)"
QEMU_ACCEL_ARGS=()
if [ "$HOST_ARCH" = "aarch64" ] && [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
    QEMU_ACCEL_ARGS=(-enable-kvm -cpu host)
    ACCEL_MODE="kvm-host"
else
    QEMU_ACCEL_ARGS=(-cpu cortex-a53)
    ACCEL_MODE="tcg-cortex-a53"
fi

# Locate ARM64 UEFI firmware if installed (override via QUACK_QEMU_BIOS)
QEMU_BIOS="${QUACK_QEMU_BIOS:-}"
if [ -z "$QEMU_BIOS" ]; then
    for candidate in \
        /usr/share/AAVMF/AAVMF_CODE.fd \
        /usr/share/qemu-efi-aarch64/QEMU_EFI.fd \
        /usr/share/edk2/aarch64/QEMU_EFI.fd; do
        if [ -r "$candidate" ]; then
            QEMU_BIOS="$candidate"
            break
        fi
    done
fi

QEMU_CMD=(
    qemu-system-aarch64
    -M virt
    -m 2048
    -smp 4
    -nographic
    "${QEMU_ACCEL_ARGS[@]}"
)
if [ -n "$QEMU_BIOS" ]; then
    QEMU_CMD+=(-bios "$QEMU_BIOS")
fi
QEMU_CMD+=(
    -drive "if=virtio,file=${OVERLAY_FILE},format=qcow2"
    -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22"
    -device virtio-net-pci,netdev=net0,romfile=
    -device virtio-rng-pci
    -smbios "type=11,value=${SMBIOS_CRED}"
)

if [ "$DRY_RUN" -eq 1 ]; then
    log "dry-run ok (repo=${REPO_ROOT})"
    log "key_source=${KEY_SOURCE} work_dir_mode=0700"
    log "accel=${ACCEL_MODE} ssh_forward=127.0.0.1:${SSH_PORT}->22 timeout=${TIMEOUT_SECS}s"
    log "smbios_cred_prefix=${SMBIOS_CRED:0:64}... (len=${#CRED_B64})"
    if [ -n "$BASE_IMAGE" ]; then
        log "base_image=${BASE_IMAGE} (unmodified)"
    else
        log "base_image=<unset> (dry-run placeholder)"
    fi
    if [ -n "$QEMU_BIOS" ]; then
        log "uefi_bios=${QEMU_BIOS}"
    else
        log "uefi_bios=<not-found-on-host>"
    fi
    printf '[qemu-virt-test] qemu_cmd='
    printf '%q ' "${QEMU_CMD[@]}"
    printf '\n'
    exit 0
fi

# Live VM verification mode
[ -n "$BASE_IMAGE" ] || { usage >&2; die "--base-image or QUACK_QEMU_BASE_IMAGE is required" 2; }
[ -f "$BASE_IMAGE" ] && [ -r "$BASE_IMAGE" ] || die "base image not found or unreadable: $BASE_IMAGE"

for bin in qemu-system-aarch64 qemu-img ssh; do
    command -v "$bin" >/dev/null 2>&1 || die "required command not found: $bin" 127
done

BASE_IMAGE_ABS="$(cd "$(dirname "$BASE_IMAGE")" && pwd)/$(basename "$BASE_IMAGE")"

if [ -n "$OUT_DIR" ]; then
    mkdir -p "$OUT_DIR"
else
    OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-qemu-out.XXXXXX")"
fi
chmod 0755 "$OUT_DIR"

log "creating disposable QCOW2 overlay from $BASE_IMAGE_ABS"
qemu-img create -q -f qcow2 -F qcow2 -b "$BASE_IMAGE_ABS" "$OVERLAY_FILE"

CONSOLE_LOG="$OUT_DIR/console.log"
BOOT_OUT="$OUT_DIR/boot.txt"
KERNEL_OUT="$OUT_DIR/kernel.txt"
GUEST_CHECK_OUT="$OUT_DIR/guest-check.txt"
COREDUMPS_OUT="$OUT_DIR/coredumps.txt"

log "booting qemu-system-aarch64 (${ACCEL_MODE}, ssh 127.0.0.1:${SSH_PORT}->22, out=${OUT_DIR})"
"${QEMU_CMD[@]}" >"$CONSOLE_LOG" 2>&1 &
QEMU_PID=$!

SSH_OPTS=(
    -i "$KEY_FILE"
    -p "$SSH_PORT"
    -o BatchMode=yes
    -o StrictHostKeyChecking=no
    -o UserKnownHostsFile=/dev/null
    -o ConnectTimeout=3
    -o LogLevel=ERROR
)

run_ssh() {
    ssh "${SSH_OPTS[@]}" root@127.0.0.1 "$@"
}

DEADLINE=$((SECONDS + TIMEOUT_SECS))
SSH_READY=0
while [ "$SECONDS" -lt "$DEADLINE" ]; do
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        die "QEMU exited unexpectedly before SSH became ready (see $CONSOLE_LOG)"
    fi
    if run_ssh true 2>/dev/null; then
        SSH_READY=1
        break
    fi
    sleep 2
done

if [ "$SSH_READY" -ne 1 ]; then
    die "timed out after ${TIMEOUT_SECS}s waiting for SSH on 127.0.0.1:${SSH_PORT} (see $CONSOLE_LOG)"
fi

log "SSH ready; waiting for systemd boot settlement and running guest checks"

# Allow systemd boot to finish settling (non-fatal if degraded; captured by --failed check)
run_ssh 'systemctl is-system-running --wait >/dev/null 2>&1 || true'

# Capture boot timing & blame
{
    echo "=== systemd-analyze ==="
    run_ssh 'systemd-analyze 2>&1 || true'
    echo
    echo "=== systemd-analyze blame (top 25) ==="
    run_ssh 'systemd-analyze blame 2>&1 | head -n 25 || true'
} >"$BOOT_OUT"

# Capture kernel journal and scan for OOM / oops / panic
KERNEL_LOG_TMP="$WORK_DIR/journal-k.txt"
run_ssh 'journalctl -k -b --no-pager 2>&1' >"$KERNEL_LOG_TMP"
KERNEL_ISSUES="$(grep -iE 'oom-killer|out of memory|kernel panic|internal error: oops|oops:|unable to handle kernel|bug: ' "$KERNEL_LOG_TMP" || true)"
{
    echo "=== kernel OOM/oops scan ==="
    if [ -n "$KERNEL_ISSUES" ]; then
        printf '%s\n' "$KERNEL_ISSUES"
    else
        echo "clean (no OOM/oops/panic markers found)"
    fi
    echo
    echo "=== journalctl -k -b ==="
    cat "$KERNEL_LOG_TMP"
} >"$KERNEL_OUT"

# Execute mandatory in-guest QuackOS assertions
GUEST_FAIL=0
if ! run_ssh 'bash -s' >"$GUEST_CHECK_OUT" 2>&1 <<'EOF'
set -u
fail=0
check() {
    local label="$1"
    shift
    if "$@"; then
        printf 'PASS: %s\n' "$label"
    else
        printf 'FAIL: %s\n' "$label"
        fail=1
    fi
}

check "os-release ID=quackos" grep -q '^ID=quackos$' /etc/os-release
check "quack-board is qemu-virt" bash -c '[ "$(cat /etc/quack-board 2>/dev/null)" = "qemu-virt" ]'

failed_units="$(systemctl --failed --no-legend --plain 2>&1 || true)"
if [ -z "$failed_units" ]; then
    printf 'PASS: systemctl --failed is empty\n'
else
    printf 'FAIL: systemctl --failed not empty:\n%s\n' "$failed_units"
    fail=1
fi

getty_state="$(systemctl is-enabled getty@tty1.service 2>/dev/null || true)"
if [ "$getty_state" = "masked" ]; then
    printf 'PASS: getty@tty1.service is masked\n'
else
    printf 'FAIL: getty@tty1.service state=%s (expected masked)\n' "$getty_state"
    fail=1
fi

check "zram0 swap active" bash -c "swapon --show --noheadings 2>/dev/null | grep -q '/dev/zram0'"
check "quackfetch --no-color" bash -c "quackfetch --no-color >/dev/null"
exit "$fail"
EOF
then
    GUEST_FAIL=1
fi

if [ -n "$KERNEL_ISSUES" ]; then
    GUEST_FAIL=1
    printf 'FAIL: kernel log contains OOM/oops/panic entries (see %s)\n' "$KERNEL_OUT" >>"$GUEST_CHECK_OUT"
fi

if [ "$GUEST_FAIL" -ne 0 ]; then
    run_ssh 'if command -v coredumpctl >/dev/null 2>&1; then coredumpctl list --no-pager 2>&1 || true; else echo "coredumpctl not installed"; fi' >"$COREDUMPS_OUT" || true
    cat "$GUEST_CHECK_OUT" >&2
    die "guest verification failed (artifacts in $OUT_DIR; coredumps in $COREDUMPS_OUT)"
fi

cat "$GUEST_CHECK_OUT"
log "all guest checks passed; shutting down VM (artifacts in $OUT_DIR)"
run_ssh 'systemctl poweroff >/dev/null 2>&1 || poweroff >/dev/null 2>&1 || true' || true
wait "$QEMU_PID" 2>/dev/null || true
QEMU_PID=""
