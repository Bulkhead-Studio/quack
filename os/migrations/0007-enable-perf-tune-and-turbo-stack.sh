# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Install/update QuackOS turbo sysctl, hw-perms udev rules, quack-perf-tune,
# quack-bench, and quack turbo drop-in, and enable quack-perf-tune.service.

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

copy_with_mode "$SHARE_OS/99-quack-appliance.conf" \
    "${TARGET_ROOT}/etc/sysctl.d/99-quack-appliance.conf" 0644
copy_with_mode "$SHARE_OS/60-quack-hw-perms.rules" \
    "${TARGET_ROOT}/etc/udev/rules.d/60-quack-hw-perms.rules" 0644
copy_with_mode "$SHARE_OS/quack-perf-tune" \
    "${TARGET_ROOT}/usr/local/sbin/quack-perf-tune" 0755
copy_with_mode "$SHARE_OS/quack-perf-tune.service" \
    "${TARGET_ROOT}/etc/systemd/system/quack-perf-tune.service" 0644
copy_with_mode "$SHARE_OS/quack-bench" \
    "${TARGET_ROOT}/usr/local/bin/quack-bench" 0755

if [ -f "$SHARE_OS/quack.service.d/10-quack-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/quack.service.d/10-quack-turbo.conf" \
        "${TARGET_ROOT}/etc/systemd/system/quack.service.d/10-quack-turbo.conf" 0644
elif [ -f "$SHARE_OS/quack-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/quack-turbo.conf" \
        "${TARGET_ROOT}/etc/systemd/system/quack.service.d/10-quack-turbo.conf" 0644
elif [ -f "$SHARE_OS/home-companion.service.d/10-quack-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/home-companion.service.d/10-quack-turbo.conf" \
        "${TARGET_ROOT}/etc/systemd/system/home-companion.service.d/10-quack-turbo.conf" 0644
elif [ -f "$SHARE_OS/home-companion-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/home-companion-turbo.conf" \
        "${TARGET_ROOT}/etc/systemd/system/home-companion.service.d/10-quack-turbo.conf" 0644
fi

if [ -n "$TARGET_ROOT" ]; then
    if [ -f "${TARGET_ROOT}/etc/systemd/system/quack-perf-tune.service" ]; then
        systemctl --root="$TARGET_ROOT" enable quack-perf-tune.service
    fi
else
    if [ -f /etc/sysctl.d/99-quack-appliance.conf ] && command -v sysctl >/dev/null 2>&1; then
        sysctl -p /etc/sysctl.d/99-quack-appliance.conf >/dev/null 2>&1 || true
    fi
    if [ -f /etc/udev/rules.d/60-quack-hw-perms.rules ] && command -v udevadm >/dev/null 2>&1 && [ -d /run/udev ]; then
        udevadm control --reload-rules >/dev/null 2>&1 || true
    fi
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        if [ -f /etc/systemd/system/quack-perf-tune.service ] || systemctl list-unit-files quack-perf-tune.service --no-legend 2>/dev/null | grep -q '^quack-perf-tune\.service'; then
            systemctl enable --now quack-perf-tune.service
        fi
    elif [ -f /etc/systemd/system/quack-perf-tune.service ]; then
        mkdir -p /etc/systemd/system/multi-user.target.wants
        ln -sf /etc/systemd/system/quack-perf-tune.service /etc/systemd/system/multi-user.target.wants/quack-perf-tune.service
    fi
fi
