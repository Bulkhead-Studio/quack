---
name: quack-integrations
description: >-
  Workflows, safety boundaries, and source pointers for Project Quack
  integrations: multi-source cameras and Camera Plugin Protocol v1, optional
  Tailscale Serve HTTPS, encrypted Home Assistant backups, HA Focus sync, and
  the thin iOS companion bridge.
---

# Project Quack Integrations

**Thesis:** Keep external integrations declarative, multi-source, and protocol-first in private TOML with `${ENV_VAR}` secrets—zero vendor SDK lock-in in core crates. **Read the linked source files for exact structs, JSON schemas, field names, and byte caps** rather than duplicating them here.

## 1. Multi-Source Cameras & Camera Plugin Protocol v1

- **Authoritative code:** `crates/quack-agent/src/cameras_providers.rs` (`CameraProvider`, `CameraAggregator`, HTTP plugin protocol `/v1/cameras`, `/v1/cameras/{id}/stream`, `/v1/cameras/{id}/snapshot`), `crates/quack-agent/src/cameras.rs`, and `crates/home-companion/src/config.rs` (`[quack.cameras]` / `[[quack.cameras.sources]]`).
- **Direction & invariants:**
  - Isolate failure domains per source; deduplicate across providers (override → canonical key → name) and prefer sub-streams on multi-up grids to protect 2 GB RAM decode budgets.
  - Read plugin credentials from `${ENV_VAR}` at request time; never expand `${...}` inside remote plugin responses, pin auth headers strictly to the configured origin, and redact secrets from logs, `Debug`, Slint, and MCP.
- **Verify:**
  ```sh
  quackctl cameras sources --config /etc/home-companion/home-companion.toml
  quackctl cameras list --config /etc/home-companion/home-companion.toml
  cargo test -p quack-agent cameras
  ```

## 2. Optional Remote HTTPS via Tailscale (`tailscale serve`)

- **Authoritative script & code:** [`packaging/quack-companion-tailscale.sh`](../../../packaging/quack-companion-tailscale.sh) and `crates/quack-agent/src/companion.rs`.
- **Workflow:** Enable MagicDNS + HTTPS Certificates in Tailscale Admin Console, then run:
  ```sh
  sudo /opt/home-companion/quack-companion-tailscale.sh enable   # or status / disable
  ```
  For Tailscale-only exposure (zero plain-HTTP LAN port), bind `companion_bind = "127.0.0.1:8080"` and proxy via `tailscale serve --bg http://127.0.0.1:8080`.
- **Non-negotiable guardrails:** Never use `tailscale funnel` (public internet) and never router-port-forward Companion HTTP. Keep loopback `X-Forwarded-Host` validation and `HttpOnly; SameSite=Strict; Secure` cookie enforcement intact.

## 3. Encrypted Backups (`.quack-backup`) & HA Pull Automation

- **Authoritative code:** `crates/quack-agent/src/backup.rs` and `crates/quack-agent/src/companion.rs` (`GET /api/backup/latest`, `ETag` / `If-None-Match` `304`).
- **Direction & guardrails:** Encrypt client-side on-device; keep the emergency recovery key strictly `0600` on-device / user-exported (never sent to HA or embedded in archives); scope pull tokens strictly read-only to `/api/backup/latest`; use `ETag` polling to avoid eMMC wear.
- **Verify & restore:**
  ```sh
  quackctl backup restore --archive /path/to/quack.quack-backup --recovery-key-file /path/to/backup-recovery.key
  cargo test -p quack-agent backup
  ```

## 4. Home Assistant Focus Sync & Thin iOS Shell

- **HA Focus sync:** Inspect `[quack.focus]` parsing in `crates/home-companion/src/config.rs` and `crates/quack-agent/src/home_ha.rs` for exact entity/state mapping keys.
- **Thin iOS shell (`ios/QuackCompanion/`):** Keeps UI strictly in the device-served PWA while bridging native Bonjour, PhotoKit, EventKit, and Keychain via `window.QuackNative` (authoritative bridge code: `ios/QuackCompanion/QuackCompanion/`). Regenerate Xcode project with `xcodegen generate` inside `ios/QuackCompanion/`.
