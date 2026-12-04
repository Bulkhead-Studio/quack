# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

set -eu

TARGET_ROOT=""
if [ "$#" -gt 0 ]; then
    # Explicit offline image-build rootfs passed by os/build-quackos.sh.
    if [ "$#" -ne 1 ] || [ -z "$1" ] || [ ! -d "$1" ]; then
        echo "error: 0010-disable-raw-splash-watcher.sh expects a single existing rootfs directory" >&2
        exit 2
    fi
    case "$1" in
        /*) TARGET_ROOT="${1%/}" ;;
        *)
            echo "error: 0010-disable-raw-splash-watcher.sh rootfs must be an absolute path" >&2
            exit 2
            ;;
    esac
elif [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="${QUACK_TARGET_ROOT%/}"
else
    unset QUACK_TARGET_ROOT || true
fi

unit=quack-splash-sync.path
if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && [ -f "/etc/systemd/system/$unit" ]; then
    systemctl disable --now "$unit"
fi
rm -f "${TARGET_ROOT}/etc/systemd/system/multi-user.target.wants/$unit"
