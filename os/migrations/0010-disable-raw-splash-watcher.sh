# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

set -eu
root=${1:-/}
if [ "$#" -eq 0 ] && [ "$EUID" -ne 0 ]; then
    root=${QUACK_TARGET_ROOT:-/}
fi
unit=quack-splash-sync.path
if [ "$root" -ef / ] && [ -d /run/systemd/system ] && [ -f "/etc/systemd/system/$unit" ]; then
    systemctl disable --now "$unit"
fi
rm -f "$root/etc/systemd/system/multi-user.target.wants/$unit"
