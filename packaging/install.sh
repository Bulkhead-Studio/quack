#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Installs, upgrades or removes Project Quack (quack) on a ThinkSmart View running thinksmart-view-debian
# (Debian 13 arm64 with Mesa freedreno as the package mesa-freedreno). Run as root from the unpacked
# release bundle:
#
#   ./install.sh                     # the language and Home Assistant: on the device's screen
#   ./install.sh --language it --ha-url http://192.0.2.10:8123
#   ./install.sh --dry-run           # prints what it would do, changes nothing
#   ./install.sh --uninstall [--purge]
#
# Idempotent: run it again (or a newer bundle's) to upgrade; the configuration in /etc/quack and
# the state in /var/lib/quack* are kept, the services restarted. Layout: packaging/INSTALL.md.
# The device must already be on the network (Wi-Fi is set when the system image is built).
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
PREFIX=/opt/quack
ETC=/etc/quack
UNITS=/etc/systemd/system
WEB_MESA_DROPIN=$UNITS/quack-web.service.d/mesa-gmem.conf
MESA_GMEM_FIXED=26.3.0-2
UDEV_RULE=/etc/udev/rules.d/99-quack-backlight.rules
NFT_FILE=/etc/nftables.d/quack.nft
AVAHI_SERVICE=/etc/avahi/services/quack-companion.service
BTPROXY_NFT_FILE=/etc/nftables.d/btproxy.nft
BTPROXY_LIMITS_DROPIN=$UNITS/btproxy.service.d/limits.conf
BTPROXY_VERSION=0.7.4
BTPROXY_URL=https://github.com/yuzi-co/btproxy/releases/download/v${BTPROXY_VERSION}/btproxy-linux-arm64.deb
BTPROXY_SHA256=5653bc94125d45ef2dea73c961f60d0d6c2c1448eb24f32009a4cc989242b103
CAMERA_NFT_FILE=/etc/nftables.d/60-quack-camera.nft
CAMERA_UDEV_RULE=/etc/udev/rules.d/70-camera-dma-heap.rules
CAMERA_DISABLED_FILE=/var/lib/quack/camera-disabled
MEDIAMTX_VERSION=1.21.4
MEDIAMTX_URL=https://github.com/bluenviron/mediamtx/releases/download/v${MEDIAMTX_VERSION}/mediamtx_v${MEDIAMTX_VERSION}_linux_arm64.tar.gz
MEDIAMTX_SHA256=47784081da54c0608ea4dc359f5cfb19880209434769c532b3ed3a67ea99c29d
ARCH_LIBS=/usr/lib/aarch64-linux-gnu
TAILSCALE_REPO=https://pkgs.tailscale.com/stable/debian
TAILSCALE_KEYRING=/usr/share/keyrings/tailscale-archive-keyring.gpg
TAILSCALE_SOURCE=/etc/apt/sources.list.d/tailscale.list

# Debian packages: what the body and its helpers load (Mesa's libgbm/libEGL come from mesa-freedreno),
# what the installer itself uses (python3, curl), avahi-browse (the first-start screen finds Home Assistant
# with it), and the AirPlay runtime (thinksmart-view-debian's AIRPLAY=1 layer).
CORE_PACKAGES="libasound2t64 libdrm2 libstdc++6 libgcc-s1 libatomic1 python3 curl ca-certificates nftables avahi-daemon avahi-utils"
MUSIC_DECODER_PACKAGES="gstreamer1.0-tools ffmpeg"
AIRPLAY_PACKAGES="gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-libav libgstreamer-plugins-bad1.0-0 libplist-2.0-4 libavahi-compat-libdnssd1 libssl3t64"
# Of gstreamer1.0-plugins-bad UxPlay needs only these two (the image's AIRPLAY=1 layer has them in a small
# gstreamer1.0-plugins-bad-airplay package; without it the whole gstreamer1.0-plugins-bad, ~210 MB)
AIRPLAY_BAD_PLUGINS="libgstvideoparsersbad.so libgstunixfd.so"
AIRPLAY_PLUGINS="libgstapp.so libgstaudioconvert.so libgstaudioresample.so libgstvideo4linux2.so libgstdebug.so libgstlibav.so $AIRPLAY_BAD_PLUGINS"
WPE_MIN=2.54

usage() {
    cat <<'EOF'
usage: install.sh [options]

Nothing is asked (but whether to keep an existing configuration): the language and Home Assistant's
address are chosen on the device's screen at first start unless given here.

  --language it|en|nl|de   the language
  --name NAME           the device's name in Home Assistant and in the AirPlay menu (default Alfred)
  --ha-url URL          Home Assistant's address, http://host:8123
  --no-airplay          no AirPlay receiver (default: on when the system has the AirPlay runtime,
                        thinksmart-view-debian AIRPLAY=1)
  --airplay             AirPlay on, installing its runtime's Debian packages when they are missing
  --no-web              no Home Assistant view on the screen (default: on when the system has
                        WPE WebKit 2.54, thinksmart-view-debian WEB=1)
  --web                 the view on, or stop when WPE WebKit 2.54 is missing
                        Quack mode only enables the web helper when --web is given
  --no-btproxy          do not install/configure yuzi-co/btproxy (default: on when hci0 is present)
  --btproxy             install/configure yuzi-co/btproxy (ESPHome BLE proxy on TCP 6053)
  --no-camera           do not install/configure shutter-gated MediaMTX RTSP/WebRTC camera stack
  --camera              install/configure shutter-gated MediaMTX RTSP/WebRTC camera stack (default: on when /dev/media0 is present)
  --tailscale           install official Tailscale and enable tailscaled
  --no-tailscale        skip Tailscale setup (default)
  --sound-packs-dir DIR install stock Sound Packs from DIR into /var/lib/quack/packs
                        (default: bundled sound-packs/ or SOUND_PACKS_DIR when set)
  --no-sound-packs-sync do not enable/start background stock Sound Packs sync service
  --keep-config         keep an existing configuration without asking (the default with --yes)
  --new-config          write a new configuration over an existing one (the old one is kept as *.prev)
  --yes, -y             do not ask whether to keep an existing configuration: keep it (also when
                        standard input is not a terminal)
  --dry-run             print what would be done, change nothing
  --uninstall           stop and remove quack (configuration and state are kept)
  --purge               with --uninstall: also the configuration, the state and the users
  -h, --help            this text
EOF
}

LANGUAGE='' DEVICE_NAME='' HA_URL='' AIRPLAY='' WEB='' BTPROXY='' TAILSCALE=no REFLEXES=no CONFIG_MODE='' YES='' DRY='' UNINSTALL='' PURGE=''
SOUND_PACKS_DIR=${SOUND_PACKS_DIR:-}
SOUND_PACKS_SYNC=yes
_keep=''
while [ $# -gt 0 ]; do
    case "$1" in
    --language) LANGUAGE=${2:?--language needs a value}; shift ;;
    --language=*) LANGUAGE=${1#*=} ;;
    --name) DEVICE_NAME=${2:?--name needs a value}; shift ;;
    --name=*) DEVICE_NAME=${1#*=} ;;
    --ha-url) HA_URL=${2:?--ha-url needs a value}; shift ;;
    --ha-url=*) HA_URL=${1#*=} ;;
    --airplay) AIRPLAY=yes ;;
    --no-airplay) AIRPLAY=no ;;
    --web) WEB=yes ;;
    --no-web) WEB=no ;;
    --btproxy) BTPROXY=yes ;;
    --no-btproxy) BTPROXY=no ;;
    --camera) CAMERA=yes ;;
    --no-camera) CAMERA=no ;;
    --tailscale) TAILSCALE=yes ;;
    --no-tailscale) TAILSCALE=no ;;
    --sound-packs-dir) SOUND_PACKS_DIR=${2:?--sound-packs-dir needs a value}; shift ;;
    --sound-packs-dir=*) SOUND_PACKS_DIR=${1#*=} ;;
    --sound-packs-sync) SOUND_PACKS_SYNC=yes ;;
    --no-sound-packs-sync) SOUND_PACKS_SYNC=no ;;
    --keep-config) CONFIG_MODE=keep ;;
    --new-config) CONFIG_MODE=new ;;
    --yes | -y) YES=1 ;;
    --dry-run) DRY=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --purge) PURGE=1 ;;
    -h | --help) usage; exit 0 ;;
    *) echo "install.sh: unknown option $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done
[ -t 0 ] || YES=1

say() { printf '==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
# A change to the system: printed in a dry run, done otherwise.
run() {
    if [ -n "$DRY" ]; then
        printf '    + %s\n' "$*"
    else
        "$@"
    fi
}
installed() { dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'install ok installed'; }
pkg_version() { dpkg-query -W -f='${Version}' "$1" 2>/dev/null; }
have_unit() { [ -f "$UNITS/$1" ]; }

# yesno VAR "question" yes|no: on a terminal the answer (Enter = the default); with --yes the default.
yesno() {
    if [ -n "$YES" ]; then
        eval "$1=\$3"
        return
    fi
    while :; do
        printf '%s (yes/no) [%s]: ' "$2" "$3"
        read -r _yn || _yn=
        [ -n "$_yn" ] || _yn=$3
        case "$_yn" in
        y | yes) eval "$1=yes"; return ;;
        n | no) eval "$1=no"; return ;;
        esac
        echo "    yes or no"
    done
}

{ [ -f "$HERE/VERSION" ] && [ -d "$HERE/opt" ]; } || die "run install.sh from the unpacked release bundle ($HERE has no VERSION/opt)"
BUNDLE_VERSION=$(sed -n 's/^version=//p' "$HERE/VERSION")
if [ "$(id -u)" != 0 ]; then
    [ -n "$DRY" ] || die "run it as root"
    warn "not root: a dry run only, some checks may be incomplete"
fi
[ -n "$DRY" ] && say "dry run: nothing is changed"

# ---------------------------------------------------------------- uninstall
if [ -n "$UNINSTALL" ]; then
    say "removing quack $(sed -n 's/^version=//p' "$PREFIX/VERSION" 2>/dev/null || echo '(unknown version)')"
    for u in quack-sound-packs quack-web quack home-companion-web home-companion-brain home-companion; do
        have_unit "$u.service" && run systemctl disable --now "$u.service"
    done
    have_unit home-companion-update.path && run systemctl disable --now home-companion-update.path
    for f in "$UNITS/quack.service" "$UNITS/quack-web.service" "$UNITS/quack-sound-packs.service" "$UNITS/home-companion.service" "$UNITS/home-companion-web.service" "$UNITS/home-companion-brain.service" "$UNITS/home-companion-update.service" "$UNITS/home-companion-update.path" "$UDEV_RULE" /etc/udev/rules.d/99-home-companion-backlight.rules "$WEB_MESA_DROPIN" "$UNITS/home-companion-web.service.d/mesa-gmem.conf" "$BTPROXY_LIMITS_DROPIN" "$AVAHI_SERVICE"; do
        [ -e "$f" ] || [ -L "$f" ] && run rm -f "$f"
    done
    for d in "$UNITS/quack.service.wants" "$UNITS/home-companion.service.wants"; do
        [ -d "$d" ] && run rm -rf "$d"
    done
    if [ -e "$NFT_FILE" ] || [ -e /etc/nftables.d/home-companion.nft ] || [ -e "$BTPROXY_NFT_FILE" ]; then
        [ -e "$NFT_FILE" ] && run rm -f "$NFT_FILE"
        [ -e /etc/nftables.d/home-companion.nft ] && run rm -f /etc/nftables.d/home-companion.nft
        [ -e "$BTPROXY_NFT_FILE" ] && run rm -f "$BTPROXY_NFT_FILE"
        systemctl -q is-active nftables 2>/dev/null && run systemctl reload nftables
    fi
    [ -d "$PREFIX" ] && run rm -rf "$PREFIX"
    [ -L /opt/home-companion ] && run rm -f /opt/home-companion
    if [ -L /usr/local/bin/quackctl ] && [ "$(readlink /usr/local/bin/quackctl 2>/dev/null || true)" = "$PREFIX/quackctl" ]; then
        run rm -f /usr/local/bin/quackctl
    fi
    run systemctl daemon-reload
    run udevadm control --reload
    if [ -n "$PURGE" ]; then
        for d in "$ETC" /etc/home-companion /var/lib/quack /var/cache/quack /var/lib/quack-web /var/cache/quack-web /var/lib/home-companion /var/lib/home-companion-brain /var/lib/home-companion-web /var/cache/home-companion /var/cache/home-companion-web; do
            [ -e "$d" ] || [ -L "$d" ] && run rm -rf "$d"
        done
        for u in quack quack-web home-companion home-companion-web home-companion-brain; do
            getent passwd "$u" >/dev/null && run userdel "$u"
            getent group "$u" >/dev/null && run groupdel "$u"
        done
        say "removed, configuration, state and users included"
    else
        say "removed; kept: $ETC, /var/lib/quack*, /var/cache/quack*, the users (--purge removes them)"
    fi
    note "Debian packages installed for quack stay (apt-get autoremove does not know them)."
    exit 0
fi

# ---------------------------------------------------------------- the system
"$HERE/packaging/speaker/verify-bundle.sh" "$HERE/opt/speaker" "$HERE/source/quack-speaker.c" ||
    die "the speaker worker bundle is missing or failed verification"
say "quack $BUNDLE_VERSION"
[ "$(dpkg --print-architecture 2>/dev/null)" = arm64 ] || die "this bundle is for arm64 Debian; this system is $(dpkg --print-architecture 2>/dev/null || uname -m)"
# in a subshell: os-release's variables (NAME, VERSION...) stay out of this script
# shellcheck disable=SC1091
OS=$(. /etc/os-release && echo "${ID:-}-${VERSION_ID:-} ${PRETTY_NAME:-unknown}")
case "$OS" in debian-13\ *|quackos-*) ;; *) die "needs Debian 13 (trixie) or QuackOS; this is ${OS#* }" ;; esac
[ -d /run/systemd/system ] || die "needs systemd"
installed mesa-freedreno || die "mesa-freedreno is not installed: quack needs thinksmart-view-debian's Mesa (v0.3-rc3 or later)"
note "Debian 13 arm64, mesa-freedreno $(pkg_version mesa-freedreno)"
[ -e "$ARCH_LIBS/libgbm.so.1" ] || ldconfig -p 2>/dev/null | grep -q 'libgbm\.so\.1 ' || die "libgbm.so.1 is missing (mesa-freedreno should provide it)"

PREVIOUS=$(sed -n 's/^version=//p' "$PREFIX/VERSION" 2>/dev/null || sed -n 's/^version=//p' /opt/home-companion/VERSION 2>/dev/null || true)
if [ -n "$PREVIOUS" ]; then
    note "installed: $PREVIOUS (upgrade)"
elif [ -x "$PREFIX/quack" ] || [ -x /opt/home-companion/home-companion ]; then
    note "installed: an earlier copy without a version (upgrade)"
fi

# What the system offers
WEB_AVAILABLE=no WEB_WHY=
if [ ! -x "$HERE/opt/quack-web" ]; then
    WEB_WHY="the bundle has no web helper"
elif [ ! -f "$HERE/opt/web-gstreamer/libgstquackaudio.so" ]; then
    WEB_WHY="the bundle has no web audio plugin"
elif ! installed libwpewebkit-2.0-1; then
    WEB_WHY="WPE WebKit is not installed (thinksmart-view-debian built with WEB=1)"
elif ! dpkg --compare-versions "$(pkg_version libwpewebkit-2.0-1)" ge "$WPE_MIN"; then
    WEB_WHY="WPE WebKit $(pkg_version libwpewebkit-2.0-1) is older than $WPE_MIN (Debian's own does not work with Mesa 26)"
else
    WEB_AVAILABLE=yes
fi
AIRPLAY_RUNTIME=yes AIRPLAY_MISSING=
for p in $AIRPLAY_PLUGINS; do
    [ -e "$ARCH_LIBS/gstreamer-1.0/$p" ] || { AIRPLAY_RUNTIME=no; AIRPLAY_MISSING="$AIRPLAY_MISSING $p"; }
done
for l in libplist-2.0.so.4 libdns_sd.so.1; do
    [ -e "$ARCH_LIBS/$l" ] || { AIRPLAY_RUNTIME=no; AIRPLAY_MISSING="$AIRPLAY_MISSING $l"; }
done

# ---------------------------------------------------------------- the configuration
# Seamlessly carry forward an older /etc/home-companion/home-companion.toml install.
if [ -d /etc/home-companion ] && [ ! -L /etc/home-companion ] && [ ! -e "$ETC" ]; then
    say "migrating legacy /etc/home-companion -> $ETC"
    run mv /etc/home-companion "$ETC"
    run ln -s "$ETC" /etc/home-companion
fi
if [ -f "$ETC/home-companion.toml" ] && [ ! -L "$ETC/home-companion.toml" ] && [ ! -e "$ETC/quack.toml" ]; then
    run mv "$ETC/home-companion.toml" "$ETC/quack.toml"
    run ln -s quack.toml "$ETC/home-companion.toml"
fi

CONFIG_EXISTS=no
[ -f "$ETC/quack.toml" ] && CONFIG_EXISTS=yes
if [ "$CONFIG_EXISTS" = yes ]; then
    if [ -z "$CONFIG_MODE" ]; then
        yesno _keep "A configuration exists ($ETC/quack.toml). Keep it?" yes
        if [ "$_keep" = yes ]; then CONFIG_MODE=keep; else CONFIG_MODE=new; fi
    fi
else
    CONFIG_MODE=new
fi

if [ "$CONFIG_MODE" = new ]; then
    # Nothing is asked: the language and Home Assistant's address are chosen on the device's screen at
    # first start unless given here; the name is the character's
    case "$LANGUAGE" in "" | it | en | nl | de) ;; *) die "--language: it, en, nl or de, not $LANGUAGE" ;; esac
    [ -n "$DEVICE_NAME" ] || DEVICE_NAME=Alfred
    case "$DEVICE_NAME" in *'"'* | *\\* | *'|'* | *'&'*) die "--name: no quotes, backslashes, | or &" ;; esac
    HA_URL=${HA_URL%/}
    case "$HA_URL" in
    "" | http://?* | https://?*) ;;
    *) die "--ha-url: an http:// or https:// address, not $HA_URL" ;;
    esac
    case "$HA_URL" in *'"'* | *' '* | *'|'* | *'&'*) die "--ha-url: no quotes, spaces, | or &" ;; esac
    note "name \"$DEVICE_NAME\", language ${LANGUAGE:-chosen on the screen}, Home Assistant ${HA_URL:-found from the screen}"

    if [ "$AIRPLAY" = yes ]; then
        :
    elif [ "$AIRPLAY" = no ]; then
        :
    elif [ "$AIRPLAY_RUNTIME" = yes ]; then
        AIRPLAY=yes
        note "AirPlay: on (the system has the AirPlay runtime; --no-airplay turns it off)"
    else
        AIRPLAY=no
        note "AirPlay: off, the system has no AirPlay runtime (thinksmart-view-debian AIRPLAY=1; or --airplay installs it)"
    fi
    if [ "$WEB" = yes ]; then
        [ "$WEB_AVAILABLE" = yes ] || die "--web: $WEB_WHY"
    elif [ "$WEB" = no ]; then
        :
    elif [ "$WEB_AVAILABLE" = yes ]; then
        WEB=yes
        note "Home Assistant view: on (WPE WebKit $(pkg_version libwpewebkit-2.0-1); --no-web turns it off)"
    else
        WEB=no
        note "Home Assistant view: off, $WEB_WHY"
    fi
    if [ "$WEB" = yes ] && [ -z "$HA_URL" ]; then
        # The view waits for Home Assistant's address: the first-start screen finds it.
        note "Home Assistant view: on, it opens once the screen has found Home Assistant"
    fi
else
    # Kept: the features as they are in it
    note "configuration kept"
    grep -A3 '^\[airplay\]' "$ETC/quack.toml" 2>/dev/null | grep -q '^enabled *= *true' && AIRPLAY=${AIRPLAY:-yes}
    AIRPLAY=${AIRPLAY:-no}
fi
[ "$AIRPLAY" = yes ] && [ "$AIRPLAY_RUNTIME" = no ] && note "AirPlay runtime missing:$AIRPLAY_MISSING"

# ---------------------------------------------------------------- Debian packages
MISSING=
for p in $CORE_PACKAGES $MUSIC_DECODER_PACKAGES; do installed "$p" || MISSING="$MISSING $p"; done
if [ "$AIRPLAY" = yes ]; then
    for p in $AIRPLAY_PACKAGES; do installed "$p" || MISSING="$MISSING $p"; done
    for p in $AIRPLAY_BAD_PLUGINS; do
        if [ ! -e "$ARCH_LIBS/gstreamer-1.0/$p" ]; then
            MISSING="$MISSING gstreamer1.0-plugins-bad"
            warn "AirPlay: $p missing, gstreamer1.0-plugins-bad (~210 MB) will be installed; thinksmart-view-debian's gstreamer1.0-plugins-bad-airplay .deb is the small way"
            break
        fi
    done
fi
if [ "$WEB_AVAILABLE" = yes ]; then
    for p in gstreamer1.0-plugins-base gstreamer1.0-plugins-good; do
        installed "$p" || MISSING="$MISSING $p"
    done
fi
if [ -n "$MISSING" ]; then
    say "Debian packages to install:$MISSING"
    if ! ls /var/lib/apt/lists/*_Packages >/dev/null 2>&1; then
        run apt-get update -q
    fi
    # shellcheck disable=SC2086
    if SIM=$(apt-get -s -q install --no-install-recommends $MISSING 2>&1); then
        if printf '%s\n' "$SIM" | grep -q '^Remv '; then
            printf '%s\n' "$SIM" | grep '^Remv ' >&2
            die "apt would remove the packages above (mesa-freedreno must stay): install$MISSING by hand, then run install.sh again"
        fi
        note "$(printf '%s\n' "$SIM" | grep -c '^Inst ') packages, nothing removed"
        # shellcheck disable=SC2086
        run env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends $MISSING
    elif [ -n "$DRY" ]; then
        warn "apt cannot install$MISSING yet (no package lists?): a real run updates them first"
    else
        printf '%s\n' "$SIM" | tail -n 5 >&2
        die "apt cannot install$MISSING"
    fi
else
    note "Debian packages: all there"
fi
if [ -z "$DRY" ]; then
    for p in $MUSIC_DECODER_PACKAGES; do
        installed "$p" || die "music decoder package $p is missing after installation"
    done
    /usr/bin/gst-launch-1.0 --version >/dev/null || die "gst-launch-1.0 could not start"
    /usr/bin/ffmpeg -version >/dev/null || die "ffmpeg could not start"
    note "Music decoders: gst-launch-1.0 and ffmpeg verified"
fi

ensure_trixie_backports() {
    if [ ! -f /etc/apt/sources.list.d/debian-backports.sources ]; then
        if [ -n "$DRY" ]; then
            printf '    + write /etc/apt/sources.list.d/debian-backports.sources (trixie-backports)\n'
        else
            cat > /etc/apt/sources.list.d/debian-backports.sources << 'EOF'
Types: deb
URIs: https://deb.debian.org/debian
Suites: trixie-backports
Components: main
Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg
EOF
        fi
    fi
}

# ---------------------------------------------------------------- YouTube video player runtime (libmpv2 + quickjs + yt-dlp)
if ! installed libmpv2 || ! installed quickjs || ! installed yt-dlp; then
    say "YouTube video runtime (libmpv2, quickjs, yt-dlp)"
    ensure_trixie_backports
    if [ -n "$DRY" ]; then
        printf '    + apt-get install --no-install-recommends libmpv2 quickjs yt-dlp/trixie-backports\n'
    else
        DEBIAN_FRONTEND=noninteractive apt-get update -qq
        _vid_dry=$(apt-get install -s --no-install-recommends libmpv2 quickjs yt-dlp/trixie-backports)
        if printf '%s\n' "$_vid_dry" | grep -qiE '^Remv .*mesa-freedreno|^(Inst|Remv).*mesa'; then
            printf '%s\n' "$_vid_dry" | grep -iE '^(Inst|Remv)' >&2
            die "video runtime apt install would remove or alter Mesa (aborting to protect mesa-freedreno)"
        fi
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            libmpv2 quickjs yt-dlp/trixie-backports
    fi
else
    note "YouTube video runtime (libmpv2, quickjs, yt-dlp) already installed"
fi

# A fresh configuration uses stock Alfred. Read the retained mode before changing any units.
QUACK_MODE=no
if [ "$CONFIG_MODE" = keep ]; then
    QUACK_MODE=$(python3 - "$ETC/quack.toml" <<'PY'
import sys
import tomllib

try:
    with open(sys.argv[1], "rb") as config:
        quack_enabled = tomllib.load(config).get("quack", {}).get("enabled") is True
except (OSError, ValueError, AttributeError):
    sys.exit("Cannot read Quack mode from quack.toml")
print("yes" if quack_enabled else "no")
PY
    ) || die "fix the kept configuration before installing"
    if [ "$QUACK_MODE" = yes ] && [ "$WEB" = yes ] && [ "$WEB_AVAILABLE" != yes ]; then
        die "--web: $WEB_WHY"
    fi
fi

if [ "$TAILSCALE" = yes ]; then
    say "Tailscale (official Debian stable package)"
    if ! installed tailscale; then
        run install -d -m 0755 /usr/share/keyrings /etc/apt/sources.list.d
        run curl -fsSL "$TAILSCALE_REPO/trixie.noarmor.gpg" -o "$TAILSCALE_KEYRING.new"
        run curl -fsSL "$TAILSCALE_REPO/trixie.tailscale-keyring.list" -o "$TAILSCALE_SOURCE.new"
        run chmod 0644 "$TAILSCALE_KEYRING.new" "$TAILSCALE_SOURCE.new"
        run mv -f "$TAILSCALE_KEYRING.new" "$TAILSCALE_KEYRING"
        run mv -f "$TAILSCALE_SOURCE.new" "$TAILSCALE_SOURCE"
        run apt-get update -q
        run env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends --no-remove tailscale
    fi
    run systemctl enable --now tailscaled.service
fi

# ---------------------------------------------------------------- users
ensure_user() { # name home
    if ! getent passwd "$1" >/dev/null; then
        run useradd --system --home-dir "$2" --no-create-home --shell /usr/sbin/nologin --user-group "$1"
    fi
}
say "users"
ensure_user quack /var/lib/quack
ensure_user quack-web /var/lib/quack-web
# the body reaches the web helper's socket through its group
if ! id -nG quack 2>/dev/null | tr ' ' '\n' | grep -qx "quack-web"; then
    run usermod -aG quack-web quack
fi

# ---------------------------------------------------------------- files
# put SRC DEST MODE: the new file next to the old, then renamed over it (a running program keeps its copy)
put() {
    run install -m "$3" "$1" "$2.new"
    run mv -f "$2.new" "$2"
}
# tree SRC DEST: DEST becomes a copy of SRC
tree() {
    run rm -rf "$2.new" "$2.old"
    run cp -R "$1" "$2.new"
    run chown -R root:root "$2.new"
    run chmod -R u+rwX,go+rX,go-w "$2.new"
    [ -e "$2" ] && run mv "$2" "$2.old"
    run mv "$2.new" "$2"
    run rm -rf "$2.old"
}
say "files in $PREFIX"
run install -d -m 0755 "$PREFIX" "$PREFIX/airplay"
put "$HERE/opt/quack" "$PREFIX/quack" 0755
if [ -x "$HERE/opt/quackctl" ]; then
    put "$HERE/opt/quackctl" "$PREFIX/quackctl" 0755
    run install -d -m 0755 /usr/local/bin
    run ln -sfn "$PREFIX/quackctl" /usr/local/bin/quackctl
fi
put "$HERE/packaging/quack-audio-reboot.sh" "$PREFIX/quack-audio-reboot.sh" 0755
if [ -f "$HERE/packaging/quack-companion-tailscale.sh" ]; then
    put "$HERE/packaging/quack-companion-tailscale.sh" "$PREFIX/quack-companion-tailscale.sh" 0755
fi
put "$HERE/opt/airplay/uxplay" "$PREFIX/airplay/uxplay" 0755
if [ -x "$HERE/opt/quack-video-player" ]; then
    put "$HERE/opt/quack-video-player" "$PREFIX/quack-video-player" 0755
fi
if [ "$WEB_AVAILABLE" = yes ]; then
    put "$HERE/opt/quack-web" "$PREFIX/quack-web" 0755
    run install -d -m 0755 "$PREFIX/web-gstreamer"
    put "$HERE/opt/web-gstreamer/libgstquackaudio.so" "$PREFIX/web-gstreamer/libgstquackaudio.so" 0644
fi
if [ -d "$HERE/opt/characters" ]; then
    tree "$HERE/opt/characters" "$PREFIX/characters"
    for kit in "$HERE"/opt/characters/*; do
        [ -f "$kit/character.toml" ] || continue
        if ! run "$PREFIX/quack" prepare-stage "$PREFIX/characters/${kit##*/}"; then
            note "stage image preparation failed for ${kit##*/}; using its source image"
        fi
    done
fi
tree "$HERE/opt/locales" "$PREFIX/locales"
tree "$HERE/opt/speaker" "$PREFIX/speaker"
run install -d -m 0755 "$PREFIX/wakewords"
# Purge unrelated legacy third-party wake-word models (test fixtures / upstream HA models)
# so upgraded units never wake on or display unrelated wake phrases.
for legacy in okay_nabu.json okay_nabu.tflite LICENSE-okay-nabu \
              ok_nabu.json ok_nabu.tflite \
              hey_jarvis.json hey_jarvis.tflite \
              hey_mycroft.json hey_mycroft.tflite \
              alexa.json alexa.tflite; do
    [ -e "$PREFIX/wakewords/$legacy" ] && run rm -f "$PREFIX/wakewords/$legacy"
done
if [ -d "$HERE/opt/wakewords" ]; then
    for f in "$HERE"/opt/wakewords/*; do
        [ -f "$f" ] || continue
        put "$f" "$PREFIX/wakewords/${f##*/}" 0644
    done
fi
if [ -d "$HERE/opt/wakewords/whisper-wake" ]; then
    whisper_src=$HERE/opt/wakewords/whisper-wake
    whisper_dst=/usr/share/quack/wakewords/whisper-wake
    [ -z "$(find "$whisper_src" ! -type d ! -type f -print)" ] \
        || die "WhisperWake pack must contain only directories and regular files"
    for file in tiny-encoder.int8.onnx neg_bank.qnb1 presets/hey_quack.qwake; do
        [ -s "$whisper_src/$file" ] && awk -v file="$file" '
            $2 == file || $2 == "*" file { found = 1 }
            END { exit !found }
        ' "$whisper_src/SHA256SUMS" || die "WhisperWake pack is missing a checksummed $file"
    done
    run sh -c 'cd "$1" && sha256sum --strict -c SHA256SUMS' sh "$whisper_src"
    run install -d -m 0755 "${whisper_dst%/*}"
    run rm -rf "$whisper_dst.new" "$whisper_dst.old"
    run cp -R -- "$whisper_src" "$whisper_dst.new"
    run find "$whisper_dst.new" -type d -exec chmod 0755 {} +
    run find "$whisper_dst.new" -type f -exec chmod 0644 {} +
    [ ! -e "$whisper_dst" ] || run mv "$whisper_dst" "$whisper_dst.old"
    if ! run mv "$whisper_dst.new" "$whisper_dst" ||
       ! run sh -c 'cd "$1" && sha256sum --strict -c SHA256SUMS' sh "$whisper_dst"; then
        run rm -rf "$whisper_dst"
        [ ! -e "$whisper_dst.old" ] || run mv "$whisper_dst.old" "$whisper_dst"
        die "could not install and verify WhisperWake pack"
    fi
    run rm -rf "$whisper_dst.old"
fi
if [ -d "$HERE/opt/stopwords" ]; then
    run install -d -m 0755 "$PREFIX/stopwords"
    for f in "$HERE"/opt/stopwords/*; do
        [ -f "$f" ] || continue
        put "$f" "$PREFIX/stopwords/${f##*/}" 0644
    done
fi
if [ -d "$HERE/opt/quickphrases" ]; then
    run install -d -m 0755 "$PREFIX/quickphrases"
    for f in "$HERE"/opt/quickphrases/*; do
        [ -f "$f" ] || continue
        put "$f" "$PREFIX/quickphrases/${f##*/}" 0644
    done
fi
if [ ! -e /opt/home-companion ] && [ ! -L /opt/home-companion ]; then
    run ln -s "$PREFIX" /opt/home-companion
fi

_sound_packs_src=''
_sound_packs_installed_local=no
if [ -n "$SOUND_PACKS_DIR" ]; then
    [ -d "$SOUND_PACKS_DIR" ] || die "SOUND_PACKS_DIR not found: $SOUND_PACKS_DIR"
    _sound_packs_src=$SOUND_PACKS_DIR
elif [ -d "$HERE/sound-packs" ]; then
    _sound_packs_src=$HERE/sound-packs
elif [ -d "$HERE/opt/sound-packs" ]; then
    _sound_packs_src=$HERE/opt/sound-packs
fi
if [ -n "$_sound_packs_src" ]; then
    say "sound packs in /var/lib/quack/packs"
    if [ ! -d /var/lib/quack ]; then
        run install -d -m 0755 -o quack -g quack /var/lib/quack
    fi
    run install -d -m 0755 -o quack -g quack /var/lib/quack/packs
    _sound_pack_count=0
    for _pack in "$_sound_packs_src"/*; do
        [ -d "$_pack" ] && [ ! -L "$_pack" ] || continue
        [ -f "$_pack/pack.toml" ] || continue
        _pack_id=$(basename "$_pack")
        case "$_pack_id" in
        "" | .* | *[!A-Za-z0-9_-]*)
            warn "skipping sound pack with unsafe directory name: $_pack_id"
            continue
            ;;
        esac
        if find "$_pack" -type l | grep -q .; then
            warn "skipping sound pack containing symlinks: $_pack_id"
            continue
        fi
        _dst="/var/lib/quack/packs/$_pack_id"
        if [ -f "$_dst/pack.toml" ] && grep -Eq '^[[:space:]]*generated[[:space:]]*=[[:space:]]*true([[:space:]]|$)' "$_dst/pack.toml"; then
            note "preserving user-generated sound pack: $_pack_id"
            continue
        fi
        run rm -rf "$_dst.new" "$_dst.old"
        run cp -R -- "$_pack" "$_dst.new"
        run chown -R quack:quack "$_dst.new"
        run chmod -R u+rwX,go+rX,go-w "$_dst.new"
        [ -e "$_dst" ] && run mv "$_dst" "$_dst.old"
        run mv "$_dst.new" "$_dst"
        run rm -rf "$_dst.old"
        _sound_pack_count=$((_sound_pack_count + 1))
    done
    if [ -f "$_sound_packs_src/ATTRIBUTION.md" ] && [ ! -L "$_sound_packs_src/ATTRIBUTION.md" ]; then
        run install -m 0644 -o quack -g quack "$_sound_packs_src/ATTRIBUTION.md" /var/lib/quack/packs/ATTRIBUTION.md
    fi
    note "installed $_sound_pack_count stock sound pack(s) from $_sound_packs_src"
    if [ "$_sound_pack_count" -gt 0 ] && [ -s "$_sound_packs_src/ATTRIBUTION.md" ] &&
       [ ! -L "$_sound_packs_src/ATTRIBUTION.md" ]; then
        _quackctl=''
        if [ -x /usr/local/bin/quackctl ]; then
            _quackctl=/usr/local/bin/quackctl
        elif [ -x "$PREFIX/quackctl" ]; then
            _quackctl=$PREFIX/quackctl
        elif command -v quackctl >/dev/null 2>&1; then
            _quackctl=$(command -v quackctl)
        elif [ -n "$DRY" ] && [ -x "$HERE/opt/quackctl" ]; then
            _quackctl=/usr/local/bin/quackctl
        fi
        if [ -n "$_quackctl" ] && run "$_quackctl" packs stamp-stock --packs-dir /var/lib/quack/packs --pack-count "$_sound_pack_count"; then
            run chown quack:quack /var/lib/quack/packs/.stock-packs-sync.json
            _sound_packs_installed_local=yes
        else
            warn "local stock sound packs could not be verified; leaving background sync available"
        fi
    fi
fi

# ---------------------------------------------------------------- configuration files
toml_bool() { [ "$1" = yes ] && echo true || echo false; }
# fill TEMPLATE DEST OWNER-GROUP
fill() {
    if [ -e "$2" ]; then
        run cp -p "$2" "$2.prev"
    fi
    if [ -n "$DRY" ]; then
        printf '    + write %s (language %s, name "%s", url "%s", reflexes %s, web %s, airplay %s)\n' \
            "$2" "${LANGUAGE:-unset}" "$DEVICE_NAME" "${HA_URL:-unset}" "$(toml_bool "$REFLEXES")" "$(toml_bool "${WEB:-no}")" "$(toml_bool "${AIRPLAY:-no}")"
        return
    fi
    # Home Assistant's address, when it is an IPv4 literal, may connect before the QR link too (a
    # Wyoming integration added by hand)
    host=${HA_URL#*://}
    host=${host%%[:/]*}
    allowed=
    printf '%s' "$host" | grep -Eq '^[0-9]{1,3}(\.[0-9]{1,3}){3}$' && allowed="\"$host\""
    lang_set='' url_set=''
    [ -n "$LANGUAGE" ] || lang_set='#'
    [ -n "$HA_URL" ] || url_set='#'
    (
        umask 077
        sed -e "s|@ALLOWED@|$allowed|g" -e "s|@LANG_SET@|$lang_set|g" -e "s|@URL_SET@|$url_set|g" \
            -e "s|@LANGUAGE@|${LANGUAGE:-en}|g" -e "s|@HA_URL@|${HA_URL:-http://192.0.2.10:8123}|g" \
            -e "s|@NAME@|$DEVICE_NAME|g" \
            -e "s|@REFLEXES@|$(toml_bool "$REFLEXES")|g" -e "s|@WEB@|$(toml_bool "${WEB:-no}")|g" \
            -e "s|@AIRPLAY@|$(toml_bool "${AIRPLAY:-no}")|g" "$1" >"$2.new"
        chown "root:$3" "$2.new"
        chmod 0640 "$2.new"
        mv -f "$2.new" "$2"
    )
}
say "configuration in $ETC"
run install -d -m 0755 "$ETC"
if [ "$CONFIG_MODE" = new ]; then
    fill "$HERE/packaging/quack.toml.in" "$ETC/quack.toml" quack
else
    note "kept $ETC/quack.toml"
fi
if [ ! -e /etc/home-companion ] && [ ! -L /etc/home-companion ]; then
    run ln -s "$ETC" /etc/home-companion
fi
if [ -f "$ETC/quack.toml" ] && [ ! -e "$ETC/home-companion.toml" ] && [ ! -L "$ETC/home-companion.toml" ]; then
    run ln -s quack.toml "$ETC/home-companion.toml"
fi

# ---------------------------------------------------------------- systemd, udev, firewall
say "services, udev rule, firewall"
# Cleanly replace legacy non-symlink home-companion unit files so Alias=home-companion*.service binds.
for legacy_u in home-companion.service home-companion-web.service; do
    if [ -f "$UNITS/$legacy_u" ] && [ ! -L "$UNITS/$legacy_u" ]; then
        run systemctl disable --now "$legacy_u" || true
        run rm -f "$UNITS/$legacy_u"
    fi
done
put "$HERE/packaging/quack.service" "$UNITS/quack.service" 0644
if [ -f "$HERE/packaging/quack-sound-packs.service" ]; then
    put "$HERE/packaging/quack-sound-packs.service" "$UNITS/quack-sound-packs.service" 0644
fi
# Retired: the inherited GitHub self-updater (home-companion-update.{path,service}) followed the
# upstream fork's releases as root. Upgrades come only from a release bundle run through this
# script, so an upgrade stops and removes every piece an older install left behind.
for u in home-companion-update.path home-companion-update.service; do
    if have_unit "$u"; then
        run systemctl disable --now "$u"
        run rm -f "$UNITS/$u"
    fi
done
for f in "$PREFIX/home-companion-update.sh" /opt/home-companion/home-companion-update.sh /run/home-companion-update.sh; do
    if [ -e "$f" ]; then run rm -f "$f"; fi
done
for d in /var/lib/home-companion/update /var/lib/home-companion-update /var/lib/quack/update; do
    if [ -e "$d" ]; then run rm -rf "$d"; fi
done
if [ "$WEB_AVAILABLE" = yes ]; then
    put "$HERE/packaging/quack-web.service" "$UNITS/quack-web.service" 0644
    # mesa-freedreno 26.3.0-2 fixes freedreno's GMEM loop: the browser no longer needs sysmem rendering
    if dpkg --compare-versions "$(pkg_version mesa-freedreno)" ge "$MESA_GMEM_FIXED" 2>/dev/null; then
        run mkdir -p "$UNITS/quack-web.service.d"
        if [ -n "$DRY" ]; then
            printf '    + write %s\n' "$WEB_MESA_DROPIN"
        else
            printf '# written by install.sh: mesa-freedreno %s has the GMEM fix\n[Service]\nEnvironment=FD_MESA_DEBUG=\n' \
                "$(pkg_version mesa-freedreno)" > "$WEB_MESA_DROPIN"
        fi
    elif [ -e "$WEB_MESA_DROPIN" ]; then
        run rm -f "$WEB_MESA_DROPIN"
    fi
elif [ "$QUACK_MODE" = no ] && have_unit quack-web.service; then
    run systemctl disable quack-web.service
    run rm -f "$UNITS/quack-web.service"
fi
put "$HERE/packaging/99-quack-backlight.rules" "$UDEV_RULE" 0644
[ -e /etc/udev/rules.d/99-home-companion-backlight.rules ] && run rm -f /etc/udev/rules.d/99-home-companion-backlight.rules
run udevadm control --reload
run udevadm trigger -s backlight
if [ -f "$HERE/packaging/quack-companion.service" ] && [ -d /etc/avahi/services ]; then
    put "$HERE/packaging/quack-companion.service" "$AVAHI_SERVICE" 0644
fi
if [ -d /etc/nftables.d ] && grep -qs 'nftables.d' /etc/nftables.conf; then
    [ -e /etc/nftables.d/home-companion.nft ] && run rm -f /etc/nftables.d/home-companion.nft
    if [ -e "$NFT_FILE" ] && cmp -s "$HERE/packaging/quack.nft" "$NFT_FILE"; then
        note "firewall: $NFT_FILE unchanged"
    else
        [ -e "$NFT_FILE" ] && run cp -p "$NFT_FILE" "$NFT_FILE.prev"
        put "$HERE/packaging/quack.nft" "$NFT_FILE" 0644
        if [ -n "$DRY" ]; then
            printf '    + nft -c -f /etc/nftables.conf && systemctl reload nftables\n'
        elif nft -c -f /etc/nftables.conf; then
            rm -f "$NFT_FILE.prev"
            systemctl -q is-active nftables && systemctl reload nftables
        else
            if [ -e "$NFT_FILE.prev" ]; then mv -f "$NFT_FILE.prev" "$NFT_FILE"; else rm -f "$NFT_FILE"; fi
            die "the firewall rejects $NFT_FILE (left as it was): see the nft error above"
        fi
    fi
else
    warn "this system's firewall does not include /etc/nftables.d/*.nft (thinksmart-view-debian before v0.3-rc2): open TCP 8124, 10700, 10701 (and AirPlay TCP 6010-6012, UDP 6010-6012) from the LAN by hand"
fi

# ---------------------------------------------------------------- btproxy (ESPHome BLE proxy)
if [ -z "$BTPROXY" ]; then
    if [ -e /sys/class/bluetooth/hci0 ]; then
        BTPROXY=yes
    else
        BTPROXY=no
    fi
fi
if [ "$BTPROXY" = yes ]; then
    say "Bluetooth proxy (btproxy $BTPROXY_VERSION)"
    if installed btproxy && dpkg --compare-versions "$(pkg_version btproxy)" ge "$BTPROXY_VERSION" 2>/dev/null; then
        note "btproxy $(pkg_version btproxy) already installed"
    elif [ -n "$DRY" ]; then
        printf '    + curl -fsSL %s && sha256sum verify && dpkg -i btproxy-linux-arm64.deb\n' "$BTPROXY_URL"
    else
        _btdeb=$(mktemp /tmp/btproxy-arm64.XXXXXX.deb)
        curl -fsSL -o "$_btdeb" "$BTPROXY_URL"
        printf '%s  %s\n' "$BTPROXY_SHA256" "$_btdeb" | sha256sum -c - >/dev/null || {
            rm -f "$_btdeb"
            die "btproxy $BTPROXY_VERSION SHA-256 verification failed"
        }
        dpkg -i "$_btdeb"
        rm -f "$_btdeb"
    fi
    run mkdir -p "$UNITS/btproxy.service.d"
    put "$HERE/packaging/btproxy-limits.conf" "$BTPROXY_LIMITS_DROPIN" 0644
    if [ ! -s /etc/btproxy/config.json ] || [ "$(tr -d ' \n\r\t' < /etc/btproxy/config.json 2>/dev/null)" = '{}' ]; then
        _bt_host=$(hostname -s 2>/dev/null || hostname)
        _bt_slug=$(printf '%s' "$_bt_host" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z0-9-')
        if [ -n "$DEVICE_NAME" ]; then
            _bt_friendly=$DEVICE_NAME
        else
            _bt_friendly=$(printf '%s' "$_bt_slug" | tr '-' ' ')
        fi
        if [ -n "$DRY" ]; then
            printf '    + write /etc/btproxy/config.json (name "%s", friendly-name "%s")\n' "$_bt_slug" "$_bt_friendly"
        else
            (
                umask 077
                install -d -m 0700 /etc/btproxy
                printf '{\n  "name": "%s",\n  "friendly-name": "%s"\n}\n' "$_bt_slug" "$_bt_friendly" > /etc/btproxy/config.json
                chmod 600 /etc/btproxy/config.json
            )
        fi
    else
        note "btproxy: /etc/btproxy/config.json kept"
    fi
    if [ -d /etc/nftables.d ] && grep -qs 'nftables.d' /etc/nftables.conf; then
        if [ -e "$BTPROXY_NFT_FILE" ] && cmp -s "$HERE/packaging/btproxy.nft" "$BTPROXY_NFT_FILE"; then
            note "firewall: $BTPROXY_NFT_FILE unchanged"
        else
            [ -e "$BTPROXY_NFT_FILE" ] && run cp -p "$BTPROXY_NFT_FILE" "$BTPROXY_NFT_FILE.prev"
            put "$HERE/packaging/btproxy.nft" "$BTPROXY_NFT_FILE" 0644
            if [ -n "$DRY" ]; then
                printf '    + nft -c -f /etc/nftables.conf && systemctl reload nftables\n'
            elif nft -c -f /etc/nftables.conf; then
                rm -f "$BTPROXY_NFT_FILE.prev"
                systemctl -q is-active nftables && systemctl reload nftables
            else
                if [ -e "$BTPROXY_NFT_FILE.prev" ]; then mv -f "$BTPROXY_NFT_FILE.prev" "$BTPROXY_NFT_FILE"; else rm -f "$BTPROXY_NFT_FILE"; fi
                die "the firewall rejects $BTPROXY_NFT_FILE (left as it was): see the nft error above"
            fi
        fi
    fi
    run systemctl daemon-reload
    run systemctl enable --now btproxy.service
fi

# ---------------------------------------------------------------- front camera (shutter-gated MediaMTX RTSP/WebRTC)
if [ -z "${CAMERA:-}" ]; then
    if [ -e /dev/media0 ]; then
        CAMERA=yes
    else
        CAMERA=no
    fi
fi
if [ "$CAMERA" = yes ]; then
    say "Front camera RTSP/WebRTC (MediaMTX $MEDIAMTX_VERSION + hardware shutter gate)"
    ensure_trixie_backports
    if ! installed libcamera0.7 || ! installed gstreamer1.0-libcamera || ! installed v4l-utils; then
        if [ -n "$DRY" ]; then
            printf '    + apt-get install --no-install-recommends libcamera0.7/trixie-backports libcamera-ipa/trixie-backports gstreamer1.0-libcamera/trixie-backports v4l-utils\n'
        else
            DEBIAN_FRONTEND=noninteractive apt-get update -qq
            _cam_dry=$(apt-get install -s --no-install-recommends \
                libcamera0.7/trixie-backports libcamera-ipa/trixie-backports \
                gstreamer1.0-libcamera/trixie-backports v4l-utils)
            if printf '%s\n' "$_cam_dry" | grep -qiE '^(Inst|Remv).*mesa'; then
                die "camera apt install would touch Mesa (aborting to protect mesa-freedreno)"
            fi
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
                libcamera0.7/trixie-backports libcamera-ipa/trixie-backports \
                gstreamer1.0-libcamera/trixie-backports v4l-utils
        fi
    else
        note "camera packages (libcamera 0.7, gstreamer1.0-libcamera, v4l-utils) already installed"
    fi
    if [ -x /usr/local/bin/mediamtx ] && /usr/local/bin/mediamtx --version 2>/dev/null | grep -q "v${MEDIAMTX_VERSION}"; then
        note "mediamtx v${MEDIAMTX_VERSION} already installed"
    elif [ -n "$DRY" ]; then
        printf '    + curl -fsSL %s && sha256sum verify && install /usr/local/bin/mediamtx\n' "$MEDIAMTX_URL"
    else
        _mtx_tgz=$(mktemp /tmp/mediamtx-arm64.XXXXXX.tar.gz)
        _mtx_dir=$(mktemp -d /tmp/mediamtx-extract.XXXXXX)
        curl -fsSL -o "$_mtx_tgz" "$MEDIAMTX_URL"
        printf '%s  %s\n' "$MEDIAMTX_SHA256" "$_mtx_tgz" | sha256sum -c - >/dev/null || {
            rm -rf "$_mtx_tgz" "$_mtx_dir"
            die "mediamtx $MEDIAMTX_VERSION SHA-256 verification failed"
        }
        tar --no-same-owner --no-same-permissions -xzf "$_mtx_tgz" -C "$_mtx_dir" mediamtx
        install -m 0755 "$_mtx_dir/mediamtx" /usr/local/bin/mediamtx
        rm -rf "$_mtx_tgz" "$_mtx_dir"
    fi
    put "$HERE/packaging/70-camera-dma-heap.rules" "$CAMERA_UDEV_RULE" 0644
    put "$HERE/packaging/quack-camera-gate" /usr/local/bin/quack-camera-gate 0755
    put "$HERE/packaging/quack-camera-publisher" /usr/local/bin/quack-camera-publisher 0755
    put "$HERE/packaging/quack-camera-demand" /usr/local/bin/quack-camera-demand 0755
    put "$HERE/packaging/quack-camera-gate.service" "$UNITS/quack-camera-gate.service" 0644
    put "$HERE/packaging/quack-camera-publisher.service" "$UNITS/quack-camera-publisher.service" 0644
    put "$HERE/packaging/mediamtx.service" "$UNITS/mediamtx.service" 0644
    run install -d -m 0755 "$UNITS/mediamtx.service.d"
    put "$HERE/packaging/mediamtx.service.d/20-quack-log-level.conf" \
        "$UNITS/mediamtx.service.d/20-quack-log-level.conf" 0644
    # Create /run/quack-camera at boot via tmpfiles.d and use optional ReadWritePaths=-/run/quack-camera/handoff
    # so quack.service never hits 226/NAMESPACE on cold boot and cannot alter shutter/refs.
    if [ -n "$DRY" ]; then
        note "write /etc/tmpfiles.d/quack-camera.conf and $UNITS/quack.service.d/20-quack-camera-orientation.conf"
    else
        (
            umask 022
            install -d -m 0755 /etc/tmpfiles.d "$UNITS/quack.service.d"
            cat > /etc/tmpfiles.d/quack-camera.conf.new <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
d /run/quack-camera 0755 root root -
d /run/quack-camera/handoff 0755 quack quack -
EOF
            mv -f /etc/tmpfiles.d/quack-camera.conf.new /etc/tmpfiles.d/quack-camera.conf
            cat > "$UNITS/quack.service.d/20-quack-camera-orientation.conf.new" <<'EOF'
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
[Service]
ReadWritePaths=-/run/quack-camera/handoff
EOF
            mv -f "$UNITS/quack.service.d/20-quack-camera-orientation.conf.new" \
                "$UNITS/quack.service.d/20-quack-camera-orientation.conf"
        )
        command -v systemd-tmpfiles >/dev/null 2>&1 && systemd-tmpfiles --create /etc/tmpfiles.d/quack-camera.conf || true
    fi
    # The app owns the setting. Systemd applies it to the root-run publisher without giving the app
    # permission to manage system units. The publisher condition also applies on boot and on demand.
    _privacy_dropin=$UNITS/quack-camera-publisher.service.d
    run install -d -m 0755 "$_privacy_dropin"
    if [ -n "$DRY" ]; then
        note "write camera privacy publisher condition and stop units"
    else
        (
            umask 022
            cat > "$_privacy_dropin/privacy.conf.new" <<EOF
[Unit]
ConditionPathExists=!$CAMERA_DISABLED_FILE

[Service]
ExecCondition=/usr/bin/grep -qx open /run/quack-camera/shutter
EOF
            cat > "$UNITS/quack-camera-privacy-stop.path.new" <<EOF
[Path]
PathChanged=$CAMERA_DISABLED_FILE

[Install]
WantedBy=multi-user.target
EOF
            cat > "$UNITS/quack-camera-privacy-stop.service.new" <<EOF
[Unit]
ConditionPathExists=$CAMERA_DISABLED_FILE

[Service]
Type=oneshot
ExecStart=/usr/bin/systemctl stop quack-camera-publisher.service
EOF
        )
        mv -f "$_privacy_dropin/privacy.conf.new" "$_privacy_dropin/privacy.conf"
        mv -f "$UNITS/quack-camera-privacy-stop.path.new" "$UNITS/quack-camera-privacy-stop.path"
        mv -f "$UNITS/quack-camera-privacy-stop.service.new" "$UNITS/quack-camera-privacy-stop.service"
    fi
    if [ ! -f /etc/mediamtx/credentials.env ]; then
        if [ -n "$DRY" ]; then
            printf '    + generate /etc/mediamtx/credentials.env and /etc/mediamtx/mediamtx.yml\n'
        else
            (
                umask 077
                install -d -m 0750 /etc/mediamtx
                _rtsp_pass=$(python3 -c 'import secrets, string; print("".join(secrets.choice(string.ascii_letters + string.digits) for _ in range(16)))')
                printf 'RTSP_USER=quack\nRTSP_PASS=%s\n' "$_rtsp_pass" > /etc/mediamtx/credentials.env
                chmod 0600 /etc/mediamtx/credentials.env
            )
        fi
    else
        note "camera: /etc/mediamtx/credentials.env kept"
    fi
    if [ ! -f /etc/mediamtx/mediamtx.yml ]; then
        if [ -n "$DRY" ]; then
            printf '    + write /etc/mediamtx/mediamtx.yml\n'
        else
            (
                umask 077
                # shellcheck disable=SC1091
                . /etc/mediamtx/credentials.env
                cat > /etc/mediamtx/mediamtx.yml << EOF
logLevel: info
logDestinations: [stdout]

rtsp: yes
rtspAddress: :8554
rtspTransports: [tcp, udp]

rtmp: no
hls: no
srt: no

webrtc: yes
webrtcAddress: :8889
webrtcLocalUDPAddress: :8189

authMethod: internal
authInternalUsers:
  - user: any
    pass:
    ips: ["127.0.0.1", "::1"]
    permissions:
      - action: publish
      - action: read
  - user: $RTSP_USER
    pass: $RTSP_PASS
    ips: []
    permissions:
      - action: read
        path: main
      - action: read
        path: sub

paths:
  main:
    source: publisher
    runOnDemand: /usr/local/bin/quack-camera-demand main
    runOnDemandRestart: yes
    runOnDemandStartTimeout: 12s
    runOnDemandCloseAfter: 10s
  sub:
    source: publisher
    runOnDemand: /usr/local/bin/quack-camera-demand sub
    runOnDemandRestart: yes
    runOnDemandStartTimeout: 12s
    runOnDemandCloseAfter: 10s
EOF
                chmod 0600 /etc/mediamtx/mediamtx.yml
            )
        fi
    else
        note "camera: /etc/mediamtx/mediamtx.yml kept"
    fi
    if [ -d /etc/nftables.d ] && grep -qs 'nftables.d' /etc/nftables.conf; then
        if [ -e "$CAMERA_NFT_FILE" ] && cmp -s "$HERE/packaging/60-quack-camera.nft" "$CAMERA_NFT_FILE"; then
            note "firewall: $CAMERA_NFT_FILE unchanged"
        else
            [ -e "$CAMERA_NFT_FILE" ] && run cp -p "$CAMERA_NFT_FILE" "$CAMERA_NFT_FILE.prev"
            put "$HERE/packaging/60-quack-camera.nft" "$CAMERA_NFT_FILE" 0644
            if [ -n "$DRY" ]; then
                printf '    + nft -c -f /etc/nftables.conf && systemctl reload nftables\n'
            elif nft -c -f /etc/nftables.conf; then
                rm -f "$CAMERA_NFT_FILE.prev"
                systemctl -q is-active nftables && systemctl reload nftables
            else
                [ -e "$CAMERA_NFT_FILE.prev" ] && mv "$CAMERA_NFT_FILE.prev" "$CAMERA_NFT_FILE" || rm -f "$CAMERA_NFT_FILE"
                die "the firewall rejects $CAMERA_NFT_FILE (left as it was): see the nft error above"
            fi
        fi
    fi
    run systemctl daemon-reload
    run systemctl enable --now quack-camera-privacy-stop.path
    run systemctl start quack-camera-privacy-stop.service
    # Apply the unit environment on upgrades, including retries after writing the drop-in.
    run systemctl try-restart mediamtx.service
    run systemctl enable --now quack-camera-gate.service mediamtx.service
fi

# ---------------------------------------------------------------- libraries check
for b in quack quack-video-player airplay/uxplay; do
    [ "$b" = airplay/uxplay ] && [ "$AIRPLAY" != yes ] && continue
    [ "$b" = quack-video-player ] && [ ! -e "$PREFIX/$b" ] && [ ! -e "$HERE/opt/$b" ] && continue
    f=$PREFIX/$b
    [ -e "$f" ] || f=$HERE/opt/$b
    if ldd "$f" 2>/dev/null | grep -q 'not found'; then
        warn "$b: missing libraries: $(ldd "$f" | awk '/not found/ {print $1}' | tr '\n' ' ')"
    fi
done

# ---------------------------------------------------------------- start
run install -m 0644 "$HERE/VERSION" "$PREFIX/VERSION"
run systemctl daemon-reload
UNITS_ON=quack.service
if have_unit home-companion-brain.service; then
    run systemctl disable --now home-companion-brain.service
fi
if [ "$QUACK_MODE" = yes ] && [ "$WEB" != yes ]; then
    if [ "$WEB_AVAILABLE" = yes ] || have_unit quack-web.service; then
        # Disabling removes the .wants link, so restarting the body cannot pull the helper back in.
        run systemctl disable --now quack-web.service
    fi
elif [ "$WEB_AVAILABLE" = yes ]; then
    UNITS_ON="$UNITS_ON quack-web.service"
fi
# shellcheck disable=SC2086
run systemctl enable $UNITS_ON
if echo " $UNITS_ON " | grep -q " quack-web\.service " \
    && [ ! -e "$UNITS/quack.service.wants/quack-web.service" ]; then
    # Recreate WantedBy=quack.service when an existing Alias symlink (home-companion-web.service)
    # caused `systemctl enable` to consider the unit already enabled.
    run systemctl reenable quack-web.service
fi
if [ -n "$DRY" ] || systemctl -q is-active quack.service; then
    say "restarting the services"
    # shellcheck disable=SC2086
    run systemctl restart $UNITS_ON
else
    say "starting the services"
    # shellcheck disable=SC2086
    run systemctl start $UNITS_ON
fi
if have_unit quack-sound-packs.service || { [ -n "$DRY" ] && [ -f "$HERE/packaging/quack-sound-packs.service" ]; }; then
    if [ "$SOUND_PACKS_SYNC" = no ]; then
        have_unit quack-sound-packs.service && run systemctl disable quack-sound-packs.service
        note "stock sound packs background sync disabled (--no-sound-packs-sync)"
    elif [ "$_sound_packs_installed_local" = yes ]; then
        note "stock sound packs stamped locally; skipping background download"
    else
        if [ ! -d /var/lib/quack ]; then
            run install -d -m 0755 -o quack -g quack /var/lib/quack
        fi
        run install -d -m 0755 -o quack -g quack /var/lib/quack/packs
        run systemctl enable quack-sound-packs.service
        run systemctl start --no-block quack-sound-packs.service
        note "stock sound packs background sync started (non-blocking; journalctl -u quack-sound-packs -f)"
    fi
fi

# ---------------------------------------------------------------- next steps
IP=$(ip -4 -o route get 192.0.2.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p')
cat <<EOF

quack $BUNDLE_VERSION is $( [ -n "$DRY" ] && echo "ready to be installed (dry run)" || echo installed).

Next:
  1. On the device's screen: Altro -> Home Assistant shows a QR code. Open it with a phone logged in
     to Home Assistant and confirm: the device links itself and sets up the rest in Home Assistant
     (the Wyoming satellite, its tools over MCP, the conversation agent, the voice pipeline), then
     shows what it did. By hand instead: Settings -> Devices & services -> Add integration ->
     Wyoming Protocol, host ${IP:-<device address>}, port 10700.
  2. Say "Okay Alfred".

Configuration: $ETC/quack.toml (then systemctl restart quack)
Log:           journalctl -u quack -f
Remove:        $HERE/install.sh --uninstall [--purge]
EOF
