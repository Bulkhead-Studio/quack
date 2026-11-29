# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Defer non-UI boot daemons (btproxy, mediamtx, quack-camera-gate) until after
# home-companion.service starts and lower their CPU/I/O scheduling priority.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
else
    unset QUACK_TARGET_ROOT || true
fi

SHARE_OS="${TARGET_ROOT}/usr/share/quack/os"
DEFER_CONF="${SHARE_OS}/defer-boot.conf"

if [ -f "$DEFER_CONF" ]; then
    for unit in btproxy mediamtx quack-camera-gate; do
        install -D -m 0644 "$DEFER_CONF" \
            "${TARGET_ROOT}/etc/systemd/system/${unit}.service.d/10-quack-defer.conf"
    done
fi

if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
