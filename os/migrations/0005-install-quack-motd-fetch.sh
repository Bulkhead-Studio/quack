# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Install QuackOS Warm Ivory Duck SSH login banner, quackfetch, and neofetch config/fallback.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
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

copy_with_mode "$SHARE_OS/quackfetch" "${TARGET_ROOT}/usr/local/bin/quackfetch" 0755
copy_with_mode "$SHARE_OS/90-quack-ssh-motd.sh" "${TARGET_ROOT}/etc/profile.d/90-quack-ssh-motd.sh" 0644
copy_with_mode "$SHARE_OS/neofetch/config.conf" "${TARGET_ROOT}/etc/xdg/neofetch/config.conf" 0644
copy_with_mode "$SHARE_OS/neofetch/config.conf" "${TARGET_ROOT}/etc/skel/.config/neofetch/config.conf" 0644
copy_with_mode "$SHARE_OS/neofetch/config.conf" "${TARGET_ROOT}/root/.config/neofetch/config.conf" 0644

if [ -x "${TARGET_ROOT}/usr/local/bin/quackfetch" ] && \
   [ ! -e "${TARGET_ROOT}/usr/bin/neofetch" ] && \
   [ ! -e "${TARGET_ROOT}/usr/local/bin/neofetch" ]; then
    mkdir -p "${TARGET_ROOT}/usr/local/bin"
    ln -sf quackfetch "${TARGET_ROOT}/usr/local/bin/neofetch"
fi
