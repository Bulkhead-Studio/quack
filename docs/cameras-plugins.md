# Multi-Source Cameras & Open Plugin Contract

Project Quack's native **Cameras** app follows a **declarative, abstract, pluggable provider architecture**: households can run multiple camera sources simultaneously (direct RTSP/ONVIF, Home Assistant, `go2rtc`, and external `http_plugin` bridges such as Scrypted, Frigate, or UniFi Protect) merged into one calm, room-grouped 1/2/3/4-up monitoring wall with `MixBus` Solo/Hold-to-Mix audio and zero vendor lock-in in core.

## 1. Declarative Configuration (`[quack.cameras]`)

Configure camera sources in your private `/etc/home-companion/home-companion.toml`. All credentials must stay in `/etc/home-companion/quack-secrets.env` (`chmod 600`) and be referenced strictly through `${ENV_VAR}` placeholders or Home Assistant's existing QR OAuth link.

```toml
[quack.cameras]
constant_monitor = true
refresh_interval_seconds = 120
auto_merge_by_name = true
show_source_badges = false
auto_discover_home_assistant = true

# 1. Direct RTSP / ONVIF / MediaMTX / built-in local device camera
[[quack.cameras.sources]]
id = "direct"
type = "rtsp"
priority = 100

[[quack.cameras.sources.cameras]]
id = "local_cam"
name = "Kitchen"
room = "Kitchen"
source = "local_device"
main_url = "rtsp://127.0.0.1:8554/main"
sub_url = "rtsp://127.0.0.1:8554/sub"
has_audio = false

[[quack.cameras.sources.cameras]]
id = "backyard"
name = "Backyard"
room = "Yard"
aliases = ["garden", "patio"]
main_url = "rtsp://viewer:${BACKYARD_CAM_PASS}@192.0.2.21:554/stream1"
sub_url = "rtsp://viewer:${BACKYARD_CAM_PASS}@192.0.2.21:554/stream2"
snapshot_url = "http://192.0.2.21/snap.jpg"
rtsp_transport = "tcp"

# 2. Home Assistant cameras (reuses existing QR OAuth / token_file — zero second API key)
[[quack.cameras.sources]]
id = "ha"
type = "home_assistant"
enabled = true
priority = 50
exclude = ["camera.*_map", "camera.*_radar"]
prefer_stream = "rtsp_then_hls"   # "rtsp_then_hls" | "hls" | "snapshot_only"

# 3. Standalone go2rtc auto-discovery
[[quack.cameras.sources]]
id = "go2rtc"
type = "go2rtc"
priority = 80
base_url = "http://hub.example:1984"
rtsp_port = 8554

# 4. External HTTP Plugin (Scrypted bridge, Frigate, UniFi Protect, custom NVR)
[[quack.cameras.sources]]
id = "nvr_bridge"
type = "http_plugin"
priority = 75
label = "NVR"
base_url = "http://nvr.example:9080"
auth_header_env = "QUACK_CAM_PLUGIN_TOKEN"

# Optional deterministic merge & friendly-name overrides
[quack.cameras.overrides.entrance]
name = "Entrance"
room = "Entrance"
aliases = ["front door", "doorbell"]
merge_external_ids = ["camera.entrance_doorbell", "nvr_bridge:42"]
always_on = true
```

> Legacy Phase 1 `[[quack.cameras]]` arrays and `[quack.go2rtc]` tables remain 100% supported and are automatically lifted into the multi-source aggregator.

## 2. Multi-Source Aggregation & Deduplication

`CameraAggregator` queries all enabled providers concurrently inside isolated failure domains (one offline source retains stale entries for up to 3 refreshes without affecting healthy sources) and merges them using 3-tier deduplication:

1. **Tier 1 (Explicit override):** `[quack.cameras.overrides.<id>].merge_external_ids` matches `external_id` or `<provider_id>:<external_id>`.
2. **Tier 2 (Strong key):** Identical `canonical_hint` (HA `entity_id`, hardware ID, or credential-stripped `scheme://host:port/path`).
3. **Tier 3 (Soft name match):** When `auto_merge_by_name = true` and `distinct = false`, identical normalized camera names across *different* providers (and matching rooms when both declare one) merge automatically.

When sources merge:
- **Primary stream** picks the highest-priority playable stream (e.g., direct/Rebroadcast H.264 RTSP over HA HLS).
- **Grid sub-stream preference:** In 3/4-up layouts, if the primary source only offers a main stream while a merged peer offers a sub-stream, the sub-stream peer is preferred to preserve 2 GB arm64 decode memory.
- **Fallback chain:** Lower-priority sources stay attached for automatic stream and snapshot fallback (for example, RTSP primary with Home Assistant `/api/camera_proxy` snapshot fallback).
- **Metadata enrichment:** Room names (such as Home Assistant Areas), aliases, and battery/always-on flags are merged cleanly.

## 3. Quack Camera Plugin Protocol v1 (`type = "http_plugin"`)

Any third-party NVR or camera bridge (**Scrypted**, **Frigate**, **UniFi Protect**, **Shinobi**, or a lightweight custom script) can integrate with Quack without modifying Quack's core binary by implementing three small endpoints:

### `GET /v1/cameras` (max 2 MiB JSON)
Returns the provider's camera list:
```json
{
  "cameras": [
    {
      "id": "entrance",
      "name": "Entrance",
      "room": "Entrance",
      "aliases": ["front door", "doorbell"],
      "canonical_hint": "camera.entrance_doorbell",
      "has_main_stream": true,
      "has_sub_stream": true,
      "has_snapshot": true,
      "rtsp_transport": "tcp",
      "has_audio": true,
      "always_on": true
    }
  ]
}
```
Static `main_url`, `sub_url`, and `snapshot_url` fields are optional; when omitted, Quack calls the dynamic stream and snapshot endpoints on demand.

### `POST /v1/cameras/{id}/stream`
Request body: `{"quality": "main"}` or `{"quality": "sub"}`.
Response body:
```json
{
  "transport": "rtsp",
  "url": "rtsp://nvr.example:8554/entrance_sub",
  "rtsp_transport": "tcp",
  "expires_in_seconds": 300
}
```
`transport` may be `"rtsp"` (preferred for hardware H.264 DMA-BUF and lowest latency) or `"hls"` (`http://` / `https://` playlist URL).

### `GET /v1/cameras/{id}/snapshot` (max 8 MiB)
Returns JPEG, PNG, or WebP image bytes for live-wall fallback and Camera Picker thumbnails.

### Authentication
If `auth_header_env` is configured, Quack reads the secret from that environment variable at request time and sends `Authorization: Bearer <secret>` (or a custom header/scheme via `auth_scheme`). Secrets are never serialized into `Debug`, logs, Slint models, or MCP responses.

## 4. Reference Recipes (Zero Vendor Lock-In)

### Scrypted & HomeKit-Only Entrance Cameras (HKSV-Preserving)
1. **Zero-code path (recommended baseline):** Pair a HomeKit-only entrance camera (e.g., Aqara) into Scrypted's **HomeKit Controller** plugin, enable Scrypted's **Rebroadcast** plugin for local H.264 RTSP (main + sub) + snapshots, and re-bridge back to Apple Home via Scrypted's HomeKit plugin so HomeKit Secure Video continues working. Point Quack at the RTSP stream via `type = "rtsp"` or `type = "go2rtc"`.
2. **Dynamic plugin path:** Expose the three `/v1/cameras*` endpoints from a thin Scrypted webhook/sidecar and register it under `type = "http_plugin"` with `auth_header_env = "SCRYPTED_QUACK_TOKEN"`.
3. **Combined with Home Assistant:** If the same entrance camera is also visible in HA, `CameraAggregator` merges them into one `"Entrance"` tile—playing Scrypted's low-latency RTSP stream, inheriting HA's room/area name, and keeping HA `/api/camera_proxy` as snapshot fallback.

### Frigate / UniFi Protect
- **Zero-code:** Point `type = "go2rtc"` at Frigate's built-in `go2rtc` endpoint (`http://nvr.example:1984`) or list Protect RTSPS streams under `type = "rtsp"` with `${PROTECT_CAM_TOKEN}`.
- **Dynamic:** Wrap Frigate/Protect behind a tiny HTTP adapter speaking `/v1/cameras*` and register `type = "http_plugin"`.

## 5. Verification & Household Presets (`quackctl cameras`)

```sh
quackctl cameras sources --config /etc/home-companion/home-companion.toml
quackctl cameras list --config /etc/home-companion/home-companion.toml
quackctl cameras test entrance --config /etc/home-companion/home-companion.toml
quackctl cameras presets save "Nursery + Entrance" --slots nursery,entrance --layout 2 --audio nursery
quackctl cameras presets list
```

Pinned views persist in `<state_dir>/cameras.db` and work identically across the counter touchscreen Picker drawer, Voice (`cameras.open` / `cameras.save_preset` / `cameras.delete_preset`), MCP, and `quackctl`.
