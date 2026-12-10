#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Offline regression tests for:
#   1. os/migrations/0011-sync-quack-firewall-and-units.sh (firewall TCP 8080, tmpfiles,
#      20-quack-camera-orientation.conf ReadWritePaths=-, user@.service.d [Service], idempotency)
#   2. packaging/quack-camera-publisher filter graphs & single-stream-on-demand encoding
#   3. packaging/quack-camera-demand start/restart/stop transitions & privacy shutter gating

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/quack-lane-e-test.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

# Portable inode helper (GNU stat on Linux, BSD stat on macOS)
file_inode() {
  stat -c '%i' "$1" 2>/dev/null || stat -f '%i' "$1"
}

# On non-GNU hosts (e.g. macOS), BSD `install` does not support GNU `install -D <src> <dst>`.
# Provide a minimal shim in TMP_DIR/bin so offline migration 0011 replay runs identically on macOS & Linux.
if ! install --version 2>/dev/null | grep -qi 'gnu'; then
  mkdir -p "$TMP_DIR/bin"
  REAL_INSTALL="$(command -v install)"
  cat > "$TMP_DIR/bin/install" <<EOF
#!/usr/bin/env bash
set -euo pipefail
has_D=0
args=()
for arg in "\$@"; do
  if [ "\$arg" = "-D" ]; then
    has_D=1
  else
    args+=("\$arg")
  fi
done
if [ "\$has_D" -eq 1 ] && [ "\${#args[@]}" -ge 2 ]; then
  dst="\${args[\${#args[@]}-1]}"
  mkdir -p "\$(dirname "\$dst")"
fi
exec "$REAL_INSTALL" "\${args[@]}"
EOF
  chmod +x "$TMP_DIR/bin/install"
  export PATH="$TMP_DIR/bin:$PATH"
fi

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_contains() {
  local haystack="$1"
  local needle="$2"
  local label="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    fail "$label: expected to contain '$needle', got:\n$haystack"
  fi
}

assert_not_contains() {
  local haystack="$1"
  local needle="$2"
  local label="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    fail "$label: expected NOT to contain '$needle', got:\n$haystack"
  fi
}

# ---- 0. Zero CRLF check on owned scripts/units ---------------------------------
for f in \
  "$REPO_ROOT/os/migrations/0011-sync-quack-firewall-and-units.sh" \
  "$REPO_ROOT/os/migrations/0012-ensure-quack-web-wants.sh" \
  "$REPO_ROOT/packaging/quack-camera-publisher" \
  "$REPO_ROOT/packaging/quack-camera-publisher.service" \
  "$REPO_ROOT/packaging/quack-camera-demand" \
  "$REPO_ROOT/packaging/quack.service" \
  "$REPO_ROOT/packaging/quack.nft" \
  "$REPO_ROOT/os/common/systemd/user@.service.d/10-quack-shutdown.conf"; do
  if LC_ALL=C grep -q $'\r' "$f"; then
    fail "CRLF detected in $f"
  fi
done

# ---- 1. Migration 0011 offline replay & idempotency ----------------------------
ROOT="$TMP_DIR/root-0011"
mkdir -p \
  "$ROOT/etc/nftables.d" \
  "$ROOT/etc/systemd/system/quack.service.d" \
  "$ROOT/etc/systemd/system/home-companion.service.d" \
  "$ROOT/etc/systemd/system/user@.service.d" \
  "$ROOT/usr/local/bin" \
  "$ROOT/usr/share/quack/os/user@.service.d"

# Seed stale pre-fix Unit 01 state:
# - Old quack.nft missing port 8080 + stale home-companion.nft
cat > "$ROOT/etc/nftables.d/quack.nft" <<'EOF'
ip saddr $LAN_V4 tcp dport 8124 accept comment "quack: link"
EOF
cat > "$ROOT/etc/nftables.d/home-companion.nft" <<'EOF'
ip saddr $LAN_V4 tcp dport 8124 accept comment "legacy"
EOF
# - Broken 20-quack-camera-orientation.conf without '-' prefix or /handoff suffix
cat > "$ROOT/etc/systemd/system/quack.service.d/20-quack-camera-orientation.conf" <<'EOF'
[Service]
ReadWritePaths=/run/quack-camera
EOF
cat > "$ROOT/etc/systemd/system/home-companion.service.d/20-quack-camera-orientation.conf" <<'EOF'
[Service]
ReadWritePaths=-/run/quack-camera
EOF
# - Broken user@.service.d/10-quack-shutdown.conf with invalid [Manager] section
cat > "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf" <<'EOF'
[Manager]
DefaultTimeoutStopSec=5s
EOF
# - Existing camera publisher/demand/service + staged updated versions in /usr/share/quack/os
echo "#!/bin/bash" > "$ROOT/usr/local/bin/quack-camera-publisher"
echo "#!/bin/bash" > "$ROOT/usr/local/bin/quack-camera-demand"
echo "[Service]" > "$ROOT/etc/systemd/system/quack-camera-publisher.service"
cp "$REPO_ROOT/packaging/mediamtx.service" "$ROOT/etc/systemd/system/mediamtx.service"
cp "$REPO_ROOT/packaging/quack.nft" "$ROOT/usr/share/quack/os/quack.nft"
cp "$REPO_ROOT/packaging/quack-camera-publisher" "$ROOT/usr/share/quack/os/quack-camera-publisher"
cp "$REPO_ROOT/packaging/quack-camera-demand" "$ROOT/usr/share/quack/os/quack-camera-demand"
cp "$REPO_ROOT/packaging/quack-camera-publisher.service" "$ROOT/usr/share/quack/os/quack-camera-publisher.service"
cp "$REPO_ROOT/os/common/systemd/user@.service.d/10-quack-shutdown.conf" \
   "$ROOT/usr/share/quack/os/user@.service.d/10-quack-shutdown.conf"

QUACK_TARGET_ROOT="$ROOT" bash -euo pipefail "$REPO_ROOT/os/migrations/0011-sync-quack-firewall-and-units.sh"

# Verify firewall synced with TCP 8080 & legacy nft removed
cmp -s "$REPO_ROOT/packaging/quack.nft" "$ROOT/etc/nftables.d/quack.nft" \
  || fail "0011 did not sync canonical packaging/quack.nft"
grep -q 'tcp dport 8080 accept' "$ROOT/etc/nftables.d/quack.nft" \
  || fail "0011 quack.nft missing TCP 8080"
[ ! -e "$ROOT/etc/nftables.d/home-companion.nft" ] \
  || fail "0011 did not remove stale home-companion.nft"

# Verify tmpfiles.d installed with separated shutter/handoff permissions
[ -f "$ROOT/etc/tmpfiles.d/quack-camera.conf" ] \
  || fail "0011 missing /etc/tmpfiles.d/quack-camera.conf"
grep -qx 'd /run/quack-camera 0755 root root -' "$ROOT/etc/tmpfiles.d/quack-camera.conf" \
  || fail "0011 tmpfiles root entry mismatch"
grep -qx 'd /run/quack-camera/handoff 0755 quack quack -' "$ROOT/etc/tmpfiles.d/quack-camera.conf" \
  || fail "0011 tmpfiles handoff entry mismatch"
! grep -q '0775 root quack' "$ROOT/etc/tmpfiles.d/quack-camera.conf" \
  || fail "0011 tmpfiles still grants group write on /run/quack-camera"

# Verify 20-quack-camera-orientation.conf now uses ReadWritePaths=-/run/quack-camera/handoff
for dropin in \
  "$ROOT/etc/systemd/system/quack.service.d/20-quack-camera-orientation.conf" \
  "$ROOT/etc/systemd/system/home-companion.service.d/20-quack-camera-orientation.conf"; do
  grep -qx 'ReadWritePaths=-/run/quack-camera/handoff' "$dropin" \
    || fail "0011 did not rewrite $dropin to ReadWritePaths=-/run/quack-camera/handoff"
  ! grep -q '/handoff/handoff' "$dropin" \
    || fail "0011 double-appended /handoff in $dropin"
done

# Verify user@.service.d/10-quack-shutdown.conf uses [Service] + TimeoutStopSec=5s
grep -qx '\[Service\]' "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf" \
  || fail "0011 user@.service.d missing [Service]"
grep -qx 'TimeoutStopSec=5s' "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf" \
  || fail "0011 user@.service.d missing TimeoutStopSec=5s"
! grep -q '\[Manager\]' "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf" \
  || fail "0011 user@.service.d still contains [Manager]"

# Verify existing camera binaries/unit were refreshed
cmp -s "$REPO_ROOT/packaging/quack-camera-publisher" "$ROOT/usr/local/bin/quack-camera-publisher" \
  || fail "0011 did not refresh quack-camera-publisher"
cmp -s "$REPO_ROOT/packaging/quack-camera-demand" "$ROOT/usr/local/bin/quack-camera-demand" \
  || fail "0011 did not refresh quack-camera-demand"
cmp -s "$REPO_ROOT/packaging/quack-camera-publisher.service" "$ROOT/etc/systemd/system/quack-camera-publisher.service" \
  || fail "0011 did not refresh quack-camera-publisher.service"

# Second run must be 100% idempotent (inodes unchanged)
ino_nft="$(file_inode "$ROOT/etc/nftables.d/quack.nft")"
ino_dropin="$(file_inode "$ROOT/etc/systemd/system/quack.service.d/20-quack-camera-orientation.conf")"
ino_shutdown="$(file_inode "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf")"
QUACK_TARGET_ROOT="$ROOT" bash -euo pipefail "$REPO_ROOT/os/migrations/0011-sync-quack-firewall-and-units.sh"
[ "$(file_inode "$ROOT/etc/nftables.d/quack.nft")" = "$ino_nft" ] || fail "0011 rewrote quack.nft on 2nd run"
[ "$(file_inode "$ROOT/etc/systemd/system/quack.service.d/20-quack-camera-orientation.conf")" = "$ino_dropin" ] \
  || fail "0011 rewrote 20-quack-camera-orientation.conf on 2nd run"
[ "$(file_inode "$ROOT/etc/systemd/system/user@.service.d/10-quack-shutdown.conf")" = "$ino_shutdown" ] \
  || fail "0011 rewrote 10-quack-shutdown.conf on 2nd run"

# A remaining helper on a camera-free unit does not indicate an installed camera service.
rm "$ROOT/etc/systemd/system/mediamtx.service"
printf '%s\n' '#!/bin/bash' '# leftover camera helper' > "$TMP_DIR/leftover-camera-demand"
cp "$TMP_DIR/leftover-camera-demand" "$ROOT/usr/local/bin/quack-camera-demand"
QUACK_TARGET_ROOT="$ROOT" bash -euo pipefail "$REPO_ROOT/os/migrations/0011-sync-quack-firewall-and-units.sh"
cmp -s "$TMP_DIR/leftover-camera-demand" "$ROOT/usr/local/bin/quack-camera-demand" \
  || fail "0011 refreshed a leftover helper without MediaMTX installed"

echo "PASS: migration 0011 offline replay + idempotency"

# ---- 2. quack-camera-publisher filter-graph & demand-mode tests ----------------
CAM="$TMP_DIR/cam"
mkdir -p "$CAM/refs"
echo "open" > "$CAM/shutter"
echo "landscape" > "$CAM/orientation"
POLICY_MISSING="$CAM/no-policy"
DISABLED_MISSING="$CAM/no-disabled"

run_pub_plan() {
  QUACK_CAMERA_REF_DIR="$CAM/refs" \
  QUACK_CAMERA_SHUTTER_FILE="$CAM/shutter" \
  QUACK_CAMERA_ORIENTATION_FILE="$CAM/orientation" \
  QUACK_CAMERA_POLICY_FILE="$POLICY_MISSING" \
  QUACK_CAMERA_LEGACY_POLICY_FILE="$POLICY_MISSING" \
  QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
  QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
  QUACK_CAMERA_SKIP_PID_CHECK=1 \
  "$REPO_ROOT/packaging/quack-camera-publisher" --print-plan
}

# 2a. Main-only landscape (Scrypted 24/7 case: ZERO /sub encoder!)
rm -f "$CAM/refs"/*
touch "$CAM/refs/main.1001"
plan="$(run_pub_plan)"
assert_contains "$plan" "STREAM_MODE=main" "main-only landscape mode"
assert_contains "$plan" "FILTER_GRAPH=[0:v]format=yuv420p[m]" "main-only landscape filter"
assert_contains "$plan" "-threads 2" "main-only threads"
assert_contains "$plan" "repeat-headers=1" "main-only repeat-headers"
assert_contains "$plan" "rtsp://127.0.0.1:8554/main" "main-only rtsp URL"
assert_not_contains "$plan" "rtsp://127.0.0.1:8554/sub" "main-only must not encode /sub"
assert_not_contains "$plan" "split=2" "main-only must not split"

# 2b. Main-only portrait (policy=auto -> transpose=2, still ZERO /sub encoder!)
echo "portrait" > "$CAM/orientation"
plan="$(run_pub_plan)"
assert_contains "$plan" "STREAM_MODE=main" "main-only portrait mode"
assert_contains "$plan" "FILTER_GRAPH=[0:v]transpose=2,format=yuv420p[m]" "main-only portrait filter"
assert_not_contains "$plan" "rtsp://127.0.0.1:8554/sub" "main-only portrait must not encode /sub"

# 2c. Main-only portrait with lock_landscape policy -> no transpose
plan="$(QUACK_CAMERA_PORTRAIT_POLICY=lock_landscape run_pub_plan)"
assert_contains "$plan" "FILTER_GRAPH=[0:v]format=yuv420p[m]" "lock_landscape suppresses transpose"

# 2d. Main + Sub portrait -> dual encode with 480:640 sub and -threads 1 for sub
touch "$CAM/refs/sub.2002"
plan="$(run_pub_plan)"
assert_contains "$plan" "STREAM_MODE=both" "both portrait mode"
assert_contains "$plan" "FILTER_GRAPH=[0:v]transpose=2,split=2[vmain][vsub];[vmain]format=yuv420p[m];[vsub]fps=15,scale=480:640,format=yuv420p[s]" "both portrait filter"
assert_contains "$plan" "rtsp://127.0.0.1:8554/main" "both has /main"
assert_contains "$plan" "rtsp://127.0.0.1:8554/sub" "both has /sub"
assert_contains "$plan" "-threads 1" "both caps sub to 1 thread"

# 2e. Main + Sub landscape -> dual encode with 640:480 sub
echo "landscape" > "$CAM/orientation"
plan="$(run_pub_plan)"
assert_contains "$plan" "STREAM_MODE=both" "both landscape mode"
assert_contains "$plan" "FILTER_GRAPH=[0:v]split=2[vmain][vsub];[vmain]format=yuv420p[m];[vsub]fps=15,scale=640:480,format=yuv420p[s]" "both landscape filter"

# 2f. Sub-only landscape -> zero /main encoder!
rm -f "$CAM/refs/main.1001"
plan="$(run_pub_plan)"
assert_contains "$plan" "STREAM_MODE=sub" "sub-only landscape mode"
assert_contains "$plan" "FILTER_GRAPH=[0:v]fps=15,scale=640:480,format=yuv420p[s]" "sub-only landscape filter"
assert_not_contains "$plan" "rtsp://127.0.0.1:8554/main" "sub-only must not encode /main"

# 2g. Dead PID ref pruning (when PID check enabled, stale sub.999999 is pruned -> falls back to main-only!)
rm -f "$CAM/refs"/*
touch "$CAM/refs/main.$$"
touch "$CAM/refs/sub.999999"
plan="$(
  QUACK_CAMERA_REF_DIR="$CAM/refs" \
  QUACK_CAMERA_SHUTTER_FILE="$CAM/shutter" \
  QUACK_CAMERA_ORIENTATION_FILE="$CAM/orientation" \
  QUACK_CAMERA_POLICY_FILE="$POLICY_MISSING" \
  QUACK_CAMERA_LEGACY_POLICY_FILE="$POLICY_MISSING" \
  QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
  QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
  "$REPO_ROOT/packaging/quack-camera-publisher" --print-plan
)"
assert_contains "$plan" "STREAM_MODE=main" "stale dead sub PID pruned"
[ ! -e "$CAM/refs/sub.999999" ] || fail "stale dead ref file was not removed"

# 2h. Privacy shutter closed fails closed
echo "closed" > "$CAM/shutter"
if run_pub_plan >/dev/null 2>&1; then
  fail "quack-camera-publisher must fail closed when shutter is closed"
fi
echo "open" > "$CAM/shutter"

# 2h-bis. Symlinked orientation file is ignored (falls back to landscape, never follows symlink)
echo "portrait" > "$CAM/portrait-target"
rm -f "$CAM/orientation"
ln -s "$CAM/portrait-target" "$CAM/orientation"
rm -f "$CAM/refs"/*
touch "$CAM/refs/main.1001"
plan="$(run_pub_plan)"
assert_contains "$plan" "FILTER_GRAPH=[0:v]format=yuv420p[m]" "symlinked orientation must be ignored"
rm -f "$CAM/orientation" "$CAM/portrait-target"
echo "landscape" > "$CAM/orientation"

# 2i. Service unit scheduling & hardening bounds
grep -qx 'Nice=15' "$REPO_ROOT/packaging/quack-camera-publisher.service" || fail "missing Nice=15"
grep -qx 'CPUWeight=20' "$REPO_ROOT/packaging/quack-camera-publisher.service" || fail "missing CPUWeight=20"
grep -qx 'CPUQuota=140%' "$REPO_ROOT/packaging/quack-camera-publisher.service" || fail "missing CPUQuota=140%"
grep -qx 'ReadWritePaths=-/run/quack-camera' "$REPO_ROOT/packaging/quack-camera-publisher.service" \
  || fail "missing ReadWritePaths=-/run/quack-camera"
grep -qx 'ReadWritePaths=-/run/quack-camera/handoff' "$REPO_ROOT/packaging/quack.service" \
  || fail "quack.service missing ReadWritePaths=-/run/quack-camera/handoff"
grep -qx 'StateDirectoryMode=0700' "$REPO_ROOT/packaging/quack.service" \
  || fail "quack.service missing StateDirectoryMode=0700"
grep -q 'p=\$\${p%/\*}; p=\$\${p%/\*};' "$REPO_ROOT/packaging/quack.service" \
  || fail "quack.service missing single-% parent strip in i2c udev walk"

echo "PASS: quack-camera-publisher filter-graph & scheduling checks"

# ---- 3. quack-camera-demand start/restart/stop transition tests ----------------
DEM="$TMP_DIR/demand"
mkdir -p "$DEM/refs"
echo "open" > "$DEM/shutter"
STUB_LOG="$DEM/systemctl.log"
STUB_STATE="$DEM/active"
STUB_CTL="$DEM/systemctl-stub"
cat > "$STUB_CTL" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [ "\${1:-}" = "-q" ] && [ "\${2:-}" = "is-active" ]; then
  [ -f "$STUB_STATE" ]
  exit \$?
fi
printf '%s\n' "\$*" >> "$STUB_LOG"
case "\${1:-}" in
  start|restart) touch "$STUB_STATE" ;;
  stop) rm -f "$STUB_STATE" ;;
esac
EOF
chmod +x "$STUB_CTL"

# Scenario A: main is already active (active-streams=main), sub connects -> must RESTART to add /sub,
# and when sub exits (ONCE_MODE=1 cleanup), active-streams=both -> must RESTART --no-block to drop /sub!
touch "$DEM/refs/main.1001"
touch "$STUB_STATE"
echo "main" > "$DEM/active-streams"
: > "$STUB_LOG"
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=1 \
  "$REPO_ROOT/packaging/quack-camera-demand" sub
log_out="$(cat "$STUB_LOG")"
assert_contains "$log_out" "restart quack-camera-publisher.service" "adding /sub while main active must restart publisher"

# Now simulate publisher having recorded active-streams=both, then sub disconnects while main remains
echo "both" > "$DEM/active-streams"
: > "$STUB_LOG"
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=1 \
  "$REPO_ROOT/packaging/quack-camera-demand" sub
log_out="$(cat "$STUB_LOG")"
assert_contains "$log_out" "restart --no-block quack-camera-publisher.service" \
  "dropping /sub while main stays active must restart publisher to reclaim CPU"

# Scenario B: last reader exits -> must stop publisher
rm -f "$DEM/refs"/* "$STUB_STATE" "$DEM/active-streams"
: > "$STUB_LOG"
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=1 \
  "$REPO_ROOT/packaging/quack-camera-demand" main
log_out="$(cat "$STUB_LOG")"
assert_contains "$log_out" "start quack-camera-publisher.service" "first reader starts publisher"
assert_contains "$log_out" "stop --no-block quack-camera-publisher.service" "last reader stops publisher"

echo "PASS: quack-camera-demand start/restart/stop transitions"

# Scenario C: closed privacy shutter rate-limits stderr logging to <= 1 line per cooldown interval
rm -f "$DEM/refs"/* "$STUB_STATE" "$DEM/active-streams" "$DEM/shutter-closed-logged-at"
echo "closed" > "$DEM/shutter"
: > "$STUB_LOG"
ERR_LOG="$DEM/shutter-closed.err"
: > "$ERR_LOG"
for _i in 1 2 3 4 5; do
  rc=0
  QUACK_CAMERA_REF_DIR="$DEM/refs" \
  QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
  QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
  QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
  QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
  QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
  QUACK_CAMERA_SKIP_PID_CHECK=1 \
  QUACK_CAMERA_DEMAND_ONCE=1 \
  QUACK_CAMERA_SHUTTER_LOG_INTERVAL_SECS=60 \
    "$REPO_ROOT/packaging/quack-camera-demand" main 2>>"$ERR_LOG" || rc=$?
  [ "$rc" -ne 0 ] || fail "closed shutter must fail closed (got exit 0)"
done
[ ! -s "$STUB_LOG" ] || fail "closed shutter must never invoke systemctl, got: $(cat "$STUB_LOG")"
err_lines="$(wc -l < "$ERR_LOG" | tr -d '[:space:]')"
[ "$err_lines" = "1" ] \
  || fail "closed shutter must rate-limit stderr to 1 line per interval across 5 rapid calls, got $err_lines:\n$(cat "$ERR_LOG")"

# Backdate the stamp past the 60s window and verify a fresh log line IS emitted once cooldown expires
python3 - "$DEM/shutter-closed-logged-at" <<'PY'
import sys, time
from pathlib import Path
Path(sys.argv[1]).write_text(f"{time.monotonic() - 65}\n", encoding="utf-8")
PY
rc=0
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=1 \
QUACK_CAMERA_SHUTTER_LOG_INTERVAL_SECS=60 \
  "$REPO_ROOT/packaging/quack-camera-demand" main 2>>"$ERR_LOG" || rc=$?
[ "$rc" -ne 0 ] || fail "closed shutter after cooldown must still fail closed"
err_lines="$(wc -l < "$ERR_LOG" | tr -d '[:space:]')"
[ "$err_lines" = "2" ] \
  || fail "closed shutter must emit a 2nd log line after cooldown expires, got $err_lines"

# Main and sub share the closed-shutter cooldown even when MediaMTX starts both at once.
python3 - "$REPO_ROOT/packaging/quack-camera-demand" "$DEM" "$DISABLED_MISSING" "$STUB_CTL" <<'PY'
import fcntl
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier

helper, directory, disabled, systemctl = sys.argv[1:]
directory = Path(directory)
stamp = directory / "shutter-closed-logged-at"
env = dict(os.environ,
    QUACK_CAMERA_REF_DIR=str(directory / "refs"),
    QUACK_CAMERA_SHUTTER_FILE=str(directory / "shutter"),
    QUACK_CAMERA_ACTIVE_STREAMS_FILE=str(directory / "active-streams"),
    QUACK_CAMERA_DISABLED_FILE=disabled,
    QUACK_CAMERA_LEGACY_DISABLED_FILE=disabled,
    QUACK_CAMERA_SYSTEMCTL=systemctl,
    QUACK_CAMERA_DEMAND_ONCE="1",
)

def invoke(stream, ready):
    ready.wait(timeout=5)
    result = subprocess.run([helper, stream], env=env, capture_output=True, text=True, timeout=5)
    assert result.returncode == 1, result
    return result.stderr.count("privacy shutter is not confirmed open")

with ThreadPoolExecutor(max_workers=2) as executor:
    for _ in range(5):
        stamp.unlink(missing_ok=True)
        ready = Barrier(2)
        runs = [executor.submit(invoke, stream, ready) for stream in ("main", "sub")]
        logged = sum(run.result() for run in runs)
        assert logged == 1, f"simultaneous closed-shutter requests logged {logged} warnings"

with stamp.open("r+") as held_stamp:
    fcntl.flock(held_stamp, fcntl.LOCK_EX)
    result = subprocess.run(
        [helper, "main"],
        env=dict(env, QUACK_CAMERA_DEMAND_ONCE="0", QUACK_CAMERA_SHUTTER_BACKOFF_SECS="1"),
        capture_output=True, text=True, timeout=3,
    )
    assert result.returncode == 1, result
    assert not result.stderr, result.stderr
PY

# Scenario D: closed-shutter backoff sleeps cleanly (no tight-loop exit) and exits 0 immediately on SIGTERM
rm -f "$DEM/refs"/* "$STUB_STATE" "$DEM/shutter-closed-logged-at"
: > "$STUB_LOG"
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=0 \
QUACK_CAMERA_SHUTTER_BACKOFF_SECS=15 \
QUACK_CAMERA_SHUTTER_POLL_SECS=1 \
QUACK_CAMERA_SHUTTER_LOG_INTERVAL_SECS=60 \
QUACK_CAMERA_SHUTTER_LOG_STAMP_FILE="$DEM/refs" \
  "$REPO_ROOT/packaging/quack-camera-demand" main 2>/dev/null &
dem_pid=$!
sleep 0.3
kill -0 "$dem_pid" 2>/dev/null \
  || fail "closed-shutter demand exited instead of backing off with an unwritable stamp"
term_t0="$(python3 -c 'import time; print(time.monotonic())')"
kill -TERM "$dem_pid"
term_rc=0
wait "$dem_pid" || term_rc=$?
term_elapsed="$(python3 -c "import time; print(f'{time.monotonic() - float(${term_t0}):.3f}')")"
[ "$term_rc" -eq 0 ] || fail "closed-shutter demand must exit 0 cleanly on SIGTERM (got $term_rc)"
python3 - "$term_elapsed" <<'PY' || fail "closed-shutter demand took too long to handle SIGTERM (${term_elapsed}s >= 1.5s)"
import sys
sys.exit(0 if float(sys.argv[1]) < 1.5 else 1)
PY
[ ! -s "$STUB_LOG" ] || fail "closed-shutter backoff must not invoke systemctl, got: $(cat "$STUB_LOG")"

# Scenario E: shutter opens mid-backoff -> resumes streaming promptly without needing a restart
rm -f "$DEM/refs"/* "$STUB_STATE" "$DEM/shutter-closed-logged-at"
echo "closed" > "$DEM/shutter"
: > "$STUB_LOG"
QUACK_CAMERA_REF_DIR="$DEM/refs" \
QUACK_CAMERA_SHUTTER_FILE="$DEM/shutter" \
QUACK_CAMERA_ACTIVE_STREAMS_FILE="$DEM/active-streams" \
QUACK_CAMERA_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_LEGACY_DISABLED_FILE="$DISABLED_MISSING" \
QUACK_CAMERA_SYSTEMCTL="$STUB_CTL" \
QUACK_CAMERA_SKIP_PID_CHECK=1 \
QUACK_CAMERA_DEMAND_ONCE=0 \
QUACK_CAMERA_SHUTTER_BACKOFF_SECS=10 \
QUACK_CAMERA_SHUTTER_POLL_SECS=0.1 \
QUACK_CAMERA_SHUTTER_LOG_INTERVAL_SECS=60 \
  "$REPO_ROOT/packaging/quack-camera-demand" main 2>/dev/null &
dem_pid=$!
sleep 0.25
[ ! -f "$STUB_STATE" ] || fail "publisher started before shutter opened"
echo "open" > "$DEM/shutter"
resumed=0
for _tick in $(seq 1 25); do
  if [ -f "$STUB_STATE" ]; then
    resumed=1
    break
  fi
  sleep 0.1
done
[ "$resumed" = "1" ] || { kill -TERM "$dem_pid" 2>/dev/null || true; wait "$dem_pid" 2>/dev/null || true; fail "publisher did not resume promptly after shutter opened mid-backoff"; }
kill -TERM "$dem_pid"
wait "$dem_pid" || true
log_out="$(cat "$STUB_LOG")"
assert_contains "$log_out" "start quack-camera-publisher.service" "opening shutter mid-backoff must start publisher"
assert_contains "$log_out" "stop --no-block quack-camera-publisher.service" "SIGTERM after mid-backoff resume must stop publisher"

echo "PASS: quack-camera-demand privacy-shutter rate-limiting, backoff, SIGTERM & mid-backoff resume"

# Replay the public installer's camera service commands with a read-only systemctl stand-in.
installer_camera_commands=$(sed -n \
  '/^    run systemctl enable --now quack-camera-privacy-stop.path$/,/^    run systemctl enable --now quack-camera-gate.service mediamtx.service$/p' \
  "$REPO_ROOT/packaging/install.sh")
replay_camera_services() {
  printf '%s\n' "$installer_camera_commands" | /bin/sh -eu -c '
    active=$1
    run() {
      case "$*" in
        "systemctl try-restart mediamtx.service")
          if [ "$active" = yes ]; then printf "%s\n" restart; fi
          ;;
        "systemctl enable --now quack-camera-gate.service mediamtx.service")
          if [ "$active" = no ]; then printf "%s\n" start; active=yes; fi
          ;;
      esac
    }
    . /dev/stdin
  ' camera-service-fixture "$1"
}
[ "$(replay_camera_services yes)" = restart ] || fail "installer did not reload the running MediaMTX process once"
[ "$(replay_camera_services no)" = start ] || fail "installer did not start a fresh MediaMTX process once"

# ---- 4. Migration 0012 offline replay & idempotency ----------------------------
ROOT12="$TMP_DIR/root-0012"
mkdir -p "$ROOT12/etc/systemd/system" "$ROOT12/etc/quack" "$ROOT12/opt/quack"
cp "$REPO_ROOT/packaging/quack-web.service" "$ROOT12/etc/systemd/system/quack-web.service"
echo '#!/bin/sh' > "$ROOT12/opt/quack/quack-web"
chmod 0755 "$ROOT12/opt/quack/quack-web"
ln -s quack-web.service "$ROOT12/etc/systemd/system/home-companion-web.service"
cat > "$ROOT12/etc/quack/quack.toml" <<'EOF'
[web]
enabled = true
EOF

QUACK_TARGET_ROOT="$ROOT12" bash -euo pipefail "$REPO_ROOT/os/migrations/0012-ensure-quack-web-wants.sh"
WANTS12="$ROOT12/etc/systemd/system/quack.service.wants/quack-web.service"
[ -L "$WANTS12" ] || fail "0012 did not create quack.service.wants/quack-web.service symlink"
[ "$(readlink "$WANTS12")" = "/etc/systemd/system/quack-web.service" ] \
  || fail "0012 symlink target mismatch: $(readlink "$WANTS12")"

ino_wants12="$(file_inode "$WANTS12")"
QUACK_TARGET_ROOT="$ROOT12" bash -euo pipefail "$REPO_ROOT/os/migrations/0012-ensure-quack-web-wants.sh"
[ "$(file_inode "$WANTS12")" = "$ino_wants12" ] || fail "0012 rewrote wants symlink on 2nd run"

# Disabled web config must not create wants link when absent
ROOT12_OFF="$TMP_DIR/root-0012-off"
mkdir -p "$ROOT12_OFF/etc/systemd/system" "$ROOT12_OFF/etc/quack" "$ROOT12_OFF/opt/quack"
cp "$REPO_ROOT/packaging/quack-web.service" "$ROOT12_OFF/etc/systemd/system/quack-web.service"
echo '#!/bin/sh' > "$ROOT12_OFF/opt/quack/quack-web"
cat > "$ROOT12_OFF/etc/quack/quack.toml" <<'EOF'
[web]
enabled = false
EOF
QUACK_TARGET_ROOT="$ROOT12_OFF" bash -euo pipefail "$REPO_ROOT/os/migrations/0012-ensure-quack-web-wants.sh"
[ ! -e "$ROOT12_OFF/etc/systemd/system/quack.service.wants/quack-web.service" ] \
  || fail "0012 created wants symlink even though [web] enabled = false"

echo "PASS: migration 0012 offline replay + idempotency"
echo "ALL LANE E OFFLINE CAMERA & MIGRATION 0011 CHECKS PASSED"
