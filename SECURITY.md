# Security Policy & Architecture

Project Quack / Home Companion is an **always-on in-home Linux appliance** with a live microphone,
front-facing camera, AI voice and agentic tool execution, smart-home control, Bluetooth radio, and
external API credentials. Security and household privacy are **first-class architectural
requirements**, not optional add-ons.

---

## 1. Threat Model

Project Quack is designed to operate on a private residential LAN (never exposed directly to the
public internet) while defending against realistic in-home and software threats:

1. **Untrusted AI / Voice / Metadata Input (Prompt Injection):**
   Spoken utterances (including children and guests), Home Assistant entity names, calendar summaries,
   lyrics, and third-party media metadata can attempt to trigger unsafe smart-home actions, exfiltrate
   secrets, or invoke administrative tools.
2. **Untrusted LAN Neighbors & Browser-Based Attacks:**
   Other devices on the Wi-Fi network or a malicious web page open on a family laptop/phone can
   attempt DNS rebinding, cross-origin CSRF against loopback/LAN HTTP endpoints, or SSRF pivots.
3. **Compromised Plugins, Media Sources & Archives:**
   Third-party HTTP camera/photo/music plugins, remote media CDNs, or untrusted pack archives may
   return crafted URLs (targeting `127.0.0.1`, IPv4/IPv6 link-local or cloud-metadata addresses, or
   `${ENV_VAR}` placeholders), malicious redirects, path traversal (`../`, escaping symlinks), or
   image decompression bombs intended to OOM a 2 GB RAM device.
4. **Local Privilege Escalation & Hardware Sensor Privacy:**
   If a network-facing or media-parsing service (`home-companion`, `mediamtx`, `home-companion-web`)
   is compromised, OS sandboxing and least-privilege boundaries must block escalation to `root` and
   prevent bypassing the physical camera lens shutter (`SW_CAMERA_LENS_COVER`).
5. **Credential & Household Privacy Exposure:**
   Cloud API keys, Home Assistant OAuth tokens, RTSP credentials, family voice transcripts, and
   private household configs must never leak into logs, tool errors, `Debug` output, world-readable
   files, or public repositories.

---

## 2. Defense-in-Depth Architecture

### Layer 1 — Network & Host Perimeter
- **Default-drop `nftables`:** Inbound traffic is dropped by default; only explicitly required LAN
  services are opened via `/etc/nftables.d/*.nft` scoped to `$LAN_V4`/`$LAN_V6`.
- **Loopback-first control surfaces (`quack-agent` HTTP MCP, `brain` MCP):**
  - Default bind is `127.0.0.1:8765`.
  - Non-loopback `quack.mcp_bind` **fails closed** at config validation and runtime unless
    `quack.mcp_allow_ips` or `quack.mcp_bearer_token_env` (constant-time `Authorization: Bearer`)
    is explicitly configured.
  - DNS rebinding & CSRF protection: loopback listeners reject any `Host` outside
    `localhost`/`127.0.0.1`/`[::1]` (`403`) and reject **all** requests carrying an `Origin` header
    (`403`).
  - Resource bounds: strict HTTP header byte/line caps (`16 KiB` / `64` lines → `431`), body size
    cap (`1 MiB` → `413`), read/write I/O timeouts (`15 s`), and bounded concurrency (`Semaphore`,
    `503`).
- **Key-only SSH:** Provisioning disables password login (`PasswordAuthentication no`,
  `KbdInteractiveAuthentication no`, `PermitRootLogin prohibit-password`) and deployment scripts
  pin `StrictHostKeyChecking=yes` with `ssh-ed25519` known-hosts files.
- **Local Web Companion (`0.0.0.0:8080`, LAN-scoped in `packaging/home-companion.nft`):**
  - Designed for **trusted private residential LANs** over plain `HTTP` by default (zero cloud,
    custom-CA, or Tailscale dependency for standalone OSS installs; isolate untrusted guest Wi-Fi
    to a guest SSID/VLAN and never port-forward TCP `8080`).
  - Fail-closed `/api/*` auth: unauthenticated LAN callers can reach only static PWA assets,
    minimal `GET /api/info` (no secrets, entity IDs, or IPs), and pairing endpoints; every other
    endpoint requires a physically paired session (`HttpOnly; SameSite=Strict` cookie or Bearer
    token, 256-bit OS CSPRNG, stored strictly as SHA-256 hashes in `0600` `companion-sessions.json`,
    constant-time verified, 5-failure/60 s pairing lockout).
  - Enforces DNS-rebinding `Host` allowlist (`403`), same-host `Origin` CSRF validation (`403`),
    strict CSP / `X-Frame-Options: DENY` / `nosniff`, bounded headers/bodies/uploads/concurrency,
    an explicit safe tool allowlist (`ALLOWED_COMPANION_TOOLS` in `crates/quack-agent/src/companion.rs`)
    under `CallerPrincipal::TouchUi` (zero HA actuator/lock/alarm or maintainer tool access), EXIF-stripped
    bomb-checked photo uploads, and redacted `0600` AI credential storage.
  - Optional end-to-end HTTPS (LAN or remote) via private Tailscale Serve (`tailscale serve`,
    loopback-only `X-Forwarded-Host: *.ts.net` + automatic `Secure` cookie flag) — see
    [.agents/skills/quack-integrations/SKILL.md](.agents/skills/quack-integrations/SKILL.md).

### Layer 2 — OS Sandboxing, Least Privilege & Fail-Closed Hardware Privacy
- **Systemd sandboxing across all services:**
  `home-companion`, `home-companion-brain`, `home-companion-web`, `btproxy`, `mediamtx`,
  `quack-camera-gate`, and `quack-camera-publisher` enforce `NoNewPrivileges=yes`,
  `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, `ProtectKernelModules=yes`,
  `ProtectKernelLogs=yes`, `ProtectControlGroups=yes`, `LockPersonality=yes`, `RestrictSUIDSGID=yes`,
  `RestrictNamespaces=yes`, `SystemCallArchitectures=native`, and minimal `RestrictAddressFamilies`.
  `home-companion.service` sets `UMask=0077`.
- **Zero root writes in unprivileged directories:**
  `packaging/home-companion-update.sh` stages all root work in `0700 root:root`
  `/var/lib/home-companion-update` (`mktemp -d`), unpacks archives with `--no-same-owner`, and
  drops privileges via `runuser -u home-companion` before reading requests or writing status/logs
  inside `/var/lib/home-companion/update` (zero root writes or `chown` in unprivileged dirs).
- **Fail-closed camera privacy gates:**
  On hardware where the physical shutter (`SW_CAMERA_LENS_COVER`) does not cut sensor power
  electrically, `quack-camera-gate`, `quack-camera-demand`, `quack-camera-publisher`, and systemd
  `ExecCondition`/`ConditionPathExists` all **fail closed** unless `/run/quack-camera/shutter`
  explicitly reads `open` AND `/var/lib/home-companion/camera-disabled` is absent.

### Layer 3 — Deterministic Rust Agentic Guardrails
- **Caller Principal Separation (`crates/quack-agent/src/policy.rs`):**
  Every tool call runs under a typed `CallerPrincipal` (`FamilyVoice`, `TouchUi`, `MaintainerCli`,
  `ExternalMcp`, `FamilyPeer`). Restrictions are enforced deterministically in `QuackPolicyPlugin::before_tool_call`
  — never solely by hiding tools in `list_tools()`:
  - Maintainer-only tools (`agent.turn`, `device.diagnostics`, `device.snapshot`) are denied for
    non-maintainers.
  - Administrative screensaver source tools (`screensaver.add_album`, `screensaver.remove_album`,
    `screensaver.set_albums`, `screensaver.sync_now`) are denied for `FamilyVoice`.
- **Smart-Home Safety Gates (`Gate::Never` & `Gate::Confirm`):**
  - Security-sensitive domains (`lock.*`, `alarm_control_panel.*`, `security.*`, `camera.*`, plus
    door/gate/garage keywords) are unconditionally blocked (`Gate::Never`), with live metadata
    fallback on cache miss.
  - Risky actuators (`cover.*`, `valve.*`) require explicit user confirmation (`Gate::Confirm`).
    Model-supplied `"confirmed"` fields are stripped deterministically before every `FamilyVoice`
    tool invocation (`quack_bridge.rs` and `voice.rs`).
- **Family-Safe & Prompt-Injection Controls:**
  - `check_family_safe` gates media/character creation before external API calls or disk writes.
  - `sanitize_text` / `sanitize_json` strip Unicode control/BiDi/tag injection characters and bound
    field lengths across HA entities, calendar feeds, lyrics, and memory.
- **Constrained QA Loopback Tools (`--features qa`):**
  QA tools are disabled in non-QA builds, restricted to loopback `application/json` requests with no
  `Origin` header, enforce triple-locked `0 dB` silence via `qa.lease`, and restrict file output
  paths (`qa.screenshot`, `qa.record`, `qa.audio_tap save_wav`) strictly to `/tmp`,
  `$XDG_RUNTIME_DIR`, or `<state_dir>` (rejecting `..` and escaping symlinks).

### Layer 4 — Outbound SSRF, Secret & Privacy Boundaries
- **No remote `${ENV_VAR}` expansion:**
  `expand_url_secrets()` is restricted strictly to trusted local TOML configuration. Remote HTTP
  plugins (`cameras_providers::HttpPluginProvider`, `screensaver::HttpPluginPhotoProvider`) use
  literal URL parsers and reject `${` placeholders.
- **Origin-pinned credentials & strict redirects:**
  Outbound plugin `Authorization`/`Bearer` headers are attached **only** when the target URL matches
  the exact configured provider origin `(scheme, host, port)`. Untrusted providers use
  `redirect::Policy::none()` or a bounded validating redirect policy (max 3 hops) that rejects
  loopback, IPv4/IPv6 link-local (`fe80::/10`) and cloud-metadata addresses, unspecified (`0.0.0.0`,
  `::`), multicast, and non-HTTPS external fetches.
- **Credentials, OAuth & Privacy Hygiene:**
  - Secrets live only in `${ENV_VAR}` / `0600` files created under `umask 077` (zero pre-`chmod`
    window).
  - OAuth `state` and bearer tokens use OS CSPRNG (`/dev/urandom`) and constant-time comparison;
    WebSocket handshakes verify `Upgrade` and `Sec-WebSocket-Accept`.
  - API keys and `?key=` query strings are redacted from `Debug`, logs, errors, traces, and tool
    responses.
  - Verbatim spoken family transcripts are excluded from `INFO` logs, raw audio recording defaults
    to `false`, and cached screen-saver photos strip EXIF/GPS/IPTC metadata and purge immediately
    upon album revocation.

### Layer 5 — 2 GB RAM Parser Safety & Supply-Chain Hygiene
- **Image decompression-bomb protection:**
  Every image decode path (`screensaver`, `sounds_pipeline`, `character_pipeline`, `quack_bridge`,
  `ui/screen`) inspects headers via `ImageReader::into_dimensions()` (`<= 12000 px`, `<= 64 MP`)
  before allocating pixel buffers.
- **Canonical path containment & subprocess hygiene:**
  Pack manifests and staging verifiers reject absolute paths, `..`, and escaping symlinks via
  `canonicalize()`. Subprocess helpers use argv arrays (no shell interpolation) and reject control
  characters (`\r`, `\n`, `\0`) in headers and URLs.
- **Supply-chain verification:**
  Release builds use `cargo --locked`; third-party binaries (`btproxy`, `mediamtx`, release bundle
  `SHA256SUMS`) verify pinned SHA-256 digests; `tools/check-private.sh` and `tools/check-spdx.sh`
  gate commits and bundles against leaked keys, private IPs, and household data.

---

## 3. Contributor & Agent Security Checklist

Every PR or change introducing a listener, fetcher, plugin, tool, privileged helper, or parser must:

1. Preserve all Layer 1–5 invariants above (no `danger_accept_invalid_certs`, no `let _ =` swallowing
   errors on security/UI paths, no unpinned auth headers, no unguarded `image::load_from_memory`).
2. Add targeted security regression unit tests (SSRF, principal denial, path traversal, redaction,
   CRLF/control-char rejection, header/size/dimension bounds).
3. Pass all release gates before merging or deploying to hardware:
   ```sh
   ./tools/check-spdx.sh
   ./tools/check-private.sh
   ./tools/verify-release.sh --full
   ./tools/quack-sim.sh e2e
   ```

---

## 4. Reporting a Vulnerability

Please **do not** open a public GitHub issue for suspected security vulnerabilities.

- Use **GitHub Private Vulnerability Reporting** (Security tab → *Report a vulnerability*) if enabled
  on the repository, or contact the repository maintainer directly via private channel.
- Include reproduction steps, affected component/file paths, and impact assessment.
- We aim to acknowledge reports within 72 hours and ship a verified fix with regression tests before
  public disclosure.
