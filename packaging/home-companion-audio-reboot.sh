#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# ExecStopPost runs as root. Claim the persistent marker as the service user.
set -u
[ "${EXIT_CODE:-exited}" = exited ] && [ "${EXIT_STATUS:-}" = 6 ] || exit 0
[ "$#" = 1 ] || exit 0
marker=$1
[ ! -L "$marker" ] && [ ! -e "$marker" ] || exit 0
read -r uptime _ < "${HC_UPTIME_FILE:-/proc/uptime}" || exit 0
seconds=${uptime%%.*}
case $seconds in ''|*[!0-9]*) exit 0 ;; esac
[ "$seconds" -ge 300 ] || exit 0

# Publish a regular file without replacing or following anything already at the marker.
as_service_user() { runuser -u home-companion -- "$@"; }
tmp=$(as_service_user mktemp -- "$marker.XXXXXX") || exit 0
trap 'as_service_user rm -f -- "$tmp"' EXIT
as_service_user ln -T -- "$tmp" "$marker" || exit 0
# Check last. The updater is a oneshot and may still roll back while "activating".
if state=$(systemctl show -p ActiveState --value home-companion-update.service); then
    case $state in
        inactive|failed)
            echo "Audio device did not start after retries. Requesting one recovery reboot."
            systemctl --no-block reboot && exit 0 ;;
    esac
fi
as_service_user rm -f -- "$marker"
exit 0
