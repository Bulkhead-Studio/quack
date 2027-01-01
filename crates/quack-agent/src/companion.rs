// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Embedded Local Web Companion HTTP/1.1 Server & PWA (`crates/quack-agent`).
//!
//! Serves a self-contained Quiet Hardware obsidian-and-ivory PWA on the local network with:
//! - Fail-closed authentication (`Cookie: quack_companion` `HttpOnly; SameSite=Strict` or
//!   `Authorization: Bearer <token>`), storing only SHA-256 hashes of 256-bit `/dev/urandom`
//!   tokens in `0600` `<state_dir>/companion-sessions.json`.
//! - Two zero-cloud pairing flows: single-use 128-bit QR claim (`300 s` TTL) and
//!   6-digit tap-to-approve request (`120 s` TTL), with per-peer rate limiting (`5` failures / `60 s`).
//! - Strict DNS-rebinding (`Host`), cross-origin CSRF (`Origin`), header/body bounds, I/O timeouts,
//!   and concurrency semaphore (`24`).
//! - Explicit `CallerPrincipal::TouchUi` tool allowlist (`POST /api/tool`).
//! - Companion photo upload & delta sync (`/api/photos/*`) with header-only decompression-bomb
//!   checks, EXIF/GPS stripping, canonical path containment, and instant revocation sync.
//! - Redacted AI provider key & OAuth PKCE onboarding (`/api/auth/*`).

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Local;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, broadcast, oneshot};

use crate::backup::{
    self, BackupOptions, BackupStatus, ExportedBackup, MAX_BACKUP_ARCHIVE_BYTES,
    RecoveryKeyReveal, RestoreSummary, RotateRecoveryKeyError,
};
use crate::family_link::{
    AcceptInviteRequest, AuthenticatedPeer, CompanionEventInput, FamilyEventInput, HaFlockRevision,
    HaFlockUpdate, LinkScope, PeerCapabilitiesPatch, PeerSyncReport,
};
use crate::home_ha::{
    HA_AUTH_FILE, HA_DISABLED_FILE, HaOAuthError, HttpHomeAssistantAdapter, StoredHaAuth,
    exchange_ha_oauth_code, load_stored_ha_auth, lock_ha_auth_file, refresh_ha_oauth_token,
    refresh_ha_oauth_token_sync, revoke_ha_oauth_token, verify_ha_token,
};
use crate::mobile_priority::{PeerWakeBid, WAKE_BID_WINDOW_MS};
use crate::music::{
    AccountLinkChallenge, AuthMethod, MusicAccount, MusicProviderKind, OAuthRefreshConfig,
    build_spotify_pkce_url, generate_pkce_verifier, pkce_s256_challenge,
};
use crate::policy::{CallerPrincipal, sanitize_text};
use crate::screensaver::{
    DEFAULT_MAX_LONG_EDGE, FOCAL_SOURCE_MANUAL, FOCAL_SOURCE_SALIENCY,
    FOCAL_SOURCE_VISION_ATTENTION, FOCAL_SOURCE_VISION_DEFAULT, FOCAL_SOURCE_VISION_FACE,
    LocalPhotoMeta, PhotoFocalUpdate, QR_LINK_MAX_BODY_BYTES, QR_LINK_PATH, handle_qr_link,
    is_client_authoritative_focal_source, local_folder_photo_guid, parse_focal_header,
    process_and_strip_photo, sanitize_coarse_location, sanitize_focal_coord, sanitize_focal_source,
};
use crate::state::{
    FocusMode, LocaleConfig, MAX_SPOKEN_LANGUAGES, normalize_lang_list, normalize_lang_tag,
    suggested_region_language,
};
use crate::tools::QuackRuntime;
use crate::voice::ensure_rustls_crypto_provider;

pub const MDNS_TLD: &str = "local";

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_JSON_BODY: usize = 256 * 1024;
const MAX_UPLOAD_BODY: usize = 10 * 1024 * 1024;
const MAX_BACKUP_RESTORE_BODY: usize = 64 * 1024 * 1024;
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const UPLOAD_IO_TIMEOUT: Duration = Duration::from_secs(30);
const BACKUP_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_CONNS: usize = 24;
const MAX_SSE_CONNS: usize = 6;
const SSE_KEEPALIVE: Duration = Duration::from_secs(20);

const QR_PAIR_TTL_SECS: u64 = 300;
const TAP_PAIR_TTL_SECS: u64 = 120;
const OAUTH_STATE_TTL_SECS: u64 = 300;
const HA_OAUTH_STATE_TTL_SECS: u64 = 600;
const HA_TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
const SESSION_MAX_AGE_SECS: u64 = 2_592_000; // 30 days
const MAX_PAIR_FAILURES_PER_WINDOW: usize = 5;
const MAX_TAP_REQUESTS_PER_WINDOW: usize = 3;
const PAIR_RATE_WINDOW_SECS: u64 = 60;
const MAX_API_KEY_BYTES: usize = 4096;
const MAX_OAUTH_PENDING: usize = 16;

const INDEX_HTML: &str = include_str!("companion_web/index.html");
const APP_CSS: &str = include_str!("companion_web/app.css");
const APP_JS: &str = include_str!("companion_web/app.js");
const MANIFEST_JSON: &str = include_str!("companion_web/manifest.json");
const ICON_SVG: &str = include_str!("companion_web/icon.svg");
const FAVICON_ICO: &[u8] = include_bytes!("companion_web/favicon.ico");
const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("companion_web/apple-touch-icon.png");
const ICON_192_PNG: &[u8] = include_bytes!("companion_web/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("companion_web/icon-512.png");

const CSP_HTML: &str = "default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'";

const ALLOWED_COMPANION_TOOLS: &[&str] = &[
    "device.status",
    "settings.get",
    "settings.patch",
    "settings.undo",
    "focus.get",
    "focus.set",
    "display.orientation_get",
    "sounds.search",
    "sounds.play",
    "sounds.pin",
    "sounds.close",
    "screensaver.status",
    "screensaver.start",
    "screensaver.stop",
    "screensaver.next",
    "screensaver.prev",
    "screensaver.pause",
    "screensaver.set_albums",
    "screensaver.add_album",
    "screensaver.remove_album",
    "screensaver.sync_now",
    "screensaver.restore_hidden",
    "screensaver.hide_person",
    "screensaver.unhide_person",
    "timer.list",
    "timer.set",
    "timer.cancel",
    "timer.pause",
    "timer.resume",
    "timer.add_secs",
    "alarm.list",
    "alarm.set",
    "alarm.toggle",
    "alarm.cancel",
    "cameras.list",
    "cameras.save_preset",
    "cameras.delete_preset",
    "music.providers",
    "music.status",
    "music.search",
    "music.play",
    "music.control",
    "music.lyrics",
    "music.set_default",
    "music.account_link",
    "music.account_switch",
    "music.account_unlink",
    "music.speaker_pref",
    "music.sleep_timer",
    "music.transfer",
    "wake.list",
    "wake.set_enabled",
    "wake.set_active",
    "wake.set_phrases",
    "wake.set_sensitivity",
    "family.events_list",
    "family.event_add",
    "family.event_remove",
    "family.notes_list",
    "family.note_dismiss",
    "family.note_send",
    "link.list",
    "link.create_invite",
    "link.join",
    "link.update",
    "link.sync",
    "link.unlink",
    "link.set_shared_albums",
    "weather.get",
    "weather.show",
    "weather.set_location",
    "events.recent",
];

const OWNER_ONLY_COMPANION_TOOLS: &[&str] = &[
    "music.set_default",
    "music.account_link",
    "music.account_switch",
    "music.account_unlink",
    "music.speaker_pref",
    "wake.set_active",
    "wake.set_phrases",
    "link.create_invite",
    "link.join",
    "link.update",
    "link.unlink",
    "link.set_shared_albums",
];

mod sounds;

fn is_owner_only_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/sounds/requests")
            | ("POST", "/api/sounds/requests/decision" | "/api/sounds/publish")
            | ("GET", "/api/backup/status")
            | ("POST", "/api/backup/recovery-key")
            | ("POST", "/api/backup/pull-token")
            | ("POST", "/api/backup/restore")
            | ("GET", "/api/auth/status")
            | ("POST", "/api/auth/provider")
            | ("POST", "/api/auth/oauth/start")
            | ("POST", "/api/auth/oauth/exchange")
            | ("POST", "/api/auth/codex/device/start")
            | ("POST", "/api/auth/codex/device/poll")
            | ("POST", "/api/auth/xai/device/start")
            | ("POST", "/api/auth/xai/device/poll")
            | ("POST", "/api/auth/voice-provider")
            | ("GET", "/api/ai/config")
            | ("POST", "/api/ai/local-server")
            | ("POST", "/api/ai/voice")
            | ("POST", "/api/ai/system2")
            | ("POST", "/api/ai/probe")
            | ("GET", "/api/logs")
            | ("GET", "/api/usage")
            | ("POST", "/api/usage/budget")
            | ("GET", "/api/ha/status")
            | ("POST", "/api/ha/oauth/start")
            | ("POST", "/api/ha/connect")
            | ("POST", "/api/ha/disconnect")
            | ("POST", "/api/music/link/start")
            | ("POST", "/api/music/link/finish")
            | ("POST", "/api/link/invite")
            | ("POST", "/api/link/join")
            | ("POST", "/api/link/update")
            | ("DELETE", "/api/link/peer")
            | ("POST", "/api/link/shared-albums")
            | ("POST", "/api/pair/devices/role")
            | ("GET", "/api/youtube/policy")
            | ("POST", "/api/youtube/policy")
            | ("POST", "/api/music/pinned")
            | ("DELETE", "/api/music/pinned")
    )
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Configuration for the embedded Local Web Companion HTTP server.
#[derive(Debug, Clone)]
pub struct CompanionConfig {
    pub bind_addr: String,     // e.g. "0.0.0.0:8080" or "127.0.0.1:0"
    pub friendly_name: String, // e.g. "Kitchen" or "Quack"
    pub mdns_hostname: String, // e.g. "quack" (WITHOUT trailing mDNS TLD!)
    pub state_dir: PathBuf,
    pub ui_dirty: Option<Arc<AtomicBool>>,
}

/// Active tap-to-approve pairing request awaiting user confirmation on the unit screen.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPairRequest {
    pub request_id: String,
    pub device_name: String,
    pub verification_code: String, // 6-digit formatted e.g. "482 917"
    pub expires_at: u64,
}

/// Authorization tier for a paired Local Web Companion device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Household administrator: first paired device (or explicitly promoted by an existing Owner).
    /// Required for backups/recovery keys, AI provider keys/OAuth, Family Link admin mutations,
    /// device role changes, and revoking other devices.
    #[default]
    Owner,
    /// Household member: subsequent devices paired while at least one Owner exists.
    /// Retains full day-to-day control (clock, focus, timers, photos, family events/notes,
    /// personal voice memory, self-unpair) without access to backups, secrets, or other devices.
    Member,
}

/// Redacted summary of a paired companion device/session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDeviceSummary {
    pub id: String,
    pub device_name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub display_label: String,
    pub client_kind: String, // "web" | "ios"
    #[serde(default)]
    pub role: DeviceRole,
    pub paired_at: u64,
    pub last_seen_at: u64,
}

/// UI snapshot for the unit Settings/Companion card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionUiSnapshot {
    pub running: bool,
    pub bind_port: u16,
    pub friendly_url: String,
    pub qr_pair_url: Option<String>,
    pub pair_expires_at: Option<u64>,
    pub paired_count: usize,
    pub paired_devices: Vec<PairedDeviceSummary>,
    pub pending_request: Option<PendingPairRequest>,
}

#[derive(Debug, Clone)]
struct AuthenticatedDevice {
    id: String,
    device_name: String,
    role: DeviceRole,
    voice_owner: String,
}

fn voice_owner_principal(token_sha256: &str) -> String {
    sha256_hex(format!("voice-owner-v1:{token_sha256}").as_bytes())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSessionRecord {
    id: String,
    token_sha256: String,
    device_name: String,
    #[serde(default)]
    display_name: Option<String>,
    client_kind: String,
    #[serde(default)]
    role: DeviceRole,
    paired_at: u64,
    last_seen_at: u64,
}

impl StoredSessionRecord {
    fn summary(&self) -> PairedDeviceSummary {
        PairedDeviceSummary {
            id: self.id.clone(),
            device_name: self.device_name.clone(),
            display_name: self.display_name.clone(),
            display_label: self.display_name.as_ref().unwrap_or(&self.device_name).clone(),
            client_kind: self.client_kind.clone(),
            role: self.role,
            paired_at: self.paired_at,
            last_seen_at: self.last_seen_at,
        }
    }
}

fn printable_name(raw: &str, limit: usize) -> Option<String> {
    if raw.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        return None;
    }
    let name = sanitize_text(raw.trim(), limit).trim().to_owned();
    (1..=limit).contains(&name.chars().count()).then_some(name)
}

fn pairing_display_name(payload: &Value) -> Result<Option<String>, HttpResponse> {
    match payload.get("display_name") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_str().and_then(|s| printable_name(s, 40)).map(Some)
            .ok_or_else(|| HttpResponse::json("400 Bad Request", json!({"error": "invalid display name"}))),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedSessions {
    sessions: Vec<StoredSessionRecord>,
}

#[derive(Debug, Clone)]
struct QrPairingState {
    code: String,
    url: String,
    expires_at: u64,
}

#[derive(Debug, Clone)]
struct PendingTapInternal {
    request_id: String,
    display_name: Option<String>,
    device_name: String,
    client_kind: String,
    languages: Vec<String>,
    time_zone: String,
    verification_code: String,
    poll_token: String,
    requester_ip: IpAddr,
    expires_at: u64,
    approved: bool,
    denied: bool,
}

#[derive(Debug, Clone)]
struct OAuthPendingEntry {
    provider: String,
    state: String,
    code_verifier: String,
    redirect_uri: String,
    expires_at: u64,
}

#[derive(Debug, Clone)]
struct HaOAuthPendingEntry {
    state: String,
    hass_url: String,
    client_id: String,
    app_redirect_uri: String,
    owner_id: String,
    disconnect_epoch: u64,
    expires_at: u64,
}

const SPOTIFY_IOS_REDIRECT: &str = "quack-spotify://oauth/callback";

struct MusicOAuthPendingEntry {
    id: String,
    owner_id: String,
    provider_id: String,
    kind: MusicProviderKind,
    config: OAuthRefreshConfig,
    expires_at: u64,
    flow: MusicOAuthFlow,
}

enum MusicOAuthFlow {
    Spotify { verifier: String },
    YouTube { device_code: String, next_poll: u64, interval: u64 },
}

use crate::ai_auth_store::{PersistedAiAuth, StoredAuthCredential};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompanionPhotoManifestEntry {
    asset_id: String,
    filename: String,
    sha256: String,
    uploaded_at: u64,
    // Derived from sidecars at read time. Do not cache stale captions on disk.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    location_label: Option<String>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    city: Option<String>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_y: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_source: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct CompanionPhotoManifest {
    album_id: String,
    slug: String,
    assets: Vec<CompanionPhotoManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirectEndpoint {
    kind: String, // "lan" | "tailnet"
    url: String,
}

#[derive(Debug, Default)]
struct CachedEndpointProbe {
    tailnet_https_url: Option<String>,
    observed_tailnet_https_url: Option<String>,
    last_probed: Option<Instant>,
    probing: bool,
}

#[derive(Clone, Serialize)]
struct CompanionLiveEvent {
    revision: u64,
    volume: u8,
    muted: bool,
    brightness: u8,
    focus_mode: String,
    updated_at_unix: u64,
}

impl CompanionLiveEvent {
    fn frame(&self) -> String {
        format!("event: settings\ndata: {}\n\n", json!(self))
    }
}

struct CompanionState {
    streams: Semaphore,
    stream_started: tokio::sync::Notify,
    events: broadcast::Sender<CompanionLiveEvent>,
    latest: Mutex<Option<CompanionLiveEvent>>,
    runtime: Arc<QuackRuntime>,
    config: CompanionConfig,
    local_addr: SocketAddr,
    mdns_host: String,
    friendly_url: String,
    running: AtomicBool,
    sessions_path: PathBuf,
    ai_auth_path: PathBuf,
    ha_auth_path: PathBuf,
    ha_disabled_path: PathBuf,
    photos_root: PathBuf,
    sessions: Mutex<Vec<StoredSessionRecord>>,
    qr_pairing: Mutex<Option<QrPairingState>>,
    pending_tap: Mutex<Option<PendingTapInternal>>,
    pair_failures: Mutex<HashMap<IpAddr, Vec<u64>>>,
    tap_requests: Mutex<HashMap<IpAddr, Vec<u64>>>,
    oauth_pending: Mutex<Vec<OAuthPendingEntry>>,
    codex_device_pending: Mutex<Option<crate::codex_auth::CodexDeviceChallenge>>,
    xai_device_pending: Mutex<Option<crate::xai_auth::XaiDeviceChallenge>>,
    music_oauth_pending: Mutex<Vec<MusicOAuthPendingEntry>>,
    ha_oauth_pending: Mutex<Vec<HaOAuthPendingEntry>>,
    ha_disconnect_epoch: AtomicU64,
    ha_mutation_lock: AsyncMutex<()>,
    ha_flock_sync_lock: AsyncMutex<()>,
    ha_flock_delivered: Mutex<HashMap<String, HaFlockRevision>>,
    ha_flock_active: Mutex<Option<(HaFlockRevision, u64)>>,
    ai_auth_flock_sync_lock: AsyncMutex<()>,
    ai_auth_flock_delivered: Mutex<HashMap<String, crate::family_link::AiAuthFlockRevision>>,
    #[cfg(test)]
    ha_attach_failure_once: AtomicBool,
    auth_file_lock: Arc<Mutex<()>>,
    photos_lock: AsyncMutex<()>,
    backup_op_sem: Arc<Semaphore>,
    logs_query_sem: Arc<Semaphore>,
    endpoint_probe: Mutex<CachedEndpointProbe>,
}

/// Handle to a running Local Web Companion server.
#[derive(Clone)]
pub struct CompanionServerHandle {
    state: Arc<CompanionState>,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl CompanionServerHandle {
    /// Publish display-side controls immediately, including changes outside SettingsStore.
    pub fn broadcast_controls_snapshot(&self, volume: u8, muted: bool, brightness: u8) {
        self.state.controls_snapshot(Some((volume, muted, brightness)));
    }

    pub async fn sync_home_assistant_flock(&self) {
        sync_ha_flock(&self.state).await;
        sync_ai_auth_flock(&self.state).await;
    }

    pub async fn sync_ai_subscriptions_flock(&self) {
        sync_ai_auth_flock(&self.state).await;
    }

    /// The name advertised to nearby phones can differ from the media receiver name.
    pub fn display_name(&self) -> &str {
        &self.state.config.friendly_name
    }

    pub fn snapshot(&self) -> CompanionUiSnapshot {
        self.state.snapshot()
    }

    pub fn start_qr_pairing(&self, host_for_qr: &str) -> CompanionUiSnapshot {
        let snap = self.state.start_qr_pairing(host_for_qr);
        self.state.mark_ui_dirty();
        snap
    }

    pub fn clear_qr_pairing(&self) {
        *self.state.qr_pairing.lock().unwrap() = None;
        self.state.mark_ui_dirty();
    }

    pub fn approve_pending(&self, request_id: &str) -> Result<bool, String> {
        let ok = self.state.approve_pending(request_id)?;
        if ok {
            self.state.mark_ui_dirty();
        }
        Ok(ok)
    }

    pub fn deny_pending(&self, request_id: &str) -> Result<bool, String> {
        let ok = self.state.deny_pending(request_id)?;
        if ok {
            self.state.mark_ui_dirty();
        }
        Ok(ok)
    }

    pub fn revoke_all_devices(&self) -> Result<usize, String> {
        let owners = self.state.revoke_all_devices()?;
        let count = owners.len();
        self.state.forget_revoked_owners(&owners)?;
        if let Err(err) =
            backup::lock_recovery_key_and_revoke_pull_token(&self.state.config.state_dir)
        {
            tracing::warn!(
                error = %err,
                "failed to lock recovery key and revoke pull token after unpair-all"
            );
        }
        self.state.wipe_youtube_private_state();
        self.state.mark_ui_dirty();
        Ok(count)
    }

    pub fn revoke_device(&self, device_id: &str) -> Result<bool, String> {
        let (revoked, remaining) = self.state.revoke_device(device_id)?;
        if let Some(owner) = revoked {
            self.state.forget_revoked_owners(&[owner])?;
            if remaining == 0 {
                if let Err(err) =
                    backup::lock_recovery_key_and_revoke_pull_token(&self.state.config.state_dir)
                {
                    tracing::warn!(
                        error = %err,
                        "failed to lock recovery key after revoking last companion device"
                    );
                }
                self.state.wipe_youtube_private_state();
            }
            self.state.mark_ui_dirty();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.state.local_addr
    }

    pub fn shutdown(&self) {
        self.state.running.store(false, Ordering::SeqCst);
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

/// Build the mDNS FQDN for a sanitized hostname using [`MDNS_TLD`].
pub fn mdns_fqdn(hostname: &str) -> String {
    let suffix = format!(".{MDNS_TLD}");
    let trimmed = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let without_tld = trimmed.strip_suffix(&suffix).unwrap_or(&trimmed);
    let mut clean: String = without_tld
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    clean = clean.trim_matches('-').to_string();
    while clean.contains("--") {
        clean = clean.replace("--", "-");
    }
    if clean.is_empty() {
        clean = "quack".to_string();
    }
    format!("{clean}.{MDNS_TLD}")
}

/// Start the embedded Local Web Companion HTTP server.
pub async fn start_companion_server(
    runtime: Arc<QuackRuntime>,
    config: CompanionConfig,
) -> Result<CompanionServerHandle, String> {
    ensure_rustls_crypto_provider();
    std::fs::create_dir_all(&config.state_dir)
        .map_err(|e| format!("create companion state_dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&config.state_dir, std::fs::Permissions::from_mode(0o700));
    }

    let listener = TcpListener::bind(&config.bind_addr)
        .await
        .map_err(|e| format!("bind companion listener {}: {e}", config.bind_addr))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("read companion local_addr: {e}"))?;
    let port = local_addr.port();
    let mdns_host = mdns_fqdn(&config.mdns_hostname);
    let friendly_url = if port == 80 {
        format!("http://{mdns_host}")
    } else {
        format!("http://{mdns_host}:{port}")
    };

    let sessions_path = config.state_dir.join("companion-sessions.json");
    let ai_auth_path = config.state_dir.join("ai-auth.json");
    let ha_auth_path = config.state_dir.join(HA_AUTH_FILE);
    let ha_disabled_path = config.state_dir.join(HA_DISABLED_FILE);
    let photos_root = config.state_dir.join("companion-photos");
    std::fs::create_dir_all(&photos_root)
        .map_err(|e| format!("create companion-photos dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&photos_root, std::fs::Permissions::from_mode(0o700));
    }

    let loaded_sessions = load_sessions(&sessions_path)?;
    let state = Arc::new(CompanionState {
        streams: Semaphore::new(MAX_SSE_CONNS),
        stream_started: tokio::sync::Notify::new(),
        events: broadcast::channel(64).0,
        latest: Mutex::new(None),
        runtime,
        config,
        local_addr,
        mdns_host,
        friendly_url,
        running: AtomicBool::new(true),
        sessions_path,
        ai_auth_path,
        ha_auth_path,
        ha_disabled_path,
        photos_root,
        sessions: Mutex::new(loaded_sessions),
        qr_pairing: Mutex::new(None),
        pending_tap: Mutex::new(None),
        pair_failures: Mutex::new(HashMap::new()),
        tap_requests: Mutex::new(HashMap::new()),
        oauth_pending: Mutex::new(Vec::new()),
        codex_device_pending: Mutex::new(None),
        xai_device_pending: Mutex::new(None),
        music_oauth_pending: Mutex::new(Vec::new()),
        ha_oauth_pending: Mutex::new(Vec::new()),
        ha_disconnect_epoch: AtomicU64::new(0),
        ha_mutation_lock: AsyncMutex::new(()),
        ha_flock_sync_lock: AsyncMutex::new(()),
        ha_flock_delivered: Mutex::new(HashMap::new()),
        ha_flock_active: Mutex::new(None),
        ai_auth_flock_sync_lock: AsyncMutex::new(()),
        ai_auth_flock_delivered: Mutex::new(HashMap::new()),
        #[cfg(test)]
        ha_attach_failure_once: AtomicBool::new(false),
        auth_file_lock: Arc::new(Mutex::new(())),
        photos_lock: AsyncMutex::new(()),
        backup_op_sem: Arc::new(Semaphore::new(1)),
        logs_query_sem: Arc::new(Semaphore::new(2)),
        endpoint_probe: Mutex::new(CachedEndpointProbe::default()),
    });

    maybe_refresh_tailnet_endpoint_async(&state);

    {
        let weak_state = Arc::downgrade(&state);
        state
            .runtime
            .ctx
            .set_ai_flock_sync_hook(Arc::new(move |trigger_flock| {
                if let Some(s) = weak_state.upgrade() {
                    s.mark_ui_dirty();
                    if trigger_flock {
                        schedule_ai_auth_flock_sync(&s);
                    }
                }
            }));
    }

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let srv_state = Arc::clone(&state);
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

    tokio::spawn(async move {
        // SettingsStore has no observer. Catch external patches once per server while
        // subscribed. Companion writes and physical controls publish synchronously.
        let mut refresh = tokio::time::interval(Duration::from_millis(50));
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = srv_state.stream_started.notified() => {}
                _ = refresh.tick(), if srv_state.events.receiver_count() != 0 => {
                    srv_state.controls_snapshot(None);
                }
                _ = &mut shutdown_rx => {
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        break;
                    };
                    let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                        let mut s = stream;
                        let _ = write_simple_response(
                            &mut s,
                            "503 Service Unavailable",
                            "application/json",
                            b"{\"error\":\"server busy\"}",
                            false,
                            false,
                            None,
                        ).await;
                        continue;
                    };
                    let conn_state = Arc::clone(&srv_state);
                    tokio::spawn(async move {
                        let _ = handle_connection(conn_state, stream, peer, permit).await;
                    });
                }
            }
        }
        srv_state.running.store(false, Ordering::SeqCst);
    });

    Ok(CompanionServerHandle {
        state,
        shutdown_tx: Arc::new(Mutex::new(Some(shutdown_tx))),
    })
}

impl CompanionState {
    fn controls_snapshot(&self, controls: Option<(u8, bool, u8)>) {
        let mut latest = self.latest.lock().unwrap();
        let settings = self.runtime.ctx.settings.get();
        if controls.is_none() && latest.as_ref().is_some_and(|e| e.revision == settings.revision) {
            return;
        }
        let (volume, muted, brightness) =
            controls.unwrap_or((settings.volume, settings.muted, settings.brightness));
        let focus_mode = serde_json::to_value(settings.focus_mode)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "normal".into());
        let event = CompanionLiveEvent {
            revision: settings.revision,
            volume,
            muted,
            brightness,
            focus_mode,
            updated_at_unix: now_epoch_u64(),
        };
        *latest = Some(event.clone());
        let _ = self.events.send(event);
    }

    fn mark_ui_dirty(&self) {
        if let Some(flag) = &self.config.ui_dirty {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn snapshot(&self) -> CompanionUiSnapshot {
        let now = now_epoch_u64();
        let qr = {
            let mut guard = self.qr_pairing.lock().unwrap();
            if guard.as_ref().is_some_and(|q| now >= q.expires_at) {
                *guard = None;
            }
            guard.clone()
        };
        let pending = {
            let mut guard = self.pending_tap.lock().unwrap();
            if guard.as_ref().is_some_and(|p| now >= p.expires_at) {
                *guard = None;
            }
            guard.as_ref().and_then(|p| {
                (!p.approved && !p.denied).then(|| PendingPairRequest {
                    request_id: p.request_id.clone(),
                    device_name: p.device_name.clone(),
                    verification_code: p.verification_code.clone(),
                    expires_at: p.expires_at,
                })
            })
        };
        let devices = self.paired_device_summaries();
        CompanionUiSnapshot {
            running: self.running.load(Ordering::SeqCst),
            bind_port: self.local_addr.port(),
            friendly_url: self.friendly_url.clone(),
            qr_pair_url: qr.as_ref().map(|q| q.url.clone()),
            pair_expires_at: qr.as_ref().map(|q| q.expires_at),
            paired_count: devices.len(),
            paired_devices: devices,
            pending_request: pending,
        }
    }

    fn start_qr_pairing(&self, host_for_qr: &str) -> CompanionUiSnapshot {
        let code = csprng_hex(16).unwrap_or_else(|_| format!("{:032x}", uuid::Uuid::new_v4().as_u128()));
        let expires_at = now_epoch_u64() + QR_PAIR_TTL_SECS;
        let host_clean = host_for_qr.trim();
        let base_host = if host_clean.is_empty() || host_clean.contains(char::is_whitespace) || host_clean.contains('/') || host_clean.contains('@') {
            self.mdns_host.as_str()
        } else {
            host_clean
        };
        let port = self.local_addr.port();
        let host_authority = if authority_has_port(base_host) {
            base_host.to_string()
        } else if base_host.parse::<Ipv6Addr>().is_ok() {
            if port == 80 {
                format!("[{base_host}]")
            } else {
                format!("[{base_host}]:{port}")
            }
        } else if port == 80 {
            base_host.to_string()
        } else {
            format!("{base_host}:{port}")
        };
        let url = format!("http://{host_authority}/?pair={code}");
        *self.qr_pairing.lock().unwrap() = Some(QrPairingState {
            code,
            url,
            expires_at,
        });
        self.snapshot()
    }

    fn approve_pending(&self, request_id: &str) -> Result<bool, String> {
        let now = now_epoch_u64();
        let mut guard = self.pending_tap.lock().unwrap();
        let Some(entry) = guard.as_mut() else {
            return Ok(false);
        };
        if now >= entry.expires_at {
            *guard = None;
            return Ok(false);
        }
        if entry.request_id != request_id || entry.denied {
            return Ok(false);
        }
        entry.approved = true;
        Ok(true)
    }

    fn deny_pending(&self, request_id: &str) -> Result<bool, String> {
        let now = now_epoch_u64();
        let denied_ip = {
            let mut guard = self.pending_tap.lock().unwrap();
            let Some(entry) = guard.as_mut() else {
                return Ok(false);
            };
            if now >= entry.expires_at {
                *guard = None;
                return Ok(false);
            }
            if entry.request_id != request_id {
                return Ok(false);
            }
            entry.denied = true;
            entry.approved = false;
            Some(entry.requester_ip)
        };
        if let Some(ip) = denied_ip {
            self.record_pair_failure(ip);
        }
        Ok(true)
    }

    fn paired_device_summaries(&self) -> Vec<PairedDeviceSummary> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .map(StoredSessionRecord::summary)
            .collect()
    }

    fn revoke_all_devices(&self) -> Result<Vec<String>, String> {
        let mut guard = self.sessions.lock().unwrap();
        let owners: Vec<String> = guard
            .iter()
            .map(|s| voice_owner_principal(&s.token_sha256))
            .collect();
        guard.clear();
        save_sessions(&self.sessions_path, &guard)?;
        Ok(owners)
    }

    fn revoke_device(&self, device_id: &str) -> Result<(Option<String>, usize), String> {
        let mut guard = self.sessions.lock().unwrap();
        let mut revoked_owner = None;
        guard.retain(|s| {
            if s.id == device_id {
                revoked_owner = Some(voice_owner_principal(&s.token_sha256));
                false
            } else {
                true
            }
        });
        let remaining = guard.len();
        if revoked_owner.is_some() {
            save_sessions(&self.sessions_path, &guard)?;
        }
        Ok((revoked_owner, remaining))
    }

    fn revoke_device_checked(
        &self,
        device_id: &str,
    ) -> Result<Result<(Option<String>, usize), &'static str>, String> {
        let mut guard = self.sessions.lock().unwrap();
        let Some(pos) = guard.iter().position(|s| s.id == device_id) else {
            return Ok(Ok((None, guard.len())));
        };
        if guard[pos].role == DeviceRole::Owner && guard.len() > 1 {
            let owner_count = guard.iter().filter(|s| s.role == DeviceRole::Owner).count();
            if owner_count <= 1 {
                return Ok(Err(
                    "promote another device to owner before removing the last owner",
                ));
            }
        }
        let removed = guard.remove(pos);
        let remaining = guard.len();
        save_sessions(&self.sessions_path, &guard)?;
        Ok(Ok((
            Some(voice_owner_principal(&removed.token_sha256)),
            remaining,
        )))
    }

    fn set_device_role(
        &self,
        device_id: &str,
        role: DeviceRole,
    ) -> Result<Result<Option<PairedDeviceSummary>, &'static str>, String> {
        let mut guard = self.sessions.lock().unwrap();
        let Some(pos) = guard.iter().position(|s| s.id == device_id) else {
            return Ok(Ok(None));
        };
        if guard[pos].role == DeviceRole::Owner && role == DeviceRole::Member {
            let owner_count = guard.iter().filter(|s| s.role == DeviceRole::Owner).count();
            if owner_count <= 1 {
                return Ok(Err("cannot demote the last owner device"));
            }
        }
        guard[pos].role = role;
        let summary = guard[pos].summary();
        save_sessions(&self.sessions_path, &guard)?;
        Ok(Ok(Some(summary)))
    }

    fn forget_revoked_owners(&self, owners: &[String]) -> Result<(), String> {
        for owner in owners {
            self.runtime
                .ctx
                .voice_memory
                .consent_step(owner, "forget_me")?;
        }
        Ok(())
    }

    fn wipe_youtube_private_state(&self) {
        if let Err(err) = self.runtime.ctx.youtube_history.erase_all() {
            tracing::warn!(
                event = "youtube_history_erase_failed",
                error = %err,
                "failed to erase youtube watch history on unpair"
            );
        }
        let _ = self.runtime.ctx.youtube.erase_visitor_data();
        tracing::info!(
            event = "youtube_private_state_wiped",
            "wiped youtube history and visitor data on unpair"
        );
    }

    fn mint_session(
        &self,
        device_name: &str,
        client_kind: &str,
        display_name: Option<String>,
    ) -> Result<(String, PairedDeviceSummary), String> {
        let raw_token = csprng_hex(32)?;
        let token_hash = sha256_hex(raw_token.as_bytes());
        let now = now_epoch_u64();
        let clean_name = sanitize_text(device_name, 48).trim().to_string();
        let device_name = if clean_name.is_empty() {
            "Companion Device".to_string()
        } else {
            clean_name
        };
        let client_kind = if client_kind.eq_ignore_ascii_case("ios") || client_kind.eq_ignore_ascii_case("ios-native") {
            "ios".to_string()
        } else {
            "web".to_string()
        };
        let id = csprng_hex(8)?;
        let mut guard = self.sessions.lock().unwrap();
        let role = if guard.iter().any(|s| s.role == DeviceRole::Owner) {
            DeviceRole::Member
        } else {
            DeviceRole::Owner
        };
        let record = StoredSessionRecord {
            id,
            token_sha256: token_hash,
            device_name,
            display_name,
            client_kind,
            role,
            paired_at: now,
            last_seen_at: now,
        };
        let summary = record.summary();
        guard.push(record);
        if let Err(err) = save_sessions(&self.sessions_path, &guard) {
            guard.pop();
            return Err(err);
        }
        Ok((raw_token, summary))
    }

    fn authenticate_token(&self, token: &str) -> Option<AuthenticatedDevice> {
        if token.is_empty() || token.len() > 256 || token.bytes().any(|b| b.is_ascii_control()) {
            return None;
        }
        let candidate_hash = sha256_hex(token.as_bytes());
        let now = now_epoch_u64();
        let mut guard = self.sessions.lock().unwrap();
        let mut matched_idx = None;
        for (idx, sess) in guard.iter().enumerate() {
            if constant_time_eq(sess.token_sha256.as_bytes(), candidate_hash.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        let idx = matched_idx?;
        let should_persist = now.saturating_sub(guard[idx].last_seen_at) >= 60;
        guard[idx].last_seen_at = now;
        let device = AuthenticatedDevice {
            id: guard[idx].id.clone(),
            device_name: guard[idx].device_name.clone(),
            role: guard[idx].role,
            voice_owner: voice_owner_principal(&guard[idx].token_sha256),
        };
        if should_persist {
            let _ = save_sessions(&self.sessions_path, &guard);
        }
        Some(device)
    }

    fn is_pair_rate_limited(&self, peer_ip: IpAddr) -> bool {
        let now = now_epoch_u64();
        let cutoff = now.saturating_sub(PAIR_RATE_WINDOW_SECS);
        let mut guard = self.pair_failures.lock().unwrap();
        if let Some(list) = guard.get_mut(&peer_ip) {
            list.retain(|&ts| ts >= cutoff);
            list.len() >= MAX_PAIR_FAILURES_PER_WINDOW
        } else {
            false
        }
    }

    fn record_pair_failure(&self, peer_ip: IpAddr) {
        let now = now_epoch_u64();
        let cutoff = now.saturating_sub(PAIR_RATE_WINDOW_SECS);
        let mut guard = self.pair_failures.lock().unwrap();
        let list = guard.entry(peer_ip).or_default();
        list.retain(|&ts| ts >= cutoff);
        list.push(now);
    }

    fn check_and_record_tap_request(&self, peer_ip: IpAddr) -> bool {
        let now = now_epoch_u64();
        let cutoff = now.saturating_sub(PAIR_RATE_WINDOW_SECS);
        let mut guard = self.tap_requests.lock().unwrap();
        let list = guard.entry(peer_ip).or_default();
        list.retain(|&ts| ts >= cutoff);
        if list.len() >= MAX_TAP_REQUESTS_PER_WINDOW {
            return false;
        }
        list.push(now);
        true
    }

    fn apply_pairing_locale_and_suggest(
        &self,
        languages: &[String],
        time_zone: &str,
        is_owner: bool,
    ) -> Value {
        if !languages.is_empty() {
            match self
                .runtime
                .ctx
                .settings
                .apply_paired_device_locale(languages, is_owner)
            {
                Ok(updated) => {
                    self.runtime.ctx.set_locale(updated.locale);
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to apply paired device locale"
                    );
                }
            }
        }
        let current_locale = self.runtime.ctx.locale();
        compute_suggested_language(time_zone, &current_locale)
    }
}

struct ParsedHead {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    content_length: Option<usize>,
    chunked: bool,
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

enum ReadRequestError {
    Empty,
    BadRequest(&'static str),
    HeadersTooLarge,
    PayloadTooLarge,
    Io,
}

/// RFC 7230 §6.6 lingering close on early error responses (401/403/400/413/431):
/// sends a graceful write-half FIN and drains up to 4 KiB of any already-in-flight
/// request body into a fixed stack buffer so Linux never emits a TCP RST that races
/// ahead of the client reading our error status.
async fn lingering_close_tcp(stream: &mut TcpStream) {
    let _ = stream.shutdown().await;
    let mut sink = [0u8; 1024];
    let mut drained = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
    while drained < 4096 {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        match tokio::time::timeout(deadline - now, stream.read(&mut sink)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => drained += n,
        }
    }
}

async fn write_read_request_error(
    stream: &mut TcpStream,
    err: ReadRequestError,
) -> std::io::Result<()> {
    let res = match err {
        ReadRequestError::Empty | ReadRequestError::Io => return Ok(()),
        ReadRequestError::HeadersTooLarge => {
            write_simple_response(
                stream,
                "431 Request Header Fields Too Large",
                "application/json",
                b"{\"error\":\"request headers too large\"}",
                true,
                false,
                None,
            )
            .await
        }
        ReadRequestError::PayloadTooLarge => {
            write_simple_response(
                stream,
                "413 Payload Too Large",
                "application/json",
                b"{\"error\":\"payload too large\"}",
                true,
                false,
                None,
            )
            .await
        }
        ReadRequestError::BadRequest(msg) => {
            let body = json!({ "error": msg }).to_string();
            write_simple_response(
                stream,
                "400 Bad Request",
                "application/json",
                body.as_bytes(),
                true,
                false,
                None,
            )
            .await
        }
    };
    if res.is_ok() {
        lingering_close_tcp(stream).await;
    }
    res
}

async fn stream_settings(
    state: &CompanionState,
    mut stream: TcpStream,
    device_id: &str,
    request_permit: tokio::sync::OwnedSemaphorePermit,
) -> std::io::Result<()> {
    let Ok(_permit) = state.streams.try_acquire() else {
        return write_json_error(&mut stream, "429 Too Many Requests", "stream limit reached", true).await;
    };
    drop(request_permit);
    stream.set_nodelay(true)?;
    let mut frame = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
         X-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
    );
    // Subscribe under the snapshot lock so no older frame can follow the initial one.
    state.controls_snapshot(None);
    let (mut rx, initial) = {
        let latest = state.latest.lock().unwrap();
        (state.events.subscribe(), latest.as_ref().expect("initialized snapshot").clone())
    };
    state.stream_started.notify_one();
    frame.push_str(&initial.frame());
    let mut byte = [0u8; 1];
    loop {
        if !state.running.load(Ordering::SeqCst)
            || !state.sessions.lock().unwrap().iter().any(|s| s.id == device_id)
        {
            return Ok(());
        }
        tokio::time::timeout(DEFAULT_IO_TIMEOUT, stream.write_all(frame.as_bytes()))
            .await.map_err(|_| std::io::ErrorKind::TimedOut)??;
        frame = tokio::select! {
            _ = stream.read(&mut byte) => return Ok(()),
            _ = tokio::time::sleep(SSE_KEEPALIVE) => ": keepalive\n\n".to_owned(),
            result = rx.recv() => match result {
                Ok(event) => event.frame(),
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let latest = state.latest.lock().unwrap();
                    rx = state.events.subscribe();
                    latest.as_ref().expect("initialized snapshot").frame()
                }
            }
        };
    }
}

async fn handle_connection(
    state: Arc<CompanionState>,
    stream: TcpStream,
    peer: SocketAddr,
    request_permit: tokio::sync::OwnedSemaphorePermit,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let head = match read_http_head(&mut reader).await {
        Ok(h) => h,
        Err(err) => {
            let mut stream = reader.into_inner();
            return write_read_request_error(&mut stream, err).await;
        }
    };

    // Host header check (fail closed on missing, duplicate, or untrusted host).
    let hosts: Vec<&str> = head
        .headers
        .iter()
        .filter(|(k, _)| k == "host")
        .map(|(_, v)| v.as_str())
        .collect();
    if hosts.len() != 1 {
        let mut stream = reader.into_inner();
        return write_json_error(&mut stream, "403 Forbidden", "missing or duplicate Host header", true).await;
    }
    let host_header = hosts[0];
    if !is_allowed_host_header(host_header, &state.mdns_host) {
        let mut stream = reader.into_inner();
        return write_json_error(&mut stream, "403 Forbidden", "untrusted Host header", true).await;
    }

    let is_api = head.path.starts_with("/api/");
    if is_api || head.path == QR_LINK_PATH {
        let origins: Vec<&str> = head
            .headers
            .iter()
            .filter(|(k, _)| k == "origin")
            .map(|(_, v)| v.as_str())
            .collect();
        if origins.len() > 1 {
            let mut stream = reader.into_inner();
            return write_json_error(&mut stream, "403 Forbidden", "duplicate Origin header", true).await;
        }
        if let Some(&origin) = origins.first()
            && !origin_matches_request(origin, host_header, &head.headers, peer)
        {
            let mut stream = reader.into_inner();
            return write_json_error(&mut stream, "403 Forbidden", "Origin does not match Host", true).await;
        }
    }

    // Pre-body authentication gate: reject unauthenticated /api/* requests BEFORE reading or
    // allocating any request body bytes.
    let is_public_api = matches!(
        (head.method.as_str(), head.path.as_str()),
        ("GET", "/api/info")
            | ("POST", "/api/pair/claim")
            | ("POST", "/api/pair/request")
            | ("GET", "/api/pair/status")
            | ("POST", "/api/link/accept")
            | ("GET", "/api/ha/oauth/callback")
    );
    let is_peer_route = matches!(
        (head.method.as_str(), head.path.as_str()),
        ("GET", "/api/link/feed")
            | ("GET", "/api/link/photo")
            | ("POST", "/api/link/note")
            | ("POST", "/api/link/focus")
            | ("POST", "/api/link/wake-bid")
            | ("POST", "/api/link/media-transfer")
            | ("POST", "/api/link/ha")
            | ("POST", "/api/link/ai-auth")
            | ("POST", "/api/link/ai-auth/refresh")
            | ("POST", "/api/link/youtube-policy")
    );
    if is_api && !is_public_api {
        if is_peer_route {
            let authenticated_peer = authenticate_peer_headers(&state, &head.headers);
            if authenticated_peer.is_none() {
                let mut stream = reader.into_inner();
                return write_json_error(
                    &mut stream,
                    "401 Unauthorized",
                    "peer authentication required",
                    true,
                )
                .await;
            }
            if matches!(
                head.path.as_str(),
                "/api/link/ha" | "/api/link/ai-auth" | "/api/link/ai-auth/refresh"
            ) && (!ha_secure_transport(&state, &head.headers, peer)
                || !authenticated_peer.as_ref().is_some_and(|linked| {
                    state.runtime.ctx.family_link.can_sync_ha(linked)
                }))
            {
                let mut stream = reader.into_inner();
                return write_json_error(&mut stream, "403 Forbidden", "secure same-home link required", true).await;
            }
            if matches!(head.path.as_str(), "/api/link/youtube-policy" | "/api/link/wake-bid")
                && !authenticated_peer
                    .as_ref()
                    .is_some_and(|linked| linked.scope == LinkScope::SameHome)
            {
                let mut stream = reader.into_inner();
                return write_json_error(
                    &mut stream,
                    "403 Forbidden",
                    "same_home scope required",
                    true,
                )
                .await;
            }
        } else if head.method == "GET" && head.path == "/api/backup/latest" {
            let auth_device = extract_auth_token(&head.headers)
                .as_deref()
                .and_then(|tok| state.authenticate_token(tok));
            if let Some(dev) = auth_device {
                if dev.role != DeviceRole::Owner {
                    let mut stream = reader.into_inner();
                    return write_json_error(
                        &mut stream,
                        "403 Forbidden",
                        "owner role required",
                        true,
                    )
                    .await;
                }
            } else {
                let pull_ok = extract_bearer_token(&head.headers).is_some_and(|tok| {
                    !tok.bytes().any(|b| b.is_ascii_control())
                        && backup::verify_pull_token(&state.config.state_dir, &tok)
                });
                if !pull_ok {
                    let mut stream = reader.into_inner();
                    return write_json_error(
                        &mut stream,
                        "401 Unauthorized",
                        "authentication required",
                        true,
                    )
                    .await;
                }
            }
        } else {
            let Some(dev) = extract_auth_token(&head.headers)
                .as_deref()
                .and_then(|tok| state.authenticate_token(tok))
            else {
                let mut stream = reader.into_inner();
                return write_json_error(
                    &mut stream,
                    "401 Unauthorized",
                    "authentication required",
                    true,
                )
                .await;
            };
            if head.method == "GET" && head.path == "/api/state/stream" {
                let mut stream = reader.into_inner();
                if head.chunked || head.content_length.unwrap_or(0) != 0 {
                    return write_json_error(&mut stream, "400 Bad Request", "unexpected body", true).await;
                }
                return stream_settings(&state, stream, &dev.id, request_permit).await;
            }
            if is_owner_only_route(&head.method, &head.path) && dev.role != DeviceRole::Owner {
                let mut stream = reader.into_inner();
                return write_json_error(
                    &mut stream,
                    "403 Forbidden",
                    "owner role required",
                    true,
                )
                .await;
            }
        }
    }

    if head.method == "POST" && head.path == "/api/voice/claim"
        && !is_direct_voice_lan(peer.ip(), reader.get_ref().local_addr()?.ip(), &head.headers)
    {
        let mut stream = reader.into_inner();
        return write_json_error(&mut stream, "403 Forbidden", "local display connection required", true).await;
    }

    let body = match read_http_body(&mut reader, &head).await {
        Ok(b) => b,
        Err(err) => {
            let mut stream = reader.into_inner();
            return write_read_request_error(&mut stream, err).await;
        }
    };
    let mut stream = reader.into_inner();
    let parsed = ParsedRequest {
        method: head.method,
        path: head.path,
        query: head.query,
        headers: head.headers,
        body,
    };

    let resp = dispatch_request(&state, &parsed, peer).await;
    let write_timeout = if resp.body.len() > MAX_UPLOAD_BODY {
        BACKUP_IO_TIMEOUT
    } else {
        DEFAULT_IO_TIMEOUT
    };
    tokio::time::timeout(
        write_timeout,
        write_http_response(
            &mut stream,
            resp.status,
            resp.content_type,
            &resp.body,
            resp.is_api,
            resp.is_html,
            resp.set_cookie.as_deref(),
            &resp.extra_headers,
        ),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timeout"))?
}

async fn read_http_head(reader: &mut BufReader<TcpStream>) -> Result<ParsedHead, ReadRequestError> {
    let mut total_header_bytes = 0usize;

    let mut req_line = String::new();
    let n = tokio::time::timeout(DEFAULT_IO_TIMEOUT, reader.read_line_bounded(&mut req_line, MAX_HEADER_BYTES))
        .await
        .map_err(|_| ReadRequestError::Io)?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                ReadRequestError::HeadersTooLarge
            } else {
                ReadRequestError::Io
            }
        })?;
    if n == 0 {
        return Err(ReadRequestError::Empty);
    }
    total_header_bytes += n;
    if total_header_bytes > MAX_HEADER_BYTES {
        return Err(ReadRequestError::HeadersTooLarge);
    }

    let req_trimmed = req_line.trim_end_matches(['\r', '\n']);
    let mut parts = req_trimmed.split_whitespace();
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or(ReadRequestError::BadRequest("missing method"))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or(ReadRequestError::BadRequest("missing target"))?;
    let version = parts
        .next()
        .ok_or(ReadRequestError::BadRequest("missing HTTP version"))?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(ReadRequestError::BadRequest("unsupported HTTP request line"));
    }

    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (target, String::new()),
    };
    if !raw_path.starts_with('/') || raw_path.contains('\0') {
        return Err(ReadRequestError::BadRequest("invalid request path"));
    }
    let path = raw_path.to_string();

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_lengths: Vec<usize> = Vec::new();
    let mut chunked = false;

    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_header_bytes);
        if remaining == 0 {
            return Err(ReadRequestError::HeadersTooLarge);
        }
        let mut line = String::new();
        let n = tokio::time::timeout(DEFAULT_IO_TIMEOUT, reader.read_line_bounded(&mut line, remaining + 1))
            .await
            .map_err(|_| ReadRequestError::Io)?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    ReadRequestError::HeadersTooLarge
                } else {
                    ReadRequestError::Io
                }
            })?;
        if n == 0 {
            return Err(ReadRequestError::BadRequest("unexpected EOF in headers"));
        }
        total_header_bytes += n;
        if total_header_bytes > MAX_HEADER_BYTES {
            return Err(ReadRequestError::HeadersTooLarge);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ReadRequestError::HeadersTooLarge);
        }
        let Some((raw_k, raw_v)) = trimmed.split_once(':') else {
            return Err(ReadRequestError::BadRequest("malformed header"));
        };
        if raw_k.is_empty() || raw_k.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return Err(ReadRequestError::BadRequest("invalid header name"));
        }
        let k = raw_k.to_ascii_lowercase();
        let v = raw_v.trim().to_string();
        if v.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err(ReadRequestError::BadRequest("invalid header value"));
        }
        if k == "content-length" {
            let cl = v
                .parse::<usize>()
                .map_err(|_| ReadRequestError::BadRequest("invalid Content-Length"))?;
            content_lengths.push(cl);
        } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        }
        headers.push((k, v));
    }

    if content_lengths.len() > 1 && content_lengths.windows(2).any(|w| w[0] != w[1]) {
        return Err(ReadRequestError::BadRequest("conflicting Content-Length headers"));
    }
    if chunked && !content_lengths.is_empty() {
        return Err(ReadRequestError::BadRequest("both Transfer-Encoding and Content-Length"));
    }

    Ok(ParsedHead {
        method,
        path,
        query,
        headers,
        content_length: content_lengths.first().copied(),
        chunked,
    })
}

async fn read_http_body(
    reader: &mut BufReader<TcpStream>,
    head: &ParsedHead,
) -> Result<Vec<u8>, ReadRequestError> {
    let is_media_upload = head.method == "POST"
        && matches!(head.path.as_str(), "/api/photos/upload" | "/api/sounds/publish");
    let is_backup_restore = head.method == "POST" && head.path == "/api/backup/restore";
    let max_body = if is_backup_restore {
        MAX_BACKUP_RESTORE_BODY
    } else if is_media_upload {
        MAX_UPLOAD_BODY
    } else if head.path == "/api/link/wake-bid" {
        4096
    } else if head.path == QR_LINK_PATH {
        QR_LINK_MAX_BODY_BYTES
    } else {
        MAX_JSON_BODY
    };
    let io_timeout = if is_backup_restore {
        BACKUP_IO_TIMEOUT
    } else if is_media_upload {
        UPLOAD_IO_TIMEOUT
    } else {
        DEFAULT_IO_TIMEOUT
    };

    let mut body = Vec::new();
    if head.chunked {
        tokio::time::timeout(io_timeout, async {
            let mut buf = [0u8; 64 * 1024];
            loop {
                let mut size_line = String::new();
                let n = reader
                    .read_line_bounded(&mut size_line, 128)
                    .await
                    .map_err(|_| ReadRequestError::BadRequest("invalid chunk size"))?;
                if n == 0 {
                    return Err(ReadRequestError::BadRequest("unexpected EOF in chunked body"));
                }
                let size_hex = size_line
                    .trim_end_matches(['\r', '\n'])
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim();
                let mut remaining_chunk = usize::from_str_radix(size_hex, 16)
                    .map_err(|_| ReadRequestError::BadRequest("invalid chunk hex size"))?;
                if remaining_chunk == 0 {
                    let mut trailer = String::new();
                    let _ = reader.read_line_bounded(&mut trailer, 128).await;
                    break;
                }
                if body.len().saturating_add(remaining_chunk) > max_body {
                    return Err(ReadRequestError::PayloadTooLarge);
                }
                while remaining_chunk > 0 {
                    let to_read = remaining_chunk.min(buf.len());
                    reader
                        .read_exact(&mut buf[..to_read])
                        .await
                        .map_err(|_| ReadRequestError::Io)?;
                    if body.len().saturating_add(to_read) > max_body {
                        return Err(ReadRequestError::PayloadTooLarge);
                    }
                    body.extend_from_slice(&buf[..to_read]);
                    remaining_chunk -= to_read;
                }
                let mut crlf = [0u8; 2];
                reader
                    .read_exact(&mut crlf)
                    .await
                    .map_err(|_| ReadRequestError::Io)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| ReadRequestError::Io)??;
    } else if let Some(cl) = head.content_length
        && cl > 0
    {
        if cl > max_body {
            return Err(ReadRequestError::PayloadTooLarge);
        }
        tokio::time::timeout(io_timeout, async {
            let mut remaining = cl;
            let mut buf = [0u8; 64 * 1024];
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                let n = reader
                    .read(&mut buf[..to_read])
                    .await
                    .map_err(|_| ReadRequestError::Io)?;
                if n == 0 {
                    return Err(ReadRequestError::Io);
                }
                if body.len().saturating_add(n) > max_body {
                    return Err(ReadRequestError::PayloadTooLarge);
                }
                body.extend_from_slice(&buf[..n]);
                remaining -= n;
            }
            Ok(())
        })
        .await
        .map_err(|_| ReadRequestError::Io)??;
    }

    Ok(body)
}

#[async_trait::async_trait]
trait BoundedLineRead {
    async fn read_line_bounded(&mut self, buf: &mut String, max_bytes: usize) -> std::io::Result<usize>;
}

#[async_trait::async_trait]
impl<R: tokio::io::AsyncBufRead + Unpin + Send> BoundedLineRead for R {
    async fn read_line_bounded(&mut self, buf: &mut String, max_bytes: usize) -> std::io::Result<usize> {
        let mut raw = Vec::new();
        loop {
            let available = tokio::io::AsyncBufReadExt::fill_buf(self).await?;
            if available.is_empty() {
                break;
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if raw.len() + take > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "line exceeds bound",
                    ));
                }
                raw.extend_from_slice(&available[..take]);
                tokio::io::AsyncBufReadExt::consume(self, take);
                break;
            }
            if raw.len() + available.len() > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "line exceeds bound",
                ));
            }
            raw.extend_from_slice(available);
            let len = available.len();
            tokio::io::AsyncBufReadExt::consume(self, len);
        }
        let len = raw.len();
        if len == 0 {
            return Ok(0);
        }
        let s = String::from_utf8(raw)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 header"))?;
        buf.push_str(&s);
        Ok(len)
    }
}

struct HttpResponse {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
    is_api: bool,
    is_html: bool,
    set_cookie: Option<String>,
    extra_headers: Vec<(String, String)>,
}

impl HttpResponse {
    fn json(status: &'static str, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            body: value.to_string().into_bytes(),
            is_api: true,
            is_html: false,
            set_cookie: None,
            extra_headers: Vec::new(),
        }
    }

    fn static_asset(content_type: &'static str, body: &'static [u8], is_html: bool) -> Self {
        Self {
            status: "200 OK",
            content_type,
            body: body.to_vec(),
            is_api: false,
            is_html,
            set_cookie: None,
            extra_headers: Vec::new(),
        }
    }
}

async fn write_json_error(
    stream: &mut TcpStream,
    status: &'static str,
    msg: &str,
    is_api: bool,
) -> std::io::Result<()> {
    let body = json!({ "error": msg }).to_string();
    let res = write_simple_response(
        stream,
        status,
        "application/json; charset=utf-8",
        body.as_bytes(),
        is_api,
        false,
        None,
    )
    .await;
    if res.is_ok() {
        lingering_close_tcp(stream).await;
    }
    res
}

async fn write_simple_response<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    content_type: &str,
    body: &[u8],
    is_api: bool,
    is_html: bool,
    set_cookie: Option<&str>,
) -> std::io::Result<()> {
    write_http_response(w, status, content_type, body, is_api, is_html, set_cookie, &[]).await
}

#[allow(clippy::too_many_arguments)]
async fn write_http_response<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    status: &str,
    content_type: &str,
    body: &[u8],
    is_api: bool,
    is_html: bool,
    set_cookie: Option<&str>,
    extra_headers: &[(String, String)],
) -> std::io::Result<()> {
    let is_304 = status.starts_with("304 ");
    let mut head = format!("HTTP/1.1 {status}\r\n");
    if !is_304 {
        head.push_str(&format!(
            "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str(
        "X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n",
    );
    if is_api {
        head.push_str("Cache-Control: no-store\r\n");
    }
    if is_html {
        head.push_str(&format!("Content-Security-Policy: {CSP_HTML}\r\n"));
    }
    if let Some(cookie) = set_cookie {
        head.push_str(&format!("Set-Cookie: {cookie}\r\n"));
    }
    for (k, v) in extra_headers {
        if !k.is_empty()
            && !k.bytes().any(|b| b <= 0x20 || b >= 0x7f || b == b':')
            && !v.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
        {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("Connection: close\r\n\r\n");
    w.write_all(head.as_bytes()).await?;
    if !is_304 && !body.is_empty() {
        w.write_all(body).await?;
    }
    w.flush().await
}

async fn dispatch_request(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if req.path == QR_LINK_PATH {
        let (status, html) = handle_qr_link(
            &state.runtime.ctx.screensaver,
            &req.method,
            &req.query,
            req.headers.iter().find(|(key, _)| key == "content-type")
                .map_or("", |(_, value)| value.as_str()),
            &req.body,
        ).await;
        return HttpResponse {
            status,
            content_type: "text/html; charset=utf-8",
            body: html.into_bytes(),
            is_api: true, // The response contains a short-lived authorization secret.
            is_html: true,
            set_cookie: None,
            extra_headers: Vec::new(),
        };
    }

    // 1. Static PWA assets (no auth required)
    if req.method == "GET" || req.method == "HEAD" {
        let mut static_resp = match req.path.as_str() {
            "/" | "/index.html" => {
                let mut resp = HttpResponse::static_asset(
                    "text/html; charset=utf-8",
                    INDEX_HTML.as_bytes(),
                    true,
                );
                if let Some(bearer) = extract_bearer_token(&req.headers)
                    && state.authenticate_token(&bearer).is_some()
                {
                    resp.set_cookie = Some(build_session_cookie(&bearer, is_loopback_https_proxy(req, peer)));
                }
                Some(resp)
            }
            "/app.css" => Some(HttpResponse::static_asset(
                "text/css; charset=utf-8",
                APP_CSS.as_bytes(),
                false,
            )),
            "/app.js" => Some(HttpResponse::static_asset(
                "application/javascript; charset=utf-8",
                APP_JS.as_bytes(),
                false,
            )),
            "/manifest.json" => Some(HttpResponse::static_asset(
                "application/manifest+json; charset=utf-8",
                MANIFEST_JSON.as_bytes(),
                false,
            )),
            "/icon.svg" => Some(HttpResponse::static_asset(
                "image/svg+xml; charset=utf-8",
                ICON_SVG.as_bytes(),
                false,
            )),
            "/favicon.ico" => Some(HttpResponse::static_asset(
                "image/x-icon",
                FAVICON_ICO,
                false,
            )),
            "/apple-touch-icon.png" => Some(HttpResponse::static_asset(
                "image/png",
                APPLE_TOUCH_ICON_PNG,
                false,
            )),
            "/icon-192.png" => Some(HttpResponse::static_asset(
                "image/png",
                ICON_192_PNG,
                false,
            )),
            "/icon-512.png" => Some(HttpResponse::static_asset(
                "image/png",
                ICON_512_PNG,
                false,
            )),
            _ => None,
        };
        if let Some(mut resp) = static_resp.take() {
            if req.method == "HEAD" {
                resp.body.clear();
            }
            return resp;
        }
    }

    record_observed_tailnet_origin(state, req, peer);

    let caller_token = extract_auth_token(&req.headers);
    let authenticated_device = caller_token
        .as_deref()
        .and_then(|tok| state.authenticate_token(tok));

    // 2. Public API endpoints (info & pairing)
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/info") => {
            let mut body = json!({
                "name": state.config.friendly_name,
                "unit_id": state.runtime.ctx.family_link.unit_id(),
                "friendly_url": state.friendly_url,
                "version": env!("CARGO_PKG_VERSION"),
                "git_sha": crate::build_git_sha(),
                "paired": authenticated_device.is_some(),
                "role": authenticated_device.as_ref().map(|d| d.role),
                "capabilities": {
                    "photos": true,
                    "photo_focal": true,
                    "state_stream": true,
                    "photo_metadata": true,
                    "oauth": true,
                    "tools": true,
                    "backup": true,
                    "family": true,
                    "linked_units": true,
                    "home_assistant": true,
                },
            });
            if authenticated_device.is_some() {
                body["endpoints"] = json!(collect_direct_endpoints(state));
            }
            return HttpResponse::json("200 OK", body);
        }
        ("POST", "/api/pair/claim") => {
            return handle_pair_claim(state, req, peer).await;
        }
        ("POST", "/api/pair/request") => {
            return handle_pair_request(state, req, peer).await;
        }
        ("GET", "/api/pair/status") => {
            return handle_pair_status(state, req, peer).await;
        }
        ("POST", "/api/link/accept") => {
            return handle_link_accept(state, req, peer).await;
        }
        ("GET", "/api/ha/oauth/callback") => {
            return handle_ha_oauth_callback(state, req).await;
        }
        _ => {}
    }

    // 3. Fail-closed auth gate on all remaining /api/* routes
    if !req.path.starts_with("/api/") {
        return HttpResponse::json("404 Not Found", json!({ "error": "not found" }));
    }

    // Scoped peer-to-peer Family Link endpoints: authenticate ONLY via per-peer bearer tokens
    // (`FamilyLinkService::authenticate_peer_token`). Peer tokens are NEVER accepted on any
    // paired-phone admin route below.
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/link/ha") => return handle_ha_flock_update(state, req, peer).await,
        ("POST", "/api/link/ai-auth") => return handle_ai_auth_flock_update(state, req, peer).await,
        ("POST", "/api/link/ai-auth/refresh") => {
            return handle_ai_auth_flock_refresh(state, req, peer).await;
        }
        ("GET", "/api/link/feed") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_feed(state, &auth_peer);
        }
        ("GET", "/api/link/photo") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_photo(state, req, &auth_peer).await;
        }
        ("POST", "/api/link/note") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_note(state, req, &auth_peer);
        }
        ("POST", "/api/link/wake-bid") => {
            let Some(linked) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json("401 Unauthorized", json!({"error": "peer authentication required"}));
            };
            let Ok(bid) = serde_json::from_slice::<PeerWakeBid>(&req.body) else {
                return HttpResponse::json("400 Bad Request", json!({"error": "invalid wake bid"}));
            };
            let ctx = &state.runtime.ctx;
            let local = ctx.family_link.unit_id();
            if linked.scope != LinkScope::SameHome || linked.unit_id != bid.device_id || local == bid.device_id {
                return HttpResponse::json("403 Forbidden", json!({"error": "same-home unit required"}));
            }
            let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
            if !bid.valid_for(&linked.unit_id) || now.abs_diff(bid.detected_at_unix_ms) > WAKE_BID_WINDOW_MS {
                return HttpResponse::json("400 Bad Request", json!({"error": "invalid or stale wake bid"}));
            }
            let reply = ctx.wake_arbitration.decide_peer_wake(&local, &bid);
            let accepted = reply.winner_device_id == bid.device_id;
            log::info!(event = "peer_wake_bid", accepted; "decided display wake bid");
            return HttpResponse::json("200 OK", json!(reply));
        }
        ("POST", "/api/link/focus") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_focus(state, req, &auth_peer).await;
        }
        ("POST", "/api/link/media-transfer") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_media_transfer(state, req, &auth_peer).await;
        }
        ("POST", "/api/link/youtube-policy") => {
            let Some(auth_peer) = authenticate_peer_bearer(state, req) else {
                return HttpResponse::json(
                    "401 Unauthorized",
                    json!({ "error": "peer authentication required" }),
                );
            };
            return handle_link_youtube_policy(state, req, &auth_peer);
        }
        _ => {}
    }

    // Scoped read-only backup pull endpoint: accepts EITHER Owner paired session OR pull token.
    // Pull tokens are NEVER accepted on any other route.
    if req.method == "GET" && req.path == "/api/backup/latest" {
        if let Some(dev) = authenticated_device {
            if dev.role != DeviceRole::Owner {
                return HttpResponse::json("403 Forbidden", json!({ "error": "owner role required" }));
            }
            return handle_backup_latest(state, req).await;
        }
        let pull_authorized = extract_bearer_token(&req.headers).is_some_and(|tok| {
            !tok.bytes().any(|b| b.is_ascii_control())
                && backup::verify_pull_token(&state.config.state_dir, &tok)
        });
        if !pull_authorized {
            return HttpResponse::json("401 Unauthorized", json!({ "error": "authentication required" }));
        }
        return handle_backup_latest(state, req).await;
    }

    let Some(device) = authenticated_device else {
        return HttpResponse::json("401 Unauthorized", json!({ "error": "authentication required" }));
    };

    if is_owner_only_route(&req.method, &req.path) && device.role != DeviceRole::Owner {
        return HttpResponse::json("403 Forbidden", json!({ "error": "owner role required" }));
    }

    // 4. Authenticated API routes
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/state") => handle_get_state(state, &device).await,
        ("POST", "/api/voice/claim") => handle_voice_claim(state, req, &device),
        ("GET", "/api/mobile/sync-bundle") => handle_mobile_sync_bundle(state),
        ("POST", "/api/tool" | "/api/settings" | "/api/volume" | "/api/brightness") => {
            handle_post_tool(state, req, &device).await
        }
        ("GET", "/api/family/events") => handle_family_events_list(state),
        ("POST", "/api/family/events") => handle_family_events_add(state, req),
        ("DELETE", "/api/family/events") => handle_family_events_delete(state, req),
        ("POST", "/api/events/sync") => handle_events_sync(state, req),
        ("GET", "/api/family/notes") => handle_family_notes_list(state),
        ("POST", "/api/family/notes/send") => handle_family_notes_send(state, req).await,
        ("POST", "/api/family/notes/dismiss") => handle_family_notes_dismiss(state, req),
        ("GET", "/api/link/peers") => handle_link_peers_list(state),
        ("POST", "/api/link/invite") => handle_link_invite(state, req, peer),
        ("POST", "/api/link/join") => handle_link_join(state, req, peer).await,
        ("POST", "/api/link/update") => handle_link_update(state, req),
        ("POST", "/api/link/sync") => handle_link_sync(state, req).await,
        ("DELETE", "/api/link/peer") => handle_link_peer_delete(state, req),
        ("POST", "/api/link/shared-albums") => handle_link_shared_albums(state, req),
        ("GET", "/api/backup/status") => handle_backup_status(state, req, peer).await,
        ("POST", "/api/backup/recovery-key") => handle_backup_recovery_key(state, req).await,
        ("POST", "/api/backup/pull-token") => handle_backup_pull_token(state, req, peer).await,
        ("POST", "/api/backup/restore") => handle_backup_restore(state, req).await,
        ("GET", "/api/voice-memory") => {
            let runtime = state.runtime.clone();
            let principal = device.voice_owner.clone();
            match tokio::task::spawn_blocking(move || voice_memory_status(&runtime, &principal))
                .await
            {
                Ok(status) => HttpResponse::json("200 OK", status),
                Err(_) => HttpResponse::json(
                    "503 Service Unavailable",
                    json!({ "error": "Voice memory settings are unavailable." }),
                ),
            }
        }
        ("POST", "/api/voice-memory") => handle_voice_memory(state, req, &device).await,
        ("GET", "/api/pair/devices") => {
            let devices = state.paired_device_summaries();
            HttpResponse::json("200 OK", json!({ "devices": devices }))
        }
        ("POST", "/api/pair/devices/name") => handle_pair_device_name(state, req, &device),
        ("POST", "/api/pair/devices/role") => handle_pair_device_role(state, req),
        ("DELETE", "/api/pair/devices") => {
            let params = parse_query(&req.query);
            let Some(id) = params.get("id").map(String::as_str).filter(|s| !s.is_empty()) else {
                return HttpResponse::json("400 Bad Request", json!({ "error": "missing id" }));
            };
            if device.role != DeviceRole::Owner && id != device.id {
                return HttpResponse::json(
                    "403 Forbidden",
                    json!({ "error": "owner role required to remove other devices" }),
                );
            }
            match state.revoke_device_checked(id) {
                Ok(Ok((Some(owner), remaining))) => {
                    let runtime = state.runtime.clone();
                    let forget = tokio::task::spawn_blocking(move || {
                        runtime.ctx.voice_memory.consent_step(&owner, "forget_me")
                    })
                    .await;
                    if remaining == 0 {
                        let state_dir = state.config.state_dir.clone();
                        let st = Arc::clone(state);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = backup::lock_recovery_key_and_revoke_pull_token(&state_dir);
                            st.wipe_youtube_private_state();
                        })
                        .await;
                    }
                    state.mark_ui_dirty();
                    let pull_token_configured =
                        backup::pull_token_configured(&state.config.state_dir);
                    let linked_peer_count =
                        state.runtime.ctx.family_link.list_peers_redacted().len();
                    match forget {
                        Ok(Ok(())) => HttpResponse::json(
                            "200 OK",
                            json!({
                                "revoked": true,
                                "id": id,
                                "pull_token_configured": pull_token_configured,
                                "linked_peer_count": linked_peer_count,
                            }),
                        ),
                        Ok(Err(e)) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
                        Err(_) => HttpResponse::json(
                            "500 Internal Server Error",
                            json!({ "error": "voice memory cleanup failed" }),
                        ),
                    }
                }
                Ok(Ok((None, _))) => {
                    HttpResponse::json("404 Not Found", json!({ "error": "device not found" }))
                }
                Ok(Err(msg)) => HttpResponse::json("409 Conflict", json!({ "error": msg })),
                Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
            }
        }
        ("GET", "/api/photos/albums") => {
            let res = state
                .runtime
                .invoke(CallerPrincipal::TouchUi, "screensaver.status", json!({}))
                .await;
            if res.ok {
                let albums = res.output.get("albums").cloned().unwrap_or_else(|| json!([]));
                let selected_albums = res
                    .output
                    .get("selected_albums")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                HttpResponse::json(
                    "200 OK",
                    json!({
                        "albums": albums,
                        "selected_albums": selected_albums,
                        "status": res.output,
                    }),
                )
            } else {
                HttpResponse::json("500 Internal Server Error", res.output)
            }
        }
        ("GET", "/api/photos/synced") => handle_photos_synced(state, req).await,
        ("GET", "/api/photos/thumb") => handle_photos_thumb(state, req).await,
        ("GET", "/api/sounds/requests") => sounds::list(state),
        ("POST", "/api/sounds/requests/decision") => sounds::decide(state, req).await,
        ("POST", "/api/sounds/publish") => sounds::publish(state, req).await,
        ("GET", "/api/sounds/thumb") => handle_sound_thumb(state, req).await,
        ("POST", "/api/photos/upload") => handle_photos_upload(state, req).await,
        ("POST", "/api/photos/metadata") => handle_photos_metadata(state, req).await,
        ("POST", "/api/photos/focal") => handle_photos_focal(state, req).await,
        ("DELETE", "/api/photos/upload") => handle_photos_delete(state, req).await,
        ("GET", "/api/auth/status") => {
            let status = build_auth_status(&state.ai_auth_path);
            HttpResponse::json("200 OK", status)
        }
        ("POST", "/api/auth/provider") => handle_auth_provider(state, req).await,
        ("POST", "/api/auth/oauth/start") => handle_auth_oauth_start(state, req).await,
        ("POST", "/api/auth/oauth/exchange") => handle_auth_oauth_exchange(state, req).await,
        ("POST", "/api/auth/codex/device/start") => handle_auth_codex_device_start(state).await,
        ("POST", "/api/auth/codex/device/poll") => handle_auth_codex_device_poll(state).await,
        ("POST", "/api/auth/xai/device/start") => handle_auth_xai_device_start(state).await,
        ("POST", "/api/auth/xai/device/poll") => handle_auth_xai_device_poll(state).await,
        ("POST", "/api/auth/voice-provider") => handle_auth_voice_provider(state, req).await,
        ("GET", "/api/ai/config") => HttpResponse::json("200 OK", build_ai_config_snapshot(state)),
        ("POST", "/api/ai/local-server") => handle_ai_local_server(state, req).await,
        ("POST", "/api/ai/voice") => handle_ai_voice(state, req).await,
        ("POST", "/api/ai/system2") => handle_ai_system2(state, req).await,
        ("POST", "/api/ai/probe") => handle_ai_probe(state, req).await,
        ("GET", "/api/usage") => {
            HttpResponse::json("200 OK", json!(state.runtime.ctx.api_usage.summary()))
        }
        ("GET", "/api/logs") => handle_get_logs(state, req).await,
        ("POST", "/api/usage/budget") => handle_usage_budget(state, req).await,
        ("GET", "/api/ha/status") => HttpResponse::json("200 OK", build_ha_status(state)),
        ("POST", "/api/ha/oauth/start") => handle_ha_oauth_start(state, req, peer, &device.id).await,
        ("POST", "/api/ha/connect") => handle_ha_connect(state, req, &device.id).await,
        ("POST", "/api/ha/disconnect") => handle_ha_disconnect(state, &device.id).await,
        ("POST", "/api/music/link/start") => handle_music_link_start(state, req, &device.id).await,
        ("POST", "/api/music/link/finish") => handle_music_link_finish(state, req, &device.id).await,
        ("GET", "/api/youtube/policy") => handle_youtube_policy_get(state),
        ("POST", "/api/youtube/policy") => handle_youtube_policy_post(state, req).await,
        ("GET", "/api/youtube/lounge") => handle_youtube_lounge_get(state),
        ("POST", "/api/youtube/play") => handle_youtube_play_post(state, req, &device).await,
        ("GET", "/api/music/pinned") => handle_music_pinned_list(state),
        ("POST", "/api/music/pinned") => handle_music_pinned_add(state, req).await,
        ("DELETE", "/api/music/pinned") => handle_music_pinned_delete(state, req),
        _ => HttpResponse::json("404 Not Found", json!({ "error": "not found" })),
    }
}

fn is_ios_native(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .find(|(k, _)| k == "x-quack-client")
        .is_some_and(|(_, v)| v.trim().eq_ignore_ascii_case("ios-native"))
}

fn is_loopback_https_proxy(req: &ParsedRequest, peer: SocketAddr) -> bool {
    peer.ip().is_loopback()
        && req
            .headers
            .iter()
            .find(|(k, _)| k == "x-forwarded-proto")
            .is_some_and(|(_, v)| v.trim().eq_ignore_ascii_case("https"))
}

fn build_session_cookie(token: &str, secure: bool) -> String {
    if secure {
        format!(
            "quack_companion={token}; HttpOnly; SameSite=Strict; Secure; Path=/; Max-Age={SESSION_MAX_AGE_SECS}"
        )
    } else {
        format!(
            "quack_companion={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_MAX_AGE_SECS}"
        )
    }
}

fn parse_accept_language_q(raw: &str) -> Option<f32> {
    let q = raw.trim().parse::<f32>().ok()?;
    if !q.is_finite() || q <= 0.0 || q > 1.0 {
        return None;
    }
    Some(q)
}

/// Parse HTTP `Accept-Language` header(s) into normalized ISO-639 codes sorted by q-weight
/// descending (preserving original order on ties, ignoring `*` and `q=0`, capped at 4).
fn parse_accept_language(headers: &[(String, String)]) -> Vec<String> {
    let mut weighted: Vec<(f32, String)> = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("accept-language") {
            continue;
        }
        for part in value.split(',') {
            let mut segments = part.split(';');
            let Some(raw_tag) = segments.next().map(str::trim) else {
                continue;
            };
            if raw_tag.is_empty() || raw_tag == "*" {
                continue;
            }
            let mut q = 1.0f32;
            let mut valid = true;
            for param in segments {
                let param = param.trim();
                if let Some((k, v)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    match parse_accept_language_q(v) {
                        Some(parsed) => q = parsed,
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
            }
            if !valid {
                continue;
            }
            let norm = normalize_lang_tag(raw_tag);
            if !norm.is_empty() {
                weighted.push((q, norm));
            }
        }
    }
    weighted.sort_by(|a, b| b.0.total_cmp(&a.0));
    normalize_lang_list(weighted.into_iter().map(|(_, tag)| tag))
}

/// Extract normalized setup-device languages from pairing JSON (`preferred_languages` / `languages`)
/// and supplement/fallback with the HTTP `Accept-Language` header when `<= 1` normalized entry is present.
fn extract_pairing_languages(payload: &Value, headers: &[(String, String)]) -> Vec<String> {
    let mut raw: Vec<&str> = Vec::new();
    for key in ["preferred_languages", "languages"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    raw.push(s);
                }
            }
        }
    }
    let mut normalized = normalize_lang_list(raw);
    if normalized.len() <= 1 {
        let from_header = parse_accept_language(headers);
        if !from_header.is_empty() {
            normalized = normalize_lang_list(normalized.into_iter().chain(from_header));
        }
    }
    normalized
}

fn extract_pairing_time_zone(payload: &Value) -> String {
    payload
        .get("time_zone")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s, 64).trim().to_string())
        .unwrap_or_default()
}

fn compute_suggested_language(time_zone: &str, locale: &LocaleConfig) -> Value {
    let norm = locale.normalized();
    if norm.spoken_languages.len() >= MAX_SPOKEN_LANGUAGES {
        return Value::Null;
    }
    match suggested_region_language(time_zone) {
        Some((code, label)) if !norm.spoken_languages.iter().any(|lang| lang == code) => {
            json!({ "code": code, "label": label })
        }
        _ => Value::Null,
    }
}

async fn handle_pair_claim(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if state.is_pair_rate_limited(peer.ip()) {
        return HttpResponse::json(
            "429 Too Many Requests",
            json!({ "error": "too many pairing attempts; try again later" }),
        );
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        state.record_pair_failure(peer.ip());
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let device_name = payload
        .get("device_name")
        .and_then(Value::as_str)
        .unwrap_or("Companion Device");
    let ios_native = is_ios_native(&req.headers);
    let client_kind = if ios_native {
        "ios"
    } else {
        payload
            .get("client_kind")
            .and_then(Value::as_str)
            .unwrap_or("web")
    };
    let display_name = match pairing_display_name(&payload) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let languages = extract_pairing_languages(&payload, &req.headers);
    let time_zone = extract_pairing_time_zone(&payload);

    let now = now_epoch_u64();
    let valid = {
        let mut guard = state.qr_pairing.lock().unwrap();
        let matched = guard
            .as_ref()
            .is_some_and(|q| now < q.expires_at && !code.is_empty() && constant_time_eq(q.code.as_bytes(), code.as_bytes()));
        if matched {
            // Single-use: invalidate immediately.
            *guard = None;
            true
        } else {
            if guard.as_ref().is_some_and(|q| now >= q.expires_at) {
                *guard = None;
            }
            false
        }
    };

    if !valid {
        state.record_pair_failure(peer.ip());
        return HttpResponse::json("401 Unauthorized", json!({ "error": "invalid or expired pairing code" }));
    }

    let (token, device) = match state.mint_session(device_name, client_kind, display_name) {
        Ok(res) => res,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let suggested_language = state.apply_pairing_locale_and_suggest(
        &languages,
        &time_zone,
        device.role == DeviceRole::Owner,
    );
    state.mark_ui_dirty();

    let mut body = json!({
        "paired": true,
        "device": device,
        "suggested_language": suggested_language,
    });
    if ios_native {
        body["token"] = Value::String(token.clone());
    }
    let mut resp = HttpResponse::json("200 OK", body);
    resp.set_cookie = Some(build_session_cookie(&token, is_loopback_https_proxy(req, peer)));
    resp
}

async fn handle_pair_request(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if state.is_pair_rate_limited(peer.ip()) {
        return HttpResponse::json(
            "429 Too Many Requests",
            json!({ "error": "too many pairing attempts; try again later" }),
        );
    }
    if !state.check_and_record_tap_request(peer.ip()) {
        return HttpResponse::json(
            "429 Too Many Requests",
            json!({ "error": "too many pairing requests; try again later" }),
        );
    }
    let payload: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => {
                state.record_pair_failure(peer.ip());
                return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
            }
        }
    };
    let device_name = sanitize_text(
        payload
            .get("device_name")
            .and_then(Value::as_str)
            .unwrap_or("Companion Device"),
        48,
    )
    .trim()
    .to_string();
    let device_name = if device_name.is_empty() {
        "Companion Device".to_string()
    } else {
        device_name
    };
    let ios_native = is_ios_native(&req.headers);
    let client_kind = if ios_native {
        "ios".to_string()
    } else if payload.get("client_kind").and_then(Value::as_str) == Some("ios") {
        "ios".to_string()
    } else {
        "web".to_string()
    };
    let display_name = match pairing_display_name(&payload) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let languages = extract_pairing_languages(&payload, &req.headers);
    let time_zone = extract_pairing_time_zone(&payload);

    let now = now_epoch_u64();
    let request_id = match csprng_hex(16) {
        Ok(s) => s,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let poll_token = match csprng_hex(16) {
        Ok(s) => s,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let verification_code = match csprng_6digit_code() {
        Ok(c) => c,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let expires_at = now + TAP_PAIR_TTL_SECS;

    {
        let mut guard = state.pending_tap.lock().unwrap();
        if let Some(existing) = guard.as_ref()
            && now < existing.expires_at
            && !existing.denied
        {
            return HttpResponse::json(
                "429 Too Many Requests",
                json!({ "error": "a pairing request is already pending on the display" }),
            );
        }
        *guard = Some(PendingTapInternal {
            display_name,
            request_id: request_id.clone(),
            device_name,
            client_kind,
            languages,
            time_zone,
            verification_code: verification_code.clone(),
            poll_token: poll_token.clone(),
            requester_ip: peer.ip(),
            expires_at,
            approved: false,
            denied: false,
        });
    }
    state.mark_ui_dirty();

    HttpResponse::json(
        "200 OK",
        json!({
            "request_id": request_id,
            "verification_code": verification_code,
            "poll_token": poll_token,
            "expires_at": expires_at,
        }),
    )
}

async fn handle_pair_status(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if state.is_pair_rate_limited(peer.ip()) {
        return HttpResponse::json(
            "429 Too Many Requests",
            json!({ "error": "too many pairing attempts; try again later" }),
        );
    }
    let params = parse_query(&req.query);
    let id = params.get("id").map(String::as_str).unwrap_or("");
    let poll = params.get("poll").map(String::as_str).unwrap_or("");
    if id.is_empty() || poll.is_empty() {
        state.record_pair_failure(peer.ip());
        return HttpResponse::json("401 Unauthorized", json!({ "error": "missing id or poll token" }));
    }

    let now = now_epoch_u64();
    enum PollOutcome {
        Invalid,
        Expired,
        Denied,
        Pending(u64),
        Approved {
            display_name: Option<String>,
            device_name: String,
            client_kind: String,
            languages: Vec<String>,
            time_zone: String,
        },
    }

    let outcome = {
        let mut guard = state.pending_tap.lock().unwrap();
        match guard.as_ref() {
            None => PollOutcome::Invalid,
            Some(entry) => {
                let id_ok = constant_time_eq(entry.request_id.as_bytes(), id.as_bytes());
                let poll_ok = constant_time_eq(entry.poll_token.as_bytes(), poll.as_bytes());
                if !id_ok || !poll_ok {
                    PollOutcome::Invalid
                } else if now >= entry.expires_at {
                    *guard = None;
                    PollOutcome::Expired
                } else if entry.denied {
                    *guard = None;
                    PollOutcome::Denied
                } else if entry.approved {
                    let info = PollOutcome::Approved {
                        display_name: entry.display_name.clone(),
                        device_name: entry.device_name.clone(),
                        client_kind: entry.client_kind.clone(),
                        languages: entry.languages.clone(),
                        time_zone: entry.time_zone.clone(),
                    };
                    *guard = None;
                    info
                } else {
                    PollOutcome::Pending(entry.expires_at)
                }
            }
        }
    };

    match outcome {
        PollOutcome::Invalid => {
            state.record_pair_failure(peer.ip());
            HttpResponse::json("401 Unauthorized", json!({ "error": "invalid pairing status request" }))
        }
        PollOutcome::Expired => {
            state.mark_ui_dirty();
            HttpResponse::json("410 Gone", json!({ "status": "expired", "error": "pairing request expired" }))
        }
        PollOutcome::Denied => {
            state.mark_ui_dirty();
            HttpResponse::json("403 Forbidden", json!({ "status": "denied", "error": "pairing denied" }))
        }
        PollOutcome::Pending(expires_at) => {
            HttpResponse::json("200 OK", json!({ "status": "pending", "expires_at": expires_at }))
        }
        PollOutcome::Approved {
            display_name,
            device_name,
            client_kind,
            mut languages,
            time_zone,
        } => {
            let ios_native = is_ios_native(&req.headers);
            let effective_kind = if ios_native { "ios" } else { client_kind.as_str() };
            let (token, device) = match state.mint_session(&device_name, effective_kind, display_name) {
                Ok(r) => r,
                Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
            };
            if languages.len() <= 1 {
                let from_poll_header = parse_accept_language(&req.headers);
                if !from_poll_header.is_empty() {
                    languages = normalize_lang_list(languages.into_iter().chain(from_poll_header));
                }
            }
            let suggested_language = state.apply_pairing_locale_and_suggest(
                &languages,
                &time_zone,
                device.role == DeviceRole::Owner,
            );
            state.mark_ui_dirty();
            let mut body = json!({
                "status": "approved",
                "paired": true,
                "device": device,
                "suggested_language": suggested_language,
            });
            if ios_native {
                body["token"] = Value::String(token.clone());
            }
            let mut resp = HttpResponse::json("200 OK", body);
            resp.set_cookie = Some(build_session_cookie(&token, is_loopback_https_proxy(req, peer)));
            resp
        }
    }
}

/// Only a direct connection to the room can participate in voice arbitration.
fn is_direct_voice_lan(peer: IpAddr, local: IpAddr, headers: &[(String, String)]) -> bool {
    if headers.iter().any(|(k, _)| k == "forwarded" || k.starts_with("x-forwarded-")) {
        return false;
    }
    match peer.to_canonical() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            // Tailscale peers use a ULA prefix; it is not an on-link home address.
            if segments[..3] == [0xfd7a, 0x115c, 0xa1e0] {
                return false;
            }
            ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local()
                || matches!(local, IpAddr::V6(addr) if ip.segments()[..4] == addr.segments()[..4])
        }
    }
}

fn handle_voice_claim(state: &CompanionState, req: &ParsedRequest, device: &AuthenticatedDevice) -> HttpResponse {
    let Ok(claim) = serde_json::from_slice::<crate::VoiceClaimRequest>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid voice claim" }));
    };
    let Ok(id) = uuid::Uuid::parse_str(&claim.turn_id) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid turn ID" }));
    };
    let granted = state.runtime.ctx.wake_arbitration.apply_claim(&device.id, id, claim.action);
    if claim.action == crate::VoiceClaimAction::Acquire {
        log::info!(event = "voice_claim", granted; "paired voice turn admission");
    }
    HttpResponse::json("200 OK", json!(crate::VoiceClaimReply { granted }))
}

fn handle_mobile_sync_bundle(state: &Arc<CompanionState>) -> HttpResponse {
    let ctx = &state.runtime.ctx;
    let locale = ctx.locale();
    let voice_name = crate::voice::DEFAULT_GEMINI_LIVE_VOICE.to_string();
    let home_entities = ctx
        .voice_visible_home_entities(ctx.cached_home_entities())
        .into_iter()
        .take(crate::tools::MAX_PROMPT_HOME_ENTITIES)
        .map(|e| crate::mobile_priority::SyncedHomeEntity {
            area_name: e
                .attributes
                .get("area_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            entity_id: e.entity_id,
            friendly_name: e.friendly_name,
            state: e.state,
        })
        .collect();
    let household_memory_facts = ctx
        .memory
        .top_facts(32)
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.text)
        .collect();
    let active_timers = ctx
        .timers
        .list()
        .into_iter()
        .map(|t| crate::mobile_priority::SyncedTimerSummary {
            paused: t.paused_remaining_secs.is_some(),
            remaining_secs: t.remaining_secs(),
            id: t.id,
            label: t.label,
        })
        .collect();
    let wake_phase = ctx.wake_arbitration.phase();
    let synced_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let bundle = crate::mobile_priority::MobileSyncBundle {
        schema_version: 1,
        unit_id: ctx.family_link.unit_id().to_string(),
        friendly_name: state.config.friendly_name.clone(),
        room: ctx.room.clone(),
        ui_language: locale.ui_language,
        spoken_languages: locale.spoken_languages,
        voice_name,
        home_assistant_connected: ctx.has_home_adapter(),
        home_entities,
        household_memory_facts,
        active_timers,
        wake_phase,
        synced_at_unix_ms,
    };
    HttpResponse::json("200 OK", serde_json::to_value(bundle).unwrap_or_default())
}

async fn handle_get_state(
    state: &Arc<CompanionState>,
    device: &AuthenticatedDevice,
) -> HttpResponse {
    let rt = &state.runtime;
    let memory_rt = rt.clone();
    let principal = device.voice_owner.clone();
    let (
        device_status,
        settings,
        focus,
        screensaver,
        timers,
        music,
        wake,
        voice_memory,
    ) = tokio::join!(
        rt.invoke(CallerPrincipal::TouchUi, "device.status", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "settings.get", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "focus.get", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "screensaver.status", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "timer.list", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "music.status", json!({})),
        rt.invoke(CallerPrincipal::TouchUi, "wake.list", json!({})),
        tokio::task::spawn_blocking(move || voice_memory_status(&memory_rt, &principal)),
    );
    let is_owner = device.role == DeviceRole::Owner;
    let auth = if is_owner {
        build_auth_status(&state.ai_auth_path)
    } else {
        build_auth_status_redacted(&state.ai_auth_path)
    };
    let ai_config_val = if is_owner {
        build_ai_config_snapshot(state)
    } else {
        Value::Null
    };
    let api_usage_val = if is_owner {
        json!(state.runtime.ctx.api_usage.summary())
    } else {
        Value::Null
    };
    let home_assistant = if is_owner {
        build_ha_status(state)
    } else {
        build_ha_status_redacted(state)
    };
    let paired_devices = state.paired_device_summaries();
    let current = paired_devices.iter().find(|d| d.id == device.id);
    let fl = &state.runtime.ctx.family_link;
    let today = Local::now().date_naive();
    let now_unix = now_epoch_u64();

    let endpoints = collect_direct_endpoints(state);

    HttpResponse::json(
        "200 OK",
        json!({
            "unit": {
                "name": state.config.friendly_name,
                "unit_id": fl.unit_id(),
                "friendly_url": state.friendly_url,
                "version": env!("CARGO_PKG_VERSION"),
                "git_sha": crate::build_git_sha(),
                "endpoints": endpoints,
            },
            "device": device_status.output,
            "settings": settings.output,
            "focus": focus.output,
            "screensaver": screensaver.output,
            "timers": timers.output,
            "music": music.output,
            "sound_request_count": if device.role == DeviceRole::Owner {
                rt.ctx.sound_requests.list().ok().map(|requests|requests.len())
            } else { None },
            "active_sound": rt.ctx.sounds.active().map(|sound| json!({
                "pack_id": sound.pack_id,
                "title": sound.title,
            })),
            "wake": wake.output,
            "auth": auth,
            "ai_config": ai_config_val,
            "api_usage": api_usage_val,
            "home_assistant": home_assistant,
            "current_device": {
                "id": device.id,
                "device_name": device.device_name,
                "display_name": current.and_then(|d| d.display_name.as_deref()),
                "display_label": current.map(|d| d.display_label.as_str()).unwrap_or(&device.device_name),
                "role": device.role,
            },
            "paired_devices": paired_devices,
            "voice_memory": voice_memory.unwrap_or_else(|_| json!({ "enabled": false, "room_listening": false, "available": false, "consent": "idle", "private_request": null })),
            "family": {
                "unit_id": fl.unit_id(),
                "unit_name": fl.unit_name(),
                "events": fl.list_events(),
                "upcoming": fl.upcoming_events(today, 90),
                "notes": fl.list_notes(now_unix),
                "peers": fl.list_peers_redacted(),
                "shared_photo_albums": fl.shared_photo_albums(),
            },
        }),
    )
}

fn voice_memory_status(runtime: &QuackRuntime, principal: &str) -> Value {
    let memory = &runtime.ctx.voice_memory;
    json!({ "enabled": memory.enabled(), "room_listening": memory.room_listening(), "available": memory.available(), "consent": memory.consent_status(principal), "private_request": memory.private_request(principal) })
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum VoiceMemoryAction {
    Enable,
    Room,
    Pause,
    Erase,
    Arm,
    Confirm,
    Cancel,
    ForgetMe,
    AllowPrivate,
    DenyPrivate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceMemoryRequest {
    action: VoiceMemoryAction,
    request: Option<String>,
}

async fn handle_voice_memory(
    state: &CompanionState,
    req: &ParsedRequest,
    device: &AuthenticatedDevice,
) -> HttpResponse {
    let mut content_types = req
        .headers
        .iter()
        .filter(|(name, _)| name == "content-type");
    let json_content = content_types.next().is_some_and(|(_, value)| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
    });
    if !json_content || content_types.next().is_some() {
        return HttpResponse::json(
            "415 Unsupported Media Type",
            json!({ "error": "Send voice memory changes as JSON." }),
        );
    }
    let Ok(change) = serde_json::from_slice::<VoiceMemoryRequest>(&req.body) else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "Invalid voice memory action." }),
        );
    };
    if matches!(change.action, VoiceMemoryAction::Erase) && device.role != DeviceRole::Owner {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "owner role required to erase all household voice memory" }),
        );
    }
    let is_private_decision = matches!(
        change.action,
        VoiceMemoryAction::AllowPrivate | VoiceMemoryAction::DenyPrivate
    );
    let is_valid_request = match change.request.as_deref() {
        Some(request) => {
            is_private_decision
                && request.len() == 36
                && uuid::Uuid::parse_str(request).is_ok_and(|uuid| uuid.to_string() == request)
        }
        None => !is_private_decision,
    };
    if !is_valid_request {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "A private memory decision needs its exact request." }),
        );
    }

    let runtime = state.runtime.clone();
    let principal = device.voice_owner.clone();
    match tokio::task::spawn_blocking(move || {
        let memory = &runtime.ctx.voice_memory;
        match change.action {
            VoiceMemoryAction::AllowPrivate | VoiceMemoryAction::DenyPrivate => {
                memory.private_decision(
                    &principal,
                    change.request.as_deref().unwrap_or_default(),
                    matches!(change.action, VoiceMemoryAction::AllowPrivate),
                ).map_err(|_| (
                    "409 Conflict",
                    "This memory request is unavailable or expired.",
                ))?;
            }
            VoiceMemoryAction::ForgetMe => {
                memory.consent_step(&principal, "forget_me").map_err(|_| (
                    "503 Service Unavailable",
                    "Couldn't forget personal voice memory on this display. Try again.",
                ))?;
            }
            VoiceMemoryAction::Arm | VoiceMemoryAction::Confirm | VoiceMemoryAction::Cancel => {
                let action = match change.action {
                    VoiceMemoryAction::Arm => "arm",
                    VoiceMemoryAction::Confirm => "confirm",
                    _ => "cancel",
                };
                memory.consent_step(&principal, action).map_err(|_| (
                    "409 Conflict",
                    "Voice learning couldn't continue. Check its status and try again.",
                ))?;
            }
            VoiceMemoryAction::Enable | VoiceMemoryAction::Room | VoiceMemoryAction::Pause | VoiceMemoryAction::Erase => {
                let action = match change.action {
                    VoiceMemoryAction::Enable => "enable",
                    VoiceMemoryAction::Room => "room",
                    VoiceMemoryAction::Pause => "pause",
                    _ => "erase",
                };
                if action == "enable" && !memory.available() {
                    return Err(("503 Service Unavailable", "Voice learning is unavailable on this display."));
                }
                memory.configure(action).map_err(|_| (
                    "503 Service Unavailable",
                    "Voice memory settings could not be saved. Check its status before trying again.",
                ))?;
            }
        }
        Ok(voice_memory_status(&runtime, &principal))
    })
    .await
    {
        Ok(Ok(status)) => HttpResponse::json("200 OK", status),
        Ok(Err((status, message))) => HttpResponse::json(status, json!({ "error": message })),
        Err(_) => HttpResponse::json(
            "503 Service Unavailable",
            json!({ "error": "Voice memory settings are unavailable." }),
        ),
    }
}

async fn handle_post_tool(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    device: &AuthenticatedDevice,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let payload = match req.path.as_str() {
        "/api/settings" if payload.is_object() => json!({"tool": "settings.patch", "args": payload}),
        "/api/settings" => return HttpResponse::json("400 Bad Request", json!({"error": "invalid settings"})),
        "/api/volume" | "/api/brightness" => {
            let field = req.path.trim_start_matches("/api/");
            let mut args = json!({});
            if let Some(value) = payload.get(field).and_then(Value::as_u64).filter(|v| *v <= 100) {
                args[field] = json!(value);
            } else if payload.get(field).is_some() || field != "volume" || !payload["muted"].is_boolean() {
                return HttpResponse::json("400 Bad Request", json!({"error": "invalid percentage"}));
            }
            if field == "volume" && let Some(muted) = payload.get("muted") {
                if !muted.is_boolean() {
                    return HttpResponse::json("400 Bad Request", json!({"error": "invalid muted"}));
                }
                args["muted"] = muted.clone();
            }
            json!({"tool": "settings.patch", "args": args})
        }
        _ => payload,
    };
    let Some(tool_name) = payload.get("tool").and_then(Value::as_str) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing tool field" }));
    };
    let Some(&canonical_tool) = ALLOWED_COMPANION_TOOLS.iter().find(|&&t| t == tool_name) else {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": format!("tool '{tool_name}' is not allowed via companion") }),
        );
    };
    if OWNER_ONLY_COMPANION_TOOLS.contains(&canonical_tool) && device.role != DeviceRole::Owner {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "owner role required" }),
        );
    }
    let args = payload.get("args").cloned().unwrap_or_else(|| json!({}));
    let touches_voice_prefs = canonical_tool == "settings.patch"
        && {
            let clean = crate::policy::sanitize_json(args.clone(), 2048);
            ["voice_provider", "codex_voice", "xai_voice"]
                .iter()
                .any(|k| args.get(*k).is_some() || clean.get(*k).is_some())
        };
    if canonical_tool == "settings.patch" && device.role != DeviceRole::Owner {
        let clean = crate::policy::sanitize_json(args.clone(), 2048);
        let touches_owner_only = [
            "monthly_budget_usd",
            "monthly_budget_clear",
            "budget_reset_day",
            "image_provider",
            "voice_provider",
            "codex_voice",
            "xai_voice",
            "home_overrides",
        ]
        .iter()
        .any(|k| args.get(*k).is_some() || clean.get(*k).is_some());
        if touches_owner_only {
            return HttpResponse::json(
                "403 Forbidden",
                json!({ "error": "owner role required" }),
            );
        }
    }
    let remove_companion_slug = if canonical_tool == "screensaver.remove_album" {
        args.get("album_id")
            .and_then(Value::as_str)
            .and_then(|id| id.strip_prefix("companion_"))
            .and_then(|slug| validate_album_slug(slug).ok())
    } else {
        None
    };
    let res = state
        .runtime
        .invoke(CallerPrincipal::TouchUi, canonical_tool, args)
        .await;
    if res.ok {
        if matches!(canonical_tool, "settings.patch" | "settings.undo" | "focus.set") {
            state.controls_snapshot(None);
        }
        if touches_voice_prefs {
            let unit_id = state.runtime.ctx.family_link.unit_id();
            {
                let _lock = state.auth_file_lock.lock().unwrap();
                let _ = crate::ai_auth_store::bump_voice_prefs_revision(
                    &state.config.state_dir,
                    &unit_id,
                );
            }
            schedule_ai_auth_flock_sync(state);
        }
        if let Some(slug) = remove_companion_slug {
            let _guard = state.photos_lock.lock().await;
            if let Ok(dir) = canonical_album_dir(&state.photos_root, &slug, false)
                && dir.exists()
            {
                if let Err(err) = std::fs::remove_dir_all(&dir) {
                    tracing::warn!(
                        album_dir = %dir.display(),
                        error = %err,
                        "failed to remove companion album directory"
                    );
                }
            }
        }
        state.mark_ui_dirty();
        HttpResponse::json(
            "200 OK",
            json!({
                "ok": true,
                "tool": res.tool,
                "duration_ms": res.duration_ms,
                "result": res.output,
            }),
        )
    } else {
        HttpResponse::json(
            "400 Bad Request",
            json!({
                "ok": false,
                "tool": res.tool,
                "error": res.output.get("error").cloned().unwrap_or(res.output.clone()),
                "result": res.output,
            }),
        )
    }
}

fn validate_album_slug(raw: &str) -> Result<String, &'static str> {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 48 {
        return Err("album slug must be 1..=48 characters");
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err("album slug may only contain lowercase a-z, 0-9, _ or -");
    }
    Ok(slug.to_string())
}

fn canonical_album_dir(photos_root: &Path, slug: &str, create: bool) -> Result<PathBuf, String> {
    if create {
        std::fs::create_dir_all(photos_root)
            .map_err(|e| format!("create photos root: {e}"))?;
    }
    let root_canon = std::fs::canonicalize(photos_root)
        .map_err(|e| format!("canonicalize photos root: {e}"))?;
    let candidate = photos_root.join(slug);
    if create {
        std::fs::create_dir_all(&candidate)
            .map_err(|e| format!("create album dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700));
        }
    } else if !candidate.exists() {
        return Ok(candidate);
    }
    let album_canon = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("canonicalize album dir: {e}"))?;
    if !album_canon.starts_with(&root_canon) || album_canon == root_canon {
        return Err("album path escaped companion photos root".to_string());
    }
    Ok(album_canon)
}

fn read_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn load_photo_manifest(manifest_path: &Path, album_id: &str, slug: &str) -> Result<CompanionPhotoManifest, String> {
    if !manifest_path.exists() {
        return Ok(CompanionPhotoManifest {
            album_id: album_id.to_string(),
            slug: slug.to_string(),
            assets: Vec::new(),
        });
    }
    let raw = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("read photo manifest: {e}"))?;
    let mut parsed: CompanionPhotoManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("parse photo manifest: {e}"))?;
    parsed.album_id = album_id.to_string();
    parsed.slug = slug.to_string();
    Ok(parsed)
}

async fn handle_photos_synced(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let raw_slug = params.get("album").map(String::as_str).unwrap_or("");
    let slug = match validate_album_slug(raw_slug) {
        Ok(s) => s,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    let album_id = format!("companion_{slug}");

    let _guard = state.photos_lock.lock().await;
    let album_dir = match canonical_album_dir(&state.photos_root, &slug, false) {
        Ok(d) => d,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": e })),
    };
    let manifest_path = album_dir.join("manifest.json");
    match load_photo_manifest(&manifest_path, &album_id, &slug) {
        Ok(mut m) => {
            for entry in &mut m.assets {
                if is_valid_photo_filename(&entry.filename)
                    && let Some(meta_path) =
                        resolve_contained_album_file(&album_dir, &format!("{}.json", entry.filename))
                    && let Ok(raw) = std::fs::read_to_string(&meta_path)
                    && let Ok(meta) = serde_json::from_str::<LocalPhotoMeta>(&raw)
                {
                    let coarse = |s: Option<&str>| s.map(sanitize_coarse_location).filter(|v| !v.is_empty());
                    entry.city = coarse(meta.city.as_deref());
                    entry.country = coarse(meta.country.as_deref());
                    let resolved_label = crate::screensaver::resolve_meta_location(
                        meta.location.as_deref(),
                        meta.location_label.as_deref(),
                        meta.city.as_deref(),
                        meta.country.as_deref(),
                    );
                    entry.location_label = (!resolved_label.is_empty()).then_some(resolved_label);
                    if entry.focal_source.is_none()
                        && let (Some(fx), Some(fy)) = (
                            meta.focal_x.and_then(sanitize_focal_coord),
                            meta.focal_y.and_then(sanitize_focal_coord),
                        )
                    {
                        entry.focal_x = Some(fx);
                        entry.focal_y = Some(fy);
                        entry.focal_source = sanitize_focal_source(meta.focal_source.as_deref())
                            .or_else(|| Some(FOCAL_SOURCE_SALIENCY.to_owned()));
                    }
                }
            }
            HttpResponse::json("200 OK", serde_json::to_value(m).unwrap())
        }
        Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    }
}

fn is_valid_photo_filename(raw_file: &str) -> bool {
    raw_file.len() == 68
        && raw_file.ends_with(".jpg")
        && raw_file[..64]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn resolve_contained_album_file(album_dir: &Path, file_name: &str) -> Option<PathBuf> {
    let candidate = album_dir.join(file_name);
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let canon = std::fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(album_dir) {
        return None;
    }
    Some(canon)
}

fn remove_contained_photo_pair(album_dir: &Path, filename: &str) {
    if !is_valid_photo_filename(filename) {
        return;
    }
    if let Some(img_canon) = resolve_contained_album_file(album_dir, filename) {
        let _ = std::fs::remove_file(img_canon);
    }
    let meta_name = format!("{filename}.json");
    if let Some(meta_canon) = resolve_contained_album_file(album_dir, &meta_name) {
        let _ = std::fs::remove_file(meta_canon);
    }
}

/// Only serve indexed artwork from the installed pack. The browser supplies a catalog ID,
/// never a filename. Browsing an evicted pack must not fetch or rehydrate it.
async fn handle_sound_thumb(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Some(id) = parse_query(&req.query).remove("id") else {
        return HttpResponse::json("400 Bad Request", json!({"error": "missing sound ID"}));
    };
    let runtime = state.runtime.clone();
    let found = tokio::task::spawn_blocking(move || {
        const LIMIT: u64 = 1024 * 1024;
        let record = runtime.ctx.pack_index.get(&id).ok()??;
        let root = runtime.ctx.sounds_pipeline.installed_dir().canonicalize().ok()?;
        let pack = Path::new(record.local_path.as_ref()?).canonicalize().ok()?;
        let thumb = Path::new(record.thumb_path.as_ref()?).canonicalize().ok()?;
        if pack.parent() != Some(root.as_path()) || !thumb.starts_with(&pack) || !thumb.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(thumb).ok()?.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > LIMIT {
            return None;
        }
        crate::screensaver::validate_image_dimensions(&bytes).ok()?;
        let content_type = match image::guess_format(&bytes).ok()? {
            image::ImageFormat::Jpeg => "image/jpeg",
            image::ImageFormat::Png => "image/png",
            image::ImageFormat::WebP => "image/webp",
            _ => return None,
        };
        Some(HttpResponse {
            status: "200 OK",
            content_type,
            body: bytes,
            is_api: false,
            is_html: false,
            set_cookie: None,
            extra_headers: vec![("Cache-Control".into(), "private, no-cache".into())],
        })
    })
    .await;
    found.ok().flatten().unwrap_or_else(|| {
        HttpResponse::json("404 Not Found", json!({"error": "sound cover unavailable"}))
    })
}

async fn handle_photos_thumb(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let raw_slug = params.get("album").map(String::as_str).unwrap_or("");
    let slug = match validate_album_slug(raw_slug) {
        Ok(s) => s,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    let raw_file = params.get("file").map(String::as_str).unwrap_or("");
    if !is_valid_photo_filename(raw_file) {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid photo filename" }));
    }

    let _guard = state.photos_lock.lock().await;
    let album_dir = match canonical_album_dir(&state.photos_root, &slug, false) {
        Ok(d) => d,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": e })),
    };
    let Some(img_path) = resolve_contained_album_file(&album_dir, raw_file) else {
        return HttpResponse::json("404 Not Found", json!({ "error": "photo not found" }));
    };
    match std::fs::read(&img_path) {
        Ok(bytes) => HttpResponse {
            status: "200 OK",
            content_type: "image/jpeg",
            body: bytes,
            is_api: false,
            is_html: false,
            set_cookie: None,
            extra_headers: vec![(
                "Cache-Control".to_string(),
                "private, max-age=3600".to_string(),
            )],
        },
        Err(e) => HttpResponse::json(
            "500 Internal Server Error",
            json!({ "error": format!("read photo: {e}") }),
        ),
    }
}

async fn handle_photos_upload(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    if req.body.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "empty image body" }));
    }
    if req.body.len() > MAX_UPLOAD_BODY {
        return HttpResponse::json("413 Payload Too Large", json!({ "error": "image exceeds 10 MiB limit" }));
    }

    let query_params = parse_query(&req.query);
    let raw_slug = read_header(&req.headers, "x-quack-album")
        .or_else(|| query_params.get("album").map(String::as_str))
        .unwrap_or("companion");
    let slug = match validate_album_slug(raw_slug) {
        Ok(s) => s,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    let album_id = format!("companion_{slug}");
    let raw_label = read_header(&req.headers, "x-quack-album-label-utf8")
        .map(percent_decode_component)
        .or_else(|| {
            query_params
                .get("label")
                .or_else(|| query_params.get("album_label"))
                .cloned()
        })
        .or_else(|| read_header(&req.headers, "x-quack-album-label").map(str::to_string))
        .map(|s| sanitize_text(&s, 64).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| slug.replace(['-', '_'], " "));

    let raw_bytes = req.body.clone();
    let processed = match tokio::task::spawn_blocking(move || {
        process_and_strip_photo(&raw_bytes, DEFAULT_MAX_LONG_EDGE)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            return HttpResponse::json("400 Bad Request", json!({ "error": e.to_string() }));
        }
        Err(e) => {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": format!("image worker: {e}") }));
        }
    };

    let asset_id = read_header(&req.headers, "x-quack-asset-id")
        .map(|s| sanitize_text(s, 96).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| processed.sha256[..24].to_string());
    let taken_at_epoch = read_header(&req.headers, "x-quack-taken-at")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&t| t > 0);
    let city = read_header(&req.headers, "x-quack-city")
        .map(|s| sanitize_text(s, 64).trim().to_string())
        .filter(|s| !s.is_empty());
    let country = read_header(&req.headers, "x-quack-country")
        .map(|s| sanitize_text(s, 64).trim().to_string())
        .filter(|s| !s.is_empty());
    let caption = read_header(&req.headers, "x-quack-caption")
        .map(|s| sanitize_text(s, 240).trim().to_string())
        .filter(|s| !s.is_empty());
    let people: Vec<String> = read_header(&req.headers, "x-quack-people")
        .map(|raw| {
            let trimmed = raw.trim();
            if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
            } else {
                trimmed
                    .split(',')
                    .map(|p| sanitize_text(p, 48).trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            }
        })
        .unwrap_or_default();

    let client_focal = match (
        read_header(&req.headers, "x-quack-focal-x").and_then(parse_focal_header),
        read_header(&req.headers, "x-quack-focal-y").and_then(parse_focal_header),
    ) {
        (Some(fx), Some(fy)) => {
            let src = sanitize_focal_source(read_header(&req.headers, "x-quack-focal-source"))
                .unwrap_or_else(|| FOCAL_SOURCE_MANUAL.to_string());
            Some((fx, fy, src))
        }
        _ => None,
    };
    let (effective_focal_x, effective_focal_y, effective_focal_source) = match &client_focal {
        Some((fx, fy, src)) => (*fx, *fy, src.clone()),
        None => (
            processed.focal_x,
            processed.focal_y,
            FOCAL_SOURCE_SALIENCY.to_string(),
        ),
    };

    let meta = LocalPhotoMeta {
        location: None,
        location_label: None,
        city,
        country,
        taken_at_epoch,
        caption,
        people,
        focal_x: Some(effective_focal_x),
        focal_y: Some(effective_focal_y),
        focal_source: Some(effective_focal_source.clone()),
    };

    let filename = format!("{}.jpg", processed.sha256);
    let _guard = state.photos_lock.lock().await;
    let album_dir = match canonical_album_dir(&state.photos_root, &slug, true) {
        Ok(d) => d,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": e })),
    };
    let img_path = album_dir.join(&filename);
    let meta_path = album_dir.join(format!("{filename}.json"));
    let manifest_path = album_dir.join("manifest.json");

    if let Err(e) = write_file_atomic_0600(&img_path, &processed.jpeg_bytes) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }
    let meta_bytes = match serde_json::to_vec_pretty(&meta) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() })),
    };
    if let Err(e) = write_file_atomic_0600(&meta_path, &meta_bytes) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }

    let mut manifest = match load_photo_manifest(&manifest_path, &album_id, &slug) {
        Ok(m) => m,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let old_filename = manifest
        .assets
        .iter()
        .find(|a| a.asset_id == asset_id)
        .map(|a| a.filename.clone());
    manifest.assets.retain(|a| a.asset_id != asset_id);
    manifest.assets.push(CompanionPhotoManifestEntry {
        asset_id: asset_id.clone(),
        filename: filename.clone(),
        sha256: processed.sha256.clone(),
        uploaded_at: now_epoch_u64(),
        location_label: None,
        city: None,
        country: None,
        focal_x: Some(effective_focal_x),
        focal_y: Some(effective_focal_y),
        focal_source: Some(effective_focal_source.clone()),
    });
    if let Some(prev_file) = old_filename
        && prev_file != filename
        && !manifest.assets.iter().any(|a| a.filename == prev_file)
    {
        remove_contained_photo_pair(&album_dir, &prev_file);
    }

    let manifest_bytes = match serde_json::to_vec_pretty(&manifest) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() })),
    };
    if let Err(e) = write_file_atomic_0600(&manifest_path, &manifest_bytes) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }

    if let Err(e) = state
        .runtime
        .ctx
        .screensaver
        .ensure_companion_local_album(&album_id, &raw_label, album_dir)
    {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() }));
    }
    if let Err(e) = state.runtime.ctx.screensaver.sync_album(&album_id).await {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() }));
    }

    tracing::info!(
        event = "screensaver_photo_focal_saved",
        route = "upload",
        focal_source = effective_focal_source.as_str(),
        client_supplied = client_focal.is_some(),
        "saved companion photo focal metadata"
    );

    state.mark_ui_dirty();
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "album_id": album_id,
            "album_label": raw_label,
            "asset_id": asset_id,
            "filename": filename,
            "sha256": processed.sha256,
            "focal_x": effective_focal_x,
            "focal_y": effective_focal_y,
            "focal_source": effective_focal_source,
        }),
    )
}

#[derive(Debug, Deserialize)]
struct FocalBackfillItem {
    asset_id: String,
    focal_x: f32,
    focal_y: f32,
    #[serde(default)]
    focal_source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FocalBackfillRequest {
    album: String,
    updates: Vec<FocalBackfillItem>,
}

const MAX_FOCAL_BACKFILL_BATCH: usize = 200;

#[derive(Deserialize)]
struct PhotoMetadataBatch {
    album: String,
    updates: Vec<PhotoMetadataUpdate>,
}

#[derive(Deserialize)]
struct PhotoMetadataUpdate {
    file: String,
    city: Option<String>,
    country: Option<String>,
}

async fn handle_photos_metadata(state: &CompanionState, req: &ParsedRequest) -> HttpResponse {
    let Ok(batch) = serde_json::from_slice::<PhotoMetadataBatch>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid metadata batch"}));
    };
    let Ok(slug) = validate_album_slug(&batch.album) else {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid album"}));
    };
    if batch.updates.len() > MAX_FOCAL_BACKFILL_BATCH
        || batch.updates.iter().any(|item| !is_valid_photo_filename(&item.file))
    {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid batch size or filename"}));
    }
    let album_id = format!("companion_{slug}");
    let _guard = state.photos_lock.lock().await;
    let Ok(dir) = canonical_album_dir(&state.photos_root, &slug, false) else {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid album path"}));
    };
    let Some(path) = resolve_contained_album_file(&dir, "manifest.json") else {
        return HttpResponse::json("404 Not Found", json!({"error": "album not found"}));
    };
    let Ok(manifest) = load_photo_manifest(&path, &album_id, &slug) else {
        return HttpResponse::json("500 Internal Server Error", json!({"error": "invalid manifest"}));
    };
    let (mut updated, mut unchanged, mut skipped) = (0usize, 0usize, 0usize);
    let mut location_updates: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    for item in batch.updates {
        if !manifest.assets.iter().any(|a| a.filename == item.file)
            || resolve_contained_album_file(&dir, &item.file).is_none()
        {
            skipped += 1;
            continue;
        }
        let name = format!("{}.json", item.file);
        let path = dir.join(&name);
        // Preserve unknown fields and never replace a malformed or symlinked sidecar.
        let mut meta = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
            _ => {
                let Some(Value::Object(meta)) = resolve_contained_album_file(&dir, &name)
                    .and_then(|p| std::fs::read(p).ok())
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                else {
                    skipped += 1;
                    continue;
                };
                meta
            }
        };
        let mut changed = false;
        for (key, value) in [("city", item.city), ("country", item.country)] {
            if let Some(place) = value.as_deref().map(sanitize_coarse_location)
                && !place.is_empty()
                && meta.get(key).and_then(Value::as_str) != Some(place.as_str())
            {
                meta.insert(key.into(), Value::String(place));
                changed = true;
            }
        }
        if !changed {
            unchanged += 1;
        } else {
            let city = meta.get("city").and_then(Value::as_str).map(str::to_owned);
            let country = meta.get("country").and_then(Value::as_str).map(str::to_owned);
            let resolved_label = crate::screensaver::resolve_meta_location(
                None,
                None,
                city.as_deref(),
                country.as_deref(),
            );
            if !resolved_label.is_empty() {
                meta.insert("location_label".into(), Value::String(resolved_label));
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(&meta)
                && write_file_atomic_0600(&path, &bytes).is_ok()
            {
                updated += 1;
                location_updates.push((album_id.clone(), item.file, city, country));
            } else {
                skipped += 1;
            }
        }
    }
    if !location_updates.is_empty() {
        let _ = state.runtime.ctx.screensaver.update_photo_locations(&location_updates);
    }
    if updated > 0 {
        state.mark_ui_dirty();
    }
    log::info!(event = "screensaver_photo_metadata_backfill", updated, unchanged, skipped;
        "processed photo metadata");
    HttpResponse::json("200 OK", json!({
        "ok": true, "album_id": album_id, "updated": updated, "unchanged": unchanged, "skipped": skipped,
    }))
}

async fn handle_photos_focal(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let payload: FocalBackfillRequest = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": format!("invalid json: {e}") })),
    };
    let slug = match validate_album_slug(&payload.album) {
        Ok(s) => s,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    if payload.updates.len() > MAX_FOCAL_BACKFILL_BATCH {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": format!("too many focal updates (max {MAX_FOCAL_BACKFILL_BATCH})") }),
        );
    }
    let album_id = format!("companion_{slug}");

    let _guard = state.photos_lock.lock().await;
    let album_dir = match canonical_album_dir(&state.photos_root, &slug, false) {
        Ok(d) => d,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": e })),
    };
    let manifest_path = album_dir.join("manifest.json");
    if !manifest_path.exists() {
        return HttpResponse::json("404 Not Found", json!({ "error": "album not found" }));
    }
    let mut manifest = match load_photo_manifest(&manifest_path, &album_id, &slug) {
        Ok(m) => m,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };

    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut unchanged = 0usize;
    let mut vision_face = 0usize;
    let mut vision_attention = 0usize;
    let mut vision_default = 0usize;
    let mut any_changed = false;
    let mut scheduler_updates: Vec<PhotoFocalUpdate> = Vec::new();

    for item in payload.updates {
        let clean_asset_id = sanitize_text(&item.asset_id, 96).trim().to_string();
        let (Some(fx), Some(fy)) = (
            sanitize_focal_coord(item.focal_x),
            sanitize_focal_coord(item.focal_y),
        ) else {
            skipped += 1;
            continue;
        };
        if clean_asset_id.is_empty() {
            skipped += 1;
            continue;
        }
        let source = match item.focal_source.as_deref() {
            None => FOCAL_SOURCE_MANUAL.to_string(),
            Some(raw) => match sanitize_focal_source(Some(raw)) {
                Some(s) if is_client_authoritative_focal_source(&s) => s,
                _ => {
                    skipped += 1;
                    continue;
                }
            },
        };

        let Some(entry) = manifest.assets.iter_mut().find(|a| a.asset_id == clean_asset_id) else {
            skipped += 1;
            continue;
        };
        if !is_valid_photo_filename(&entry.filename) {
            skipped += 1;
            continue;
        }
        // Verify the image file actually exists inside album_dir without symlink escape.
        let Some(file_canon) = resolve_contained_album_file(&album_dir, &entry.filename) else {
            skipped += 1;
            continue;
        };
        let Ok(file_len) = std::fs::metadata(&file_canon).map(|m| m.len()) else {
            skipped += 1;
            continue;
        };

        let same_as_manifest = entry.focal_x.is_some_and(|x| (x - fx).abs() < 1e-4)
            && entry.focal_y.is_some_and(|y| (y - fy).abs() < 1e-4)
            && entry.focal_source.as_deref() == Some(source.as_str());
        if same_as_manifest {
            unchanged += 1;
            continue;
        }

        let meta_name = format!("{}.json", entry.filename);
        let meta_path = album_dir.join(&meta_name);
        if let Ok(sm) = std::fs::symlink_metadata(&meta_path)
            && sm.file_type().is_symlink()
        {
            skipped += 1;
            continue;
        }
        let mut meta = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<LocalPhotoMeta>(&raw).ok())
            .unwrap_or_default();
        meta.focal_x = Some(fx);
        meta.focal_y = Some(fy);
        meta.focal_source = Some(source.clone());

        let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta) else {
            skipped += 1;
            continue;
        };
        if write_file_atomic_0600(&meta_path, &meta_bytes).is_err() {
            skipped += 1;
            continue;
        }

        entry.focal_x = Some(fx);
        entry.focal_y = Some(fy);
        entry.focal_source = Some(source.clone());
        scheduler_updates.push(PhotoFocalUpdate {
            guid: local_folder_photo_guid(&album_id, &entry.filename, file_len),
            focal_x: fx,
            focal_y: fy,
            focal_source: source.clone(),
        });
        any_changed = true;
        updated += 1;
        match source.as_str() {
            FOCAL_SOURCE_VISION_FACE => vision_face += 1,
            FOCAL_SOURCE_VISION_ATTENTION => vision_attention += 1,
            FOCAL_SOURCE_VISION_DEFAULT => vision_default += 1,
            _ => {}
        }
    }

    if any_changed {
        let manifest_bytes = match serde_json::to_vec_pretty(&manifest) {
            Ok(b) => b,
            Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() })),
        };
        if let Err(e) = write_file_atomic_0600(&manifest_path, &manifest_bytes) {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
        }
        if state
            .runtime
            .ctx
            .screensaver
            .all_sources()
            .iter()
            .any(|s| s.id() == album_id)
        {
            let applied = match state
                .runtime
                .ctx
                .screensaver
                .update_photo_focal_points(&album_id, &scheduler_updates)
            {
                Ok(n) => n,
                Err(e) => {
                    return HttpResponse::json(
                        "500 Internal Server Error",
                        json!({ "error": e.to_string() }),
                    );
                }
            };
            if applied < scheduler_updates.len()
                && let Err(e) = state.runtime.ctx.screensaver.sync_album(&album_id).await
            {
                return HttpResponse::json(
                    "500 Internal Server Error",
                    json!({ "error": e.to_string() }),
                );
            }
        }
        state.mark_ui_dirty();
    }

    tracing::info!(
        event = "screensaver_photo_focal_backfill",
        updated = updated,
        unchanged = unchanged,
        skipped = skipped,
        vision_face = vision_face,
        vision_attention = vision_attention,
        vision_default = vision_default,
        "processed companion photo focal backfill batch"
    );

    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "album_id": album_id,
            "updated": updated,
            "unchanged": unchanged,
            "skipped": skipped,
        }),
    )
}

async fn handle_photos_delete(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let raw_slug = params.get("album").map(String::as_str).unwrap_or("");
    let slug = match validate_album_slug(raw_slug) {
        Ok(s) => s,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    let Some(asset_id) = params.get("asset_id").map(String::as_str).filter(|s| !s.is_empty()) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing asset_id" }));
    };
    let album_id = format!("companion_{slug}");

    let _guard = state.photos_lock.lock().await;
    let album_dir = match canonical_album_dir(&state.photos_root, &slug, false) {
        Ok(d) => d,
        Err(e) => return HttpResponse::json("400 Bad Request", json!({ "error": e })),
    };
    let manifest_path = album_dir.join("manifest.json");
    if !manifest_path.exists() {
        return HttpResponse::json("404 Not Found", json!({ "error": "album not found" }));
    }
    let mut manifest = match load_photo_manifest(&manifest_path, &album_id, &slug) {
        Ok(m) => m,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let Some(pos) = manifest.assets.iter().position(|a| a.asset_id == asset_id) else {
        return HttpResponse::json("404 Not Found", json!({ "error": "asset not found" }));
    };
    let removed = manifest.assets.remove(pos);

    let manifest_bytes = match serde_json::to_vec_pretty(&manifest) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() })),
    };
    if let Err(e) = write_file_atomic_0600(&manifest_path, &manifest_bytes) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }

    if !manifest.assets.iter().any(|a| a.filename == removed.filename) {
        remove_contained_photo_pair(&album_dir, &removed.filename);
    }

    if state
        .runtime
        .ctx
        .screensaver
        .all_sources()
        .iter()
        .any(|s| s.id() == album_id)
        && let Err(e) = state.runtime.ctx.screensaver.sync_album(&album_id).await
    {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() }));
    }

    state.mark_ui_dirty();
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "deleted": true,
            "album_id": album_id,
            "asset_id": asset_id,
        }),
    )
}

fn authenticate_peer_headers(
    state: &CompanionState,
    headers: &[(String, String)],
) -> Option<AuthenticatedPeer> {
    let tok = extract_bearer_token(headers)?;
    if tok.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    state.runtime.ctx.family_link.authenticate_peer_token(&tok)
}

fn authenticate_peer_bearer(
    state: &CompanionState,
    req: &ParsedRequest,
) -> Option<AuthenticatedPeer> {
    authenticate_peer_headers(state, &req.headers)
}

fn effective_base_url(
    state: &CompanionState,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> String {
    if is_loopback_https_proxy(req, peer) {
        let forwarded: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k == "x-forwarded-host")
            .map(|(_, v)| v.trim())
            .collect();
        if forwarded.len() == 1
            && let Some((fwd_host, _)) = split_host_and_port(forwarded[0])
            && is_valid_ts_net_host(&fwd_host)
        {
            return format!("https://{}", forwarded[0]);
        }
    }
    if let Some(host_hdr) = read_header(&req.headers, "host")
        && let Some((host, _)) = split_host_and_port(host_hdr)
    {
        if is_valid_ts_net_host(&host) {
            return format!("https://{host_hdr}");
        }
        return format!("http://{host_hdr}");
    }
    state.friendly_url.clone()
}

const ENDPOINT_PROBE_TTL: Duration = Duration::from_secs(60);
const TAILSCALE_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

fn record_observed_tailnet_origin(state: &CompanionState, req: &ParsedRequest, peer: SocketAddr) {
    if !is_loopback_https_proxy(req, peer) {
        return;
    }
    let forwarded: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k == "x-forwarded-host")
        .map(|(_, v)| v.trim())
        .collect();
    if forwarded.len() == 1
        && let Some((fwd_host, _)) = split_host_and_port(forwarded[0])
        && is_valid_ts_net_host(&fwd_host)
    {
        let origin = format!("https://{}/", forwarded[0].trim_end_matches('/'));
        if let Ok(mut guard) = state.endpoint_probe.lock() {
            guard.observed_tailnet_https_url = Some(origin);
        }
    }
}

fn detect_private_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let IpAddr::V4(ip) = sock.local_addr().ok()?.ip() else {
        return None;
    };
    if ip.is_private() && !ip.is_loopback() && !ip.is_link_local() {
        Some(ip)
    } else {
        None
    }
}

/// Parses `tailscale serve status --json` output and extracts the HTTPS URL only when an active
/// HTTPS serve proxy forwards to this companion server's local port (`127.0.0.1:<port>` or `localhost:<port>`).
fn parse_tailscale_serve_https_url(raw_json: &str, local_port: u16) -> Option<String> {
    let root: Value = serde_json::from_str(raw_json).ok()?;
    let web = root.get("Web")?.as_object()?;
    let expected_loopback = format!("http://127.0.0.1:{local_port}");
    let expected_localhost = format!("http://localhost:{local_port}");

    for (host_port, cfg) in web {
        let Some((host, port_opt)) = split_host_and_port(host_port.trim()) else {
            continue;
        };
        if !is_valid_ts_net_host(&host) {
            continue;
        }
        let Some(handlers) = cfg.get("Handlers").and_then(Value::as_object) else {
            continue;
        };
        let forwards_companion = handlers.values().any(|handler| {
            handler
                .get("Proxy")
                .and_then(Value::as_str)
                .map(|proxy| {
                    let clean = proxy.trim().trim_end_matches('/');
                    clean.eq_ignore_ascii_case(&expected_loopback)
                        || clean.eq_ignore_ascii_case(&expected_localhost)
                })
                .unwrap_or(false)
        });
        if forwards_companion {
            let port = port_opt.unwrap_or(443);
            return Some(if port == 443 {
                format!("https://{host}/")
            } else {
                format!("https://{host}:{port}/")
            });
        }
    }
    None
}

async fn probe_tailscale_serve_https_url(local_port: u16) -> Option<String> {
    let mut cmd = tokio::process::Command::new("tailscale");
    cmd.env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .args(["serve", "status", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(TAILSCALE_PROBE_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_tailscale_serve_https_url(&text, local_port)
}

fn maybe_refresh_tailnet_endpoint_async(state: &Arc<CompanionState>) {
    if state.local_addr.ip().is_loopback() {
        return;
    }
    let should_spawn = {
        let Ok(mut guard) = state.endpoint_probe.lock() else {
            return;
        };
        let is_fresh = guard
            .last_probed
            .is_some_and(|t| t.elapsed() < ENDPOINT_PROBE_TTL);
        if guard.probing || is_fresh {
            false
        } else {
            guard.probing = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    let cloned = Arc::clone(state);
    let local_port = state.local_addr.port();
    tokio::spawn(async move {
        let probed = probe_tailscale_serve_https_url(local_port).await;
        if let Ok(mut guard) = cloned.endpoint_probe.lock() {
            guard.tailnet_https_url = probed;
            guard.last_probed = Some(Instant::now());
            guard.probing = false;
        }
    });
}

fn collect_direct_endpoints(state: &Arc<CompanionState>) -> Vec<DirectEndpoint> {
    maybe_refresh_tailnet_endpoint_async(state);

    let mut out: Vec<DirectEndpoint> = Vec::new();
    let port = state.local_addr.port();

    if !state.local_addr.ip().is_loopback() {
        if let Some(lan_ip) = detect_private_lan_ipv4() {
            let url = if port == 80 {
                format!("http://{lan_ip}/")
            } else {
                format!("http://{lan_ip}:{port}/")
            };
            out.push(DirectEndpoint {
                kind: "lan".to_string(),
                url,
            });
        }
        let friendly = format!("{}/", state.friendly_url.trim_end_matches('/'));
        if !out.iter().any(|e| e.url == friendly) {
            out.push(DirectEndpoint {
                kind: "lan".to_string(),
                url: friendly,
            });
        }
    }

    if let Ok(guard) = state.endpoint_probe.lock() {
        for candidate in [
            guard.tailnet_https_url.as_ref(),
            guard.observed_tailnet_https_url.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !out.iter().any(|e| &e.url == candidate) {
                out.push(DirectEndpoint {
                    kind: "tailnet".to_string(),
                    url: candidate.clone(),
                });
            }
        }
    }

    out
}

async fn apply_peer_focus_from_reports(
    state: &Arc<CompanionState>,
    reports: &[PeerSyncReport],
) {
    if let Some(mode) = reports.iter().rev().find_map(|r| r.peer_focus) {
        let _ = state
            .runtime
            .invoke(
                CallerPrincipal::TouchUi,
                "focus.set",
                json!({ "mode": mode.as_str() }),
            )
            .await;
    }
}

async fn handle_link_accept(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    if state.is_pair_rate_limited(peer.ip()) {
        return HttpResponse::json(
            "429 Too Many Requests",
            json!({ "error": "too many invite attempts; try again later" }),
        );
    }
    let Ok(accept_req) = serde_json::from_slice::<AcceptInviteRequest>(&req.body) else {
        state.record_pair_failure(peer.ip());
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let secure = ha_secure_transport(state, &req.headers, peer)
        && read_header(&req.headers, "x-quack-ha-link") == Some("1");
    match state.runtime.ctx.family_link.accept_invite_with_transport(accept_req, secure) {
        Ok(resp) => {
            state.mark_ui_dirty();
            if resp.ha_sync_trusted {
                schedule_ha_flock_sync(state);
                schedule_ai_auth_flock_sync(state);
            }
            HttpResponse::json("200 OK", serde_json::to_value(resp).unwrap())
        }
        Err(e) => {
            if e.contains("too many") {
                HttpResponse::json("429 Too Many Requests", json!({ "error": e }))
            } else if e.contains("invalid or expired") {
                state.record_pair_failure(peer.ip());
                HttpResponse::json("401 Unauthorized", json!({ "error": e }))
            } else {
                HttpResponse::json("400 Bad Request", json!({ "error": e }))
            }
        }
    }
}

fn handle_link_feed(state: &Arc<CompanionState>, auth_peer: &AuthenticatedPeer) -> HttpResponse {
    let focus = state.runtime.ctx.settings.get().focus_mode;
    let feed = state
        .runtime
        .ctx
        .family_link
        .build_peer_feed(auth_peer, &state.photos_root, focus);
    HttpResponse::json("200 OK", feed)
}

async fn handle_link_photo(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    auth_peer: &AuthenticatedPeer,
) -> HttpResponse {
    let params = parse_query(&req.query);
    let album = params.get("album").map(String::as_str).unwrap_or("");
    let sha256 = params.get("sha256").map(String::as_str).unwrap_or("");
    if album.is_empty() || sha256.is_empty() {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "album and sha256 query parameters are required" }),
        );
    }

    let path = match state
        .runtime
        .ctx
        .family_link
        .resolve_shared_photo_path(auth_peer, &state.photos_root, album, sha256)
    {
        Ok(p) => p,
        Err(e) => {
            let status = if e.contains("disabled") || e.contains("not shared") {
                "403 Forbidden"
            } else if e.contains("not found") {
                "404 Not Found"
            } else {
                "400 Bad Request"
            };
            return HttpResponse::json(status, json!({ "error": e }));
        }
    };

    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => {
            return HttpResponse::json("404 Not Found", json!({ "error": "shared photo not found" }));
        }
    };
    if bytes.len() > MAX_UPLOAD_BODY {
        return HttpResponse::json(
            "413 Payload Too Large",
            json!({ "error": "photo exceeds 10 MiB limit" }),
        );
    }

    HttpResponse {
        status: "200 OK",
        content_type: "image/jpeg",
        body: bytes,
        is_api: true,
        is_html: false,
        set_cookie: None,
        extra_headers: Vec::new(),
    }
}

fn handle_link_note(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    auth_peer: &AuthenticatedPeer,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing text" }));
    };
    let from_name = payload.get("from_name").and_then(Value::as_str);
    let ttl_hours = payload.get("ttl_hours").and_then(Value::as_u64);

    match state
        .runtime
        .ctx
        .family_link
        .receive_peer_note(auth_peer, text, from_name, ttl_hours)
    {
        Ok(note) => {
            state.mark_ui_dirty();
            let note_val = serde_json::to_value(&note).unwrap();
            let mut body = note_val.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("ok".to_string(), Value::Bool(true));
                obj.insert("note".to_string(), note_val);
            }
            HttpResponse::json("200 OK", body)
        }
        Err(e) => {
            let status = if e.contains("not permitted") {
                "403 Forbidden"
            } else {
                "400 Bad Request"
            };
            HttpResponse::json(status, json!({ "error": e }))
        }
    }
}

async fn handle_link_focus(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    auth_peer: &AuthenticatedPeer,
) -> HttpResponse {
    if auth_peer.scope != LinkScope::SameHome || !auth_peer.capabilities.sync_focus {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "focus sync requires same_home scope with sync_focus enabled" }),
        );
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(raw_mode) = payload.get("mode").and_then(Value::as_str) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing mode" }));
    };
    let Some(mode) = FocusMode::from_str_loose(raw_mode) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid focus mode" }));
    };
    let res = state
        .runtime
        .invoke(
            CallerPrincipal::TouchUi,
            "focus.set",
            json!({ "mode": mode.as_str() }),
        )
        .await;
    if res.ok {
        state.mark_ui_dirty();
        HttpResponse::json("200 OK", json!({ "ok": true, "mode": mode.as_str() }))
    } else {
        HttpResponse::json("400 Bad Request", json!({ "ok": false, "error": res.output }))
    }
}

fn is_kids_mode_refusal(output: &Value, kids_mode_active: bool) -> bool {
    let text = output.to_string().to_ascii_lowercase();
    if text.contains("kids")
        || text.contains("bedtime")
        || text.contains("allowlist")
        || text.contains("daily_limit")
        || text.contains("daily limit")
        || text.contains("screen_time")
        || text.contains("screen time")
        || text.contains("kids_mode")
    {
        return true;
    }
    kids_mode_active
        && (text.contains("blocked")
            || text.contains("not allowed")
            || text.contains("policy")
            || text.contains("limit"))
}

async fn handle_link_media_transfer(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    auth_peer: &AuthenticatedPeer,
) -> HttpResponse {
    if auth_peer.scope != LinkScope::SameHome || !auth_peer.capabilities.sync_media {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "media transfer requires same_home scope with sync_media enabled" }),
        );
    }
    let Ok(payload) = serde_json::from_slice::<crate::family_link::MusicTransferPayload>(&req.body)
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid transfer payload" }));
    };

    if payload.media_kind.as_deref() == Some("youtube") {
        let video_id = payload
            .video_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let clean_query = payload.query.trim();
        if video_id.is_none() && clean_query.is_empty() {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "missing video_id or query" }),
            );
        }
        if let Some(reason) = state
            .runtime
            .ctx
            .youtube_policy
            .blocked_reason(payload.audio_only, false)
        {
            tracing::info!(
                event = "link_media_transfer_blocked",
                media_kind = "youtube",
                reason = %reason,
                "blocked same-home youtube handoff due to Kids Mode"
            );
            return HttpResponse::json(
                "403 Forbidden",
                json!({ "ok": false, "error": format!("youtube transfer blocked by Kids Mode ({reason})") }),
            );
        }
        let mut play_args = json!({ "audio_only": payload.audio_only });
        if let Some(vid) = video_id {
            play_args["video_id"] = json!(vid);
        }
        if !clean_query.is_empty() {
            play_args["query"] = json!(clean_query);
        }
        let res = state
            .runtime
            .invoke(CallerPrincipal::TouchUi, "youtube.play", play_args)
            .await;
        if res.ok {
            let seek_secs = payload.position_ms / 1000;
            if seek_secs > 0 {
                let _ = state
                    .runtime
                    .invoke(
                        CallerPrincipal::TouchUi,
                        "youtube.control",
                        json!({ "action": "seek", "position_secs": seek_secs as i64 }),
                    )
                    .await;
            }
            state.mark_ui_dirty();
            tracing::info!(
                event = "link_media_transfer_youtube",
                audio_only = payload.audio_only,
                position_secs = seek_secs,
                "applied same-home youtube handoff"
            );
            return HttpResponse::json(
                "200 OK",
                json!({ "ok": true, "media_kind": "youtube", "result": res.output }),
            );
        }
        let kids_active = state.runtime.ctx.youtube_policy.is_kids_mode_active();
        let status = if is_kids_mode_refusal(&res.output, kids_active) {
            "403 Forbidden"
        } else {
            "400 Bad Request"
        };
        return HttpResponse::json(status, json!({ "ok": false, "error": res.output }));
    }

    let clean_query = payload.query.trim();
    if clean_query.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing query" }));
    }
    if let Some(reason) = state.runtime.ctx.youtube_policy.blocked_reason(true, true) {
        tracing::info!(
            event = "link_media_transfer_blocked",
            media_kind = "music",
            reason = %reason,
            "blocked same-home music handoff due to Kids Mode"
        );
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "ok": false, "error": format!("music transfer blocked by Kids Mode ({reason})") }),
        );
    }
    let mut play_args = json!({ "query": clean_query });
    if let Some(ref prov) = payload.provider
        && !prov.trim().is_empty()
    {
        play_args["provider"] = json!(prov.trim());
    }
    let res = state
        .runtime
        .invoke(CallerPrincipal::TouchUi, "music.play", play_args)
        .await;
    if res.ok {
        state.mark_ui_dirty();
        HttpResponse::json("200 OK", json!({ "ok": true, "result": res.output }))
    } else {
        let kids_active = state.runtime.ctx.youtube_policy.is_kids_mode_active();
        let status = if is_kids_mode_refusal(&res.output, kids_active) {
            "403 Forbidden"
        } else {
            "400 Bad Request"
        };
        HttpResponse::json(status, json!({ "ok": false, "error": res.output }))
    }
}

fn handle_youtube_policy_get(state: &Arc<CompanionState>) -> HttpResponse {
    let snap = state.runtime.ctx.youtube_policy.snapshot();
    HttpResponse::json("200 OK", json!(snap))
}

async fn handle_youtube_policy_post(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
) -> HttpResponse {
    let Ok(update) =
        serde_json::from_slice::<crate::youtube_policy::YouTubePolicyUpdate>(&req.body)
    else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid youtube policy update payload" }),
        );
    };
    let allowlist_updated = update.household_allowlist.is_some();
    match state.runtime.ctx.youtube_policy.apply_owner_update(update) {
        Ok(snap) => {
            let _ = state.runtime.ctx.youtube.enforce_active_policy();
            let _ = state.runtime.ctx.music.enforce_active_policy();
            state.mark_ui_dirty();
            if allowlist_updated {
                let sync_payload = crate::family_link::YouTubePolicySyncPayload {
                    revision: snap.revision.clone(),
                    household_allowlist: snap.household_allowlist.clone(),
                };
                let fl = Arc::clone(&state.runtime.ctx.family_link);
                tokio::spawn(async move {
                    let reports = fl.push_youtube_policy_to_peer(&sync_payload).await;
                    let delivered = reports.iter().filter(|(_, ok)| *ok).count();
                    tracing::info!(
                        event = "youtube_policy_sync_push",
                        peer_count = reports.len(),
                        delivered = delivered,
                        "pushed household youtube allowlist to same-home peers"
                    );
                });
            }
            HttpResponse::json("200 OK", json!(snap))
        }
        Err(err) => HttpResponse::json("400 Bad Request", json!({ "error": err })),
    }
}

const MAX_YOUTUBE_PLAY_BODY: usize = 8 * 1024;
const MAX_LOUNGE_CREDS_FILE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Deserialize)]
struct CompanionYouTubePlayRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    video_id: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    position_secs: Option<u64>,
}

fn handle_youtube_lounge_get(state: &Arc<CompanionState>) -> HttpResponse {
    let mut status = state.runtime.ctx.youtube.lounge_public_status();
    if status.screen_id.is_none() || status.pairing_code.is_none() {
        let path = state.config.state_dir.join("youtube-lounge.json");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() <= MAX_LOUNGE_CREDS_FILE_BYTES)
            && let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(creds) =
                serde_json::from_str::<crate::youtube::YouTubeLoungeScreenCredentials>(&raw)
        {
            // Never copy or expose `creds.lounge_token`!
            if status.screen_id.is_none() && !creds.screen_id.trim().is_empty() {
                status.screen_id = Some(creds.screen_id.trim().to_string());
            }
            if status.pairing_code.is_none() {
                status.pairing_code = creds
                    .pairing_code
                    .as_deref()
                    .and_then(crate::youtube::format_lounge_pairing_code);
            }
        }
    }
    let dial_name = status
        .dial_name
        .unwrap_or_else(|| state.config.friendly_name.clone());
    let health = status.health.unwrap_or_else(|| {
        if status.connected {
            "connected".to_string()
        } else if status.failure_streak >= 2 {
            "unavailable".to_string()
        } else {
            "connecting".to_string()
        }
    });
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "dial_name": dial_name,
            "screen_id": status.screen_id,
            "pairing_code": status.pairing_code,
            "connected": status.connected,
            "health": health,
            "last_error_status": status.last_error_status,
            "failure_streak": status.failure_streak,
        }),
    )
}

async fn handle_youtube_play_post(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    device: &AuthenticatedDevice,
) -> HttpResponse {
    if device.role != DeviceRole::Owner
        && state
            .runtime
            .ctx
            .youtube_policy
            .should_block_external_receivers()
    {
        tracing::info!(
            event = "kids_external_receiver_blocked",
            receiver = "companion_youtube_play",
            "blocked Member POST /api/youtube/play due to Kids Mode external receiver policy"
        );
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "ok": false, "error": "YouTube casting is disabled during Kids Mode" }),
        );
    }
    if req.body.len() > MAX_YOUTUBE_PLAY_BODY {
        return HttpResponse::json(
            "413 Payload Too Large",
            json!({ "ok": false, "error": "request body too large" }),
        );
    }
    let Ok(payload) = serde_json::from_slice::<CompanionYouTubePlayRequest>(&req.body) else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "ok": false, "error": "invalid YouTube play payload" }),
        );
    };

    let raw_url = payload.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let raw_vid = payload
        .video_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_query = payload
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (resolved_video_id, resolved_query, url_pos) = if let Some(url) = raw_url {
        let Some((vid, ts)) = crate::youtube::parse_youtube_url(url) else {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "ok": false, "error": "invalid or unsupported YouTube URL" }),
            );
        };
        (Some(vid), None, ts)
    } else if let Some(vid) = raw_vid {
        if !crate::youtube::is_valid_youtube_video_id(vid) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "ok": false, "error": "invalid YouTube video_id" }),
            );
        }
        (Some(vid.to_string()), None, None)
    } else if let Some(q) = raw_query {
        if q.len() > 256 || q.chars().any(char::is_control) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "ok": false, "error": "invalid YouTube query" }),
            );
        }
        (None, Some(q.to_string()), None)
    } else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "ok": false, "error": "missing url, video_id, or query" }),
        );
    };

    let effective_pos = match payload.position_secs {
        Some(pos) if pos > 0 => pos,
        _ => url_pos.unwrap_or(0),
    }
    .min(7 * 24 * 3600);

    let play_args = if let Some(ref vid) = resolved_video_id {
        json!({ "video_id": vid })
    } else {
        json!({ "query": resolved_query.as_deref().unwrap_or("") })
    };

    let res = state
        .runtime
        .invoke(CallerPrincipal::TouchUi, "youtube.play", play_args)
        .await;
    if !res.ok {
        let err_msg = res
            .output
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| res.output.as_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| res.output.to_string());
        let kids_active = state.runtime.ctx.youtube_policy.is_kids_mode_active();
        let lower = err_msg.to_ascii_lowercase();
        let status = if is_kids_mode_refusal(&res.output, kids_active) {
            "403 Forbidden"
        } else if lower.contains("offline") || lower.contains("unavailable") {
            "503 Service Unavailable"
        } else {
            "400 Bad Request"
        };
        return HttpResponse::json(status, json!({ "ok": false, "error": err_msg }));
    }
    if res.output.get("status").and_then(Value::as_str) == Some("superseded") {
        return HttpResponse::json(
            "503 Service Unavailable",
            json!({ "ok": false, "error": "playback superseded by concurrent stop" }),
        );
    }
    if effective_pos > 0 {
        let _ = state
            .runtime
            .invoke(
                CallerPrincipal::TouchUi,
                "youtube.control",
                json!({ "action": "seek", "position_secs": effective_pos as i64 }),
            )
            .await;
    }
    state.mark_ui_dirty();

    let pb = state.runtime.ctx.youtube.playback_state();
    let final_video_id = res
        .output
        .pointer("/playback/video_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(pb.video_id)
        .unwrap_or_default();
    let final_title = res
        .output
        .pointer("/playback/title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or(pb.title)
        .unwrap_or_default();
    tracing::info!(
        event = "companion_youtube_play",
        has_url = raw_url.is_some(),
        position_secs = effective_pos,
        role = ?device.role,
        "started YouTube playback via Companion API"
    );
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "video_id": final_video_id,
            "title": final_title,
            "status": "playing",
        }),
    )
}

fn handle_link_youtube_policy(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    auth_peer: &AuthenticatedPeer,
) -> HttpResponse {
    if auth_peer.scope != LinkScope::SameHome {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "youtube policy sync requires same_home scope" }),
        );
    }
    let Ok(payload) =
        serde_json::from_slice::<crate::family_link::YouTubePolicySyncPayload>(&req.body)
    else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid youtube policy sync payload" }),
        );
    };
    match state
        .runtime
        .ctx
        .youtube_policy
        .apply_household_allowlist_sync(payload.revision, payload.household_allowlist)
    {
        Ok(applied) => {
            if applied {
                let _ = state.runtime.ctx.youtube.enforce_active_policy();
                let _ = state.runtime.ctx.music.enforce_active_policy();
                state.mark_ui_dirty();
            }
            let snap = state.runtime.ctx.youtube_policy.snapshot();
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "applied": applied,
                    "revision": snap.revision,
                }),
            )
        }
        Err(err) if err == "stale_revision" => {
            tracing::info!(
                event = "youtube_policy_sync_stale",
                "rejected stale household youtube allowlist revision"
            );
            HttpResponse::json("409 Conflict", json!({ "error": "stale_revision" }))
        }
        Err(err) => HttpResponse::json("400 Bad Request", json!({ "error": err })),
    }
}

fn handle_music_pinned_list(state: &Arc<CompanionState>) -> HttpResponse {
    let cache = &state.runtime.ctx.pinned_music;
    HttpResponse::json(
        "200 OK",
        json!({
            "total_bytes": cache.total_bytes(),
            "max_bytes": crate::music_pinned::MAX_PINNED_CACHE_BYTES,
            "items": cache.list(),
        }),
    )
}

async fn handle_music_pinned_add(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    #[derive(Deserialize)]
    struct PinMusicBody {
        video_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        artist: Option<String>,
        #[serde(default)]
        channel_id: Option<String>,
    }
    let Ok(body) = serde_json::from_slice::<PinMusicBody>(&req.body) else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid pinned music request payload" }),
        );
    };
    let vid = body.video_id.trim();
    if vid.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing video_id" }));
    }
    let resolved = match state.runtime.ctx.youtube.resolve_pinned_opus_stream(vid).await {
        Ok(s) => s,
        Err(err) => {
            return HttpResponse::json(
                "422 Unprocessable Entity",
                json!({ "error": format!("failed to resolve audio stream: {err}") }),
            );
        }
    };
    let audio_url = resolved.audio_url;
    let title = body
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(resolved.title)
        .unwrap_or_else(|| vid.to_string());
    let artist = body
        .artist
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let channel_id = body
        .channel_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(resolved.channel_id);
    let strict_policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpsOnly,
        allow_loopback: false,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: true,
        block_internal_tld: true,
        block_env_placeholders: true,
    };
    match state
        .runtime
        .ctx
        .pinned_music
        .pin_from_url(
            vid,
            &title,
            &artist,
            channel_id,
            &audio_url,
            resolved.user_agent.as_deref(),
            strict_policy,
        )
        .await
    {
        Ok(entry) => {
            state.mark_ui_dirty();
            tracing::info!(
                event = "music_pinned_added",
                total_bytes = state.runtime.ctx.pinned_music.total_bytes(),
                "pinned morning favorite audio stream"
            );
            HttpResponse::json("200 OK", json!(entry))
        }
        Err(err) => HttpResponse::json("400 Bad Request", json!({ "error": err })),
    }
}

fn handle_music_pinned_delete(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let Some(id) = params.get("id").map(String::as_str).filter(|s| !s.is_empty()) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing id" }));
    };
    match state.runtime.ctx.pinned_music.unpin(id) {
        Ok(removed) => {
            if removed {
                state.mark_ui_dirty();
            }
            tracing::info!(
                event = "music_pinned_removed",
                removed = removed,
                "processed unpin request for morning favorite"
            );
            HttpResponse::json("200 OK", json!({ "removed": removed }))
        }
        Err(err) => HttpResponse::json("400 Bad Request", json!({ "error": err })),
    }
}

fn handle_family_events_list(state: &Arc<CompanionState>) -> HttpResponse {
    let fl = &state.runtime.ctx.family_link;
    let today = Local::now().date_naive();
    let now_unix = now_epoch_u64();
    HttpResponse::json(
        "200 OK",
        json!({
            "events": fl.list_events(),
            "upcoming": fl.upcoming_events(today, 90),
            "notes": fl.list_notes(now_unix),
        }),
    )
}

fn handle_family_events_add(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(input) = serde_json::from_slice::<FamilyEventInput>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    match state.runtime.ctx.family_link.add_or_update_event(input) {
        Ok(ev) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "ok": true, "event": ev }))
        }
        Err(e) => HttpResponse::json("400 Bad Request", json!({ "error": e })),
    }
}

fn handle_family_events_delete(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let Some(id) = params.get("id").map(String::as_str).filter(|s| !s.is_empty()) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing id" }));
    };
    match state.runtime.ctx.family_link.remove_event(id) {
        Ok(true) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "ok": true, "removed": true }))
        }
        Ok(false) => {
            HttpResponse::json("404 Not Found", json!({ "ok": false, "removed": false, "error": "event not found" }))
        }
        Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    }
}

#[derive(Deserialize)]
struct EventsSyncBody {
    #[serde(default)]
    source_label: Option<String>,
    events: Vec<CompanionEventInput>,
}

fn handle_events_sync(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(body) = serde_json::from_slice::<EventsSyncBody>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let source_label = body
        .source_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Companion");
    match state
        .runtime
        .ctx
        .family_link
        .sync_companion_events(source_label, body.events)
    {
        Ok(res) => {
            state.mark_ui_dirty();
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "synced_count": res.synced_count,
                    "replaced_count": res.replaced_count,
                }),
            )
        }
        Err(e) => HttpResponse::json("400 Bad Request", json!({ "error": e })),
    }
}

fn handle_family_notes_list(state: &Arc<CompanionState>) -> HttpResponse {
    let notes = state
        .runtime
        .ctx
        .family_link
        .list_notes(now_epoch_u64());
    HttpResponse::json("200 OK", json!({ "notes": notes }))
}

async fn handle_family_notes_send(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(peer_id) = payload
        .get("peer_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing peer_id" }));
    };
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing text" }));
    };
    let from_name = payload.get("from_name").and_then(Value::as_str);
    let ttl_hours = payload.get("ttl_hours").and_then(Value::as_u64);

    match state
        .runtime
        .ctx
        .family_link
        .send_note_to_peer(peer_id, text, from_name, ttl_hours)
        .await
    {
        Ok(note) => HttpResponse::json("200 OK", json!({ "ok": true, "note": note })),
        Err(e) => {
            let status = if e.contains("HTTP") || e.contains("redirect") {
                "502 Bad Gateway"
            } else {
                "400 Bad Request"
            };
            HttpResponse::json(status, json!({ "error": e }))
        }
    }
}

fn handle_family_notes_dismiss(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let body_id = if req.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&req.body) {
            Ok(v) => v.get("id").and_then(Value::as_str).map(str::to_string),
            Err(_) => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" })),
        }
    };
    let params = parse_query(&req.query);
    let id = body_id
        .or_else(|| params.get("id").cloned())
        .unwrap_or_default();
    let clean_id = id.trim();
    if clean_id.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing note id" }));
    }
    match state.runtime.ctx.family_link.dismiss_note(clean_id) {
        Ok(dismissed) => {
            if dismissed {
                state.mark_ui_dirty();
            }
            HttpResponse::json("200 OK", json!({ "ok": true, "dismissed": dismissed }))
        }
        Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    }
}

fn handle_link_peers_list(state: &Arc<CompanionState>) -> HttpResponse {
    let fl = &state.runtime.ctx.family_link;
    HttpResponse::json(
        "200 OK",
        json!({
            "unit_id": fl.unit_id(),
            "unit_name": fl.unit_name(),
            "peers": fl.list_peers_redacted(),
            "shared_photo_albums": fl.shared_photo_albums(),
        }),
    )
}

fn handle_link_invite(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    let payload: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" })),
        }
    };
    let scope = match payload.get("scope").and_then(Value::as_str) {
        Some(raw) => match LinkScope::parse(raw) {
            Some(s) => s,
            None => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid link scope" })),
        },
        None => LinkScope::FamilyHome,
    };
    let ttl_secs = payload.get("ttl_secs").and_then(Value::as_u64);
    let explicit_base = payload
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let fl = &state.runtime.ctx.family_link;
    let secure = ha_secure_transport(state, &req.headers, peer);
    let invite_res = if let Some(base) = explicit_base {
        fl.create_invite_with_transport(scope, ttl_secs, Some(base), secure)
    } else {
        let inferred = effective_base_url(state, req, peer);
        match fl.create_invite_with_transport(scope, ttl_secs, Some(&inferred), secure) {
            Ok(inv) => Ok(inv),
            Err(_) if scope == LinkScope::FamilyHome => fl.create_invite(scope, ttl_secs, None),
            Err(e) => Err(e),
        }
    };

    match invite_res {
        Ok(invite) => HttpResponse::json("200 OK", serde_json::to_value(invite).unwrap()),
        Err(e) => HttpResponse::json("400 Bad Request", json!({ "error": e })),
    }
}

async fn handle_link_join(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(peer_url) = payload
        .get("peer_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing peer_url" }));
    };
    let Some(invite_code) = payload
        .get("invite_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing invite_code" }));
    };
    let peer_name = payload
        .get("peer_name")
        .or_else(|| payload.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let scope = match payload.get("scope").and_then(Value::as_str) {
        Some(raw) => match LinkScope::parse(raw) {
            Some(s) => Some(s),
            None => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid link scope" })),
        },
        None => None,
    };
    let mut self_url = payload
        .get("self_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if self_url.is_none() && is_loopback_https_proxy(req, peer) {
        let inferred = effective_base_url(state, req, peer);
        if inferred.starts_with("https://") {
            self_url = Some(inferred);
        }
    }

    let fl = &state.runtime.ctx.family_link;
    let joined = match fl
        .join_peer_with_transport(
            peer_url, invite_code, self_url.as_deref(), peer_name, scope,
            ha_secure_transport(state, &req.headers, peer),
        )
        .await
    {
        Ok(p) => p,
        Err(e) => {
            let status = if e.contains("HTTP error") || e.contains("redirect") {
                "502 Bad Gateway"
            } else {
                "400 Bad Request"
            };
            return HttpResponse::json(status, json!({ "error": e }));
        }
    };

    let sync_report = fl
        .sync_peer(&joined.id, &state.runtime.ctx.screensaver)
        .await
        .ok();
    if let Some(ref report) = sync_report {
        apply_peer_focus_from_reports(state, std::slice::from_ref(report)).await;
    }
    state.mark_ui_dirty();
    schedule_ha_flock_sync(state);
    schedule_ai_auth_flock_sync(state);
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "peer": joined,
            "sync": sync_report,
        }),
    )
}

fn handle_link_update(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(peer_id) = payload
        .get("peer_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing peer_id" }));
    };
    let patch = PeerCapabilitiesPatch {
        share_events: payload.get("share_events").and_then(Value::as_bool),
        share_photos: payload.get("share_photos").and_then(Value::as_bool),
        share_notes: payload.get("share_notes").and_then(Value::as_bool),
        sync_focus: payload.get("sync_focus").and_then(Value::as_bool),
        sync_media: payload.get("sync_media").and_then(Value::as_bool),
    };
    match state.runtime.ctx.family_link.update_peer(peer_id, patch) {
        Ok(peer) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "ok": true, "peer": peer }))
        }
        Err(e) => {
            let status = if e.contains("sync_focus") || e.contains("sync_media") {
                "403 Forbidden"
            } else if e.contains("not found") {
                "404 Not Found"
            } else {
                "400 Bad Request"
            };
            HttpResponse::json(status, json!({ "error": e }))
        }
    }
}

async fn handle_link_sync(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let payload: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" })),
        }
    };
    let peer_id = payload
        .get("peer_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fl = &state.runtime.ctx.family_link;
    let reports = if let Some(id) = peer_id {
        match fl.sync_peer(id, &state.runtime.ctx.screensaver).await {
            Ok(r) => vec![r],
            Err(e) => {
                let status = if e.contains("not found") {
                    "404 Not Found"
                } else {
                    "502 Bad Gateway"
                };
                return HttpResponse::json(status, json!({ "error": e }));
            }
        }
    } else {
        fl.sync_all_peers(&state.runtime.ctx.screensaver).await
    };

    apply_peer_focus_from_reports(state, &reports).await;
    state.mark_ui_dirty();
    HttpResponse::json("200 OK", json!({ "ok": true, "reports": reports }))
}

fn handle_link_peer_delete(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let Some(id) = params.get("id").map(String::as_str).filter(|s| !s.is_empty()) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing id" }));
    };
    match state
        .runtime
        .ctx
        .family_link
        .unlink_peer(id, Some(&state.runtime.ctx.screensaver))
    {
        Ok(true) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "ok": true, "unlinked": true }))
        }
        Ok(false) => {
            HttpResponse::json("404 Not Found", json!({ "ok": false, "unlinked": false, "error": "peer not found" }))
        }
        Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    }
}

fn handle_link_shared_albums(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(raw_albums) = payload.get("albums").or_else(|| payload.get("album_slugs")) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing albums array" }));
    };
    let Ok(albums) = serde_json::from_value::<Vec<String>>(raw_albums.clone()) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "albums must be an array of strings" }));
    };
    match state
        .runtime
        .ctx
        .family_link
        .set_shared_photo_albums(albums)
    {
        Ok(updated) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "ok": true, "shared_photo_albums": updated }))
        }
        Err(e) => HttpResponse::json("400 Bad Request", json!({ "error": e })),
    }
}

pub(crate) fn ai_provider_catalog() -> [(&'static str, &'static str, &'static str); 9] {
    [
        ("local_server", "Local AI Server", ""),
        ("openai_codex", "ChatGPT (Sign in with GPT)", ""),
        ("xai_oauth", "xAI Grok (Sign in with xAI)", ""),
        ("gemini", "Google Gemini", "GEMINI_API_KEY"),
        ("openai", "OpenAI", "OPENAI_API_KEY"),
        ("anthropic", "Anthropic", "ANTHROPIC_API_KEY"),
        ("openrouter", "OpenRouter", "OPENROUTER_API_KEY"),
        ("pexels", "Pexels Photos", "PEXELS_API_KEY"),
        ("brave", "Brave Safe Search", "BRAVE_API_KEY"),
    ]
}

pub(crate) fn redact_secret_hint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() >= 8 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("...{tail}")
    } else {
        "configured".to_string()
    }
}

fn load_ai_auth(path: &Path) -> Result<PersistedAiAuth, String> {
    let state_dir = path.parent().unwrap_or_else(|| Path::new("."));
    crate::ai_auth_store::read_ai_auth_readonly(state_dir)
}

#[cfg(test)]
fn save_ai_auth(path: &Path, data: &PersistedAiAuth) -> Result<(), String> {
    let state_dir = path.parent().unwrap_or_else(|| Path::new("."));
    crate::ai_auth_store::with_ai_auth_transaction(state_dir, |store| {
        *store = data.clone();
        Ok((true, ()))
    })
}

async fn handle_get_logs(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let mut severities = Vec::new();
    if let Some(raw) = params.get("severity") {
        let trimmed = raw.trim().to_ascii_lowercase();
        if !trimmed.is_empty() && trimmed != "all" {
            for part in trimmed.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                match p {
                    "warn+" | "warnings+" | "warn_plus" => {
                        for s in [
                            crate::device_log::LogSeverity::Error,
                            crate::device_log::LogSeverity::Warn,
                        ] {
                            if !severities.contains(&s) {
                                severities.push(s);
                            }
                        }
                    }
                    other => {
                        let Some(s) = crate::device_log::LogSeverity::parse(other) else {
                            return HttpResponse::json(
                                "400 Bad Request",
                                json!({ "error": format!("invalid severity filter: '{other}'") }),
                            );
                        };
                        if !severities.contains(&s) {
                            severities.push(s);
                        }
                    }
                }
            }
        }
    }

    let mut types = Vec::new();
    if let Some(raw) = params.get("type") {
        let trimmed = raw.trim().to_ascii_lowercase();
        if !trimmed.is_empty() && trimmed != "all" {
            for part in trimmed.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                let Some(t) = crate::device_log::LogEntryType::parse(p) else {
                    return HttpResponse::json(
                        "400 Bad Request",
                        json!({ "error": format!("invalid type filter: '{p}'") }),
                    );
                };
                if !types.contains(&t) {
                    types.push(t);
                }
            }
        }
    }

    let timeframe = params
        .get("timeframe")
        .or_else(|| params.get("since"))
        .and_then(|s| crate::device_log::LogTimeframe::parse(s))
        .unwrap_or_default();

    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(200);

    let search = params
        .get("q")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let query = crate::device_log::DeviceLogsQuery {
        severities,
        types,
        timeframe,
        search,
        limit,
    };

    let Ok(Ok(_permit)) =
        tokio::time::timeout(Duration::from_secs(5), state.logs_query_sem.acquire()).await
    else {
        return HttpResponse::json(
            "503 Service Unavailable",
            json!({ "error": "Device logs query busy; please retry." }),
        );
    };

    let state_dir = state.config.state_dir.clone();
    let unit_name = state.config.friendly_name.clone();
    let live_logs = Arc::clone(&state.runtime.ctx.device_logs);
    let live_traces = Arc::clone(&state.runtime.ctx.traces);
    let live_wake = Arc::clone(&state.runtime.ctx.wake_telemetry);

    match tokio::task::spawn_blocking(move || {
        crate::device_log::query_device_logs(
            &state_dir,
            Some(&live_logs),
            Some(&live_traces),
            Some(&live_wake),
            &unit_name,
            &query,
            chrono::Utc::now(),
        )
    })
    .await
    {
        Ok(resp) => HttpResponse::json("200 OK", json!(resp)),
        Err(_) => HttpResponse::json(
            "503 Service Unavailable",
            json!({ "error": "Device logs are temporarily unavailable." }),
        ),
    }
}

async fn handle_usage_budget(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let Some(obj) = payload.as_object() else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "expected JSON object" }),
        );
    };

    let (current_budget, current_reset_day) = state.runtime.ctx.api_usage.budget_config();
    let clear = obj.get("clear").and_then(Value::as_bool) == Some(true);
    let next_budget = if clear {
        None
    } else if let Some(raw_budget) = obj.get("monthly_budget_usd") {
        if raw_budget.is_null() {
            None
        } else if let Some(v) = raw_budget.as_f64() {
            match crate::api_usage::validate_monthly_budget_usd(Some(v)) {
                Ok(valid) => valid,
                Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
            }
        } else {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "monthly_budget_usd must be a positive number or null" }),
            );
        }
    } else {
        current_budget
    };

    let next_reset_day = match obj.get("budget_reset_day") {
        None | Some(Value::Null) => current_reset_day,
        Some(v) => {
            let Some(day) = v.as_u64().and_then(|d| u8::try_from(d).ok()) else {
                return HttpResponse::json(
                    "400 Bad Request",
                    json!({ "error": "budget_reset_day must be an integer within 1..=28" }),
                );
            };
            match crate::api_usage::validate_budget_reset_day(day) {
                Ok(valid) => valid,
                Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
            }
        }
    };

    let patch = crate::state::SettingsPatch {
        monthly_budget_usd: next_budget,
        monthly_budget_clear: next_budget.is_none().then_some(true),
        budget_reset_day: Some(next_reset_day),
        ..Default::default()
    };
    if let Err(err) = state.runtime.ctx.settings.patch(patch) {
        return HttpResponse::json("400 Bad Request", json!({ "error": err }));
    }
    let summary = match state
        .runtime
        .ctx
        .api_usage
        .set_budget(next_budget, Some(next_reset_day))
    {
        Ok(s) => s,
        Err(err) => return HttpResponse::json("400 Bad Request", json!({ "error": err })),
    };
    state.mark_ui_dirty();
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "api_usage": summary,
        }),
    )
}

fn build_auth_status(path: &Path) -> Value {
    let saved = load_ai_auth(path).unwrap_or_default();
    let providers: Vec<Value> = ai_provider_catalog()
        .into_iter()
        .map(|(id, label, env_var)| {
            if let Some(entry) = saved.providers.get(id) {
                json!({
                    "id": id,
                    "label": label,
                    "configured": true,
                    "source": entry.source,
                    "hint": redact_secret_hint(&entry.credential),
                    "updated_at": entry.updated_at,
                })
            } else if !env_var.is_empty()
                && let Ok(env_val) = std::env::var(env_var)
                && !env_val.trim().is_empty()
            {
                json!({
                    "id": id,
                    "label": label,
                    "configured": true,
                    "source": "env",
                    "hint": redact_secret_hint(env_val.trim()),
                    "updated_at": Value::Null,
                })
            } else {
                json!({
                    "id": id,
                    "label": label,
                    "configured": false,
                    "source": Value::Null,
                    "hint": Value::Null,
                    "updated_at": Value::Null,
                })
            }
        })
        .collect();
    json!({ "providers": providers })
}

/// Redacted AI auth summary for `DeviceRole::Member` sessions (zero secret hints or sources).
fn build_auth_status_redacted(path: &Path) -> Value {
    let saved = load_ai_auth(path).unwrap_or_default();
    let providers: Vec<Value> = ai_provider_catalog()
        .into_iter()
        .map(|(id, label, env_var)| {
            let configured = saved.providers.contains_key(id)
                || (!env_var.is_empty()
                    && std::env::var(env_var)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty()));
            json!({
                "id": id,
                "label": label,
                "configured": configured,
                "source": Value::Null,
                "hint": Value::Null,
                "updated_at": Value::Null,
            })
        })
        .collect();
    json!({ "providers": providers })
}

fn resolve_provider_api_key_with_env(
    state_dir: &Path,
    provider_id: &str,
    env_var: &str,
    env_lookup: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    let provider_id = provider_id.trim();
    if !provider_id.is_empty() {
        let auth_path = state_dir.join("ai-auth.json");
        if let Ok(saved) = load_ai_auth(&auth_path)
            && let Some(entry) = saved.providers.get(provider_id)
        {
            let trimmed = entry.credential.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_string());
            }
        }
    }
    let env_var = env_var.trim();
    if env_var.is_empty() {
        return None;
    }
    let env_val = env_lookup(env_var)?;
    let trimmed = env_val.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve a provider's API key using the same precedence as [`build_auth_status`]:
/// `<state_dir>/ai-auth.json` (`providers[provider_id].credential`, trimmed and non-empty)
/// first, falling back to `std::env::var(env_var)` (trimmed and non-empty).
///
/// Never logs or prints secret values.
pub fn resolve_provider_api_key(
    state_dir: &Path,
    provider_id: &str,
    env_var: &str,
) -> Option<String> {
    resolve_provider_api_key_with_env(state_dir, provider_id, env_var, |name| {
        std::env::var(name).ok()
    })
}

async fn handle_auth_provider(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !ai_provider_catalog().iter().any(|(id, _, _)| *id == provider) {
        return HttpResponse::json("400 Bad Request", json!({ "error": "unsupported provider" }));
    }
    let disconnect = payload
        .get("disconnect")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if disconnect {
        let unit_id = state.runtime.ctx.family_link.unit_id();
        {
            let _lock = state.auth_file_lock.lock().unwrap();
            if let Err(e) = crate::ai_auth_store::disconnect_provider_credential(
                &state.config.state_dir,
                provider,
                Some(&unit_id),
            ) {
                return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
            }
        }
        let _ = state.runtime.ctx.reload_system2_from_disk();
        state.mark_ui_dirty();
        schedule_ai_auth_flock_sync(state);
        return HttpResponse::json(
            "200 OK",
            json!({ "ok": true, "status": build_auth_status(&state.ai_auth_path) }),
        );
    }

    let Some(raw_key) = payload.get("api_key").and_then(Value::as_str) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing api_key" }));
    };
    if raw_key.len() > MAX_API_KEY_BYTES {
        return HttpResponse::json("400 Bad Request", json!({ "error": "api_key exceeds 4096 bytes" }));
    }
    if raw_key.chars().any(char::is_control) {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "api_key must not contain control characters" }),
        );
    }
    let clean_key = raw_key.trim();
    if clean_key.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "api_key cannot be empty" }));
    }

    {
        let unit_id = state.runtime.ctx.family_link.unit_id();
        let _lock = state.auth_file_lock.lock().unwrap();
        if let Err(e) = crate::ai_auth_store::save_provider_credential(
            &state.config.state_dir,
            provider,
            StoredAuthCredential {
                credential: clean_key.to_string(),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: now_epoch_u64(),
                ..Default::default()
            },
            Some(&unit_id),
        ) {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
        }
    }

    let _ = state.runtime.ctx.reload_system2_from_disk();
    state.mark_ui_dirty();
    schedule_ai_auth_flock_sync(state);
    HttpResponse::json(
        "200 OK",
        json!({ "ok": true, "status": build_auth_status(&state.ai_auth_path) }),
    )
}

fn is_allowed_oauth_redirect_uri(redirect_uri: &str, host_header: &str) -> bool {
    let trimmed = redirect_uri.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if trimmed == "quack://oauth/callback" || trimmed.starts_with("quack://oauth/callback?") {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let auth = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    auth.eq_ignore_ascii_case(host_header.trim())
}

async fn handle_auth_oauth_start(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if provider != "openrouter" && provider != "openai" {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "oauth start supports openrouter or openai" }),
        );
    }
    let host_header = read_header(&req.headers, "host").unwrap_or("");
    let redirect_uri = payload
        .get("redirect_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("quack://oauth/callback");
    if !is_allowed_oauth_redirect_uri(redirect_uri, host_header) {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid redirect_uri" }));
    }

    let oauth_state = match csprng_hex(16) {
        Ok(s) => s,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let verifier_bytes = match csprng_bytes(32) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let code_verifier = URL_SAFE_NO_PAD.encode(&verifier_bytes);
    let challenge_digest = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(challenge_digest);
    let expires_at = now_epoch_u64() + OAUTH_STATE_TTL_SECS;

    let authorize_url = match provider {
        "openrouter" => {
            let mut u = reqwest::Url::parse("https://openrouter.ai/auth").unwrap();
            u.query_pairs_mut()
                .append_pair("callback_url", redirect_uri)
                .append_pair("code_challenge", &code_challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &oauth_state);
            u.to_string()
        }
        "openai" => {
            let mut u = reqwest::Url::parse("https://auth.openai.com/oauth/authorize").unwrap();
            u.query_pairs_mut()
                .append_pair("response_type", "code")
                .append_pair("client_id", "app_EMoamEEZ73f0CkXaXp7hrann")
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("scope", "openid profile email offline_access")
                .append_pair("code_challenge", &code_challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &oauth_state);
            u.to_string()
        }
        _ => unreachable!(),
    };

    {
        let now = now_epoch_u64();
        let mut guard = state.oauth_pending.lock().unwrap();
        guard.retain(|e| now < e.expires_at);
        if guard.len() >= MAX_OAUTH_PENDING {
            guard.remove(0);
        }
        guard.push(OAuthPendingEntry {
            provider: provider.to_string(),
            state: oauth_state.clone(),
            code_verifier,
            redirect_uri: redirect_uri.to_string(),
            expires_at,
        });
    }

    HttpResponse::json(
        "200 OK",
        json!({
            "provider": provider,
            "authorize_url": authorize_url,
            "state": oauth_state,
            "expires_at": expires_at,
        }),
    )
}

async fn handle_auth_oauth_exchange(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let state_param = payload
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if (provider != "openrouter" && provider != "openai") || state_param.is_empty() || code.is_empty() {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "provider, state, and code are required" }),
        );
    }
    if code.chars().any(char::is_control) || code.len() > MAX_API_KEY_BYTES {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid authorization code" }));
    }

    let entry = {
        let now = now_epoch_u64();
        let mut guard = state.oauth_pending.lock().unwrap();
        guard.retain(|e| now < e.expires_at);
        let mut matched_idx = None;
        for (idx, item) in guard.iter().enumerate() {
            if item.provider == provider
                && constant_time_eq(item.state.as_bytes(), state_param.as_bytes())
            {
                matched_idx = Some(idx);
            }
        }
        matched_idx.map(|i| guard.remove(i))
    };

    let Some(entry) = entry else {
        return HttpResponse::json(
            "401 Unauthorized",
            json!({ "error": "invalid or expired oauth state" }),
        );
    };

    let client = match reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(DEFAULT_IO_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": e.to_string() }));
        }
    };

    let exchanged = match provider {
        "openrouter" => {
            client
                .post("https://openrouter.ai/api/v1/auth/keys")
                .json(&json!({
                    "code": code,
                    "code_verifier": entry.code_verifier,
                    "code_challenge_method": "S256",
                }))
                .send()
                .await
        }
        "openai" => {
            let mut form_url = reqwest::Url::parse("https://localhost/").unwrap();
            form_url.query_pairs_mut().extend_pairs([
                ("grant_type", "authorization_code"),
                ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
                ("code", code),
                ("redirect_uri", entry.redirect_uri.as_str()),
                ("code_verifier", entry.code_verifier.as_str()),
            ]);
            let form_body = form_url.query().unwrap_or("").to_string();
            client
                .post("https://auth.openai.com/api/accounts/oauth/token")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(form_body)
                .send()
                .await
        }
        _ => unreachable!(),
    };

    let resp = match exchanged {
        Ok(r) => r,
        Err(e) => {
            return HttpResponse::json(
                "502 Bad Gateway",
                json!({ "error": format!("oauth token exchange failed: {e}") }),
            );
        }
    };
    if !resp.status().is_success() {
        return HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": format!("oauth provider returned HTTP {}", resp.status().as_u16()) }),
        );
    }
    let body_json: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return HttpResponse::json(
                "502 Bad Gateway",
                json!({ "error": format!("invalid oauth token json: {e}") }),
            );
        }
    };
    let credential = body_json
        .get("key")
        .or_else(|| body_json.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_string);
    let Some(credential) = credential else {
        return HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": "oauth provider response missing credential" }),
        );
    };
    let refresh_token = body_json
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_string);

    {
        let unit_id = state.runtime.ctx.family_link.unit_id();
        let _lock = state.auth_file_lock.lock().unwrap();
        if let Err(e) = crate::ai_auth_store::save_provider_credential(
            &state.config.state_dir,
            provider,
            StoredAuthCredential {
                credential,
                refresh_token,
                source: "oauth".to_string(),
                updated_at: now_epoch_u64(),
                owner_unit_id: Some(unit_id.clone()),
                ..Default::default()
            },
            Some(&unit_id),
        ) {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
        }
    }

    let _ = state.runtime.ctx.reload_system2_from_disk();
    state.mark_ui_dirty();
    schedule_ai_auth_flock_sync(state);
    HttpResponse::json(
        "200 OK",
        json!({ "ok": true, "status": build_auth_status(&state.ai_auth_path) }),
    )
}

async fn handle_auth_codex_device_start(state: &Arc<CompanionState>) -> HttpResponse {
    match crate::codex_auth::start_device_code_login(None).await {
        Ok(challenge) => {
            *state.codex_device_pending.lock().unwrap() = Some(challenge.clone());
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "user_code": challenge.user_code,
                    "verification_url": challenge.verification_url,
                    "interval_secs": challenge.interval_secs,
                    "expires_at": challenge.expires_at,
                }),
            )
        }
        Err(err) => HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_auth_codex_device_poll(state: &Arc<CompanionState>) -> HttpResponse {
    let challenge = {
        let guard = state.codex_device_pending.lock().unwrap();
        guard.clone()
    };
    let Some(challenge) = challenge else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "no active ChatGPT device sign-in challenge" }),
        );
    };
    if now_epoch_u64() >= challenge.expires_at {
        *state.codex_device_pending.lock().unwrap() = None;
        return HttpResponse::json(
            "410 Gone",
            json!({ "error": "ChatGPT device sign-in code expired; start again" }),
        );
    }

    match crate::codex_auth::poll_device_code_once(&challenge, None).await {
        Ok(crate::codex_auth::CodexDevicePollOutcome::Pending) => HttpResponse::json(
            "200 OK",
            json!({ "ok": true, "status": "pending" }),
        ),
        Ok(crate::codex_auth::CodexDevicePollOutcome::Authorized {
            authorization_code,
            code_verifier,
        }) => {
            let mut tokens = match crate::codex_auth::exchange_device_authorization_code(
                &authorization_code,
                &code_verifier,
                None,
            )
            .await
            {
                Ok(t) => t,
                Err(err) => {
                    return HttpResponse::json(
                        "502 Bad Gateway",
                        json!({ "error": err.to_string() }),
                    );
                }
            };
            tokens.owner_unit_id = Some(state.runtime.ctx.family_link.unit_id());
            {
                let _lock = state.auth_file_lock.lock().unwrap();
                if let Err(err) =
                    crate::codex_auth::save_codex_tokens(&state.config.state_dir, &tokens)
                {
                    return HttpResponse::json(
                        "500 Internal Server Error",
                        json!({ "error": err.to_string() }),
                    );
                }
            }
            *state.codex_device_pending.lock().unwrap() = None;
            let _ = state.runtime.ctx.reload_system2_from_disk();
            state.mark_ui_dirty();
            schedule_ai_auth_flock_sync(state);
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "status": "authorized",
                    "auth": build_auth_status(&state.ai_auth_path),
                }),
            )
        }
        Err(err) => HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_auth_xai_device_start(state: &Arc<CompanionState>) -> HttpResponse {
    match crate::xai_auth::start_xai_device_code_login(None).await {
        Ok(challenge) => {
            *state.xai_device_pending.lock().unwrap() = Some(challenge.clone());
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "user_code": challenge.user_code,
                    "verification_url": challenge.verification_uri_complete,
                    "verification_uri": challenge.verification_uri,
                    "interval_secs": challenge.interval_secs,
                    "expires_at": challenge.expires_at,
                }),
            )
        }
        Err(err) => HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_auth_xai_device_poll(state: &Arc<CompanionState>) -> HttpResponse {
    let challenge = {
        let guard = state.xai_device_pending.lock().unwrap();
        guard.clone()
    };
    let Some(challenge) = challenge else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "no active xAI device sign-in challenge" }),
        );
    };
    if now_epoch_u64() >= challenge.expires_at {
        *state.xai_device_pending.lock().unwrap() = None;
        return HttpResponse::json(
            "410 Gone",
            json!({ "error": "xAI device sign-in code expired; start again" }),
        );
    }

    match crate::xai_auth::poll_xai_device_code_once(&challenge, None).await {
        Ok(crate::xai_auth::XaiDevicePollOutcome::Pending) => HttpResponse::json(
            "200 OK",
            json!({ "ok": true, "status": "pending" }),
        ),
        Ok(crate::xai_auth::XaiDevicePollOutcome::SlowDown { extra_secs }) => HttpResponse::json(
            "200 OK",
            json!({ "ok": true, "status": "slow_down", "extra_secs": extra_secs }),
        ),
        Ok(crate::xai_auth::XaiDevicePollOutcome::Authorized(mut tokens)) => {
            tokens.owner_unit_id = Some(state.runtime.ctx.family_link.unit_id());
            {
                let _lock = state.auth_file_lock.lock().unwrap();
                if let Err(err) =
                    crate::xai_auth::save_xai_tokens(&state.config.state_dir, &tokens)
                {
                    return HttpResponse::json(
                        "500 Internal Server Error",
                        json!({ "error": err.to_string() }),
                    );
                }
            }
            *state.xai_device_pending.lock().unwrap() = None;
            let _ = state.runtime.ctx.reload_system2_from_disk();
            state.mark_ui_dirty();
            schedule_ai_auth_flock_sync(state);
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "status": "authorized",
                    "auth": build_auth_status(&state.ai_auth_path),
                }),
            )
        }
        Err(err) => HttpResponse::json(
            "502 Bad Gateway",
            json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_auth_voice_provider(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let voice_provider = payload
        .get("voice_provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    let codex_voice = payload
        .get("codex_voice")
        .and_then(Value::as_str)
        .map(str::to_string);
    let xai_voice = payload
        .get("xai_voice")
        .and_then(Value::as_str)
        .map(str::to_string);
    if voice_provider.is_none() && codex_voice.is_none() && xai_voice.is_none() {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "voice_provider, codex_voice, or xai_voice is required" }),
        );
    }
    let patch = crate::state::SettingsPatch {
        voice_provider,
        codex_voice,
        xai_voice,
        ..Default::default()
    };
    if let Err(err) = state.runtime.ctx.settings.patch(patch) {
        return HttpResponse::json("400 Bad Request", json!({ "error": err }));
    }
    {
        let _lock = state.auth_file_lock.lock().unwrap();
        let _ = crate::ai_auth_store::bump_voice_prefs_revision(
            &state.config.state_dir,
            &state.runtime.ctx.family_link.unit_id(),
        );
    }
    state.mark_ui_dirty();
    schedule_ai_auth_flock_sync(state);
    let updated = state.runtime.ctx.settings.get();
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "voice_provider": updated.voice_provider,
            "codex_voice": updated.codex_voice,
            "xai_voice": updated.xai_voice,
        }),
    )
}

fn build_ai_config_snapshot(state: &CompanionState) -> Value {
    let cfg = crate::ai_config::load_ai_config_readonly(&state.config.state_dir);
    let saved_auth = load_ai_auth(&state.ai_auth_path).unwrap_or_default();
    let local_key_entry = saved_auth.providers.get("local_server");
    let voice_runtime = state.runtime.ctx.voice_runtime_status();
    let current_settings = state.runtime.ctx.settings.get();
    let readiness = crate::state::evaluate_voice_readiness(
        &current_settings,
        &cfg,
        &saved_auth,
        voice_runtime.active_provider.as_deref(),
    );
    let system2_active: Vec<Value> = state
        .runtime
        .ctx
        .system2
        .active_providers_summary()
        .into_iter()
        .map(|(id, roles)| json!({ "id": id, "roles": roles }))
        .collect();
    json!({
        "local_server": {
            "base_url": cfg.local_server.base_url,
            "allow_lan_http": cfg.local_server.allow_lan_http,
            "allow_loopback": cfg.local_server.allow_loopback,
            "allow_tailscale": cfg.local_server.allow_tailscale,
            "has_api_key": local_key_entry.is_some(),
            "api_key_hint": local_key_entry.map(|e| redact_secret_hint(&e.credential)),
        },
        "local_realtime": cfg.local_realtime,
        "local_modular": cfg.local_modular,
        "system2": cfg.system2,
        "gemini_voice": cfg.gemini_voice,
        "voice_runtime": {
            "active_provider": voice_runtime.active_provider,
            "active_model": voice_runtime.active_model,
            "effective_voice_provider": readiness.effective_voice_provider,
            "voice_ready": readiness.ready,
            "voice_unready_reason": readiness.unready_reason,
            "cooldowns_until": voice_runtime.cooldowns_until,
            "billing_alerts": state.runtime.ctx.api_usage.summary().billing_alerts,
            "by_provider": state.runtime.ctx.api_usage.summary().by_provider,
        },
        "system2_active": system2_active,
        "system2_revision": state.runtime.ctx.system2.config_revision(),
    })
}

async fn handle_ai_local_server(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let current = crate::ai_config::load_ai_config_readonly(&state.config.state_dir);
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| current.local_server.base_url.clone());
    let allow_lan_http = payload
        .get("allow_lan_http")
        .and_then(Value::as_bool)
        .unwrap_or(current.local_server.allow_lan_http);
    let allow_loopback = payload
        .get("allow_loopback")
        .and_then(Value::as_bool)
        .unwrap_or(current.local_server.allow_loopback);
    let allow_tailscale = payload
        .get("allow_tailscale")
        .and_then(Value::as_bool)
        .unwrap_or(current.local_server.allow_tailscale);

    if !base_url.is_empty()
        && let Err(err) = crate::system2::validate_provider_url_with_policy(
            &base_url,
            allow_loopback,
            allow_lan_http,
            allow_tailscale,
        )
    {
        return HttpResponse::json("400 Bad Request", json!({ "error": err.to_string() }));
    }

    let unit_id = state.runtime.ctx.family_link.unit_id();
    let clear_api_key = payload
        .get("clear_api_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if clear_api_key {
        let _lock = state.auth_file_lock.lock().unwrap();
        let _ = crate::ai_auth_store::disconnect_provider_credential(
            &state.config.state_dir,
            "local_server",
            Some(&unit_id),
        );
    } else if let Some(raw_key) = payload
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if raw_key.len() > MAX_API_KEY_BYTES || raw_key.chars().any(char::is_control) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "invalid local server api_key" }),
            );
        }
        let _lock = state.auth_file_lock.lock().unwrap();
        if let Err(e) = crate::ai_auth_store::save_provider_credential(
            &state.config.state_dir,
            "local_server",
            StoredAuthCredential {
                credential: raw_key.to_string(),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: now_epoch_u64(),
                ..Default::default()
            },
            Some(&unit_id),
        ) {
            return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
        }
    }

    let apply_preset = payload
        .get("apply_preset")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let discovered = payload.get("discovered_models");
    let voice_opt = payload
        .get("voice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::voice_openai_realtime::resolve_local_voice);

    let mut next_voice_provider: Option<String> = None;
    let update_res = crate::ai_config::update_ai_config(
        &state.config.state_dir,
        Some(&unit_id),
        |cfg| {
            cfg.local_server.base_url = base_url.clone();
            cfg.local_server.allow_lan_http = allow_lan_http;
            cfg.local_server.allow_loopback = allow_loopback;
            cfg.local_server.allow_tailscale = allow_tailscale;
            let switches_s2_to_local = matches!(
                apply_preset.as_deref(),
                Some(
                    "voice_and_brain"
                        | "voice_realtime_and_brain"
                        | "voice_modular_and_brain"
                        | "brain_only"
                )
            );
            let s2_currently_local = matches!(
                cfg.system2.preset.trim().to_ascii_lowercase().as_str(),
                "" | "auto" | "local_server"
            );
            if let Some(d) = discovered {
                if let Some(m) = d.get("realtime").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cfg.local_realtime.model = m.trim().to_string();
                }
                if let Some(m) = d.get("asr").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cfg.local_modular.asr_model = m.trim().to_string();
                }
                if let Some(m) = d.get("chat").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cfg.local_modular.llm_model = m.trim().to_string();
                    if switches_s2_to_local || s2_currently_local {
                        cfg.system2.model = m.trim().to_string();
                    }
                }
                if let Some(m) = d.get("tts").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cfg.local_modular.tts_model = m.trim().to_string();
                }
            }
            if let Some(ref v) = voice_opt {
                cfg.local_realtime.voice = v.clone();
                cfg.local_modular.tts_voice = v.clone();
            }
            match apply_preset.as_deref() {
                Some("voice_and_brain" | "voice_realtime_and_brain") => {
                    cfg.local_realtime.enabled = true;
                    cfg.local_realtime.use_shared_server = true;
                    cfg.system2.preset = "local_server".to_string();
                    next_voice_provider = Some("local_realtime".to_string());
                }
                Some("voice_modular_and_brain") => {
                    cfg.local_modular.enabled = true;
                    cfg.local_modular.use_shared_server = true;
                    cfg.system2.preset = "local_server".to_string();
                    next_voice_provider = Some("local_modular".to_string());
                }
                Some("voice_only") => {
                    cfg.local_realtime.enabled = true;
                    cfg.local_realtime.use_shared_server = true;
                    next_voice_provider = Some("local_realtime".to_string());
                }
                Some("brain_only") => {
                    cfg.system2.preset = "local_server".to_string();
                }
                _ => {}
            }
            crate::ai_config::validate_runtime_ai_config(cfg)?;
            Ok(())
        },
    );
    if let Err(err) = update_res {
        return HttpResponse::json("400 Bad Request", json!({ "error": err }));
    }

    if let Some(vp) = next_voice_provider {
        let _ = state.runtime.ctx.settings.patch(crate::state::SettingsPatch {
            voice_provider: Some(vp),
            ..Default::default()
        });
        let _lock = state.auth_file_lock.lock().unwrap();
        let _ = crate::ai_auth_store::bump_voice_prefs_revision(&state.config.state_dir, &unit_id);
    }

    let _ = state.runtime.ctx.reload_system2_from_disk();
    state.runtime.ctx.events.publish(crate::events::QuackEvent::Custom {
        topic: "ai_config_changed".to_string(),
        payload: json!({ "source": "companion_local_server" }),
    });
    state.mark_ui_dirty();
    schedule_ai_auth_flock_sync(state);

    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "ai_config": build_ai_config_snapshot(state),
            "auth": build_auth_status(&state.ai_auth_path),
            "settings": state.runtime.ctx.settings.get(),
        }),
    )
}

async fn handle_ai_voice(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };

    let voice_provider = payload
        .get("voice_provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    let codex_voice = payload
        .get("codex_voice")
        .and_then(Value::as_str)
        .map(str::to_string);
    let xai_voice = payload
        .get("xai_voice")
        .and_then(Value::as_str)
        .map(str::to_string);
    let gemini_voice = payload
        .get("gemini_voice")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string());

    let parsed_realtime: Option<crate::ai_config::LocalRealtimeVoiceConfig> = match payload
        .get("local_realtime")
    {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(c) => Some(c),
            Err(e) => {
                return HttpResponse::json(
                    "400 Bad Request",
                    json!({ "error": format!("invalid local_realtime config: {e}") }),
                );
            }
        },
        _ => None,
    };
    let parsed_modular: Option<crate::ai_config::LocalModularVoiceConfig> = match payload
        .get("local_modular")
    {
        Some(v) if !v.is_null() => match serde_json::from_value(v.clone()) {
            Ok(c) => Some(c),
            Err(e) => {
                return HttpResponse::json(
                    "400 Bad Request",
                    json!({ "error": format!("invalid local_modular config: {e}") }),
                );
            }
        },
        _ => None,
    };

    // Validate any explicit override URLs before persisting.
    if let Some(ref rt) = parsed_realtime
        && !rt.use_shared_server
        && !rt.base_url.trim().is_empty()
    {
        let opts = crate::voice_openai_realtime::LocalRealtimeConnectOptions {
            base_url: rt.base_url.clone(),
            allow_lan_http: rt.allow_lan_http,
            allow_loopback: rt.allow_loopback,
            allow_tailscale: rt.allow_tailscale,
            ..Default::default()
        };
        if let Err(err) = crate::voice_openai_realtime::build_local_realtime_ws_url(&opts, &rt.model)
        {
            return HttpResponse::json("400 Bad Request", json!({ "error": err.to_string() }));
        }
    }
    if let Some(ref md) = parsed_modular
        && !md.use_shared_server
    {
        for raw_url in [&md.asr_base_url, &md.llm_base_url, &md.tts_base_url] {
            if !raw_url.trim().is_empty()
                && let Err(err) = crate::system2::validate_provider_url_with_policy(
                    raw_url,
                    md.allow_loopback,
                    md.allow_lan_http,
                    md.allow_tailscale,
                )
            {
                return HttpResponse::json("400 Bad Request", json!({ "error": err.to_string() }));
            }
        }
    }

    let room_override_explicit = payload.get("room_override").and_then(Value::as_bool);
    let room_override = room_override_explicit.unwrap_or(false);
    let skip_flock_broadcast = payload
        .get("skip_flock_broadcast")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Runtime voice configs never accept `api_key_env` (reserved strictly for static `quack.toml`).
    let parsed_realtime = parsed_realtime.map(|mut rt| {
        rt.api_key_env.clear();
        rt
    });
    let parsed_modular = parsed_modular.map(|mut md| {
        md.api_key_env.clear();
        md
    });

    if voice_provider.is_some()
        || codex_voice.is_some()
        || xai_voice.is_some()
        || room_override_explicit.is_some()
    {
        let next_home_overrides = if voice_provider.is_some() || room_override_explicit.is_some() {
            let mut overrides = state.runtime.ctx.settings.get().home_overrides;
            if room_override {
                overrides.insert("voice_provider".to_string());
                Some(overrides)
            } else if overrides.remove("voice_provider") {
                Some(overrides)
            } else {
                None
            }
        } else {
            None
        };
        let patch = crate::state::SettingsPatch {
            voice_provider: voice_provider.clone(),
            codex_voice,
            xai_voice,
            home_overrides: next_home_overrides,
            ..Default::default()
        };
        if let Err(err) = state.runtime.ctx.settings.patch(patch) {
            return HttpResponse::json("400 Bad Request", json!({ "error": err }));
        }
    }

    let unit_id = state.runtime.ctx.family_link.unit_id();
    let enable_realtime_from_mode = voice_provider.as_deref() == Some("local_realtime");
    let enable_modular_from_mode = voice_provider.as_deref() == Some("local_modular");
    let modifies_shared_ai_config =
        parsed_realtime.is_some() || parsed_modular.is_some() || gemini_voice.is_some();
    if modifies_shared_ai_config || (!room_override && (enable_realtime_from_mode || enable_modular_from_mode)) {
        if let Err(err) = crate::ai_config::update_ai_config(
            &state.config.state_dir,
            Some(&unit_id),
            |cfg| {
                if let Some(mut rt) = parsed_realtime.clone() {
                    rt.api_key_env.clear();
                    rt.voice = crate::voice_openai_realtime::resolve_local_voice(&rt.voice);
                    rt.silence_duration_ms = rt.silence_duration_ms.clamp(200, 1500);
                    rt.uplink_batch_ms = rt.uplink_batch_ms.clamp(20, 200);
                    cfg.local_realtime = rt;
                }
                if let Some(mut md) = parsed_modular.clone() {
                    md.api_key_env.clear();
                    md.tts_voice = crate::voice_openai_realtime::resolve_local_voice(&md.tts_voice);
                    md.silence_duration_ms = md.silence_duration_ms.clamp(200, 1500);
                    cfg.local_modular = md;
                }
                if enable_realtime_from_mode {
                    cfg.local_realtime.enabled = true;
                }
                if enable_modular_from_mode {
                    cfg.local_modular.enabled = true;
                }
                if let Some(ref gv) = gemini_voice {
                    cfg.gemini_voice = gv.clone();
                }
                crate::ai_config::validate_runtime_ai_config(cfg)?;
                Ok(())
            },
        ) {
            return HttpResponse::json("400 Bad Request", json!({ "error": err }));
        }
    } else if room_override && (enable_realtime_from_mode || enable_modular_from_mode) {
        let cur = crate::ai_config::load_ai_config_readonly(&state.config.state_dir);
        let need_rt = enable_realtime_from_mode && !cur.local_realtime.enabled;
        let need_md = enable_modular_from_mode && !cur.local_modular.enabled;
        if need_rt || need_md {
            if let Err(err) = crate::ai_config::update_ai_config_local_only(
                &state.config.state_dir,
                |cfg| {
                    if need_rt {
                        cfg.local_realtime.enabled = true;
                    }
                    if need_md {
                        cfg.local_modular.enabled = true;
                    }
                    Ok(())
                },
            ) {
                return HttpResponse::json("500 Internal Server Error", json!({ "error": err }));
            }
        }
    }

    if !room_override {
        {
            let _lock = state.auth_file_lock.lock().unwrap();
            let _ =
                crate::ai_auth_store::bump_voice_prefs_revision(&state.config.state_dir, &unit_id);
        }
        if !skip_flock_broadcast {
            schedule_ai_auth_flock_sync(state);
        }
    }
    state.runtime.ctx.events.publish(crate::events::QuackEvent::Custom {
        topic: "ai_config_changed".to_string(),
        payload: json!({
            "source": "companion_ai_voice",
            "room_override": room_override,
        }),
    });
    state.mark_ui_dirty();

    let updated = state.runtime.ctx.settings.get();
    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "voice_provider": updated.voice_provider,
            "codex_voice": updated.codex_voice,
            "xai_voice": updated.xai_voice,
            "home_overrides": updated.home_overrides,
            "ai_config": build_ai_config_snapshot(state),
        }),
    )
}

async fn handle_ai_system2(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(mut s2_cfg) = serde_json::from_slice::<crate::ai_config::RuntimeSystem2Config>(&req.body)
    else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid system2 json" }));
    };

    s2_cfg.preset = s2_cfg.preset.trim().to_ascii_lowercase();
    if s2_cfg.preset.is_empty() {
        s2_cfg.preset = "auto".to_string();
    }
    if !crate::ai_config::is_valid_system2_preset(&s2_cfg.preset) {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": format!("unsupported system2 preset: '{}'", s2_cfg.preset) }),
        );
    }
    s2_cfg.model = s2_cfg.model.trim().to_string();
    s2_cfg.custom_base_url = s2_cfg.custom_base_url.trim().to_string();

    crate::ai_config::sanitize_role_override(&mut s2_cfg.boards_override);
    crate::ai_config::sanitize_role_override(&mut s2_cfg.canvas_override);
    crate::ai_config::sanitize_role_override(&mut s2_cfg.reasoning_override);

    // Validate custom base URLs and role override providers up front before committing to disk.
    if !s2_cfg.custom_base_url.is_empty()
        && let Err(err) = crate::system2::validate_provider_url_with_policy(
            &s2_cfg.custom_base_url,
            s2_cfg.allow_loopback,
            s2_cfg.allow_lan_http,
            s2_cfg.allow_tailscale,
        )
    {
        return HttpResponse::json("400 Bad Request", json!({ "error": err.to_string() }));
    }
    for ov in [
        &s2_cfg.boards_override,
        &s2_cfg.canvas_override,
        &s2_cfg.reasoning_override,
    ] {
        if !crate::ai_config::is_valid_override_provider(&ov.provider) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": format!("unsupported role override provider: '{}'", ov.provider) }),
            );
        }
    }

    let unit_id = state.runtime.ctx.family_link.unit_id();
    let prev = crate::ai_config::load_ai_config_readonly(&state.config.state_dir);
    let prev_preset = prev.system2.preset.trim().to_ascii_lowercase();
    let preset_changed = s2_cfg.preset != prev_preset;
    let model_lower = s2_cfg.model.to_ascii_lowercase();
    let is_cloud_preset = matches!(s2_cfg.preset.as_str(), "gemini" | "openai" | "anthropic");
    let is_local_only_model = model_lower.starts_with("qwen")
        || model_lower.starts_with("llama")
        || model_lower.starts_with("deepseek");
    // Only strip OpenRouter-style `org/model` slashes on direct cloud presets (`gemini`/`openai`/
    // `anthropic`), preserving HuggingFace/vLLM/MLX `org/model` IDs on `local_server` and `auto`.
    let has_slash_on_cloud_preset = is_cloud_preset && s2_cfg.model.contains('/');
    if (preset_changed && s2_cfg.model == prev.system2.model.trim())
        || has_slash_on_cloud_preset
        || (is_cloud_preset && is_local_only_model)
    {
        s2_cfg.model = String::new();
    }

    // Validate candidate RuntimeAiConfig & System 2 router construction BEFORE writing `ai-config.json`.
    let mut candidate_ai = prev.clone();
    candidate_ai.system2 = s2_cfg.clone();
    if let Err(err) = crate::ai_config::validate_runtime_ai_config(&candidate_ai) {
        return HttpResponse::json("400 Bad Request", json!({ "error": err }));
    }
    let effective_candidate = candidate_ai.build_effective_system2_config(
        &crate::system2::System2Config::default(),
        &state.config.state_dir,
        "GEMINI_API_KEY",
    );
    if let Err(err) = crate::system2::System2Router::from_config_with_state_dir(
        &effective_candidate,
        Some(&state.config.state_dir),
    ) {
        return HttpResponse::json("400 Bad Request", json!({ "error": err.to_string() }));
    }

    if let Err(err) = crate::ai_config::update_ai_config(
        &state.config.state_dir,
        Some(&unit_id),
        |cfg| {
            cfg.system2 = s2_cfg;
            Ok(())
        },
    ) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": err }));
    }

    let reload_rev = match state.runtime.ctx.reload_system2_from_disk() {
        Ok(rev) => rev,
        Err(err) => {
            // Roll back on invalid router construction so live System 2 stays healthy.
            let _ = crate::ai_config::save_ai_config(&state.config.state_dir, &prev);
            let _ = state.runtime.ctx.reload_system2_from_disk();
            return HttpResponse::json("400 Bad Request", json!({ "error": err }));
        }
    };

    state.runtime.ctx.events.publish(crate::events::QuackEvent::Custom {
        topic: "ai_config_changed".to_string(),
        payload: json!({
            "source": "companion_system2",
            "system2_revision": reload_rev,
        }),
    });
    state.mark_ui_dirty();
    schedule_ai_auth_flock_sync(state);

    HttpResponse::json(
        "200 OK",
        json!({
            "ok": true,
            "system2_revision": reload_rev,
            "ai_config": build_ai_config_snapshot(state),
        }),
    )
}

async fn handle_ai_probe(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let payload: Value = if req.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => {
                return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
            }
        }
    };
    let saved = crate::ai_config::load_ai_config_readonly(&state.config.state_dir);
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| saved.local_server.base_url.clone());
    if base_url.trim().is_empty() {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "base_url is required to probe a server" }),
        );
    }
    let allow_lan_http = payload
        .get("allow_lan_http")
        .and_then(Value::as_bool)
        .unwrap_or(saved.local_server.allow_lan_http);
    let allow_loopback = payload
        .get("allow_loopback")
        .and_then(Value::as_bool)
        .unwrap_or(saved.local_server.allow_loopback);
    let allow_tailscale = payload
        .get("allow_tailscale")
        .and_then(Value::as_bool)
        .unwrap_or(saved.local_server.allow_tailscale);
    let target_origin = crate::security::normalized_url_origin(&base_url);
    let saved_origin = crate::security::normalized_url_origin(&saved.local_server.base_url);
    let matches_saved_origin = target_origin.is_some() && target_origin == saved_origin;
    let api_key = payload
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if matches_saved_origin {
                resolve_provider_api_key(&state.config.state_dir, "local_server", "")
            } else {
                None
            }
        });

    match crate::ai_config::probe_ai_server(
        &base_url,
        api_key.as_deref(),
        allow_lan_http,
        allow_loopback,
        allow_tailscale,
    )
    .await
    {
        Ok(res) => HttpResponse::json("200 OK", json!(res)),
        Err(err) => HttpResponse::json("400 Bad Request", json!({ "error": err })),
    }
}

fn build_ai_auth_flock_snapshot(
    state_dir: &Path,
    unit_id: &str,
    settings: &crate::state::DeviceSettings,
) -> Result<Option<crate::family_link::AiAuthFlockUpdate>, String> {
    crate::ai_auth_store::build_flock_snapshot(state_dir, unit_id, settings)
}

/// Push the current local AI subscriptions & voice routing snapshot to all trusted `SameHome`
/// Flock peers (used both by Companion mutations and after local OAuth refresh-token rotation).
pub async fn push_local_ai_auth_to_flock(
    state_dir: &Path,
    family_link: &crate::family_link::FamilyLinkService,
    settings: &crate::state::SettingsStore,
) {
    if !family_link.ha_peers().iter().any(|(_, _, trusted)| *trusted) {
        return;
    }
    let unit_id = family_link.unit_id();
    let snap = settings.get();
    if let Ok(Some(update)) = build_ai_auth_flock_snapshot(state_dir, &unit_id, &snap) {
        let _ = family_link.push_ai_auth_update(&update).await;
    }
}

fn schedule_ai_auth_flock_sync(state: &Arc<CompanionState>) {
    let state = Arc::clone(state);
    tokio::spawn(async move { sync_ai_auth_flock(&state).await });
}

async fn sync_ai_auth_flock(state: &CompanionState) {
    let fl = &state.runtime.ctx.family_link;
    if !state.running.load(Ordering::Acquire) || !fl.ha_peers().iter().any(|(_, _, trusted)| *trusted)
    {
        return;
    }
    let _sync = state.ai_auth_flock_sync_lock.lock().await;
    let update = {
        let _lock = state.auth_file_lock.lock().unwrap();
        let snap = state.runtime.ctx.settings.get();
        let Ok(Some(update)) =
            build_ai_auth_flock_snapshot(&state.config.state_dir, &fl.unit_id(), &snap)
        else {
            return;
        };
        update
    };
    for (id, delivered) in fl.push_ai_auth_update(&update).await {
        let mut reports = state.ai_auth_flock_delivered.lock().unwrap();
        if delivered {
            reports.insert(id, update.revision.clone());
        } else {
            reports.remove(&id);
        }
    }
    state.mark_ui_dirty();
}

fn ai_auth_flock_peer(state: &CompanionState, req: &ParsedRequest, source: SocketAddr) -> bool {
    ha_secure_transport(state, &req.headers, source)
        && authenticate_peer_bearer(state, req)
            .is_some_and(|peer| state.runtime.ctx.family_link.can_sync_ai_auth(&peer))
}

fn valid_flock_revision(rev: &crate::family_link::AiAuthFlockRevision) -> bool {
    uuid::Uuid::parse_str(&rev.unit_id).is_ok()
        && rev.timestamp_ms > 0
        && rev.timestamp_ms <= ha_now_ms().saturating_add(3_600_000)
}

async fn handle_ai_auth_flock_update(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    source: SocketAddr,
) -> HttpResponse {
    if !ai_auth_flock_peer(state, req, source) {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "secure same-home link required" }),
        );
    }
    let Ok(update) = serde_json::from_slice::<crate::family_link::AiAuthFlockUpdate>(&req.body)
    else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid ai-auth sync payload" }),
        );
    };
    if !valid_flock_revision(&update.revision) {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid ai-auth revision" }),
        );
    }
    if let Some(ref vrev) = update.voice_prefs_revision
        && !valid_flock_revision(vrev)
    {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid voice_prefs_revision" }),
        );
    }

    // Validate every synced provider, per-provider revision, tombstone, and secret hygiene
    // before touching disk.
    for (provider_id, entry) in &update.providers {
        if !ai_provider_catalog()
            .iter()
            .any(|(id, _, _)| *id == provider_id)
        {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": format!("unsupported synced provider: {provider_id}") }),
            );
        }
        if let Some(ref erev) = entry.revision
            && !valid_flock_revision(erev)
        {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": format!("invalid revision for provider: {provider_id}") }),
            );
        }
        let valid_secret = |s: &str| {
            let t = s.trim();
            !t.is_empty() && t.len() <= MAX_API_KEY_BYTES && !t.chars().any(char::is_control)
        };
        if !valid_secret(&entry.credential) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "invalid synced provider credential" }),
            );
        }
        if let Some(ref rt) = entry.refresh_token
            && !valid_secret(rt)
        {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "invalid synced provider refresh_token" }),
            );
        }
    }
    for (provider_id, tomb_rev) in &update.tombstones {
        if !ai_provider_catalog()
            .iter()
            .any(|(id, _, _)| *id == provider_id)
        {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": format!("unsupported tombstone provider: {provider_id}") }),
            );
        }
        if !valid_flock_revision(tomb_rev) {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": format!("invalid tombstone revision for provider: {provider_id}") }),
            );
        }
    }

    if let Some(ref inc_cfg) = update.ai_config
        && let Err(err) = crate::ai_config::validate_runtime_ai_config(inc_cfg)
    {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": format!("invalid synced ai_config: {err}") }),
        );
    }

    let merge = {
        let _lock = state.auth_file_lock.lock().unwrap();
        match crate::ai_auth_store::merge_flock_update(&state.config.state_dir, &update) {
            Ok(outcome) => outcome,
            Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        }
    };

    match merge {
        crate::ai_auth_store::FlockMergeOutcome::Stale => {
            return HttpResponse::json(
                "409 Conflict",
                json!({ "error": "newer AI subscription state already applied" }),
            );
        }
        crate::ai_auth_store::FlockMergeOutcome::AlreadyCurrent => {
            return HttpResponse::json("200 OK", json!({ "ok": true }));
        }
        crate::ai_auth_store::FlockMergeOutcome::Applied {
            voice_prefs_updated,
            ai_config_updated,
            applied_providers,
        } => {
            if voice_prefs_updated
                && (update.voice_provider.is_some()
                    || update.codex_voice.is_some()
                    || update.xai_voice.is_some())
            {
                let cur_overrides = state.runtime.ctx.settings.get().home_overrides;
                let sync_voice_provider = if cur_overrides.contains("voice_provider") {
                    None
                } else {
                    update.voice_provider.clone()
                };
                if sync_voice_provider.is_some()
                    || update.codex_voice.is_some()
                    || update.xai_voice.is_some()
                {
                    let _ = state.runtime.ctx.settings.patch(crate::state::SettingsPatch {
                        voice_provider: sync_voice_provider,
                        codex_voice: update.codex_voice.clone(),
                        xai_voice: update.xai_voice.clone(),
                        ..Default::default()
                    });
                }
            }
            if ai_config_updated || applied_providers > 0 {
                let _ = state.runtime.ctx.reload_system2_from_disk();
            }
            state.mark_ui_dirty();
            schedule_ai_auth_flock_sync(state);
            log::info!(
                event = "ai_auth_flock_applied",
                applied_providers = applied_providers,
                voice_prefs_updated = voice_prefs_updated,
                ai_config_updated = ai_config_updated,
                revision_ms = update.revision.timestamp_ms;
                "applied synced Flock AI subscriptions"
            );
            HttpResponse::json("200 OK", json!({ "ok": true }))
        }
    }
}

async fn handle_ai_auth_flock_refresh(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    source: SocketAddr,
) -> HttpResponse {
    if !ai_auth_flock_peer(state, req, source) {
        return HttpResponse::json(
            "403 Forbidden",
            json!({ "error": "secure same-home link required" }),
        );
    }
    let Ok(body) = serde_json::from_slice::<crate::family_link::AiAuthRefreshRequest>(&req.body)
    else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid refresh request" }),
        );
    };
    let unit_id = state.runtime.ctx.family_link.unit_id();
    let failed_tok = body.failed_access_token.as_deref();
    let entry_res = match body.provider.as_str() {
        crate::codex_auth::CODEX_AUTH_PROVIDER_ID => {
            crate::codex_auth::resolve_codex_access_token_with_failed(
                &state.config.state_dir,
                None,
                body.force,
                failed_tok,
            )
            .await
            .map(|t| {
                let rev = crate::ai_auth_store::read_ai_auth_readonly(&state.config.state_dir)
                    .ok()
                    .and_then(|s| s.provider_revisions.get(crate::codex_auth::CODEX_AUTH_PROVIDER_ID).cloned());
                crate::family_link::SyncedAiAuthEntry {
                    credential: t.access_token,
                    refresh_token: t.refresh_token,
                    source: "oauth".into(),
                    updated_at: now_epoch_u64(),
                    expires_at: t.expires_at,
                    account_id: t.account_id,
                    residency: t.residency,
                    token_endpoint: None,
                    owner_unit_id: t.owner_unit_id.or(Some(unit_id.clone())),
                    revision: rev,
                }
            })
            .map_err(|e| e.to_string())
        }
        crate::xai_auth::XAI_AUTH_PROVIDER_ID => {
            crate::xai_auth::resolve_xai_access_token_with_failed(
                &state.config.state_dir,
                None,
                body.force,
                failed_tok,
            )
            .await
            .map(|t| {
                let rev = crate::ai_auth_store::read_ai_auth_readonly(&state.config.state_dir)
                    .ok()
                    .and_then(|s| s.provider_revisions.get(crate::xai_auth::XAI_AUTH_PROVIDER_ID).cloned());
                crate::family_link::SyncedAiAuthEntry {
                    credential: t.access_token,
                    refresh_token: t.refresh_token,
                    source: "oauth".into(),
                    updated_at: now_epoch_u64(),
                    expires_at: t.expires_at,
                    account_id: None,
                    residency: None,
                    token_endpoint: t.token_endpoint,
                    owner_unit_id: t.owner_unit_id.or(Some(unit_id.clone())),
                    revision: rev,
                }
            })
            .map_err(|e| e.to_string())
        }
        _ => {
            return HttpResponse::json(
                "400 Bad Request",
                json!({ "error": "unsupported refresh provider" }),
            );
        }
    };

    match entry_res {
        Ok(entry) => {
            schedule_ai_auth_flock_sync(state);
            HttpResponse::json(
                "200 OK",
                json!(crate::family_link::AiAuthRefreshResponse {
                    ok: true,
                    provider: body.provider,
                    entry,
                }),
            )
        }
        Err(err) => HttpResponse::json("502 Bad Gateway", json!({ "error": err })),
    }
}

fn is_lan_ha_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let mdns_suffix = format!(".{MDNS_TLD}");
    !lower.contains('.')
        || lower.ends_with(&mdns_suffix)
        || lower.ends_with(".lan")
        || lower.ends_with(".home")
        || lower.ends_with(".home.arpa")
        || lower.ends_with(".internal")
        || lower.ends_with(".ts.net")
}

/// Validate and normalize a Home Assistant base URL (`scheme://host[:port]`).
/// Allows `http://` on LAN/private/mDNS/Tailscale hosts, requires `https://` for public hosts,
/// and blocks loopback/link-local/metadata addresses unless `allow_loopback` is enabled for tests.
fn validate_ha_base_url(raw: &str, allow_loopback: bool) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid Home Assistant URL");
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| "invalid Home Assistant URL")?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("Home Assistant URL must use http:// or https://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Home Assistant URL must not include embedded credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Home Assistant URL must not include a query or fragment");
    }
    if url.path() != "" && url.path() != "/" {
        return Err("Home Assistant URL must be an origin without a subpath");
    }
    let host_str = url.host_str().ok_or("Home Assistant URL is missing a host")?;
    let host_lower = host_str.trim_end_matches('.').to_ascii_lowercase();
    let is_localhost_name = host_lower == "localhost" || host_lower.ends_with(".localhost");
    if is_localhost_name && !allow_loopback {
        return Err("loopback Home Assistant URLs are not allowed");
    }

    let allow_lan_policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpAndHttps,
        allow_loopback,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: true,
    };
    let public_only_policy = crate::security::SsrfPolicy {
        scheme: crate::security::HttpSchemePolicy::HttpsOnly,
        allow_loopback: false,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: false,
        block_env_placeholders: true,
    };

    let lan_allowed_for_http = if let Some(ip) = crate::security::parse_url_host_ip(host_str) {
        if crate::security::is_blocked_ip(ip, allow_lan_policy) {
            return Err("Home Assistant URL points to a blocked or loopback address");
        }
        crate::security::is_blocked_ip(ip, public_only_policy)
    } else if is_localhost_name {
        allow_loopback
    } else {
        is_lan_ha_hostname(host_str)
    };

    if scheme == "http" && !lan_allowed_for_http {
        return Err("use https:// for remote Home Assistant addresses");
    }

    let normalized = match url.port() {
        Some(port) => format!("{scheme}://{host_str}:{port}"),
        None => format!("{scheme}://{host_str}"),
    };
    Ok(normalized)
}

fn is_allowed_ha_app_redirect_uri(redirect_uri: &str, host_header: &str) -> bool {
    let trimmed = redirect_uri.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    if trimmed == "quack://ha/callback" {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let auth = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    auth.eq_ignore_ascii_case(host_header.trim())
}

fn is_current_owner(state: &CompanionState, id: &str) -> bool {
    state.sessions.lock().unwrap().iter().any(|session| {
        session.id == id && session.role == DeviceRole::Owner
    })
}

fn ha_secure_transport(state: &CompanionState, headers: &[(String, String)], peer: SocketAddr) -> bool {
    if !peer.ip().is_loopback() {
        return false;
    }
    if state.runtime.ctx.allow_loopback_http() && state.local_addr.ip().is_loopback() {
        return true;
    }
    let forwarded = |key| {
        let mut values = headers.iter().filter(|(name, _)| name == key).map(|(_, value)| value.as_str());
        let value = values.next()?;
        values.next().is_none().then_some(value)
    };
    forwarded("x-forwarded-proto").is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
        && forwarded("x-forwarded-host").and_then(split_host_and_port)
            .is_some_and(|(host, _)| is_valid_ts_net_host(&host))
}

#[derive(Serialize, Deserialize)]
struct HaFlockReceipt {
    revision: HaFlockRevision,
    identity: Option<String>,
}

fn ha_now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

const HA_FLOCK_FILE: &str = "ha-flock.json";

/// The marker is written before credentials are removed and survives a failed receipt write.
#[derive(Serialize, Deserialize)]
struct HaDisconnectTombstone {
    timestamp_ms: u64,
    // Display unlink commits the timestamp without needing a running Flock service.
    // The local service supplies its unit ID when it publishes the tombstone.
    unit_id: Option<String>,
}

fn read_ha_state_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("read Home Assistant state: {err}")),
    }
}

fn ha_flock_receipt(auth_path: &Path) -> Result<Option<HaFlockReceipt>, String> {
    read_ha_state_file(&auth_path.with_file_name(HA_FLOCK_FILE))?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("parse Flock HA receipt: {e}")))
        .transpose()
}

fn ha_disconnect_tombstone(auth_path: &Path) -> Result<Option<HaDisconnectTombstone>, String> {
    read_ha_state_file(&auth_path.with_file_name(HA_DISABLED_FILE))?
        .filter(|bytes| !bytes.is_empty() && bytes.as_slice() != b"disabled" && bytes.as_slice() != b"disabled\n")
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("parse HA disconnect tombstone: {e}")))
        .transpose()
}

fn persist_ha_flock_receipt(auth_path: &Path, update: &HaFlockUpdate) -> Result<(), String> {
    let receipt = HaFlockReceipt {
        revision: update.revision.clone(),
        identity: update.credentials.as_ref().map(StoredHaAuth::flock_identity),
    };
    let bytes = serde_json::to_vec(&receipt).map_err(|e| format!("serialize Flock HA state: {e}"))?;
    backup::write_file_atomic_durable(&auth_path.with_file_name(HA_FLOCK_FILE), &bytes, 0o600)
        .map_err(|e| format!("write Flock HA receipt: {e}"))
}

fn next_ha_flock_timestamp(auth_path: &Path, now: u64) -> Result<u64, String> {
    let receipt = ha_flock_receipt(auth_path)?.map_or(0, |r| r.revision.timestamp_ms);
    let tombstone = ha_disconnect_tombstone(auth_path)?.map_or(0, |t| t.timestamp_ms);
    receipt.max(tombstone).checked_add(1).map(|next| next.max(now))
        .ok_or_else(|| "Home Assistant revision exhausted".into())
}

/// Caller holds the HA file lock, so the marker, credentials and receipt describe the same commit.
fn ha_flock_snapshot_locked(state: &CompanionState) -> Result<Option<HaFlockUpdate>, String> {
    let auth_path = &state.ha_auth_path;
    let disabled = state.ha_disabled_path.exists();
    let previous = ha_flock_receipt(auth_path)?;
    let credentials = if disabled { None } else { load_stored_ha_auth(auth_path)? };
    let identity = credentials.as_ref().map(StoredHaAuth::flock_identity);
    if disabled && let Some(tombstone) = ha_disconnect_tombstone(auth_path)? {
        let revision = HaFlockRevision {
            timestamp_ms: tombstone.timestamp_ms,
            unit_id: tombstone.unit_id.unwrap_or_else(|| state.runtime.ctx.family_link.unit_id()),
        };
        let update = HaFlockUpdate { revision, credentials: None };
        if !previous.is_some_and(|receipt| receipt.identity.is_none() && receipt.revision == update.revision) {
            persist_ha_flock_receipt(auth_path, &update)?;
        }
        return Ok(Some(update));
    }
    if !disabled && credentials.is_none() {
        return Ok(None);
    }
    if let Some(receipt) = &previous && receipt.identity == identity {
        return Ok(Some(HaFlockUpdate { revision: receipt.revision.clone(), credentials }));
    }
    // Legacy markers and credentials written by the display login flow have only an mtime.
    let changed_at = if disabled { &state.ha_disabled_path } else { auth_path };
    let changed_at_ms = std::fs::metadata(changed_at).and_then(|meta| meta.modified())
        .ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or_else(ha_now_ms, |elapsed| elapsed.as_millis() as u64);
    let update = HaFlockUpdate {
        revision: HaFlockRevision {
            timestamp_ms: next_ha_flock_timestamp(auth_path, changed_at_ms)?,
            unit_id: state.runtime.ctx.family_link.unit_id(),
        },
        credentials,
    };
    persist_ha_flock_receipt(auth_path, &update)?;
    Ok(Some(update))
}

fn remove_ha_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove Home Assistant state: {err}")),
    }
}

fn write_ha_disconnect_locked(auth_path: &Path, tombstone: HaDisconnectTombstone) -> Result<(), String> {
    let bytes = serde_json::to_vec(&tombstone).map_err(|e| format!("serialize HA disconnect tombstone: {e}"))?;
    backup::write_file_atomic_durable(&auth_path.with_file_name(HA_DISABLED_FILE), &bytes, 0o600)
        .map_err(|e| format!("write HA disconnect tombstone: {e}"))?;
    remove_ha_file(auth_path)
}

/// Commit a local display unlink under the same HA file lock used by the Companion.
pub fn commit_display_ha_disconnect(
    auth_path: &Path,
    _lock: &crate::home_ha::HaAuthFileGuard,
) -> Result<(), String> {
    let timestamp_ms = next_ha_flock_timestamp(auth_path, ha_now_ms())?;
    write_ha_disconnect_locked(auth_path, HaDisconnectTombstone { timestamp_ms, unit_id: None })
}

fn save_ha_config_locked(state: &CompanionState, update: &HaFlockUpdate) -> Result<(), String> {
    if let Some(tokens) = &update.credentials {
        save_ha_auth_atomic(&state.ha_auth_path, tokens)?;
        remove_ha_file(&state.ha_disabled_path)?;
    } else {
        write_ha_disconnect_locked(&state.ha_auth_path, HaDisconnectTombstone {
            timestamp_ms: update.revision.timestamp_ms,
            unit_id: Some(update.revision.unit_id.clone()),
        })?;
    }
    persist_ha_flock_receipt(&state.ha_auth_path, update)
}

fn commit_local_ha_change(
    state: &CompanionState,
    credentials: Option<StoredHaAuth>,
) -> Result<Option<StoredHaAuth>, String> {
    let _guard = lock_ha_auth_file(&state.ha_auth_path)
        .map_err(|e| format!("lock Home Assistant credentials: {e}"))?;
    let previous = if credentials.is_none() {
        load_stored_ha_auth(&state.ha_auth_path).ok().flatten()
    } else {
        None
    };
    let update = HaFlockUpdate {
        revision: HaFlockRevision {
            timestamp_ms: next_ha_flock_timestamp(&state.ha_auth_path, ha_now_ms())?,
            unit_id: state.runtime.ctx.family_link.unit_id(),
        },
        credentials,
    };
    save_ha_config_locked(state, &update)?;
    state.ha_disconnect_epoch.fetch_add(1, Ordering::AcqRel);
    state.ha_oauth_pending.lock().unwrap().clear();
    Ok(previous)
}

fn schedule_ha_flock_sync(state: &Arc<CompanionState>) {
    let state = Arc::clone(state);
    tokio::spawn(async move { sync_ha_flock(&state).await });
}

async fn sync_ha_flock(state: &CompanionState) {
    let fl = &state.runtime.ctx.family_link;
    if !state.running.load(Ordering::Acquire) || !fl.ha_peers().iter().any(|(_, _, trusted)| *trusted) {
        return;
    }
    let _sync = state.ha_flock_sync_lock.lock().await;
    let update = {
        let Ok(_file_guard) = lock_ha_auth_file(&state.ha_auth_path) else { return };
        let Ok(Some(update)) = ha_flock_snapshot_locked(state) else { return };
        update
    };
    for (id, delivered) in fl.push_ha_update(&update).await {
        let mut reports = state.ha_flock_delivered.lock().unwrap();
        if delivered {
            reports.insert(id, update.revision.clone());
        } else {
            reports.remove(&id);
        }
    }
    state.mark_ui_dirty();
}

fn ha_flock_peer(state: &CompanionState, req: &ParsedRequest, source: SocketAddr) -> bool {
    ha_secure_transport(state, &req.headers, source)
        && authenticate_peer_bearer(state, req)
            .is_some_and(|peer| state.runtime.ctx.family_link.can_sync_ha(&peer))
}

async fn handle_ha_flock_update(state: &Arc<CompanionState>, req: &ParsedRequest, source: SocketAddr) -> HttpResponse {
    let secured_link_required = || HttpResponse::json("403 Forbidden", json!({"error": "secure same-home link required"}));
    if !ha_flock_peer(state, req, source) {
        return secured_link_required();
    }
    let Ok(mut update) = serde_json::from_slice::<HaFlockUpdate>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid HA sync payload"}));
    };
    if uuid::Uuid::parse_str(&update.revision.unit_id).is_err()
        || update.revision.timestamp_ms == 0
        || update.revision.timestamp_ms > ha_now_ms().saturating_add(3_600_000)
    {
        return HttpResponse::json("400 Bad Request", json!({"error": "invalid HA revision"}));
    }
    let conflict = || HttpResponse::json("409 Conflict", json!({"error": "newer HA change already applied"}));
    let read_error = || HttpResponse::json("500 Internal Server Error", json!({"error": "could not read HA sync state"}));
    let already_persisted = {
        let Ok(_lock) = lock_ha_auth_file(&state.ha_auth_path) else { return read_error() };
        match ha_flock_snapshot_locked(state) {
            Ok(Some(current)) if current.revision > update.revision => return conflict(),
            Ok(Some(current)) => current.revision == update.revision,
            Ok(None) => false,
            Err(_) => return read_error(),
        }
    };

    let allow_loopback = state.runtime.ctx.allow_loopback_http();
    if !already_persisted && let Some(tokens) = &mut update.credentials {
        let Ok(origin) = validate_ha_base_url(&tokens.hass_url, allow_loopback) else {
            return HttpResponse::json("400 Bad Request", json!({"error": "invalid HA origin"}));
        };
        tokens.hass_url = origin;
        let valid_secret = |token: &str| !token.is_empty()
            && token.len() <= MAX_API_KEY_BYTES && !token.chars().any(char::is_control);
        if !valid_secret(&tokens.access_token) || (!tokens.is_llat()
            && (!valid_secret(&tokens.refresh_token) || !valid_secret(&tokens.client_id)))
        {
            return HttpResponse::json("400 Bad Request", json!({"error": "invalid HA credentials"}));
        }
        if !tokens.is_llat() && tokens.expires_at <= now_epoch_u64() {
            match refresh_ha_oauth_token(&tokens.hass_url, &tokens.client_id, &tokens.refresh_token, DEFAULT_IO_TIMEOUT, allow_loopback).await {
                Ok(refreshed) => *tokens = refreshed,
                Err(_) => return HttpResponse::json("502 Bad Gateway", json!({"error": "could not refresh HA credentials"})),
            }
        }
        if verify_ha_token(&tokens.hass_url, &tokens.access_token, DEFAULT_IO_TIMEOUT, allow_loopback).await.is_err() {
            return HttpResponse::json("502 Bad Gateway", json!({"error": "could not verify HA credentials"}));
        }
    }

    let _mutation = state.ha_mutation_lock.lock().await;
    if !ha_flock_peer(state, req, source) {
        return secured_link_required();
    }
    {
        let Ok(_lock) = lock_ha_auth_file(&state.ha_auth_path) else { return read_error() };
        let effective = match ha_flock_snapshot_locked(state) {
            Ok(Some(current)) if current.revision > update.revision => return conflict(),
            Ok(Some(current)) if current.revision == update.revision => current,
            // An equal-revision retry did not validate the peer's submitted credentials.
            Ok(_) if already_persisted => return conflict(),
            Ok(_) => {
                if save_ha_config_locked(state, &update).is_err() {
                    return HttpResponse::json("500 Internal Server Error", json!({"error": "could not save HA sync state"}));
                }
                state.ha_disconnect_epoch.fetch_add(1, Ordering::AcqRel);
                state.ha_oauth_pending.lock().unwrap().clear();
                update
            }
            Err(_) => return read_error(),
        };

        let ctx = &state.runtime.ctx;
        let mut active = state.ha_flock_active.lock().unwrap();
        let generation = ctx.home_config_generation();
        if active.as_ref().is_some_and(|(revision, attached_generation)| {
            *revision == effective.revision && *attached_generation == generation
                && ctx.home_configured() == effective.credentials.is_some()
        }) {
            return HttpResponse::json("200 OK", json!({"ok": true}));
        }
        if let Some(tokens) = effective.credentials {
            if apply_ha_connected(state, &tokens.hass_url).is_err() {
                tracing::warn!(event = "ha_flock_attach_failed", "could not attach synced Home Assistant");
                return HttpResponse::json("500 Internal Server Error", json!({"error": "could not attach HA integration"}));
            }
        } else {
            ctx.detach_home();
            state.mark_ui_dirty();
        }
        *active = Some((effective.revision, ctx.home_config_generation()));
    }
    schedule_ha_flock_sync(state);
    HttpResponse::json("200 OK", json!({"ok": true}))
}

fn ha_companion_origin(state: &CompanionState, req: &ParsedRequest, peer: SocketAddr) -> String {
    if is_loopback_https_proxy(req, peer) {
        let forwarded: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k == "x-forwarded-host")
            .map(|(_, v)| v.trim())
            .collect();
        if forwarded.len() == 1
            && let Some((fwd_host, _)) = split_host_and_port(forwarded[0])
            && is_valid_ts_net_host(&fwd_host)
        {
            return format!("https://{}", forwarded[0]);
        }
    }
    if let Some(host_header) = read_header(&req.headers, "host").map(str::trim).filter(|h| !h.is_empty()) {
        return format!("http://{host_header}");
    }
    state.friendly_url.clone()
}

fn save_ha_auth_atomic(path: &Path, tokens: &StoredHaAuth) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(tokens)
        .map_err(|e| format!("serialize Home Assistant credentials: {e}"))?;
    write_file_atomic_0600(path, &bytes)
}

fn build_ha_status(state: &CompanionState) -> Value {
    let (stored, disabled, revision) = match lock_ha_auth_file(&state.ha_auth_path) {
        Ok(_file_guard) => (
            load_stored_ha_auth(&state.ha_auth_path).ok().flatten(),
            state.ha_disabled_path.exists(),
            ha_flock_snapshot_locked(state).ok().flatten().map(|update| update.revision),
        ),
        Err(_) => (None, true, None),
    };
    let delivered = state.ha_flock_delivered.lock().unwrap();
    let flock_peers: Vec<_> = state.runtime.ctx.family_link.ha_peers().into_iter()
        .map(|(unit_id, name, trusted)| {
            let synced = revision.is_some() && delivered.get(&unit_id) == revision.as_ref();
            json!({ "unit_id": unit_id, "name": name, "secure": trusted, "synced": synced })
        }).collect();
    let runtime_attached = state.runtime.home_configured();
    let linked = !disabled && stored.is_some();
    let source = if disabled && !runtime_attached {
        "none"
    } else {
        match stored.as_ref() {
            Some(t) if !t.is_llat() => "oauth",
            Some(_) => "token",
            None if runtime_attached => "external",
            None => "none",
        }
    };
    json!({
        "configured": linked || runtime_attached,
        "linked": linked,
        "source": source,
        "hass_url": if linked { stored.as_ref().map(|t| t.hass_url.as_str()) } else { None },
        "has_refresh_token": linked && stored.as_ref().is_some_and(|t| !t.is_llat()),
        "runtime_attached": runtime_attached,
        "refresh_failed": state.runtime.ctx.home_refresh_failed(),
        "entity_count": state.runtime.ctx.cached_home_entities().len(),
        "flock_revision": revision,
        "flock_peers": flock_peers,
    })
}

fn build_ha_status_redacted(state: &CompanionState) -> Value {
    let runtime_attached = state.runtime.home_configured();
    json!({
        "configured": runtime_attached,
        "linked": false,
        "source": "none",
        "hass_url": Value::Null,
        "has_refresh_token": false,
        "runtime_attached": runtime_attached,
        "refresh_failed": state.runtime.ctx.home_refresh_failed(),
        "entity_count": 0,
    })
}

fn apply_ha_connected(state: &Arc<CompanionState>, hass_url: &str) -> Result<(), String> {
    #[cfg(test)]
    if state.ha_attach_failure_once.swap(false, Ordering::AcqRel) {
        return Err("injected attachment failure".into());
    }
    let auth_path = state.ha_auth_path.clone();
    let disabled_path = state.ha_disabled_path.clone();
    let expected_origin = hass_url.trim().trim_end_matches('/').to_string();
    let allow_loopback = state.runtime.ctx.allow_loopback_http();
    let refresh_lock = Arc::new(Mutex::new(()));
    let load_or_refresh = move |force: bool| -> Result<String, String> {
        let _refresh_guard = refresh_lock.lock().unwrap_or_else(|e| e.into_inner());
        let stored = {
            let _file_guard = lock_ha_auth_file(&auth_path)
                .map_err(|e| format!("lock Home Assistant credentials: {e}"))?;
            if disabled_path.exists() {
                return Err("Home Assistant was disconnected".into());
            }
            let Some(stored) = load_stored_ha_auth(&auth_path)? else {
                return Err("Home Assistant is not linked".into());
            };
            if !stored
                .hass_url
                .trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(&expected_origin)
            {
                return Err("Home Assistant destination changed; refusing to send token to previous host".into());
            }
            stored
        };
        if stored.is_llat() {
            return if force {
                Err("Home Assistant access token has no refresh token".into())
            } else {
                Ok(stored.access_token)
            };
        }
        let now = now_epoch_u64();
        if !force && stored.expires_at > now.saturating_add(HA_TOKEN_REFRESH_MARGIN_SECS) {
            return Ok(stored.access_token);
        }
        let refreshed = refresh_ha_oauth_token_sync(
            &stored.hass_url,
            &stored.client_id,
            &stored.refresh_token,
            DEFAULT_IO_TIMEOUT,
            allow_loopback,
        )
        .map_err(|e| e.to_string())?;
        // CAS under the cross-process HA auth file lock: never resurrect deleted credentials or overwrite a newer link.
        {
            let _file_guard = lock_ha_auth_file(&auth_path)
                .map_err(|e| format!("lock Home Assistant credentials: {e}"))?;
            if disabled_path.exists() {
                return Err("Home Assistant was disconnected during token refresh".into());
            }
            let Some(current) = load_stored_ha_auth(&auth_path)? else {
                return Err("Home Assistant was disconnected during token refresh".into());
            };
            let same_record = current.hass_url == stored.hass_url
                && current.client_id == stored.client_id
                && current.expires_at == stored.expires_at
                && constant_time_eq(
                    current.access_token.as_bytes(),
                    stored.access_token.as_bytes(),
                )
                && constant_time_eq(
                    current.refresh_token.as_bytes(),
                    stored.refresh_token.as_bytes(),
                );
            if !same_record {
                return Err("Home Assistant credentials changed during token refresh".into());
            }
            save_ha_auth_atomic(&auth_path, &refreshed)?;
        }
        Ok(refreshed.access_token)
    };
    let provider_fn = Arc::new(load_or_refresh);
    let provider_for_get = Arc::clone(&provider_fn);
    let provider_for_refresh = Arc::clone(&provider_fn);
    let adapter = HttpHomeAssistantAdapter::with_token_provider_refresher_checked(
        hass_url,
        Arc::new(move || provider_for_get(false)),
        Some(Arc::new(move || provider_for_refresh(true))),
        None,
        allow_loopback,
    )?;
    state.runtime.ctx.replace_home(Arc::new(adapter));
    state.mark_ui_dirty();
    Ok(())
}

fn ha_callback_redirect(app_redirect_uri: &str, status: &str, state_param: &str, reason: Option<&str>) -> HttpResponse {
    let mut url = reqwest::Url::parse(app_redirect_uri)
        .unwrap_or_else(|_| reqwest::Url::parse("quack://ha/callback").expect("static callback url"));
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("status", status);
        pairs.append_pair("state", state_param);
        if let Some(err_reason) = reason {
            pairs.append_pair("reason", err_reason);
        }
    }
    HttpResponse {
        status: "302 Found",
        content_type: "text/plain; charset=utf-8",
        body: b"Redirecting to Quack...".to_vec(),
        is_api: true,
        is_html: false,
        set_cookie: None,
        extra_headers: vec![("Location".into(), url.to_string())],
    }
}

async fn handle_ha_oauth_start(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
    owner_id: &str,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let raw_url = payload
        .get("hass_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let hass_url = match validate_ha_base_url(raw_url, state.runtime.ctx.allow_loopback_http()) {
        Ok(url) => url,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };

    let host_header = read_header(&req.headers, "host").unwrap_or("");
    let app_redirect_uri = payload
        .get("redirect_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("quack://ha/callback");
    if !is_allowed_ha_app_redirect_uri(app_redirect_uri, host_header) {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid redirect_uri" }));
    }

    let oauth_state = match csprng_hex(16) {
        Ok(s) => s,
        Err(e) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    };
    let origin = ha_companion_origin(state, req, peer);
    let client_id = format!("{}/", origin.trim_end_matches('/'));
    let callback_url = format!("{}/api/ha/oauth/callback", origin.trim_end_matches('/'));
    let expires_at = now_epoch_u64() + HA_OAUTH_STATE_TTL_SECS;
    let disconnect_epoch = state.ha_disconnect_epoch.load(Ordering::Acquire);

    let mut authorize = match reqwest::Url::parse(&format!("{hass_url}/auth/authorize")) {
        Ok(u) => u,
        Err(_) => return HttpResponse::json("400 Bad Request", json!({ "error": "invalid Home Assistant URL" })),
    };
    authorize
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &callback_url)
        .append_pair("state", &oauth_state);

    {
        let now = now_epoch_u64();
        let mut guard = state.ha_oauth_pending.lock().unwrap();
        guard.retain(|e| now < e.expires_at);
        if guard.len() >= MAX_OAUTH_PENDING {
            guard.remove(0);
        }
        guard.push(HaOAuthPendingEntry {
            state: oauth_state.clone(),
            hass_url: hass_url.clone(),
            client_id: client_id.clone(),
            app_redirect_uri: app_redirect_uri.to_string(),
            owner_id: owner_id.to_owned(),
            disconnect_epoch,
            expires_at,
        });
    }

    HttpResponse::json(
        "200 OK",
        json!({
            "hass_url": hass_url,
            "authorize_url": authorize.to_string(),
            "client_id": client_id,
            "state": oauth_state,
            "expires_at": expires_at,
        }),
    )
}

async fn handle_ha_oauth_callback(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let params = parse_query(&req.query);
    let state_param = params.get("state").map(String::as_str).unwrap_or("").trim();
    if state_param.is_empty() {
        return HttpResponse {
            status: "400 Bad Request",
            content_type: "text/html; charset=utf-8",
            body: b"<!doctype html><meta charset=utf-8><title>Quack</title><p>Invalid or missing Home Assistant sign-in state.</p>".to_vec(),
            is_api: true,
            is_html: true,
            set_cookie: None,
            extra_headers: Vec::new(),
        };
    }

    let entry = {
        let now = now_epoch_u64();
        let mut guard = state.ha_oauth_pending.lock().unwrap();
        guard.retain(|e| now < e.expires_at);
        let mut matched_idx = None;
        for (idx, item) in guard.iter().enumerate() {
            if constant_time_eq(item.state.as_bytes(), state_param.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        matched_idx.map(|i| guard.remove(i))
    };

    let Some(entry) = entry else {
        return HttpResponse {
            status: "400 Bad Request",
            content_type: "text/html; charset=utf-8",
            body: b"<!doctype html><meta charset=utf-8><title>Quack</title><p>This Home Assistant sign-in session has expired. Start again from the Quack app.</p>".to_vec(),
            is_api: true,
            is_html: true,
            set_cookie: None,
            extra_headers: Vec::new(),
        };
    };

    if let Some(ha_err) = params.get("error").map(String::as_str).filter(|s| !s.trim().is_empty()) {
        let safe_err = sanitize_text(ha_err, 64);
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some(&safe_err));
    }

    let code = params.get("code").map(String::as_str).unwrap_or("").trim();
    if code.is_empty() || code.len() > MAX_API_KEY_BYTES || code.chars().any(char::is_control) {
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("missing_code"));
    }

    let allow_loopback = state.runtime.ctx.allow_loopback_http();
    let tokens = match exchange_ha_oauth_code(
        &entry.hass_url,
        &entry.client_id,
        code,
        DEFAULT_IO_TIMEOUT,
        allow_loopback,
    )
    .await
    {
        Ok(t) => t,
        Err(HaOAuthError::Refused(_)) => {
            return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("auth_refused"));
        }
        Err(HaOAuthError::Unreachable(_)) => {
            return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("exchange_failed"));
        }
    };

    if let Err(err) = verify_ha_token(
        &entry.hass_url,
        &tokens.access_token,
        DEFAULT_IO_TIMEOUT,
        allow_loopback,
    )
    .await
    {
        let code_reason = match err {
            HaOAuthError::Refused(_) => "token_refused",
            HaOAuthError::Unreachable(_) => "verify_failed",
        };
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some(code_reason));
    }

    let _mut_guard = state.ha_mutation_lock.lock().await;
    if state.ha_disconnect_epoch.load(Ordering::Acquire) != entry.disconnect_epoch {
        return ha_callback_redirect(
            &entry.app_redirect_uri,
            "error",
            &entry.state,
            Some("cancelled_by_disconnect"),
        );
    }
    if !is_current_owner(state, &entry.owner_id) {
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("owner_required"));
    }
    if commit_local_ha_change(state, Some(tokens)).is_err() {
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("save_failed"));
    }
    if apply_ha_connected(state, &entry.hass_url).is_err() {
        return ha_callback_redirect(&entry.app_redirect_uri, "error", &entry.state, Some("attach_failed"));
    }
    schedule_ha_flock_sync(state);
    ha_callback_redirect(&entry.app_redirect_uri, "ok", &entry.state, None)
}

async fn handle_ha_connect(state: &Arc<CompanionState>, req: &ParsedRequest, owner_id: &str) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let raw_url = payload
        .get("hass_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let allow_loopback = state.runtime.ctx.allow_loopback_http();
    let hass_url = match validate_ha_base_url(raw_url, allow_loopback) {
        Ok(url) => url,
        Err(msg) => return HttpResponse::json("400 Bad Request", json!({ "error": msg })),
    };
    let token = payload
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() || token.len() > MAX_API_KEY_BYTES || token.chars().any(char::is_control) {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid Home Assistant token" }));
    }

    let started_epoch = state.ha_disconnect_epoch.load(Ordering::Acquire);
    match verify_ha_token(&hass_url, token, DEFAULT_IO_TIMEOUT, allow_loopback).await {
        Ok(()) => {}
        Err(HaOAuthError::Refused(msg)) => {
            return HttpResponse::json("401 Unauthorized", json!({ "error": msg }));
        }
        Err(HaOAuthError::Unreachable(msg)) => {
            return HttpResponse::json("502 Bad Gateway", json!({ "error": msg }));
        }
    }

    let stored = StoredHaAuth {
        hass_url: hass_url.clone(),
        client_id: String::new(),
        access_token: token.to_string(),
        refresh_token: String::new(),
        expires_at: 0,
    };

    let _mut_guard = state.ha_mutation_lock.lock().await;
    if state.ha_disconnect_epoch.load(Ordering::Acquire) != started_epoch {
        return HttpResponse::json(
            "409 Conflict",
            json!({ "error": "Home Assistant was disconnected while connecting; try again" }),
        );
    }
    if !is_current_owner(state, owner_id) {
        return HttpResponse::json("403 Forbidden", json!({ "error": "owner role required" }));
    }
    if let Err(e) = commit_local_ha_change(state, Some(stored)) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }
    if let Err(e) = apply_ha_connected(state, &hass_url) {
        return HttpResponse::json("500 Internal Server Error", json!({ "error": e }));
    }
    schedule_ha_flock_sync(state);

    HttpResponse::json(
        "200 OK",
        json!({
            "connected": true,
            "home_assistant": build_ha_status(state),
        }),
    )
}

async fn handle_ha_disconnect(state: &Arc<CompanionState>, owner_id: &str) -> HttpResponse {
    let allow_loopback = state.runtime.ctx.allow_loopback_http();
    let (existing, status_snapshot) = {
        let _mut_guard = state.ha_mutation_lock.lock().await;
        if !is_current_owner(state, owner_id) {
            return HttpResponse::json("403 Forbidden", json!({ "error": "owner role required" }));
        }
        let existing = match commit_local_ha_change(state, None) {
            Ok(existing) => existing,
            Err(error) => return HttpResponse::json("500 Internal Server Error", json!({"error": error})),
        };

        state.runtime.ctx.detach_home();
        state.mark_ui_dirty();
        (existing, build_ha_status(state))
    };

    schedule_ha_flock_sync(state);

    // Perform best-effort remote token revocation OUTSIDE `ha_mutation_lock` so a slow
    // network call can never detach a subsequent reconnect.
    if let Some(tokens) = existing
        && !tokens.is_llat()
    {
        let _ = revoke_ha_oauth_token(
            &tokens.hass_url,
            &tokens.refresh_token,
            Duration::from_secs(3),
            allow_loopback,
        )
        .await;
    }

    HttpResponse::json(
        "200 OK",
        json!({
            "disconnected": true,
            "home_assistant": status_snapshot,
        }),
    )
}

fn music_oauth_url(raw: &str, hosts: &[&str], path: Option<&str>) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.host_str().is_some_and(|host| hosts.contains(&host))
        && path.is_none_or(|expected| url.path() == expected && url.query().is_none()))
        .then_some(url)
}

fn music_token_url(kind: MusicProviderKind, raw: &str) -> Option<reqwest::Url> {
    match kind {
        MusicProviderKind::Spotify => music_oauth_url(raw, &["accounts.spotify.com"], Some("/api/token")),
        MusicProviderKind::YouTubeMusic => music_oauth_url(raw, &["oauth2.googleapis.com"], Some("/token")),
        _ => None,
    }
}

async fn music_post_oauth(url: reqwest::Url, fields: &[(&str, &str)]) -> Result<Value, ()> {
    let mut encoder = reqwest::Url::parse("https://example.com").expect("valid form encoder");
    encoder.query_pairs_mut().extend_pairs(fields.iter().copied());
    let client = reqwest::Client::builder().no_proxy()
        .redirect(reqwest::redirect::Policy::none()).timeout(DEFAULT_IO_TIMEOUT)
        .build().map_err(|_| ())?;
    let mut response = client.post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(encoder.query().unwrap_or_default().to_owned())
        .send().await.map_err(|_| ())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len().saturating_add(chunk.len()) > MAX_JSON_BODY {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

fn music_link_error(status: &'static str, error: &'static str) -> HttpResponse {
    HttpResponse::json(status, json!({ "error": error }))
}

async fn handle_music_link_start(state: &CompanionState, req: &ParsedRequest, owner_id: &str) -> HttpResponse {
    let payload = serde_json::from_slice::<Value>(&req.body).unwrap_or_default();
    let Some(provider_id) = payload.get("provider").and_then(Value::as_str) else {
        return music_link_error("400 Bad Request", "music provider is required");
    };
    let Ok(provider) = state.runtime.ctx.music.find_provider(provider_id) else {
        return music_link_error("404 Not Found", "music provider is unavailable");
    };
    let kind = provider.kind();
    if !kind.supports_account_link() {
        return music_link_error("400 Bad Request", "native linking is unavailable for this music provider");
    }
    let config = provider.oauth_refresh_config();
    if config.is_none() || kind == MusicProviderKind::AppleMusic {
        return match provider.start_account_link(None, None).await {
            Ok(challenge) => HttpResponse::json("200 OK", json!(challenge)),
            Err(_) => music_link_error("502 Bad Gateway", "could not load music provider setup"),
        };
    }
    let config = config.expect("configured OAuth provider");
    if music_token_url(kind, &config.token_url).is_none() {
        return music_link_error("400 Bad Request", "music token endpoint must use the provider HTTPS origin");
    }

    let id = generate_pkce_verifier();
    let mut challenge = AccountLinkChallenge {
        challenge_id: id.clone(),
        provider_id: provider.id().to_owned(),
        provider_kind: kind,
        auth_method: AuthMethod::PkceBounceQr,
        qr_url: None,
        user_code: None,
        expires_in_secs: 600,
        instructions: "Sign in with Spotify to link your account to this display.".into(),
    };
    let flow = if kind == MusicProviderKind::Spotify {
        let verifier = generate_pkce_verifier();
        challenge.qr_url = Some(build_spotify_pkce_url(
            &config.client_id, SPOTIFY_IOS_REDIRECT, &pkce_s256_challenge(&verifier), &id,
        ));
        MusicOAuthFlow::Spotify { verifier }
    } else {
        let url = reqwest::Url::parse("https://oauth2.googleapis.com/device/code").expect("valid Google OAuth URL");
        let Ok(body) = music_post_oauth(url, &[
            ("client_id", &config.client_id),
            ("scope", crate::music::YOUTUBE_MUSIC_OAUTH_SCOPE),
        ]).await else {
            return music_link_error("502 Bad Gateway", "could not start YouTube sign-in");
        };
        let invalid_challenge = || music_link_error("502 Bad Gateway", "YouTube returned an invalid sign-in challenge");
        let Some(code) = body["device_code"].as_str().filter(|code| is_music_oauth_value(code)) else {
            return invalid_challenge();
        };
        let Some(user_code) = body["user_code"].as_str().filter(|code| code.len() <= 32 && is_music_oauth_value(code)) else {
            return invalid_challenge();
        };
        let verification_url = ["verification_url", "verification_uri"].into_iter()
            .find_map(|field| body[field].as_str())
            .and_then(|url| music_oauth_url(url, &["google.com", "www.google.com", "accounts.google.com"], None));
        let Some(url) = verification_url else { return invalid_challenge() };
        let interval = body["interval"].as_u64().unwrap_or(5).max(5);
        challenge.auth_method = AuthMethod::DeviceCodeQr;
        challenge.qr_url = Some(url.to_string());
        challenge.user_code = Some(user_code.to_owned());
        challenge.expires_in_secs = body["expires_in"].as_u64().unwrap_or(600).clamp(1, 1800);
        challenge.instructions = "Enter this code on Google’s sign-in page. Quack will check for approval.".into();
        MusicOAuthFlow::YouTube { device_code: code.to_owned(), next_poll: now_epoch_u64().saturating_add(interval), interval }
    };
    let now = now_epoch_u64();
    let mut pending = state.music_oauth_pending.lock().unwrap();
    pending.retain(|entry| entry.expires_at > now && (entry.owner_id != owner_id || entry.provider_id != provider.id()));
    if pending.len() >= MAX_OAUTH_PENDING {
        pending.remove(0);
    }
    pending.push(MusicOAuthPendingEntry {
        id, owner_id: owner_id.to_owned(), provider_id: provider.id().to_owned(),
        kind, config, expires_at: now + challenge.expires_in_secs, flow,
    });
    HttpResponse::json("200 OK", json!(challenge))
}

fn is_music_oauth_value(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_API_KEY_BYTES && !raw.chars().any(char::is_control)
}

async fn handle_music_link_finish(state: &CompanionState, req: &ParsedRequest, owner_id: &str) -> HttpResponse {
    let payload = serde_json::from_slice::<Value>(&req.body).unwrap_or_default();
    let id = payload["challenge_id"].as_str().unwrap_or_default();
    let code = payload["code"].as_str().filter(|code| is_music_oauth_value(code));
    let now = now_epoch_u64();
    let pending_response = || HttpResponse::json("200 OK", json!({ "status": "pending" }));
    let mut entry = {
        let mut pending = state.music_oauth_pending.lock().unwrap();
        pending.retain(|entry| entry.expires_at > now);
        let Some(index) = pending.iter().position(|entry| {
            entry.owner_id == owner_id && constant_time_eq(entry.id.as_bytes(), id.as_bytes())
        }) else {
            return music_link_error("400 Bad Request", "music sign-in session expired");
        };
        match pending[index].flow {
            MusicOAuthFlow::YouTube { next_poll, .. } if now < next_poll => return pending_response(),
            MusicOAuthFlow::Spotify { .. } if code.is_none() => return music_link_error("400 Bad Request", "Spotify authorization code is required"),
            _ => {}
        }
        pending.remove(index)
    };
    let Some(url) = music_token_url(entry.kind, &entry.config.token_url) else {
        return music_link_error("400 Bad Request", "music token endpoint must use the provider HTTPS origin");
    };
    let mut fields = vec![("client_id", entry.config.client_id.as_str())];
    let (method, name) = match &entry.flow {
        MusicOAuthFlow::Spotify { verifier } => {
            fields.extend([
                ("grant_type", "authorization_code"),
                ("code", code.expect("validated code")),
                ("redirect_uri", SPOTIFY_IOS_REDIRECT),
                ("code_verifier", verifier.as_str()),
            ]);
            (AuthMethod::PkceBounceQr, "Spotify Account")
        }
        MusicOAuthFlow::YouTube { device_code, .. } => {
            fields.extend([
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", device_code.as_str()),
            ]);
            if let Some(secret) = &entry.config.client_secret {
                fields.push(("client_secret", secret));
            }
            (AuthMethod::DeviceCodeQr, "YouTube Music Account")
        }
    };
    let result = music_post_oauth(url, &fields).await;
    let error = result.as_ref().ok().and_then(|body| body["error"].as_str());
    if let MusicOAuthFlow::YouTube { ref mut next_poll, ref mut interval, .. } = entry.flow
        && (result.is_err() || matches!(error, Some("authorization_pending" | "slow_down")))
    {
        if result.is_err() || error == Some("slow_down") {
            *interval = interval.saturating_add(5);
        }
        *next_poll = now_epoch_u64().saturating_add(*interval);
        let mut pending = state.music_oauth_pending.lock().unwrap();
        if pending.len() < MAX_OAUTH_PENDING && !pending.iter().any(|other| {
            other.owner_id == entry.owner_id && other.provider_id == entry.provider_id
        }) {
            pending.push(entry);
        }
        return pending_response();
    }
    let Ok(body) = result else {
        return music_link_error("502 Bad Gateway", "could not complete music sign-in");
    };
    let Some(access_token) = body["access_token"].as_str().filter(|token| is_music_oauth_value(token)) else {
        return music_link_error("400 Bad Request", "music provider declined sign-in");
    };
    if !is_current_owner(state, owner_id) {
        return music_link_error("403 Forbidden", "owner role required");
    }
    let refresh_token = body["refresh_token"].as_str().filter(|token| is_music_oauth_value(token)).map(str::to_owned);
    let expires_at_epoch = body["expires_in"].as_u64().map(|seconds| now_epoch_u64().saturating_add(seconds));
    let result = state.runtime.ctx.music.accounts().upsert_and_activate(MusicAccount {
        account_id: uuid::Uuid::new_v4().to_string(), provider_id: entry.provider_id,
        provider_kind: entry.kind, display_name: name.into(), handle: None,
        auth_method: method, active: true, linked_at_epoch: now_epoch_u64(),
        access_token: Some(access_token.to_owned()), refresh_token, expires_at_epoch,
    });
    match result {
        Ok(account) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "status": "linked", "account": account }))
        }
        Err(_) => music_link_error("500 Internal Server Error", "could not save music account"),
    }
}

fn parse_include_packs(query: &str) -> bool {
    let params = parse_query(query);
    params
        .get("include_packs")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

fn normalize_etag(raw: &str) -> &str {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("W/").or_else(|| s.strip_prefix("w/")) {
        s = rest.trim();
    }
    s.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(s)
}

fn if_none_match_hits(header_val: &str, current_etag: &str) -> bool {
    let target = normalize_etag(current_etag);
    if target.is_empty() {
        return false;
    }
    header_val.split(',').any(|part| {
        let trimmed = part.trim();
        trimmed == "*" || normalize_etag(trimmed) == target
    })
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars().filter(|&c| !c.is_control()).collect()
}

fn backup_pull_url(state: &CompanionState, req: &ParsedRequest, peer: SocketAddr) -> String {
    if is_loopback_https_proxy(req, peer) {
        let forwarded: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k == "x-forwarded-host")
            .map(|(_, v)| v.trim())
            .collect();
        if forwarded.len() == 1
            && let Some((fwd_host, _)) = split_host_and_port(forwarded[0])
            && is_valid_ts_net_host(&fwd_host)
        {
            return format!("https://{}/api/backup/latest", forwarded[0]);
        }
    }
    format!("{}/api/backup/latest", state.friendly_url)
}

async fn handle_backup_latest(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(_backup_permit) = state.backup_op_sem.try_acquire() else {
        return HttpResponse::json(
            "503 Service Unavailable",
            json!({ "error": "backup operation already in progress" }),
        );
    };
    let mut opts = BackupOptions::default();
    opts.include_packs = parse_include_packs(&req.query);

    let state_dir = state.config.state_dir.clone();
    let etag_opts = opts.clone();
    let etag = match tokio::task::spawn_blocking(move || {
        backup::compute_backup_etag(&state_dir, &etag_opts)
    })
    .await
    {
        Ok(Ok(tag)) => tag,
        Ok(Err(e)) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        Err(e) => {
            return HttpResponse::json(
                "500 Internal Server Error",
                json!({ "error": format!("backup etag worker: {e}") }),
            );
        }
    };

    if let Some(inm) = read_header(&req.headers, "if-none-match")
        && if_none_match_hits(inm, &etag)
    {
        return HttpResponse {
            status: "304 Not Modified",
            content_type: "application/octet-stream",
            body: Vec::new(),
            is_api: true,
            is_html: false,
            set_cookie: None,
            extra_headers: vec![("ETag".to_string(), sanitize_header_value(&etag))],
        };
    }

    let state_dir = state.config.state_dir.clone();
    let exported: ExportedBackup = match tokio::task::spawn_blocking(move || {
        backup::export_encrypted_backup(&state_dir, &opts)
    })
    .await
    {
        Ok(Ok(exp)) => exp,
        Ok(Err(e)) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        Err(e) => {
            return HttpResponse::json(
                "500 Internal Server Error",
                json!({ "error": format!("backup export worker: {e}") }),
            );
        }
    };

    HttpResponse {
        status: "200 OK",
        content_type: "application/octet-stream",
        body: exported.bytes,
        is_api: true,
        is_html: false,
        set_cookie: None,
        extra_headers: vec![
            (
                "Content-Disposition".to_string(),
                "attachment; filename=\"quack-backup.quack-backup\"".to_string(),
            ),
            ("ETag".to_string(), sanitize_header_value(&exported.etag)),
        ],
    }
}

async fn handle_backup_status(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    let mut opts = BackupOptions::default();
    opts.include_packs = parse_include_packs(&req.query);
    let state_dir = state.config.state_dir.clone();
    let status: BackupStatus = match tokio::task::spawn_blocking(move || {
        backup::backup_status(&state_dir, &opts)
    })
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        Err(e) => {
            return HttpResponse::json(
                "500 Internal Server Error",
                json!({ "error": format!("backup status worker: {e}") }),
            );
        }
    };
    HttpResponse::json(
        "200 OK",
        json!({
            "recovery_key_initialized": status.recovery_key_initialized,
            "recovery_key_revealed": status.recovery_key_revealed,
            "recovery_key_locked": status.recovery_key_locked,
            "pull_token_configured": status.pull_token_configured,
            "content_etag": status.content_etag,
            "last_backup_at_unix": status.last_backup_at_unix,
            "tracked_files": status.tracked_files,
            "estimated_bytes": status.estimated_bytes,
            "pull_url": backup_pull_url(state, req, peer),
        }),
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryKeyRequest {
    #[serde(default)]
    rotate: bool,
    #[serde(default)]
    current_recovery_key: Option<String>,
}

async fn handle_backup_recovery_key(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
) -> HttpResponse {
    let parsed: RecoveryKeyRequest = if req.body.is_empty() {
        RecoveryKeyRequest::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(_) => {
                return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
            }
        }
    };
    let state_dir = state.config.state_dir.clone();
    if parsed.rotate {
        let Some(current) = parsed
            .current_recovery_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_string)
        else {
            return HttpResponse::json(
                "403 Forbidden",
                json!({
                    "error": "current_recovery_key is required to rotate the recovery key",
                }),
            );
        };
        return match tokio::task::spawn_blocking(move || {
            backup::rotate_recovery_key_verified(&state_dir, &current)
        })
        .await
        {
            Ok(Ok(recovery_key)) => HttpResponse::json(
                "200 OK",
                json!({
                    "recovery_key": recovery_key,
                    "one_time_reveal": true,
                    "rotated": true,
                }),
            ),
            Ok(Err(RotateRecoveryKeyError::InvalidCurrentKey)) => HttpResponse::json(
                "403 Forbidden",
                json!({ "error": "current recovery key did not match" }),
            ),
            Ok(Err(RotateRecoveryKeyError::NotInitialized)) => HttpResponse::json(
                "409 Conflict",
                json!({ "error": "recovery key is not initialized yet" }),
            ),
            Ok(Err(RotateRecoveryKeyError::Internal(e))) => {
                HttpResponse::json("500 Internal Server Error", json!({ "error": e }))
            }
            Err(e) => HttpResponse::json(
                "500 Internal Server Error",
                json!({ "error": format!("recovery key worker: {e}") }),
            ),
        };
    }

    match tokio::task::spawn_blocking(move || backup::reveal_recovery_key_once(&state_dir)).await {
        Ok(Ok(RecoveryKeyReveal::Revealed(recovery_key))) => HttpResponse::json(
            "200 OK",
            json!({
                "recovery_key": recovery_key,
                "one_time_reveal": true,
                "rotated": false,
            }),
        ),
        Ok(Ok(RecoveryKeyReveal::AlreadyRevealed { locked })) => {
            let msg = if locked {
                "Recovery key is locked after unpair-all. Provide your saved current recovery key to rotate, or run 'quackctl backup keygen' locally on the display."
            } else {
                "Recovery key was already shown once. Provide the current recovery key to rotate, or run 'quackctl backup keygen' locally on the display."
            };
            HttpResponse::json(
                "409 Conflict",
                json!({
                    "error": msg,
                    "already_revealed": true,
                    "locked": locked,
                }),
            )
        }
        Ok(Err(e)) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        Err(e) => HttpResponse::json(
            "500 Internal Server Error",
            json!({ "error": format!("recovery key worker: {e}") }),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairDeviceRoleRequest {
    id: String,
    role: DeviceRole,
}

fn handle_pair_device_name(
    state: &CompanionState,
    req: &ParsedRequest,
    caller: &AuthenticatedDevice,
) -> HttpResponse {
    let bad_request = || HttpResponse::json("400 Bad Request", json!({"error": "invalid name or id"}));
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return bad_request();
    };
    let id = match payload.get("id") {
        None => caller.id.as_str(),
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim(),
        _ => return bad_request(),
    };
    let mut sessions = state.sessions.lock().unwrap();
    let Some(current) = sessions.iter().find(|s| s.id == caller.id) else {
        return HttpResponse::json("401 Unauthorized", json!({"error": "device revoked"}));
    };
    if current.role != DeviceRole::Owner && current.id != id {
        return HttpResponse::json("403 Forbidden", json!({"error": "owner role required"}));
    }
    let Some(pos) = sessions.iter().position(|s| s.id == id) else {
        return HttpResponse::json("404 Not Found", json!({"error": "device not found"}));
    };
    let mut updated = sessions[pos].clone();
    if let Some(value) = payload.get("device_name") {
        let Some(name) = value.as_str().and_then(|s| printable_name(s, 48)) else {
            return bad_request();
        };
        updated.device_name = name;
    } else if payload.get("display_name").is_none() {
        return bad_request();
    }
    if payload.get("display_name").is_some() {
        updated.display_name = match pairing_display_name(&payload) {
            Ok(name) => name,
            Err(response) => return response,
        };
    }
    let previous = std::mem::replace(&mut sessions[pos], updated);
    if save_sessions(&state.sessions_path, &sessions).is_err() {
        sessions[pos] = previous;
        return HttpResponse::json("500 Internal Server Error", json!({"error": "save failed"}));
    }
    let device = sessions[pos].summary();
    drop(sessions);
    state.mark_ui_dirty();
    HttpResponse::json("200 OK", json!({"updated": true, "device": device}))
}

fn handle_pair_device_role(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<PairDeviceRoleRequest>(&req.body) else {
        return HttpResponse::json("400 Bad Request", json!({ "error": "invalid json" }));
    };
    let id = payload.id.trim();
    if id.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "missing id" }));
    }
    match state.set_device_role(id, payload.role) {
        Ok(Ok(Some(device))) => {
            state.mark_ui_dirty();
            HttpResponse::json("200 OK", json!({ "updated": true, "device": device }))
        }
        Ok(Ok(None)) => HttpResponse::json("404 Not Found", json!({ "error": "device not found" })),
        Ok(Err(msg)) => HttpResponse::json("409 Conflict", json!({ "error": msg })),
        Err(e) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
    }
}

async fn handle_backup_pull_token(
    state: &Arc<CompanionState>,
    req: &ParsedRequest,
    peer: SocketAddr,
) -> HttpResponse {
    let state_dir = state.config.state_dir.clone();
    match tokio::task::spawn_blocking(move || backup::rotate_pull_token(&state_dir)).await {
        Ok(Ok(pull_token)) => HttpResponse::json(
            "200 OK",
            json!({
                "pull_token": pull_token,
                "pull_url": backup_pull_url(state, req, peer),
            }),
        ),
        Ok(Err(e)) => HttpResponse::json("500 Internal Server Error", json!({ "error": e })),
        Err(e) => HttpResponse::json(
            "500 Internal Server Error",
            json!({ "error": format!("pull token worker: {e}") }),
        ),
    }
}

async fn handle_backup_restore(state: &Arc<CompanionState>, req: &ParsedRequest) -> HttpResponse {
    let Ok(_backup_permit) = state.backup_op_sem.try_acquire() else {
        return HttpResponse::json(
            "503 Service Unavailable",
            json!({ "error": "backup operation already in progress" }),
        );
    };
    if req.body.is_empty() {
        return HttpResponse::json("400 Bad Request", json!({ "error": "empty backup archive" }));
    }
    if req.body.len() > MAX_BACKUP_RESTORE_BODY || req.body.len() > MAX_BACKUP_ARCHIVE_BYTES {
        return HttpResponse::json(
            "413 Payload Too Large",
            json!({ "error": "backup archive exceeds size limit" }),
        );
    }
    let Some(raw_key) = read_header(&req.headers, "x-quack-recovery-key") else {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "missing X-Quack-Recovery-Key header" }),
        );
    };
    if raw_key.chars().any(char::is_control) {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "invalid recovery key format" }),
        );
    }
    let recovery_key = raw_key.trim().to_string();
    if recovery_key.is_empty() {
        return HttpResponse::json(
            "400 Bad Request",
            json!({ "error": "missing X-Quack-Recovery-Key header" }),
        );
    }

    let state_dir = state.config.state_dir.clone();
    let archive = req.body.clone();
    let memory = state.runtime.ctx.voice_memory.clone();
    let yt_policy = state.runtime.ctx.youtube_policy.clone();
    match tokio::task::spawn_blocking(move || {
        memory.during_restore(|| {
            let summary =
                backup::restore_encrypted_backup(&state_dir, &archive, &recovery_key, None)?;
            let policy_downgrade_warning = match yt_policy.reload_from_disk_with_antidowngrade() {
                Ok(downgraded) => downgraded,
                Err(err) => {
                    tracing::warn!(
                        event = "backup_restore_youtube_policy_reload_failed",
                        error = %err,
                        "failed to reload youtube policy after backup restore"
                    );
                    false
                }
            };
            Ok::<(RestoreSummary, bool), String>((summary, policy_downgrade_warning))
        })
    })
    .await
    {
        Ok(Ok((summary, policy_downgrade_warning))) => {
            if policy_downgrade_warning {
                tracing::warn!(
                    event = "backup_restore_policy_downgrade_warning",
                    "backup restore relaxed Kids Mode or widened YouTube allowlist"
                );
            }
            let _ = state.runtime.ctx.reload_system2_from_disk();
            state.mark_ui_dirty();
            HttpResponse::json(
                "200 OK",
                json!({
                    "ok": true,
                    "summary": summary,
                    "policy_downgrade_warning": policy_downgrade_warning,
                }),
            )
        }
        Ok(Err(_)) => HttpResponse::json(
            "400 Bad Request",
            json!({ "ok": false, "error": "invalid recovery key or backup archive" }),
        ),
        Err(_) => HttpResponse::json(
            "500 Internal Server Error",
            json!({ "ok": false, "error": "backup restore worker failed" }),
        ),
    }
}

fn extract_bearer_token(headers: &[(String, String)]) -> Option<String> {
    let mut auth_iter = headers.iter().filter(|(k, _)| k == "authorization");
    let (_, auth) = auth_iter.next()?;
    if auth_iter.next().is_some() {
        return None;
    }
    let trimmed = auth.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"bearer ") {
        let tok = trimmed[7..].trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    None
}

fn extract_auth_token(headers: &[(String, String)]) -> Option<String> {
    if let Some(tok) = extract_bearer_token(headers) {
        return Some(tok);
    }
    for (k, v) in headers {
        if k == "cookie" {
            for part in v.split(';') {
                if let Some((ck, cv)) = part.trim().split_once('=')
                    && ck.trim() == "quack_companion"
                {
                    let val = cv.trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }
    None
}

fn authority_has_port(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        rest.contains("]:")
    } else {
        authority.contains(':')
    }
}

fn split_host_and_port(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            None
        } else if let Some(p_str) = after.strip_prefix(':') {
            if p_str.is_empty() {
                return None;
            }
            Some(p_str.parse::<u16>().ok()?)
        } else {
            return None;
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return None;
        }
        return Some((addr.to_ascii_lowercase(), port));
    }
    if let Some((h, p_str)) = trimmed.split_once(':') {
        if h.is_empty() || p_str.is_empty() || p_str.contains(':') {
            return None;
        }
        let port = p_str.parse::<u16>().ok()?;
        Some((h.to_ascii_lowercase(), Some(port)))
    } else {
        Some((trimmed.to_ascii_lowercase(), None))
    }
}

fn is_valid_ts_net_host(host: &str) -> bool {
    let Some(prefix) = host.strip_suffix(".ts.net") else {
        return false;
    };
    if prefix.is_empty() || prefix.starts_with('.') || prefix.ends_with('.') || prefix.contains("..") {
        return false;
    }
    prefix.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && label.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
            && label.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
    })
}

fn is_allowed_host_header(host_header: &str, mdns_host: &str) -> bool {
    let Some((host, _port)) = split_host_and_port(host_header) else {
        return false;
    };
    if host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host.eq_ignore_ascii_case(mdns_host)
        || host.parse::<Ipv4Addr>().is_ok()
        || host.parse::<Ipv6Addr>().is_ok()
        || is_valid_ts_net_host(&host)
    {
        return true;
    }
    false
}

fn origin_matches_host(origin: &str, host_header: &str) -> bool {
    let trimmed = origin.trim();
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (80u16, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (443u16, r)
    } else {
        return false;
    };
    let authority = rest.trim_end_matches('/');
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
    {
        return false;
    }
    if authority.eq_ignore_ascii_case(host_header.trim()) {
        return true;
    }
    let (Some((orig_host, orig_port)), Some((hdr_host, hdr_port))) = (
        split_host_and_port(authority),
        split_host_and_port(host_header.trim()),
    ) else {
        return false;
    };
    orig_host.eq_ignore_ascii_case(&hdr_host)
        && orig_port.unwrap_or(default_port) == hdr_port.unwrap_or(default_port)
}

fn origin_matches_request(
    origin: &str,
    host_header: &str,
    headers: &[(String, String)],
    peer: SocketAddr,
) -> bool {
    if origin_matches_host(origin, host_header) {
        return true;
    }
    // Only trust X-Forwarded-Host from a local loopback proxy (e.g. `tailscale serve`)
    // and only when the forwarded host itself is a valid `*.ts.net` hostname.
    if peer.ip().is_loopback() {
        let forwarded: Vec<&str> = headers
            .iter()
            .filter(|(k, _)| k == "x-forwarded-host")
            .map(|(_, v)| v.trim())
            .collect();
        if forwarded.len() == 1
            && let Some((fwd_host, _)) = split_host_and_port(forwarded[0])
            && is_valid_ts_net_host(&fwd_host)
            && origin_matches_host(origin, forwarded[0])
        {
            return true;
        }
    }
    false
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode(k);
        let val = percent_decode(v);
        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    percent_decode_inner(input, true)
}

pub(crate) fn percent_decode_component(input: &str) -> String {
    percent_decode_inner(input, false)
}

fn percent_decode_inner(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn now_epoch_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

use crate::security::{constant_time_eq, sha256_hex};

fn csprng_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf)
}

fn csprng_hex(byte_len: usize) -> Result<String, String> {
    let bytes = csprng_bytes(byte_len)?;
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

fn csprng_6digit_code() -> Result<String, String> {
    const LIMIT: u32 = (u32::MAX / 1_000_000) * 1_000_000;
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("open /dev/urandom: {e}"))?;
    loop {
        let mut buf = [0u8; 4];
        f.read_exact(&mut buf)
            .map_err(|e| format!("read /dev/urandom: {e}"))?;
        let val = u32::from_le_bytes(buf);
        if val < LIMIT {
            let code = val % 1_000_000;
            return Ok(format!("{:03} {:03}", code / 1000, code % 1000));
        }
    }
}

fn write_file_atomic_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "missing parent directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("create parent dir {}: {e}", parent.display()))?;
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp_path)
        .map_err(|e| format!("create temp file {}: {e}", tmp_path.display()))?;
    std::io::Write::write_all(&mut f, bytes)
        .map_err(|e| format!("write temp file {}: {e}", tmp_path.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync temp file {}: {e}", tmp_path.display()))?;
    drop(f);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", tmp_path.display()))?;
    }
    std::fs::rename(&tmp_path, path)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp_path.display(), path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))?;
    }
    Ok(())
}

fn load_sessions(path: &Path) -> Result<Vec<StoredSessionRecord>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read sessions: {e}"))?;
    let parsed: PersistedSessions =
        serde_json::from_str(&raw).map_err(|e| format!("parse sessions: {e}"))?;
    Ok(parsed.sessions)
}

fn save_sessions(path: &Path, sessions: &[StoredSessionRecord]) -> Result<(), String> {
    let payload = PersistedSessions {
        sessions: sessions.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| format!("serialize sessions: {e}"))?;
    write_file_atomic_0600(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod sound_requests;
    use crate::tools::QuackRuntimeConfig;
    use chrono::Datelike;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder, RgbImage};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_test_server(
        dir: &Path,
    ) -> (Arc<QuackRuntime>, CompanionServerHandle, Arc<AtomicBool>) {
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.join("runtime"))).unwrap();
        let dirty = Arc::new(AtomicBool::new(false));
        let cfg = CompanionConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            friendly_name: "Kitchen".to_string(),
            mdns_hostname: "kitchen".to_string(),
            state_dir: dir.join("companion_state"),
            ui_dirty: Some(dirty.clone()),
        };
        let handle = start_companion_server(rt.clone(), cfg).await.unwrap();
        (rt, handle, dirty)
    }

    fn make_png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x % 255) as u8, (y % 255) as u8, 90]);
        }
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, ColorType::Rgb8.into())
            .unwrap();
        out
    }

    fn make_fake_exif_jpeg_bytes() -> Vec<u8> {
        // Encode a valid JPEG and verify our upload strips APP1/EXIF when re-encoded.
        let img = RgbImage::from_fn(32, 24, |x, y| image::Rgb([x as u8 * 4, y as u8 * 8, 120]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode_image(&img)
            .unwrap();
        // Inject a synthetic APP1 EXIF segment right after SOI (FF D8).
        let mut with_exif = Vec::with_capacity(jpeg.len() + 20);
        with_exif.extend_from_slice(&jpeg[..2]);
        let app1_payload = b"Exif\0\0FAKEGPS_LAT_LON";
        let seg_len = (app1_payload.len() + 2) as u16;
        with_exif.extend_from_slice(&[0xFF, 0xE1]);
        with_exif.extend_from_slice(&seg_len.to_be_bytes());
        with_exif.extend_from_slice(app1_payload);
        with_exif.extend_from_slice(&jpeg[2..]);
        with_exif
    }

    #[tokio::test]
    async fn photo_qr_link_retries_and_saves_first_photo_before_confirming() {
        let dir = tempdir().unwrap();
        let (rt, companion, _) = spawn_test_server(dir.path()).await;
        let svc = &rt.ctx.screensaver;
        let addr = companion.local_addr();
        let session = svc.start_qr_link_session(addr.ip(), addr.port());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5)).build().unwrap();

        let form = client.get(&session.url).send().await.unwrap();
        assert_eq!(form.status(), 200);
        assert_eq!(form.headers()["cache-control"], "no-store");
        assert!(form.text().await.unwrap().contains("Add Photo Album"));
        let unauthorized = client.get(format!("http://{addr}{QR_LINK_PATH}?s=invalid")).send().await.unwrap();
        assert_eq!(unauthorized.status(), 403);
        let bad_submission = client.post(&session.url)
            .header("Content-Type", "Application/JSON; charset=utf-8")
            .body(r#"{"s":"invalid"}"#)
            .send().await.unwrap();
        assert_eq!(bad_submission.status(), 403);
        let wrong_origin = client.post(&session.url)
            .header("Origin", "http://example.test")
            .send().await.unwrap();
        assert_eq!(wrong_origin.status(), 403);
        let too_large = client.post(&session.url)
            .body("x".repeat(QR_LINK_MAX_BODY_BYTES + 1))
            .send().await.unwrap();
        assert_eq!(too_large.status(), 413);

        let fixture = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture_url = format!("http://{}", fixture.local_addr().unwrap());
        let fixture_share_id = "SyntheticAlbum123";
        svc.set_mock_base_url(fixture_share_id, fixture_url);
        let jpeg = make_fake_exif_jpeg_bytes();
        let (provider_started, waiting_for_provider) = oneshot::channel();
        let (resume_provider, provider_may_continue) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut pause = Some((provider_started, provider_may_continue));
            let mut manifest_requests = 0;
            while let Ok((mut stream, _)) = fixture.accept().await {
                let mut request = [0; 4096];
                let count = stream.read(&mut request).await.unwrap();
                let target = String::from_utf8_lossy(&request[..count]);
                let path = target.split_whitespace().nth(1).unwrap();
                let body = if path.ends_with("/sharedstreams/webstream") {
                    manifest_requests += 1;
                    if manifest_requests == 2 && let Some((started, resume)) = pause.take() {
                        started.send(()).unwrap();
                        resume.await.unwrap();
                    }
                    let photos = if manifest_requests == 1 { json!([]) } else {
                        json!([{
                            "photoGuid": "first-photo",
                            "derivatives": {
                                "32": { "checksum": "first-checksum", "width": 32, "height": 24, "fileSize": jpeg.len() }
                            },
                        }])
                    };
                    json!({ "streamName": "Synthetic Album", "photos": photos }).to_string().into_bytes()
                } else if path.ends_with("/sharedstreams/webasseturls") {
                    json!({
                        "locations": { "cvws.icloud-content.com": { "hosts": ["cvws.icloud-content.com"] } },
                        "items": { "first-checksum": { "url_location": "cvws.icloud-content.com", "url_path": "/first.jpg" } }
                    }).to_string().into_bytes()
                } else {
                    assert_eq!(path, "/first.jpg");
                    jpeg.clone()
                };
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
            }
        });

        let submit = |url: &str| client.post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("kind=icloud_shared_album&label=Synthetic+Album&url_or_token={fixture_share_id}"));
        let failed = submit(&session.url).send().await.unwrap();
        assert_eq!(failed.status(), 422);
        assert!(failed.text().await.unwrap().contains("No photo could be imported"));
        assert!(svc.list_albums().unwrap().is_empty());

        let dismissed = tokio::spawn(submit(&session.url).send());
        tokio::time::timeout(Duration::from_secs(5), waiting_for_provider).await.unwrap().unwrap();
        svc.stop_qr_link_session();
        resume_provider.send(()).unwrap();
        let canceled = dismissed.await.unwrap().unwrap();
        assert_eq!(canceled.status(), 422);
        assert!(canceled.text().await.unwrap().contains("Open a new QR link"));
        assert!(svc.list_albums().unwrap().is_empty());

        let session = svc.start_qr_link_session(addr.ip(), addr.port());
        let imported = submit(&session.url).send().await.unwrap();
        assert_eq!(imported.status(), 200);
        assert!(imported.text().await.unwrap().contains("first photo is saved"));
        let albums = svc.list_albums().unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].cached_count, 1);
        assert_eq!(svc.qr_link_result(&session.session_id), Some(true));
        assert_eq!(submit(&session.url).send().await.unwrap().status(), 403);

        let restarted = QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("runtime"))).unwrap();
        assert_eq!(restarted.ctx.screensaver.list_albums().unwrap()[0].cached_count, 1);
        let assets_dir = dir.path().join("runtime/screensaver_cache/assets");
        let asset = std::fs::read_dir(assets_dir).unwrap().next().unwrap().unwrap();
        let saved = std::fs::read(asset.path()).unwrap();
        assert!(!saved.windows(4).any(|header| header == b"Exif"));
        assert_eq!(image::load_from_memory(&saved).unwrap().width(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(dir.path().join("runtime/screensaver-albums.json")).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        let next_session = svc.start_qr_link_session(addr.ip(), addr.port());
        svc.stop_qr_link_session();
        assert_eq!(client.get(&next_session.url).send().await.unwrap().status(), 403);
        server.abort();
    }

    async fn raw_http_request(addr: SocketAddr, req: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, text)
    }

    async fn pair_via_qr(handle: &CompanionServerHandle, client: &reqwest::Client) -> String {
        let snap = handle.start_qr_pairing("127.0.0.1");
        let url = snap.qr_pair_url.unwrap();
        let code = url.split("pair=").nth(1).unwrap().to_string();
        let base = format!("http://{}", handle.local_addr());
        let resp = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": code, "device_name": "Test Phone" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().await.unwrap();
        body["token"].as_str().unwrap().to_string()
    }

    async fn next_settings_frame(reader: &mut BufReader<TcpStream>) -> Value {
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut line = String::new();
            reader.read_line_bounded(&mut line, 1024).await.unwrap();
            assert_eq!(line, "event: settings\n");
            line.clear();
            reader.read_line_bounded(&mut line, 1024).await.unwrap();
            let value = serde_json::from_str::<Value>(line.strip_prefix("data: ").unwrap()).unwrap();
            line.clear();
            reader.read_line_bounded(&mut line, 1024).await.unwrap();
            assert_eq!(line, "\n");
            value
        }).await.expect("expected immediate settings frame")
    }

    #[tokio::test]
    async fn settings_stream_auth_snapshot_updates_capacity_and_revocation() {
        let dir = tempdir().unwrap();
        let (rt, handle, _) = spawn_test_server(dir.path()).await;
        let client = reqwest::Client::new();
        let addr = handle.local_addr();
        let base = format!("http://{addr}");
        let url = format!("{base}/api/state/stream");
        assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
        let owner = pair_via_qr(&handle, &client).await;
        let member = pair_via_qr(&handle, &client).await;
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(format!(
            "GET /api/state/stream HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {member}\r\n\r\n"
        ).as_bytes()).await.unwrap();
        let mut reader = BufReader::new(tcp);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            let mut line = String::new();
            assert!(reader.read_line_bounded(&mut line, 1024).await.unwrap() > 0);
            headers.push_str(&line);
        }
        assert!(headers.starts_with("HTTP/1.1 200"));
        assert!(headers.contains("Content-Type: text/event-stream"));
        assert!(headers.contains("X-Accel-Buffering: no"));
        let first = next_settings_frame(&mut reader).await;
        assert_eq!(first["revision"], rt.ctx.settings.get().revision);
        assert_eq!(first["volume"], rt.ctx.settings.get().volume);
        for (path, body, key, expected) in [
            ("tool", json!({"tool": "settings.patch", "args": {"muted": true}}), "muted", json!(true)),
            ("volume", json!({"volume": 34}), "volume", json!(34)),
            ("brightness", json!({"brightness": 71}), "brightness", json!(71)),
            ("settings", json!({"night_mode": true, "brightness": 65}), "brightness", json!(65)),
        ] {
            let response = client.post(format!("{base}/api/{path}")).bearer_auth(&member)
                .json(&body).send().await.unwrap();
            assert_eq!(response.status(), 200);
            let event = next_settings_frame(&mut reader).await;
            assert_eq!(event[key], expected);
            assert_eq!(event["revision"], rt.ctx.settings.get().revision);
            assert!(event["updated_at_unix"].is_u64());
        }
        rt.ctx.settings.patch(crate::state::SettingsPatch {
            volume: Some(18),
            ..Default::default()
        }).unwrap();
        assert_eq!(next_settings_frame(&mut reader).await["volume"], 18);
        handle.broadcast_controls_snapshot(17, false, 43);
        assert_eq!(next_settings_frame(&mut reader).await["volume"], 17);
        let mut streams = Vec::new();
        for _ in 1..MAX_SSE_CONNS {
            let stream = client.get(&url).bearer_auth(&owner).send().await.unwrap();
            assert_eq!(stream.status(), 200);
            streams.push(stream);
        }
        assert_eq!(client.get(&url).bearer_auth(&owner).send().await.unwrap().status(), 429);
        let id = handle.state.authenticate_token(&member).unwrap().id;
        handle.state.revoke_device(&id).unwrap();
        handle.broadcast_controls_snapshot(50, false, 50);
        let mut byte = [0u8; 1];
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), reader.read(&mut byte)).await.unwrap().unwrap(), 0);
        assert_eq!(client.get(&url).bearer_auth(&owner).send().await.unwrap().status(), 200);
        handle.shutdown();
    }

    #[tokio::test]
    async fn device_and_personal_names_are_durable_and_scoped() {
        let dir = tempdir().unwrap();
        let (_, handle, dirty) = spawn_test_server(dir.path()).await;
        let client = reqwest::Client::new();
        let base = format!("http://{}", handle.local_addr());
        let owner = pair_via_qr(&handle, &client).await;
        let owner_id = handle.state.authenticate_token(&owner).unwrap().id;
        let member = pair_via_qr(&handle, &client).await;
        let id = handle.state.authenticate_token(&member).unwrap().id;
        let url = format!("{base}/api/pair/devices/name");
        let rename = |token: &str, value: Value| client.post(&url).bearer_auth(token).json(&value);
        dirty.store(false, Ordering::SeqCst);
        let renamed: Value = rename(&member, json!({"device_name":"  Office phone  "}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(renamed["device"]["display_label"], "Office phone");
        assert!(dirty.load(Ordering::SeqCst));
        assert_eq!(rename(&member, json!({"id":owner_id,"device_name":"Other"}))
            .send().await.unwrap().status(), 403);
        assert_eq!(rename(&member, json!({"id":id,"display_name":"  Jo  "}))
            .send().await.unwrap().status(), 200);
        assert_eq!(rename(&owner, json!({"id":id,"device_name":"iPhone","display_name":"  Sam "}))
            .send().await.unwrap().status(), 200);
        for bad in [json!({"device_name":"   "}), json!({"device_name":"x".repeat(49)}),
            json!({"display_name":"x".repeat(41)}), json!({"display_name":"a\nb"}),
            json!({"device_name":"a\u{0000}b"})] {
            assert_eq!(rename(&member, bad).send().await.unwrap().status(), 400);
        }
        let stored = load_sessions(&handle.state.sessions_path).unwrap();
        let saved = stored.iter().find(|s| s.id == id).unwrap();
        assert_eq!(saved.device_name, "iPhone");
        assert_eq!(saved.display_name.as_deref(), Some("Sam"));
        let list: Value = client.get(format!("{base}/api/pair/devices")).bearer_auth(&member)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(list["devices"][1]["display_label"], "Sam");
        handle.shutdown();
    }

    #[tokio::test]
    async fn mdns_fqdn_sanitizes_and_strips_tld() {
        let expected = format!("kitchen.{MDNS_TLD}");
        assert_eq!(mdns_fqdn("Kitchen"), expected);
        assert_eq!(mdns_fqdn(&format!("kitchen.{MDNS_TLD}.")), expected);
        assert_eq!(mdns_fqdn("my_room!"), format!("my-room.{MDNS_TLD}"));
    }

    #[tokio::test]
    async fn companion_sound_covers_are_paired_local_and_scoped_to_the_indexed_pack() {
        let dir = tempdir().unwrap();
        let (rt, handle, dirty) = spawn_test_server(dir.path()).await;
        let client = reqwest::Client::new();
        let url = format!("http://{}/api/sounds/thumb?id=duck", handle.local_addr());
        assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
        let token = pair_via_qr(&handle, &client).await;
        let pack = rt.ctx.sounds_pipeline.installed_dir().join("duck");
        std::fs::create_dir_all(&pack).unwrap();
        let thumb = pack.join("thumb.png");
        let png = make_png_bytes(16, 12);
        std::fs::write(&thumb, &png).unwrap();
        let index = |path: &Path| {
            rt.ctx.pack_index.mark_rehydrated(
                "duck", pack.to_str().unwrap(), path.to_str(), png.len() as u64, 0,
            ).unwrap();
        };
        index(&thumb);
        dirty.store(false, Ordering::Release);
        let fetch = || client.get(&url).bearer_auth(&token).send();
        let response = fetch().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.bytes().await.unwrap().as_ref(), png.as_slice());
        assert!(rt.ctx.sounds.active().is_none());
        assert!(!dirty.load(Ordering::Acquire));
        let outside = dir.path().join("other.png");
        std::fs::write(&outside, &png).unwrap();
        index(&outside);
        assert_eq!(fetch().await.unwrap().status(), 404);
        std::fs::write(&thumb, b"unavailable").unwrap();
        index(&thumb);
        assert_eq!(fetch().await.unwrap().status(), 404);
        handle.shutdown();
    }

    #[tokio::test]
    async fn unauthenticated_requests_rejected_and_info_is_minimal() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Public info has no secrets or entity IDs.
        let info: Value = client
            .get(format!("{base}/api/info"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(info["name"], "Kitchen");
        assert_eq!(info["capabilities"]["state_stream"], true);
        assert_eq!(info["capabilities"]["photo_metadata"], true);
        assert_eq!(info["paired"], false);
        assert!(info.get("entities").is_none());

        // Static PWA asset returns 200 with CSP header.
        let html_resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(html_resp.status().as_u16(), 200);
        assert!(html_resp.headers().contains_key("content-security-policy"));

        // Protected endpoints fail closed with 401.
        assert_eq!(
            client.get(format!("{base}/api/state")).send().await.unwrap().status().as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/tool"))
                .json(&json!({ "tool": "settings.get" }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/photos/upload"))
                .body(make_png_bytes(8, 8))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/auth/provider"))
                .json(&json!({ "provider": "gemini", "api_key": "test" }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .get(format!("{base}/api/auth/status"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn qr_pairing_is_single_use_and_mints_cookie_and_hashed_session() {
        let dir = tempdir().unwrap();
        let (_rt, handle, dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let snap = handle.start_qr_pairing("127.0.0.1");
        let qr_url = snap.qr_pair_url.unwrap();
        let code = qr_url.split("pair=").nth(1).unwrap().to_string();

        // First claim succeeds, sets HttpOnly SameSite=Strict cookie, omits token for web client.
        let resp = client
            .post(format!("{base}/api/pair/claim"))
            .json(&json!({ "code": code, "device_name": "Safari", "display_name": "  Sam  " }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let set_cookie = resp
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("quack_companion="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();
        let raw_tok = cookie_pair.split('=').nth(1).unwrap().to_string();
        let body: Value = resp.json().await.unwrap();
        assert!(body.get("token").is_none());
        assert_eq!(body["device"]["display_name"], "Sam");
        assert_eq!(body["device"]["device_name"], "Safari");
        assert!(dirty.load(Ordering::SeqCst));

        // Second claim with the same QR code MUST fail with 401.
        let replay = client
            .post(format!("{base}/api/pair/claim"))
            .json(&json!({ "code": code }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status().as_u16(), 401);

        // Verify sessions file is 0600 and does NOT contain raw token.
        let sess_path = dir.path().join("companion_state/companion-sessions.json");
        let sess_disk = std::fs::read_to_string(&sess_path).unwrap();
        assert!(!sess_disk.contains(&raw_tok));
        assert!(sess_disk.contains(&sha256_hex(raw_tok.as_bytes())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sess_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Cookie auth works on /api/state.
        let state_resp = client
            .get(format!("{base}/api/state"))
            .header("Cookie", &cookie_pair)
            .send()
            .await
            .unwrap();
        assert_eq!(state_resp.status().as_u16(), 200);

        // Bearer auth works too.
        let bearer_val = format!("Bearer {raw_tok}");
        let bearer_resp = client
            .get(format!("{base}/api/state"))
            .header("Authorization", &bearer_val)
            .send()
            .await
            .unwrap();
        assert_eq!(bearer_resp.status().as_u16(), 200);

        handle.shutdown();
    }

    #[tokio::test]
    async fn tap_to_approve_and_deny_flows_work() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // 1. Request tap approval.
        let req_resp: Value = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({ "device_name": "Living Room Phone", "display_name": "  Jo  " }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let req_id = req_resp["request_id"].as_str().unwrap().to_string();
        let poll_tok = req_resp["poll_token"].as_str().unwrap().to_string();
        assert_eq!(req_resp["verification_code"].as_str().unwrap().len(), 7);

        // Duplicate concurrent request while pending returns 429.
        let dup = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({ "device_name": "Second Phone" }))
            .send()
            .await
            .unwrap();
        assert_eq!(dup.status().as_u16(), 429);

        // Wrong poll token rejected with 401.
        let bad_poll = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll=wrong"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_poll.status().as_u16(), 401);

        // Pending status before approval.
        let pending: Value = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll={poll_tok}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pending["status"], "pending");

        // Approve on unit UI -> poll mints session ONCE.
        assert!(handle.approve_pending(&req_id).unwrap());
        let approved = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll={poll_tok}"))
            .header("X-Quack-Client", "ios-native")
            .send()
            .await
            .unwrap();
        assert_eq!(approved.status().as_u16(), 200);
        let approved_json: Value = approved.json().await.unwrap();
        assert_eq!(approved_json["status"], "approved");
        assert_eq!(approved_json["device"]["display_label"], "Jo");
        assert!(approved_json["token"].as_str().is_some());

        // Re-polling consumed request fails.
        let consumed = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll={poll_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(consumed.status().as_u16(), 401);

        // 2. Deny flow.
        let req2: Value = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({ "device_name": "Guest" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let req2_id = req2["request_id"].as_str().unwrap();
        let poll2 = req2["poll_token"].as_str().unwrap();
        assert!(handle.deny_pending(req2_id).unwrap());
        let denied = client
            .get(format!("{base}/api/pair/status?id={req2_id}&poll={poll2}"))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status().as_u16(), 403);

        handle.shutdown();
    }

    #[tokio::test]
    async fn pairing_rate_limits_after_five_failures() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        for _ in 0..5 {
            let r = client
                .post(format!("{base}/api/pair/claim"))
                .json(&json!({ "code": "badcode" }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401);
        }
        let limited = client
            .post(format!("{base}/api/pair/claim"))
            .json(&json!({ "code": "badcode" }))
            .send()
            .await
            .unwrap();
        assert_eq!(limited.status().as_u16(), 429);

        handle.shutdown();
    }

    #[tokio::test]
    async fn dns_rebinding_csrf_origin_and_duplicate_host_rejected() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let addr = handle.local_addr();

        // Untrusted Host -> 403.
        let (st1, _) = raw_http_request(
            addr,
            "GET /api/info HTTP/1.1\r\nHost: evil.example.com\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(st1, 403);

        // Duplicate Host -> 403.
        let (st2, _) = raw_http_request(
            addr,
            &format!("GET /api/info HTTP/1.1\r\nHost: {addr}\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(st2, 403);

        // Cross-origin CSRF -> 403.
        let (st3, _) = raw_http_request(
            addr,
            &format!(
                "GET /api/info HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.example.com\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st3, 403);

        // Allowed mDNS Host + matching Origin -> 200.
        let fqdn = format!("kitchen.{MDNS_TLD}:{}", addr.port());
        let (st4, _) = raw_http_request(
            addr,
            &format!(
                "GET /api/info HTTP/1.1\r\nHost: {fqdn}\r\nOrigin: http://{fqdn}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st4, 200);

        handle.shutdown();
    }

    #[tokio::test]
    async fn tool_allowlist_blocks_sensitive_tools_and_allows_safe_ones() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = format!("Bearer {tok}");

        for blocked in [
            "agent.turn",
            "ai.status",
            "ai.configure",
            "home.set",
            "qa.screenshot",
            "device.diagnostics",
            "character.list",
            "character.set",
            "character.set_enabled",
            "character.create",
            "display.orientation_set",
        ] {
            let r = client
                .post(format!("{base}/api/tool"))
                .header("Authorization", &auth_hdr)
                .json(&json!({ "tool": blocked, "args": {} }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "{blocked} must be forbidden");
        }

        let state: Value = client
            .get(format!("{base}/api/state"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(state["settings"]["settings"]["volume"].is_number());
        assert!(state.get("characters").is_none());
        assert!(state["device"].get("active_character_id").is_none());
        assert!(
            state["settings"]["settings"]
                .get("character_visible")
                .is_none()
        );

        let legacy_patch = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", &auth_hdr)
            .json(&json!({"tool": "settings.patch", "args": {"character_visible": true}}))
            .send()
            .await
            .unwrap();
        assert_eq!(legacy_patch.status().as_u16(), 400);

        let r_get = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "tool": "settings.get", "args": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_get.status().as_u16(), 200);

        let r_focus = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "tool": "focus.set", "args": { "mode": "do_not_disturb" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_focus.status().as_u16(), 200);
        let focus_json: Value = r_focus.json().await.unwrap();
        assert_eq!(focus_json["result"]["mode"], "do_not_disturb");

        handle.shutdown();
    }

    #[tokio::test]
    async fn photo_upload_strips_exif_blocks_bombs_and_traversal_and_supports_delta_delete() {
        let dir = tempdir().unwrap();
        let (rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = format!("Bearer {tok}");

        // Path traversal album slug rejected.
        let trav = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "../escape")
            .body(make_png_bytes(16, 16))
            .send()
            .await
            .unwrap();
        assert_eq!(trav.status().as_u16(), 400);

        // Decompression bomb header (fake PNG claiming 20000x20000) rejected.
        let mut bomb = make_png_bytes(16, 16);
        // Overwrite PNG IHDR width/height at offsets 16..24 with 20000x20000.
        bomb[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        let bomb_resp = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "trip")
            .body(bomb)
            .send()
            .await
            .unwrap();
        assert_eq!(bomb_resp.status().as_u16(), 400);

        // Valid JPEG with EXIF APP1 is stripped on disk and registered as companion_trip.
        let jpeg_with_exif = make_fake_exif_jpeg_bytes();
        let up = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "trip")
            .header("X-Quack-Album-Label", "Summer Trip")
            .header("X-Quack-Asset-Id", "asset-001")
            .header("X-Quack-Caption", "Sunset")
            .body(jpeg_with_exif)
            .send()
            .await
            .unwrap();
        assert_eq!(up.status().as_u16(), 200);
        let up_json: Value = up.json().await.unwrap();
        assert_eq!(up_json["ok"], true);
        assert_eq!(up_json["album_id"], "companion_trip");
        let sha = up_json["sha256"].as_str().unwrap();

        let disk_jpg = std::fs::read(
            dir.path()
                .join(format!("companion_state/companion-photos/trip/{sha}.jpg")),
        )
        .unwrap();
        assert!(
            !disk_jpg.windows(4).any(|w| w == b"Exif"),
            "EXIF must be stripped"
        );
        assert!(
            !disk_jpg.windows(7).any(|w| w == b"FAKEGPS"),
            "GPS payload must be stripped"
        );

        // Delta sync lists the asset.
        let synced: Value = client
            .get(format!("{base}/api/photos/synced?album=trip"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(synced["assets"].as_array().unwrap().len(), 1);
        assert_eq!(synced["assets"][0]["asset_id"], "asset-001");

        // Screensaver registered companion_trip with 1 photo.
        let albums = rt.ctx.screensaver.list_albums().unwrap();
        assert!(albums.iter().any(|a| a.id == "companion_trip" && a.photo_count == 1));

        // Delete removes photo and triggers revocation sync.
        let del = client
            .delete(format!("{base}/api/photos/upload?album=trip&asset_id=asset-001"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(del.status().as_u16(), 200);
        let albums_after = rt.ctx.screensaver.list_albums().unwrap();
        assert!(albums_after.iter().any(|a| a.id == "companion_trip" && a.photo_count == 0));

        handle.shutdown();
    }

    #[tokio::test]
    async fn ai_auth_storage_enforces_0600_and_redacts_secrets() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = format!("Bearer {tok}");

        // Control chars in API key rejected.
        let bad = client
            .post(format!("{base}/api/auth/provider"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "provider": "openai", "api_key": "bad\nkey" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status().as_u16(), 400);

        // Save valid test credential (constructed dynamically to satisfy private-pattern checks).
        let secret_val = ["test", "cred", "9876", "abcd"].join("-");
        let save = client
            .post(format!("{base}/api/auth/provider"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "provider": "openai", "api_key": secret_val }))
            .send()
            .await
            .unwrap();
        assert_eq!(save.status().as_u16(), 200);
        let save_text = save.text().await.unwrap();
        assert!(!save_text.contains(&secret_val));

        let auth_path = dir.path().join("companion_state/ai-auth.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // GET /api/auth/status never leaks the raw key, only redacted hint.
        let status_text = client
            .get(format!("{base}/api/auth/status"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!status_text.contains(&secret_val));
        assert!(status_text.contains("...abcd"));

        // OAuth start generates authorize_url & state.
        let oauth_start: Value = client
            .post(format!("{base}/api/auth/oauth/start"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "provider": "openrouter", "redirect_uri": "quack://oauth/callback" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(oauth_start["authorize_url"].as_str().unwrap().starts_with("https://openrouter.ai/auth"));
        assert!(!oauth_start["state"].as_str().unwrap().is_empty());

        handle.shutdown();
    }

    #[tokio::test]
    async fn static_index_sets_cookie_only_for_valid_bearer_header() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;

        // Unauthenticated GET / must NOT set a cookie.
        let unauth = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(unauth.status().as_u16(), 200);
        assert!(unauth.headers().get("set-cookie").is_none());

        // Invalid Bearer on GET / must NOT set a cookie.
        let invalid_tok = ["invalid", "tok"].join("-");
        let invalid = client
            .get(format!("{base}/"))
            .header("Authorization", format!("Bearer {invalid_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status().as_u16(), 200);
        assert!(invalid.headers().get("set-cookie").is_none());

        // Valid Bearer on GET / and GET /index.html sets quack_companion cookie.
        for path in ["/", "/index.html"] {
            let valid = client
                .get(format!("{base}{path}"))
                .header("Authorization", format!("Bearer {tok}"))
                .send()
                .await
                .unwrap();
            assert_eq!(valid.status().as_u16(), 200);
            let set_cookie = valid
                .headers()
                .get("set-cookie")
                .expect("Set-Cookie header expected for valid Bearer")
                .to_str()
                .unwrap();
            assert!(set_cookie.contains(&format!("quack_companion={tok}")));
            assert!(set_cookie.contains("HttpOnly"));
            assert!(set_cookie.contains("SameSite=Strict"));
            assert!(set_cookie.contains("Path=/"));
            assert!(set_cookie.contains("Max-Age=2592000"));
        }

        handle.shutdown();
    }

    #[tokio::test]
    async fn tailscale_serve_loopback_proxy_origin_and_secure_cookie_work_and_block_spoofing() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let addr = handle.local_addr();
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;

        // Loopback proxy (`tailscale serve`) forwarding `Host: 127.0.0.1:<port>` +
        // `X-Forwarded-Host: kitchen.example.ts.net` + `X-Forwarded-Proto: https` works cleanly.
        let (status, proxied) = raw_http_request(
            addr,
            &format!(
                "GET /api/info HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Origin: https://kitchen.example.ts.net\r\n\
                 X-Forwarded-Host: kitchen.example.ts.net\r\n\
                 X-Forwarded-Proto: https\r\n\
                 Connection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 200, "proxied: {proxied}");

        // Default HTTPS port `:443` in Host matches `Origin: https://kitchen.example.ts.net`.
        let (status, default_port) = raw_http_request(
            addr,
            "GET /api/info HTTP/1.1\r\n\
             Host: kitchen.example.ts.net:443\r\n\
             Origin: https://kitchen.example.ts.net\r\n\
             Connection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200, "default_port: {default_port}");

        // Loopback `X-Forwarded-Proto: https` automatically adds `; Secure` to `Set-Cookie`.
        let (status, secure_idx) = raw_http_request(
            addr,
            &format!(
                "GET / HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Authorization: Bearer {tok}\r\n\
                 X-Forwarded-Host: kitchen.example.ts.net\r\n\
                 X-Forwarded-Proto: https\r\n\
                 Connection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            secure_idx.contains("; Secure;"),
            "expected Secure cookie over loopback HTTPS proxy: {secure_idx}"
        );

        // Non-ts.net `X-Forwarded-Host` is still rejected even from loopback.
        let (status, evil_fwd) = raw_http_request(
            addr,
            &format!(
                "GET /api/info HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Origin: https://evil.example.com\r\n\
                 X-Forwarded-Host: evil.example.com\r\n\
                 Connection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 403, "evil_fwd: {evil_fwd}");

        // Non-loopback peer spoofing `X-Forwarded-Host: kitchen.example.ts.net` MUST be rejected.
        let non_loopback: SocketAddr = "192.0.2.50:54321".parse().unwrap();
        let headers = vec![("x-forwarded-host".to_string(), "kitchen.example.ts.net".to_string())];
        assert!(!origin_matches_request(
            "https://kitchen.example.ts.net",
            "192.0.2.10:8080",
            &headers,
            non_loopback,
        ));

        handle.shutdown();
    }

    #[tokio::test]
    async fn backup_endpoints_require_auth_and_scope_pull_token_strictly() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Unauthenticated requests to all backup endpoints MUST fail closed with 401.
        assert_eq!(
            client
                .get(format!("{base}/api/backup/latest"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .get(format!("{base}/api/backup/status"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/backup/recovery-key"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/backup/pull-token"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/backup/restore"))
                .body(b"QBK1dummy".to_vec())
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        // Pair via QR and mint a read-only pull token.
        let session_tok = pair_via_qr(&handle, &client).await;
        let session_hdr = format!("Bearer {session_tok}");
        let tok_resp = client
            .post(format!("{base}/api/backup/pull-token"))
            .header("Authorization", &session_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(tok_resp.status().as_u16(), 200);
        assert_eq!(
            tok_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let tok_json: Value = tok_resp.json().await.unwrap();
        let pull_tok = tok_json["pull_token"].as_str().unwrap().to_string();
        assert!(!pull_tok.is_empty());
        assert!(
            tok_json["pull_url"]
                .as_str()
                .unwrap()
                .ends_with("/api/backup/latest")
        );
        let pull_hdr = format!("Bearer {pull_tok}");

        // Pull token MUST be rejected with 401 on every other endpoint.
        for path in [
            "/api/state",
            "/api/backup/status",
        ] {
            let r = client
                .get(format!("{base}{path}"))
                .header("Authorization", &pull_hdr)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401, "pull token must fail on GET {path}");
        }
        let tool_rej = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", &pull_hdr)
            .json(&json!({ "tool": "settings.get" }))
            .send()
            .await
            .unwrap();
        assert_eq!(tool_rej.status().as_u16(), 401);
        for path in [
            "/api/backup/recovery-key",
            "/api/backup/pull-token",
            "/api/backup/restore",
        ] {
            let r = client
                .post(format!("{base}{path}"))
                .header("Authorization", &pull_hdr)
                .body(b"QBK1test".to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401, "pull token must fail on POST {path}");
        }

        // Pull token works on GET /api/backup/latest -> 200 + ETag + QBK1 magic.
        let dl = client
            .get(format!("{base}/api/backup/latest"))
            .header("Authorization", &pull_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status().as_u16(), 200);
        assert_eq!(
            dl.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let disp = dl
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(disp.contains("quack-backup.quack-backup"));
        let etag = dl
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(!etag.is_empty());
        let bytes = dl.bytes().await.unwrap();
        assert!(bytes.len() > 4);
        assert_eq!(&bytes[..4], b"QBK1");

        // Matching If-None-Match (exact and weak/quoted) returns 304 Not Modified with empty body.
        let not_mod = client
            .get(format!("{base}/api/backup/latest"))
            .header("Authorization", &pull_hdr)
            .header("If-None-Match", &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(not_mod.status().as_u16(), 304);
        assert_eq!(
            not_mod.headers().get("etag").unwrap().to_str().unwrap(),
            etag
        );
        assert!(not_mod.bytes().await.unwrap().is_empty());

        let weak_etag = format!("W/\"{}\"", etag.trim_matches('"'));
        let not_mod_weak = client
            .get(format!("{base}/api/backup/latest"))
            .header("Authorization", &pull_hdr)
            .header("If-None-Match", &weak_etag)
            .send()
            .await
            .unwrap();
        assert_eq!(not_mod_weak.status().as_u16(), 304);

        // ?include_packs=false also succeeds with pull token.
        let slim = client
            .get(format!("{base}/api/backup/latest?include_packs=false"))
            .header("Authorization", &pull_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(slim.status().as_u16(), 200);
        let slim_bytes = slim.bytes().await.unwrap();
        assert_eq!(&slim_bytes[..4], b"QBK1");

        handle.shutdown();
    }

    #[tokio::test]
    async fn voice_memory_requires_paired_session_and_strict_json_actions() {
        use crate::notebook::{Notebook, NotebookScope, NotebookTurn};

        let dir = tempdir().unwrap();
        let (runtime, handle, _) = spawn_test_server(dir.path()).await;
        let client = reqwest::Client::new();
        let base = format!("http://{}", handle.local_addr());
        let endpoint = format!("{base}/api/voice-memory");

        let response = client
            .post(&endpoint)
            .json(&json!({ "action": "erase" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401);
        let unpaired = client
            .post(&endpoint)
            .json(&json!({ "action": "forget_me" }))
            .send()
            .await
            .unwrap();
        assert_eq!(unpaired.status().as_u16(), 401);
        let response = client
            .get(format!("{base}/api/state"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401);

        let token = pair_via_qr(&handle, &client).await;
        let post = || client.post(&endpoint).bearer_auth(&token);

        let response = post()
            .header("Origin", "http://other.example")
            .json(&json!({ "action": "erase" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 403);

        let response = post()
            .header("Content-Type", "text/plain")
            .body(r#"{"action":"erase"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 415);
        for invalid in [
            json!({ "action": "download" }),
            json!({ "action": "enable", "person": "untrusted" }),
            json!({ "action": "forget_me", "profile": "untrusted" }),
            json!({ "action": "forget_me", "request": "e8d75a2a-88dd-4c91-9376-154d5a5744a1" }),
            json!({ "action": "allow_private" }),
            json!({ "action": "deny_private", "request": "untrusted" }),
            json!({}),
        ] {
            let response = post().json(&invalid).send().await.unwrap();
            assert_eq!(response.status().as_u16(), 400);
        }

        let response = client
            .get(&endpoint)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let standalone = response.json::<Value>().await.unwrap();
        let response = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let snapshot: Value = response.json().await.unwrap();
        assert_eq!(
            snapshot["voice_memory"],
            json!({
                "enabled": false,
                "room_listening": false,
                "available": runtime.ctx.voice_memory.available(),
                "consent": "idle",
                "private_request": null,
            })
        );

        assert_eq!(standalone, snapshot["voice_memory"]);

        let stale = "e8d75a2a-88dd-4c91-9376-154d5a5744a1";
        for action in ["allow_private", "deny_private"] {
            let response = post()
                .json(&json!({ "action": action, "request": stale }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 409);
        }

        let response = post()
            .json(&json!({ "action": "room" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({
                "enabled": false,
                "room_listening": true,
                "available": runtime.ctx.voice_memory.available(),
                "consent": "idle",
                "private_request": null,
            })
        );
        let response = client
            .get(&endpoint)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["room_listening"],
            true
        );
        let response = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.json::<Value>().await.unwrap()["voice_memory"]["room_listening"],
            true
        );
        let response = post()
            .json(&json!({ "action": "pause" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["room_listening"],
            false
        );

        let notebook_path = dir
            .path()
            .join("runtime")
            .join(crate::voice_memory::NOTEBOOK_FILE);
        Notebook::open(&notebook_path)
            .unwrap()
            .record_turn(
                NotebookScope::Personal("fixture-profile"),
                NotebookTurn {
                    text: "Original request".into(),
                    source: "fixture-turn".into(),
                    unix_time: 1,
                },
            )
            .unwrap();

        let response = post()
            .json(&json!({ "action": "enable" }))
            .send()
            .await
            .unwrap();
        if runtime.ctx.voice_memory.available() {
            assert_eq!(response.status().as_u16(), 200);
            let status = response.json::<Value>().await.unwrap();
            assert_eq!(status["enabled"], true);
            assert_eq!(status["room_listening"], true);
            let response = post()
                .json(&json!({ "action": "arm" }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200);
            assert_eq!(response.json::<Value>().await.unwrap()["consent"], "armed");

            let other_token = pair_via_qr(&handle, &client).await;
            let response = client
                .get(&endpoint)
                .bearer_auth(&other_token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.json::<Value>().await.unwrap()["consent"], "idle");

            for rejected_token in [&other_token, &token] {
                let response = client
                    .post(&endpoint)
                    .bearer_auth(rejected_token)
                    .json(&json!({ "action": "confirm" }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), 409);
            }
            let response = post()
                .json(&json!({ "action": "cancel" }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200);
            assert_eq!(response.json::<Value>().await.unwrap()["consent"], "idle");

            let owner = handle.state.authenticate_token(&token).unwrap();
            let principal = owner.voice_owner;
            let request = runtime.ctx.voice_memory.fixture_private_request(&principal);
            let owner_status = client
                .get(&endpoint)
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(
                owner_status.json::<Value>().await.unwrap()["private_request"],
                request
            );
            let foreign_status = client
                .get(&endpoint)
                .bearer_auth(&other_token)
                .send()
                .await
                .unwrap();
            assert!(foreign_status.json::<Value>().await.unwrap()["private_request"].is_null());

            let foreign = client
                .post(&endpoint)
                .bearer_auth(&other_token)
                .json(&json!({ "action": "allow_private", "request": &request }))
                .send()
                .await
                .unwrap();
            assert_eq!(foreign.status().as_u16(), 409);
            let first = post()
                .json(&json!({ "action": "deny_private", "request": &request }))
                .send()
                .await
                .unwrap();
            assert_eq!(first.status().as_u16(), 200);
            assert!(first.json::<Value>().await.unwrap()["private_request"].is_null());
            let replay = post()
                .json(&json!({ "action": "allow_private", "request": &request }))
                .send()
                .await
                .unwrap();
            assert_eq!(replay.status().as_u16(), 409);

            let request = runtime.ctx.voice_memory.fixture_private_request(&principal);
            let response = client
                .post(&endpoint)
                .bearer_auth(&other_token)
                .json(&json!({ "action": "forget_me" }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200);
            let status = client
                .get(&endpoint)
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(
                status.json::<Value>().await.unwrap()["private_request"],
                request
            );
            let response = post()
                .json(&json!({ "action": "forget_me" }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200);
            assert!(response.json::<Value>().await.unwrap()["private_request"].is_null());
        } else {
            assert_eq!(response.status().as_u16(), 503);
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"],
                "Voice learning is unavailable on this display.",
            );
            assert!(!runtime.ctx.voice_memory.enabled());
        }

        for action in ["pause", "forget_me", "erase"] {
            let response = post()
                .json(&json!({ "action": action }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200, "{action}");
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({ "enabled": false, "room_listening": false, "available": runtime.ctx.voice_memory.available(), "consent": "idle", "private_request": null })
            );
            assert_eq!(notebook_path.exists(), action != "erase");
        }
        assert!(!runtime.ctx.voice_memory.enabled());
        handle.shutdown();
        let restored =
            QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("runtime"))).unwrap();
        assert!(!restored.ctx.voice_memory.enabled());
    }

    #[tokio::test]
    async fn backup_recovery_key_download_and_restore_roundtrip() {
        let dir = tempdir().unwrap();
        let (_rt, handle, dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = format!("Bearer {tok}");

        // Seed state in companion_state via AI auth endpoint so there is user state to roundtrip.
        let secret_val = ["backup", "roundtrip", "9876", "wxyz"].join("-");
        let save_auth = client
            .post(format!("{base}/api/auth/provider"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "provider": "openai", "api_key": secret_val }))
            .send()
            .await
            .unwrap();
        assert_eq!(save_auth.status().as_u16(), 200);

        // Seed voice-memory files in companion_state and confirm shared backups omit them.
        for private_file in [
            crate::speaker_profiles::SPEAKER_PROFILES_FILE,
            crate::voice_memory::NOTEBOOK_FILE,
            "voice-learning-consent",
        ] {
            crate::backup::write_file_atomic_durable(
                &dir.path().join("companion_state").join(private_file),
                b"private-voice-state",
                0o600,
            )
            .unwrap();
        }

        // Fetch recovery key once (one-time HTTP reveal).
        let key_resp = client
            .post(format!("{base}/api/backup/recovery-key"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(key_resp.status().as_u16(), 200);
        assert_eq!(
            key_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let key_json: Value = key_resp.json().await.unwrap();
        assert_eq!(key_json["one_time_reveal"], true);
        assert_eq!(key_json["rotated"], false);
        let recovery_key = key_json["recovery_key"].as_str().unwrap().to_string();
        assert!(!recovery_key.is_empty());

        // Second reveal over HTTP MUST fail closed with 409 Conflict.
        let second_reveal = client
            .post(format!("{base}/api/backup/recovery-key"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(second_reveal.status().as_u16(), 409);
        let second_json: Value = second_reveal.json().await.unwrap();
        assert_eq!(second_json["already_revealed"], true);
        assert_eq!(second_json["locked"], false);

        // Blind or mismatched rotation MUST fail closed with 403 Forbidden.
        let bad_rotate = client
            .post(format!("{base}/api/backup/recovery-key"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "rotate": true, "current_recovery_key": "wrong-key" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_rotate.status().as_u16(), 403);

        // Download encrypted backup as paired session.
        let dl = client
            .get(format!("{base}/api/backup/latest"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status().as_u16(), 200);
        let archive = dl.bytes().await.unwrap();
        let dl_bytes = archive.clone();
        assert_eq!(&archive[..4], b"QBK1");

        // Status reflects initialized key and tracked files.
        let status: Value = client
            .get(format!("{base}/api/backup/status"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["recovery_key_initialized"], true);
        assert_eq!(status["recovery_key_revealed"], true);
        assert_eq!(status["recovery_key_locked"], false);
        assert!(status["tracked_files"].as_u64().unwrap() >= 1);
        assert!(!status["content_etag"].as_str().unwrap().is_empty());

        // Delete ai-auth.json to verify restore brings it back.
        let ai_auth_path = dir.path().join("companion_state/ai-auth.json");
        std::fs::remove_file(&ai_auth_path).unwrap();
        assert!(!ai_auth_path.exists());

        // Wrong recovery key MUST fail with 400 without leaking secrets/internals.
        let wrong_restore = client
            .post(format!("{base}/api/backup/restore"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Recovery-Key", "wrong-recovery-key")
            .body(archive.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_restore.status().as_u16(), 400);
        let wrong_text = wrong_restore.text().await.unwrap();
        assert!(!wrong_text.contains(&recovery_key));

        // Correct recovery key restores the archive cleanly.
        dirty.store(false, Ordering::SeqCst);
        let ok_restore = client
            .post(format!("{base}/api/backup/restore"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Recovery-Key", &recovery_key)
            .body(archive)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_restore.status().as_u16(), 200);
        let ok_json: Value = ok_restore.json().await.unwrap();
        assert_eq!(ok_json["ok"], true);
        assert!(ok_json["summary"]["restored_files"].as_u64().unwrap() >= 1);
        assert!(dirty.load(Ordering::SeqCst));
        assert!(ai_auth_path.exists());
        let restored_auth = std::fs::read_to_string(&ai_auth_path).unwrap();
        assert!(restored_auth.contains(&secret_val));

        // Verify downloaded shared backup never included voice profiles, notebook, or consent.
        let clean_restore = tempdir().unwrap();
        crate::backup::restore_encrypted_backup(
            clean_restore.path(),
            &dl_bytes,
            &recovery_key,
            None,
        )
        .unwrap();
        for private_file in [
            crate::speaker_profiles::SPEAKER_PROFILES_FILE,
            crate::voice_memory::NOTEBOOK_FILE,
            "voice-learning-consent",
        ] {
            assert!(
                !clean_restore.path().join(private_file).exists(),
                "shared HTTP backup must not export {private_file}"
            );
        }

        handle.shutdown();
    }

    async fn spawn_link_test_server(
        dir: &Path,
        friendly_name: &str,
        mdns_hostname: &str,
    ) -> (Arc<QuackRuntime>, CompanionServerHandle, Arc<AtomicBool>) {
        let mut cfg_rt = QuackRuntimeConfig::new(dir.join("runtime"));
        cfg_rt.unit_name = Some(friendly_name.to_string());
        cfg_rt.allow_loopback_link_http = true;
        let rt = QuackRuntime::new(cfg_rt).unwrap();
        let dirty = Arc::new(AtomicBool::new(false));
        let cfg = CompanionConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            friendly_name: friendly_name.to_string(),
            mdns_hostname: mdns_hostname.to_string(),
            state_dir: dir.join("companion_state"),
            ui_dirty: Some(dirty.clone()),
        };
        let handle = start_companion_server(rt.clone(), cfg).await.unwrap();
        (rt, handle, dirty)
    }

    fn bearer_header(token: &str) -> String {
        ["Bearer", token].join(" ")
    }

    fn read_outbound_token(runtime_dir: &Path, peer_unit_id: &str) -> String {
        let raw = std::fs::read_to_string(runtime_dir.join("linked-units.json")).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        v["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["unit_id"].as_str() == Some(peer_unit_id))
            .and_then(|p| p["outbound_token"].as_str())
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn two_unit_family_home_link_syncs_birthdays_photos_notes_and_enforces_isolation() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let (rt_a, handle_a, _dirty_a) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, handle_b, _dirty_b) =
            spawn_link_test_server(dir_b.path(), "Parents House", "parents").await;

        let base_a = format!("http://{}", handle_a.local_addr());
        let base_b = format!("http://{}", handle_b.local_addr());
        let client = reqwest::Client::new();

        // Check /api/info exposes unit_id and new family/linked_units capabilities.
        let info_a: Value = client
            .get(format!("{base_a}/api/info"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(info_a["unit_id"], rt_a.ctx.family_link.unit_id());
        assert_eq!(info_a["capabilities"]["family"], true);
        assert_eq!(info_a["capabilities"]["linked_units"], true);

        let tok_a = pair_via_qr(&handle_a, &client).await;
        let tok_b = pair_via_qr(&handle_b, &client).await;
        let auth_a = bearer_header(&tok_a);
        let auth_b = bearer_header(&tok_b);

        // 1. Unit A creates single-use family_home invite.
        let inv_resp: Value = client
            .post(format!("{base_a}/api/link/invite"))
            .header("Authorization", &auth_a)
            .json(&json!({ "scope": "family_home" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let invite_code = inv_resp["code"].as_str().unwrap().to_string();
        assert_eq!(inv_resp["scope"], "family_home");
        assert!(inv_resp["invite_url"].as_str().unwrap().contains("?link="));

        // 2. Unit B joins Unit A via POST /api/link/join.
        let join_resp = client
            .post(format!("{base_b}/api/link/join"))
            .header("Authorization", &auth_b)
            .json(&json!({
                "peer_url": base_a,
                "invite_code": invite_code,
                "peer_name": "Kitchen",
                "scope": "family_home",
                "self_url": base_b,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(join_resp.status().as_u16(), 200);
        let join_json: Value = join_resp.json().await.unwrap();
        assert_eq!(join_json["ok"], true);
        assert_eq!(join_json["peer"]["scope"], "family_home");
        assert_eq!(join_json["peer"]["capabilities"]["sync_focus"], false);
        let peer_a_on_b_id = join_json["peer"]["id"].as_str().unwrap().to_string();

        // Single-use invite replay MUST fail with 401.
        let replay = client
            .post(format!("{base_a}/api/link/accept"))
            .json(&json!({
                "code": invite_code,
                "peer_unit_id": "replay-unit",
                "peer_name": "Replay"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status().as_u16(), 401);

        // 3. Strict peer token isolation: Unit B's peer token for Unit A MUST be rejected (401)
        // on all paired-phone admin routes, and MUST get 403 on POST /api/link/focus.
        let peer_tok_b_to_a =
            read_outbound_token(&dir_b.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        let peer_auth = bearer_header(&peer_tok_b_to_a);

        for path in [
            "/api/state",
            "/api/backup/status",
            "/api/auth/status",
            "/api/family/events",
            "/api/link/peers",
        ] {
            let r = client
                .get(format!("{base_a}{path}"))
                .header("Authorization", &peer_auth)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401, "peer token must get 401 on GET {path}");
        }
        for (path, body) in [
            ("/api/tool", json!({ "tool": "settings.get", "args": {} })),
            ("/api/events/sync", json!({ "events": [] })),
            ("/api/link/invite", json!({ "scope": "same_home" })),
        ] {
            let r = client
                .post(format!("{base_a}{path}"))
                .header("Authorization", &peer_auth)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401, "peer token must get 401 on POST {path}");
        }

        assert_eq!(client.post(format!("{base_a}/api/link/wake-bid"))
            .header("Authorization", &peer_auth).json(&json!({})).send().await.unwrap().status(), 403);

        // FamilyHome peer MUST receive 403 Forbidden on POST /api/link/focus.
        let focus_forbidden = client
            .post(format!("{base_a}/api/link/focus"))
            .header("Authorization", &peer_auth)
            .json(&json!({ "mode": "sleep" }))
            .send()
            .await
            .unwrap();
        assert_eq!(focus_forbidden.status().as_u16(), 403);

        // Paired admin also cannot enable sync_focus on a family_home peer (403).
        let peers_a: Value = client
            .get(format!("{base_a}/api/link/peers"))
            .header("Authorization", &auth_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let peer_b_on_a_id = peers_a["peers"][0]["id"].as_str().unwrap().to_string();
        let upd_forbidden = client
            .post(format!("{base_a}/api/link/update"))
            .header("Authorization", &auth_a)
            .json(&json!({ "peer_id": peer_b_on_a_id, "sync_focus": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(upd_forbidden.status().as_u16(), 403);

        // 4. Add shared birthday & upload EXIF-bearing photo on Unit A, opt in shared album.
        let today = Local::now().date_naive();
        let ev_resp = client
            .post(format!("{base_a}/api/family/events"))
            .header("Authorization", &auth_a)
            .json(&json!({
                "title": "Alex's Birthday",
                "kind": "birthday",
                "month": today.month(),
                "day": today.day(),
                "year": 1990,
                "recurring_yearly": true,
                "person": "Alex",
                "share_with_linked": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ev_resp.status().as_u16(), 200);

        let up_resp: Value = client
            .post(format!("{base_a}/api/photos/upload"))
            .header("Authorization", &auth_a)
            .header("X-Quack-Album", "family-trip")
            .header("X-Quack-Album-Label", "Family Trip")
            .header("X-Quack-Asset-Id", "trip-1")
            .header("X-Quack-Caption", "Beach sunset")
            .body(make_fake_exif_jpeg_bytes())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sha = up_resp["sha256"].as_str().unwrap().to_string();

        // Unshared album MUST return 403 on /api/link/photo.
        let unshared_photo = client
            .get(format!("{base_a}/api/link/photo?album=family-trip&sha256={sha}"))
            .header("Authorization", &peer_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(unshared_photo.status().as_u16(), 403);

        // Opt-in shared album -> /api/link/photo returns 200 image/jpeg with EXIF stripped.
        let share_resp = client
            .post(format!("{base_a}/api/link/shared-albums"))
            .header("Authorization", &auth_a)
            .json(&json!({ "albums": ["family-trip"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(share_resp.status().as_u16(), 200);

        let shared_photo = client
            .get(format!("{base_a}/api/link/photo?album=family-trip&sha256={sha}"))
            .header("Authorization", &peer_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(shared_photo.status().as_u16(), 200);
        let photo_bytes = shared_photo.bytes().await.unwrap();
        assert!(!photo_bytes.windows(4).any(|w| w == b"Exif"));
        assert!(!photo_bytes.windows(7).any(|w| w == b"FAKEGPS"));

        // 5. Unit B syncs from Unit A -> sees shared birthday and EXIF-stripped photo in ScreensaverService.
        let sync_resp: Value = client
            .post(format!("{base_b}/api/link/sync"))
            .header("Authorization", &auth_b)
            .json(&json!({ "peer_id": peer_a_on_b_id }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sync_resp["ok"], true);
        assert_eq!(sync_resp["reports"][0]["events_synced"], 1);
        assert_eq!(sync_resp["reports"][0]["photos_downloaded"], 1);

        let events_b: Value = client
            .get(format!("{base_b}/api/family/events"))
            .header("Authorization", &auth_b)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            events_b["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["title"] == "Alex's Birthday")
        );

        let state_b: Value = client
            .get(format!("{base_b}/api/state"))
            .header("Authorization", &auth_b)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            state_b["family"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["title"] == "Alex's Birthday")
        );

        let linked_album_id = format!("linked_{peer_a_on_b_id}");
        let albums_b = rt_b.ctx.screensaver.list_albums().unwrap();
        assert!(
            albums_b
                .iter()
                .any(|a| a.id == linked_album_id && a.photo_count == 1)
        );

        // 6. Send & dismiss calm note from Unit B to Unit A.
        let send_note = client
            .post(format!("{base_b}/api/family/notes/send"))
            .header("Authorization", &auth_b)
            .json(&json!({
                "peer_id": peer_a_on_b_id,
                "text": "Happy Birthday!",
                "from_name": "Parents",
                "ttl_hours": 12
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(send_note.status().as_u16(), 200);
        let note_json: Value = send_note.json().await.unwrap();
        let note_id = note_json["note"]["id"].as_str().unwrap().to_string();

        let notes_a: Value = client
            .get(format!("{base_a}/api/family/notes"))
            .header("Authorization", &auth_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            notes_a["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["id"] == note_id && n["text"] == "Happy Birthday!")
        );

        let dismiss = client
            .post(format!("{base_a}/api/family/notes/dismiss"))
            .header("Authorization", &auth_a)
            .json(&json!({ "id": note_id }))
            .send()
            .await
            .unwrap();
        assert_eq!(dismiss.status().as_u16(), 200);

        let notes_a_after: Value = client
            .get(format!("{base_a}/api/family/notes"))
            .header("Authorization", &auth_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(notes_a_after["notes"].as_array().unwrap().is_empty());

        // 7. Bulk companion EventKit sync via POST /api/events/sync.
        let ek_sync: Value = client
            .post(format!("{base_a}/api/events/sync"))
            .header("Authorization", &auth_a)
            .json(&json!({
                "source_label": "iPhone Birthdays",
                "events": [{
                    "external_id": "ek-sam-1",
                    "title": "Sam's Birthday",
                    "kind": "birthday",
                    "month": 7,
                    "day": 4,
                    "year": 1995,
                    "recurring_yearly": true,
                    "person": "Sam",
                    "share_with_linked": false
                }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ek_sync["ok"], true);
        assert_eq!(ek_sync["synced_count"], 1);

        // 8. Unlink on Unit B purges synced events and linked photos; unlink on Unit A revokes token.
        let unlink_b = client
            .delete(format!("{base_b}/api/link/peer?id={peer_a_on_b_id}"))
            .header("Authorization", &auth_b)
            .send()
            .await
            .unwrap();
        assert_eq!(unlink_b.status().as_u16(), 200);

        let events_b_after: Value = client
            .get(format!("{base_b}/api/family/events"))
            .header("Authorization", &auth_b)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(events_b_after["events"].as_array().unwrap().is_empty());
        assert!(
            !rt_b
                .ctx
                .screensaver
                .list_albums()
                .unwrap()
                .iter()
                .any(|a| a.id == linked_album_id)
        );

        let unlink_a = client
            .delete(format!("{base_a}/api/link/peer?id={peer_b_on_a_id}"))
            .header("Authorization", &auth_a)
            .send()
            .await
            .unwrap();
        assert_eq!(unlink_a.status().as_u16(), 200);

        let feed_revoked = client
            .get(format!("{base_a}/api/link/feed"))
            .header("Authorization", &peer_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(feed_revoked.status().as_u16(), 401);

        handle_a.shutdown();
        handle_b.shutdown();
    }

    #[tokio::test]
    async fn same_home_link_syncs_focus_mode() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let (rt_a, handle_a, _dirty_a) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, handle_b, _dirty_b) = spawn_link_test_server(dir_b.path(), "Bedroom", "bedroom").await;

        let base_a = format!("http://{}", handle_a.local_addr());
        let base_b = format!("http://{}", handle_b.local_addr());
        let client = reqwest::Client::new();

        let tok_a = pair_via_qr(&handle_a, &client).await;
        let tok_b = pair_via_qr(&handle_b, &client).await;
        let auth_a = bearer_header(&tok_a);
        let auth_b = bearer_header(&tok_b);

        let inv: Value = client
            .post(format!("{base_a}/api/link/invite"))
            .header("Authorization", &auth_a)
            .json(&json!({ "scope": "same_home" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inv["scope"], "same_home");
        let code = inv["code"].as_str().unwrap();

        let joined: Value = client
            .post(format!("{base_b}/api/link/join"))
            .header("Authorization", &auth_b)
            .json(&json!({
                "peer_url": base_a,
                "invite_code": code,
                "scope": "same_home",
                "self_url": base_b,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(joined["ok"], true);
        assert_eq!(joined["peer"]["scope"], "same_home");
        assert_eq!(joined["peer"]["capabilities"]["sync_focus"], true);

        let peer_tok =
            read_outbound_token(&dir_b.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        let peer_auth = bearer_header(&peer_tok);

        let url = format!("{base_a}/api/link/wake-bid");
        let kitchen = PeerWakeBid::new(rt_a.ctx.family_link.unit_id(), 0.9, 0.8, -15.0, 30.0);
        let bedroom = PeerWakeBid::new(rt_b.ctx.family_link.unit_id(), 0.8, 0.2, -45.0, 8.0);
        assert_eq!(client.post(&url).json(&bedroom).send().await.unwrap().status(), 401);
        assert_eq!(client.post(&url).bearer_auth(&tok_a).json(&bedroom).send().await.unwrap().status(), 401);
        assert_eq!(client.post(&url).bearer_auth(&peer_tok).json(&kitchen).send().await.unwrap().status(), 403);
        let mut stale = bedroom.clone();
        stale.detected_at_unix_ms = 0;
        assert_eq!(client.post(&url).bearer_auth(&peer_tok).json(&stale).send().await.unwrap().status(), 400);
        assert!(rt_a.ctx.wake_arbitration.register_local_bid(&kitchen));
        assert!(!rt_b.ctx.family_link.arbitrate_wake_with_peers(&rt_b.ctx.wake_arbitration, &bedroom).await);
        assert!(rt_b.ctx.wake_arbitration.try_begin_local().is_none());
        assert!(rt_a.ctx.wake_arbitration.try_begin_local().is_some());

        // SameHome peer CAN update Focus via POST /api/link/focus.
        let focus_resp = client
            .post(format!("{base_a}/api/link/focus"))
            .header("Authorization", &peer_auth)
            .json(&json!({ "mode": "do_not_disturb" }))
            .send()
            .await
            .unwrap();
        assert_eq!(focus_resp.status().as_u16(), 200);
        let focus_json: Value = focus_resp.json().await.unwrap();
        assert_eq!(focus_json["mode"], "do_not_disturb");
        assert_eq!(rt_a.ctx.settings.get().focus_mode, FocusMode::DoNotDisturb);

        // Syncing Unit B pulls peer_focus and applies it cleanly on Unit B.
        let sync_b = client
            .post(format!("{base_b}/api/link/sync"))
            .header("Authorization", &auth_b)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(sync_b.status().as_u16(), 200);
        assert_eq!(rt_b.ctx.settings.get().focus_mode, FocusMode::DoNotDisturb);

        // Rate limit check on POST /api/link/accept: 5 invalid attempts -> 6th returns 429.
        for _ in 0..5 {
            let r = client
                .post(format!("{base_a}/api/link/accept"))
                .json(&json!({
                    "code": "wrong-invite-code",
                    "peer_unit_id": "unit-bad",
                    "peer_name": "Bad"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 401);
        }
        let limited = client
            .post(format!("{base_a}/api/link/accept"))
            .json(&json!({
                "code": "wrong-invite-code",
                "peer_unit_id": "unit-bad",
                "peer_name": "Bad"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(limited.status().as_u16(), 429);

        handle_a.shutdown();
        handle_b.shutdown();
    }

    #[tokio::test]
    async fn serves_brand_favicon_and_pwa_icons() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let cases = [
            ("/icon.svg", "image/svg+xml", b"<svg".as_slice()),
            ("/favicon.ico", "image/x-icon", &[0x00, 0x00, 0x01, 0x00]),
            (
                "/apple-touch-icon.png",
                "image/png",
                &[0x89, b'P', b'N', b'G'],
            ),
            ("/icon-192.png", "image/png", &[0x89, b'P', b'N', b'G']),
            ("/icon-512.png", "image/png", &[0x89, b'P', b'N', b'G']),
            ("/manifest.json", "application/manifest+json", b"{".as_slice()),
        ];

        for (path, expected_ct, magic) in cases {
            let r = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(r.status().as_u16(), 200, "{path} must return 200");
            let ct = r
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                ct.starts_with(expected_ct),
                "{path} content-type `{ct}` should start with `{expected_ct}`"
            );
            let bytes = r.bytes().await.unwrap();
            assert!(
                bytes.starts_with(magic),
                "{path} payload missing expected magic prefix"
            );
        }

        handle.shutdown();
    }

    #[tokio::test]
    async fn revoking_paired_device_invalidates_grants_and_erases_voice_memory() {
        use crate::notebook::{Notebook, NotebookScope, NotebookTurn};
        let dir = tempdir().unwrap();
        let (runtime, handle, _dirty) = spawn_test_server(dir.path()).await;
        let fake_helper = dir.path().join("quack-speaker-test");
        std::fs::write(&fake_helper, b"").unwrap();
        runtime.ctx.voice_memory.set_test_helper(fake_helper);
        assert!(runtime.ctx.voice_memory.available());
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let token_a = pair_via_qr(&handle, &client).await;
        let token_b = pair_via_qr(&handle, &client).await;
        let devices = handle.state.paired_device_summaries();
        let device_a_id = devices[0].id.clone();
        let owner_a = handle.state.authenticate_token(&token_a).unwrap().voice_owner;
        let owner_b = handle.state.authenticate_token(&token_b).unwrap().voice_owner;
        // M3: voice owner principal is bound to the non-public session token hash,
        // never derivable from the public device ID listed in /api/pair/devices.
        assert_ne!(owner_a, sha256_hex(device_a_id.as_bytes()));
        assert_ne!(owner_a, owner_b);

        // Seed established speaker profiles + personal notes for BOTH devices on disk
        // before enabling personal voice learning so VoiceMemory loads both.
        let runtime_dir = dir.path().join("runtime");
        let profiles_path = runtime_dir.join(crate::speaker_profiles::SPEAKER_PROFILES_FILE);
        let notebook_path = runtime_dir.join(crate::voice_memory::NOTEBOOK_FILE);
        let make_emb = |axis: usize, delta: f32| {
            let mut vals = vec![0.0_f32; crate::speaker_profiles::EMBEDDING_DIMENSIONS];
            vals[axis] = 1.0;
            vals[0] = delta;
            crate::speaker_profiles::SpeakerEmbedding::new(&vals).unwrap()
        };
        let (profile_a, profile_b) = {
            let mut profiles = crate::speaker_profiles::SpeakerProfiles::open(&profiles_path).unwrap();
            let now = std::time::Instant::now();
            profiles.observe(1, Some(&make_emb(1, 0.0)), now, Some(&owner_a)).unwrap();
            profiles.observe(2, Some(&make_emb(1, 0.01)), now, None).unwrap();
            profiles.observe(3, Some(&make_emb(1, -0.01)), now, None).unwrap();
            let pa = profiles.identify(&make_emb(1, 0.0)).unwrap();
            profiles.observe(4, Some(&make_emb(2, 0.0)), now, Some(&owner_b)).unwrap();
            profiles.observe(5, Some(&make_emb(2, 0.01)), now, None).unwrap();
            profiles.observe(6, Some(&make_emb(2, -0.01)), now, None).unwrap();
            let pb = profiles.identify(&make_emb(2, 0.0)).unwrap();
            (pa, pb)
        };
        {
            let nb = Notebook::open(&notebook_path).unwrap();
            nb.record_turn(
                NotebookScope::Personal(profile_a.as_str()),
                NotebookTurn {
                    text: "Device A secret note".into(),
                    source: "turn-a".into(),
                    unix_time: 10,
                },
            )
            .unwrap();
            nb.record_turn(
                NotebookScope::Personal(profile_b.as_str()),
                NotebookTurn {
                    text: "Device B secret note".into(),
                    source: "turn-b".into(),
                    unix_time: 11,
                },
            )
            .unwrap();
        }

        // Enable personal voice learning, arm consent, and offer a pending private grant on device A.
        let enable = client
            .post(format!("{base}/api/voice-memory"))
            .bearer_auth(&token_a)
            .json(&json!({ "action": "enable" }))
            .send()
            .await
            .unwrap();
        assert_eq!(enable.status().as_u16(), 200);
        let arm = client
            .post(format!("{base}/api/voice-memory"))
            .bearer_auth(&token_a)
            .json(&json!({ "action": "arm" }))
            .send()
            .await
            .unwrap();
        assert_eq!(arm.status().as_u16(), 200);
        assert_eq!(arm.json::<Value>().await.unwrap()["consent"], "armed");
        let pending_req = runtime.ctx.voice_memory.fixture_private_request(&owner_a);
        assert_eq!(
            runtime.ctx.voice_memory.private_request(&owner_a).as_deref(),
            Some(pending_req.as_str())
        );

        // While device A holds enrollment consent, device B cannot arm (409).
        let blocked = client
            .post(format!("{base}/api/voice-memory"))
            .bearer_auth(&token_b)
            .json(&json!({ "action": "arm" }))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status().as_u16(), 409);

        // Device A is Owner (first paired); Device B is Member (second paired).
        assert_eq!(devices[0].role, DeviceRole::Owner);
        assert_eq!(devices[1].role, DeviceRole::Member);
        let device_b_id = devices[1].id.clone();

        // Member B cannot revoke Owner A until promoted to Owner.
        let denied_revoke = client
            .delete(format!("{base}/api/pair/devices?id={device_a_id}"))
            .bearer_auth(&token_b)
            .send()
            .await
            .unwrap();
        assert_eq!(denied_revoke.status().as_u16(), 403);

        // Owner A promotes Device B to Owner, then Device B revokes Device A via HTTP DELETE.
        let promote = client
            .post(format!("{base}/api/pair/devices/role"))
            .bearer_auth(&token_a)
            .json(&json!({ "id": device_b_id, "role": "owner" }))
            .send()
            .await
            .unwrap();
        assert_eq!(promote.status().as_u16(), 200);

        let revoke = client
            .delete(format!("{base}/api/pair/devices?id={device_a_id}"))
            .bearer_auth(&token_b)
            .send()
            .await
            .unwrap();
        assert_eq!(revoke.status().as_u16(), 200);

        // Device A's pending private grant, enrollment consent, speaker profile,
        // and personal notebook must all be immediately revoked/erased, while device B stays intact.
        assert!(runtime.ctx.voice_memory.private_request(&owner_a).is_none());
        assert!(
            runtime
                .ctx
                .voice_memory
                .private_decision(&owner_a, &pending_req, true)
                .is_err()
        );
        let arm_b = client
            .post(format!("{base}/api/voice-memory"))
            .bearer_auth(&token_b)
            .json(&json!({ "action": "arm" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            arm_b.status().as_u16(),
            200,
            "revoking device A must immediately clear its active consent/grants"
        );
        let reloaded_profiles =
            crate::speaker_profiles::SpeakerProfiles::open(&profiles_path).unwrap();
        assert!(reloaded_profiles.owned_profiles(&owner_a).is_empty());
        assert_eq!(reloaded_profiles.owned_profiles(&owner_b), vec![profile_b.clone()]);
        let reloaded_nb = Notebook::open(&notebook_path).unwrap();
        let a_found = reloaded_nb
            .lookup(NotebookScope::Personal(profile_a.as_str()), &[], true)
            .unwrap();
        assert!(a_found.turns.is_empty() && a_found.entries.is_empty());
        let b_found = reloaded_nb
            .lookup(NotebookScope::Personal(profile_b.as_str()), &[], true)
            .unwrap();
        assert_eq!(b_found.turns.len(), 1);
        assert_eq!(b_found.turns[0].text, "Device B secret note");

        handle.shutdown();
    }

    #[test]
    fn host_header_accepts_lan_ipv4_ipv6_local_localhost_and_ts_net() {
        let mdns = mdns_fqdn("quack");
        assert!(is_allowed_host_header("192.0.2.42:8080", &mdns));
        assert!(is_allowed_host_header("192.0.2.42", &mdns));
        assert!(is_allowed_host_header("[::1]:8080", &mdns));
        assert!(is_allowed_host_header("[fe80::1]:8080", &mdns));
        assert!(is_allowed_host_header(&format!("{mdns}:8080"), &mdns));
        assert!(is_allowed_host_header("localhost:8080", &mdns));
        assert!(is_allowed_host_header("127.0.0.1:8080", &mdns));
        assert!(is_allowed_host_header("quack.tail1234.ts.net", &mdns));
        assert!(!is_allowed_host_header("evil.example:8080", &mdns));
        assert!(!is_allowed_host_header("", &mdns));
    }

    #[tokio::test]
    async fn companion_albums_full_lifecycle_utf8_uploads_errors_and_401() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let token = pair_via_qr(&handle, &client).await;

        // 1. Add iCloud shared album by full URL (with optional empty label -> clean default).
        let add_url = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&token)
            .json(&json!({
                "tool": "screensaver.add_album",
                "args": {
                    "label": "",
                    "url_or_token": "https://www.icloud.com/sharedalbum/#B0N59UlCqEPDuj"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_url.status().as_u16(), 200);
        let add_url_body: Value = add_url.json().await.unwrap();
        let url_album_id = add_url_body["result"]["album"]["id"]
            .as_str()
            .expect("url album id")
            .to_string();
        assert_eq!(
            add_url_body["result"]["album"]["label"].as_str(),
            Some("iCloud Shared Album")
        );

        // 2. Add iCloud shared album by bare token with explicit label.
        let add_tok = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&token)
            .json(&json!({
                "tool": "screensaver.add_album",
                "args": {
                    "label": "Summer Bare Token",
                    "url_or_token": "B1N59UlCqEPXyz"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_tok.status().as_u16(), 200);
        let add_tok_body: Value = add_tok.json().await.unwrap();
        let tok_album_id = add_tok_body["result"]["album"]["id"]
            .as_str()
            .expect("token album id")
            .to_string();
        assert_eq!(
            add_tok_body["result"]["album"]["label"].as_str(),
            Some("Summer Bare Token")
        );

        // 3. Upload UTF-8 phone album (Hebrew + Russian + emoji) via X-Quack-Album-Label-Utf8.
        let utf8_label = "חופשה משפחתית · Отпуск 🌴";
        let encoded_label = "%D7%97%D7%95%D7%A4%D7%A9%D7%94%20%D7%9E%D7%A9%D7%A4%D7%97%D7%AA%D7%99%D7%AA%20%C2%B7%20%D0%9E%D1%82%D0%BF%D1%83%D1%81%D0%BA%20%F0%9F%8C%B4";
        let png = make_png_bytes(64, 48);
        let up = client
            .post(format!("{base}/api/photos/upload"))
            .bearer_auth(&token)
            .header("Content-Type", "image/png")
            .header("X-Quack-Album", "utf8-family")
            .header("X-Quack-Album-Label-Utf8", encoded_label)
            .header("X-Quack-Asset-Id", "utf8-asset-1")
            .body(png.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(up.status().as_u16(), 200);
        let up_body: Value = up.json().await.unwrap();
        assert_eq!(up_body["album_id"], "companion_utf8-family");
        assert_eq!(up_body["album_label"], utf8_label);
        let thumb_file = up_body["filename"].as_str().expect("uploaded filename");

        // 4. Thumbnail endpoint serves the uploaded JPEG and blocks traversal.
        let thumb = client
            .get(format!(
                "{base}/api/photos/thumb?album=utf8-family&file={thumb_file}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(thumb.status().as_u16(), 200);
        assert_eq!(
            thumb.headers().get("content-type").and_then(|v| v.to_str().ok()),
            Some("image/jpeg")
        );
        let thumb_bytes = thumb.bytes().await.unwrap();
        assert!(thumb_bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

        let bad_thumb = client
            .get(format!(
                "{base}/api/photos/thumb?album=utf8-family&file=../../etc/passwd"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_thumb.status().as_u16(), 400);

        // 5. Sync companion album via screensaver.sync_now and toggle via screensaver.set_albums.
        let sync_res = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&token)
            .json(&json!({
                "tool": "screensaver.sync_now",
                "args": { "album_id": "companion_utf8-family" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(sync_res.status().as_u16(), 200);
        let sync_body: Value = sync_res.json().await.unwrap();
        assert_eq!(sync_body["result"]["synced"][0]["photo_count"], 1);

        let set_albs = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&token)
            .json(&json!({
                "tool": "screensaver.set_albums",
                "args": { "album_ids": ["companion_utf8-family"] }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(set_albs.status().as_u16(), 200);
        let set_body: Value = set_albs.json().await.unwrap();
        assert_eq!(
            set_body["result"]["selected_albums"],
            json!(["companion_utf8-family"])
        );

        // 6. Remove albums (both shared link and companion phone album) and verify cleanup.
        for album_id in [&url_album_id, &tok_album_id, &"companion_utf8-family".to_string()] {
            let rm = client
                .post(format!("{base}/api/tool"))
                .bearer_auth(&token)
                .json(&json!({
                    "tool": "screensaver.remove_album",
                    "args": { "album_id": album_id }
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(rm.status().as_u16(), 200);
            let rm_body: Value = rm.json().await.unwrap();
            assert_eq!(rm_body["result"]["removed"], true);
        }
        let thumb_after_rm = client
            .get(format!(
                "{base}/api/photos/thumb?album=utf8-family&file={thumb_file}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(thumb_after_rm.status().as_u16(), 404);

        // 7. Invalid image and oversized (>10 MiB) uploads return structured JSON errors.
        let invalid_img = client
            .post(format!("{base}/api/photos/upload"))
            .bearer_auth(&token)
            .header("Content-Type", "image/jpeg")
            .header("X-Quack-Album", "bad-test")
            .body(b"not-a-real-image".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_img.status().as_u16(), 400);
        let invalid_json: Value = invalid_img.json().await.unwrap();
        assert!(invalid_json["error"].as_str().is_some_and(|s| !s.is_empty()));

        let oversized = client
            .post(format!("{base}/api/photos/upload"))
            .bearer_auth(&token)
            .header("Content-Type", "image/jpeg")
            .header("X-Quack-Album", "oversize-test")
            .body(vec![0u8; MAX_UPLOAD_BODY + 64])
            .send()
            .await
            .unwrap();
        assert_eq!(oversized.status().as_u16(), 413);
        let oversize_json: Value = oversized.json().await.unwrap();
        assert!(oversize_json["error"].as_str().is_some_and(|s| !s.is_empty()));

        // 8. Expired/revoked session token returns 401 across endpoints.
        handle.revoke_all_devices().unwrap();
        let unauth_state = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_state.status().as_u16(), 401);
        let unauth_tool = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&token)
            .json(&json!({ "tool": "screensaver.status", "args": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_tool.status().as_u16(), 401);

        handle.shutdown();
    }

    #[test]
    fn resolve_provider_api_key_prefers_saved_ai_auth_and_trims() {
        let dir = tempdir().unwrap();
        let saved_key = ["companion", "gemini", "key", "4242"].join("-");
        let mut auth = PersistedAiAuth::default();
        auth.providers.insert(
            "gemini".to_string(),
            StoredAuthCredential {
                credential: format!("  {saved_key}  "),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: 1_700_000_000,
                ..Default::default()
            },
        );
        let auth_path = dir.path().join("ai-auth.json");
        save_ai_auth(&auth_path, &auth).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let resolved = resolve_provider_api_key(
            dir.path(),
            "gemini",
            "QUACK_TEST_UNSET_PROVIDER_KEY_SAVED",
        );
        assert_eq!(resolved.as_deref(), Some(saved_key.as_str()));
    }

    #[test]
    fn resolve_provider_api_key_falls_back_to_env_when_not_saved() {
        let dir = tempdir().unwrap();
        let env_key = ["env", "gemini", "fallback", "7777"].join("-");
        let env_var = "QUACK_TEST_RESOLVE_PROVIDER_API_KEY_FALLBACK";
        // SAFETY: dedicated test-only environment variable name not shared with other tests.
        unsafe {
            std::env::set_var(env_var, format!("  {env_key}  "));
        }
        let resolved = resolve_provider_api_key(dir.path(), "gemini", env_var);
        // SAFETY: restore dedicated test-only environment variable.
        unsafe {
            std::env::remove_var(env_var);
        }
        assert_eq!(resolved.as_deref(), Some(env_key.as_str()));
    }

    #[test]
    fn resolve_provider_api_key_saved_overrides_env() {
        let dir = tempdir().unwrap();
        let saved_key = ["saved", "override", "key", "1111"].join("-");
        let env_key = ["env", "shadowed", "key", "2222"].join("-");
        let mut auth = PersistedAiAuth::default();
        auth.providers.insert(
            "gemini".to_string(),
            StoredAuthCredential {
                credential: saved_key.clone(),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: 1_700_000_001,
                ..Default::default()
            },
        );
        save_ai_auth(&dir.path().join("ai-auth.json"), &auth).unwrap();

        let resolved = resolve_provider_api_key_with_env(
            dir.path(),
            "gemini",
            "GEMINI_API_KEY",
            |_| Some(env_key.clone()),
        );
        assert_eq!(resolved.as_deref(), Some(saved_key.as_str()));
    }

    #[test]
    fn resolve_provider_api_key_returns_none_when_missing_empty_or_control_chars() {
        let dir = tempdir().unwrap();
        assert_eq!(
            resolve_provider_api_key(
                dir.path(),
                "gemini",
                "QUACK_TEST_UNSET_PROVIDER_KEY_MISSING",
            ),
            None
        );

        // Whitespace-only or control-char saved credentials are ignored (falling back to env).
        let mut auth = PersistedAiAuth::default();
        auth.providers.insert(
            "gemini".to_string(),
            StoredAuthCredential {
                credential: "   ".to_string(),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: 1_700_000_002,
                ..Default::default()
            },
        );
        auth.providers.insert(
            "openai".to_string(),
            StoredAuthCredential {
                credential: "bad\ncred".to_string(),
                refresh_token: None,
                source: "saved".to_string(),
                updated_at: 1_700_000_002,
                ..Default::default()
            },
        );
        save_ai_auth(&dir.path().join("ai-auth.json"), &auth).unwrap();

        assert_eq!(
            resolve_provider_api_key_with_env(dir.path(), "gemini", "GEMINI_API_KEY", |_| {
                Some("   ".to_string())
            }),
            None
        );
        assert_eq!(
            resolve_provider_api_key_with_env(dir.path(), "openai", "OPENAI_API_KEY", |_| {
                Some("bad\r\nenv".to_string())
            }),
            None
        );
        let fallback_key = ["clean", "env", "key", "3333"].join("-");
        assert_eq!(
            resolve_provider_api_key_with_env(dir.path(), "gemini", "GEMINI_API_KEY", |_| {
                Some(fallback_key.clone())
            }),
            Some(fallback_key)
        );
    }

    #[tokio::test]
    async fn bearer_token_utf8_and_duplicate_header_rejected_without_panic() {
        let headers_utf8 = vec![("authorization".to_string(), "aaaaaaé".to_string())];
        assert_eq!(extract_bearer_token(&headers_utf8), None);

        let headers_dup = vec![
            ("authorization".to_string(), "Bearer tok1".to_string()),
            ("authorization".to_string(), "Bearer tok2".to_string()),
        ];
        assert_eq!(extract_bearer_token(&headers_dup), None);

        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let addr = handle.local_addr();

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let raw_req = format!(
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: aaaaaaé\r\nConnection: close\r\n\r\n",
            addr.port()
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp))
            .await
            .expect("HTTP response should arrive quickly")
            .unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "expected 401 Unauthorized, got: {resp_str}"
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn unauthenticated_backup_restore_rejects_before_reading_body() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let addr = handle.local_addr();

        let mut stream = TcpStream::connect(addr).await.unwrap();
        // Declare a 64 MiB Content-Length with ZERO body bytes sent and no auth token.
        let raw_req = format!(
            "POST /api/backup/restore HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 67108864\r\n\r\n",
            addr.port()
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();

        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp))
            .await
            .expect("unauthenticated backup restore must fail immediately without waiting for body")
            .unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "expected immediate 401 Unauthorized, got: {resp_str}"
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn malicious_photo_manifest_filename_cannot_delete_outside_album_dir() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = bearer_header(&tok);

        let photos_root = dir.path().join("companion_state/companion-photos");
        let album_dir = photos_root.join("family");
        std::fs::create_dir_all(&album_dir).unwrap();
        let sentinel = dir.path().join("companion_state/sentinel.txt");
        std::fs::write(&sentinel, b"do-not-delete").unwrap();

        let malicious_manifest = json!({
            "album_id": "companion_family",
            "slug": "family",
            "assets": [{
                "asset_id": "evil-asset",
                "filename": "../../sentinel.txt",
                "sha256": "a".repeat(64),
                "uploaded_at": 1_700_000_000u64,
            }]
        });
        std::fs::write(
            album_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&malicious_manifest).unwrap(),
        )
        .unwrap();

        let del_resp = client
            .delete(format!("{base}/api/photos/upload?album=family&asset_id=evil-asset"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status().as_u16(), 200);
        assert!(
            sentinel.exists(),
            "sentinel.txt outside album_dir must NOT be deleted by malicious manifest entry"
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn member_device_is_blocked_from_owner_routes_and_can_only_self_unpair() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let owner_tok = pair_via_qr(&handle, &client).await;
        let member_tok = pair_via_qr(&handle, &client).await;
        let devices = handle.state.paired_device_summaries();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].role, DeviceRole::Owner);
        assert_eq!(devices[1].role, DeviceRole::Member);
        let owner_id = devices[0].id.clone();
        let member_id = devices[1].id.clone();

        // /api/state exposes current_device.role for both devices.
        let owner_state: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(owner_state["current_device"]["role"], "owner");
        assert_eq!(owner_state["current_device"]["id"], owner_id);

        let member_state: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(member_state["current_device"]["role"], "member");
        assert_eq!(member_state["current_device"]["id"], member_id);

        // Mint a scoped pull token as Owner to prove pull-token auth still works on /api/backup/latest.
        let pull_resp: Value = client
            .post(format!("{base}/api/backup/pull-token"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pull_tok = pull_resp["pull_token"].as_str().unwrap().to_string();

        // Member MUST receive 403 Forbidden on every Owner-only route.
        for (method, path, body) in [
            ("GET", "/api/backup/status", None),
            ("GET", "/api/backup/latest", None),
            ("POST", "/api/backup/recovery-key", Some(json!({}))),
            ("POST", "/api/backup/pull-token", Some(json!({}))),
            ("GET", "/api/auth/status", None),
            ("POST", "/api/auth/provider", Some(json!({ "provider": "openai", "api_key": "x" }))),
            ("GET", "/api/ha/status", None),
            ("POST", "/api/ha/oauth/start", Some(json!({ "hass_url": "https://ha.example" }))),
            ("POST", "/api/ha/connect", Some(json!({ "hass_url": "https://ha.example", "token": "x" }))),
            ("POST", "/api/ha/disconnect", Some(json!({}))),
            ("POST", "/api/link/invite", Some(json!({ "scope": "extended_family" }))),
            ("POST", "/api/link/join", Some(json!({ "invite": "invalid" }))),
            ("DELETE", "/api/link/peer?id=nope", None),
            ("POST", "/api/pair/devices/role", Some(json!({ "id": member_id, "role": "owner" }))),
            ("POST", "/api/tool", Some(json!({ "tool": "link.create_invite", "args": {} }))),
            ("POST", "/api/voice-memory", Some(json!({ "action": "erase" }))),
        ] {
            let url = format!("{base}{path}");
            let mut req = match method {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                "DELETE" => client.delete(&url),
                _ => unreachable!(),
            }
            .bearer_auth(&member_tok);
            if let Some(b) = body {
                req = req.json(&b);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(
                resp.status().as_u16(),
                403,
                "Member must be rejected with 403 on {method} {path}"
            );
        }

        // Pre-body gate: Member posting a huge /api/backup/restore gets immediate 403 without sending body.
        let mut raw = tokio::net::TcpStream::connect(handle.local_addr())
            .await
            .unwrap();
        let req_head = format!(
            "POST /api/backup/restore HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {member_tok}\r\nContent-Length: 60000000\r\n\r\n",
            handle.local_addr()
        );
        raw.write_all(req_head.as_bytes()).await.unwrap();
        raw.flush().await.unwrap();
        let mut raw_resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), raw.read_to_end(&mut raw_resp))
            .await
            .expect("Member /api/backup/restore must fail immediately pre-body")
            .unwrap();
        assert!(
            String::from_utf8_lossy(&raw_resp).starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "expected immediate 403 Forbidden, got: {}",
            String::from_utf8_lossy(&raw_resp)
        );

        // Scoped pull token still succeeds on GET /api/backup/latest.
        let pull_dl = client
            .get(format!("{base}/api/backup/latest"))
            .bearer_auth(&pull_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(pull_dl.status().as_u16(), 200);

        // Member retains day-to-day household controls (e.g. settings.get).
        let daily_tool = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&member_tok)
            .json(&json!({ "tool": "settings.get", "args": {} }))
            .send()
            .await
            .unwrap();
        assert_eq!(daily_tool.status().as_u16(), 200);

        // Owner cannot demote or remove the last remaining Owner while a Member exists.
        let demote_last = client
            .post(format!("{base}/api/pair/devices/role"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "id": owner_id, "role": "member" }))
            .send()
            .await
            .unwrap();
        assert_eq!(demote_last.status().as_u16(), 409);

        let remove_last_owner = client
            .delete(format!("{base}/api/pair/devices?id={owner_id}"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(remove_last_owner.status().as_u16(), 409);

        // Member cannot unpair Owner, but CAN self-unpair.
        let remove_owner = client
            .delete(format!("{base}/api/pair/devices?id={owner_id}"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(remove_owner.status().as_u16(), 403);

        let self_unpair = client
            .delete(format!("{base}/api/pair/devices?id={member_id}"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(self_unpair.status().as_u16(), 200);
        let self_json: Value = self_unpair.json().await.unwrap();
        assert_eq!(self_json["revoked"], true);
        assert_eq!(self_json["pull_token_configured"], true);

        handle.shutdown();
    }

    #[tokio::test]
    async fn unpair_all_locks_recovery_key_and_revokes_pull_token_against_re_paired_thief() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Owner pairs, saves AI credentials and mints a pull token, but NEVER clicks Reveal Key.
        let owner_tok = pair_via_qr(&handle, &client).await;
        let secret_val = ["theft", "guard", "1357", "mnop"].join("-");
        let save = client
            .post(format!("{base}/api/auth/provider"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "provider": "openai", "api_key": secret_val }))
            .send()
            .await
            .unwrap();
        assert_eq!(save.status().as_u16(), 200);
        let pull_json: Value = client
            .post(format!("{base}/api/backup/pull-token"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pull_tok = pull_json["pull_token"].as_str().unwrap().to_string();

        // Thief taps "Unpair All" on a stolen unit.
        assert_eq!(handle.revoke_all_devices().unwrap(), 1);

        // Old pull token is immediately dead.
        let dead_pull = client
            .get(format!("{base}/api/backup/latest"))
            .bearer_auth(&pull_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(dead_pull.status().as_u16(), 401);

        // Thief pairs their phone onto the empty session list (becomes first Owner).
        let thief_tok = pair_via_qr(&handle, &client).await;

        // Status reports recovery_key_locked=true, recovery_key_revealed=true, pull_token_configured=false.
        let status: Value = client
            .get(format!("{base}/api/backup/status"))
            .bearer_auth(&thief_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["recovery_key_initialized"], true);
        assert_eq!(status["recovery_key_revealed"], true);
        assert_eq!(status["recovery_key_locked"], true);
        assert_eq!(status["pull_token_configured"], false);

        // Thief CANNOT reveal the recovery key (409 locked) and CANNOT blindly rotate it (403).
        let reveal_attempt = client
            .post(format!("{base}/api/backup/recovery-key"))
            .bearer_auth(&thief_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(reveal_attempt.status().as_u16(), 409);
        let reveal_json: Value = reveal_attempt.json().await.unwrap();
        assert_eq!(reveal_json["locked"], true);

        let blind_rotate = client
            .post(format!("{base}/api/backup/recovery-key"))
            .bearer_auth(&thief_tok)
            .json(&json!({ "rotate": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(blind_rotate.status().as_u16(), 403);

        let wrong_rotate = client
            .post(format!("{base}/api/backup/recovery-key"))
            .bearer_auth(&thief_tok)
            .json(&json!({ "rotate": true, "current_recovery_key": "not-the-key" }))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_rotate.status().as_u16(), 403);

        // Legitimate owner who saved the recovery key on disk CAN still perform verified rotation.
        let real_key =
            backup::ensure_recovery_key(&dir.path().join("companion_state")).unwrap();
        let verified_rotate = client
            .post(format!("{base}/api/backup/recovery-key"))
            .bearer_auth(&thief_tok)
            .json(&json!({ "rotate": true, "current_recovery_key": real_key }))
            .send()
            .await
            .unwrap();
        assert_eq!(verified_rotate.status().as_u16(), 200);
        let rot_json: Value = verified_rotate.json().await.unwrap();
        assert_eq!(rot_json["rotated"], true);
        assert_ne!(rot_json["recovery_key"].as_str().unwrap(), real_key);

        // Legacy companion-sessions.json without a "role" field defaults cleanly to Owner.
        let legacy_json = json!({
            "sessions": [{
                "id": "legacy01",
                "token_sha256": "a".repeat(64),
                "device_name": "Legacy Phone",
                "client_kind": "web",
                "paired_at": 1_700_000_000u64,
                "last_seen_at": 1_700_000_000u64
            }]
        });
        let parsed: PersistedSessions = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(parsed.sessions[0].role, DeviceRole::Owner);

        handle.shutdown();
    }

    #[tokio::test]
    async fn tap_pair_request_rate_limit_and_deny_lockout() {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // 3 tap-pair requests succeed; denying each records a failure against requester_ip.
        for idx in 0..3 {
            let resp = client
                .post(format!("{base}/api/pair/request"))
                .json(&json!({ "device_name": format!("Spammer {idx}") }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 200);
            let body: Value = resp.json().await.unwrap();
            let req_id = body["request_id"].as_str().unwrap();
            assert!(handle.deny_pending(req_id).unwrap());
        }

        // 4th tap-pair request within the 60s window MUST be rate-limited (429).
        let fourth = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({ "device_name": "Spammer 3" }))
            .send()
            .await
            .unwrap();
        assert_eq!(fourth.status().as_u16(), 429);

        // 2 more failures push the 3 denied tap-requests over MAX_PAIR_FAILURES_PER_WINDOW (5),
        // locking out the peer IP on /api/pair/claim as well.
        let peer_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        handle.state.record_pair_failure(peer_ip);
        handle.state.record_pair_failure(peer_ip);
        assert!(handle.state.is_pair_rate_limited(peer_ip));

        let blocked_claim = client
            .post(format!("{base}/api/pair/claim"))
            .json(&json!({ "code": "anything" }))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked_claim.status().as_u16(), 429);

        handle.shutdown();
    }

    #[test]
    fn parse_accept_language_and_extract_pairing_languages_respect_weights_and_fallback() {
        let headers = vec![(
            "accept-language".to_string(),
            "en-US;q=0.8, he-IL, iw;q=0.95, ru;q=0.7, de;q=0, *;q=0.1, zh-Hans-CN;q=0.6".to_string(),
        )];
        assert_eq!(parse_accept_language(&headers), vec!["he", "en", "ru", "zh"]);

        // Omitted payload languages falls back to Accept-Language.
        assert_eq!(
            extract_pairing_languages(&json!({}), &headers),
            vec!["he", "en", "ru", "zh"]
        );

        // Single payload language supplements from Accept-Language while preserving payload preference first.
        assert_eq!(
            extract_pairing_languages(&json!({ "languages": ["en-US"] }), &headers),
            vec!["en", "he", "ru", "zh"]
        );

        // Multi-language payload (>= 2 normalized) does not get overridden by Accept-Language.
        assert_eq!(
            extract_pairing_languages(
                &json!({ "languages": ["fr-FR", "it-IT"] }),
                &headers
            ),
            vec!["fr", "it"]
        );

        // Thin iOS shell preferred_languages is accepted and normalized.
        assert_eq!(
            extract_pairing_languages(
                &json!({ "preferred_languages": ["iw-IL", "en-IL"] }),
                &[]
            ),
            vec!["he", "en"]
        );
    }

    #[tokio::test]
    async fn pairing_owner_seeds_locale_and_spouse_unions_without_clobbering_ui() {
        let dir = tempdir().unwrap();
        let (rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // 1. Owner QR pair with ["en-IL", "he-IL"] seeds spoken_languages: ["en", "he"].
        let snap = handle.start_qr_pairing("127.0.0.1");
        let code = snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let owner_resp = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({
                "code": code,
                "device_name": "Owner Phone",
                "languages": ["en-IL", "he-IL"],
                "time_zone": "Asia/Jerusalem"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(owner_resp.status().as_u16(), 200);
        let owner_body: Value = owner_resp.json().await.unwrap();
        assert_eq!(owner_body["device"]["role"], "owner");
        assert!(
            owner_body["suggested_language"].is_null(),
            "he is already in spoken_languages so no suggestion chip needed"
        );
        assert_eq!(rt.ctx.locale().ui_language, "en");
        assert_eq!(rt.ctx.locale().spoken_languages, vec!["en", "he"]);
        assert_eq!(
            rt.ctx.settings.get().locale.spoken_languages,
            vec!["en", "he"]
        );

        // 2. Spouse device pairs via tap-to-approve with ["ru-RU", "he-IL"] -> unions into ["en", "he", "ru"].
        let req_body: Value = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({
                "device_name": "Spouse Phone",
                "languages": ["ru-RU", "he-IL"],
                "time_zone": "Asia/Jerusalem"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let req_id = req_body["request_id"].as_str().unwrap();
        let poll_tok = req_body["poll_token"].as_str().unwrap();
        assert!(handle.approve_pending(req_id).unwrap());

        let approved_resp = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll={poll_tok}"))
            .header("X-Quack-Client", "ios-native")
            .send()
            .await
            .unwrap();
        assert_eq!(approved_resp.status().as_u16(), 200);
        let approved_json: Value = approved_resp.json().await.unwrap();
        assert_eq!(approved_json["status"], "approved");
        assert_eq!(approved_json["device"]["role"], "member");
        assert!(approved_json["suggested_language"].is_null());

        assert_eq!(rt.ctx.locale().ui_language, "en");
        assert_eq!(rt.ctx.locale().spoken_languages, vec!["en", "he", "ru"]);
        assert_eq!(
            rt.ctx.settings.get().locale.spoken_languages,
            vec!["en", "he", "ru"]
        );

        // Authenticated /api/state exposes the unioned locale.
        let spouse_tok = approved_json["token"].as_str().unwrap();
        let state_json: Value = client
            .get(format!("{base}/api/state"))
            .header("Authorization", format!("Bearer {spouse_tok}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            state_json["settings"]["settings"]["locale"]["spoken_languages"],
            json!(["en", "he", "ru"])
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn pairing_accept_language_header_fallback_seeds_and_unions() {
        let dir = tempdir().unwrap();
        let (rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Owner QR claim omits JS `languages` -> falls back to HTTP Accept-Language header.
        let snap = handle.start_qr_pairing("127.0.0.1");
        let code = snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let resp = client
            .post(format!("{base}/api/pair/claim"))
            .header("Accept-Language", "he-IL,he;q=0.9,en-US;q=0.8,ru;q=0.7")
            .json(&json!({
                "code": code,
                "device_name": "Header Only Phone"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(rt.ctx.locale().ui_language, "he");
        assert_eq!(rt.ctx.locale().spoken_languages, vec!["he", "en", "ru"]);

        // Second device via QR claim with iOS `preferred_languages` unions up to 4 without changing ui_language.
        let snap2 = handle.start_qr_pairing("127.0.0.1");
        let code2 = snap2
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let resp2 = client
            .post(format!("{base}/api/pair/claim"))
            .json(&json!({
                "code": code2,
                "device_name": "iOS Companion",
                "preferred_languages": ["fr-FR", "de-DE"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status().as_u16(), 200);
        assert_eq!(rt.ctx.locale().ui_language, "he");
        assert_eq!(
            rt.ctx.locale().spoken_languages,
            vec!["he", "en", "ru", "fr"]
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn safari_single_language_timezone_suggestion_chip_and_negative_control() {
        // Positive control: Safari ["en-US"] + Asia/Jerusalem -> suggests Hebrew, 1-tap adds "he".
        let dir = tempdir().unwrap();
        let (rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let snap = handle.start_qr_pairing("127.0.0.1");
        let code = snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let resp = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({
                "code": code,
                "device_name": "Mobile Safari",
                "languages": ["en-US"],
                "time_zone": "Asia/Jerusalem"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["suggested_language"],
            json!({ "code": "he", "label": "Hebrew" })
        );
        assert_eq!(rt.ctx.locale().spoken_languages, vec!["en"]);

        // 1-tap add action via existing authenticated settings.patch endpoint appends "he".
        let tok = body["token"].as_str().unwrap();
        let add_resp = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", format!("Bearer {tok}"))
            .json(&json!({
                "tool": "settings.patch",
                "args": {
                    "locale": {
                        "ui_language": "en",
                        "spoken_languages": ["en", "he"],
                        "follow_spoken_language": true
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_resp.status().as_u16(), 200);
        assert_eq!(rt.ctx.locale().spoken_languages, vec!["en", "he"]);
        assert_eq!(
            rt.ctx.settings.get().locale.spoken_languages,
            vec!["en", "he"]
        );

        // Tap-to-approve status also returns suggested_language when approved for Europe/Rome.
        let req_body: Value = client
            .post(format!("{base}/api/pair/request"))
            .json(&json!({
                "device_name": "Guest Safari",
                "languages": ["en-US"],
                "time_zone": "Europe/Rome"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let req_id = req_body["request_id"].as_str().unwrap();
        let poll_tok = req_body["poll_token"].as_str().unwrap();
        assert!(handle.approve_pending(req_id).unwrap());
        let approved_json: Value = client
            .get(format!("{base}/api/pair/status?id={req_id}&poll={poll_tok}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            approved_json["suggested_language"],
            json!({ "code": "it", "label": "Italian" })
        );
        handle.shutdown();

        // Negative control: America/New_York + ["en-US"] returns suggested_language: null.
        let dir2 = tempdir().unwrap();
        let (_rt2, handle2, _dirty2) = spawn_test_server(dir2.path()).await;
        let base2 = format!("http://{}", handle2.local_addr());
        let snap2 = handle2.start_qr_pairing("127.0.0.1");
        let code2 = snap2
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let neg_body: Value = client
            .post(format!("{base2}/api/pair/claim"))
            .json(&json!({
                "code": code2,
                "device_name": "US Safari",
                "languages": ["en-US"],
                "time_zone": "America/New_York"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            neg_body["suggested_language"].is_null(),
            "America/New_York + en-US must return suggested_language: null, got {}",
            neg_body["suggested_language"]
        );
        handle2.shutdown();

        // Embedded PWA includes pairing locale capture and 1-tap suggestion chip wiring.
        assert!(INDEX_HTML.contains("locale-suggestion-chip"));
        assert!(APP_JS.contains("detectDeviceLocalePayload"));
        assert!(APP_JS.contains("acceptLocaleSuggestion"));
        assert!(INDEX_HTML.contains("music-services-card"));
        assert!(APP_JS.contains("renderMusicServices"));
        assert!(APP_JS.contains("music.account_unlink"));
        assert!(APP_JS.contains("sync_media"));
    }

    #[tokio::test]
    async fn companion_music_role_enforcement_and_speaker_pref_checks() {
        let dir = tempdir().unwrap();
        let mut cfg_rt = QuackRuntimeConfig::new(dir.path().join("runtime"));
        cfg_rt.allow_media_fixtures = true;
        let rt = QuackRuntime::new(cfg_rt).unwrap();
        let dirty = Arc::new(AtomicBool::new(false));
        let handle = start_companion_server(
            rt.clone(),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".to_string(),
                friendly_name: "Kitchen".to_string(),
                mdns_hostname: "kitchen".to_string(),
                state_dir: dir.path().join("companion_state"),
                ui_dirty: Some(dirty),
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Pair Owner and Member phones via existing QR pairing flow.
        let owner_tok = pair_via_qr(&handle, &client).await;
        let member_tok = pair_via_qr(&handle, &client).await;
        let devices = handle.state.paired_device_summaries();
        assert_eq!(devices[0].role, DeviceRole::Owner);
        assert_eq!(devices[1].role, DeviceRole::Member);

        // Owner can bind speaker music prefs & set default provider.
        let owner_pref = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", format!("Bearer {owner_tok}"))
            .json(&json!({
                "tool": "music.speaker_pref",
                "args": { "action": "set", "speaker_id": "spk-alex", "provider": "spotify" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(owner_pref.status().as_u16(), 200);
        assert_eq!(
            rt.ctx.music.speaker_prefs().get("spk-alex").unwrap().provider_id.as_deref(),
            Some("spotify")
        );

        // Negative control: Member MUST receive 403 on all owner-only music account tools.
        for (tool, args) in [
            ("music.account_unlink", json!({ "provider": "spotify", "account": "a1" })),
            ("music.account_link", json!({ "provider": "spotify" })),
            ("music.account_switch", json!({ "provider": "spotify", "account": "a1" })),
            ("music.set_default", json!({ "provider": "spotify" })),
            ("music.speaker_pref", json!({ "action": "set", "speaker_id": "s1", "provider": "spotify" })),
            ("wake.set_active", json!({ "ids": ["hey_quack"] })),
            ("wake.set_phrases", json!({ "phrases": ["Computer"] })),
        ] {
            let r = client
                .post(format!("{base}/api/tool"))
                .header("Authorization", format!("Bearer {member_tok}"))
                .json(&json!({ "tool": tool, "args": args }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "member must receive 403 for {tool}");
        }

        // Positive control: Member can control playback and arm sleep timers.
        let r_sleep = client
            .post(format!("{base}/api/tool"))
            .header("Authorization", format!("Bearer {member_tok}"))
            .json(&json!({ "tool": "music.sleep_timer", "args": { "sleep_mins": 15 } }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_sleep.status().as_u16(), 200);
        assert!(rt.ctx.ambient.state().sleep_end_ms.is_some());

        handle.shutdown();
    }

    #[tokio::test]
    async fn two_unit_same_home_media_handoff_and_family_home_rejection() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let dir_c = tempdir().unwrap();

        async fn spawn_fixture_link_unit(
            dir: &Path,
            name: &str,
            host: &str,
        ) -> (Arc<QuackRuntime>, CompanionServerHandle) {
            let mut cfg_rt = QuackRuntimeConfig::new(dir.join("runtime"));
            cfg_rt.unit_name = Some(name.to_string());
            cfg_rt.allow_loopback_link_http = true;
            cfg_rt.allow_media_fixtures = true;
            let rt = QuackRuntime::new(cfg_rt).unwrap();
            let handle = start_companion_server(
                rt.clone(),
                CompanionConfig {
                    bind_addr: "127.0.0.1:0".to_string(),
                    friendly_name: name.to_string(),
                    mdns_hostname: host.to_string(),
                    state_dir: dir.join("companion_state"),
                    ui_dirty: None,
                },
            )
            .await
            .unwrap();
            (rt, handle)
        }

        let (rt_a, h_a) = spawn_fixture_link_unit(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, h_b) =
            spawn_fixture_link_unit(dir_b.path(), "Living Room", "living").await;
        let (_rt_c, h_c) =
            spawn_fixture_link_unit(dir_c.path(), "Parents House", "parents").await;

        let base_a = format!("http://{}", h_a.local_addr());
        let base_b = format!("http://{}", h_b.local_addr());
        let base_c = format!("http://{}", h_c.local_addr());
        let client = reqwest::Client::new();

        let auth_a = bearer_header(&pair_via_qr(&h_a, &client).await);
        let auth_b = bearer_header(&pair_via_qr(&h_b, &client).await);
        let auth_c = bearer_header(&pair_via_qr(&h_c, &client).await);

        // Link Kitchen <-> Living Room as SameHome (A sends to B).
        let inv_b: Value = client
            .post(format!("{base_b}/api/link/invite"))
            .header("Authorization", &auth_b)
            .json(&json!({ "scope": "same_home", "peer_url": &base_b }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let join_ab = client
            .post(format!("{base_a}/api/link/join"))
            .header("Authorization", &auth_a)
            .json(&json!({
                "invite_code": inv_b["code"],
                "peer_url": &base_b,
                "self_url": &base_a
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(join_ab.status().as_u16(), 200);

        // Link Kitchen <-> Parents House as FamilyHome.
        let inv_c: Value = client
            .post(format!("{base_c}/api/link/invite"))
            .header("Authorization", &auth_c)
            .json(&json!({ "scope": "family_home", "peer_url": &base_c }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let join_ac = client
            .post(format!("{base_a}/api/link/join"))
            .header("Authorization", &auth_a)
            .json(&json!({
                "invite_code": inv_c["code"],
                "peer_url": &base_c,
                "self_url": &base_a
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(join_ac.status().as_u16(), 200);

        // Start playback on Kitchen and transfer to SameHome Living Room.
        let played = rt_a
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "Morning Jazz", "provider": "spotify" }),
            )
            .await;
        assert!(played.ok);
        assert!(rt_a.ctx.music.now_playing().playing);

        let xfer = rt_a
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.transfer",
                json!({ "target_room": "Living Room" }),
            )
            .await;
        assert!(xfer.ok, "music.transfer failed: {:?}", xfer.output);
        assert!(!rt_a.ctx.music.now_playing().playing, "source unit must stop playing after transfer");
        assert!(rt_b.ctx.music.now_playing().playing, "target SameHome unit must start playing");

        // Negative control: FamilyHome peer cannot enable sync_media (403), cannot POST
        // /api/link/media-transfer (403), and FamilyVoice cannot transfer to Parents House.
        let fam_peer_id = rt_a
            .ctx
            .family_link
            .list_peers_redacted()
            .into_iter()
            .find(|p| p.name == "Parents House")
            .unwrap()
            .id;
        let upd_forbidden = client
            .post(format!("{base_a}/api/link/update"))
            .header("Authorization", &auth_a)
            .json(&json!({ "peer_id": fam_peer_id, "sync_media": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(upd_forbidden.status().as_u16(), 403);

        let peer_tok_c_to_a =
            read_outbound_token(&dir_c.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        let direct_forbidden = client
            .post(format!("{base_a}/api/link/media-transfer"))
            .header("Authorization", bearer_header(&peer_tok_c_to_a))
            .json(&json!({ "query": "Morning Jazz" }))
            .send()
            .await
            .unwrap();
        assert_eq!(direct_forbidden.status().as_u16(), 403);

        let _ = rt_a
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "Morning Jazz", "provider": "spotify" }),
            )
            .await;
        let fam_xfer = rt_a
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.transfer",
                json!({ "target_room": "Parents House" }),
            )
            .await;
        assert!(!fam_xfer.ok, "FamilyHome peer transfer must fail closed");

        h_a.shutdown();
        h_b.shutdown();
        h_c.shutdown();
    }

    #[test]
    fn ha_url_validation_blocks_ssrf_and_public_cleartext() {
        let lan_ip = format!("http://{}.{}.{}.{}:8123", 10, 0, 0, 5);
        assert_eq!(validate_ha_base_url(&lan_ip, false).as_deref(), Ok(lan_ip.as_str()));
        let mdns_url = format!("http://homeassistant.{MDNS_TLD}:8123/");
        assert_eq!(
            validate_ha_base_url(&mdns_url, false).as_deref(),
            Ok(format!("http://homeassistant.{MDNS_TLD}:8123").as_str())
        );
        assert_eq!(
            validate_ha_base_url("https://ha.example:8443/", false).as_deref(),
            Ok("https://ha.example:8443")
        );
        assert!(validate_ha_base_url("http://ha.example:8123", false).is_err());
        assert!(validate_ha_base_url("http://127.0.0.1:8123", false).is_err());
        assert!(validate_ha_base_url("http://127.0.0.1:8123", true).is_ok());
        let metadata_url = format!("http://{}.{}.{}.{}:80", 169, 254, 169, 254);
        assert!(validate_ha_base_url(&metadata_url, true).is_err());
        assert!(validate_ha_base_url("https://user:pass@ha.example", false).is_err());
        assert!(validate_ha_base_url("https://ha.example/subpath", false).is_err());
        assert!(validate_ha_base_url("https://ha.example?x=1", false).is_err());
        assert!(validate_ha_base_url("ftp://ha.example", false).is_err());
    }

    async fn spawn_mock_ha_server(
        expected_llat: &'static str,
        revoked: Arc<AtomicBool>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let revoked = Arc::clone(&revoked);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = raw.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let auth_header = raw
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                        .unwrap_or("");
                    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");

                    let (status, resp_body) = match (method, path) {
                        ("POST", "/auth/token") => {
                            if body.contains("code=valid-code") {
                                (
                                    "200 OK",
                                    json!({
                                        "access_token": "ha-oauth-acc-1",
                                        "refresh_token": "ha-oauth-ref-1",
                                        "expires_in": 1800,
                                        "token_type": "Bearer"
                                    })
                                    .to_string(),
                                )
                            } else {
                                ("400 Bad Request", json!({ "error": "invalid_grant" }).to_string())
                            }
                        }
                        ("POST", "/auth/revoke") => {
                            revoked.store(true, Ordering::Release);
                            ("200 OK", "{}".to_string())
                        }
                        ("GET", "/api/") => {
                            if auth_header.contains(expected_llat)
                                || auth_header.contains("ha-oauth-acc-1")
                            {
                                ("200 OK", json!({ "message": "API running." }).to_string())
                            } else {
                                ("401 Unauthorized", "401: Unauthorized".to_string())
                            }
                        }
                        ("GET", "/api/states") => {
                            if auth_header.contains(expected_llat)
                                || auth_header.contains("ha-oauth-acc-1")
                            {
                                (
                                    "200 OK",
                                    json!([
                                        {
                                            "entity_id": "light.kitchen",
                                            "state": "on",
                                            "attributes": { "friendly_name": "Kitchen Light" }
                                        }
                                    ])
                                    .to_string(),
                                )
                            } else {
                                ("401 Unauthorized", "401: Unauthorized".to_string())
                            }
                        }
                        _ => ("404 Not Found", "{}".to_string()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (addr, handle)
    }

    #[test]
    fn music_oauth_exchange_requires_the_exact_provider_endpoint() {
        assert!(music_token_url(MusicProviderKind::Spotify, "https://accounts.spotify.com/api/token").is_some());
        assert!(music_token_url(MusicProviderKind::YouTubeMusic, "https://oauth2.googleapis.com/token").is_some());
        for url in [
            "http://accounts.spotify.com/api/token",
            "https://accounts.spotify.com:8443/api/token",
            "https://accounts.spotify.com@ha.example/api/token",
            "https://accounts.spotify.com.ha.example/api/token",
            "https://accounts.spotify.com/api/token?other=1",
            "https://accounts.spotify.com/authorize",
            "https://accounts.spotify.com/api/token#fragment",
        ] {
            assert!(music_token_url(MusicProviderKind::Spotify, url).is_none(), "{url}");
        }
    }

    #[tokio::test]
    async fn ha_flock_applies_connect_update_and_disconnect_only_to_secure_same_home_peers() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let dir_c = tempdir().unwrap();
        let (rt_a, a, _) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, b, _) = spawn_link_test_server(dir_b.path(), "Living Room", "living-room").await;
        let (rt_c, c, _) = spawn_link_test_server(dir_c.path(), "Second Home", "second-home").await;
        let initial_b_generation = rt_b.ctx.home_config_generation();
        let (ha_one, mock_one) = spawn_mock_ha_server("test-first-ha-token", Arc::new(AtomicBool::new(false))).await;
        let (ha_two, mock_two) = spawn_mock_ha_server("test-next-ha-token", Arc::new(AtomicBool::new(false))).await;
        let client = reqwest::Client::new();
        let owner_a = pair_via_qr(&a, &client).await;
        let owner_b = pair_via_qr(&b, &client).await;
        let owner_c = pair_via_qr(&c, &client).await;
        let base_a = format!("http://{}", a.local_addr());
        let base_b = format!("http://{}", b.local_addr());

        for (peer, owner, scope) in [
            (&b, &owner_b, "same_home"),
            (&c, &owner_c, "family_home"),
        ] {
            let invite: Value = client.post(format!("{base_a}/api/link/invite"))
                .bearer_auth(&owner_a).json(&json!({ "scope": scope }))
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            let peer_base = format!("http://{}", peer.local_addr());
            let result = client.post(format!("{peer_base}/api/link/join"))
                .bearer_auth(owner).json(&json!({
                    "peer_url": base_a, "self_url": peer_base, "scope": scope, "invite_code": invite["code"],
                })).send().await.unwrap();
            assert_eq!(result.status(), 200);
        }
        assert_eq!(build_ha_status(&a.state)["flock_peers"][0]["secure"], true);
        assert_eq!(build_ha_status(&b.state)["flock_peers"][0]["secure"], true);

        let connect = |base: &str, owner: &str, ha: SocketAddr, token: &str| {
            client.post(format!("{base}/api/ha/connect")).bearer_auth(owner)
                .json(&json!({ "hass_url": format!("http://{ha}"), "token": token }))
        };
        // Hold back the automatic sender so the first receiver failure is deterministic.
        let push_guard = a.state.ha_flock_sync_lock.lock().await;
        assert_eq!(
            connect(&base_a, &owner_a, ha_one, "test-first-ha-token").send().await.unwrap().status(),
            200,
        );
        let first_update = {
            let _lock = lock_ha_auth_file(&a.state.ha_auth_path).unwrap();
            ha_flock_snapshot_locked(&a.state).unwrap().unwrap()
        };
        let a_to_b = read_outbound_token(&dir_a.path().join("runtime"), &rt_b.ctx.family_link.unit_id());
        b.state.ha_attach_failure_once.store(true, Ordering::Release);
        let first_push = client.post(format!("{base_b}/api/link/ha"))
            .bearer_auth(a_to_b).json(&first_update).send().await.unwrap();
        assert_eq!(first_push.status(), 500);
        assert_eq!(first_push.json::<Value>().await.unwrap()["error"], "could not attach HA integration");
        assert!(!rt_b.home_configured());
        assert_eq!(ha_flock_receipt(&b.state.ha_auth_path).unwrap().unwrap().revision, first_update.revision);
        assert_eq!(build_ha_status(&a.state)["flock_peers"][0]["synced"], false);
        drop(push_guard);
        // Retry the same revision through the real sender. It marks the peer synced only
        // after the receiver reconstructs its adapter and returns HTTP 200.
        a.sync_home_assistant_flock().await;
        assert!(rt_a.home_configured());
        assert!(rt_b.home_configured());
        assert!(!rt_c.home_configured());
        assert!(rt_b.ctx.home_config_generation() > initial_b_generation);
        assert_eq!(load_stored_ha_auth(&b.state.ha_auth_path).unwrap(), first_update.credentials);
        assert_eq!(build_ha_status(&a.state)["flock_peers"][0]["synced"], true);
        assert!(!build_ha_status(&a.state).to_string().contains("test-first-ha-token"));

        let family_token = read_outbound_token(&dir_c.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        assert_eq!(client.post(format!("{base_a}/api/link/ha")).bearer_auth(family_token)
            .json(&first_update).send().await.unwrap().status(), 403);
        assert_eq!(client.post(format!("{base_a}/api/link/ha")).bearer_auth(&owner_a)
            .json(&first_update).send().await.unwrap().status(), 401);

        assert_eq!(
            connect(&base_b, &owner_b, ha_two, "test-next-ha-token").send().await.unwrap().status(),
            200,
        );
        b.sync_home_assistant_flock().await;
        let updated = load_stored_ha_auth(&a.state.ha_auth_path).unwrap().unwrap();
        assert_eq!(updated.hass_url, format!("http://{ha_two}"));
        assert_eq!(updated.access_token, "test-next-ha-token");

        assert_eq!(client.post(format!("{base_b}/api/ha/disconnect")).bearer_auth(&owner_b)
            .json(&json!({})).send().await.unwrap().status(), 200);
        b.sync_home_assistant_flock().await;
        assert!(!rt_a.home_configured());
        assert!(!rt_b.home_configured());
        assert!(!a.state.ha_auth_path.exists());
        assert!(a.state.ha_disabled_path.exists());

        let same_home_token = read_outbound_token(&dir_b.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        assert_eq!(client.post(format!("{base_a}/api/link/ha")).bearer_auth(&same_home_token)
            .json(&first_update).send().await.unwrap().status(), 409);
        assert!(!rt_a.home_configured());
        assert!(a.state.ha_disabled_path.exists());
        // Display unlink shares the file commit path. Simulate a previously accepted
        // peer timestamp ahead of the clock so wall time alone cannot supersede it.
        let future = HaFlockUpdate {
            revision: HaFlockRevision {
                timestamp_ms: ha_now_ms() + 120_000,
                unit_id: rt_b.ctx.family_link.unit_id(),
            },
            credentials: first_update.credentials.clone(),
        };
        {
            let lock = lock_ha_auth_file(&a.state.ha_auth_path).unwrap();
            save_ha_config_locked(&a.state, &future).unwrap();
            commit_display_ha_disconnect(&a.state.ha_auth_path, &lock).unwrap();
        }
        assert_eq!(client.post(format!("{base_a}/api/link/ha"))
            .bearer_auth(&same_home_token).json(&future).send().await.unwrap().status(), 409);
        assert!(!a.state.ha_auth_path.exists());
        assert!(!rt_a.home_configured());
        let receipt = ha_flock_receipt(&a.state.ha_auth_path).unwrap().unwrap();
        assert_eq!(receipt.revision.timestamp_ms, future.revision.timestamp_ms + 1);
        assert_eq!(receipt.revision.unit_id, rt_a.ctx.family_link.unit_id());
        assert!(receipt.identity.is_none());

        a.shutdown();
        b.shutdown();
        c.shutdown();
        mock_one.abort();
        mock_two.abort();
    }

    #[tokio::test]
    async fn ai_subscriptions_flock_syncs_and_brokers_refresh_only_for_secure_same_home_peers() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let dir_c = tempdir().unwrap();
        let (rt_a, a, _) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, b, _) = spawn_link_test_server(dir_b.path(), "Living Room", "living-room").await;
        let (_rt_c, c, _) = spawn_link_test_server(dir_c.path(), "Second Home", "second-home").await;
        let client = reqwest::Client::new();
        let owner_a = pair_via_qr(&a, &client).await;
        let owner_b = pair_via_qr(&b, &client).await;
        let owner_c = pair_via_qr(&c, &client).await;
        let base_a = format!("http://{}", a.local_addr());
        let base_b = format!("http://{}", b.local_addr());

        for (peer, owner, scope) in [
            (&b, &owner_b, "same_home"),
            (&c, &owner_c, "family_home"),
        ] {
            let invite: Value = client
                .post(format!("{base_a}/api/link/invite"))
                .bearer_auth(&owner_a)
                .json(&json!({ "scope": scope }))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let peer_base = format!("http://{}", peer.local_addr());
            let res = client
                .post(format!("{peer_base}/api/link/join"))
                .bearer_auth(owner)
                .json(&json!({
                    "peer_url": base_a,
                    "self_url": peer_base,
                    "scope": scope,
                    "invite_code": invite["code"],
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200);
        }

        // Save Gemini API key via owner Companion API + seed ChatGPT and xAI OAuth tokens on Kitchen (unit A).
        let fake_gemini_key = ["flock", "gemini", "fixture", "1234"].join("-");
        let fake_codex_access = ["codex", "flock", "val", "1"].join("-");
        let fake_codex_refresh = ["codex", "flock", "rot", "1"].join("-");
        let fake_xai_access = ["xai", "flock", "val", "1"].join("-");
        let fake_xai_refresh = ["xai", "flock", "rot", "1"].join("-");
        assert_eq!(
            client
                .post(format!("{base_a}/api/auth/provider"))
                .bearer_auth(&owner_a)
                .json(&json!({ "provider": "gemini", "api_key": fake_gemini_key }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        let unit_a_id = rt_a.ctx.family_link.unit_id();
        let future_exp = now_epoch_u64() + 7_200;
        crate::codex_auth::save_codex_tokens(
            &a.state.config.state_dir,
            &crate::codex_auth::CodexOAuthTokens {
                access_token: fake_codex_access.clone(),
                refresh_token: Some(fake_codex_refresh.clone()),
                expires_at: Some(future_exp),
                account_id: Some("acct_flock_1".into()),
                residency: Some("us".into()),
                owner_unit_id: Some(unit_a_id.clone()),
            },
        )
        .unwrap();
        crate::xai_auth::save_xai_tokens(
            &a.state.config.state_dir,
            &crate::xai_auth::XaiOAuthTokens {
                access_token: fake_xai_access.clone(),
                refresh_token: Some(fake_xai_refresh.clone()),
                expires_at: Some(future_exp),
                token_endpoint: Some("https://accounts.x.ai/oauth2/token".into()),
                owner_unit_id: Some(unit_a_id.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            client
                .post(format!("{base_a}/api/auth/voice-provider"))
                .bearer_auth(&owner_a)
                .json(&json!({
                    "voice_provider": "xai_grok",
                    "codex_voice": "arbor",
                    "xai_voice": "eve"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );

        a.sync_ai_subscriptions_flock().await;

        // SameHome Living Room (B) automatically receives all 3 subscriptions + voice settings with 0600 perms.
        assert!(crate::codex_auth::has_codex_credentials(&b.state.config.state_dir));
        assert!(crate::xai_auth::has_xai_oauth_credentials(&b.state.config.state_dir));
        assert_eq!(
            resolve_provider_api_key(&b.state.config.state_dir, "gemini", "QUACK_TEST_UNSET_GEMINI"),
            Some(fake_gemini_key.clone()),
        );
        let b_xai = crate::xai_auth::load_xai_tokens_readonly(&b.state.config.state_dir)
            .unwrap();
        assert_eq!(b_xai.access_token, fake_xai_access);
        assert_eq!(b_xai.owner_unit_id.as_deref(), Some(unit_a_id.as_str()));
        let b_settings = rt_b.ctx.settings.get();
        assert_eq!(b_settings.voice_provider, "xai_grok");
        assert_eq!(b_settings.codex_voice, "arbor");
        assert_eq!(b_settings.xai_voice, "eve");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&b.state.ai_auth_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // FamilyHome Second Home (C) must NEVER receive household subscriptions or be allowed to sync/broker.
        assert!(!crate::codex_auth::has_codex_credentials(&c.state.config.state_dir));
        assert!(!crate::xai_auth::has_xai_oauth_credentials(&c.state.config.state_dir));
        assert_eq!(
            resolve_provider_api_key(&c.state.config.state_dir, "gemini", "QUACK_TEST_UNSET_GEMINI"),
            None,
        );
        let stale_update = {
            let _lock = a.state.auth_file_lock.lock().unwrap();
            build_ai_auth_flock_snapshot(
                &a.state.config.state_dir,
                &unit_a_id,
                &rt_a.ctx.settings.get(),
            )
            .unwrap()
            .unwrap()
        };
        let family_token = read_outbound_token(&dir_c.path().join("runtime"), &unit_a_id);
        assert_eq!(
            client
                .post(format!("{base_a}/api/link/ai-auth"))
                .bearer_auth(&family_token)
                .json(&stale_update)
                .send()
                .await
                .unwrap()
                .status(),
            403,
        );
        assert_eq!(
            client
                .post(format!("{base_a}/api/link/ai-auth/refresh"))
                .bearer_auth(&family_token)
                .json(&json!({ "provider": "xai_oauth", "force": false }))
                .send()
                .await
                .unwrap()
                .status(),
            403,
        );
        // Owner bearer token must NOT be accepted on peer link routes.
        assert_eq!(
            client
                .post(format!("{base_a}/api/link/ai-auth"))
                .bearer_auth(&owner_a)
                .json(&stale_update)
                .send()
                .await
                .unwrap()
                .status(),
            401,
        );

        // Follower (B) brokering refresh from owner (A) returns the fresh token without rotating locally.
        let brokered_xai = match rt_b
            .ctx
            .family_link
            .request_owner_ai_auth_refresh(&unit_a_id, "xai_oauth", false, None)
            .await
        {
            crate::ai_auth_store::FlockRefreshOutcome::Brokered(entry) => entry,
            other => panic!("expected same_home refresh broker Brokered, got {other:?}"),
        };
        assert_eq!(brokered_xai.credential, fake_xai_access);
        assert_eq!(
            brokered_xai.token_endpoint.as_deref(),
            Some("https://accounts.x.ai/oauth2/token"),
        );

        // Disconnecting xAI on B propagates removal back to A, and stale revision gets 409 Conflict.
        assert_eq!(
            client
                .post(format!("{base_b}/api/auth/provider"))
                .bearer_auth(&owner_b)
                .json(&json!({ "provider": "xai_oauth", "disconnect": true }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        b.sync_ai_subscriptions_flock().await;
        assert!(!crate::xai_auth::has_xai_oauth_credentials(&a.state.config.state_dir));
        assert!(crate::codex_auth::has_codex_credentials(&a.state.config.state_dir));
        let same_home_token = read_outbound_token(&dir_b.path().join("runtime"), &unit_a_id);
        assert_eq!(
            client
                .post(format!("{base_a}/api/link/ai-auth"))
                .bearer_auth(&same_home_token)
                .json(&stale_update)
                .send()
                .await
                .unwrap()
                .status(),
            409,
        );

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    #[tokio::test]
    async fn same_home_voice_provider_override_is_preserved_across_flock_sync() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let (_rt_a, a, _) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, b, _) = spawn_link_test_server(dir_b.path(), "QuackDev", "quackdev").await;
        let client = reqwest::Client::new();
        let owner_a = pair_via_qr(&a, &client).await;
        let owner_b = pair_via_qr(&b, &client).await;
        let base_a = format!("http://{}", a.local_addr());
        let base_b = format!("http://{}", b.local_addr());

        // Link A and B as SameHome peers.
        let invite: Value = client
            .post(format!("{base_a}/api/link/invite"))
            .bearer_auth(&owner_a)
            .json(&json!({ "scope": "same_home" }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            client
                .post(format!("{base_b}/api/link/join"))
                .bearer_auth(&owner_b)
                .json(&json!({
                    "peer_url": base_a,
                    "self_url": base_b,
                    "scope": "same_home",
                    "invite_code": invite["code"],
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );

        // Pin unit B to a custom room override (`voice_provider = local_realtime`, `room_override = true`).
        assert_eq!(
            client
                .post(format!("{base_b}/api/tool"))
                .bearer_auth(&owner_b)
                .json(&json!({
                    "tool": "settings.patch",
                    "args": { "home_overrides": ["voice_provider"] }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        assert_eq!(
            client
                .post(format!("{base_b}/api/ai/voice"))
                .bearer_auth(&owner_b)
                .json(&json!({
                    "voice_provider": "local_realtime",
                    "room_override": true
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        assert_eq!(rt_b.ctx.settings.get().voice_provider, "local_realtime");

        // Update Home-wide voice provider + voice persona on unit A (`xai_grok`, `xai_voice = "eve"`).
        assert_eq!(
            client
                .post(format!("{base_a}/api/ai/voice"))
                .bearer_auth(&owner_a)
                .json(&json!({
                    "voice_provider": "xai_grok",
                    "xai_voice": "eve"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        a.sync_ai_subscriptions_flock().await;

        // Unit B keeps its room-pinned `local_realtime` route while still adopting Home voice prefs (`xai_voice`).
        assert_eq!(rt_b.ctx.settings.get().voice_provider, "local_realtime");
        assert_eq!(rt_b.ctx.settings.get().xai_voice, "eve");
        assert!(rt_b.ctx.settings.get().home_overrides.contains("voice_provider"));

        // Clear unit B's override (`Follow Home`), push another Home update from A, and verify B follows.
        assert_eq!(
            client
                .post(format!("{base_b}/api/tool"))
                .bearer_auth(&owner_b)
                .json(&json!({
                    "tool": "settings.patch",
                    "args": { "home_overrides": [] }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        assert_eq!(
            client
                .post(format!("{base_a}/api/ai/voice"))
                .bearer_auth(&owner_a)
                .json(&json!({ "voice_provider": "gemini" }))
                .send()
                .await
                .unwrap()
                .status(),
            200,
        );
        a.sync_ai_subscriptions_flock().await;
        assert_eq!(rt_b.ctx.settings.get().voice_provider, "gemini");
        assert!(rt_b.ctx.settings.get().home_overrides.is_empty());

        a.shutdown();
        b.shutdown();
    }

    #[tokio::test]
    async fn ha_oauth_and_llat_connect_verify_and_disconnect_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.allow_loopback_link_http = true;
        let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());
        let state_dir = dir.path().join("state");
        let handle = start_companion_server(
            Arc::clone(&rt),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "kitchen".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();

        let revoked = Arc::new(AtomicBool::new(false));
        let (ha_addr, ha_task) = spawn_mock_ha_server("llat-ok-99", Arc::clone(&revoked)).await;
        let ha_base = format!("http://{ha_addr}");
        let base = format!("http://{}", handle.local_addr());

        // Pair an Owner device.
        let snap = handle.start_qr_pairing("127.0.0.1");
        let pair_code = snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()
            .unwrap();
        let claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": pair_code, "device_name": "Guy iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tok = claim["token"].as_str().unwrap().to_string();

        // Initially unconfigured.
        let init_status: Value = client
            .get(format!("{base}/api/ha/status"))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(init_status["configured"], false);
        assert_eq!(init_status["source"], "none");

        // 1. Bad LLAT is rejected with 401 and nothing saved.
        let bad_llat = client
            .post(format!("{base}/api/ha/connect"))
            .bearer_auth(&tok)
            .json(&json!({ "hass_url": &ha_base, "token": "wrong-tok" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_llat.status().as_u16(), 401);
        assert!(!state_dir.join(HA_AUTH_FILE).exists());
        assert!(!rt.home_configured());

        // 2. Valid LLAT connects live, writes 0600 ha-auth.json, and attaches runtime.
        let ok_llat = client
            .post(format!("{base}/api/ha/connect"))
            .bearer_auth(&tok)
            .json(&json!({ "hass_url": &ha_base, "token": "llat-ok-99" }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_llat.status().as_u16(), 200);
        let ok_body: Value = ok_llat.json().await.unwrap();
        assert_eq!(ok_body["connected"], true);
        assert_eq!(ok_body["home_assistant"]["source"], "token");
        assert_eq!(ok_body["home_assistant"]["hass_url"], ha_base);
        assert!(rt.home_configured());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state_dir.join(HA_AUTH_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 3. OAuth2 IndieAuth start -> public callback -> 302 to quack://ha/callback?status=ok -> replay rejected.
        let start_resp: Value = client
            .post(format!("{base}/api/ha/oauth/start"))
            .bearer_auth(&tok)
            .json(&json!({ "hass_url": &ha_base }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let oauth_state = start_resp["state"].as_str().unwrap().to_string();
        assert!(
            start_resp["authorize_url"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{ha_base}/auth/authorize?"))
        );

        let cb_resp = client
            .get(format!(
                "{base}/api/ha/oauth/callback?code=valid-code&state={oauth_state}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(cb_resp.status().as_u16(), 302);
        let loc = cb_resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(loc, format!("quack://ha/callback?status=ok&state={oauth_state}"));

        // Replaying the same state must fail closed with 400.
        let replay = client
            .get(format!(
                "{base}/api/ha/oauth/callback?code=valid-code&state={oauth_state}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status().as_u16(), 400);

        // /api/state exposes redacted OAuth status (zero token leakage).
        let state_body: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state_body["home_assistant"]["configured"], true);
        assert_eq!(state_body["home_assistant"]["source"], "oauth");
        assert_eq!(state_body["home_assistant"]["has_refresh_token"], true);
        let serialized_state = state_body.to_string();
        assert!(!serialized_state.contains("ha-oauth-acc-1"));
        assert!(!serialized_state.contains("ha-oauth-ref-1"));

        // 4. Disconnect revokes refresh token, deletes ha-auth.json, persists ha-disabled, and detaches live runtime.
        let disc: Value = client
            .post(format!("{base}/api/ha/disconnect"))
            .bearer_auth(&tok)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(disc["disconnected"], true);
        assert_eq!(disc["home_assistant"]["configured"], false);
        assert!(!state_dir.join(HA_AUTH_FILE).exists());
        assert!(state_dir.join(HA_DISABLED_FILE).exists());
        assert!(!rt.home_configured());
        assert!(revoked.load(Ordering::Acquire));

        // 5. Reconnecting clears ha-disabled and reattaches cleanly; Member /api/state redacts HA origin & entity count.
        let reconn = client
            .post(format!("{base}/api/ha/connect"))
            .bearer_auth(&tok)
            .json(&json!({ "hass_url": &ha_base, "token": "llat-ok-99" }))
            .send()
            .await
            .unwrap();
        assert_eq!(reconn.status().as_u16(), 200);
        assert!(!state_dir.join(HA_DISABLED_FILE).exists());

        // Pair a second phone (automatically Member since an Owner already exists) and verify redaction.
        let member_snap = handle.start_qr_pairing("127.0.0.1");
        let member_code = member_snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let member_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": member_code, "device_name": "Guest iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let member_tok = member_claim["token"].as_str().unwrap().to_string();
        let member_state: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(member_state["home_assistant"]["configured"], true);
        assert!(member_state["home_assistant"]["hass_url"].is_null());
        assert_eq!(member_state["home_assistant"]["entity_count"], 0);
        assert_eq!(member_state["home_assistant"]["source"], "none");

        // 6. Resolved-IP policy blocks public cleartext HTTP and link-local/loopback addresses.
        assert!(
            crate::home_ha::validate_ha_resolved_ip(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                true,
                false
            )
            .is_err()
        );
        assert!(
            crate::home_ha::validate_ha_resolved_ip(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                false,
                false
            )
            .is_ok()
        );
        assert!(
            crate::home_ha::validate_ha_resolved_ip(
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                false,
                true
            )
            .is_err()
        );
        assert!(
            crate::home_ha::validate_ha_resolved_ip(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
                true,
                false
            )
            .is_ok()
        );

        ha_task.abort();
        handle.shutdown();
    }

    #[tokio::test]
    async fn member_blocked_on_youtube_policy_and_pinned_music_mutations_while_reading_pinned_list()
    {
        let dir = tempdir().unwrap();
        let (_rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let owner_tok = pair_via_qr(&handle, &client).await;
        let member_tok = pair_via_qr(&handle, &client).await;

        // Member MUST receive 403 Forbidden on YouTube policy GET/POST and pinned music POST/DELETE.
        for (method, path, body) in [
            ("GET", "/api/youtube/policy", None),
            (
                "POST",
                "/api/youtube/policy",
                Some(json!({ "unlock_today": true })),
            ),
            (
                "POST",
                "/api/music/pinned",
                Some(json!({ "video_id": "qkPasta0003" })),
            ),
            ("DELETE", "/api/music/pinned?id=qkPasta0003", None),
        ] {
            let url = format!("{base}{path}");
            let mut req = match method {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                "DELETE" => client.delete(&url),
                _ => unreachable!(),
            }
            .bearer_auth(&member_tok);
            if let Some(b) = body {
                req = req.json(&b);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(
                resp.status().as_u16(),
                403,
                "Member must receive 403 on {method} {path}"
            );
        }

        // Pre-body gate: Member posting huge /api/youtube/policy fails immediately with 403.
        let mut raw = tokio::net::TcpStream::connect(handle.local_addr())
            .await
            .unwrap();
        let req_head = format!(
            "POST /api/youtube/policy HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {member_tok}\r\nContent-Length: 5000000\r\n\r\n",
            handle.local_addr()
        );
        raw.write_all(req_head.as_bytes()).await.unwrap();
        raw.flush().await.unwrap();
        let mut raw_resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), raw.read_to_end(&mut raw_resp))
            .await
            .expect("Member /api/youtube/policy must fail immediately pre-body")
            .unwrap();
        assert!(
            String::from_utf8_lossy(&raw_resp).starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "expected pre-body 403 Forbidden, got: {}",
            String::from_utf8_lossy(&raw_resp)
        );

        // Member CAN read GET /api/music/pinned (200 OK).
        let member_pinned = client
            .get(format!("{base}/api/music/pinned"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(member_pinned.status().as_u16(), 200);
        let pinned_json: Value = member_pinned.json().await.unwrap();
        assert_eq!(pinned_json["total_bytes"], 0);
        assert_eq!(
            pinned_json["max_bytes"],
            json!(crate::music_pinned::MAX_PINNED_CACHE_BYTES)
        );
        assert!(pinned_json["items"].as_array().unwrap().is_empty());

        // Owner CAN read GET /api/youtube/policy and DELETE /api/music/pinned.
        let owner_policy = client
            .get(format!("{base}/api/youtube/policy"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(owner_policy.status().as_u16(), 200);

        let owner_unpin = client
            .delete(format!("{base}/api/music/pinned?id=nonexistent"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(owner_unpin.status().as_u16(), 200);
        let unpin_json: Value = owner_unpin.json().await.unwrap();
        assert_eq!(unpin_json["removed"], false);

        handle.shutdown();
    }

    #[tokio::test]
    async fn owner_youtube_policy_syncs_allowlist_over_same_home_preserves_room_and_rejects_stale()
    {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let dir_c = tempdir().unwrap();
        let (rt_a, h_a, _) = spawn_link_test_server(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, h_b, _) =
            spawn_link_test_server(dir_b.path(), "Kids Room", "kids-room").await;
        let (_rt_c, h_c, _) =
            spawn_link_test_server(dir_c.path(), "Parents House", "parents").await;

        let base_a = format!("http://{}", h_a.local_addr());
        let base_b = format!("http://{}", h_b.local_addr());
        let base_c = format!("http://{}", h_c.local_addr());
        let client = reqwest::Client::new();

        let owner_a = pair_via_qr(&h_a, &client).await;
        let owner_b = pair_via_qr(&h_b, &client).await;
        let owner_c = pair_via_qr(&h_c, &client).await;

        // Link A <-> B as SameHome and A <-> C as FamilyHome.
        for (peer_base, peer_owner, scope) in [
            (&base_b, &owner_b, "same_home"),
            (&base_c, &owner_c, "family_home"),
        ] {
            let invite: Value = client
                .post(format!("{base_a}/api/link/invite"))
                .bearer_auth(&owner_a)
                .json(&json!({ "scope": scope, "peer_url": &base_a }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let join = client
                .post(format!("{peer_base}/api/link/join"))
                .bearer_auth(peer_owner)
                .json(&json!({
                    "peer_url": &base_a,
                    "self_url": peer_base,
                    "scope": scope,
                    "invite_code": invite["code"],
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(join.status().as_u16(), 200);
        }

        // Configure Device-Local room schedule on Unit B (15 min limit, 19:00-07:00 bedtime).
        let set_b = client
            .post(format!("{base_b}/api/youtube/policy"))
            .bearer_auth(&owner_b)
            .json(&json!({
                "room": {
                    "calm_browse": true,
                    "kids_mode_enabled": true,
                    "daily_limit_mins": 15,
                    "bedtime_start_hour": 19,
                    "bedtime_end_hour": 7,
                    "count_audio_only_towards_limit": true,
                    "allow_music_during_bedtime": false,
                    "block_external_receivers_in_kids_mode": true
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(set_b.status().as_u16(), 200);

        // Owner on Unit A updates allowlist AND sets A's own room limit to 90 min.
        let upd_a = client
            .post(format!("{base_a}/api/youtube/policy"))
            .bearer_auth(&owner_a)
            .json(&json!({
                "household_allowlist": [
                    { "channel_id": "UC1234567890123456789012", "name": "Science Kids" }
                ],
                "room": {
                    "calm_browse": false,
                    "kids_mode_enabled": false,
                    "daily_limit_mins": 90,
                    "bedtime_start_hour": 22,
                    "bedtime_end_hour": 6,
                    "count_audio_only_towards_limit": false,
                    "allow_music_during_bedtime": true,
                    "block_external_receivers_in_kids_mode": false
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(upd_a.status().as_u16(), 200);
        let snap_a: Value = upd_a.json().await.unwrap();
        let rev_a_ts = snap_a["revision"]["timestamp_ms"].as_u64().unwrap();
        assert!(rev_a_ts > 0);

        // Wait for async SameHome allowlist push to arrive on Unit B.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut synced_b = Value::Null;
        while tokio::time::Instant::now() < deadline {
            synced_b = client
                .get(format!("{base_b}/api/youtube/policy"))
                .bearer_auth(&owner_b)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if synced_b["household_allowlist"]
                .as_array()
                .is_some_and(|arr| arr.len() == 1)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            synced_b["household_allowlist"][0]["channel_id"],
            "UC1234567890123456789012"
        );
        // Unit B's Device-Local room settings MUST remain completely preserved!
        assert_eq!(synced_b["room"]["kids_mode_enabled"], true);
        assert_eq!(synced_b["room"]["daily_limit_mins"], 15);
        assert_eq!(synced_b["room"]["bedtime_start_hour"], 19);
        assert_eq!(synced_b["room"]["count_audio_only_towards_limit"], true);

        // Stale revision pushed over /api/link/youtube-policy MUST return 409 Conflict.
        let tok_a_to_b =
            read_outbound_token(&dir_a.path().join("runtime"), &rt_b.ctx.family_link.unit_id());
        let stale = client
            .post(format!("{base_b}/api/link/youtube-policy"))
            .bearer_auth(&tok_a_to_b)
            .json(&json!({
                "revision": {
                    "timestamp_ms": rev_a_ts.saturating_sub(1),
                    "unit_id": rt_a.ctx.family_link.unit_id(),
                },
                "household_allowlist": []
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(stale.status().as_u16(), 409);
        assert_eq!(
            rt_b.ctx.youtube_policy.snapshot().household_allowlist.len(),
            1,
            "stale sync must not overwrite Unit B allowlist"
        );

        // FamilyHome peer C MUST NOT receive allowlist and MUST get 403 on /api/link/youtube-policy.
        let policy_c: Value = client
            .get(format!("{base_c}/api/youtube/policy"))
            .bearer_auth(&owner_c)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(policy_c["household_allowlist"].as_array().unwrap().is_empty());

        let tok_c_to_a =
            read_outbound_token(&dir_c.path().join("runtime"), &rt_a.ctx.family_link.unit_id());
        let fam_forbidden = client
            .post(format!("{base_a}/api/link/youtube-policy"))
            .bearer_auth(&tok_c_to_a)
            .json(&json!({
                "revision": {
                    "timestamp_ms": rev_a_ts + 5000,
                    "unit_id": "unit-family-c",
                },
                "household_allowlist": []
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(fam_forbidden.status().as_u16(), 403);

        h_a.shutdown();
        h_b.shutdown();
        h_c.shutdown();
    }

    #[tokio::test]
    async fn same_home_youtube_media_transfer_succeeds_unrestricted_and_blocks_kids_mode_unit() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        async fn spawn_yt_fixture_unit(
            dir: &Path,
            name: &str,
            host: &str,
        ) -> (Arc<QuackRuntime>, CompanionServerHandle) {
            let mut cfg_rt = QuackRuntimeConfig::new(dir.join("runtime"));
            cfg_rt.unit_name = Some(name.to_string());
            cfg_rt.allow_loopback_link_http = true;
            cfg_rt.allow_media_fixtures = true;
            let rt = QuackRuntime::new(cfg_rt).unwrap();
            let handle = start_companion_server(
                rt.clone(),
                CompanionConfig {
                    bind_addr: "127.0.0.1:0".to_string(),
                    friendly_name: name.to_string(),
                    mdns_hostname: host.to_string(),
                    state_dir: dir.join("companion_state"),
                    ui_dirty: None,
                },
            )
            .await
            .unwrap();
            (rt, handle)
        }

        let (_rt_a, h_a) = spawn_yt_fixture_unit(dir_a.path(), "Kitchen", "kitchen").await;
        let (rt_b, h_b) = spawn_yt_fixture_unit(dir_b.path(), "Kids Room", "kids-room").await;

        let base_a = format!("http://{}", h_a.local_addr());
        let base_b = format!("http://{}", h_b.local_addr());
        let client = reqwest::Client::new();

        let owner_a = pair_via_qr(&h_a, &client).await;
        let owner_b = pair_via_qr(&h_b, &client).await;

        // Link Kitchen <-> Kids Room as SameHome.
        let inv_b: Value = client
            .post(format!("{base_b}/api/link/invite"))
            .bearer_auth(&owner_b)
            .json(&json!({ "scope": "same_home", "peer_url": &base_b }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let join = client
            .post(format!("{base_a}/api/link/join"))
            .bearer_auth(&owner_a)
            .json(&json!({
                "invite_code": inv_b["code"],
                "peer_url": &base_b,
                "self_url": &base_a
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(join.status().as_u16(), 200);

        let tok_a_to_b =
            read_outbound_token(&dir_a.path().join("runtime"), &rt_b.ctx.family_link.unit_id());

        // 1. Unrestricted unit accepts YouTube video transfer with seek + audio_only.
        let ok_xfer = client
            .post(format!("{base_b}/api/link/media-transfer"))
            .bearer_auth(&tok_a_to_b)
            .json(&json!({
                "query": "10-Minute Weeknight Tomato Pasta",
                "media_kind": "youtube",
                "video_id": "qkPasta0003",
                "position_ms": 45000,
                "audio_only": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_xfer.status().as_u16(), 200);
        let pb = rt_b.ctx.youtube.playback_state();
        assert_eq!(pb.video_id.as_deref(), Some("qkPasta0003"));
        assert_eq!(pb.position_secs, 45);
        assert!(pb.audio_only);

        // 2. Enable Kids Mode on Unit B with empty allowlist -> YouTube handoff MUST return 403!
        let enable_kids = client
            .post(format!("{base_b}/api/youtube/policy"))
            .bearer_auth(&owner_b)
            .json(&json!({
                "household_allowlist": [],
                "room": {
                    "calm_browse": true,
                    "kids_mode_enabled": true,
                    "daily_limit_mins": 30,
                    "bedtime_start_hour": 0,
                    "bedtime_end_hour": 0,
                    "count_audio_only_towards_limit": false,
                    "allow_music_during_bedtime": false,
                    "block_external_receivers_in_kids_mode": true
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(enable_kids.status().as_u16(), 200);

        let blocked_xfer = client
            .post(format!("{base_b}/api/link/media-transfer"))
            .bearer_auth(&tok_a_to_b)
            .json(&json!({
                "query": "10-Minute Weeknight Tomato Pasta",
                "media_kind": "youtube",
                "video_id": "qkPasta0003",
                "position_ms": 10000,
                "audio_only": false,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            blocked_xfer.status().as_u16(),
            403,
            "Kids Mode unit must block unallowlisted YouTube transfer with 403"
        );

        h_a.shutdown();
        h_b.shutdown();
    }

    #[test]
    fn parse_tailscale_serve_https_url_matches_active_companion_port_only() {
        let serve_json = r#"{
            "Web": {
                "kitchen.tail12345.ts.net:443": {
                    "Handlers": {
                        "/": { "Proxy": "http://127.0.0.1:8080" }
                    }
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_serve_https_url(serve_json, 8080).as_deref(),
            Some("https://kitchen.tail12345.ts.net/")
        );
        assert_eq!(parse_tailscale_serve_https_url(serve_json, 9090), None);

        let custom_port_json = r#"{
            "Web": {
                "kitchen.tail12345.ts.net:8443": {
                    "Handlers": {
                        "/": { "Proxy": "http://localhost:8080/" }
                    }
                }
            }
        }"#;
        assert_eq!(
            parse_tailscale_serve_https_url(custom_port_json, 8080).as_deref(),
            Some("https://kitchen.tail12345.ts.net:8443/")
        );

        let spoofed_host = r#"{
            "Web": {
                "evil.example.com:443": {
                    "Handlers": {
                        "/": { "Proxy": "http://127.0.0.1:8080" }
                    }
                }
            }
        }"#;
        assert_eq!(parse_tailscale_serve_https_url(spoofed_host, 8080), None);
    }

    #[tokio::test]
    async fn api_info_hides_endpoints_unauthenticated_and_state_exposes_version_and_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Arc::new(QuackRuntime::new(QuackRuntimeConfig::new(dir.path().join("runtime"))).unwrap());
        let handle = start_companion_server(
            Arc::clone(&rt),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "kitchen".into(),
                state_dir: dir.path().join("state"),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        let public_info: Value = client
            .get(format!("{base}/api/info"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            public_info.get("endpoints").is_none(),
            "unauthenticated /api/info must not expose private endpoints"
        );

        let snap = handle.start_qr_pairing("127.0.0.1");
        let pair_code = snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": pair_code, "device_name": "Test iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = claim["token"].as_str().unwrap().to_string();

        // Negative control: loopback request without X-Forwarded-Proto: https must NOT inject Tailscale origin.
        let unproxied_info: Value = client
            .get(format!("{base}/api/info"))
            .bearer_auth(&token)
            .header("X-Forwarded-Host", "evil.tail12345.ts.net")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let unproxied_endpoints = unproxied_info["endpoints"].as_array().unwrap();
        assert!(
            !unproxied_endpoints.iter().any(|e| e["url"] == "https://evil.tail12345.ts.net/"),
            "loopback request without X-Forwarded-Proto: https must not record tailnet origin: {unproxied_endpoints:?}"
        );

        let auth_info: Value = client
            .get(format!("{base}/api/info"))
            .bearer_auth(&token)
            .header("X-Forwarded-Proto", "https")
            .header("X-Forwarded-Host", "kitchen.tail12345.ts.net")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let auth_endpoints = auth_info["endpoints"].as_array().unwrap();
        assert!(
            auth_endpoints.iter().any(|e| {
                e["kind"] == "tailnet" && e["url"] == "https://kitchen.tail12345.ts.net/"
            }),
            "authenticated /api/info should report learned Tailscale Serve HTTPS endpoint: {auth_endpoints:?}"
        );

        let state_json: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state_json["unit"]["version"], env!("CARGO_PKG_VERSION"));
        let state_endpoints = state_json["unit"]["endpoints"].as_array().unwrap();
        assert!(
            state_endpoints.iter().any(|e| {
                e["kind"] == "tailnet" && e["url"] == "https://kitchen.tail12345.ts.net/"
            }),
            "authenticated /api/state should carry learned endpoints under unit.endpoints"
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn photo_location_backfill_preserves_legacy_sidecars_and_rejects_path_escapes() {
        let dir = tempdir().unwrap();
        let (_, handle, _) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let token = pair_via_qr(&handle, &client).await;
        let album = handle.state.photos_root.join("legacy");
        std::fs::create_dir_all(&album).unwrap();
        let sha = "a".repeat(64);
        let file = format!("{sha}.jpg");
        let path = album.join(format!("{file}.json"));
        std::fs::write(album.join(&file), b"fixture").unwrap();
        std::fs::write(album.join("manifest.json"), json!({
            "album_id": "companion_legacy", "slug": "legacy",
            "assets": [{"filename": file, "asset_id": "asset", "sha256": sha, "uploaded_at": 1}]
        }).to_string()).unwrap();
        std::fs::write(&path, json!({
            "focal_x": 0.3, "focal_y": 0.4, "caption": "Park", "future_field": 17
        }).to_string()).unwrap();
        let url = format!("{base}/api/photos/metadata");
        let payload = json!({"album":"legacy", "updates":[{"file":file,"city":" Kyoto ","country":"Japan"}]});
        assert_eq!(client.post(&url).json(&payload).send().await.unwrap().status(), 401);
        let post = |body: &Value| client.post(&url).bearer_auth(&token).json(body);
        assert_eq!(post(&json!({"album":"legacy","updates":[{"file":"../escape.jpg","city":"Kyoto"}]}))
            .send().await.unwrap().status(), 400);
        for expected in ["updated", "unchanged"] {
            let result: Value = post(&payload).send().await.unwrap().json().await.unwrap();
            assert_eq!(result[expected], 1);
        }
        let meta: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(meta["caption"], "Park");
        assert_eq!(meta["future_field"], 17);
        let synced: Value = client.get(format!("{base}/api/photos/synced?album=legacy"))
            .bearer_auth(&token).send().await.unwrap().json().await.unwrap();
        let item = &synced["assets"][0];
        assert_eq!(item["city"], "Kyoto");
        assert_eq!(item["country"], "Japan");
        assert_eq!(item["location_label"], "Kyoto, Japan");
        assert_eq!(item["focal_source"], FOCAL_SOURCE_SALIENCY);
        #[cfg(unix)]
        {
            let sentinel = dir.path().join("outside.json");
            std::fs::rename(&path, &sentinel).unwrap();
            std::os::unix::fs::symlink(&sentinel, &path).unwrap();
            let result: Value = post(&payload).send().await.unwrap().json().await.unwrap();
            assert_eq!(result["skipped"], 1);
            assert!(path.is_symlink());
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn photo_upload_persists_vision_focal_headers_and_backfill_endpoint_is_idempotent() {
        let dir = tempdir().unwrap();
        let (rt, handle, _dirty) = spawn_test_server(dir.path()).await;
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();
        let tok = pair_via_qr(&handle, &client).await;
        let auth_hdr = format!("Bearer {tok}");

        // 0. /api/info advertises photo_focal capability for iOS backfill pre-flight.
        let info: Value = client
            .get(format!("{base}/api/info"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(info["capabilities"]["photo_focal"], true);

        // 1. Upload with explicit Vision focal headers (clamping out-of-range values cleanly).
        let up_vision = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "family-crop")
            .header("X-Quack-Album-Label", "Family Crop")
            .header("X-Quack-Asset-Id", "asset-face-1")
            .header("X-Quack-City", "Tel Aviv")
            .header("X-Quack-Focal-X", "0.2150")
            .header("X-Quack-Focal-Y", "0.1450")
            .header("X-Quack-Focal-Source", "vision_face")
            .body(make_png_bytes(120, 180))
            .send()
            .await
            .unwrap();
        assert_eq!(up_vision.status().as_u16(), 200);
        let up_v_json: Value = up_vision.json().await.unwrap();
        assert!((up_v_json["focal_x"].as_f64().unwrap() - 0.215).abs() < 1e-4);
        assert!((up_v_json["focal_y"].as_f64().unwrap() - 0.145).abs() < 1e-4);
        assert_eq!(up_v_json["focal_source"], "vision_face");

        // 2. Upload legacy photo WITHOUT focal headers -> falls back to Rust saliency.
        let up_legacy = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "family-crop")
            .header("X-Quack-Album-Label", "Family Crop")
            .header("X-Quack-Asset-Id", "asset-legacy-2")
            .header("X-Quack-City", "Haifa")
            .header("X-Quack-Caption", "Beach Day")
            .body(make_png_bytes(180, 120))
            .send()
            .await
            .unwrap();
        assert_eq!(up_legacy.status().as_u16(), 200);
        let up_l_json: Value = up_legacy.json().await.unwrap();
        assert_eq!(up_l_json["focal_source"], "saliency");
        let legacy_file = up_l_json["filename"].as_str().unwrap().to_string();

        // 3. Upload with NaN focal header -> safely falls back to Rust saliency.
        let up_nan = client
            .post(format!("{base}/api/photos/upload"))
            .header("Authorization", &auth_hdr)
            .header("X-Quack-Album", "family-crop")
            .header("X-Quack-Asset-Id", "asset-nan-3")
            .header("X-Quack-Focal-X", "NaN")
            .header("X-Quack-Focal-Y", "0.25")
            .body(make_png_bytes(120, 120))
            .send()
            .await
            .unwrap();
        assert_eq!(up_nan.status().as_u16(), 200);
        let up_n_json: Value = up_nan.json().await.unwrap();
        assert_eq!(up_n_json["focal_source"], "saliency");

        // 4. Unauthenticated POST /api/photos/focal rejected with 401.
        let unauth = client
            .post(format!("{base}/api/photos/focal"))
            .json(&json!({ "album": "family-crop", "updates": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // Start screensaver displaying `asset-legacy-2` at history[0] so we verify live focal
        // refresh + zero full-folder disk rescan during POST /api/photos/focal.
        let album_dir = dir
            .path()
            .join("companion_state/companion-photos/family-crop");
        let legacy_file_len = std::fs::metadata(album_dir.join(&legacy_file))
            .unwrap()
            .len();
        let legacy_guid =
            local_folder_photo_guid("companion_family-crop", &legacy_file, legacy_file_len);
        let mut active_slide = rt
            .ctx
            .screensaver
            .start(None, Some("classic"), false, "classic", "alternate")
            .unwrap()
            .expect("screensaver started");
        for _ in 0..3 {
            if active_slide.primary.guid == legacy_guid {
                break;
            }
            active_slide = rt
                .ctx
                .screensaver
                .next_slide(false, "classic")
                .expect("advance to legacy slide");
        }
        assert_eq!(active_slide.primary.guid, legacy_guid);
        assert_eq!(active_slide.primary.focal_source, "saliency");
        // Rebuild once so `asset-legacy-2` sits at history[0] (history_index = Some(0)).
        rt.ctx.screensaver.rebuild_scheduler("alternate").unwrap();
        let initial_live_motion = rt
            .ctx
            .screensaver
            .current_presentation()
            .unwrap()
            .primary
            .motion;

        // Drop an untracked JPEG directly in the folder: a full scan_sync would raise photo_count
        // to 4, whereas targeted metadata-only focal backfill leaves photo_count at 3.
        std::fs::write(
            album_dir.join("untracked_no_scan.jpg"),
            make_fake_exif_jpeg_bytes(),
        )
        .unwrap();

        // 5. Backfill legacy asset via POST /api/photos/focal without re-uploading raw JPEG.
        let backfill = client
            .post(format!("{base}/api/photos/focal"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "album": "family-crop",
                "updates": [
                    {
                        "asset_id": "asset-legacy-2",
                        "focal_x": 0.84,
                        "focal_y": 0.18,
                        "focal_source": "vision_face"
                    },
                    {
                        "asset_id": "asset-nan-3",
                        "focal_x": 0.5,
                        "focal_y": 0.5,
                        "focal_source": "evil_arbitrary_string"
                    }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(backfill.status().as_u16(), 200);
        let bf_json: Value = backfill.json().await.unwrap();
        assert_eq!(bf_json["ok"], true);
        assert_eq!(bf_json["updated"], 1);
        assert_eq!(bf_json["skipped"], 1);

        // Verify sidecar preserved existing city & caption while writing Vision focal metadata.
        let sidecar_raw = std::fs::read_to_string(
            dir.path()
                .join(format!("companion_state/companion-photos/family-crop/{legacy_file}.json")),
        )
        .unwrap();
        let sidecar: LocalPhotoMeta = serde_json::from_str(&sidecar_raw).unwrap();
        assert_eq!(sidecar.city.as_deref(), Some("Haifa"));
        assert_eq!(sidecar.caption.as_deref(), Some("Beach Day"));
        assert!((sidecar.focal_x.unwrap() - 0.84).abs() < 1e-4);
        assert!((sidecar.focal_y.unwrap() - 0.18).abs() < 1e-4);
        assert_eq!(sidecar.focal_source.as_deref(), Some("vision_face"));

        // Verify GET /api/photos/synced reflects updated focal metadata.
        let synced: Value = client
            .get(format!("{base}/api/photos/synced?album=family-crop"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let legacy_entry = synced["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["asset_id"] == "asset-legacy-2")
            .unwrap();
        assert_eq!(legacy_entry["focal_source"], "vision_face");
        assert!((legacy_entry["focal_x"].as_f64().unwrap() - 0.84).abs() < 1e-4);

        // Verify SQLite / screensaver status picked up both Vision face focal points WITHOUT
        // calling LocalFolderPhotoProvider::scan_sync (untracked_no_scan.jpg was not imported),
        // and the live active screensaver slide + history[0] updated immediately without restart.
        let status = rt
            .ctx
            .screensaver
            .status_json(&crate::state::DeviceSettings::default());
        assert_eq!(
            status["photo_count"], 3,
            "POST /api/photos/focal must update SQLite/scheduler without rescanning folder JPEGs"
        );
        assert_eq!(status["focal_coverage"]["vision_face"], 2);
        assert_eq!(status["focal_coverage"]["saliency"], 1);
        assert_eq!(status["current_slide"]["primary"]["focal_source"], "vision_face");

        let live_after = rt
            .ctx
            .screensaver
            .current_presentation()
            .expect("live slide remains current after focal backfill");
        assert_eq!(live_after.primary.guid, legacy_guid);
        assert!((live_after.primary.focal_x - 0.84).abs() < 1e-4);
        assert!((live_after.primary.focal_y - 0.18).abs() < 1e-4);
        assert_eq!(live_after.primary.focal_source, "vision_face");
        assert_ne!(live_after.primary.motion, initial_live_motion);

        let prev_after = rt
            .ctx
            .screensaver
            .prev_slide()
            .expect("prev_slide returns updated history[0]");
        assert_eq!(prev_after.primary.guid, legacy_guid);
        assert!((prev_after.primary.focal_x - 0.84).abs() < 1e-4);
        assert!((prev_after.primary.focal_y - 0.18).abs() < 1e-4);
        assert_eq!(prev_after.primary.focal_source, "vision_face");

        // 6. Repeating identical backfill is strictly idempotent (updated == 0, unchanged == 1).
        let repeat = client
            .post(format!("{base}/api/photos/focal"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "album": "family-crop",
                "updates": [{
                    "asset_id": "asset-legacy-2",
                    "focal_x": 0.84,
                    "focal_y": 0.18,
                    "focal_source": "vision_face"
                }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(repeat.status().as_u16(), 200);
        let rep_json: Value = repeat.json().await.unwrap();
        assert_eq!(rep_json["updated"], 0);
        assert_eq!(rep_json["unchanged"], 1);

        handle.shutdown();
    }

    #[tokio::test]
    async fn api_usage_state_diagnostics_and_owner_only_budget_controls() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(&state_dir)).unwrap();
        rt.ctx.api_usage.record(crate::api_usage::ApiUsageEvent::new(
            "gemini",
            "models/gemini-4-live",
            crate::api_usage::UsageModality::VoiceLive,
            crate::api_usage::TurnTokenUsage {
                input_tokens: 100_000,
                output_tokens: 50_000,
                cached_tokens: 20_000,
                audio_input_tokens: 80_000,
                audio_output_tokens: 40_000,
                text_input_tokens: 0,
                text_output_tokens: 10_000,
                image_output_tokens: 0,
            },
            4,
            0,
        ));

        let handle = start_companion_server(
            rt.clone(),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "quack-usage-test".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.local_addr().port());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // Pair Owner device.
        let owner_snap = handle.start_qr_pairing("127.0.0.1");
        let owner_code = owner_snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let owner_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": owner_code, "device_name": "Owner iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_tok = owner_claim["token"].as_str().unwrap().to_string();

        // Pair Member device (second device defaults to Member).
        let member_snap = handle.start_qr_pairing("127.0.0.1");
        let member_code = member_snap
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let member_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": member_code, "device_name": "Member iPad" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let member_tok = member_claim["token"].as_str().unwrap().to_string();

        // Only the owner can pick a generator. Exercise the same TouchUi
        // requests the real Companion uses, including the settings read-back.
        let voice = rt.ctx.settings.get().voice_provider;
        for (before, pin) in [("auto", "xai"), ("xai", "auto")] {
            let current: Value = client
                .get(format!("{base}/api/state"))
                .bearer_auth(&owner_tok)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(current["settings"]["settings"]["image_provider"], before);
            let chosen: Value = client
                .post(format!("{base}/api/tool"))
                .bearer_auth(&owner_tok)
                .json(&json!({"tool":"settings.patch","args":{"image_provider":pin}}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(chosen["ok"], true);
            let undone: Value = client
                .post(format!("{base}/api/tool"))
                .bearer_auth(&member_tok)
                .json(&json!({"tool":"settings.undo","args":{}}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(undone["ok"], true);
            let after = rt.ctx.settings.get();
            assert_eq!(json!(after.image_provider), pin);
            assert_eq!(after.voice_provider, voice);
        }

        // 1. Owner sets monthly credit budget ($10, reset day 15) via POST /api/usage/budget.
        let set_resp = client
            .post(format!("{base}/api/usage/budget"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "monthly_budget_usd": 10.0, "budget_reset_day": 15 }))
            .send()
            .await
            .unwrap();
        assert_eq!(set_resp.status().as_u16(), 200);
        let set_body: Value = set_resp.json().await.unwrap();
        assert_eq!(set_body["ok"], true);
        assert_eq!(set_body["api_usage"]["estimated"], true);
        assert_eq!(set_body["api_usage"]["monthly_budget_usd"], 10.0);
        assert_eq!(set_body["api_usage"]["budget_reset_day"], 15);
        assert!(set_body["api_usage"]["month_cost_usd"].as_f64().unwrap() > 0.0);
        assert!(set_body["api_usage"]["remaining_budget_usd"].as_f64().unwrap() < 10.0);

        // 2. Owner reads full GET /api/state and GET /api/usage; Member gets 403 on GET /api/usage
        //    and redacted `api_usage`/`ai_config`/`auth` hints on GET /api/state.
        let owner_state: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(owner_state["api_usage"]["estimated"], true);
        assert_eq!(owner_state["api_usage"]["monthly_budget_usd"], 10.0);
        assert_eq!(owner_state["api_usage"]["budget_reset_day"], 15);
        assert_eq!(owner_state["api_usage"]["month"]["turns"], 4);
        assert_eq!(owner_state["api_usage"]["by_provider"]["gemini"]["turns"], 4);
        assert_eq!(owner_state["api_usage"]["billing_alerts"]["gemini_credits_depleted"], false);

        let owner_usage = client
            .get(format!("{base}/api/usage"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(owner_usage.status().as_u16(), 200);

        let member_state: Value = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(member_state["api_usage"].is_null());
        assert!(member_state["ai_config"].is_null());

        let member_usage = client
            .get(format!("{base}/api/usage"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(member_usage.status().as_u16(), 403);

        // 3. Negative control: Member receives 403 on POST /api/usage/budget AND settings.patch budget keys.
        let denied_budget = client
            .post(format!("{base}/api/usage/budget"))
            .bearer_auth(&member_tok)
            .json(&json!({ "monthly_budget_usd": 50.0 }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied_budget.status().as_u16(), 403);

        for forbidden_args in [
            json!({ "image_provider": "xai" }),
            json!({ "image\u{200B}_provider": "openai" }),
            json!({ "monthly_budget_usd": 25.0 }),
            json!({ "monthly_budget_clear": true }),
            json!({ "budget_reset_day": 5 }),
            json!({ "monthly\u{200B}_budget_usd": 99.0 }),
        ] {
            let denied_tool = client
                .post(format!("{base}/api/tool"))
                .bearer_auth(&member_tok)
                .json(&json!({ "tool": "settings.patch", "args": forbidden_args }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                denied_tool.status().as_u16(),
                403,
                "member must be denied budget settings.patch: {forbidden_args}"
            );
        }
        assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));

        // 3b. Negative control: Member calling POST /api/tool `settings.undo` right after Owner
        // set the budget must NOT revert or clear the Owner-configured budget cap.
        let member_undo = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&member_tok)
            .json(&json!({ "tool": "settings.undo", "args": {} }))
            .send()
            .await
            .unwrap();
        let _ = member_undo.text().await;
        assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));
        assert_eq!(rt.ctx.settings.get().monthly_budget_usd, Some(10.0));
        assert_eq!(rt.ctx.settings.get().budget_reset_day, 15);

        // 4. Negative control: invalid budget values (including sub-cent 0.004 -> 0.0) return 400.
        for bad_payload in [
            json!({ "monthly_budget_usd": -5.0 }),
            json!({ "monthly_budget_usd": 0.0 }),
            json!({ "monthly_budget_usd": 0.004 }),
            json!({ "budget_reset_day": 0 }),
            json!({ "budget_reset_day": 29 }),
        ] {
            let bad = client
                .post(format!("{base}/api/usage/budget"))
                .bearer_auth(&owner_tok)
                .json(&bad_payload)
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status().as_u16(), 400, "expected 400 for {bad_payload}");
        }

        // 5. Negative control: FamilyVoice cannot modify monthly_budget_usd via settings.patch
        // or clear it via settings.undo.
        let voice_denied = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "settings.patch",
                json!({ "monthly_budget_usd": 2.0 }),
            )
            .await;
        assert!(!voice_denied.ok);
        let voice_brightness = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "settings.patch",
                json!({ "brightness": 65 }),
            )
            .await;
        assert!(voice_brightness.ok, "{}", voice_brightness.output);
        let voice_undo = rt
            .invoke(CallerPrincipal::FamilyVoice, "settings.undo", json!({}))
            .await;
        assert!(voice_undo.ok, "{}", voice_undo.output);
        assert_eq!(rt.ctx.api_usage.budget_config(), (Some(10.0), 15));
        assert_eq!(rt.ctx.settings.get().monthly_budget_usd, Some(10.0));
        assert_eq!(rt.ctx.settings.get().budget_reset_day, 15);

        // 6. device.diagnostics exposes api_usage summary.
        let diag = rt
            .invoke(CallerPrincipal::MaintainerCli, "device.diagnostics", json!({}))
            .await;
        assert!(diag.ok);
        assert_eq!(diag.output["api_usage"]["estimated"], true);
        assert_eq!(diag.output["api_usage"]["monthly_budget_usd"], 10.0);
        assert_eq!(diag.output["api_usage"]["month"]["input_tokens"], 100_000);

        // 7. Owner can clear budget cleanly via settings.patch (null) or POST /api/usage/budget.
        let clear_resp = client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "tool": "settings.patch",
                "args": { "monthly_budget_usd": null, "budget_reset_day": 1 }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(clear_resp.status().as_u16(), 200);
        assert_eq!(rt.ctx.api_usage.budget_config(), (None, 1));
        assert!(rt.ctx.api_usage.summary().remaining_budget_usd.is_none());

        handle.shutdown();
    }

    #[tokio::test]
    async fn youtube_lounge_endpoint_exposes_tv_code_and_never_leaks_lounge_token() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(&state_dir)).unwrap();

        let fixture_lt = "lounge-tok-99";
        let fixture_b64 = "demo+with/slash==";
        let creds = crate::youtube::YouTubeLoungeScreenCredentials {
            screen_id: "screen-kitchen-01".into(),
            screen_id_secret: Some(fixture_b64.into()),
            secret_negotiated: true,
            lounge_token: fixture_lt.into(),
            pairing_code: Some("123456789012".into()),
            expiration_unix_ms: Some(9_999_999_999_000),
            pairing_code_fetched_unix_ms: Some(1_760_000_000_000),
        };
        std::fs::write(
            state_dir.join("youtube-lounge.json"),
            serde_json::to_vec_pretty(&creds).unwrap(),
        )
        .unwrap();

        let handle = start_companion_server(
            rt.clone(),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "quack-lounge-test".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.local_addr().port());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. Unauthenticated caller receives 401.
        let unauth = client
            .get(format!("{base}/api/youtube/lounge"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // Pair Owner & Member devices.
        let owner_code = handle
            .start_qr_pairing("127.0.0.1")
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let owner_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": owner_code, "device_name": "Owner iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_tok = owner_claim["token"].as_str().unwrap().to_string();

        let member_code = handle
            .start_qr_pairing("127.0.0.1")
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let member_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": member_code, "device_name": "Member iPad" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let member_tok = member_claim["token"].as_str().unwrap().to_string();

        // 2. Member reads persisted fallback cleanly; lounge_token is NEVER leaked.
        let member_resp = client
            .get(format!("{base}/api/youtube/lounge"))
            .bearer_auth(&member_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(member_resp.status().as_u16(), 200);
        let raw_member = member_resp.text().await.unwrap();
        assert!(
            !raw_member.contains("lounge_token")
                && !raw_member.contains(fixture_lt)
                && !raw_member.contains("screen_id_secret")
                && !raw_member.contains(fixture_b64),
            "GET /api/youtube/lounge must NEVER leak lounge_token or screen_id_secret: {raw_member}"
        );
        let member_json: Value = serde_json::from_str(&raw_member).unwrap();
        assert_eq!(member_json["ok"], true);
        assert_eq!(member_json["dial_name"], "Kitchen");
        assert_eq!(member_json["screen_id"], "screen-kitchen-01");
        assert_eq!(member_json["pairing_code"], "123 456 789 012");
        assert_eq!(member_json["connected"], false);
        assert_eq!(member_json["health"], "connecting");

        // 3. Sustained denial surfaces unavailable health while keeping secrets private.
        rt.ctx
            .youtube
            .set_lounge_public_status(crate::youtube::YouTubeLoungePublicStatus {
                dial_name: Some("QuackKitchen".into()),
                screen_id: Some("screen-kitchen-01".into()),
                pairing_code: Some("987654321012".into()),
                connected: false,
                health: Some("unavailable".into()),
                last_error_status: Some(403),
                failure_streak: 4,
            });
        let denied_resp = client
            .get(format!("{base}/api/youtube/lounge"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(denied_resp.status().as_u16(), 200);
        let denied_json: Value = serde_json::from_str(&denied_resp.text().await.unwrap()).unwrap();
        assert_eq!(denied_json["connected"], false);
        assert_eq!(denied_json["health"], "unavailable");
        assert_eq!(denied_json["last_error_status"], 403);
        assert_eq!(denied_json["failure_streak"], 4);

        // 4. Live Lounge status update reflects dial_name, formatted code, and connected=true.
        rt.ctx
            .youtube
            .set_lounge_public_status(crate::youtube::YouTubeLoungePublicStatus {
                dial_name: Some("QuackKitchen".into()),
                screen_id: Some("screen-kitchen-01".into()),
                pairing_code: Some("987654321012".into()),
                connected: true,
                health: None,
                last_error_status: Some(403),
                failure_streak: 4,
            });
        let owner_resp = client
            .get(format!("{base}/api/youtube/lounge"))
            .bearer_auth(&owner_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(owner_resp.status().as_u16(), 200);
        let raw_owner = owner_resp.text().await.unwrap();
        assert!(
            !raw_owner.contains("lounge_token")
                && !raw_owner.contains("screen_id_secret")
                && !raw_owner.contains(fixture_b64)
        );
        let owner_json: Value = serde_json::from_str(&raw_owner).unwrap();
        assert_eq!(owner_json["ok"], true);
        assert_eq!(owner_json["dial_name"], "QuackKitchen");
        assert_eq!(owner_json["screen_id"], "screen-kitchen-01");
        assert_eq!(owner_json["pairing_code"], "987 654 321 012");
        assert_eq!(owner_json["connected"], true);
        assert_eq!(owner_json["health"], "connected");
        assert_eq!(owner_json["last_error_status"], Value::Null);
        assert_eq!(owner_json["failure_streak"], 0);

        handle.shutdown();
    }

    #[tokio::test]
    async fn youtube_play_endpoint_auth_url_parsing_kids_mode_and_owner_override() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let youtube = Arc::new(crate::youtube::YouTubeService::with_fixture());
        youtube.set_viewer_ready(true);
        let mut rt_cfg = QuackRuntimeConfig::new(&state_dir);
        rt_cfg.youtube_service = Some(youtube);
        let rt = QuackRuntime::new(rt_cfg).unwrap();

        let handle = start_companion_server(
            rt.clone(),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "quack-yt-play-test".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.local_addr().port());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. Unauthenticated caller receives 401.
        let unauth = client
            .post(format!("{base}/api/youtube/play"))
            .json(&json!({ "url": "https://youtu.be/dQw4w9WgXcQ" }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // Pair Owner & Member devices.
        let owner_code = handle
            .start_qr_pairing("127.0.0.1")
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let owner_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": owner_code, "device_name": "Owner iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_tok = owner_claim["token"].as_str().unwrap().to_string();

        let member_code = handle
            .start_qr_pairing("127.0.0.1")
            .qr_pair_url
            .unwrap()
            .split("pair=")
            .nth(1)
            .unwrap()
            .to_string();
        let member_claim: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": member_code, "device_name": "Member iPad" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let member_tok = member_claim["token"].as_str().unwrap().to_string();

        // 2. Member plays across youtu.be, watch?v=, shorts/, m.youtube.com, music.youtube.com, live/, timestamps.
        for (url, expected_id, expected_pos) in [
            ("https://youtu.be/dQw4w9WgXcQ?t=90", "dQw4w9WgXcQ", 90u64),
            ("https://www.youtube.com/watch?v=qkDuckSng01", "qkDuckSng01", 0u64),
            ("https://youtube.com/shorts/qkPasta0003", "qkPasta0003", 0u64),
            ("https://m.youtube.com/watch?v=qkHeKids004&start=42", "qkHeKids004", 42u64),
            ("https://music.youtube.com/watch?v=qkLullaby02", "qkLullaby02", 0u64),
            ("https://www.youtube.com/live/qkDuckSng01?t=1m15s", "qkDuckSng01", 75u64),
        ] {
            let resp = client
                .post(format!("{base}/api/youtube/play"))
                .bearer_auth(&member_tok)
                .json(&json!({ "url": url, "position_secs": 0 }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 200, "URL should play cleanly: {url}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["ok"], true);
            assert_eq!(body["video_id"], expected_id);
            assert_eq!(body["status"], "playing");
            assert!(!body["title"].as_str().unwrap_or("").is_empty());
            let pb = rt.ctx.youtube.playback_state();
            assert_eq!(pb.video_id.as_deref(), Some(expected_id));
            assert_eq!(pb.position_secs, expected_pos);
        }

        // Direct video_id + explicit position_secs, and search query.
        let by_id = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&member_tok)
            .json(&json!({ "video_id": "dQw4w9WgXcQ", "position_secs": 120 }))
            .send()
            .await
            .unwrap();
        assert_eq!(by_id.status().as_u16(), 200);
        assert_eq!(rt.ctx.youtube.playback_state().position_secs, 120);

        let by_query = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&member_tok)
            .json(&json!({ "query": "Five Little Ducks" }))
            .send()
            .await
            .unwrap();
        assert_eq!(by_query.status().as_u16(), 200);
        let by_query_json: Value = by_query.json().await.unwrap();
        assert_eq!(by_query_json["video_id"], "qkDuckSng01");

        // 3. Reject invalid/non-YouTube URLs and empty payloads with 400.
        for bad_payload in [
            json!({ "url": "https://example.com/watch?v=dQw4w9WgXcQ" }),
            json!({ "url": "https://notyoutube.com/watch?v=dQw4w9WgXcQ" }),
            json!({ "url": "https://youtu.be/bad" }),
            json!({ "video_id": "../evil" }),
            json!({}),
        ] {
            let bad = client
                .post(format!("{base}/api/youtube/play"))
                .bearer_auth(&member_tok)
                .json(&bad_payload)
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status().as_u16(), 400, "expected 400 for {bad_payload}");
            let bad_json: Value = bad.json().await.unwrap();
            assert_eq!(bad_json["ok"], false);
        }

        // 4. Offline native viewer returns 503.
        rt.ctx.youtube.set_viewer_ready(false);
        let offline = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&member_tok)
            .json(&json!({ "url": "https://youtu.be/dQw4w9WgXcQ" }))
            .send()
            .await
            .unwrap();
        assert_eq!(offline.status().as_u16(), 503);
        rt.ctx.youtube.set_viewer_ready(true);

        // 5. Kids Mode external-receiver block: Member is blocked (403) even for allowlisted video;
        //    Owner can override external-receiver block for allowlisted video (200).
        let enable_kids = client
            .post(format!("{base}/api/youtube/policy"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "household_allowlist": [{
                    "channel_id": "UCQuackFixture0000000002",
                    "name": "Little Pond Music"
                }],
                "room": {
                    "calm_browse": true,
                    "kids_mode_enabled": true,
                    "daily_limit_mins": 30,
                    "bedtime_start_hour": 0,
                    "bedtime_end_hour": 0,
                    "count_audio_only_towards_limit": false,
                    "allow_music_during_bedtime": false,
                    "block_external_receivers_in_kids_mode": true
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(enable_kids.status().as_u16(), 200);
        assert!(rt.ctx.youtube_policy.should_block_external_receivers());

        let member_blocked = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&member_tok)
            .json(&json!({ "url": "https://youtu.be/qkDuckSng01" }))
            .send()
            .await
            .unwrap();
        assert_eq!(member_blocked.status().as_u16(), 403);
        let member_blocked_json: Value = member_blocked.json().await.unwrap();
        assert_eq!(member_blocked_json["ok"], false);

        let owner_allowed = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "url": "https://youtu.be/qkDuckSng01" }))
            .send()
            .await
            .unwrap();
        assert_eq!(owner_allowed.status().as_u16(), 200);
        let owner_allowed_json: Value = owner_allowed.json().await.unwrap();
        assert_eq!(owner_allowed_json["ok"], true);
        assert_eq!(owner_allowed_json["video_id"], "qkDuckSng01");

        // Unallowlisted channel still respects Kids Mode allowlist even for Owner.
        let owner_unallowlisted = client
            .post(format!("{base}/api/youtube/play"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "url": "https://youtu.be/dQw4w9WgXcQ" }))
            .send()
            .await
            .unwrap();
        assert_eq!(owner_unallowlisted.status().as_u16(), 403);

        handle.shutdown();
    }

    #[test]
    fn voice_claim_admits_direct_lan_and_excludes_tailnet_and_forwarded_routes() {
        let local = "2001:db8:1::1".parse().unwrap();
        for (source, direct) in [
            ("fe80::2", true),
            ("fd00::2", true),
            ("2001:db8:1::2", true),
            ("100.64.0.2", false),
            ("fd7a:115c:a1e0::2", false),
            ("2001:db8:2::2", false),
            ("192.0.2.8", false),
        ] {
            assert_eq!(is_direct_voice_lan(source.parse().unwrap(), local, &[]), direct, "{source}");
        }
        let private = Ipv4Addr::new(10, 0, 0, 2);
        for ip in [IpAddr::V4(private), IpAddr::V6(private.to_ipv6_mapped())] {
            assert!(is_direct_voice_lan(ip, local, &[]));
        }
        let proxy = [("forwarded".to_string(), "proto=https".to_string())];
        assert!(!is_direct_voice_lan("127.0.0.1".parse().unwrap(), local, &proxy));
    }

    #[tokio::test]
    async fn voice_claim_uses_the_paired_session_and_fences_old_turns() {
        let dir = tempdir().unwrap();
        let (runtime, handle, _) = spawn_test_server(dir.path()).await;
        let client = reqwest::Client::new();
        let url = format!("http://{}/api/voice/claim", handle.local_addr());
        let first = uuid::Uuid::new_v4().to_string();
        let next = uuid::Uuid::new_v4().to_string();
        let claim = |token: &str, action: &str, turn: &str| {
            client.post(&url).bearer_auth(token).json(&json!({"action": action, "turn_id": turn}))
        };

        assert_eq!(claim("unpaired", "acquire", &first).send().await.unwrap().status(), 401);
        let phone = pair_via_qr(&handle, &client).await;
        let other = pair_via_qr(&handle, &client).await;
        let first_response = claim(&phone, "acquire", &first).send().await.unwrap();
        assert_eq!(first_response.status(), 200);
        assert_eq!(first_response.json::<Value>().await.unwrap()["granted"], true);
        assert_eq!(claim(&phone, "acquire", "bad-id").send().await.unwrap().status(), 400);
        assert_eq!(claim(&phone, "acquire", &first).header("X-Forwarded-Proto", "https")
            .send().await.unwrap().status(), 403);

        for (token, action, turn, granted) in [
            (&phone, "acquire", &first, true),
            (&phone, "renew",   &first, true),
            (&other, "release", &first, false),
            (&other, "acquire", &first, false),
            (&phone, "acquire", &next,  false),
            (&phone, "release", &first, true),
            (&phone, "acquire", &next,  true),
            (&phone, "release", &first, false),
            (&phone, "renew",   &first, false),
            (&phone, "renew",   &next,  true),
            (&phone, "release", &next,  true),
        ] {
            let reply = claim(token, action, turn).send().await.unwrap();
            assert_eq!(reply.status(), 200);
            assert_eq!(reply.json::<Value>().await.unwrap()["granted"], granted, "{action}");
        }

        let screen_turn = uuid::Uuid::new_v4().to_string();
        runtime.ctx.wake_arbitration.set_phase(crate::WakePhaseSnapshot::Speaking);
        let busy = claim(&phone, "acquire", &screen_turn).send().await.unwrap();
        assert_eq!(busy.json::<Value>().await.unwrap()["granted"], false);
        runtime.ctx.wake_arbitration.set_phase(crate::WakePhaseSnapshot::Idle);
        let idle = claim(&phone, "acquire", &screen_turn).send().await.unwrap();
        assert_eq!(idle.json::<Value>().await.unwrap()["granted"], true);
        handle.shutdown();
    }

    #[tokio::test]
    async fn mobile_sync_bundle_requires_pairing_and_returns_household_state() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut cfg = crate::tools::QuackRuntimeConfig::new(dir.path().to_path_buf());
        cfg.room = Some("Kitchen".into());
        let rt = QuackRuntime::new(cfg).unwrap();
        rt.ctx.memory.remember("Household prefers metric units", "pref", 2).unwrap();
        let handle = start_companion_server(
            Arc::clone(&rt),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "quack-kitchen".into(),
                state_dir,
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // 1. Unauthenticated requests fail closed with 401.
        let unauth_sync = client
            .get(format!("{base}/api/mobile/sync-bundle"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_sync.status().as_u16(), 401);
        // 2. Pair a mobile device via single-use QR claim.
        let snap = handle.start_qr_pairing("127.0.0.1");
        let qr_url = snap.qr_pair_url.expect("qr_pair_url");
        let code = qr_url.split("pair=").nth(1).expect("pair code in qr_pair_url");
        let claimed: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": code, "device_name": "iPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let bearer = claimed["token"].as_str().expect("bearer token");

        // 3. Authenticated sync bundle returns HouseholdShared state with zero secrets.
        let bundle_resp = client
            .get(format!("{base}/api/mobile/sync-bundle"))
            .bearer_auth(bearer)
            .send()
            .await
            .unwrap();
        assert_eq!(bundle_resp.status().as_u16(), 200);
        let bundle_text = bundle_resp.text().await.unwrap();
        assert!(!bundle_text.contains(bearer), "sync bundle must never leak bearer tokens");
        let bundle: crate::mobile_priority::MobileSyncBundle =
            serde_json::from_str(&bundle_text).unwrap();
        assert_eq!(bundle.friendly_name, "Kitchen");
        assert!(bundle
            .household_memory_facts
            .iter()
            .any(|f| f.contains("metric units")));

        handle.shutdown();
    }

    #[tokio::test]
    async fn companion_ai_endpoints_probe_save_hot_reload_and_enforce_owner_rbac() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = mock_listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path == "/health" {
                    json!({
                        "status": "ok",
                        "model": "qwen4-35b-a3b",
                        "capabilities": {"chat": true, "realtime": true, "asr": true, "tts": true},
                        "voice": {
                            "realtime_model": "orin-voice-trilingual",
                            "asr_model": "whisper-large-v3-turbo-trilingual",
                            "tts_model": "qwen3-tts-trilingual",
                            "voices": ["serena", "ryan", "aiden", "vivian"],
                            "languages": ["en", "he", "ru"]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "object": "list",
                        "data": [
                            {"id": "qwen4-35b-a3b", "meta": {"role": "chat"}},
                            {"id": "orin-voice-trilingual", "meta": {"role": "realtime"}}
                        ]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let rt = QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(state_dir.clone())).unwrap();
        let handle = start_companion_server(
            Arc::clone(&rt),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Office".into(),
                mdns_hostname: "quack-office".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Pair Owner device
        let snap = handle.start_qr_pairing("127.0.0.1");
        let code = snap.qr_pair_url.unwrap().split("pair=").nth(1).unwrap().to_string();
        let claimed: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": code, "device_name": "OwnerPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = claimed["token"].as_str().unwrap().to_string();

        // 1. Live probe against loopback mock Orin server discovers models + capabilities.
        let probe_resp: Value = client
            .post(format!("{base}/api/ai/probe"))
            .bearer_auth(&token)
            .json(&json!({
                "base_url": format!("http://{mock_addr}"),
                "allow_lan_http": true,
                "allow_loopback": true,
                "allow_tailscale": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(probe_resp["ok"], true);
        assert_eq!(probe_resp["capabilities"]["realtime"], true);
        assert_eq!(probe_resp["recommended"]["realtime"], "orin-voice-trilingual");

        // 2. Save Local Server + 1-click "voice_and_brain" preset -> hot-reloads System2Router immediately!
        let rev_before = rt.ctx.system2.config_revision();
        let save_resp: Value = client
            .post(format!("{base}/api/ai/local-server"))
            .bearer_auth(&token)
            .json(&json!({
                "base_url": format!("http://{mock_addr}"),
                "allow_lan_http": true,
                "allow_loopback": true,
                "allow_tailscale": true,
                "api_key": "test-local-bearer",
                "apply_preset": "voice_and_brain",
                "discovered_models": {
                    "realtime": "orin-voice-trilingual",
                    "chat": "qwen4-35b-a3b"
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(save_resp["ok"], true);
        assert_eq!(save_resp["settings"]["voice_provider"], "local_realtime");
        assert_eq!(save_resp["ai_config"]["local_server"]["has_api_key"], true);
        assert!(rt.ctx.system2.config_revision() > rev_before);
        assert!(
            rt.ctx
                .system2
                .active_providers_summary()
                .iter()
                .any(|(id, _)| id == "s2-primary-local_server")
        );

        // 3. GET /api/state exposes ai_config without ever leaking the saved API key.
        let state_text = client
            .get(format!("{base}/api/state"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!state_text.contains("test-local-bearer"));
        let state_val: Value = serde_json::from_str(&state_text).unwrap();
        assert_eq!(state_val["ai_config"]["system2"]["preset"], "local_server");
        assert_eq!(state_val["ai_config"]["local_realtime"]["enabled"], true);

        // 4. SSRF blocks public cleartext HTTP in /api/ai/probe.
        let blocked = client
            .post(format!("{base}/api/ai/probe"))
            .bearer_auth(&token)
            .json(&json!({
                "base_url": "http://api.example.com:8080",
                "allow_lan_http": true,
                "allow_loopback": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status().as_u16(), 400);

        mock_srv.await.unwrap();
        handle.shutdown();
    }

    #[tokio::test]
    async fn companion_logs_endpoint_enforces_owner_only_and_filters_unified_stream() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let rt = QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(state_dir.clone())).unwrap();
        let handle = start_companion_server(
            Arc::clone(&rt),
            CompanionConfig {
                bind_addr: "127.0.0.1:0".into(),
                friendly_name: "Kitchen".into(),
                mdns_hostname: "quack-kitchen".into(),
                state_dir: state_dir.clone(),
                ui_dirty: None,
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", handle.local_addr());
        let client = reqwest::Client::new();

        // Seed daemon log, voice trace, and wake telemetry.
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("provider".into(), json!("openai_codex"));
        fields.insert("reason".into(), json!("Sign in with ChatGPT is not connected"));
        let fake_secret = ["sk", "test", "secret", "must", "redact", "999999"].join("-");
        fields.insert("token".into(), json!(fake_secret));
        rt.ctx.device_logs.record_runtime_log(
            chrono::Utc::now() - chrono::Duration::minutes(2),
            crate::device_log::LogSeverity::Warn,
            "quack::core",
            Some("quack_voice_not_configured"),
            "Project Quack voice not configured (provider=openai_codex)",
            fields,
        );
        rt.ctx.device_logs.flush_sync();

        let mut tr = crate::trace::ActiveTurnTimer::start(42, 42).finish("error");
        tr.error_kind = Some("ws_timeout".into());
        tr.voice_model_id = Some("orin-voice-trilingual".into());
        rt.ctx.traces.push(tr);
        rt.ctx.traces.flush_sync();

        let mut wk = crate::trace::WakeTelemetryEvent::new("wake_detected");
        wk.wake_engine = Some("whisper_wake".into());
        wk.wake_phrase_id = Some("hey_quack".into());
        wk.score = Some(1.31);
        wk.threshold = Some(0.54);
        rt.ctx.wake_telemetry.push(wk);
        rt.ctx.wake_telemetry.flush_sync();

        // 1. Unauthenticated -> 401.
        let unauth = client.get(format!("{base}/api/logs")).send().await.unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // 2. Pair Owner (first) and Member (second).
        let snap1 = handle.start_qr_pairing("127.0.0.1");
        let code1 = snap1.qr_pair_url.unwrap().split("pair=").nth(1).unwrap().to_string();
        let owner_claimed: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": code1, "device_name": "OwnerPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner_token = owner_claimed["token"].as_str().unwrap().to_string();

        let snap2 = handle.start_qr_pairing("127.0.0.1");
        let code2 = snap2.qr_pair_url.unwrap().split("pair=").nth(1).unwrap().to_string();
        let member_claimed: Value = client
            .post(format!("{base}/api/pair/claim"))
            .header("X-Quack-Client", "ios-native")
            .json(&json!({ "code": code2, "device_name": "MemberPhone" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let member_token = member_claimed["token"].as_str().unwrap().to_string();

        // Member is blocked (403 Forbidden).
        let member_resp = client
            .get(format!("{base}/api/logs"))
            .bearer_auth(&member_token)
            .send()
            .await
            .unwrap();
        assert_eq!(member_resp.status().as_u16(), 403);

        // 3. Owner gets full unified stream with secret scrubbing & accurate counts.
        let raw_text = client
            .get(format!("{base}/api/logs?timeframe=24h"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!raw_text.contains(&fake_secret));
        let body: Value = serde_json::from_str(&raw_text).unwrap();
        assert_eq!(body["unit_name"], "Kitchen");
        assert_eq!(body["total_matched"], 3);
        assert_eq!(body["counts"]["by_type"]["log"], 1);
        assert_eq!(body["counts"]["by_type"]["trace"], 1);
        assert_eq!(body["counts"]["by_type"]["wake"], 1);
        assert_eq!(body["counts"]["by_severity"]["error"], 1);
        assert_eq!(body["counts"]["by_severity"]["warn"], 1);

        // 4. Filter by severity=warn_plus (and comma list error,warn) returns both error trace and warn log (2 items).
        let filtered: Value = client
            .get(format!("{base}/api/logs?severity=warn_plus&timeframe=1h"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(filtered["total_matched"], 2);

        let filtered_csv: Value = client
            .get(format!("{base}/api/logs?severity=error,warn&timeframe=1h"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(filtered_csv["total_matched"], 2);

        // 5. Filter by type=trace returns only the trace.
        let traces_only: Value = client
            .get(format!("{base}/api/logs?type=trace&timeframe=1h"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(traces_only["total_matched"], 1);
        assert_eq!(traces_only["items"][0]["type"], "trace");
        assert_eq!(traces_only["items"][0]["details"]["turn_id"], 42);

        handle.shutdown();
    }
}
