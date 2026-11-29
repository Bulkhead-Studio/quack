<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Installing Project Quack (`home-companion`)

Target hardware: a Linux ARM64 touchscreen appliance running Debian 13 with `mesa-freedreno` (Reference Board #1: Lenovo ThinkSmart View on [thinksmart-view-debian](https://github.com/m0s4ik/thinksmart-view-debian)). Optional AirPlay (`UxPlay`), WPE WebKit Canvas, and Bluetooth proxy (`btproxy`) are detected automatically when installed.

## 1. Build & Transfer a Release Bundle

```sh
./tools/release/build-bundle.sh
scp out/home-companion-<version>-arm64.tar.gz root@<device>:/tmp/
ssh root@<device>
cd /tmp && tar xzf home-companion-<version>-arm64.tar.gz && cd home-companion-<version>-arm64
./install.sh
```

`install.sh` installs required Debian packages without replacing `mesa-freedreno`, deploys binaries under `/opt/home-companion`, installs hardened systemd units and default-drop `nftables` rules, and writes `/etc/home-companion/home-companion.toml` if absent (`./install.sh --help` lists all flags; `--dry-run` previews changes).

## 2. Secrets, Validation & Pairing

1. Place API keys and optional integration credentials in an `0600` env file referenced by `${ENV_VAR}` placeholders in `/etc/home-companion/home-companion.toml` (never commit secrets or raw tokens).
2. Validate configuration before starting:
   ```sh
   /opt/home-companion/home-companion check-config --config /etc/home-companion/home-companion.toml
   ```
3. Pair a phone over the local LAN via the touchscreen's **Settings → Phone Companion** QR code (`http://<device>:8080`, or optional private Tailscale Serve HTTPS per [`.agents/skills/quack-integrations/SKILL.md`](../.agents/skills/quack-integrations/SKILL.md)).

## 3. Upgrade, Remove & Logs

- **Upgrade:** Unpack a newer release bundle and re-run `./install.sh` (existing configuration and state are preserved and services restart).
- **Remove:** `./install.sh --uninstall` (keeps config/state) or `./install.sh --uninstall --purge` (removes all files).
- **Logs & board overlays:** `journalctl -u home-companion -f`. For QuackOS board profiles and idempotent migrations (`os/boards/`, `os/migrations/`), see [`.agents/skills/quack-os-board/SKILL.md`](../.agents/skills/quack-os-board/SKILL.md).

License: [`LICENSE`](../LICENSE) (`GPL-3.0-or-later`).
