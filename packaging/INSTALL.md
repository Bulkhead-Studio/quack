<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Andrea Mattera -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Installing Project Quack (`quack`)

Target hardware: a Linux ARM64 touchscreen appliance running Debian 13 with `mesa-freedreno` (Reference Board #1: Lenovo ThinkSmart View on [thinksmart-view-debian](https://github.com/m0s4ik/thinksmart-view-debian)). Optional AirPlay (`UxPlay`), WPE WebKit Canvas, and Bluetooth proxy (`btproxy`) are detected automatically when installed.

## 1. Build & Transfer a Release Bundle

```sh
./packaging/wake-pack/build-whisper-wake-pack.sh out/whisper-wake
WHISPER_WAKE_PACK=out/whisper-wake ./tools/release/build-bundle.sh <version>
scp out/release/quack-<version>-arm64.tar.gz root@<device>:/var/tmp/
ssh root@<device>
cd /var/tmp && tar xzf quack-<version>-arm64.tar.gz && cd quack-<version>-arm64
./install.sh
```

`install.sh` installs required Debian packages without replacing `mesa-freedreno`, deploys binaries under `/opt/quack` and the verified WhisperWake v2 pack under `/usr/share/quack/wakewords/whisper-wake`, installs hardened systemd units and default-drop `nftables` rules, syncs `v3.0` stock Sound Packs (`quackctl packs sync-stock`), and writes `/etc/quack/quack.toml` if absent (`./install.sh --help` lists all flags; `--dry-run` previews changes).

## 2. Secrets, Validation & Pairing

1. Place API keys and optional integration credentials in an `0600` env file referenced by `${ENV_VAR}` placeholders in `/etc/quack/quack.toml` (never commit secrets or raw tokens).
2. Validate configuration before starting:
   ```sh
   /opt/quack/quack check-config --config /etc/quack/quack.toml
   ```
3. Pair a phone over the local LAN via the touchscreen's **Settings → Phone Companion** QR code (`http://<device>:8080`, or optional private Tailscale Serve HTTPS via `packaging/quack-companion-tailscale.sh` — never public Funnel).

## 3. Upgrade, Remove & Logs

- **Upgrade:** Unpack a newer release bundle and re-run `./install.sh` (existing configuration and state are preserved and services restart).
- **Remove:** `./install.sh --uninstall` (keeps config/state) or `./install.sh --uninstall --purge` (removes all files).
- **Logs & board overlays:** `journalctl -u quack -f`. QuackOS board profiles, overlay assembly, and idempotent migrations live in `os/boards/`, `os/migrations/`, and `os/build-quackos.sh`.

License: `LICENSE` (`GPL-3.0-or-later`).
