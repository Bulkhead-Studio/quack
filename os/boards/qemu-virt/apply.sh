#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Apply qemu-virt board overlay into a target rootfs.

set -euo pipefail

TARGET_ROOT="${1:?usage: apply.sh <target-rootfs>}"

mkdir -p "$TARGET_ROOT/etc"
printf 'qemu-virt\n' > "$TARGET_ROOT/etc/quack-board"
chmod 0644 "$TARGET_ROOT/etc/quack-board"
