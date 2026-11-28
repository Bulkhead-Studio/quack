# Optional Remote HTTPS Access via Tailscale (`tailscale serve`)

Project Quack's Local Web Companion works **100% locally on your home Wi-Fi with zero cloud accounts, zero Tailscale dependency, and zero TLS certificate warnings**.

If you *already* use [Tailscale](https://tailscale.com/) and want **end-to-end HTTPS encryption** (both on your LAN and while away from home) without port-forwarding port `8080` or managing reverse-proxy certificates by hand, you can put `tailscale serve` in front of Quack's companion server in one command.

---

## Prerequisites

1. Tailscale installed and signed in on both your Quack Linux unit and your phone.
2. **MagicDNS** and **HTTPS Certificates** enabled in the Tailscale Admin Console (*DNS* tab).
3. Quack's Local Web Companion enabled (on by default at `[quack] companion_enabled = true`, port `8080`).

---

## Quick Setup (Option A — LAN + Tailscale HTTPS)

Run the optional helper script on your Quack unit:

```bash
sudo /opt/home-companion/quack-companion-tailscale.sh enable
```

Or run `tailscale serve` directly:

```bash
sudo tailscale serve --bg http://127.0.0.1:8080
sudo tailscale serve status
```

Tailscale immediately provisions an automatic Let's Encrypt certificate and exposes your Quack Companion privately inside your tailnet at:

```text
https://<unit-hostname>.<your-tailnet>.ts.net
```

Quack automatically recognizes loopback `tailscale serve` proxy headers (`X-Forwarded-Host: *.ts.net` and `X-Forwarded-Proto: https`), enforces strict same-origin CSRF validation, and automatically adds the `Secure` cookie flag to paired sessions.

---

## Tailscale-Only Mode (Option B — Zero Plain-HTTP LAN Exposure)

If you want to disable plain-HTTP LAN access completely and reach the companion **exclusively** over encrypted Tailscale HTTPS:

1. In `/etc/home-companion/home-companion.toml`, bind the companion strictly to loopback:
   ```toml
   [quack]
   companion_enabled = true
   companion_bind = "127.0.0.1:8080"
   ```
2. Restart `home-companion` (`sudo systemctl restart home-companion`).
3. Enable `tailscale serve` as above (`sudo tailscale serve --bg http://127.0.0.1:8080`).

Because `tailscale serve` proxies to `127.0.0.1:8080`, you do not need port `8080` opened in `nftables` in Tailscale-only mode.

---

## Connecting Your Phone

- **Browser / PWA (iOS Safari, Android Chrome, desktop):**
  1. Open `https://<unit-hostname>.<your-tailnet>.ts.net`.
  2. Tap **Pair with \<Unit Name\>**, confirm the 6-digit code, and tap **Approve** on the Quack display.
  3. Tap **Share → Add to Home Screen** for a full-screen app icon that works both at home and away.
- **Thin Native iOS Shell (`ios/QuackCompanion`):**
  1. On home Wi-Fi, tap your unit in **Nearby Displays** (discovered automatically via Bonjour).
  2. Tap **Add Remote / Tailscale Unit** (or set the remote fallback URL) to `https://<unit-hostname>.<your-tailnet>.ts.net`.
  3. The app uses fast local Bonjour at home and automatically falls back to Tailscale HTTPS when you are away.

---

## Verifying or Disabling

```bash
# Check active Tailscale Serve routes
sudo /opt/home-companion/quack-companion-tailscale.sh status
# (or: sudo tailscale serve status)

# Turn off Tailscale HTTPS exposure (local LAN companion stays unaffected)
sudo /opt/home-companion/quack-companion-tailscale.sh disable
# (or: sudo tailscale serve --https=443 off)
```

---

## Security Rules

- **Never use `tailscale funnel`** for Quack — Funnel exposes a service to the public internet. Always use **`tailscale serve`** (private to your tailnet only).
- **Never port-forward TCP `8080`** on your home router.
- If you share a tailnet with people outside your household, scope access to TCP `443` on your Quack node using Tailscale ACLs.
- Quack's pairing requirement (`HttpOnly; SameSite=Strict; Secure` session cookies, SHA-256 hashed tokens, 39-tool safe allowlist, zero Home Assistant lock/alarm access) stays enforced behind Tailscale as defense in depth.
