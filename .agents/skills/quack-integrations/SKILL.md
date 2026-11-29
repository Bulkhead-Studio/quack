---
name: quack-integrations
description: >-
  Configure and verify Project Quack integrations: multi-source cameras and
  Camera Plugin Protocol v1, optional Tailscale Serve HTTPS, encrypted Home
  Assistant backups, HA Focus entity sync, and the thin iOS companion bridge.
---

# Project Quack Integrations

Use this skill when configuring, debugging, or extending Quack's external integrations while preserving the local-first, zero-vendor-lock-in boundary.

## 1. Multi-Source Cameras & Plugin Protocol v1

All camera configuration lives in private `/etc/home-companion/home-companion.toml`; secrets stay in `0600` `/etc/home-companion/quack-secrets.env` referenced via `${ENV_VAR}` placeholders (or HA's existing QR OAuth `token_file`).

### Declarative Config (`[quack.cameras]`)

- Top-level keys: `constant_monitor`, `refresh_interval_seconds`, `auto_merge_by_name`, `show_source_badges`, `auto_discover_home_assistant`.
- Provider sources (`[[quack.cameras.sources]]`) support 4 `type` values (plus legacy `[[quack.cameras]]` and `[quack.go2rtc]`, which are lifted automatically):
  - `rtsp`: direct RTSP/ONVIF/MediaMTX or `source = "local_device"` via nested `[[quack.cameras.sources.cameras]]` (`id`, `name`, `room`, `aliases`, `main_url`, `sub_url`, `snapshot_url`, `rtsp_transport = "tcp"`, `has_audio`).
  - `home_assistant`: reuses QR OAuth (`exclude = ["camera.*_map", ...]`, `prefer_stream = "rtsp_then_hls" | "hls" | "snapshot_only"`).
  - `go2rtc`: standalone `go2rtc` auto-discovery (`base_url = "http://hub.example:1984"`, `rtsp_port = 8554`).
  - `http_plugin`: external NVR/bridge (`label`, `base_url`, `auth_header_env`, optional `auth_scheme`).
- Deterministic merge & naming overrides: `[quack.cameras.overrides.<id>]` (`name`, `room`, `aliases`, `merge_external_ids`, `always_on`).

### Aggregation, Deduplication & Sub-Stream Preference

`CameraAggregator` polls enabled sources concurrently in isolated failure domains (an offline source retains stale entries for up to 3 refreshes without affecting healthy peers) and deduplicates in 3 tiers:

1. **Tier 1 (Explicit override):** `merge_external_ids` matches `external_id` or `<provider_id>:<external_id>`.
2. **Tier 2 (Strong key):** Identical `canonical_hint` (HA `entity_id`, hardware ID, or credential-stripped `scheme://host:port/path`).
3. **Tier 3 (Soft name match):** When `auto_merge_by_name = true` and `distinct = false`, identical normalized names across *different* providers (and matching rooms when both declare one).

Merge rules:
- **Primary stream:** Highest-priority playable stream wins (e.g., direct/Rebroadcast H.264 RTSP over HA HLS).
- **3/4-up grid sub-stream preference:** If the primary source only offers a main stream while a merged peer offers a sub-stream, the sub-stream peer is selected in 3/4-up grids to protect the 2 GB ARM64 decode budget.
- **Fallback chain & enrichment:** Lower-priority sources remain attached for stream/snapshot fallback (e.g., HA `/api/camera_proxy`), and rooms/aliases/`always_on` metadata merge cleanly.

### Quack Camera Plugin Protocol v1 (`type = "http_plugin"`)

1. `GET /v1/cameras` (max **2 MiB** JSON): returns `{"cameras": [{id, name, room, aliases, canonical_hint, has_main_stream, has_sub_stream, has_snapshot, rtsp_transport, has_audio, always_on}]}` (static `main_url`, `sub_url`, `snapshot_url` optional; omitted triggers dynamic endpoints).
2. `POST /v1/cameras/{id}/stream`: request `{"quality": "main" | "sub"}`; response `{"transport": "rtsp" | "hls", "url": "...", "rtsp_transport": "tcp", "expires_in_seconds": 300}`.
3. `GET /v1/cameras/{id}/snapshot` (max **8 MiB**): returns JPEG, PNG, or WebP bytes.
4. **Auth:** `auth_header_env` reads the secret at request time and sends `Authorization: Bearer <secret>` (or custom `auth_scheme`). Secrets are never serialized into `Debug`, logs, Slint models, or MCP responses.

### Reference Recipes & `quackctl cameras`

- **Scrypted (HKSV-preserving):** Pair HomeKit-only camera into Scrypted HomeKit Controller + Rebroadcast (local H.264 RTSP main/sub + snapshots) and re-bridge to Apple Home; connect Quack via `rtsp`, `go2rtc`, or a thin `http_plugin` sidecar.
- **Frigate / UniFi Protect:** Point `go2rtc` at `http://nvr.example:1984`, list Protect RTSPS streams under `rtsp` with `${PROTECT_CAM_TOKEN}`, or wrap in `http_plugin`.

```sh
quackctl cameras sources --config /etc/home-companion/home-companion.toml
quackctl cameras list --config /etc/home-companion/home-companion.toml
quackctl cameras test entrance --config /etc/home-companion/home-companion.toml
quackctl cameras presets save "Nursery + Entrance" --slots nursery,entrance --layout 2 --audio nursery
quackctl cameras presets list
```

Pinned views persist in `<state_dir>/cameras.db` across touchscreen Picker, Voice (`cameras.open`, `cameras.save_preset`, `cameras.delete_preset`), MCP, and `quackctl`.

## 2. Optional Remote HTTPS via Tailscale (`tailscale serve`)

Local Web Companion works on LAN Wi-Fi with zero Tailscale dependency (`[quack] companion_enabled = true`, port `8080`). For remote HTTPS, enable **MagicDNS** and **HTTPS Certificates** in Tailscale Admin Console (*DNS* tab), then run:

- **Option A (LAN + Tailscale HTTPS):**
  ```sh
  sudo /opt/home-companion/quack-companion-tailscale.sh enable
  # equivalent: sudo tailscale serve --bg http://127.0.0.1:8080
  ```
- **Option B (Tailscale-only, zero plain-HTTP LAN exposure):**
  Set `companion_bind = "127.0.0.1:8080"` in `/etc/home-companion/home-companion.toml`, restart `home-companion`, then enable `tailscale serve --bg http://127.0.0.1:8080` (port `8080` does not need to be opened in `nftables`).

Verify or disable via `quack-companion-tailscale.sh status` / `disable` (`sudo tailscale serve --https=443 off`). See [packaging/quack-companion-tailscale.sh](../../../packaging/quack-companion-tailscale.sh).

### Proxy, Cookie & Security Invariants

- Quack recognizes loopback proxy headers (`X-Forwarded-Host: *.ts.net`, `X-Forwarded-Proto: https`), enforces strict same-origin CSRF validation, and automatically adds the `Secure` flag to paired `HttpOnly; SameSite=Strict; Secure` session cookies (SHA-256 hashed tokens, 39-tool safe allowlist, zero lock/alarm access).
- **Never** use `tailscale funnel` (public internet exposure) and **never** port-forward TCP `8080` on the home router. Scope TCP `443` via Tailscale ACLs if sharing the tailnet.

## 3. Automated Encrypted HA Backups (`.quack-backup`)

Backups are encrypted client-side on-device using **`AES-256-GCM` + `HKDF-SHA256`**:

- **Emergency Recovery Key:** Stored `0600` in `<state_dir>/backup-recovery.key` (never sent to HA or embedded in `.quack-backup`). Export via Companion **Accounts → Backup & Restore → Show / Save Emergency Kit**.
- **Scoped Read-Only Pull Token:** Accepted **only** on `GET /api/backup/latest` (supports `?include_packs=false` to exclude downloadable packs). Regenerating in Companion immediately invalidates the old token.
- **Zero-Churn Caching:** HA sends `If-None-Match` with the saved `ETag`; unchanged state returns `304 Not Modified` (0 bytes written, zero eMMC wear).

Minimal Home Assistant `/config/secrets.yaml`, `shell_command`, and nightly automation (`03:15:00`):

```yaml
# /config/secrets.yaml
quack_backup_url: "http://192.0.2.10:8080/api/backup/latest"
quack_backup_token: "PASTE_YOUR_PULL_TOKEN_HERE"
```

```yaml
# /config/configuration.yaml
shell_command:
  pull_quack_backup: >-
    sh -c '
    mkdir -p /config/quack_backups &&
    ETAG_FILE=/config/quack_backups/quack.etag &&
    OLD_ETAG=$(cat "$ETAG_FILE" 2>/dev/null || true) &&
    HDR_FILE=/config/quack_backups/.headers.tmp &&
    OUT_TMP=/config/quack_backups/.quack-backup.tmp &&
    CODE=$(curl -fsS -D "$HDR_FILE" -o "$OUT_TMP" -w "%{http_code}"
    -H "Authorization: Bearer {{ token }}"
    ${OLD_ETAG:+-H "If-None-Match: $OLD_ETAG"}
    "{{ url }}" || echo "000") &&
    if [ "$CODE" = "200" ]; then
      mv "$OUT_TMP" /config/quack_backups/quack-latest.quack-backup &&
      grep -i "^etag:" "$HDR_FILE" | sed -E "s/^[^:]+:[[:space:]]*//; s/\r$//" > "$ETAG_FILE";
    elif [ "$CODE" = "304" ]; then
      rm -f "$OUT_TMP";
    else
      rm -f "$OUT_TMP"; exit 1;
    fi &&
    rm -f "$HDR_FILE"
    '
```

```yaml
# /config/automations.yaml
alias: Quack Nightly Encrypted Backup
mode: single
triggers:
  - trigger: time
    at: "03:15:00"
actions:
  - action: shell_command.pull_quack_backup
    data:
      url: !secret quack_backup_url
      token: !secret quack_backup_token
```

Restore via Companion PWA (**Accounts → Backup & Restore → Restore from Backup**) or CLI:

```sh
quackctl backup restore \
  --archive /path/to/quack-latest.quack-backup \
  --recovery-key-file /path/to/quack-recovery-key.txt
```

## 4. Home Assistant Focus Sync (`[quack.focus]`)

The Control Tray Focus tile cycles `Off → Sleep → Do Not Disturb → Off`. Do Not Disturb quiets chimes and announcements while keeping the daytime clock and brightness; Sleep also dims the clock, stops its motion, and puts the character to sleep (alarms and timers still ring).

```toml
[quack.focus]
ha_entity = "input_select.example_focus"   # empty disables sync
# Optional overrides for default state mappings:
sleep_states = ["sleep", "night", "bedtime", "on"]
dnd_states = ["do_not_disturb", "do not disturb", "dnd", "personal", "work"]
off_states = ["off", "none", "normal", "day"]
```

Quack polls `ha_entity` during its existing HA refresh cycle; an observed state change applies the matching mode. Local touch or voice changes persist until the entity reports a different state.

## 5. Thin Native iOS Shell (`ios/QuackCompanion`)

- **Requirements:** Xcode 15.0+ (iOS 17.0 SDK, Swift 5.9+), zero third-party Swift packages; regenerate project via:
  ```sh
  cd ios/QuackCompanion && xcodegen generate && open QuackCompanion.xcodeproj
  ```
- **Capabilities:** Bonjour (`_quack._tcp`) discovery grouped into **My Home** and **Linked Homes**, optional Tailscale HTTPS fallback URL, Keychain Bearer token (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`), `ImageIO` downscaling (`<= 1600 px`, JPEG `0.85`), EventKit sync (`[now - 1d .. now + 366d]`, cap `400` events, `share_with_linked: false` default for normal events / `true` for birthdays & anniversaries), `BGProcessingTask` (`org.projectquack.companion.photosync`, `org.projectquack.companion.calendarsync`), and `ASWebAuthenticationSession` (`quack://` callback scheme).

### `window.QuackNative` JavaScript Bridge

Injected at document start in `CompanionWebView`:
- `isNative` (`true`)
- `getNativeInfo()` → `{ platform: "ios", unitName, unitId, homeGroup, linkedAlbums, calendarSyncEnabled, syncedCalendarIds, capabilities: { photos, calendars, oauth } }`
- `pickPhotos(albumLabel)` → opens `PHPickerViewController`, downscales, uploads to `POST /api/photos/upload`
- `pickPhotoAlbum()` → links a `PHAssetCollection` and runs incremental sync
- `syncLinkedAlbums()` → incremental sync across linked albums; dispatches `quack-photo-sync-progress` events
- `listCalendars()` → requests EventKit full access; returns `{ calendars: [{ id, title, sourceTitle, isBirthdays }] }`
- `syncCalendarEvents(options?)` → pushes to `POST /api/events/sync`, enables background refresh, returns `{ ok, syncedCount, birthdayCount, calendarCount }`
- `startOAuth(authorizeUrl, callbackScheme)` → `ASWebAuthenticationSession` → `{ code, state, callbackUrl }`
- `switchUnit()` → returns to native unit picker
- `storeBearerToken(token)` → saves Bearer token in iOS Keychain

### Companion HTTP Endpoints Used by iOS

- `POST /api/pair/claim` (`X-Quack-Client: ios-native`)
- `GET /api/photos/synced?album=<slug>` (`Authorization: Bearer <token>`)
- `POST /api/photos/upload` (`Content-Type: image/jpeg`, `X-Quack-Album`, `X-Quack-Album-Label`, `X-Quack-Asset-Id`, `X-Quack-Taken-At`, optional `X-Quack-City`, `X-Quack-Country`)
- `DELETE /api/photos/upload?album=<slug>&asset_id=<id>`
- `POST /api/events/sync` (`Authorization: Bearer <token>`, `X-Quack-Client: ios-native`, JSON `{ source_label, events }`)
