#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Assemble and verify a QuackOS board overlay on top of a Debian 13 rootfs (see os/boards/).

set -euo pipefail

OS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$OS_DIR/.." && pwd)"

BOARD=""
ROOTFS=""
DRY_RUN=0
SKIP_SPLASH=0
TMP_WORK=""

usage() {
    cat <<'EOF'
Usage: build-quackos.sh --board <board> [--rootfs <dir>] [options]

Options:
  --board <name>   Target board profile under os/boards/ (e.g. thinksmart-view, qemu-virt)
  --rootfs <dir>   Target Debian 13 rootfs directory (required unless --dry-run)
  --dry-run        Stage full overlay into a temporary rootfs, verify files, print summary, and clean up
  --skip-splash    Skip generating boot splash assets via tools/build-boot-splash.py
  -h, --help       Show this help text
EOF
}

die() {
    printf '[build-quackos] ERROR: %s\n' "$*" >&2
    exit "${2:-1}"
}

log() {
    printf '[build-quackos] %s\n' "$*"
}

cleanup() {
    if [ -n "$TMP_WORK" ] && [ -d "$TMP_WORK" ]; then
        rm -rf "$TMP_WORK"
    fi
}
trap cleanup EXIT

while [ $# -gt 0 ]; do
    case "$1" in
        --board)
            [ $# -ge 2 ] || die "--board requires a value" 2
            BOARD="$2"
            shift 2
            ;;
        --board=*)
            BOARD="${1#*=}"
            shift
            ;;
        --rootfs)
            [ $# -ge 2 ] || die "--rootfs requires a value" 2
            ROOTFS="$2"
            shift 2
            ;;
        --rootfs=*)
            ROOTFS="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --skip-splash)
            SKIP_SPLASH=1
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

[ -n "$BOARD" ] || { usage >&2; die "--board is required" 2; }
if [[ "$BOARD" == *"/"* || "$BOARD" == *".."* ]]; then
    die "invalid board name: $BOARD" 2
fi

BOARD_DIR="$OS_DIR/boards/$BOARD"
[ -f "$BOARD_DIR/board.env" ] || die "unknown board '$BOARD' (missing $BOARD_DIR/board.env)"
[ -x "$BOARD_DIR/apply.sh" ] || die "board '$BOARD' missing executable apply.sh"

TMP_WORK="$(mktemp -d "${TMPDIR:-/tmp}/quackos-build.XXXXXX")"
LOCK_FILE="$TMP_WORK/quack-os-migrate.lock"

if [ "$DRY_RUN" -eq 1 ]; then
    ROOTFS="$TMP_WORK/rootfs"
    mkdir -p "$ROOTFS"
    log "dry-run mode: staging into temporary rootfs $ROOTFS"
else
    [ -n "$ROOTFS" ] || { usage >&2; die "--rootfs is required unless --dry-run is set" 2; }
    mkdir -p "$ROOTFS"
fi
ROOTFS="$(CDPATH='' cd -- "$ROOTFS" && pwd)"

# shellcheck source=/dev/null
source "$BOARD_DIR/board.env"

[ "${BOARD_NAME:-}" = "$BOARD" ] || die "BOARD_NAME mismatch in $BOARD_DIR/board.env"

bash "$OS_DIR/migrations/0010-disable-raw-splash-watcher.sh" "$ROOTFS"

# 1. Install os/common/ base configs and manifest
install -D -m 0644 "$OS_DIR/common/packages.txt" \
    "$ROOTFS/usr/share/quack/os/packages.txt"
install -D -m 0644 "$OS_DIR/common/brand/duck.ascii" \
    "$ROOTFS/usr/share/quack/os/duck.ascii"
install -D -m 0755 "$OS_DIR/common/bin/quackfetch" \
    "$ROOTFS/usr/local/bin/quackfetch"
install -D -m 0755 "$OS_DIR/common/bin/quackfetch" \
    "$ROOTFS/usr/share/quack/os/quackfetch"
install -D -m 0755 "$OS_DIR/common/bin/quack-perf-tune" \
    "$ROOTFS/usr/local/sbin/quack-perf-tune"
install -D -m 0755 "$OS_DIR/common/bin/quack-perf-tune" \
    "$ROOTFS/usr/share/quack/os/quack-perf-tune"
install -D -m 0755 "$OS_DIR/common/bin/quack-wifi-tune" \
    "$ROOTFS/usr/local/sbin/quack-wifi-tune"
install -D -m 0755 "$OS_DIR/common/bin/quack-wifi-tune" \
    "$ROOTFS/usr/share/quack/os/quack-wifi-tune"
install -D -m 0755 "$OS_DIR/common/bin/quack-bench" \
    "$ROOTFS/usr/local/bin/quack-bench"
install -D -m 0755 "$OS_DIR/common/bin/quack-bench" \
    "$ROOTFS/usr/share/quack/os/quack-bench"
if [ ! -e "$ROOTFS/usr/bin/neofetch" ] && [ ! -e "$ROOTFS/usr/local/bin/neofetch" ]; then
    mkdir -p "$ROOTFS/usr/local/bin"
    ln -sf quackfetch "$ROOTFS/usr/local/bin/neofetch"
fi
install -D -m 0644 "$OS_DIR/common/profile.d/90-quack-ssh-motd.sh" \
    "$ROOTFS/etc/profile.d/90-quack-ssh-motd.sh"
install -D -m 0644 "$OS_DIR/common/profile.d/90-quack-ssh-motd.sh" \
    "$ROOTFS/usr/share/quack/os/90-quack-ssh-motd.sh"
install -D -m 0644 "$OS_DIR/common/neofetch/config.conf" \
    "$ROOTFS/etc/xdg/neofetch/config.conf"
install -D -m 0644 "$OS_DIR/common/neofetch/config.conf" \
    "$ROOTFS/etc/skel/.config/neofetch/config.conf"
install -D -m 0644 "$OS_DIR/common/neofetch/config.conf" \
    "$ROOTFS/root/.config/neofetch/config.conf"
install -D -m 0644 "$OS_DIR/common/neofetch/config.conf" \
    "$ROOTFS/usr/share/quack/os/neofetch/config.conf"
install -D -m 0644 "$OS_DIR/common/dpkg/90-quack-nodoc" \
    "$ROOTFS/etc/dpkg/dpkg.cfg.d/90-quack-nodoc"
install -D -m 0644 "$OS_DIR/common/modprobe.d/90-quack-usb-nosuspend.conf" \
    "$ROOTFS/etc/modprobe.d/90-quack-usb-nosuspend.conf"
install -D -m 0644 "$OS_DIR/common/modprobe.d/90-quack-usb-nosuspend.conf" \
    "$ROOTFS/usr/share/quack/os/90-quack-usb-nosuspend.conf"
install -D -m 0644 "$OS_DIR/common/udev/60-quack-io-scheduler.rules" \
    "$ROOTFS/etc/udev/rules.d/60-quack-io-scheduler.rules"
install -D -m 0644 "$OS_DIR/common/udev/60-quack-io-scheduler.rules" \
    "$ROOTFS/usr/share/quack/os/60-quack-io-scheduler.rules"
install -D -m 0644 "$OS_DIR/common/udev/60-quack-hw-perms.rules" \
    "$ROOTFS/etc/udev/rules.d/60-quack-hw-perms.rules"
install -D -m 0644 "$OS_DIR/common/udev/60-quack-hw-perms.rules" \
    "$ROOTFS/usr/share/quack/os/60-quack-hw-perms.rules"
install -D -m 0644 "$OS_DIR/common/udev/99-quack-wifi-lowlatency.rules" \
    "$ROOTFS/etc/udev/rules.d/99-quack-wifi-lowlatency.rules"
install -D -m 0644 "$OS_DIR/common/udev/99-quack-wifi-lowlatency.rules" \
    "$ROOTFS/usr/share/quack/os/99-quack-wifi-lowlatency.rules"
install -D -m 0644 "$OS_DIR/common/systemd/system.conf.d/10-quack-shutdown.conf" \
    "$ROOTFS/etc/systemd/system.conf.d/10-quack-shutdown.conf"
install -D -m 0644 "$OS_DIR/common/systemd/system.conf.d/99-quack-nofile.conf" \
    "$ROOTFS/etc/systemd/system.conf.d/99-quack-nofile.conf"
install -D -m 0644 "$OS_DIR/common/systemd/system.conf.d/99-quack-nofile.conf" \
    "$ROOTFS/usr/share/quack/os/99-quack-nofile.conf"
install -D -m 0644 "$OS_DIR/common/systemd/user@.service.d/10-quack-shutdown.conf" \
    "$ROOTFS/etc/systemd/system/user@.service.d/10-quack-shutdown.conf"
install -D -m 0644 "$OS_DIR/common/systemd/user@.service.d/10-quack-shutdown.conf" \
    "$ROOTFS/usr/share/quack/os/user@.service.d/10-quack-shutdown.conf"
install -D -m 0644 "$OS_DIR/common/systemd/journald.conf.d/10-quack-journald.conf" \
    "$ROOTFS/etc/systemd/journald.conf.d/10-quack-journald.conf"
install -D -m 0644 "$OS_DIR/common/systemd/resolved.conf.d/10-quack-nomcast.conf" \
    "$ROOTFS/etc/systemd/resolved.conf.d/10-quack-nomcast.conf"
install -D -m 0644 "$OS_DIR/common/systemd/defer-boot.conf" \
    "$ROOTFS/usr/share/quack/os/defer-boot.conf"
install -D -m 0644 "$OS_DIR/common/systemd/defer-boot.conf" \
    "$ROOTFS/etc/systemd/system/btproxy.service.d/10-quack-defer.conf"
install -D -m 0644 "$OS_DIR/common/systemd/defer-boot.conf" \
    "$ROOTFS/etc/systemd/system/mediamtx.service.d/10-quack-defer.conf"
install -D -m 0644 "$REPO_ROOT/packaging/mediamtx.service.d/20-quack-log-level.conf" \
    "$ROOTFS/etc/systemd/system/mediamtx.service.d/20-quack-log-level.conf"
install -D -m 0644 "$OS_DIR/common/systemd/defer-boot.conf" \
    "$ROOTFS/etc/systemd/system/quack-camera-gate.service.d/10-quack-defer.conf"
install -D -m 0644 "$OS_DIR/common/network/iwd-main.conf" \
    "$ROOTFS/usr/share/quack/os/network/iwd-main.conf"
install -D -m 0644 "$OS_DIR/common/network/20-quack-wireless.network" \
    "$ROOTFS/usr/share/quack/os/network/20-quack-wireless.network"

# 2. Install packaging/ appliance units and boot splash helpers
install -D -m 0644 "$REPO_ROOT/packaging/99-quack-appliance.conf" \
    "$ROOTFS/etc/sysctl.d/99-quack-appliance.conf"
install -D -m 0644 "$REPO_ROOT/packaging/99-quack-appliance.conf" \
    "$ROOTFS/usr/share/quack/os/99-quack-appliance.conf"
install -D -m 0644 "$REPO_ROOT/packaging/quack-zram.service" \
    "$ROOTFS/etc/systemd/system/quack-zram.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-zram.service" \
    "$ROOTFS/usr/share/quack/os/quack-zram.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-perf-tune.service" \
    "$ROOTFS/etc/systemd/system/quack-perf-tune.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-perf-tune.service" \
    "$ROOTFS/usr/share/quack/os/quack-perf-tune.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-turbo.conf" \
    "$ROOTFS/etc/systemd/system/quack.service.d/10-quack-turbo.conf"
install -D -m 0644 "$REPO_ROOT/packaging/quack-turbo.conf" \
    "$ROOTFS/usr/share/quack/os/quack.service.d/10-quack-turbo.conf"
install -D -m 0755 "$REPO_ROOT/packaging/quack-boot-splash" \
    "$ROOTFS/usr/local/sbin/quack-boot-splash"
install -D -m 0644 "$REPO_ROOT/packaging/quack-boot-splash.service" \
    "$ROOTFS/etc/systemd/system/quack-boot-splash.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-boot-splash.service" \
    "$ROOTFS/usr/share/quack/os/quack-boot-splash.service"
install -D -m 0755 "$REPO_ROOT/packaging/quack-splash-sync" \
    "$ROOTFS/usr/local/sbin/quack-splash-sync"
install -D -m 0644 "$REPO_ROOT/packaging/quack-splash-sync.path" \
    "$ROOTFS/etc/systemd/system/quack-splash-sync.path"
install -D -m 0644 "$REPO_ROOT/packaging/quack-splash-sync.path" \
    "$ROOTFS/usr/share/quack/os/quack-splash-sync.path"
install -D -m 0644 "$REPO_ROOT/packaging/quack-splash-sync.service" \
    "$ROOTFS/etc/systemd/system/quack-splash-sync.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-splash-sync.service" \
    "$ROOTFS/usr/share/quack/os/quack-splash-sync.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack.service" \
    "$ROOTFS/usr/share/quack/os/quack.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack-web.service" \
    "$ROOTFS/usr/share/quack/os/quack-web.service"
install -D -m 0644 "$REPO_ROOT/packaging/quack.nft" \
    "$ROOTFS/usr/share/quack/os/quack.nft"
install -D -m 0755 "$REPO_ROOT/packaging/quack-camera-publisher" \
    "$ROOTFS/usr/share/quack/os/quack-camera-publisher"
install -D -m 0755 "$REPO_ROOT/packaging/quack-camera-demand" \
    "$ROOTFS/usr/share/quack/os/quack-camera-demand"
install -D -m 0644 "$REPO_ROOT/packaging/quack-camera-publisher.service" \
    "$ROOTFS/usr/share/quack/os/quack-camera-publisher.service"
mkdir -p "$ROOTFS/etc/tmpfiles.d" "$ROOTFS/usr/share/quack/os"
cat > "$ROOTFS/etc/tmpfiles.d/quack-camera.conf" <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
d /run/quack-camera 0755 root root -
d /run/quack-camera/handoff 0755 quack quack -
EOF
chmod 0644 "$ROOTFS/etc/tmpfiles.d/quack-camera.conf"
install -D -m 0644 "$ROOTFS/etc/tmpfiles.d/quack-camera.conf" \
    "$ROOTFS/usr/share/quack/os/quack-camera.tmpfiles.conf"

# 3. Write QuackOS identity & board metadata
mkdir -p "$ROOTFS/etc"
cat > "$ROOTFS/etc/os-release" <<EOF
PRETTY_NAME="QuackOS 1.0 (${BOARD})"
NAME="QuackOS"
VERSION_ID="1.0"
VERSION="1.0 (${BOARD})"
ID=quackos
ID_LIKE=debian
QUACK_BOARD="${BOARD}"
QUACK_ARCH="${BOARD_ARCH}"
EOF
chmod 0644 "$ROOTFS/etc/os-release"
install -D -m 0644 "$BOARD_DIR/board.env" "$ROOTFS/etc/quack-board.env"

# 4. Enable/mask core QuackOS systemd units inside target rootfs
if command -v systemctl >/dev/null 2>&1; then
    systemctl --root="$ROOTFS" mask getty@tty1.service >/dev/null
    systemctl --root="$ROOTFS" mask NetworkManager-wait-online.service >/dev/null
    systemctl --root="$ROOTFS" mask systemd-networkd-wait-online.service >/dev/null
    systemctl --root="$ROOTFS" enable quack-zram.service >/dev/null 2>&1
    systemctl --root="$ROOTFS" enable quack-perf-tune.service >/dev/null 2>&1
    systemctl --root="$ROOTFS" enable quack-boot-splash.service >/dev/null 2>&1
else
    ln -sf /dev/null "$ROOTFS/etc/systemd/system/getty@tty1.service"
    ln -sf /dev/null "$ROOTFS/etc/systemd/system/NetworkManager-wait-online.service"
    ln -sf /dev/null "$ROOTFS/etc/systemd/system/systemd-networkd-wait-online.service"
    mkdir -p "$ROOTFS/etc/systemd/system/multi-user.target.wants" \
             "$ROOTFS/etc/systemd/system/sysinit.target.wants"
    ln -sf /etc/systemd/system/quack-zram.service \
        "$ROOTFS/etc/systemd/system/multi-user.target.wants/quack-zram.service"
    ln -sf /etc/systemd/system/quack-perf-tune.service \
        "$ROOTFS/etc/systemd/system/multi-user.target.wants/quack-perf-tune.service"
    ln -sf /etc/systemd/system/quack-boot-splash.service \
        "$ROOTFS/etc/systemd/system/sysinit.target.wants/quack-boot-splash.service"
fi

# 5. Apply board-specific overlay
"$BOARD_DIR/apply.sh" "$ROOTFS"

# 6. Generate board-specific boot splash assets (unless --skip-splash)
if [ "$SKIP_SPLASH" -eq 0 ]; then
    SPLASH_OUT="$ROOTFS/usr/share/quack/boot"
    mkdir -p "$SPLASH_OUT"
    if python3 "$REPO_ROOT/tools/build-boot-splash.py" --help 2>/dev/null | grep -q -- '--panel-w'; then
        python3 "$REPO_ROOT/tools/build-boot-splash.py" \
            --out "$SPLASH_OUT" \
            --panel-w "$PANEL_W" \
            --panel-h "$PANEL_H" \
            --landscape-rot "$LANDSCAPE_ROT" \
            --splash-format "$SPLASH_FMT"
    else
        python3 "$REPO_ROOT/tools/build-boot-splash.py" --out "$SPLASH_OUT"
        if [ "${SPLASH_FMT:-}" = "fb0-only" ]; then
            rm -f "$SPLASH_OUT"/splash-*.bin
        fi
    fi
fi

# 7. Install quack-os-migrate + sequential migrations. Seed markers only in a new image.
install -D -m 0755 "$OS_DIR/common/bin/quack-os-migrate" \
    "$ROOTFS/usr/local/sbin/quack-os-migrate"

mkdir -p "$ROOTFS/usr/share/quack/os/migrations"
shopt -s nullglob
migration_files=("$OS_DIR/migrations"/*.sh)
shopt -u nullglob
[ "${#migration_files[@]}" -gt 0 ] || die "no migration files found in $OS_DIR/migrations"

for mf in "${migration_files[@]}"; do
    install -D -m 0644 "$mf" "$ROOTFS/usr/share/quack/os/migrations/$(basename "$mf")"
done

seed_markers=true
if [ "$ROOTFS" -ef / ]; then
    seed_markers=false
else
    "$OS_DIR/common/bin/quack-os-migrate" \
        --first-install \
        --migrations-dir "$ROOTFS/usr/share/quack/os/migrations" \
        --state-dir "$ROOTFS/var/lib/quack/os-migrations" \
        --lock-file "$LOCK_FILE"
fi

# 8. Verify installed overlay artifacts
required_files=(
    "$ROOTFS/etc/os-release"
    "$ROOTFS/etc/quack-board"
    "$ROOTFS/etc/quack-board.env"
    "$ROOTFS/etc/dpkg/dpkg.cfg.d/90-quack-nodoc"
    "$ROOTFS/etc/modprobe.d/90-quack-usb-nosuspend.conf"
    "$ROOTFS/etc/udev/rules.d/60-quack-io-scheduler.rules"
    "$ROOTFS/etc/udev/rules.d/60-quack-hw-perms.rules"
    "$ROOTFS/etc/udev/rules.d/99-quack-wifi-lowlatency.rules"
    "$ROOTFS/etc/systemd/system.conf.d/10-quack-shutdown.conf"
    "$ROOTFS/etc/systemd/system.conf.d/99-quack-nofile.conf"
    "$ROOTFS/etc/systemd/system/user@.service.d/10-quack-shutdown.conf"
    "$ROOTFS/etc/systemd/journald.conf.d/10-quack-journald.conf"
    "$ROOTFS/etc/systemd/resolved.conf.d/10-quack-nomcast.conf"
    "$ROOTFS/etc/sysctl.d/99-quack-appliance.conf"
    "$ROOTFS/etc/systemd/system/quack-zram.service"
    "$ROOTFS/etc/systemd/system/quack-perf-tune.service"
    "$ROOTFS/etc/systemd/system/quack.service.d/10-quack-turbo.conf"
    "$ROOTFS/etc/systemd/system/btproxy.service.d/10-quack-defer.conf"
    "$ROOTFS/etc/systemd/system/mediamtx.service.d/10-quack-defer.conf"
    "$ROOTFS/etc/systemd/system/mediamtx.service.d/20-quack-log-level.conf"
    "$ROOTFS/etc/systemd/system/quack-camera-gate.service.d/10-quack-defer.conf"
    "$ROOTFS/usr/share/quack/os/defer-boot.conf"
    "$ROOTFS/usr/share/quack/os/network/iwd-main.conf"
    "$ROOTFS/usr/share/quack/os/network/20-quack-wireless.network"
    "$ROOTFS/etc/systemd/system/quack-boot-splash.service"
    "$ROOTFS/etc/systemd/system/quack-splash-sync.path"
    "$ROOTFS/etc/systemd/system/quack-splash-sync.service"
    "$ROOTFS/usr/local/sbin/quack-boot-splash"
    "$ROOTFS/usr/local/sbin/quack-splash-sync"
    "$ROOTFS/usr/local/sbin/quack-os-migrate"
    "$ROOTFS/usr/local/sbin/quack-perf-tune"
    "$ROOTFS/usr/local/sbin/quack-wifi-tune"
    "$ROOTFS/usr/local/bin/quackfetch"
    "$ROOTFS/usr/local/bin/quack-bench"
    "$ROOTFS/usr/share/quack/os/packages.txt"
    "$ROOTFS/usr/share/quack/os/duck.ascii"
    "$ROOTFS/usr/share/quack/os/quackfetch"
    "$ROOTFS/usr/share/quack/os/quack-perf-tune"
    "$ROOTFS/usr/share/quack/os/quack-wifi-tune"
    "$ROOTFS/usr/share/quack/os/quack-bench"
    "$ROOTFS/usr/share/quack/os/99-quack-appliance.conf"
    "$ROOTFS/usr/share/quack/os/quack-perf-tune.service"
    "$ROOTFS/usr/share/quack/os/quack.service.d/10-quack-turbo.conf"
    "$ROOTFS/usr/share/quack/os/quack.service"
    "$ROOTFS/usr/share/quack/os/quack-web.service"
    "$ROOTFS/usr/share/quack/os/quack.nft"
    "$ROOTFS/usr/share/quack/os/quack-camera-publisher"
    "$ROOTFS/usr/share/quack/os/quack-camera-demand"
    "$ROOTFS/usr/share/quack/os/quack-camera-publisher.service"
    "$ROOTFS/etc/tmpfiles.d/quack-camera.conf"
    "$ROOTFS/usr/share/quack/os/quack-camera.tmpfiles.conf"
    "$ROOTFS/usr/share/quack/os/60-quack-hw-perms.rules"
    "$ROOTFS/usr/share/quack/os/99-quack-wifi-lowlatency.rules"
    "$ROOTFS/usr/share/quack/os/90-quack-usb-nosuspend.conf"
    "$ROOTFS/usr/share/quack/os/99-quack-nofile.conf"
    "$ROOTFS/usr/share/quack/os/user@.service.d/10-quack-shutdown.conf"
    "$ROOTFS/etc/profile.d/90-quack-ssh-motd.sh"
    "$ROOTFS/usr/share/quack/os/90-quack-ssh-motd.sh"
    "$ROOTFS/etc/xdg/neofetch/config.conf"
    "$ROOTFS/etc/skel/.config/neofetch/config.conf"
    "$ROOTFS/root/.config/neofetch/config.conf"
    "$ROOTFS/usr/share/quack/os/neofetch/config.conf"
)

if [ "$BOARD" = "thinksmart-view" ]; then
    required_files+=(
        "$ROOTFS/etc/systemd/system.conf.d/60-quack-qcom-watchdog.conf"
        "$ROOTFS/etc/systemd/system/quack-fw-loader.service"
    )
fi

for rf in "${required_files[@]}"; do
    [ -e "$rf" ] || die "verification failed: missing $rf"
done

if [ ! -e "$ROOTFS/usr/local/bin/neofetch" ] && [ ! -e "$ROOTFS/usr/bin/neofetch" ]; then
    die "verification failed: missing neofetch command or fallback symlink"
fi

required_symlinks=(
    "$ROOTFS/etc/systemd/system/getty@tty1.service"
    "$ROOTFS/etc/systemd/system/NetworkManager-wait-online.service"
    "$ROOTFS/etc/systemd/system/systemd-networkd-wait-online.service"
    "$ROOTFS/etc/systemd/system/multi-user.target.wants/quack-zram.service"
    "$ROOTFS/etc/systemd/system/multi-user.target.wants/quack-perf-tune.service"
    "$ROOTFS/etc/systemd/system/sysinit.target.wants/quack-boot-splash.service"
)

if [ "$BOARD" = "thinksmart-view" ]; then
    required_symlinks+=(
        "$ROOTFS/etc/systemd/system/sysinit.target.wants/quack-fw-loader.service"
    )
fi

for rl in "${required_symlinks[@]}"; do
    [ -L "$rl" ] || die "verification failed: missing systemd symlink $rl"
done

for mf in "${migration_files[@]}"; do
    mname="$(basename "$mf")"
    [ -f "$ROOTFS/usr/share/quack/os/migrations/$mname" ] || \
        die "verification failed: missing staged migration $mname"
    ! "$seed_markers" || [ -f "$ROOTFS/var/lib/quack/os-migrations/$mname" ] || \
        die "verification failed: missing first-install marker $mname"
done

if [ "$SKIP_SPLASH" -eq 0 ]; then
    [ -f "$ROOTFS/usr/share/quack/boot/fb0-landscape.bgrx.gz" ] || \
        die "verification failed: missing fb0-landscape.bgrx.gz"
    [ -f "$ROOTFS/usr/share/quack/boot/fb0-portrait.bgrx.gz" ] || \
        die "verification failed: missing fb0-portrait.bgrx.gz"
fi

file_count=$((${#required_files[@]} + ${#required_symlinks[@]} + ${#migration_files[@]}))

log "summary: board=${BOARD} arch=${BOARD_ARCH} panel=${PANEL_W}x${PANEL_H} rot=${LANDSCAPE_ROT} splash=${SPLASH_FMT} (skip_splash=${SKIP_SPLASH})"
log "summary: verified ${file_count} listed overlay files/symlinks (dry_run=${DRY_RUN}, seed_markers=${seed_markers})"
