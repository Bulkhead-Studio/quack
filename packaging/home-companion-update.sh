#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Installs a release of home-companion when the body asks (Settings -> Info -> Install): run as
# root by home-companion-update.service, started by home-companion-update.path when the body
# writes a release tag to /var/lib/home-companion/update/request.
#
# Trust: the repository comes from the root-owned configuration only ([update] repo in
# /etc/home-companion/home-companion.toml), never from the body; the body only chooses a tag of
# it, with the bundle's SHA-256 the user saw and confirmed on the screen: only a bundle with exactly
# that hash, the same as in the release's SHA256SUMS, is installed. What runs now is kept, and put
# back if the new body does not stay up.
#
# It says how it goes in /var/lib/home-companion/update/status (key=value lines, read by the body).
set -u

STATE=/var/lib/home-companion/update
REQ=$STATE/request
STATUS=$STATE/status
CONF=/etc/home-companion/home-companion.toml
OPT=/opt/home-companion
UNITS=/etc/systemd/system
KEEP=/var/lib/home-companion-update/previous
ROOT_WORK_BASE=/var/lib/home-companion-update
WORK=
DEFAULT_REPO=m0s4ik/home-companion
# The body must be up this long after the install, without systemd restarting it.
SETTLE=60

VERSION=
# What the screen shows (update.rs, Status): the step under way, its progress, why it stopped.
STEP=starting
BYTES=0
TOTAL=0
LEFT=0
run_as_hc() {
    if command -v runuser >/dev/null 2>&1; then
        runuser -u home-companion -- "$@"
    else
        su -s /bin/sh home-companion -c 'exec "$@"' -- sh "$@"
    fi
}
status() { # phase message
    printf 'phase=%s\nstep=%s\nversion=%s\nmessage=%s\nbytes=%s\ntotal=%s\nleft=%s\nat=%s\n' \
        "$1" "$STEP" "$VERSION" "$2" "$BYTES" "$TOTAL" "$LEFT" "$(date +%s)" |
        run_as_hc sh -c 'umask 027; tmp="$1.tmp"; rm -f -- "$tmp" && cat > "$tmp" && mv -f -- "$tmp" "$1"' _ "$STATUS"
}
step() { # phase: the step under way
    STEP=$1
    status "$1" ""
    echo "home-companion-update: $1 $VERSION"
}
fail() {
    echo "home-companion-update: failed during $STEP: $1"
    status failed "$1"
    [ -n "$WORK" ] && rm -rf -- "$WORK"
    exit 1
}

# ---------------------------------------------------------------- the request
[ -d "$STATE" ] && [ ! -L "$STATE" ] || {
    echo "home-companion-update: invalid state directory $STATE" >&2
    exit 1
}
[ -f "$REQ" ] && [ ! -L "$REQ" ] || exit 0
# "<tag> <sha256>"
LINE=$(run_as_hc head -c 160 -- "$REQ" | head -n 1 | tr -d '\r')
run_as_hc rm -f -- "$REQ"
TAG=${LINE%% *}
SHA=${LINE#* }
case $TAG in
    ""|*[!A-Za-z0-9._-]*) fail "not a release tag" ;;
esac
case $SHA in
    *[!0-9a-f]*) fail "no confirmed SHA-256" ;;
esac
[ ${#SHA} -eq 64 ] || fail "no confirmed SHA-256"
VERSION=${TAG#v}

# The repository: [update] repo of the configuration, else ours.
REPO=$(awk '
    /^[[:space:]]*\[/ { sect = $0; gsub(/[[:space:]]/, "", sect) }
    sect == "[update]" && /^[[:space:]]*repo[[:space:]]*=/ {
        sub(/^[^=]*=[[:space:]]*"/, ""); sub(/".*$/, ""); print; exit
    }' "$CONF" 2>/dev/null)
[ -n "$REPO" ] || REPO=$DEFAULT_REPO
case $REPO in
    */*/*|/*|*/|*..*|*[!A-Za-z0-9._/-]*) fail "[update] repo is not owner/name: $REPO" ;;
    */*) ;;
    *) fail "[update] repo is not owner/name: $REPO" ;;
esac

case $(uname -m) in
    aarch64) ARCH=arm64 ;;
    x86_64) ARCH=amd64 ;;
    *) ARCH=$(uname -m) ;;
esac
NAME=home-companion-$VERSION-$ARCH
BASE=https://github.com/$REPO/releases/download/$TAG

# ---------------------------------------------------------------- download and check
step downloading
install -d -m 0700 -o root -g root "$ROOT_WORK_BASE" || fail "cannot create $ROOT_WORK_BASE"
WORK=$(mktemp -d "$ROOT_WORK_BASE/work.XXXXXX") || fail "cannot create work dir in $ROOT_WORK_BASE"
# Its size first, then the download in the background, the bytes written to the status every second.
TOTAL=$(curl -fsSLI --max-time 30 "$BASE/$NAME.tar.gz" | tr -d '\r' |
    awk 'tolower($1) == "content-length:" { n = $2 } END { print n + 0 }')
curl -fsSL --max-time 900 -o "$WORK/$NAME.tar.gz" "$BASE/$NAME.tar.gz" &
DL=$!
while kill -0 "$DL" 2>/dev/null; do
    BYTES=$(stat -c %s "$WORK/$NAME.tar.gz" 2>/dev/null || echo 0)
    status downloading ""
    sleep 1
done
wait "$DL" || fail "download of $NAME.tar.gz"
BYTES=$(stat -c %s "$WORK/$NAME.tar.gz")
status downloading ""
curl -fsSL --max-time 60 -o "$WORK/SHA256SUMS" "$BASE/SHA256SUMS" || fail "download of SHA256SUMS"
step checking
GOT=$(sha256sum "$WORK/$NAME.tar.gz" | cut -d' ' -f1)
[ "$GOT" = "$SHA" ] || fail "$NAME.tar.gz has SHA-256 $GOT, not the one confirmed"
awk -v h="$SHA" -v n="$NAME.tar.gz" 'tolower($1) == h && ($2 == n || $2 == "*" n) { f = 1 } END { exit !f }' \
    "$WORK/SHA256SUMS" ||
    fail "$NAME.tar.gz is not in SHA256SUMS with the confirmed SHA-256"
(umask 022 && tar --no-same-owner -C "$WORK" -xzf "$WORK/$NAME.tar.gz") || fail "the bundle does not unpack"
[ -x "$WORK/$NAME/install.sh" ] || fail "no install.sh in the bundle"

# ---------------------------------------------------------------- keep what runs now
rm -rf "$KEEP"
# shellcheck disable=SC2015
mkdir -p "${KEEP%/*}" && chmod 700 "${KEEP%/*}" && mkdir -p "$KEEP/units" || fail "cannot create $KEEP"
cp -a "$OPT" "$KEEP/opt" || fail "cannot keep $OPT"
for f in "$UNITS"/home-companion*; do
    [ -e "$f" ] && cp -a "$f" "$KEEP/units/"
done
[ -f /etc/nftables.d/home-companion.nft ] && cp -a /etc/nftables.d/home-companion.nft "$KEEP/"

restore() {
    rm -rf "$OPT.new"
    cp -a "$KEEP/opt" "$OPT.new" && rm -rf "$OPT" && mv "$OPT.new" "$OPT"
    rm -rf "$UNITS"/home-companion*
    cp -a "$KEEP/units/." "$UNITS/"
    [ -f "$KEEP/home-companion.nft" ] && cp -a "$KEEP/home-companion.nft" /etc/nftables.d/
    systemctl daemon-reload
    systemctl restart home-companion-brain.service home-companion.service
}

# ---------------------------------------------------------------- install
step installing
INSTALL_LOG=$ROOT_WORK_BASE/install.log
: > "$INSTALL_LOG"
chmod 0600 "$INSTALL_LOG"
if ! "$WORK/$NAME/install.sh" --yes > "$INSTALL_LOG" 2>&1; then
    run_as_hc sh -c 'umask 027; rm -f -- "$1" && cat > "$1"' _ "$STATE/install.log" < "$INSTALL_LOG" || true
    restore
    echo "home-companion-update: install.sh failed, the version before is back"
    status rolled-back "install.sh failed (see $STATE/install.log)"
    rm -rf -- "$WORK"
    exit 1
fi
run_as_hc sh -c 'umask 027; rm -f -- "$1" && cat > "$1"' _ "$STATE/install.log" < "$INSTALL_LOG" || true

# ---------------------------------------------------------------- does it stay up?
step waiting
restarts=$(systemctl show -p NRestarts --value home-companion.service)
LEFT=$SETTLE
stable=yes
while [ "$LEFT" -gt 0 ]; do
    status waiting ""
    sleep 2
    LEFT=$((LEFT - 2))
    if ! systemctl -q is-active home-companion.service ||
        [ "$(systemctl show -p NRestarts --value home-companion.service)" != "$restarts" ]; then
        stable=no
        break
    fi
done
LEFT=0
if [ "$stable" = no ]; then
    restore
    echo "home-companion-update: the new version did not stay up, the version before is back"
    status rolled-back "the new version did not stay up"
    rm -rf -- "$WORK"
    exit 1
fi
STEP="done"
status "done" ""
echo "home-companion-update: done $VERSION"
rm -rf -- "$WORK"
