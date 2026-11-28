# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Mask getty@tty1.service so zero console login text appears during boot.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
fi

if [ -n "$TARGET_ROOT" ]; then
    mkdir -p "$TARGET_ROOT/etc/systemd/system"
    systemctl --root="$TARGET_ROOT" mask getty@tty1.service
elif [ -d /run/systemd/system ]; then
    systemctl mask getty@tty1.service
else
    mkdir -p /etc/systemd/system
    ln -sf /dev/null /etc/systemd/system/getty@tty1.service
fi
