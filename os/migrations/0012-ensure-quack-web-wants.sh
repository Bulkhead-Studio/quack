# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Convergent migration ensuring /etc/systemd/system/quack.service.wants/quack-web.service
# exists whenever quack-web is installed and [web] enabled = true. Previously, an existing
# home-companion-web.service Alias symlink caused `systemctl is-enabled` / `systemctl enable`
# to treat quack-web.service as already enabled without creating WantedBy=quack.service.

TARGET_ROOT=""
if [ "${EUID:-$(id -u)}" -ne 0 ] && [ -n "${QUACK_TARGET_ROOT:-}" ]; then
    TARGET_ROOT="$QUACK_TARGET_ROOT"
else
    unset QUACK_TARGET_ROOT || true
fi

UNITS_DIR="${TARGET_ROOT}/etc/systemd/system"
UNIT_FILE="${UNITS_DIR}/quack-web.service"
WANTS_DIR="${UNITS_DIR}/quack.service.wants"
WANTS_LINK="${WANTS_DIR}/quack-web.service"
CFG_FILE="${TARGET_ROOT}/etc/quack/quack.toml"
WEB_BIN="${TARGET_ROOT}/opt/quack/quack-web"
QUACK_BIN="${TARGET_ROOT}/opt/quack/quack"

if [ ! -f "$UNIT_FILE" ] || ! grep -Eq '^[[:space:]]*WantedBy=quack\.service([[:space:]]|$)' "$UNIT_FILE"; then
    exit 0
fi
if [ ! -e "$WEB_BIN" ]; then
    exit 0
fi

web_should_run=0
if [ -z "$TARGET_ROOT" ] && [ -x "$QUACK_BIN" ] && [ -f "$CFG_FILE" ]; then
    if "$QUACK_BIN" web-url --config "$CFG_FILE" >/dev/null 2>&1; then
        web_should_run=1
    fi
elif [ -f "$CFG_FILE" ] && command -v python3 >/dev/null 2>&1; then
    if python3 - "$CFG_FILE" <<'PY'
import sys
try:
    import tomllib
except ImportError:
    sys.exit(2)
with open(sys.argv[1], "rb") as f:
    data = tomllib.load(f)
web = data.get("web") or {}
sys.exit(0 if web.get("enabled") is True else 1)
PY
    then
        web_should_run=1
    elif [ $? -eq 2 ] && awk '
        /^[[:space:]]*\[web\][[:space:]]*(#.*)?$/ { in_web=1; next }
        /^[[:space:]]*\[/ { in_web=0 }
        in_web && /^[[:space:]]*enabled[[:space:]]*=[[:space:]]*true([[:space:]]*(#.*)?$)/ { found=1 }
        END { exit(found ? 0 : 1) }
    ' "$CFG_FILE"; then
        web_should_run=1
    fi
elif [ -f "$CFG_FILE" ]; then
    if awk '
        /^[[:space:]]*\[web\][[:space:]]*(#.*)?$/ { in_web=1; next }
        /^[[:space:]]*\[/ { in_web=0 }
        in_web && /^[[:space:]]*enabled[[:space:]]*=[[:space:]]*true([[:space:]]*(#.*)?$)/ { found=1 }
        END { exit(found ? 0 : 1) }
    ' "$CFG_FILE"; then
        web_should_run=1
    fi
fi

if [ "$web_should_run" -ne 1 ]; then
    exit 0
fi

SYSTEMD_CHANGED=0
EXPECTED_TARGET="/etc/systemd/system/quack-web.service"
CURRENT_TARGET=""
if [ -L "$WANTS_LINK" ]; then
    CURRENT_TARGET="$(readlink "$WANTS_LINK" 2>/dev/null || true)"
fi

if [ "$CURRENT_TARGET" != "$EXPECTED_TARGET" ] || { [ -e "$WANTS_LINK" ] && [ ! -L "$WANTS_LINK" ]; }; then
    mkdir -p "$WANTS_DIR"
    ln -sf "$EXPECTED_TARGET" "$WANTS_LINK"
    SYSTEMD_CHANGED=1
fi

if [ -z "$TARGET_ROOT" ] && [ "$SYSTEMD_CHANGED" -eq 1 ] \
    && [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload >/dev/null 2>&1 || true
    if systemctl -q is-active quack.service 2>/dev/null; then
        systemctl start --no-block quack-web.service >/dev/null 2>&1 || true
    fi
fi
