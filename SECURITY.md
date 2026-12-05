<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Security Policy (`SECURITY.md`)

## Threat Model & Enforcement

Project Quack's security controls are enforced directly in code, systemd unit files, and CI invariants rather than prose checklists:

- **SSRF, TLS, auth & secret isolation:** [`crates/quack-agent/src/security.rs`](crates/quack-agent/src/security.rs), [`crates/quack-agent/src/companion.rs`](crates/quack-agent/src/companion.rs), [`crates/quack-agent/src/backup.rs`](crates/quack-agent/src/backup.rs).
- **OS & service confinement:** [`packaging/`](packaging/) systemd units, [`packaging/install.sh`](packaging/install.sh), [`packaging/quack-companion-tailscale.sh`](packaging/quack-companion-tailscale.sh) (private Tailscale Serve only; never public Funnel).
- **LAN HTTP & router perimeter:** Phone Companion HTTP (`:8080`) is strictly for trusted private LANs; never port-forward `:8080` on a router and use Tailscale Serve for remote tailnet access.
- **Automated CI gates:** [`tools/check-invariants.py`](tools/check-invariants.py) (`--self-test` negative controls), [`tools/check-private.sh`](tools/check-private.sh), and [`tools/check-spdx.sh`](tools/check-spdx.sh).

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for suspected security vulnerabilities.

- Use **GitHub Private Vulnerability Reporting** (Security tab → *Report a vulnerability*) or contact the maintainer privately.
- Include reproduction steps, affected file paths, and impact assessment.
- We aim to acknowledge reports within 72 hours and ship a verified fix with regression tests before public disclosure.
