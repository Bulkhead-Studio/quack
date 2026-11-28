# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Apply QuackOS sysctl tuning (99-quack-appliance.conf), kyber I/O scheduler udev
# rules (60-quack-io-scheduler.rules), and enable 512 MiB zram swap (quack-zram.service).

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
fi

SHARE_OS="${TARGET_ROOT}/usr/share/quack/os"

copy_if_available() {
    local src="$1"
    local dst="$2"
    if [ -f "$src" ] && [ ! -e "$dst" ]; then
        install -D -m 0644 "$src" "$dst"
    fi
}

copy_if_available "$SHARE_OS/99-quack-appliance.conf" "${TARGET_ROOT}/etc/sysctl.d/99-quack-appliance.conf"
copy_if_available "$SHARE_OS/60-quack-io-scheduler.rules" "${TARGET_ROOT}/etc/udev/rules.d/60-quack-io-scheduler.rules"
copy_if_available "$SHARE_OS/quack-zram.service" "${TARGET_ROOT}/etc/systemd/system/quack-zram.service"

if [ -n "$TARGET_ROOT" ]; then
    if [ -f "${TARGET_ROOT}/etc/systemd/system/quack-zram.service" ]; then
        systemctl --root="$TARGET_ROOT" enable quack-zram.service
    fi
else
    if [ -f /etc/sysctl.d/99-quack-appliance.conf ] && command -v sysctl >/dev/null 2>&1; then
        sysctl -p /etc/sysctl.d/99-quack-appliance.conf >/dev/null 2>&1 || true
    fi
    if [ -f /etc/udev/rules.d/60-quack-io-scheduler.rules ] && command -v udevadm >/dev/null 2>&1 && [ -d /run/udev ]; then
        udevadm control --reload-rules >/dev/null 2>&1 || true
        udevadm trigger --subsystem-match=block >/dev/null 2>&1 || true
    fi
    if [ -d /run/systemd/system ]; then
        if [ -f /etc/systemd/system/quack-zram.service ] || systemctl list-unit-files quack-zram.service --no-legend 2>/dev/null | grep -q '^quack-zram\.service'; then
            systemctl enable --now quack-zram.service
        fi
    elif [ -f /etc/systemd/system/quack-zram.service ]; then
        mkdir -p /etc/systemd/system/multi-user.target.wants
        ln -sf /etc/systemd/system/quack-zram.service /etc/systemd/system/multi-user.target.wants/quack-zram.service
    fi
fi
