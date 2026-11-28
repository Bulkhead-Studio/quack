# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Display QuackOS Warm Ivory Duck SSH login banner only on interactive TTY SSH shells.
# Never emit stdout in non-interactive shells (scp, rsync, ssh host cmd).

case "$-" in
    *i*) ;;
    *) return 0 2>/dev/null || exit 0 ;;
esac

[ -t 1 ] || return 0 2>/dev/null || exit 0
[ -n "${SSH_TTY:-}${SSH_CONNECTION:-}" ] || return 0 2>/dev/null || exit 0
[ "${QUACK_NO_MOTD:-0}" != "1" ] || return 0 2>/dev/null || exit 0

if command -v quackfetch >/dev/null 2>&1; then
    quackfetch || true
elif [ -x /usr/local/bin/quackfetch ]; then
    /usr/local/bin/quackfetch || true
fi
