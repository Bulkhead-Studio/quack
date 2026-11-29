---
name: quack-setup
description: >-
  Install, configure, validate, and pair Project Quack on a Linux touchscreen
  appliance or desktop simulator using declarative private TOML, 0600 secrets,
  optional Home Assistant, and Phone Companion QR pairing.
---

# Set Up Project Quack (User & Integrator Skill)

Use this skill when onboarding a new household or developer machine to **Project Quack** without hardcoding secrets or protocol clutter.

## 1. Choose Your Target

- **Desktop / Docker simulator (no hardware needed):** Test UI, voice, and `0 dB` E2E locally on Linux/macOS.
- **Linux ARM64 touchscreen appliance (Reference Board #1: Lenovo ThinkSmart View on Debian 13 ARM64):** Build a release bundle and install onto the device.

## 2. Clone & Verify Locally

```sh
git clone https://github.com/Guydada/quack.git
cd quack

# Interactive desktop window (uses host mic/speaker)
cargo run -p home-companion -- --simulator

# Headless 0 dB screenshot check
cargo run -p home-companion -- --renderer headless --state home --exit-after 3 --screenshot /tmp/quack-home.png

# Full 0 dB Docker simulator E2E suite (landscape + portrait)
./tools/quack-sim.sh e2e --out /tmp/quack-sim-e2e
```

## 3. Create Private Secrets (`0600`) & Config TOML

Keep household settings strictly outside Git in `/etc/home-companion/home-companion.toml` (or `~/.config/home-companion/home-companion.toml` for simulator runs) and API credentials in a `0600` env file:

```sh
umask 077
sudo install -d -m 0750 /etc/home-companion
cat <<'EOF' | sudo tee /etc/home-companion/quack-secrets.env >/dev/null
GEMINI_API_KEY=replace-with-your-key
EOF
sudo chmod 0600 /etc/home-companion/quack-secrets.env
```

Minimal standalone config (add optional `[home_assistant]`, `[[quack.cameras.sources]]`, `[[quack.system2.sources]]`, or `[quack.focus]` as needed — see [quack-integrations](../quack-integrations/SKILL.md)):

```toml
version = 1

[quack]
enabled = true
api_key_env = "GEMINI_API_KEY"
companion_enabled = true
companion_bind = "0.0.0.0:8080"
companion_name = "Kitchen"

[quack.locale]
ui_language = "en"
spoken_languages = ["en", "he", "ru"]
follow_spoken_language = true

# Optional: omit for standalone appliance mode
# [home_assistant]
# url = "http://ha.example:8123"
```

Always validate config before starting or restarting the service:

```sh
cargo run -p home-companion -- check-config --config /etc/home-companion/home-companion.toml
```

## 4. Build & Package for ARM64 Appliances

```sh
cargo build --release --target aarch64-unknown-linux-gnu \
  -p home-companion --no-default-features --features fbdev,gpu

# Assemble release tarball (includes packaging/INSTALL.md, systemd units, nftables)
./tools/release/build-bundle.sh 0.3.1
```

Follow [`packaging/INSTALL.md`](../../../packaging/INSTALL.md) to deploy onto the device, or see [quack-os-board](../quack-os-board/SKILL.md) for QuackOS overlays and migrations.

## 5. Pair Phone Companion & Verify Safety

1. Open **Settings → Phone Companion** on the touchscreen to display the pairing QR code.
2. Scan from a phone on the same Wi-Fi (or open `http://<device-ip>:8080`), confirm the 6-digit code, and tap **Approve** on the display.
3. For optional remote HTTPS, enable `tailscale serve` (never `tailscale funnel` or router port-forwarding on `8080` — see [quack-integrations](../quack-integrations/SKILL.md)).
4. Confirm security invariants from [`SECURITY.md`](../../../SECURITY.md): loopback-only MCP (`127.0.0.1:8765`), `0600` secrets, and `Gate::Never` active for locks/alarms/doors/cameras.
