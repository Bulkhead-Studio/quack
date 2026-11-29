#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
#
# Optional opt-in helper to expose Quack's Local Web Companion over private
# Tailscale HTTPS (`tailscale serve`). Project Quack never requires Tailscale
# and never enables public `tailscale funnel`.
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: quack-companion-tailscale.sh <enable|status|disable> [--port PORT]

Commands:
  enable    Expose http://127.0.0.1:<port> privately to your tailnet via HTTPS
  status    Show current `tailscale serve status`
  disable   Remove the HTTPS port 443 `tailscale serve` route

Options:
  --port PORT   Local Quack Companion port (default: 8080)
EOF
}

if [[ $# -lt 1 ]]; then
    usage >&2
    exit 2
fi

cmd=$1
shift

port=8080
while (( $# > 0 )); do
    case "$1" in
        --port)
            if [[ $# -lt 2 ]]; then
                echo "error: --port requires a value" >&2
                exit 2
            fi
            port=$2
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if ! [[ "$port" =~ ^[0-9]+$ ]] || (( port < 1 || port > 65535 )); then
    echo "error: invalid port '$port'" >&2
    exit 2
fi

if ! command -v tailscale >/dev/null 2>&1; then
    echo "error: tailscale CLI not installed (Tailscale is optional; see .agents/skills/quack-integrations/SKILL.md)" >&2
    exit 1
fi

case "$cmd" in
    enable)
        if ! tailscale status >/dev/null 2>&1; then
            echo "error: tailscale is not running or not logged in; run 'sudo tailscale up' first" >&2
            exit 1
        fi
        tailscale serve --bg "http://127.0.0.1:${port}"
        dns=$(tailscale status --json 2>/dev/null \
            | sed -n 's/.*"DNSName":[[:space:]]*"\([^"]*\)".*/\1/p' \
            | head -n 1 \
            | sed 's/\.$//')
        echo "Quack Companion is now served privately over Tailscale HTTPS (port 443 -> 127.0.0.1:${port})."
        if [[ -n "$dns" ]]; then
            echo "Companion URL: https://${dns}"
        fi
        echo "Note: tailscale funnel is NOT enabled (tailnet-private only)."
        ;;
    status)
        tailscale serve status
        ;;
    disable)
        tailscale serve --https=443 off
        echo "Disabled Tailscale HTTPS route for Quack Companion."
        ;;
    *)
        echo "error: unknown command '$cmd'" >&2
        usage >&2
        exit 2
        ;;
esac
