# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Accelerate boot & network: mask wait-online and unused background units, install
# user@.service stop timeout, NOFILE limits, USB nosuspend, and Wi-Fi low-latency rules.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
else
    unset QUACK_TARGET_ROOT || true
fi

SHARE_OS="${TARGET_ROOT}/usr/share/quack/os"

copy_with_mode() {
    local src="$1"
    local dst="$2"
    local mode="$3"
    if [ -f "$src" ]; then
        install -D -m "$mode" "$src" "$dst"
    fi
}

unit_exists() {
    local unit="$1"
    local dir
    for dir in \
        "${TARGET_ROOT}/etc/systemd/system" \
        "${TARGET_ROOT}/lib/systemd/system" \
        "${TARGET_ROOT}/usr/lib/systemd/system"; do
        if [ -e "${dir}/${unit}" ]; then
            return 0
        fi
    done
    if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        if systemctl list-unit-files "$unit" --no-legend 2>/dev/null | grep -q "^${unit}"; then
            return 0
        fi
    fi
    return 1
}

mask_unit() {
    local unit="$1"
    if [ -n "$TARGET_ROOT" ]; then
        mkdir -p "${TARGET_ROOT}/etc/systemd/system"
        systemctl --root="$TARGET_ROOT" mask "$unit" >/dev/null 2>&1 || true
    elif [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl mask "$unit" >/dev/null 2>&1 || true
    else
        mkdir -p /etc/systemd/system
        ln -sf /dev/null "/etc/systemd/system/${unit}"
    fi
}

# Unconditionally mask wait-online units so boot never stalls on DHCP/carrier.
mask_unit "NetworkManager-wait-online.service"
mask_unit "systemd-networkd-wait-online.service"

for optional_unit in \
    ModemManager.service \
    e2scrub_reap.service \
    man-db.timer \
    dpkg-db-backup.timer; do
    if unit_exists "$optional_unit"; then
        mask_unit "$optional_unit"
    fi
done

copy_with_mode "$SHARE_OS/user@.service.d/10-quack-shutdown.conf" \
    "${TARGET_ROOT}/etc/systemd/system/user@.service.d/10-quack-shutdown.conf" 0644
copy_with_mode "$SHARE_OS/99-quack-nofile.conf" \
    "${TARGET_ROOT}/etc/systemd/system.conf.d/99-quack-nofile.conf" 0644
copy_with_mode "$SHARE_OS/90-quack-usb-nosuspend.conf" \
    "${TARGET_ROOT}/etc/modprobe.d/90-quack-usb-nosuspend.conf" 0644
copy_with_mode "$SHARE_OS/99-quack-wifi-lowlatency.rules" \
    "${TARGET_ROOT}/etc/udev/rules.d/99-quack-wifi-lowlatency.rules" 0644
copy_with_mode "$SHARE_OS/quack-wifi-tune" \
    "${TARGET_ROOT}/usr/local/sbin/quack-wifi-tune" 0755

if [ -z "$TARGET_ROOT" ]; then
    if command -v udevadm >/dev/null 2>&1 && [ -d /run/udev ]; then
        udevadm control --reload-rules >/dev/null 2>&1 || true
    fi
    if [ -x /usr/local/sbin/quack-wifi-tune ]; then
        /usr/local/sbin/quack-wifi-tune auto || true
    fi
fi
