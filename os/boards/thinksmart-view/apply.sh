#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Apply thinksmart-view board overlay into a target rootfs.

set -euo pipefail

TARGET_ROOT="${1:?usage: apply.sh <target-rootfs>}"
BOARD_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$BOARD_DIR/../../.." && pwd)"

install -D -m 0644 "$BOARD_DIR/60-quack-qcom-watchdog.conf" \
    "$TARGET_ROOT/etc/systemd/system.conf.d/60-quack-qcom-watchdog.conf"

install -D -m 0644 "$REPO_ROOT/packaging/quack-fw-loader.service" \
    "$TARGET_ROOT/etc/systemd/system/quack-fw-loader.service"

mkdir -p "$TARGET_ROOT/etc"
printf 'thinksmart-view\n' > "$TARGET_ROOT/etc/quack-board"
chmod 0644 "$TARGET_ROOT/etc/quack-board"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --root="$TARGET_ROOT" enable quack-fw-loader.service
else
    mkdir -p "$TARGET_ROOT/etc/systemd/system/sysinit.target.wants"
    ln -sf /etc/systemd/system/quack-fw-loader.service \
        "$TARGET_ROOT/etc/systemd/system/sysinit.target.wants/quack-fw-loader.service"
fi
