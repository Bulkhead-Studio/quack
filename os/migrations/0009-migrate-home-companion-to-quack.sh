# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Convergent migration from legacy `home-companion` paths, config, drop-ins, and
# systemd units to `quack` while keeping compatibility symlinks and systemd
# aliases so live devices upgrade cleanly without losing secrets or hitting 203/EXEC.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
else
    unset QUACK_TARGET_ROOT || true
fi

SHARE_OS="${TARGET_ROOT}/usr/share/quack/os"
UNITS_DIR="${TARGET_ROOT}/etc/systemd/system"

copy_with_mode() {
    local src="$1"
    local dst="$2"
    local mode="$3"
    if [ -f "$src" ]; then
        install -D -m "$mode" "$src" "$dst"
    fi
}

# Move a legacy directory to its new path (or merge non-conflicting entries if
# both exist) and leave a compatibility symlink pointing at the canonical path.
migrate_dir_with_symlink() {
    local old_rel="$1"
    local new_rel="$2"
    local old_path="${TARGET_ROOT}${old_rel}"
    local new_path="${TARGET_ROOT}${new_rel}"

    if [ -d "$old_path" ] && [ ! -L "$old_path" ]; then
        if [ ! -e "$new_path" ] && [ ! -L "$new_path" ]; then
            mkdir -p "$(dirname "$new_path")"
            mv "$old_path" "$new_path"
            ln -s "$new_rel" "$old_path"
        elif [ -d "$new_path" ] && [ ! -L "$new_path" ]; then
            local entry base
            shopt -s dotglob nullglob
            for entry in "$old_path"/*; do
                base="$(basename "$entry")"
                if [ ! -e "$new_path/$base" ] && [ ! -L "$new_path/$base" ]; then
                    mv "$entry" "$new_path/$base"
                fi
            done
            shopt -u dotglob nullglob
            if rmdir "$old_path" 2>/dev/null; then
                ln -s "$new_rel" "$old_path"
            fi
        fi
    elif [ -d "$new_path" ] && [ ! -e "$old_path" ] && [ ! -L "$old_path" ]; then
        mkdir -p "$(dirname "$old_path")"
        ln -s "$new_rel" "$old_path"
    fi
}

# 1. Migrate config, installation, state, and cache directories with symlink fallbacks.
migrate_dir_with_symlink /etc/home-companion /etc/quack
migrate_dir_with_symlink /opt/home-companion /opt/quack
migrate_dir_with_symlink /var/lib/home-companion /var/lib/quack
migrate_dir_with_symlink /var/cache/home-companion /var/cache/quack
migrate_dir_with_symlink /var/lib/home-companion-web /var/lib/quack-web
migrate_dir_with_symlink /var/cache/home-companion-web /var/cache/quack-web

# Rename /etc/quack/home-companion.toml -> /etc/quack/quack.toml and keep a
# relative symlink so legacy `/etc/home-companion/home-companion.toml` resolves.
ETC_QUACK="${TARGET_ROOT}/etc/quack"
if [ -d "$ETC_QUACK" ]; then
    if [ -f "$ETC_QUACK/home-companion.toml" ] && [ ! -L "$ETC_QUACK/home-companion.toml" ] \
        && [ ! -e "$ETC_QUACK/quack.toml" ] && [ ! -L "$ETC_QUACK/quack.toml" ]; then
        mv "$ETC_QUACK/home-companion.toml" "$ETC_QUACK/quack.toml"
    fi
    if [ -f "$ETC_QUACK/quack.toml" ] && [ ! -e "$ETC_QUACK/home-companion.toml" ] && [ ! -L "$ETC_QUACK/home-companion.toml" ]; then
        ln -s quack.toml "$ETC_QUACK/home-companion.toml"
    fi
fi

# Prevent 203/EXEC if 0009 runs before new binaries are installed into /opt/quack.
# Relative fallback symlinks are atomically replaced when install.sh deploys binaries.
OPT_QUACK="${TARGET_ROOT}/opt/quack"
if [ -d "$OPT_QUACK" ]; then
    for pair in "quack:home-companion" "quack-web:home-companion-web" "quack-audio-reboot.sh:home-companion-audio-reboot.sh"; do
        new_bin="${pair%%:*}"
        old_bin="${pair#*:}"
        if [ ! -e "$OPT_QUACK/$new_bin" ] && [ ! -L "$OPT_QUACK/$new_bin" ] && [ -e "$OPT_QUACK/$old_bin" ]; then
            ln -s "$old_bin" "$OPT_QUACK/$new_bin"
        fi
    done
fi

# 2. Preserve custom drop-ins from home-companion*.service.d/ before refreshing units
#    so secrets (quack-secrets.conf), camera perms, Mesa GMEM, and QUACK_SILENT_STARTUP
#    overrides are active before daemon-reload / service start.
dropin_target_mode() {
    local src="$1"
    local base src_mode
    base="$(basename "$src")"
    src_mode="$(stat -c '%a' "$src" 2>/dev/null || echo '644')"
    case "${base,,}" in
        *secret*)
            printf '%04o\n' "$(( 0$src_mode & 0600 ))"
            return
            ;;
    esac
    printf '%04o\n' "$(( 0$src_mode & 0644 ))"
}

if [ -d "$UNITS_DIR/home-companion.service.d" ]; then
    shopt -s nullglob
    for dropin in "$UNITS_DIR/home-companion.service.d"/*.conf; do
        base="$(basename "$dropin")"
        if [ "$base" = "10-quack-turbo.conf" ]; then
            continue
        fi
        dst="$UNITS_DIR/quack.service.d/$base"
        if [ ! -e "$dst" ] && [ ! -L "$dst" ]; then
            dst_mode="$(dropin_target_mode "$dropin")"
            mkdir -p "$UNITS_DIR/quack.service.d"
            (
                umask 077
                sed -e 's/-g home-companion/-g quack/g' \
                    -e 's/chgrp home-companion/chgrp quack/g' \
                    -e 's/chown home-companion/chown quack/g' \
                    "$dropin" > "$dst.tmp"
                chmod "$dst_mode" "$dst.tmp"
                mv -f "$dst.tmp" "$dst"
            )
        fi
    done
    shopt -u nullglob
fi

if [ -d "$UNITS_DIR/home-companion-web.service.d" ]; then
    shopt -s nullglob
    for dropin in "$UNITS_DIR/home-companion-web.service.d"/*.conf; do
        base="$(basename "$dropin")"
        dst="$UNITS_DIR/quack-web.service.d/$base"
        if [ ! -e "$dst" ] && [ ! -L "$dst" ]; then
            dst_mode="$(dropin_target_mode "$dropin")"
            mkdir -p "$UNITS_DIR/quack-web.service.d"
            (
                umask 077
                cp "$dropin" "$dst.tmp"
                chmod "$dst_mode" "$dst.tmp"
                mv -f "$dst.tmp" "$dst"
            )
        fi
    done
    shopt -u nullglob
fi

# Refresh QuackOS drop-ins, udev rules, helpers, and units staged under /usr/share/quack/os.
if [ -f "$SHARE_OS/quack.service.d/10-quack-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/quack.service.d/10-quack-turbo.conf" \
        "$UNITS_DIR/quack.service.d/10-quack-turbo.conf" 0644
elif [ -f "$SHARE_OS/quack-turbo.conf" ]; then
    copy_with_mode "$SHARE_OS/quack-turbo.conf" \
        "$UNITS_DIR/quack.service.d/10-quack-turbo.conf" 0644
fi

if [ -f "$UNITS_DIR/home-companion.service.d/10-quack-turbo.conf" ]; then
    rm -f "$UNITS_DIR/home-companion.service.d/10-quack-turbo.conf"
    rmdir "$UNITS_DIR/home-companion.service.d" 2>/dev/null || true
fi

if [ -f "$SHARE_OS/defer-boot.conf" ]; then
    for unit in btproxy mediamtx quack-camera-gate; do
        copy_with_mode "$SHARE_OS/defer-boot.conf" \
            "$UNITS_DIR/${unit}.service.d/10-quack-defer.conf" 0644
    done
fi

copy_with_mode "$SHARE_OS/60-quack-hw-perms.rules" \
    "${TARGET_ROOT}/etc/udev/rules.d/60-quack-hw-perms.rules" 0644
copy_with_mode "$SHARE_OS/quack-perf-tune.service" \
    "$UNITS_DIR/quack-perf-tune.service" 0644
copy_with_mode "$SHARE_OS/quack-boot-splash.service" \
    "$UNITS_DIR/quack-boot-splash.service" 0644
copy_with_mode "$SHARE_OS/quack-splash-sync.path" \
    "$UNITS_DIR/quack-splash-sync.path" 0644
copy_with_mode "$SHARE_OS/quack-splash-sync.service" \
    "$UNITS_DIR/quack-splash-sync.service" 0644
copy_with_mode "$SHARE_OS/quack.service" \
    "$UNITS_DIR/quack.service" 0644
copy_with_mode "$SHARE_OS/quack-web.service" \
    "$UNITS_DIR/quack-web.service" 0644
copy_with_mode "$SHARE_OS/quackfetch" \
    "${TARGET_ROOT}/usr/local/bin/quackfetch" 0755
copy_with_mode "$SHARE_OS/quack-bench" \
    "${TARGET_ROOT}/usr/local/bin/quack-bench" 0755

# Remove superseded legacy udev/nftables files once their `quack` replacements exist.
if [ -f "${TARGET_ROOT}/etc/udev/rules.d/99-quack-backlight.rules" ] \
    && [ -f "${TARGET_ROOT}/etc/udev/rules.d/99-home-companion-backlight.rules" ]; then
    rm -f "${TARGET_ROOT}/etc/udev/rules.d/99-home-companion-backlight.rules"
fi
if [ -f "${TARGET_ROOT}/etc/nftables.d/quack.nft" ] \
    && [ -f "${TARGET_ROOT}/etc/nftables.d/home-companion.nft" ]; then
    rm -f "${TARGET_ROOT}/etc/nftables.d/home-companion.nft"
fi

# Disable and remove retired upstream GitHub self-updater units if still present.
for retired_u in home-companion-update.path home-companion-update.service; do
    if [ -e "$UNITS_DIR/$retired_u" ] || [ -L "$UNITS_DIR/$retired_u" ] \
        || [ -L "$UNITS_DIR/multi-user.target.wants/$retired_u" ]; then
        if [ -n "$TARGET_ROOT" ]; then
            systemctl --root="$TARGET_ROOT" disable "$retired_u" >/dev/null 2>&1 || true
        elif [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
            systemctl disable --now "$retired_u" >/dev/null 2>&1 || true
        fi
        rm -f "$UNITS_DIR/$retired_u" "$UNITS_DIR/multi-user.target.wants/$retired_u"
    fi
done

# 3. Ensure Unix users/groups and ownership on live systems (skipped under offline TARGET_ROOT).
if [ -z "$TARGET_ROOT" ]; then
    if ! getent passwd quack >/dev/null 2>&1 && command -v useradd >/dev/null 2>&1; then
        useradd --system --home-dir /var/lib/quack --no-create-home --shell /usr/sbin/nologin --user-group quack
    fi
    if ! getent passwd quack-web >/dev/null 2>&1 && command -v useradd >/dev/null 2>&1; then
        useradd --system --home-dir /var/lib/quack-web --no-create-home --shell /usr/sbin/nologin --user-group quack-web
    fi
    if getent passwd quack >/dev/null 2>&1 && getent group quack-web >/dev/null 2>&1; then
        if ! id -nG quack 2>/dev/null | tr ' ' '\n' | grep -qx "quack-web"; then
            usermod -aG quack-web quack 2>/dev/null || true
        fi
    fi
    if getent passwd quack >/dev/null 2>&1; then
        for d in /var/lib/quack /var/cache/quack; do
            [ -d "$d" ] && chown -R quack:quack "$d"
        done
        for f in /etc/quack/quack.toml /etc/quack/quack-secrets.env; do
            [ -f "$f" ] && chgrp quack "$f" 2>/dev/null || true
        done
    fi
    if getent passwd quack-web >/dev/null 2>&1; then
        for d in /var/lib/quack-web /var/cache/quack-web; do
            [ -d "$d" ] && chown -R quack-web:quack-web "$d"
        done
    fi
fi

# 4. Transition systemd units from home-companion*.service to quack*.service + Alias symlinks.
WAS_HC_ACTIVE=0
WAS_WEB_ENABLED=0

if [ -L "$UNITS_DIR/home-companion.service.wants/home-companion-web.service" ] \
    || [ -L "$UNITS_DIR/quack.service.wants/quack-web.service" ]; then
    WAS_WEB_ENABLED=1
fi

if [ -f "$UNITS_DIR/quack.service" ]; then
    if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        if systemctl -q is-active home-companion.service 2>/dev/null; then
            WAS_HC_ACTIVE=1
        fi
    fi

    # Remove legacy non-symlink unit file so Alias=home-companion.service can bind cleanly.
    if [ -f "$UNITS_DIR/home-companion.service" ] && [ ! -L "$UNITS_DIR/home-companion.service" ]; then
        if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
            systemctl stop home-companion-web.service 2>/dev/null || true
            systemctl stop home-companion.service 2>/dev/null || true
            systemctl disable home-companion.service 2>/dev/null || true
        fi
        rm -f "$UNITS_DIR/home-companion.service"
    fi
    rm -f "$UNITS_DIR/multi-user.target.wants/home-companion.service"

    if [ -n "$TARGET_ROOT" ]; then
        systemctl --root="$TARGET_ROOT" enable quack.service
        if [ ! -e "$UNITS_DIR/home-companion.service" ] && [ ! -L "$UNITS_DIR/home-companion.service" ]; then
            ln -s quack.service "$UNITS_DIR/home-companion.service"
        fi
    elif [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        systemctl enable quack.service >/dev/null 2>&1 || true
        if [ ! -e "$UNITS_DIR/home-companion.service" ] && [ ! -L "$UNITS_DIR/home-companion.service" ]; then
            ln -s quack.service "$UNITS_DIR/home-companion.service"
        fi
    else
        mkdir -p "$UNITS_DIR/multi-user.target.wants"
        ln -sf /etc/systemd/system/quack.service "$UNITS_DIR/multi-user.target.wants/quack.service"
        ln -sf quack.service "$UNITS_DIR/home-companion.service"
    fi
fi

if [ -f "$UNITS_DIR/quack-web.service" ]; then
    if [ -f "$UNITS_DIR/home-companion-web.service" ] && [ ! -L "$UNITS_DIR/home-companion-web.service" ]; then
        if [ -z "$TARGET_ROOT" ] && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
            systemctl disable home-companion-web.service 2>/dev/null || true
        fi
        rm -f "$UNITS_DIR/home-companion-web.service"
    fi
    rm -f "$UNITS_DIR/home-companion.service.wants/home-companion-web.service"
    rmdir "$UNITS_DIR/home-companion.service.wants" 2>/dev/null || true

    if [ "$WAS_WEB_ENABLED" -eq 1 ]; then
        if [ -n "$TARGET_ROOT" ]; then
            systemctl --root="$TARGET_ROOT" enable quack-web.service
        elif [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
            systemctl enable quack-web.service >/dev/null 2>&1 || true
        else
            mkdir -p "$UNITS_DIR/quack.service.wants"
            ln -sf /etc/systemd/system/quack-web.service "$UNITS_DIR/quack.service.wants/quack-web.service"
        fi
    fi
    if [ ! -e "$UNITS_DIR/home-companion-web.service" ] && [ ! -L "$UNITS_DIR/home-companion-web.service" ]; then
        ln -s quack-web.service "$UNITS_DIR/home-companion-web.service"
    fi
fi

if [ -z "$TARGET_ROOT" ]; then
    if [ -f /etc/udev/rules.d/60-quack-hw-perms.rules ] && command -v udevadm >/dev/null 2>&1 && [ -d /run/udev ]; then
        udevadm control --reload-rules >/dev/null 2>&1 || true
    fi
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        if [ "$WAS_HC_ACTIVE" -eq 1 ] && [ -x /opt/quack/quack ]; then
            systemctl start quack.service >/dev/null 2>&1 || true
        fi
    fi
fi
