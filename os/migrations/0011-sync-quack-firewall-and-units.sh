# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Convergent migration syncing canonical firewall rules (including Local Web
# Companion TCP 8080), camera tmpfiles & optional ReadWritePaths=-/run/quack-camera
# (preventing cold-boot 226/NAMESPACE failure), and valid [Service] section in
# user@.service.d/10-quack-shutdown.conf.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
else
    unset QUACK_TARGET_ROOT || true
fi

SHARE_OS="${TARGET_ROOT}/usr/share/quack/os"
UNITS_DIR="${TARGET_ROOT}/etc/systemd/system"
NFT_DIR="${TARGET_ROOT}/etc/nftables.d"
NFT_CONF="${TARGET_ROOT}/etc/nftables.conf"
NFT_FILE="${NFT_DIR}/quack.nft"
TMPFILES_FILE="${TARGET_ROOT}/etc/tmpfiles.d/quack-camera.conf"
SYSTEMD_CHANGED=0

write_if_changed() {
    local src="$1"
    local dst="$2"
    local mode="$3"
    if [ -f "$dst" ] && cmp -s "$src" "$dst"; then
        return 1
    fi
    install -D -m "$mode" "$src" "$dst.tmp.$$"
    mv -f "$dst.tmp.$$" "$dst"
    return 0
}

# 1. Sync canonical packaging/quack.nft (including LAN TCP 8080) to /etc/nftables.d/quack.nft
#    and remove stale /etc/nftables.d/home-companion.nft.
if [ -d "$NFT_DIR" ] && { [ -n "$TARGET_ROOT" ] || grep -qs 'nftables\.d' "$NFT_CONF" 2>/dev/null; }; then
    TMP_NFT="$(mktemp "${TMPDIR:-/tmp}/quack-0011-nft.XXXXXX")"
    if [ -f "$SHARE_OS/quack.nft" ]; then
        cp "$SHARE_OS/quack.nft" "$TMP_NFT"
    else
        cat > "$TMP_NFT" <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# quack's inbound firewall rules, for thinksmart-view-debian's /etc/nftables.d/ (rule lines of its
# input chain; $LAN_V4 and $LAN_V6 are the local network of the image's config.env). Install as
# /etc/nftables.d/quack.nft, then `nft -c -f /etc/nftables.conf && systemctl reload nftables`.
# Only from the LAN; a port nobody listens on answers nothing.

# Home Assistant QR pairing ([home_assistant] link_port).
ip saddr $LAN_V4 tcp dport 8124 accept comment "quack: link"
ip6 saddr $LAN_V6 tcp dport 8124 accept comment "quack: link (IPv6)"

# AirPlay ([airplay], only while it is on): UxPlay with `-p 6010` ([airplay] port). TCP 6010 is the
# mirrored screen's video, TCP 6011 the RTSP/HTTP server the sender connects to, and TCP 6012 is the
# local HLS HTTP server (`-hls` YouTube/Safari AirPlay video); UDP 6010, 6011 and 6012 are timing,
# control and audio ports. Discovery is mDNS (UDP 5353), opened by the system image itself for avahi.
ip saddr $LAN_V4 tcp dport 6010-6012 accept comment "quack: AirPlay"
ip saddr $LAN_V4 udp dport 6010-6012 accept comment "quack: AirPlay"
ip6 saddr $LAN_V6 tcp dport 6010-6012 accept comment "quack: AirPlay (IPv6)"
ip6 saddr $LAN_V6 udp dport 6010-6012 accept comment "quack: AirPlay (IPv6)"

# YouTube DIAL discovery and HTTP app control in Quack mode. Keep this port aligned
# with [quack] dial_port when using a custom port.
ip saddr $LAN_V4 ip daddr 239.255.255.250 udp dport 1900 accept comment "quack: DIAL discovery"
ip saddr $LAN_V4 tcp dport 8008 accept comment "quack: DIAL HTTP"

# Local Web Companion (Phone Companion web UI & API over LAN TCP 8080).
# Optional: redirect LAN TCP 80 -> 8080 in an nft prerouting chain for portless URLs.
ip saddr $LAN_V4 tcp dport 8080 accept comment "quack: Local Web Companion"
ip6 saddr $LAN_V6 tcp dport 8080 accept comment "quack: Local Web Companion (IPv6)"
EOF
    fi

    NFT_CHANGED=0
    if [ ! -f "$NFT_FILE" ] || ! cmp -s "$TMP_NFT" "$NFT_FILE"; then
        [ -f "$NFT_FILE" ] && cp -p "$NFT_FILE" "${NFT_FILE}.prev"
        install -D -m 0644 "$TMP_NFT" "$NFT_FILE.tmp.$$"
        mv -f "$NFT_FILE.tmp.$$" "$NFT_FILE"
        NFT_CHANGED=1
    fi
    rm -f "$TMP_NFT"

    LEGACY_NFT_MOVED=0
    if [ -e "${NFT_DIR}/home-companion.nft" ]; then
        mv -f "${NFT_DIR}/home-companion.nft" "${NFT_DIR}/home-companion.nft.prev"
        LEGACY_NFT_MOVED=1
        NFT_CHANGED=1
    fi

    if [ -z "$TARGET_ROOT" ] && [ "$NFT_CHANGED" -eq 1 ]; then
        if command -v nft >/dev/null 2>&1 && [ -f /etc/nftables.conf ]; then
            if nft -c -f /etc/nftables.conf; then
                rm -f "${NFT_FILE}.prev" "${NFT_DIR}/home-companion.nft.prev"
                if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1 \
                    && systemctl -q is-active nftables 2>/dev/null; then
                    systemctl reload nftables
                fi
            else
                if [ -f "${NFT_FILE}.prev" ]; then
                    mv -f "${NFT_FILE}.prev" "$NFT_FILE"
                else
                    rm -f "$NFT_FILE"
                fi
                if [ "$LEGACY_NFT_MOVED" -eq 1 ] && [ -e "${NFT_DIR}/home-companion.nft.prev" ]; then
                    mv -f "${NFT_DIR}/home-companion.nft.prev" "${NFT_DIR}/home-companion.nft"
                fi
                echo "0011-sync-quack-firewall-and-units: nft validation failed; rolled back firewall rules" >&2
                exit 1
            fi
        else
            rm -f "${NFT_FILE}.prev" "${NFT_DIR}/home-companion.nft.prev"
        fi
    else
        rm -f "${NFT_FILE}.prev" "${NFT_DIR}/home-companion.nft.prev"
    fi
fi

# 2. Ensure /etc/tmpfiles.d/quack-camera.conf creates /run/quack-camera (0755 root:root) and
#    /run/quack-camera/handoff (0755 quack:quack) before quack.service constructs its mount namespace.
TMP_TMPFILES="$(mktemp "${TMPDIR:-/tmp}/quack-0011-tmpfiles.XXXXXX")"
if [ -f "$SHARE_OS/quack-camera.tmpfiles.conf" ]; then
    cp "$SHARE_OS/quack-camera.tmpfiles.conf" "$TMP_TMPFILES"
else
    cat > "$TMP_TMPFILES" <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
d /run/quack-camera 0755 root root -
d /run/quack-camera/handoff 0755 quack quack -
EOF
fi
if write_if_changed "$TMP_TMPFILES" "$TMPFILES_FILE" 0644; then
    if [ -z "$TARGET_ROOT" ] && command -v systemd-tmpfiles >/dev/null 2>&1; then
        systemd-tmpfiles --create /etc/tmpfiles.d/quack-camera.conf >/dev/null 2>&1 || true
    fi
fi
rm -f "$TMP_TMPFILES"

# 3. Rewrite ReadWritePaths=/run/quack-camera (or -/run/quack-camera) -> ReadWritePaths=-/run/quack-camera/handoff
#    in 20-quack-camera-orientation.conf idempotently so quack can write orientation without touching shutter/refs.
for dropin in \
    "$UNITS_DIR/quack.service.d/20-quack-camera-orientation.conf" \
    "$UNITS_DIR/home-companion.service.d/20-quack-camera-orientation.conf"; do
    if [ -f "$dropin" ] && grep -Eq '^[[:space:]]*ReadWritePaths=.*/run/quack-camera' "$dropin"; then
        TMP_DROPIN="$(mktemp "${TMPDIR:-/tmp}/quack-0011-dropin.XXXXXX")"
        sed -E 's@(ReadWritePaths=([^#]*[[:space:]])?)-?/run/quack-camera(/handoff)?([[:space:]]|$)@\1-/run/quack-camera/handoff\4@g' \
            "$dropin" > "$TMP_DROPIN"
        if write_if_changed "$TMP_DROPIN" "$dropin" 0644; then
            SYSTEMD_CHANGED=1
        fi
        rm -f "$TMP_DROPIN"
    fi
done

# 4. Fix invalid [Manager] section in user@.service.d/10-quack-shutdown.conf -> [Service] TimeoutStopSec=5s.
TMP_SHUTDOWN="$(mktemp "${TMPDIR:-/tmp}/quack-0011-shutdown.XXXXXX")"
cat > "$TMP_SHUTDOWN" <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Cap per-user systemd service stop timeout to 5 s.

[Service]
TimeoutStopSec=5s
EOF
if [ -f "$SHARE_OS/user@.service.d/10-quack-shutdown.conf" ] \
    && grep -q '^\[Service\]' "$SHARE_OS/user@.service.d/10-quack-shutdown.conf"; then
    cp "$SHARE_OS/user@.service.d/10-quack-shutdown.conf" "$TMP_SHUTDOWN"
elif [ -f "$SHARE_OS/user@.service.d/10-quack-shutdown.conf" ]; then
    write_if_changed "$TMP_SHUTDOWN" "$SHARE_OS/user@.service.d/10-quack-shutdown.conf" 0644 || true
fi
if [ -f "$UNITS_DIR/user@.service.d/10-quack-shutdown.conf" ] \
    || [ -d "$UNITS_DIR/user@.service.d" ]; then
    if write_if_changed "$TMP_SHUTDOWN" "$UNITS_DIR/user@.service.d/10-quack-shutdown.conf" 0644; then
        SYSTEMD_CHANGED=1
    fi
fi
rm -f "$TMP_SHUTDOWN"

# 5. Refresh quack.service and camera publisher/demand units if already installed, then reload systemd daemon live.
if [ -f "$SHARE_OS/quack.service" ] && [ -f "$UNITS_DIR/quack.service" ]; then
    if write_if_changed "$SHARE_OS/quack.service" "$UNITS_DIR/quack.service" 0644; then
        SYSTEMD_CHANGED=1
    fi
fi
CAMERA_PUB_CHANGED=0
if [ -f "$SHARE_OS/quack-camera-publisher" ] && [ -f "${TARGET_ROOT}/usr/local/bin/quack-camera-publisher" ]; then
    if write_if_changed "$SHARE_OS/quack-camera-publisher" "${TARGET_ROOT}/usr/local/bin/quack-camera-publisher" 0755; then
        CAMERA_PUB_CHANGED=1
    fi
fi
if [ -f "$UNITS_DIR/mediamtx.service" ] && [ -f "$SHARE_OS/quack-camera-demand" ] \
    && [ -f "${TARGET_ROOT}/usr/local/bin/quack-camera-demand" ]; then
    write_if_changed "$SHARE_OS/quack-camera-demand" "${TARGET_ROOT}/usr/local/bin/quack-camera-demand" 0755 || true
fi
if [ -f "$SHARE_OS/quack-camera-publisher.service" ] && [ -f "$UNITS_DIR/quack-camera-publisher.service" ]; then
    if write_if_changed "$SHARE_OS/quack-camera-publisher.service" "$UNITS_DIR/quack-camera-publisher.service" 0644; then
        SYSTEMD_CHANGED=1
        CAMERA_PUB_CHANGED=1
    fi
fi

if [ -z "$TARGET_ROOT" ] && [ "$SYSTEMD_CHANGED" -eq 1 ] \
    && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
if [ -z "$TARGET_ROOT" ] && [ "$CAMERA_PUB_CHANGED" -eq 1 ] \
    && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl try-restart --no-block quack-camera-publisher.service >/dev/null 2>&1 || true
fi
