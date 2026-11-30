# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Enable Quack early /dev/fb0 boot splash.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
fi

if [ -n "$TARGET_ROOT" ]; then
    if [ -f "${TARGET_ROOT}/etc/systemd/system/quack-boot-splash.service" ]; then
        systemctl --root="$TARGET_ROOT" enable quack-boot-splash.service
    fi
elif [ -d /run/systemd/system ]; then
    systemctl enable quack-boot-splash.service
else
    if [ -f /etc/systemd/system/quack-boot-splash.service ]; then
        mkdir -p /etc/systemd/system/sysinit.target.wants
        ln -sf /etc/systemd/system/quack-boot-splash.service /etc/systemd/system/sysinit.target.wants/quack-boot-splash.service
    fi
fi
