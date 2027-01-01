// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Linked Units, Multi-Home Family Link, Shared Family Events & Calm Notes (`DECISIONS.md`).
//!
//! Provides:
//! - Explicit two-scope trust isolation (`SameHome` vs `FamilyHome`).
//! - Mutual fail-closed invite handshake (`create_invite`, `accept_invite`, `join_peer`) with
//!   128-bit CSPRNG invites, 256-bit CSPRNG per-peer tokens, SHA-256 incoming token storage, and
//!   constant-time verification (`ring::constant_time::verify_slices_are_equal`).
//! - Strict URL & SSRF validation (`redirect::Policy::none()`, no credentials/control chars, no
//!   unspecified/link-local/multicast IPs, HTTPS enforced for `FamilyHome`), bounded HTTP reads.
//! - Multi-source Family Events, Birthdays & Anniversaries (manual, Companion calendar sync, and
//!   linked peer pull sync) with leap-year-safe countdowns (`Feb 29 -> Feb 28`).
//! - Short-lived Family Notes (`<= 140` chars, `1..=72 h` expiry, tap-to-dismiss).
//! - Opt-in shared album feed & peer photo pull sync into `ScreensaverService` (`linked_<peer_id>`).

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::backup::{
    backup_sidecar_path, write_file_atomic_durable, write_file_atomic_durable_with_bak,
};
use crate::calendar_ical::NextCalendarEvent;
use crate::home_ha::StoredHaAuth;
use crate::mobile_priority::{PeerWakeBid, PeerWakeBidDecision, WakeArbitrationTracker};
use crate::policy::sanitize_text;
use crate::screensaver::{
    DEFAULT_MAX_LONG_EDGE, LocalPhotoMeta, ScreensaverService, process_and_strip_photo,
    sanitize_focal_coord, sanitize_focal_source,
};
use crate::state::{FocusMode, SoundPackEntry, SoundPackTomlManifest};
use crate::voice::ensure_rustls_crypto_provider;

pub const WAKE_ELECTION_TIMEOUT: Duration = Duration::from_millis(180);
const LINKED_UNITS_FILE: &str = "linked-units.json";
const FAMILY_EVENTS_FILE: &str = "family-events.json";
const LINKED_PHOTOS_DIR: &str = "linked-photos";
const COMPANION_PHOTOS_DIR: &str = "companion-photos";

const DEFAULT_INVITE_TTL_SECS: u64 = 300;
const MAX_INVITE_TTL_SECS: u64 = 3600;
const MAX_PENDING_INVITES: usize = 16;
const INVITE_FAILURE_WINDOW_SECS: u64 = 60;
const MAX_INVITE_FAILURES_PER_WINDOW: usize = 5;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FEED_BYTES: usize = 1024 * 1024;
const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;
const MAX_PACK_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_SYNC_SOUND_PACKS: usize = 128;
const MAX_SYNC_PACK_FILES: usize = 32;
const MAX_SYNC_PACK_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SYNC_PACK_TOTAL_BYTES: u64 = 48 * 1024 * 1024;
const MAX_SYNC_SESSION_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SYNC_PACK_REL_DEPTH: usize = 3;
const MAX_NOTE_CHARS: usize = 140;
const DEFAULT_NOTE_TTL_HOURS: u64 = 24;
const MAX_ACTIVE_NOTES: usize = 32;

/// Intentional multi-unit sync boundary between household-shared state and room/device-local state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncScope {
    /// Shared across units in the same household (`LinkScope::SameHome`).
    HouseholdShared,
    /// Strictly bound to one physical unit/room; never synced across rooms or overwritten on
    /// new-room restore.
    DeviceLocal,
}

/// Deterministically classify a settings key (`settings.json` / `settings.toml` / logical sync
/// domain) into [`SyncScope::HouseholdShared`] or [`SyncScope::DeviceLocal`].
///
/// Fails closed to [`SyncScope::DeviceLocal`] for unknown keys so new room-local controls never
/// silently overwrite another room's display, comfort, or receiver identity.
pub fn classify_setting_key(key: &str) -> SyncScope {
    let norm = key.trim().to_ascii_lowercase().replace('-', "_");
    if norm.is_empty() || norm.starts_with("presence_") || norm.starts_with("morning_weather_") {
        return SyncScope::DeviceLocal;
    }
    match norm.as_str() {
        // Strictly room/device-local identity, home face, comfort, and local scheduling.
        "clock_face"
        | "accent"
        | "clock_scale"
        | "launcher"
        | "active_app"
        | "revision"
        | "volume"
        | "brightness"
        | "idle_brightness"
        | "muted"
        | "mic_muted"
        | "night_mode"
        | "night"
        | "orientation"
        | "orientation_mode"
        | "rotation"
        | "screensaver_enabled"
        | "screensaver_style"
        | "screensaver_idle_seconds"
        | "screensaver_slide_seconds"
        | "screensaver_album_mix"
        | "screensaver_show_clock"
        | "screensaver_show_caption"
        | "screensaver_on_this_day"
        | "device_name"
        | "room_name"
        | "unit_name"
        | "satellite_name"
        | "airplay_name"
        | "wake_sensitivity"
        | "wake_chime"
        | "thinking_chime"
        | "conversation_end_chime"
        | "casa_home_button"
        | "alarms"
        | "timers" => SyncScope::DeviceLocal,

        // Household-shared voice, language, Focus (opt-in), weather location, and media catalogs.
        "focus_mode"
        | "locale"
        | "spoken_languages"
        | "ui_language"
        | "follow_spoken_language"
        | "language"
        | "rtl_enabled"
        | "speech_pace"
        | "active_character_id"
        | "lead_character_id"
        | "disabled_characters"
        | "character_visible"
        | "custom_family_group"
        | "character_order"
        | "character_heights_cm"
        | "wake_word"
        | "active_wake_words"
        | "custom_wake_phrases"
        | "weather_location_name"
        | "weather_latitude"
        | "weather_longitude"
        | "weather_fahrenheit"
        | "ha_url"
        | "generated_sound_packs"
        | "sound_packs"
        | "dynamic_albums"
        | "companion_photos"
        | "ai_auth"
        | "family_events"
        | "ha_setup"
        | "music_accounts"
        | "byoc_characters" => SyncScope::HouseholdShared,

        // Fail closed: unknown keys stay device-local until explicitly opted into household sync.
        _ => SyncScope::DeviceLocal,
    }
}

/// Deterministically classify a relative state file or directory path under `state_dir`.
///
/// Accepts paths with or without a leading `state/` prefix. Fails closed to
/// [`SyncScope::DeviceLocal`] for unknown artifacts or path-traversal inputs.
pub fn classify_state_file(rel_path: &str) -> SyncScope {
    let mut normalized = rel_path.trim().replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    let normalized = normalized.trim_start_matches('/').trim_end_matches('/');
    let normalized = normalized.strip_prefix("state/").unwrap_or(normalized);
    let lower = normalized.to_ascii_lowercase();
    if lower.is_empty()
        || lower
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return SyncScope::DeviceLocal;
    }

    if lower == "airplay"
        || lower.starts_with("airplay/")
        || lower == "music-pinned"
        || lower.starts_with("music-pinned/")
        || matches!(
            lower.as_str(),
            "companion-sessions.json"
                | "backup-recovery.key"
                | "backup-pull-token.json"
                | "backup-meta.json"
                | "speaker-profiles.json"
                | "speaker-music-prefs.json"
                | "voice-notebook.json"
                | "voice-learning-consent"
                | "timers.json"
                | "agent-timers.json"
                | "alarms.json"
                | "linked-units.json"
                | "settings.json"
                | "settings.toml"
                | "voice-traces.jsonl"
                | "wake-telemetry.jsonl"
                | "device-logs.jsonl"
                | "camera-disabled"
                | "youtube-policy.json"
                | "youtube-history.json"
                | "youtube-visitor.json"
                | "youtube-clients.json"
        )
    {
        return SyncScope::DeviceLocal;
    }

    if matches!(
        lower.as_str(),
        "dynamic-albums.json"
            | "screensaver-albums.json"
            | "companion-photos"
            | "ai-auth.json"
            | "ai-config.json"
            | "family-events.json"
            | "generated_sound_packs"
            | "ha-setup.json"
            | "ha-auth.json"
            | "music-accounts.json"
            | "cameras.db"
            | "prompts"
            | "wake"
            | "wake_models"
            | "packs"
    ) || lower.starts_with("companion-photos/")
        || lower.starts_with("prompts/")
        || lower.starts_with("wake/")
        || lower.starts_with("wake_models/")
        || lower.starts_with("packs/")
    {
        return SyncScope::HouseholdShared;
    }

    SyncScope::DeviceLocal
}

/// Trust scope for a linked Quack unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkScope {
    SameHome,
    FamilyHome,
}

impl LinkScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameHome => "same_home",
            Self::FamilyHome => "family_home",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "same_home" | "same" | "home" => Some(Self::SameHome),
            "family_home" | "family" => Some(Self::FamilyHome),
            _ => None,
        }
    }
}

/// Scoped sharing permissions negotiated for a linked peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerCapabilities {
    pub share_events: bool,
    pub share_photos: bool,
    pub share_notes: bool,
    pub sync_focus: bool,
    pub sync_sounds: bool,
    pub sync_media: bool,
}

impl Default for PeerCapabilities {
    fn default() -> Self {
        Self::for_scope(LinkScope::FamilyHome)
    }
}

impl PeerCapabilities {
    pub fn for_scope(scope: LinkScope) -> Self {
        Self {
            share_events: true,
            share_photos: true,
            share_notes: true,
            sync_focus: scope == LinkScope::SameHome,
            sync_sounds: scope == LinkScope::SameHome,
            sync_media: scope == LinkScope::SameHome,
        }
    }
}

/// Partial permission update for an existing linked peer.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PeerCapabilitiesPatch {
    pub share_events: Option<bool>,
    pub share_photos: Option<bool>,
    pub share_notes: Option<bool>,
    pub sync_focus: Option<bool>,
    #[serde(default)]
    pub sync_media: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredPeer {
    id: String,
    unit_id: String,
    name: String,
    scope: LinkScope,
    peer_url: Option<String>,
    capabilities: PeerCapabilities,
    incoming_token_sha256: String,
    outbound_token: Option<String>,
    #[serde(default)]
    ha_sync_trusted: bool,
    linked_at_unix: u64,
    last_synced_at_unix: Option<u64>,
    last_sync_error: Option<String>,
    synced_event_count: usize,
    synced_photo_count: usize,
}

impl fmt::Debug for StoredPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredPeer")
            .field("id", &self.id)
            .field("unit_id", &self.unit_id)
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("peer_url", &self.peer_url)
            .field("capabilities", &self.capabilities)
            .field("incoming_token_sha256", &"<redacted>")
            .field(
                "outbound_token",
                &self.outbound_token.as_ref().map(|_| "<redacted>"),
            )
            .field("linked_at_unix", &self.linked_at_unix)
            .field("last_synced_at_unix", &self.last_synced_at_unix)
            .field("last_sync_error", &self.last_sync_error)
            .field("synced_event_count", &self.synced_event_count)
            .field("synced_photo_count", &self.synced_photo_count)
            .finish()
    }
}

impl StoredPeer {
    fn to_summary(&self) -> LinkedPeerSummary {
        LinkedPeerSummary {
            id: self.id.clone(),
            unit_id: self.unit_id.clone(),
            name: self.name.clone(),
            scope: self.scope,
            peer_url: self.peer_url.clone(),
            capabilities: self.capabilities,
            linked_at_unix: self.linked_at_unix,
            last_synced_at_unix: self.last_synced_at_unix,
            last_sync_error: self.last_sync_error.clone(),
            synced_event_count: self.synced_event_count,
            synced_photo_count: self.synced_photo_count,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredLinkState {
    #[serde(default)]
    unit_id: String,
    #[serde(default)]
    unit_name: String,
    #[serde(default)]
    peers: Vec<StoredPeer>,
    #[serde(default)]
    shared_photo_albums: Vec<String>,
}

impl fmt::Debug for StoredLinkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredLinkState")
            .field("unit_id", &self.unit_id)
            .field("unit_name", &self.unit_name)
            .field("peers", &self.peers)
            .field("shared_photo_albums", &self.shared_photo_albums)
            .finish()
    }
}

/// Redacted public view of a linked unit safe for UI, API, and MCP responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedPeerSummary {
    pub id: String,
    pub unit_id: String,
    pub name: String,
    pub scope: LinkScope,
    pub peer_url: Option<String>,
    pub capabilities: PeerCapabilities,
    pub linked_at_unix: u64,
    pub last_synced_at_unix: Option<u64>,
    pub last_sync_error: Option<String>,
    pub synced_event_count: usize,
    pub synced_photo_count: usize,
}

/// Verified caller identity for an incoming `/api/link/*` peer request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticatedPeer {
    pub peer_id: String,
    pub unit_id: String,
    pub name: String,
    pub scope: LinkScope,
    pub capabilities: PeerCapabilities,
}

/// Single-use invite issued by `create_invite`.
#[derive(Clone, Serialize, Deserialize)]
pub struct LinkInviteView {
    pub code: String,
    pub scope: LinkScope,
    pub unit_id: String,
    pub unit_name: String,
    pub expires_at_unix: u64,
    pub invite_url: Option<String>,
}

impl fmt::Debug for LinkInviteView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkInviteView")
            .field("code", &"<redacted>")
            .field("scope", &self.scope)
            .field("unit_id", &self.unit_id)
            .field("unit_name", &self.unit_name)
            .field("expires_at_unix", &self.expires_at_unix)
            .field(
                "invite_url",
                &self.invite_url.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Clone)]
struct PendingInvite {
    code_sha256: [u8; 32],
    scope: LinkScope,
    ha_sync_trusted: bool,
    expires_at_unix: u64,
}

impl fmt::Debug for PendingInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingInvite")
            .field("code_sha256", &"<redacted>")
            .field("scope", &self.scope)
            .field("expires_at_unix", &self.expires_at_unix)
            .finish()
    }
}

/// Request payload sent to `POST /api/link/accept`.
#[derive(Clone, Serialize, Deserialize)]
pub struct AcceptInviteRequest {
    pub code: String,
    pub peer_unit_id: String,
    pub peer_name: String,
    #[serde(default)]
    pub peer_url: Option<String>,
    #[serde(default)]
    pub return_token: Option<String>,
    #[serde(default)]
    pub scope: Option<LinkScope>,
}

impl fmt::Debug for AcceptInviteRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcceptInviteRequest")
            .field("code", &"<redacted>")
            .field("peer_unit_id", &self.peer_unit_id)
            .field("peer_name", &self.peer_name)
            .field("peer_url", &self.peer_url)
            .field(
                "return_token",
                &self.return_token.as_ref().map(|_| "<redacted>"),
            )
            .field("scope", &self.scope)
            .finish()
    }
}

/// Response returned by `accept_invite` / `POST /api/link/accept`.
#[derive(Clone, Serialize, Deserialize)]
pub struct AcceptInviteResponse {
    pub ok: bool,
    pub unit_id: String,
    pub unit_name: String,
    pub scope: LinkScope,
    pub capabilities: PeerCapabilities,
    pub peer_token: String,
    #[serde(default)]
    pub ha_sync_trusted: bool,
}

impl fmt::Debug for AcceptInviteResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcceptInviteResponse")
            .field("ok", &self.ok)
            .field("unit_id", &self.unit_id)
            .field("unit_name", &self.unit_name)
            .field("scope", &self.scope)
            .field("capabilities", &self.capabilities)
            .field("peer_token", &"<redacted>")
            .finish()
    }
}

/// A durable Lamport-style order for concurrent Flock HA changes, including disconnects.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) struct HaFlockRevision {
    pub(crate) timestamp_ms: u64,
    pub(crate) unit_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct HaFlockUpdate {
    pub(crate) revision: HaFlockRevision,
    // A null record is a disconnect tombstone. A missing field is malformed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) credentials: Option<StoredHaAuth>,
}

/// Lamport-style revision for Flock-wide AI subscription & voice routing sync.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct AiAuthFlockRevision {
    pub timestamp_ms: u64,
    pub unit_id: String,
}

/// One AI provider credential synced across trusted `SameHome` Flock units (redacted in `Debug`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedAiAuthEntry {
    pub credential: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    pub source: String,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    /// Unit ID that originally completed OAuth sign-in; acts as the primary single-use refresh broker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_unit_id: Option<String>,
    /// Per-provider Lamport revision for active grant ordering during Flock merges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<AiAuthFlockRevision>,
}

impl std::fmt::Debug for SyncedAiAuthEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncedAiAuthEntry")
            .field("credential", &"<redacted>")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("source", &self.source)
            .field("updated_at", &self.updated_at)
            .field("expires_at", &self.expires_at)
            .field("owner_unit_id", &self.owner_unit_id)
            .field("revision", &self.revision)
            .finish()
    }
}

/// Full household AI subscription snapshot synced over secure `SameHome` Flock links.
#[derive(Clone, Serialize, Deserialize)]
pub struct AiAuthFlockUpdate {
    pub revision: AiAuthFlockRevision,
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, SyncedAiAuthEntry>,
    /// Explicit per-provider disconnect tombstones preventing stale peers from resurrecting removed accounts.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub tombstones: std::collections::BTreeMap<String, AiAuthFlockRevision>,
    /// Independent Lamport revision for voice routing / voice name preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_prefs_revision: Option<AiAuthFlockRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xai_voice: Option<String>,
    /// Independent Lamport-versioned Local AI / Voice / System 2 configuration snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_config: Option<crate::ai_config::RuntimeAiConfig>,
}

/// Peer-to-peer single-use OAuth refresh request sent from a Flock follower to the grant owner.
#[derive(Clone, Serialize, Deserialize)]
pub struct AiAuthRefreshRequest {
    pub provider: String,
    #[serde(default)]
    pub force: bool,
    /// Access token that was rejected (e.g. HTTP 401), enabling the owner to coalesce concurrent
    /// forced retries onto a single upstream rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_access_token: Option<String>,
}

impl std::fmt::Debug for AiAuthRefreshRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiAuthRefreshRequest")
            .field("provider", &self.provider)
            .field("force", &self.force)
            .field("has_failed_access_token", &self.failed_access_token.is_some())
            .finish()
    }
}

/// Response from the grant owner after performing a coalesced single-use OAuth refresh.
#[derive(Clone, Serialize, Deserialize)]
pub struct AiAuthRefreshResponse {
    pub ok: bool,
    pub provider: String,
    pub entry: SyncedAiAuthEntry,
}

/// Category of a shared family event or milestone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FamilyEventKind {
    Birthday,
    Anniversary,
    Holiday,
    Milestone,
    Event,
}

impl FamilyEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Birthday => "birthday",
            Self::Anniversary => "anniversary",
            Self::Holiday => "holiday",
            Self::Milestone => "milestone",
            Self::Event => "event",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "birthday" => Some(Self::Birthday),
            "anniversary" => Some(Self::Anniversary),
            "holiday" => Some(Self::Holiday),
            "milestone" => Some(Self::Milestone),
            "event" => Some(Self::Event),
            _ => None,
        }
    }

    fn sort_priority(self) -> u8 {
        match self {
            Self::Birthday => 0,
            Self::Anniversary => 1,
            Self::Milestone => 2,
            Self::Holiday => 3,
            Self::Event => 4,
        }
    }
}

/// Provenance of a stored family event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FamilyEventSource {
    Manual,
    CompanionCalendar { source_label: String },
    LinkedPeer { peer_id: String, peer_name: String },
}

/// Stored family event, birthday, anniversary, or milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyEvent {
    pub id: String,
    pub title: String,
    pub kind: FamilyEventKind,
    pub month: u8,
    pub day: u8,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default = "default_true")]
    pub recurring_yearly: bool,
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub share_with_linked: bool,
    pub source: FamilyEventSource,
    pub updated_at_unix: u64,
}

const fn default_true() -> bool {
    true
}

/// Computed upcoming family event with countdown and age/years calculation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingFamilyEvent {
    pub event: FamilyEvent,
    pub days_until: u32,
    pub years_count: Option<i32>,
    pub when_label: String,
    pub is_today: bool,
}

/// Input for creating or updating a manual family event.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FamilyEventInput {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    pub kind: FamilyEventKind,
    pub month: u8,
    pub day: u8,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub recurring_yearly: Option<bool>,
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub share_with_linked: Option<bool>,
}

/// Input item for bulk Companion calendar/birthday delta sync (`POST /api/events/sync`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompanionEventInput {
    pub external_id: String,
    pub title: String,
    pub kind: FamilyEventKind,
    pub month: u8,
    pub day: u8,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub recurring_yearly: Option<bool>,
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub share_with_linked: Option<bool>,
}

/// Result summary for [`FamilyLinkService::sync_companion_events`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionEventsSyncResult {
    pub synced_count: usize,
    pub replaced_count: usize,
}

/// Short-lived calm family note / postcard received from a linked unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyNote {
    pub id: String,
    #[serde(default)]
    pub peer_id: Option<String>,
    pub from_name: String,
    pub text: String,
    pub received_at_unix: u64,
    pub expires_at_unix: u64,
    #[serde(default)]
    pub dismissed: bool,
}

/// Unified Clock glance item projected onto `device.status` and Slint clock cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockFamilyGlance {
    pub kind: String,
    pub title: String,
    pub when_label: String,
    #[serde(default)]
    pub note_id: Option<String>,
}

/// Result of syncing one linked unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSyncReport {
    pub peer_id: String,
    pub peer_name: String,
    pub ok: bool,
    pub events_synced: usize,
    pub photos_downloaded: usize,
    pub photos_removed: usize,
    #[serde(default)]
    pub peer_focus: Option<FocusMode>,
    #[serde(default)]
    pub error: Option<String>,
}

/// One verifiable file entry inside an in-home generated Sound Pack (`generated = true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedSoundPackFile {
    /// Forward-slash relative path inside `<packs_dir>/<pack_id>/`.
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Catalog entry describing one in-home generated Sound Pack (`generated = true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedSoundPackEntry {
    pub pack_id: String,
    pub title: String,
    pub generated: bool,
    /// SHA-256 digest over the sorted `(rel_path, size_bytes, sha256)` manifest entries.
    pub bundle_sha256: String,
    pub total_bytes: u64,
    pub files: Vec<GeneratedSoundPackFile>,
}

/// Scoped catalog payload exposed to `SameHome` peers with `sync_sounds == true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedSoundPackCatalog {
    pub unit_id: String,
    pub unit_name: String,
    pub packs: Vec<GeneratedSoundPackEntry>,
}

/// Result summary of pulling missing generated Sound Packs from one `SameHome` peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundPackSyncReport {
    pub peer_id: String,
    pub peer_name: String,
    pub packs_installed: Vec<String>,
    pub packs_skipped_existing: Vec<String>,
    pub packs_rejected: Vec<String>,
}

/// Metadata-only playback handoff payload sent to a `SameHome` peer with `sync_media == true`
/// (`POST /api/link/media-transfer`). Never carries expiring CDN URLs or OAuth tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicTransferPayload {
    #[serde(default)]
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub source_unit_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(default)]
    pub audio_only: bool,
}

/// Versioned household YouTube allowlist sync payload pushed to `SameHome` peers
/// (`POST /api/link/youtube-policy`). Device-local room schedules are NEVER synced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubePolicySyncPayload {
    pub revision: crate::youtube_policy::YouTubePolicyRevision,
    pub household_allowlist: Vec<crate::youtube_policy::AllowedYouTubeChannel>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredEventsState {
    #[serde(default)]
    events: Vec<FamilyEvent>,
    #[serde(default)]
    notes: Vec<FamilyNote>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FeedSharedPhoto {
    album_slug: String,
    sha256: String,
    filename: String,
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    taken_at_epoch: Option<i64>,
    #[serde(default)]
    location_label: Option<String>,
    #[serde(default)]
    people: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_y: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focal_source: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct FeedPayload {
    #[serde(default)]
    unit_name: Option<String>,
    #[serde(default)]
    events: Vec<FamilyEvent>,
    #[serde(default)]
    shared_photos: Vec<FeedSharedPhoto>,
    #[serde(default)]
    focus_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct CompanionAlbumManifest {
    #[serde(default)]
    assets: Vec<CompanionAlbumAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct CompanionAlbumAsset {
    filename: String,
    sha256: String,
}

/// Coordinator for Linked Units, Family Events/Birthdays, Shared Photos, and Calm Notes.
pub struct FamilyLinkService {
    state_dir: PathBuf,
    unit_id: String,
    allow_loopback_http_for_tests: bool,
    http: Client,
    ha_http: Client,
    link_state: Mutex<StoredLinkState>,
    events_state: Mutex<StoredEventsState>,
    pending_invites: Mutex<Vec<PendingInvite>>,
    invite_failures: Mutex<Vec<u64>>,
}

impl fmt::Debug for FamilyLinkService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let link = self.link_state.lock().unwrap();
        let events = self.events_state.lock().unwrap();
        f.debug_struct("FamilyLinkService")
            .field("state_dir", &self.state_dir)
            .field(
                "allow_loopback_http_for_tests",
                &self.allow_loopback_http_for_tests,
            )
            .field("unit_id", &link.unit_id)
            .field("unit_name", &link.unit_name)
            .field("peer_count", &link.peers.len())
            .field("shared_photo_albums", &link.shared_photo_albums)
            .field("event_count", &events.events.len())
            .field("note_count", &events.notes.len())
            .finish()
    }
}

impl FamilyLinkService {
    pub fn new(
        state_dir: PathBuf,
        unit_name: String,
        allow_loopback_http_for_tests: bool,
    ) -> Self {
        ensure_rustls_crypto_provider();
        let http = Client::builder()
            .redirect(Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()
            .expect("family link http client");

        let ha_http = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()
            .expect("family link HA client");

        let clean_default_name = sanitize_label(&unit_name, 48).unwrap_or_else(|| "Quack".into());
        let link_path = state_dir.join(LINKED_UNITS_FILE);
        let bak_path = backup_sidecar_path(&link_path).ok();
        let loaded_links = load_link_state_with_bak(&link_path);
        let link_state = match loaded_links {
            Some((mut st, from_backup)) => {
                let mut repaired = from_backup;
                if st.unit_name.trim().is_empty() {
                    st.unit_name = clean_default_name;
                    repaired = true;
                }
                if repaired
                    && let Ok(bytes) = serde_json::to_vec_pretty(&st)
                {
                    let res = if from_backup {
                        // Primary was unreadable or empty (e.g. `{}`): repair primary directly
                        // without rotating the broken primary over the good `.bak`.
                        crate::backup::write_file_atomic_durable(&link_path, &bytes, 0o600)
                    } else {
                        write_file_atomic_durable_with_bak(&link_path, &bytes, 0o600)
                    };
                    if let Err(err) = res {
                        log::warn!(
                            event = "family_link_persist_failed",
                            error = err.to_string();
                            "failed to persist repaired linked-units.json"
                        );
                    }
                }
                st
            }
            None => {
                let fresh = StoredLinkState {
                    unit_id: Uuid::new_v4().to_string(),
                    unit_name: clean_default_name,
                    peers: Vec::new(),
                    shared_photo_albums: Vec::new(),
                };
                if bak_path
                    .as_ref()
                    .is_some_and(|b| fs::symlink_metadata(b).is_ok())
                {
                    // Preserve any unreadable backup sidecar rather than writing an empty state.
                    log::warn!(
                        event = "family_link_unreadable_preserved";
                        "existing linked-units backup could not be parsed; preserving on disk"
                    );
                    fresh
                } else {
                    // Atomically create `link_path` via temp-file + `hard_link`: if another
                    // constructor raced ahead, `AlreadyExists` reads the winner's persisted file;
                    // if a corrupt primary already exists, `AlreadyExists` leaves it untouched.
                    persist_initial_link_state_exclusively(&state_dir, &link_path, fresh)
                }
            }
        };

        let events_path = state_dir.join(FAMILY_EVENTS_FILE);
        let events_state: StoredEventsState =
            load_json_with_bak(&events_path).unwrap_or_default();

        let cached_unit_id = link_state.unit_id.clone();
        Self {
            state_dir,
            unit_id: cached_unit_id,
            allow_loopback_http_for_tests,
            http,
            ha_http,
            link_state: Mutex::new(link_state),
            events_state: Mutex::new(events_state),
            pending_invites: Mutex::new(Vec::new()),
            invite_failures: Mutex::new(Vec::new()),
        }
    }

    pub fn unit_id(&self) -> String {
        self.unit_id.clone()
    }

    pub fn unit_name(&self) -> String {
        self.link_state.lock().unwrap().unit_name.clone()
    }

    pub fn set_unit_name(&self, name: &str) -> Result<String, String> {
        let clean = sanitize_label(name, 48)
            .ok_or_else(|| "unit_name cannot be empty".to_string())?;
        let mut st = self.link_state.lock().unwrap();
        st.unit_name = clean.clone();
        self.persist_link_state_locked(&st)?;
        Ok(clean)
    }

    pub fn linked_peer_count(&self) -> usize {
        self.link_state.lock().unwrap().peers.len()
    }

    pub fn list_peers_redacted(&self) -> Vec<LinkedPeerSummary> {
        self.link_state
            .lock()
            .unwrap()
            .peers
            .iter()
            .map(StoredPeer::to_summary)
            .collect()
    }

    pub fn shared_photo_albums(&self) -> Vec<String> {
        self.link_state
            .lock()
            .unwrap()
            .shared_photo_albums
            .clone()
    }

    pub fn set_shared_photo_albums(&self, slugs: Vec<String>) -> Result<Vec<String>, String> {
        let mut normalized = Vec::new();
        let mut seen = HashSet::new();
        for raw in slugs {
            let slug = validate_album_slug(&raw)?;
            if seen.insert(slug.clone()) {
                normalized.push(slug);
            }
        }
        let mut st = self.link_state.lock().unwrap();
        st.shared_photo_albums = normalized.clone();
        self.persist_link_state_locked(&st)?;
        Ok(normalized)
    }

    /// Mint a single-use 128-bit OS CSPRNG invite code.
    pub fn create_invite(
        &self,
        scope: LinkScope,
        ttl_secs: Option<u64>,
        base_url: Option<&str>,
    ) -> Result<LinkInviteView, String> {
        self.create_invite_with_transport(scope, ttl_secs, base_url, false)
    }

    pub(crate) fn create_invite_with_transport(
        &self,
        scope: LinkScope,
        ttl_secs: Option<u64>,
        base_url: Option<&str>,
        secure: bool,
    ) -> Result<LinkInviteView, String> {
        let now = now_unix_secs();
        let ttl = ttl_secs
            .unwrap_or(DEFAULT_INVITE_TTL_SECS)
            .min(MAX_INVITE_TTL_SECS);
        let expires_at_unix = now.saturating_add(ttl);

        let raw_bytes = random_bytes::<16>()?;
        let code = URL_SAFE_NO_PAD.encode(raw_bytes);
        let code_sha256: [u8; 32] = Sha256::digest(code.as_bytes()).into();

        {
            let mut invites = self.pending_invites.lock().unwrap();
            invites.retain(|inv| inv.expires_at_unix > now);
            if invites.len() >= MAX_PENDING_INVITES {
                let overflow = invites.len() + 1 - MAX_PENDING_INVITES;
                invites.drain(0..overflow);
            }
            invites.push(PendingInvite {
                code_sha256,
                scope,
                ha_sync_trusted: secure && scope == LinkScope::SameHome,
                expires_at_unix,
            });
        }

        let invite_url = match base_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(base) => {
                let validated =
                    validate_peer_url(base, scope, self.allow_loopback_http_for_tests)?;
                Some(format!(
                    "{}/?link={code}",
                    validated.as_str().trim_end_matches('/')
                ))
            }
            None => None,
        };

        let st = self.link_state.lock().unwrap();
        Ok(LinkInviteView {
            code,
            scope,
            unit_id: st.unit_id.clone(),
            unit_name: st.unit_name.clone(),
            expires_at_unix,
            invite_url,
        })
    }

    /// Verify a single-use invite code in constant time, invalidate it immediately, and establish
    /// mutual per-peer tokens.
    pub fn accept_invite(&self, req: AcceptInviteRequest) -> Result<AcceptInviteResponse, String> {
        self.accept_invite_with_transport(req, false)
    }

    pub(crate) fn accept_invite_with_transport(
        &self,
        req: AcceptInviteRequest,
        secure: bool,
    ) -> Result<AcceptInviteResponse, String> {
        let now = now_unix_secs();
        self.check_invite_rate_limit(now)?;

        let code = req.code.trim();
        if code.is_empty() {
            self.record_invite_failure(now);
            return Err("invalid or expired invite code".into());
        }
        let candidate_digest: [u8; 32] = Sha256::digest(code.as_bytes()).into();

        let matched = {
            let mut invites = self.pending_invites.lock().unwrap();
            invites.retain(|inv| inv.expires_at_unix > now);
            let mut match_idx: Option<usize> = None;
            for (idx, inv) in invites.iter().enumerate() {
                if constant_time_eq_32(&candidate_digest, &inv.code_sha256) {
                    match_idx = Some(idx);
                }
            }
            match_idx.map(|idx| invites.remove(idx))
        };

        let Some(invite) = matched else {
            self.record_invite_failure(now);
            return Err("invalid or expired invite code".into());
        };

        if let Some(requested_scope) = req.scope
            && requested_scope != invite.scope
        {
            return Err(format!(
                "invite scope mismatch: invite is {}, requested {}",
                invite.scope.as_str(),
                requested_scope.as_str()
            ));
        }

        let peer_unit_id = sanitize_identifier(&req.peer_unit_id, 64)
            .ok_or_else(|| "peer_unit_id cannot be empty".to_string())?;
        let peer_name = sanitize_label(&req.peer_name, 48)
            .ok_or_else(|| "peer_name cannot be empty".to_string())?;
        let peer_url = match req.peer_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => Some(
                validate_peer_url(url, invite.scope, self.allow_loopback_http_for_tests)?
                    .as_str()
                    .trim_end_matches('/')
                    .to_string(),
            ),
            None => None,
        };
        let outbound_token = req
            .return_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
            .map(str::to_string);

        let ha_sync_trusted = invite.ha_sync_trusted
            && secure
            && peer_url.as_deref().is_some_and(|url| self.ha_peer_url(url).is_some())
            && outbound_token.as_deref().is_some_and(is_peer_token);
        let peer_token_bytes = random_bytes::<32>()?;
        let peer_token = URL_SAFE_NO_PAD.encode(peer_token_bytes);
        let incoming_token_sha256 = sha256_hex(peer_token.as_bytes());
        let capabilities = PeerCapabilities::for_scope(invite.scope);

        let mut st = self.link_state.lock().unwrap();
        if peer_unit_id == st.unit_id {
            return Err("cannot link a unit to itself".into());
        }
        let unit_id = st.unit_id.clone();
        let unit_name = st.unit_name.clone();

        if let Some(existing) = st.peers.iter_mut().find(|p| p.unit_id == peer_unit_id) {
            existing.name = peer_name;
            existing.scope = invite.scope;
            existing.peer_url = peer_url;
            existing.capabilities = capabilities;
            existing.incoming_token_sha256 = incoming_token_sha256;
            existing.outbound_token = outbound_token;
            existing.ha_sync_trusted = ha_sync_trusted;
            existing.linked_at_unix = now;
            existing.last_sync_error = None;
        } else {
            let peer_id = unique_peer_id(&peer_unit_id, &st.peers);
            st.peers.push(StoredPeer {
                id: peer_id,
                unit_id: peer_unit_id,
                name: peer_name,
                scope: invite.scope,
                peer_url,
                capabilities,
                incoming_token_sha256,
                outbound_token,
                ha_sync_trusted,
                linked_at_unix: now,
                last_synced_at_unix: None,
                last_sync_error: None,
                synced_event_count: 0,
                synced_photo_count: 0,
            });
        }
        self.persist_link_state_locked(&st)?;

        Ok(AcceptInviteResponse {
            ok: true,
            unit_id,
            unit_name,
            scope: invite.scope,
            capabilities,
            peer_token,
            ha_sync_trusted,
        })
    }

    /// Join a remote unit using its base URL and single-use invite code (`POST /api/link/accept`).
    pub async fn join_peer(
        &self,
        peer_url: &str,
        invite_code: &str,
        self_url: Option<&str>,
        label_override: Option<&str>,
        requested_scope: Option<LinkScope>,
    ) -> Result<LinkedPeerSummary, String> {
        self.join_peer_with_transport(peer_url, invite_code, self_url, label_override, requested_scope, false).await
    }

    pub(crate) async fn join_peer_with_transport(
        &self,
        peer_url: &str,
        invite_code: &str,
        self_url: Option<&str>,
        label_override: Option<&str>,
        requested_scope: Option<LinkScope>,
        secure: bool,
    ) -> Result<LinkedPeerSummary, String> {
        let code = invite_code.trim();
        if code.is_empty() || code.chars().any(char::is_control) {
            return Err("invite_code cannot be empty".into());
        }
        let initial_scope = requested_scope.unwrap_or(LinkScope::SameHome);
        let validated_peer =
            validate_peer_url(peer_url, initial_scope, self.allow_loopback_http_for_tests)?;
        let normalized_peer_url = validated_peer.as_str().trim_end_matches('/').to_string();

        let validated_self_url = match self_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => Some(
                validate_peer_url(u, initial_scope, self.allow_loopback_http_for_tests)?
                    .as_str()
                    .trim_end_matches('/')
                    .to_string(),
            ),
            None => None,
        };

        let (self_unit_id, self_unit_name) = {
            let st = self.link_state.lock().unwrap();
            (st.unit_id.clone(), st.unit_name.clone())
        };

        let return_token = URL_SAFE_NO_PAD.encode(random_bytes::<32>()?);
        let incoming_token_sha256 = sha256_hex(return_token.as_bytes());
        let accept_req = AcceptInviteRequest {
            code: code.to_string(),
            peer_unit_id: self_unit_id.clone(),
            peer_name: self_unit_name,
            peer_url: validated_self_url.clone(),
            return_token: Some(return_token),
            scope: requested_scope,
        };

        let endpoint = format!("{normalized_peer_url}/api/link/accept");
        let ha_transport = secure
            && self.ha_peer_url(&normalized_peer_url).is_some()
            && validated_self_url.as_deref().is_some_and(|url| self.ha_peer_url(url).is_some());
        let mut request = (if ha_transport { &self.ha_http } else { &self.http }).post(endpoint);
        if ha_transport {
            request = request.header("X-Quack-HA-Link", "1");
        }
        let resp = request
            .json(&accept_req)
            .send()
            .await
            .map_err(|e| format!("join peer HTTP error: {e}"))?;
        if resp.status().is_redirection() {
            return Err("peer redirect rejected".into());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_response_capped(resp, MAX_FEED_BYTES)
                .await
                .unwrap_or_default();
            let detail = String::from_utf8_lossy(&body);
            return Err(format!(
                "peer rejected invite ({status}): {}",
                sanitize_text(detail.trim(), 160)
            ));
        }

        let bytes = read_response_capped(resp, MAX_FEED_BYTES).await?;
        let accepted: AcceptInviteResponse =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid accept response: {e}"))?;
        if !accepted.ok || accepted.peer_token.trim().is_empty() {
            return Err("peer accept response missing peer_token".into());
        }
        if let Some(req_scope) = requested_scope
            && accepted.scope != req_scope
        {
            return Err("peer returned mismatched link scope".into());
        }

        // Re-validate peer_url against the authoritative scope returned by the peer (e.g., if
        // requested_scope was None and remote returned FamilyHome, enforce HTTPS).
        validate_peer_url(
            &normalized_peer_url,
            accepted.scope,
            self.allow_loopback_http_for_tests,
        )?;
        if let Some(ref s_url) = validated_self_url {
            validate_peer_url(s_url, accepted.scope, self.allow_loopback_http_for_tests)?;
        }

        let peer_unit_id = sanitize_identifier(&accepted.unit_id, 64)
            .ok_or_else(|| "peer returned empty unit_id".to_string())?;
        if peer_unit_id == self_unit_id {
            return Err("cannot link a unit to itself".into());
        }
        let chosen_name = label_override
            .and_then(|l| sanitize_label(l, 48))
            .or_else(|| sanitize_label(&accepted.unit_name, 48))
            .unwrap_or_else(|| "Linked Unit".into());
        let ha_sync_trusted = ha_transport
            && accepted.scope == LinkScope::SameHome
            && accepted.ha_sync_trusted
            && is_peer_token(&accepted.peer_token);
        let mut caps = accepted.capabilities;
        if accepted.scope == LinkScope::FamilyHome {
            caps.sync_focus = false;
            caps.sync_sounds = false;
            caps.sync_media = false;
        }
        let now = now_unix_secs();

        let mut st = self.link_state.lock().unwrap();
        let summary = if let Some(existing) = st.peers.iter_mut().find(|p| p.unit_id == peer_unit_id) {
            existing.name = chosen_name;
            existing.scope = accepted.scope;
            existing.peer_url = Some(normalized_peer_url);
            existing.capabilities = caps;
            existing.incoming_token_sha256 = incoming_token_sha256;
            existing.outbound_token = Some(accepted.peer_token);
            existing.ha_sync_trusted = ha_sync_trusted;
            existing.linked_at_unix = now;
            existing.last_sync_error = None;
            existing.to_summary()
        } else {
            let peer_id = unique_peer_id(&peer_unit_id, &st.peers);
            let peer = StoredPeer {
                id: peer_id,
                unit_id: peer_unit_id,
                name: chosen_name,
                scope: accepted.scope,
                peer_url: Some(normalized_peer_url),
                capabilities: caps,
                incoming_token_sha256,
                outbound_token: Some(accepted.peer_token),
                ha_sync_trusted,
                linked_at_unix: now,
                last_synced_at_unix: None,
                last_sync_error: None,
                synced_event_count: 0,
                synced_photo_count: 0,
            };
            let sum = peer.to_summary();
            st.peers.push(peer);
            sum
        };
        self.persist_link_state_locked(&st)?;
        Ok(summary)
    }

    /// Authenticate an incoming `Authorization: Bearer <token>` in constant time.
    pub fn authenticate_peer_token(&self, token: &str) -> Option<AuthenticatedPeer> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate_digest: [u8; 32] = Sha256::digest(trimmed.as_bytes()).into();
        let st = self.link_state.lock().unwrap();
        let mut matched: Option<AuthenticatedPeer> = None;
        for peer in &st.peers {
            let Some(expected) = decode_hex_32(&peer.incoming_token_sha256) else {
                continue;
            };
            if constant_time_eq_32(&candidate_digest, &expected) {
                let mut caps = peer.capabilities;
                if peer.scope == LinkScope::FamilyHome {
                    caps.sync_focus = false;
                    caps.sync_sounds = false;
                    caps.sync_media = false;
                }
                matched = Some(AuthenticatedPeer {
                    peer_id: peer.id.clone(),
                    unit_id: peer.unit_id.clone(),
                    name: peer.name.clone(),
                    scope: peer.scope,
                    capabilities: caps,
                });
            }
        }
        matched
    }

    fn ha_peer_url(&self, raw: &str) -> Option<Url> {
        let url = validate_peer_url(raw, LinkScope::SameHome, self.allow_loopback_http_for_tests).ok()?;
        let loopback_test = self.allow_loopback_http_for_tests
            && url.host_str().and_then(crate::security::parse_url_host_ip)
                .is_some_and(|ip| ip.is_loopback());
        ((url.scheme() == "https" || loopback_test) && url.path() == "/").then_some(url)
    }

    pub(crate) fn can_sync_ha(&self, peer: &AuthenticatedPeer) -> bool {
        peer.scope == LinkScope::SameHome && self.link_state.lock().unwrap().peers.iter().any(|stored| {
            stored.id == peer.peer_id && stored.unit_id == peer.unit_id
                && stored.scope == LinkScope::SameHome && stored.ha_sync_trusted
        })
    }

    pub(crate) fn ha_peers(&self) -> Vec<(String, String, bool)> {
        self.link_state.lock().unwrap().peers.iter()
            .filter(|peer| peer.scope == LinkScope::SameHome)
            .map(|peer| (peer.unit_id.clone(), peer.name.clone(), peer.ha_sync_trusted))
            .collect()
    }

    pub(crate) async fn push_ha_update(&self, update: &HaFlockUpdate) -> Vec<(String, bool)> {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        let peers: Vec<_> = self.link_state.lock().unwrap().peers.iter()
            .filter(|peer| peer.scope == LinkScope::SameHome && peer.ha_sync_trusted)
            .filter_map(|peer| Some((
                peer.unit_id.clone(),
                self.ha_peer_url(peer.peer_url.as_deref()?)?,
                peer.outbound_token.clone()?,
            )))
            .collect();
        let mut pending = FuturesUnordered::new();
        for (id, base_url, token) in peers {
            let client = &self.ha_http;
            pending.push(async move {
                let url = base_url.join("api/link/ha").expect("validated peer origin");
                let delivered = client.post(url).bearer_auth(token).json(update)
                    .send().await.is_ok_and(|response| response.status() == reqwest::StatusCode::OK);
                (id, delivered)
            });
        }
        let mut reports = Vec::new();
        while let Some(report) = pending.next().await {
            reports.push(report);
        }
        reports
    }

    /// Whether a peer is trusted for secure `SameHome` AI subscription sync & refresh brokering.
    pub fn can_sync_ai_auth(&self, peer: &AuthenticatedPeer) -> bool {
        self.can_sync_ha(peer)
    }

    /// Push a versioned household AI subscription snapshot (`openai_codex`, `xai_oauth`, `gemini`,
    /// voice routing preference) to all trusted `SameHome` Flock peers (`POST /api/link/ai-auth`).
    pub async fn push_ai_auth_update(&self, update: &AiAuthFlockUpdate) -> Vec<(String, bool)> {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        let peers: Vec<_> = self
            .link_state
            .lock()
            .unwrap()
            .peers
            .iter()
            .filter(|peer| peer.scope == LinkScope::SameHome && peer.ha_sync_trusted)
            .filter_map(|peer| {
                Some((
                    peer.unit_id.clone(),
                    self.ha_peer_url(peer.peer_url.as_deref()?)?,
                    peer.outbound_token.clone()?,
                ))
            })
            .collect();
        let mut pending = FuturesUnordered::new();
        for (id, base_url, token) in peers {
            let client = &self.ha_http;
            pending.push(async move {
                let url = base_url
                    .join("api/link/ai-auth")
                    .expect("validated peer origin");
                let delivered = client
                    .post(url)
                    .bearer_auth(token)
                    .json(update)
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == reqwest::StatusCode::OK);
                (id, delivered)
            });
        }
        let mut reports = Vec::new();
        while let Some(report) = pending.next().await {
            reports.push(report);
        }
        reports
    }

    /// Ask the trusted `SameHome` peer that owns an OAuth subscription (`owner_unit_id`) to
    /// perform the single-use token refresh on behalf of the Flock (`POST /api/link/ai-auth/refresh`).
    ///
    /// Distinguishes `LocalOwner` (this unit is the owner or no trusted SameHome owner peer is
    /// linked) from `OwnerUnavailable` (a trusted owner exists, but timed out or refused) so
    /// followers NEVER concurrently consume the owner's single-use refresh token.
    pub async fn request_owner_ai_auth_refresh(
        &self,
        owner_unit_id: &str,
        provider: &str,
        force: bool,
        failed_access_token: Option<String>,
    ) -> crate::ai_auth_store::FlockRefreshOutcome<SyncedAiAuthEntry> {
        use crate::ai_auth_store::FlockRefreshOutcome;

        let owner = owner_unit_id.trim();
        if owner.is_empty() || owner == self.unit_id() {
            return FlockRefreshOutcome::LocalOwner;
        }
        let target = self
            .link_state
            .lock()
            .unwrap()
            .peers
            .iter()
            .find(|peer| {
                peer.scope == LinkScope::SameHome
                    && peer.ha_sync_trusted
                    && peer.unit_id == owner
            })
            .and_then(|peer| {
                Some((
                    self.ha_peer_url(peer.peer_url.as_deref()?)?,
                    peer.outbound_token.clone()?,
                ))
            });
        let Some((base_url, token)) = target else {
            return FlockRefreshOutcome::LocalOwner;
        };
        let url = base_url
            .join("api/link/ai-auth/refresh")
            .expect("validated peer origin");
        // Strictly exceeds the owner's 20 s upstream OAuth `/token` timeout so a slow refresh on
        // the owner never triggers a premature broker timeout on a follower.
        let resp = match self
            .ha_http
            .post(url)
            .timeout(Duration::from_secs(30))
            .bearer_auth(token)
            .json(&AiAuthRefreshRequest {
                provider: provider.to_string(),
                force,
                failed_access_token,
            })
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return FlockRefreshOutcome::OwnerUnavailable(format!(
                    "refresh broker request failed: {}",
                    e.without_url()
                ));
            }
        };
        let status = resp.status();
        if status != reqwest::StatusCode::OK {
            return FlockRefreshOutcome::OwnerUnavailable(format!(
                "refresh broker returned HTTP {}",
                status.as_u16()
            ));
        }
        let parsed: AiAuthRefreshResponse = match resp.json().await {
            Ok(p) => p,
            Err(e) => {
                return FlockRefreshOutcome::OwnerUnavailable(format!(
                    "refresh broker returned invalid JSON: {e}"
                ));
            }
        };
        if parsed.ok && parsed.provider == provider {
            FlockRefreshOutcome::Brokered(parsed.entry)
        } else {
            FlockRefreshOutcome::OwnerUnavailable("refresh broker response provider mismatch".into())
        }
    }

    /// Build a Codex OAuth refresh-brokering hook that delegates single-use rotation to the
    /// `owner_unit_id` SameHome peer without ever allowing concurrent follower rotation.
    pub fn build_codex_flock_refresh_hook(
        self: &Arc<Self>,
    ) -> crate::codex_auth::CodexFlockRefreshHook {
        let fl = Arc::clone(self);
        Arc::new(
            move |state_dir: PathBuf, force: bool, failed_access_token: Option<String>| {
                let fl = Arc::clone(&fl);
                Box::pin(async move {
                    use crate::ai_auth_store::FlockRefreshOutcome;
                    let Some(stored) = crate::codex_auth::load_codex_tokens_readonly(&state_dir)
                    else {
                        return FlockRefreshOutcome::LocalOwner;
                    };
                    let Some(owner) = stored.owner_unit_id.as_deref() else {
                        return FlockRefreshOutcome::LocalOwner;
                    };
                    match fl
                        .request_owner_ai_auth_refresh(
                            owner,
                            crate::codex_auth::CODEX_AUTH_PROVIDER_ID,
                            force,
                            failed_access_token,
                        )
                        .await
                    {
                        FlockRefreshOutcome::LocalOwner => FlockRefreshOutcome::LocalOwner,
                        FlockRefreshOutcome::OwnerUnavailable(msg) => {
                            FlockRefreshOutcome::OwnerUnavailable(msg)
                        }
                        FlockRefreshOutcome::Brokered(entry) => FlockRefreshOutcome::Brokered((
                            crate::codex_auth::CodexOAuthTokens {
                                access_token: entry.credential,
                                refresh_token: entry.refresh_token,
                                expires_at: entry.expires_at,
                                account_id: entry.account_id,
                                residency: entry.residency,
                                owner_unit_id: entry.owner_unit_id,
                            },
                            entry.revision,
                        )),
                    }
                })
            },
        )
    }

    /// Build an xAI OAuth refresh-brokering hook that delegates single-use rotation to the
    /// `owner_unit_id` SameHome peer without ever allowing concurrent follower rotation.
    pub fn build_xai_flock_refresh_hook(self: &Arc<Self>) -> crate::xai_auth::XaiFlockRefreshHook {
        let fl = Arc::clone(self);
        Arc::new(
            move |state_dir: PathBuf, force: bool, failed_access_token: Option<String>| {
                let fl = Arc::clone(&fl);
                Box::pin(async move {
                    use crate::ai_auth_store::FlockRefreshOutcome;
                    let Some(stored) = crate::xai_auth::load_xai_tokens_readonly(&state_dir) else {
                        return FlockRefreshOutcome::LocalOwner;
                    };
                    let Some(owner) = stored.owner_unit_id.as_deref() else {
                        return FlockRefreshOutcome::LocalOwner;
                    };
                    match fl
                        .request_owner_ai_auth_refresh(
                            owner,
                            crate::xai_auth::XAI_AUTH_PROVIDER_ID,
                            force,
                            failed_access_token,
                        )
                        .await
                    {
                        FlockRefreshOutcome::LocalOwner => FlockRefreshOutcome::LocalOwner,
                        FlockRefreshOutcome::OwnerUnavailable(msg) => {
                            FlockRefreshOutcome::OwnerUnavailable(msg)
                        }
                        FlockRefreshOutcome::Brokered(entry) => FlockRefreshOutcome::Brokered((
                            crate::xai_auth::XaiOAuthTokens {
                                access_token: entry.credential,
                                refresh_token: entry.refresh_token,
                                expires_at: entry.expires_at,
                                token_endpoint: entry.token_endpoint,
                                owner_unit_id: entry.owner_unit_id,
                            },
                            entry.revision,
                        )),
                    }
                })
            },
        )
    }

    /// Push a versioned household YouTube allowlist update to all `SameHome` peers
    /// (`POST /api/link/youtube-policy`), returning `(unit_id, delivered)` per peer.
    pub async fn push_youtube_policy_to_peer(
        &self,
        payload: &YouTubePolicySyncPayload,
    ) -> Vec<(String, bool)> {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        let peers: Vec<(String, Url, String)> = {
            let st = self.link_state.lock().unwrap();
            st.peers
                .iter()
                .filter(|peer| peer.scope == LinkScope::SameHome)
                .filter_map(|peer| {
                    let raw_url = peer.peer_url.as_deref()?;
                    let validated = validate_peer_url(
                        raw_url,
                        LinkScope::SameHome,
                        self.allow_loopback_http_for_tests,
                    )
                    .ok()?;
                    let token = peer.outbound_token.clone()?;
                    Some((peer.unit_id.clone(), validated, token))
                })
                .collect()
        };
        let mut pending = FuturesUnordered::new();
        for (id, base_url, token) in peers {
            let client = &self.http;
            pending.push(async move {
                let endpoint = format!(
                    "{}/api/link/youtube-policy",
                    base_url.as_str().trim_end_matches('/')
                );
                let delivered = client
                    .post(&endpoint)
                    .bearer_auth(token)
                    .json(payload)
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == reqwest::StatusCode::OK);
                (id, delivered)
            });
        }
        let mut reports = Vec::new();
        while let Some(report) = pending.next().await {
            reports.push(report);
        }
        reports
    }

    /// Update per-peer sharing capabilities (`sync_focus` is hard-blocked on `FamilyHome`).
    pub fn update_peer(
        &self,
        peer_id: &str,
        patch: PeerCapabilitiesPatch,
    ) -> Result<LinkedPeerSummary, String> {
        let mut st = self.link_state.lock().unwrap();
        let peer = st
            .peers
            .iter_mut()
            .find(|p| p.id == peer_id)
            .ok_or_else(|| format!("linked peer '{peer_id}' not found"))?;
        if peer.scope == LinkScope::FamilyHome && patch.sync_focus == Some(true) {
            return Err("sync_focus cannot be enabled on a family_home link".into());
        }
        if peer.scope == LinkScope::FamilyHome && patch.sync_media == Some(true) {
            return Err("sync_media cannot be enabled on a family_home link".into());
        }
        if let Some(v) = patch.share_events {
            peer.capabilities.share_events = v;
        }
        if let Some(v) = patch.share_photos {
            peer.capabilities.share_photos = v;
        }
        if let Some(v) = patch.share_notes {
            peer.capabilities.share_notes = v;
        }
        if let Some(v) = patch.sync_focus {
            peer.capabilities.sync_focus = if peer.scope == LinkScope::FamilyHome {
                false
            } else {
                v
            };
        }
        if let Some(v) = patch.sync_media {
            peer.capabilities.sync_media = if peer.scope == LinkScope::FamilyHome {
                false
            } else {
                v
            };
        }
        let summary = peer.to_summary();
        self.persist_link_state_locked(&st)?;
        Ok(summary)
    }

    /// Toggle `SameHome` generated Sound Pack sync for an existing linked peer
    /// (`sync_sounds` is hard-blocked on `FamilyHome`).
    pub fn update_peer_sync_sounds(
        &self,
        peer_id: &str,
        enabled: bool,
    ) -> Result<LinkedPeerSummary, String> {
        let mut st = self.link_state.lock().unwrap();
        let peer = st
            .peers
            .iter_mut()
            .find(|p| p.id == peer_id)
            .ok_or_else(|| format!("linked peer '{peer_id}' not found"))?;
        if peer.scope == LinkScope::FamilyHome && enabled {
            return Err("sync_sounds cannot be enabled on a family_home link".into());
        }
        peer.capabilities.sync_sounds = if peer.scope == LinkScope::FamilyHome {
            false
        } else {
            enabled
        };
        let summary = peer.to_summary();
        self.persist_link_state_locked(&st)?;
        Ok(summary)
    }

    /// Revoke a linked peer, purging its token, synced events, notes, and synced photo album.
    pub fn unlink_peer(
        &self,
        peer_id: &str,
        screensaver: Option<&ScreensaverService>,
    ) -> Result<bool, String> {
        let removed = {
            let mut st = self.link_state.lock().unwrap();
            let before = st.peers.len();
            st.peers.retain(|p| p.id != peer_id);
            let did_remove = st.peers.len() < before;
            if did_remove {
                self.persist_link_state_locked(&st)?;
            }
            did_remove
        };

        {
            let mut ev_st = self.events_state.lock().unwrap();
            let before_ev = ev_st.events.len();
            let before_notes = ev_st.notes.len();
            ev_st.events.retain(|ev| {
                !matches!(&ev.source, FamilyEventSource::LinkedPeer { peer_id: pid, .. } if pid == peer_id)
            });
            ev_st
                .notes
                .retain(|n| n.peer_id.as_deref() != Some(peer_id));
            if ev_st.events.len() != before_ev || ev_st.notes.len() != before_notes {
                self.persist_events_state_locked(&ev_st)?;
            }
        }

        if is_safe_peer_dir_name(peer_id) {
            let peer_photos_dir = self.state_dir.join(LINKED_PHOTOS_DIR).join(peer_id);
            if peer_photos_dir.exists() {
                let _ = fs::remove_dir_all(&peer_photos_dir);
            }
        }
        if let Some(ss) = screensaver {
            let _ = ss.remove_album(&format!("linked_{peer_id}"));
        }

        Ok(removed)
    }

    pub fn list_events(&self) -> Vec<FamilyEvent> {
        let mut events = self.events_state.lock().unwrap().events.clone();
        events.sort_by(|a, b| {
            (a.month, a.day, a.kind.sort_priority(), &a.title).cmp(&(
                b.month,
                b.day,
                b.kind.sort_priority(),
                &b.title,
            ))
        });
        events
    }

    /// Compute upcoming family events within `window_days` from `today`, handling leap-year dates
    /// (`Feb 29 -> Feb 28` in non-leap years) and computing ages/anniversary years.
    pub fn upcoming_events(
        &self,
        today: NaiveDate,
        window_days: u32,
    ) -> Vec<UpcomingFamilyEvent> {
        let ev_st = self.events_state.lock().unwrap();
        let mut out = Vec::new();
        for ev in &ev_st.events {
            let occ = if ev.recurring_yearly {
                let this_year = resolve_occurrence_date(today.year(), ev.month, ev.day);
                match this_year {
                    Some(d) if d >= today => Some(d),
                    _ => resolve_occurrence_date(today.year() + 1, ev.month, ev.day),
                }
            } else {
                ev.year
                    .and_then(|y| NaiveDate::from_ymd_opt(y, u32::from(ev.month), u32::from(ev.day)))
                    .filter(|d| *d >= today)
            };
            let Some(occ_date) = occ else {
                continue;
            };
            let diff = (occ_date - today).num_days();
            if diff < 0 || diff > i64::from(window_days) {
                continue;
            }
            let days_until = diff as u32;
            let years_count = if ev.recurring_yearly {
                ev.year
                    .and_then(|origin| (occ_date.year() > origin).then_some(occ_date.year() - origin))
            } else {
                None
            };
            let when_label = match days_until {
                0 => "Today".to_string(),
                1 => "Tomorrow".to_string(),
                2..=6 => format!("In {days_until} days"),
                _ => occ_date.format("%b %-d").to_string(),
            };
            out.push(UpcomingFamilyEvent {
                event: ev.clone(),
                days_until,
                years_count,
                when_label,
                is_today: days_until == 0,
            });
        }
        out.sort_by(|a, b| {
            a.days_until
                .cmp(&b.days_until)
                .then_with(|| a.event.kind.sort_priority().cmp(&b.event.kind.sort_priority()))
                .then_with(|| a.event.title.to_lowercase().cmp(&b.event.title.to_lowercase()))
        });
        out
    }

    pub fn add_or_update_event(&self, input: FamilyEventInput) -> Result<FamilyEvent, String> {
        let recurring_yearly = input.recurring_yearly.unwrap_or(true);
        validate_event_date(input.month, input.day, input.year, recurring_yearly)?;
        let title = sanitize_text(input.title.trim(), 120).trim().to_string();
        if title.is_empty() {
            return Err("event title cannot be empty".into());
        }
        let person = input
            .person
            .as_deref()
            .map(|p| sanitize_text(p.trim(), 64).trim().to_string())
            .filter(|p| !p.is_empty());
        let share_with_linked = input.share_with_linked.unwrap_or(false);
        let now = now_unix_secs();

        let id = input
            .id
            .as_deref()
            .and_then(|raw| sanitize_identifier(raw, 64))
            .unwrap_or_else(|| format!("ev_{}", Uuid::new_v4().simple()));

        let ev = FamilyEvent {
            id: id.clone(),
            title,
            kind: input.kind,
            month: input.month,
            day: input.day,
            year: input.year,
            recurring_yearly,
            person,
            share_with_linked,
            source: FamilyEventSource::Manual,
            updated_at_unix: now,
        };

        let mut ev_st = self.events_state.lock().unwrap();
        if let Some(slot) = ev_st.events.iter_mut().find(|e| e.id == id) {
            *slot = ev.clone();
        } else {
            ev_st.events.push(ev.clone());
        }
        self.persist_events_state_locked(&ev_st)?;
        Ok(ev)
    }

    pub fn remove_event(&self, id: &str) -> Result<bool, String> {
        let target = id.trim();
        if target.is_empty() {
            return Ok(false);
        }
        let mut ev_st = self.events_state.lock().unwrap();
        let before = ev_st.events.len();
        ev_st.events.retain(|e| e.id != target);
        let removed = ev_st.events.len() < before;
        if removed {
            self.persist_events_state_locked(&ev_st)?;
        }
        Ok(removed)
    }

    /// Bulk-replace events synced from a Companion calendar bridge while preserving Manual and
    /// LinkedPeer events.
    pub fn sync_companion_events(
        &self,
        source_label: &str,
        events: Vec<CompanionEventInput>,
    ) -> Result<CompanionEventsSyncResult, String> {
        let clean_label = sanitize_label(source_label, 48).unwrap_or_else(|| "Companion".into());
        let label_slug = sanitize_identifier(&clean_label, 24).unwrap_or_else(|| "cal".into());
        let now = now_unix_secs();

        let mut seen_ids = HashSet::new();
        let mut incoming = Vec::new();
        for item in events {
            let recurring_yearly = item.recurring_yearly.unwrap_or(true);
            if validate_event_date(item.month, item.day, item.year, recurring_yearly).is_err() {
                continue;
            }
            let title = sanitize_text(item.title.trim(), 120).trim().to_string();
            if title.is_empty() {
                continue;
            }
            let ext_id = sanitize_identifier(&item.external_id, 64)
                .unwrap_or_else(|| sha256_hex(title.as_bytes())[..16].to_string());
            let id = format!("companion:{label_slug}:{ext_id}");
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let person = item
                .person
                .as_deref()
                .map(|p| sanitize_text(p.trim(), 64).trim().to_string())
                .filter(|p| !p.is_empty());
            incoming.push(FamilyEvent {
                id,
                title,
                kind: item.kind,
                month: item.month,
                day: item.day,
                year: item.year,
                recurring_yearly,
                person,
                share_with_linked: item.share_with_linked.unwrap_or(false),
                source: FamilyEventSource::CompanionCalendar {
                    source_label: clean_label.clone(),
                },
                updated_at_unix: now,
            });
        }

        let mut ev_st = self.events_state.lock().unwrap();
        let before = ev_st.events.len();
        ev_st.events.retain(|ev| {
            !matches!(
                &ev.source,
                FamilyEventSource::CompanionCalendar { source_label: s } if s == &clean_label
            )
        });
        let replaced_count = before.saturating_sub(ev_st.events.len());
        let synced_count = incoming.len();
        ev_st.events.extend(incoming);
        self.persist_events_state_locked(&ev_st)?;

        Ok(CompanionEventsSyncResult {
            synced_count,
            replaced_count,
        })
    }

    /// List active (non-dismissed, non-expired) family notes newest first.
    pub fn list_notes(&self, now_unix: u64) -> Vec<FamilyNote> {
        let ev_st = self.events_state.lock().unwrap();
        let mut active: Vec<FamilyNote> = ev_st
            .notes
            .iter()
            .filter(|n| !n.dismissed && n.expires_at_unix > now_unix)
            .cloned()
            .collect();
        active.sort_by(|a, b| b.received_at_unix.cmp(&a.received_at_unix));
        active
    }

    /// Store a calm note sent by an authenticated linked peer (`<= 140` chars, `1..=72 h` TTL).
    pub fn receive_peer_note(
        &self,
        peer: &AuthenticatedPeer,
        text: &str,
        from_name: Option<&str>,
        ttl_hours: Option<u64>,
    ) -> Result<FamilyNote, String> {
        if !peer.capabilities.share_notes {
            return Err("peer is not permitted to send notes".into());
        }
        let clean_text = sanitize_text(text.trim(), MAX_NOTE_CHARS).trim().to_string();
        if clean_text.is_empty() {
            return Err("note text cannot be empty".into());
        }
        let sender = from_name
            .and_then(|n| sanitize_label(n, 48))
            .unwrap_or_else(|| peer.name.clone());
        let now = now_unix_secs();
        let ttl = ttl_hours.unwrap_or(DEFAULT_NOTE_TTL_HOURS).clamp(1, 72);
        let note = FamilyNote {
            id: format!("note_{}", Uuid::new_v4().simple()),
            peer_id: Some(peer.peer_id.clone()),
            from_name: sender,
            text: clean_text,
            received_at_unix: now,
            expires_at_unix: now.saturating_add(ttl.saturating_mul(3600)),
            dismissed: false,
        };

        let mut ev_st = self.events_state.lock().unwrap();
        ev_st.notes.retain(|n| !n.dismissed && n.expires_at_unix > now);
        ev_st.notes.push(note.clone());
        if ev_st.notes.len() > MAX_ACTIVE_NOTES {
            let drain_count = ev_st.notes.len() - MAX_ACTIVE_NOTES;
            ev_st.notes.drain(0..drain_count);
        }
        self.persist_events_state_locked(&ev_st)?;
        Ok(note)
    }

    pub fn dismiss_note(&self, id: &str) -> Result<bool, String> {
        let target = id.trim();
        if target.is_empty() {
            return Ok(false);
        }
        let mut ev_st = self.events_state.lock().unwrap();
        let mut changed = false;
        for note in &mut ev_st.notes {
            if note.id == target && !note.dismissed {
                note.dismissed = true;
                changed = true;
            }
        }
        if changed {
            self.persist_events_state_locked(&ev_st)?;
        }
        Ok(changed)
    }

    /// Send a short calm note to a linked peer (`POST /api/link/note`).
    pub async fn send_note_to_peer(
        &self,
        peer_id: &str,
        text: &str,
        from_name: Option<&str>,
        ttl_hours: Option<u64>,
    ) -> Result<FamilyNote, String> {
        let clean_text = sanitize_text(text.trim(), MAX_NOTE_CHARS).trim().to_string();
        if clean_text.is_empty() {
            return Err("note text cannot be empty".into());
        }
        let ttl = ttl_hours.unwrap_or(DEFAULT_NOTE_TTL_HOURS).clamp(1, 72);
        let (peer_url, outbound_token, scope, default_sender) = {
            let st = self.link_state.lock().unwrap();
            let peer = find_peer_by_id_or_name(&st.peers, peer_id)
                .ok_or_else(|| format!("linked peer '{peer_id}' not found"))?;
            if !peer.capabilities.share_notes {
                return Err(format!("notes sharing is disabled for '{}'", peer.name));
            }
            let url = peer
                .peer_url
                .clone()
                .ok_or_else(|| format!("peer '{}' has no reachable URL", peer.name))?;
            let token = peer
                .outbound_token
                .clone()
                .ok_or_else(|| format!("peer '{}' has no outbound token", peer.name))?;
            (url, token, peer.scope, st.unit_name.clone())
        };

        let validated_url =
            validate_peer_url(&peer_url, scope, self.allow_loopback_http_for_tests)?;
        let sender = from_name
            .and_then(|n| sanitize_label(n, 48))
            .unwrap_or(default_sender);
        let endpoint = format!("{}/api/link/note", validated_url.as_str().trim_end_matches('/'));
        let resp = self
            .http
            .post(&endpoint)
            .bearer_auth(&outbound_token)
            .json(&json!({
                "text": clean_text,
                "from_name": sender,
                "ttl_hours": ttl,
            }))
            .send()
            .await
            .map_err(|e| format!("send note HTTP error: {e}"))?;
        if resp.status().is_redirection() {
            return Err("peer redirect rejected".into());
        }
        if !resp.status().is_success() {
            return Err(format!("peer note endpoint returned HTTP {}", resp.status()));
        }
        let bytes = read_response_capped(resp, MAX_FEED_BYTES).await?;
        let note: FamilyNote =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse note response: {e}"))?;
        Ok(note)
    }

    /// Build the scoped feed exposed at `GET /api/link/feed` for `peer`.
    pub fn build_peer_feed(
        &self,
        peer: &AuthenticatedPeer,
        photos_root: &Path,
        current_focus: FocusMode,
    ) -> Value {
        let (unit_id, unit_name, shared_albums) = {
            let st = self.link_state.lock().unwrap();
            (
                st.unit_id.clone(),
                st.unit_name.clone(),
                st.shared_photo_albums.clone(),
            )
        };

        let events: Vec<FamilyEvent> = if peer.capabilities.share_events {
            self.events_state
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|ev| {
                    ev.share_with_linked
                        && !matches!(ev.source, FamilyEventSource::LinkedPeer { .. })
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let shared_photos: Vec<FeedSharedPhoto> = if peer.capabilities.share_photos {
            collect_shared_feed_photos(photos_root, &shared_albums)
        } else {
            Vec::new()
        };

        let focus_mode =
            (peer.scope == LinkScope::SameHome && peer.capabilities.sync_focus).then(|| {
                current_focus.as_str().to_string()
            });

        json!({
            "unit_id": unit_id,
            "unit_name": unit_name,
            "scope": peer.scope,
            "events": events,
            "shared_photos": shared_photos,
            "focus_mode": focus_mode,
        })
    }

    /// Resolve an opted-in shared companion photo file on disk with strict path traversal and
    /// capability enforcement (`GET /api/link/photo`).
    pub fn resolve_shared_photo_path(
        &self,
        peer: &AuthenticatedPeer,
        photos_root: &Path,
        album_slug: &str,
        sha256: &str,
    ) -> Result<PathBuf, String> {
        if !peer.capabilities.share_photos {
            return Err("photo sharing is disabled for this peer".into());
        }
        let slug = validate_album_slug(album_slug)?;
        let shared = {
            let st = self.link_state.lock().unwrap();
            st.shared_photo_albums.iter().any(|s| s == &slug)
        };
        if !shared {
            return Err(format!("album '{slug}' is not shared"));
        }
        if !is_sha256_hex(sha256) {
            return Err("invalid sha256 digest".into());
        }

        let root_canon = fs::canonicalize(photos_root)
            .map_err(|e| format!("canonicalize photos root: {e}"))?;
        let album_dir = photos_root.join(&slug);
        let album_meta = fs::symlink_metadata(&album_dir)
            .map_err(|_| format!("shared album '{slug}' not found"))?;
        if album_meta.file_type().is_symlink() || !album_meta.file_type().is_dir() {
            return Err("invalid shared album directory".into());
        }
        let album_canon = fs::canonicalize(&album_dir)
            .map_err(|e| format!("canonicalize album dir: {e}"))?;
        if !album_canon.starts_with(&root_canon) {
            return Err("album path escapes photos root".into());
        }

        let filename = format!("{sha256}.jpg");
        let file_path = album_canon.join(&filename);
        let file_meta = fs::symlink_metadata(&file_path)
            .map_err(|_| "shared photo not found".to_string())?;
        if file_meta.file_type().is_symlink() || !file_meta.file_type().is_file() {
            return Err("shared photo is not a regular file".into());
        }
        let file_canon = fs::canonicalize(&file_path)
            .map_err(|e| format!("canonicalize shared photo: {e}"))?;
        if !file_canon.starts_with(&album_canon) {
            return Err("photo path escapes album directory".into());
        }
        Ok(file_canon)
    }

    /// Pull events, shared photos, and (for `SameHome && sync_focus`) Focus mode from one peer.
    pub async fn sync_peer(
        &self,
        peer_id: &str,
        screensaver: &ScreensaverService,
    ) -> Result<PeerSyncReport, String> {
        let (canonical_peer_id, peer_name, scope, capabilities, peer_url, outbound_token) = {
            let st = self.link_state.lock().unwrap();
            let peer = find_peer_by_id_or_name(&st.peers, peer_id)
                .ok_or_else(|| format!("linked peer '{peer_id}' not found"))?;
            let url = peer
                .peer_url
                .clone()
                .ok_or_else(|| format!("peer '{}' has no reachable URL", peer.name))?;
            let token = peer
                .outbound_token
                .clone()
                .ok_or_else(|| format!("peer '{}' has no outbound token", peer.name))?;
            (
                peer.id.clone(),
                peer.name.clone(),
                peer.scope,
                peer.capabilities,
                url,
                token,
            )
        };

        let result = self
            .sync_peer_inner(
                &canonical_peer_id,
                &peer_name,
                scope,
                capabilities,
                &peer_url,
                &outbound_token,
                screensaver,
            )
            .await;

        let now = now_unix_secs();
        match result {
            Ok(report) => {
                let mut st = self.link_state.lock().unwrap();
                if let Some(peer) = st.peers.iter_mut().find(|p| p.id == canonical_peer_id) {
                    peer.name = report.peer_name.clone();
                    peer.last_synced_at_unix = Some(now);
                    peer.last_sync_error = None;
                    peer.synced_event_count = report.events_synced;
                    if capabilities.share_photos {
                        peer.synced_photo_count = count_peer_photos(&self.state_dir, &canonical_peer_id);
                    } else {
                        peer.synced_photo_count = 0;
                    }
                    let _ = self.persist_link_state_locked(&st);
                }
                Ok(report)
            }
            Err(err) => {
                let mut st = self.link_state.lock().unwrap();
                if let Some(peer) = st.peers.iter_mut().find(|p| p.id == canonical_peer_id) {
                    peer.last_sync_error = Some(sanitize_text(&err, 200));
                    let _ = self.persist_link_state_locked(&st);
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_peer_inner(
        &self,
        peer_id: &str,
        initial_peer_name: &str,
        scope: LinkScope,
        capabilities: PeerCapabilities,
        peer_url: &str,
        outbound_token: &str,
        screensaver: &ScreensaverService,
    ) -> Result<PeerSyncReport, String> {
        let validated =
            validate_peer_url(peer_url, scope, self.allow_loopback_http_for_tests)?;
        let base_url = validated.as_str().trim_end_matches('/');
        let feed_url = format!("{base_url}/api/link/feed");

        let resp = self
            .http
            .get(&feed_url)
            .bearer_auth(outbound_token)
            .send()
            .await
            .map_err(|e| format!("fetch peer feed: {e}"))?;
        if resp.status().is_redirection() {
            return Err("peer feed redirect rejected".into());
        }
        if !resp.status().is_success() {
            return Err(format!("peer feed HTTP {}", resp.status()));
        }
        let feed_bytes = read_response_capped(resp, MAX_FEED_BYTES).await?;
        let feed: FeedPayload =
            serde_json::from_slice(&feed_bytes).map_err(|e| format!("parse peer feed: {e}"))?;

        let peer_name = feed
            .unit_name
            .as_deref()
            .and_then(|n| sanitize_label(n, 48))
            .unwrap_or_else(|| initial_peer_name.to_string());

        let now = now_unix_secs();
        let events_synced = if capabilities.share_events {
            let mut sanitized_events = Vec::new();
            let mut seen_ids = HashSet::new();
            for ev in feed.events.into_iter().take(256) {
                if validate_event_date(ev.month, ev.day, ev.year, ev.recurring_yearly).is_err() {
                    continue;
                }
                let title = sanitize_text(ev.title.trim(), 120).trim().to_string();
                if title.is_empty() {
                    continue;
                }
                let raw_id = sanitize_identifier(&ev.id, 64)
                    .unwrap_or_else(|| sha256_hex(title.as_bytes())[..16].to_string());
                let namespaced_id = format!("peer:{peer_id}:{raw_id}");
                if !seen_ids.insert(namespaced_id.clone()) {
                    continue;
                }
                let person = ev
                    .person
                    .as_deref()
                    .map(|p| sanitize_text(p.trim(), 64).trim().to_string())
                    .filter(|p| !p.is_empty());
                sanitized_events.push(FamilyEvent {
                    id: namespaced_id,
                    title,
                    kind: ev.kind,
                    month: ev.month,
                    day: ev.day,
                    year: ev.year,
                    recurring_yearly: ev.recurring_yearly,
                    person,
                    share_with_linked: false,
                    source: FamilyEventSource::LinkedPeer {
                        peer_id: peer_id.to_string(),
                        peer_name: peer_name.clone(),
                    },
                    updated_at_unix: now,
                });
            }
            let count = sanitized_events.len();
            let mut ev_st = self.events_state.lock().unwrap();
            ev_st.events.retain(|e| {
                !matches!(&e.source, FamilyEventSource::LinkedPeer { peer_id: pid, .. } if pid == peer_id)
            });
            ev_st.events.extend(sanitized_events);
            self.persist_events_state_locked(&ev_st)?;
            count
        } else {
            let mut ev_st = self.events_state.lock().unwrap();
            let before = ev_st.events.len();
            ev_st.events.retain(|e| {
                !matches!(&e.source, FamilyEventSource::LinkedPeer { peer_id: pid, .. } if pid == peer_id)
            });
            if ev_st.events.len() != before {
                self.persist_events_state_locked(&ev_st)?;
            }
            0
        };

        let mut photos_downloaded = 0usize;
        let mut photos_removed = 0usize;
        if capabilities.share_photos && is_safe_peer_dir_name(peer_id) {
            let peer_photos_dir = self.state_dir.join(LINKED_PHOTOS_DIR).join(peer_id);
            fs::create_dir_all(&peer_photos_dir)
                .map_err(|e| format!("create linked-photos dir: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&peer_photos_dir, fs::Permissions::from_mode(0o700));
            }

            let mut expected_files = HashSet::new();
            for item in feed.shared_photos.into_iter().take(500) {
                if !is_sha256_hex(&item.sha256) {
                    continue;
                }
                let Ok(slug) = validate_album_slug(&item.album_slug) else {
                    continue;
                };
                let jpg_name = format!("{}.jpg", item.sha256);
                let meta_name = format!("{jpg_name}.json");
                expected_files.insert(jpg_name.clone());
                expected_files.insert(meta_name.clone());

                let img_path = peer_photos_dir.join(&jpg_name);
                if !img_path.is_file() {
                    let photo_url =
                        format!("{base_url}/api/link/photo?album={slug}&sha256={}", item.sha256);
                    let photo_resp = self
                        .http
                        .get(&photo_url)
                        .bearer_auth(outbound_token)
                        .send()
                        .await
                        .map_err(|e| format!("fetch shared photo: {e}"))?;
                    if photo_resp.status().is_redirection() || !photo_resp.status().is_success() {
                        continue;
                    }
                    let raw_bytes = match read_response_capped(photo_resp, MAX_PHOTO_BYTES).await {
                        Ok(b) => b,
                        Err(_) => continue,
                    };
                    let processed = match tokio::task::spawn_blocking(move || {
                        process_and_strip_photo(&raw_bytes, DEFAULT_MAX_LONG_EDGE)
                    })
                    .await
                    {
                        Ok(Ok(p)) => p,
                        _ => continue,
                    };
                    write_file_atomic_durable(&img_path, &processed.jpeg_bytes, 0o600)
                        .map_err(|e| format!("write linked photo: {e}"))?;
                    photos_downloaded += 1;
                }

                let (focal_x, focal_y, focal_source) = match (
                    item.focal_x.and_then(sanitize_focal_coord),
                    item.focal_y.and_then(sanitize_focal_coord),
                ) {
                    (Some(fx), Some(fy)) => (
                        Some(fx),
                        Some(fy),
                        sanitize_focal_source(item.focal_source.as_deref()),
                    ),
                    _ => (None, None, None),
                };
                let meta = LocalPhotoMeta {
                    location: None,
                    location_label: item
                        .location_label
                        .as_deref()
                        .map(|s| sanitize_text(s.trim(), 96))
                        .filter(|s| !s.is_empty()),
                    city: None,
                    country: None,
                    taken_at_epoch: item.taken_at_epoch.filter(|&t| t > 0),
                    caption: item
                        .caption
                        .as_deref()
                        .map(|s| sanitize_text(s.trim(), 240))
                        .filter(|s| !s.is_empty()),
                    people: item
                        .people
                        .into_iter()
                        .map(|p| sanitize_text(p.trim(), 48))
                        .filter(|p| !p.is_empty())
                        .collect(),
                    focal_x,
                    focal_y,
                    focal_source,
                };
                if let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta) {
                    let _ = write_file_atomic_durable(&peer_photos_dir.join(&meta_name), &meta_bytes, 0o600);
                }
            }

            if let Ok(entries) = fs::read_dir(&peer_photos_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Some(name) = path.file_name().and_then(|n| n.to_str())
                        && !expected_files.contains(name)
                        && path.is_file()
                        && fs::remove_file(&path).is_ok()
                        && name.ends_with(".jpg")
                    {
                        photos_removed += 1;
                    }
                }
            }

            let album_id = format!("linked_{peer_id}");
            let album_label = format!("{peer_name} Photos");
            screensaver
                .ensure_companion_local_album(&album_id, &album_label, peer_photos_dir)
                .map_err(|e| e.to_string())?;
            screensaver
                .sync_album(&album_id)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            if is_safe_peer_dir_name(peer_id) {
                let peer_photos_dir = self.state_dir.join(LINKED_PHOTOS_DIR).join(peer_id);
                if peer_photos_dir.exists() {
                    let _ = fs::remove_dir_all(&peer_photos_dir);
                }
            }
            let _ = screensaver.remove_album(&format!("linked_{peer_id}"));
        }

        let peer_focus = if scope == LinkScope::SameHome && capabilities.sync_focus {
            feed.focus_mode.as_deref().and_then(FocusMode::from_str_loose)
        } else {
            None
        };

        Ok(PeerSyncReport {
            peer_id: peer_id.to_string(),
            peer_name,
            ok: true,
            events_synced,
            photos_downloaded,
            photos_removed,
            peer_focus,
            error: None,
        })
    }

    pub async fn sync_all_peers(&self, screensaver: &ScreensaverService) -> Vec<PeerSyncReport> {
        let peers: Vec<(String, String)> = {
            let st = self.link_state.lock().unwrap();
            st.peers
                .iter()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect()
        };
        let mut reports = Vec::with_capacity(peers.len());
        for (id, name) in peers {
            match self.sync_peer(&id, screensaver).await {
                Ok(report) => reports.push(report),
                Err(err) => reports.push(PeerSyncReport {
                    peer_id: id,
                    peer_name: name,
                    ok: false,
                    events_synced: 0,
                    photos_downloaded: 0,
                    photos_removed: 0,
                    peer_focus: None,
                    error: Some(err),
                }),
            }
        }
        reports
    }

    /// Call before acquiring local admission. One deadline covers all same-home peers,
    /// including connection setup and bounded response reads. Dropping pending futures
    /// cancels outstanding requests. Only affirmative, authenticated losses suppress wake.
    pub async fn arbitrate_wake_with_peers(
        &self,
        tracker: &WakeArbitrationTracker,
        bid: &PeerWakeBid,
    ) -> bool {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        // Reserve the final 10 ms for scheduler jitter, cancellation and admission.
        let deadline = tokio::time::Instant::now() + WAKE_ELECTION_TIMEOUT - Duration::from_millis(10);
        let peers: Vec<_> = {
            // Never wait behind link persistence on the wake path.
            let Ok(state) = self.link_state.try_lock() else {
                return true;
            };
            state.peers.iter().filter(|p| p.scope == LinkScope::SameHome)
                .filter_map(|p| Some((p.unit_id.clone(), p.peer_url.clone()?, p.outbound_token.clone()?)))
                .collect()
        };
        // With no linked same-home peers (or malformed acoustic telemetry), fail open so local
        // single-display wake and active-phase recovery restarts are never dropped.
        if peers.is_empty() || !bid.valid_for(&self.unit_id) {
            return true;
        }
        if !tracker.register_local_bid(bid) {
            return false;
        }
        let mut pending = FuturesUnordered::new();
        for (id, base, token) in peers {
            pending.push(async move {
                let url = validate_peer_url(&base, LinkScope::SameHome, self.allow_loopback_http_for_tests).ok()?;
                let endpoint = format!("{}/api/link/wake-bid", url.as_str().trim_end_matches('/'));
                let response = self.ha_http.post(endpoint)
                    .timeout(WAKE_ELECTION_TIMEOUT)
                    .bearer_auth(token)
                    .json(bid)
                    .send().await.ok()?;
                if response.status() != reqwest::StatusCode::OK {
                    return None;
                }
                let bytes = read_response_capped(response, 4096).await.ok()?;
                let decision = serde_json::from_slice::<PeerWakeBidDecision>(&bytes).ok()?;
                Some((id, decision))
            });
        }
        let mut replies = 0usize;
        while let Ok(Some(result)) = tokio::time::timeout_at(deadline, pending.next()).await {
            if let Some((id, decision)) = result {
                tracker.apply_peer_decision(bid, &id, &decision);
                replies += 1;
            }
        }
        let won = tracker.local_bid_won(bid);
        log::info!(event = "wake_election", replies, won; "finished display wake election");
        won
    }

    /// Push a `FocusMode` change to all `SameHome` peers with `sync_focus == true`.
    pub async fn push_focus_to_same_home_peers(&self, mode: FocusMode) -> usize {
        let targets: Vec<(String, String)> = {
            let st = self.link_state.lock().unwrap();
            st.peers
                .iter()
                .filter(|p| p.scope == LinkScope::SameHome && p.capabilities.sync_focus)
                .filter_map(|p| {
                    Some((p.peer_url.clone()?, p.outbound_token.clone()?))
                })
                .collect()
        };

        let mut pushed = 0usize;
        for (peer_url, token) in targets {
            let Ok(validated) =
                validate_peer_url(&peer_url, LinkScope::SameHome, self.allow_loopback_http_for_tests)
            else {
                continue;
            };
            let endpoint = format!("{}/api/link/focus", validated.as_str().trim_end_matches('/'));
            if let Ok(resp) = self
                .http
                .post(&endpoint)
                .bearer_auth(&token)
                .json(&json!({ "mode": mode.as_str() }))
                .send()
                .await
                && resp.status().is_success()
            {
                pushed += 1;
            }
        }
        pushed
    }

    /// Hand off active playback metadata to one `SameHome` peer with `sync_media == true`.
    /// Fails closed before network I/O on unknown peers, `FamilyHome` links, or `sync_media == false`.
    pub async fn transfer_music_to_peer(
        &self,
        target_room_or_peer_id: &str,
        payload: &MusicTransferPayload,
    ) -> Result<LinkedPeerSummary, String> {
        let needle = target_room_or_peer_id.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err("transfer target room cannot be empty".into());
        }
        let (summary, peer_url, token) = {
            let st = self.link_state.lock().unwrap();
            let peer = st
                .peers
                .iter()
                .find(|p| {
                    p.id.eq_ignore_ascii_case(&needle)
                        || p.unit_id.eq_ignore_ascii_case(&needle)
                        || p.name.eq_ignore_ascii_case(&needle)
                })
                .ok_or_else(|| format!("linked room '{target_room_or_peer_id}' not found"))?;
            if peer.scope != LinkScope::SameHome || !peer.capabilities.sync_media {
                return Err(
                    "media transfer requires same_home scope with sync_media enabled".into(),
                );
            }
            let url = peer
                .peer_url
                .clone()
                .ok_or_else(|| format!("linked room '{}' has no reachable URL", peer.name))?;
            let tok = peer
                .outbound_token
                .clone()
                .ok_or_else(|| format!("linked room '{}' has no outbound peer token", peer.name))?;
            (peer.to_summary(), url, tok)
        };

        let validated = validate_peer_url(
            &peer_url,
            LinkScope::SameHome,
            self.allow_loopback_http_for_tests,
        )?;
        let endpoint = format!(
            "{}/api/link/media-transfer",
            validated.as_str().trim_end_matches('/')
        );
        let resp = self
            .http
            .post(&endpoint)
            .bearer_auth(&token)
            .json(payload)
            .send()
            .await
            .map_err(|e| format!("media transfer HTTP error: {e}"))?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("media transfer HTTP {code}: {body}"));
        }
        Ok(summary)
    }

    /// Compute the Clock glance card with strict Focus suppression and calm priority order:
    /// 1. `FocusMode::Sleep` -> `None`
    /// 2. Active `FamilyNote` (ONLY in `FocusMode::Off`) -> `"note"`
    /// 3. Today's `Birthday` / `Anniversary` / `Milestone` -> `"celebration"`
    /// 4. `calendar_next` -> `"calendar"`
    /// 5. Upcoming `Birthday` / `Anniversary` within 3 days -> `"celebration"`
    pub fn clock_glance(
        &self,
        now_utc: DateTime<Utc>,
        calendar_next: Option<&NextCalendarEvent>,
        focus: FocusMode,
    ) -> Option<ClockFamilyGlance> {
        if focus == FocusMode::Sleep {
            return None;
        }
        let now_unix = now_utc.timestamp().max(0) as u64;
        if focus == FocusMode::Off
            && let Some(note) = self.list_notes(now_unix).into_iter().next()
        {
            return Some(ClockFamilyGlance {
                kind: "note".to_string(),
                title: note.text,
                when_label: format!("From {}", note.from_name),
                note_id: Some(note.id),
            });
        }

        let today = now_utc.date_naive();
        let upcoming_3d = self.upcoming_events(today, 3);

        if let Some(ev) = upcoming_3d.iter().find(|u| {
            u.is_today
                && matches!(
                    u.event.kind,
                    FamilyEventKind::Birthday
                        | FamilyEventKind::Anniversary
                        | FamilyEventKind::Milestone
                )
        }) {
            return Some(ClockFamilyGlance {
                kind: "celebration".to_string(),
                title: format_celebration_title(ev),
                when_label: ev.when_label.clone(),
                note_id: None,
            });
        }

        if let Some(cal) = calendar_next {
            return Some(ClockFamilyGlance {
                kind: "calendar".to_string(),
                title: cal.title.clone(),
                when_label: cal.when_label.clone(),
                note_id: None,
            });
        }

        if let Some(ev) = upcoming_3d.iter().find(|u| {
            matches!(
                u.event.kind,
                FamilyEventKind::Birthday | FamilyEventKind::Anniversary
            )
        }) {
            return Some(ClockFamilyGlance {
                kind: "celebration".to_string(),
                title: format_celebration_title(ev),
                when_label: ev.when_label.clone(),
                note_id: None,
            });
        }

        None
    }

    /// Compact one-line summary for `# Live Device State` in `PromptAssembler`.
    pub fn prompt_summary_line(&self, today: NaiveDate, now_unix: u64) -> Option<String> {
        let linked = self.linked_peer_count();
        let notes = self.list_notes(now_unix);
        let upcoming = self.upcoming_events(today, 14);
        if linked == 0 && notes.is_empty() && upcoming.is_empty() {
            return None;
        }

        let mut parts = Vec::new();
        parts.push(format!("linked_units={linked}"));
        if !notes.is_empty() {
            parts.push(format!("active_notes={}", notes.len()));
        }
        if !upcoming.is_empty() {
            let items: Vec<String> = upcoming
                .iter()
                .take(3)
                .map(|u| format!("{} ({})", format_celebration_title(u), u.when_label))
                .collect();
            parts.push(format!("upcoming=[{}]", items.join("; ")));
        }
        Some(parts.join(" | "))
    }

    fn persist_link_state_locked(&self, st: &StoredLinkState) -> Result<(), String> {
        let path = self.state_dir.join(LINKED_UNITS_FILE);
        let bytes =
            serde_json::to_vec_pretty(st).map_err(|e| format!("serialize linked-units: {e}"))?;
        write_file_atomic_durable_with_bak(&path, &bytes, 0o600)
            .map_err(|e| format!("write linked-units.json: {e}"))
    }

    fn persist_events_state_locked(&self, st: &StoredEventsState) -> Result<(), String> {
        let path = self.state_dir.join(FAMILY_EVENTS_FILE);
        let bytes =
            serde_json::to_vec_pretty(st).map_err(|e| format!("serialize family-events: {e}"))?;
        write_file_atomic_durable_with_bak(&path, &bytes, 0o600)
            .map_err(|e| format!("write family-events.json: {e}"))
    }

    fn check_invite_rate_limit(&self, now: u64) -> Result<(), String> {
        let mut fails = self.invite_failures.lock().unwrap();
        fails.retain(|&ts| now.saturating_sub(ts) < INVITE_FAILURE_WINDOW_SECS);
        if fails.len() >= MAX_INVITE_FAILURES_PER_WINDOW {
            return Err("too many failed invite attempts; try again shortly".into());
        }
        Ok(())
    }

    fn record_invite_failure(&self, now: u64) {
        let mut fails = self.invite_failures.lock().unwrap();
        fails.retain(|&ts| now.saturating_sub(ts) < INVITE_FAILURE_WINDOW_SECS);
        fails.push(now);
    }

    /// Helper for companion photos root directory under `state_dir`.
    pub fn companion_photos_root(&self) -> PathBuf {
        self.state_dir.join(COMPANION_PHOTOS_DIR)
    }

    /// Build the scoped generated Sound Pack catalog (`generated = true` only) for an
    /// authenticated `SameHome` peer with `sync_sounds == true`.
    pub fn build_peer_sound_packs_catalog(
        &self,
        peer: &AuthenticatedPeer,
        packs_dir: &Path,
    ) -> Result<GeneratedSoundPackCatalog, String> {
        if peer.scope != LinkScope::SameHome || !peer.capabilities.sync_sounds {
            return Err(
                "generated sound pack sync requires same_home scope with sync_sounds enabled"
                    .into(),
            );
        }
        let (unit_id, unit_name) = {
            let st = self.link_state.lock().unwrap();
            (st.unit_id.clone(), st.unit_name.clone())
        };
        let packs = list_local_generated_sound_packs(packs_dir)?;
        Ok(GeneratedSoundPackCatalog {
            unit_id,
            unit_name,
            packs,
        })
    }

    /// Resolve a file inside a local `generated = true` Sound Pack for an authenticated
    /// `SameHome` peer with `sync_sounds == true`, enforcing canonical path containment,
    /// symlink rejection, and size caps.
    pub fn resolve_shared_sound_pack_file(
        &self,
        peer: &AuthenticatedPeer,
        packs_dir: &Path,
        pack_id: &str,
        rel_path: &str,
    ) -> Result<PathBuf, String> {
        if peer.scope != LinkScope::SameHome || !peer.capabilities.sync_sounds {
            return Err(
                "generated sound pack sync requires same_home scope with sync_sounds enabled"
                    .into(),
            );
        }
        let clean_id = validate_sound_pack_id(pack_id)?;
        let clean_rel = validate_sound_pack_rel_path(rel_path)?;

        let root_meta = fs::symlink_metadata(packs_dir)
            .map_err(|_| "sound packs directory not found".to_string())?;
        if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
            return Err("invalid sound packs directory".into());
        }
        let root_canon = fs::canonicalize(packs_dir)
            .map_err(|e| format!("canonicalize sound packs dir: {e}"))?;

        let pack_dir = root_canon.join(&clean_id);
        let pack_meta = fs::symlink_metadata(&pack_dir)
            .map_err(|_| format!("sound pack '{clean_id}' not found"))?;
        if pack_meta.file_type().is_symlink() || !pack_meta.file_type().is_dir() {
            return Err("invalid sound pack directory".into());
        }
        let pack_canon = fs::canonicalize(&pack_dir)
            .map_err(|e| format!("canonicalize sound pack dir: {e}"))?;
        if !pack_canon.starts_with(&root_canon) {
            return Err("sound pack path escapes packs root".into());
        }
        if read_generated_pack_title(&pack_canon)?.is_none() {
            return Err(format!("sound pack '{clean_id}' is not a generated pack"));
        }

        let mut cursor = pack_canon.clone();
        for seg in clean_rel.split('/') {
            cursor.push(seg);
            let meta = fs::symlink_metadata(&cursor)
                .map_err(|_| format!("sound pack file '{clean_rel}' not found"))?;
            if meta.file_type().is_symlink() {
                return Err("refusing symlink inside sound pack".into());
            }
        }
        let final_meta = fs::symlink_metadata(&cursor)
            .map_err(|_| format!("sound pack file '{clean_rel}' not found"))?;
        if !final_meta.file_type().is_file() {
            return Err("sound pack entry is not a regular file".into());
        }
        if final_meta.len() > MAX_SYNC_PACK_FILE_BYTES as u64 {
            return Err("sound pack file exceeds maximum sync size".into());
        }
        let file_canon = fs::canonicalize(&cursor)
            .map_err(|e| format!("canonicalize sound pack file: {e}"))?;
        if !file_canon.starts_with(&pack_canon) {
            return Err("sound pack file escapes pack directory".into());
        }
        if !crate::sound_source::file_allowed(&file_canon) {
            return Err("rejected Sound Pack recording".into());
        }
        Ok(file_canon)
    }

    /// Pull and verify missing in-home generated Sound Packs (`generated = true`) from one
    /// `SameHome` peer with `sync_sounds == true`.
    ///
    /// Enforces `LinkScope::SameHome`, URL/SSRF validation, canonical path containment, symlink
    /// rejection, per-file and per-pack size caps, bundle + per-file SHA-256 verification, and
    /// atomic directory installation.
    pub async fn sync_generated_sound_packs_from_peer(
        &self,
        peer_id: &str,
        packs_dir: &Path,
    ) -> Result<SoundPackSyncReport, String> {
        let (canonical_peer_id, peer_name, scope, capabilities, peer_url, outbound_token) = {
            let st = self.link_state.lock().unwrap();
            let peer = find_peer_by_id_or_name(&st.peers, peer_id)
                .ok_or_else(|| format!("linked peer '{peer_id}' not found"))?;
            if peer.scope != LinkScope::SameHome {
                return Err("generated sound pack sync is only allowed for same_home peers".into());
            }
            if !peer.capabilities.sync_sounds {
                return Err(format!("sound pack sync is disabled for '{}'", peer.name));
            }
            let url = peer
                .peer_url
                .clone()
                .ok_or_else(|| format!("peer '{}' has no reachable URL", peer.name))?;
            let token = peer
                .outbound_token
                .clone()
                .ok_or_else(|| format!("peer '{}' has no outbound token", peer.name))?;
            (
                peer.id.clone(),
                peer.name.clone(),
                peer.scope,
                peer.capabilities,
                url,
                token,
            )
        };
        if scope != LinkScope::SameHome || !capabilities.sync_sounds {
            return Err("generated sound pack sync is only allowed for same_home peers".into());
        }

        let validated =
            validate_peer_url(&peer_url, LinkScope::SameHome, self.allow_loopback_http_for_tests)?;
        let base_url = validated.as_str().trim_end_matches('/');
        let catalog_url = format!("{base_url}/api/link/sound-packs");

        let resp = self
            .http
            .get(&catalog_url)
            .bearer_auth(&outbound_token)
            .send()
            .await
            .map_err(|e| format!("fetch peer sound packs catalog: {e}"))?;
        if resp.status().is_redirection() {
            return Err("peer sound packs redirect rejected".into());
        }
        if !resp.status().is_success() {
            return Err(format!("peer sound packs catalog HTTP {}", resp.status()));
        }
        let catalog_bytes = read_response_capped(resp, MAX_FEED_BYTES).await?;
        let catalog: GeneratedSoundPackCatalog = serde_json::from_slice(&catalog_bytes)
            .map_err(|e| format!("parse peer sound packs catalog: {e}"))?;

        fs::create_dir_all(packs_dir).map_err(|e| format!("create packs_dir: {e}"))?;
        let packs_root_meta = fs::symlink_metadata(packs_dir)
            .map_err(|e| format!("stat packs_dir: {e}"))?;
        if packs_root_meta.file_type().is_symlink() || !packs_root_meta.file_type().is_dir() {
            return Err("packs_dir must be a real directory".into());
        }
        let packs_root_canon =
            fs::canonicalize(packs_dir).map_err(|e| format!("canonicalize packs_dir: {e}"))?;

        let mut packs_installed = Vec::new();
        let mut packs_skipped_existing = Vec::new();
        let mut packs_rejected = Vec::new();
        let mut session_bytes_downloaded = 0u64;

        for entry in catalog.packs.into_iter().take(MAX_SYNC_SOUND_PACKS) {
            if session_bytes_downloaded >= MAX_SYNC_SESSION_BYTES {
                break;
            }
            let clean_id = match validate_sound_pack_id(&entry.pack_id) {
                Ok(id) => id,
                Err(_) => {
                    packs_rejected.push(sanitize_text(entry.pack_id.trim(), 64));
                    continue;
                }
            };
            let final_dir = packs_root_canon.join(&clean_id);
            if fs::symlink_metadata(&final_dir).is_ok() {
                packs_skipped_existing.push(clean_id);
                continue;
            }

            let validated_files = match validate_catalog_sound_pack(&entry) {
                Ok(files) => files,
                Err(_) => {
                    packs_rejected.push(clean_id);
                    continue;
                }
            };

            let stage_dir = packs_root_canon.join(format!(
                ".sync-pack-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            if fs::create_dir(&stage_dir).is_err() {
                packs_rejected.push(clean_id);
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700));
            }
            let mut stage_guard = StageDirGuard::new(stage_dir.clone());
            let Ok(stage_canon) = fs::canonicalize(&stage_dir) else {
                packs_rejected.push(clean_id);
                continue;
            };

            let mut download_ok = true;
            let file_endpoint = format!("{base_url}/api/link/sound-pack-file");
            for file in &validated_files {
                if !is_allowed_synced_pack_rel_path(&file.rel_path)
                    || session_bytes_downloaded.saturating_add(file.size_bytes)
                        > MAX_SYNC_SESSION_BYTES
                {
                    download_ok = false;
                    break;
                }
                let file_resp = match self
                    .http
                    .get(&file_endpoint)
                    .query(&[
                        ("pack", clean_id.as_str()),
                        ("path", file.rel_path.as_str()),
                    ])
                    .bearer_auth(&outbound_token)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        download_ok = false;
                        break;
                    }
                };
                if file_resp.status().is_redirection() || !file_resp.status().is_success() {
                    download_ok = false;
                    break;
                }
                let bytes = match read_response_capped(file_resp, MAX_SYNC_PACK_FILE_BYTES).await {
                    Ok(b) => b,
                    Err(_) => {
                        download_ok = false;
                        break;
                    }
                };
                session_bytes_downloaded =
                    session_bytes_downloaded.saturating_add(bytes.len() as u64);
                if session_bytes_downloaded > MAX_SYNC_SESSION_BYTES
                    || bytes.len() as u64 != file.size_bytes
                    || sha256_hex(&bytes) != file.sha256
                    || crate::sound_source::known_spoken(&bytes)
                    || crate::sound_source::blocked_file_name(Path::new(&file.rel_path))
                {
                    download_ok = false;
                    break;
                }
                if is_synced_pack_image_path(&file.rel_path)
                    && crate::screensaver::validate_image_dimensions(&bytes).is_err()
                {
                    download_ok = false;
                    break;
                }
                let Ok(dst) = safe_staged_pack_file_path(&stage_canon, &file.rel_path) else {
                    download_ok = false;
                    break;
                };
                if write_file_atomic_durable(&dst, &bytes, 0o644).is_err() {
                    download_ok = false;
                    break;
                }
            }

            if !download_ok {
                packs_rejected.push(clean_id);
                continue;
            }

            // Verify downloaded manifest genuinely declares `generated = true`, matches `clean_id`
            // (preventing pack shadowing of stock packs), and passes asset validation.
            let manifest_generated = matches!(read_generated_pack_title(&stage_canon), Ok(Some(_)));
            let pack_valid = manifest_generated
                && SoundPackEntry::from_pack_dir(&stage_canon)
                    .map(|e| e.generated && e.id == clean_id)
                    .unwrap_or(false);
            if !pack_valid {
                packs_rejected.push(clean_id);
                continue;
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o755));
            }
            if fs::symlink_metadata(&final_dir).is_ok() {
                packs_skipped_existing.push(clean_id);
                continue;
            }
            if fs::rename(&stage_dir, &final_dir).is_ok() {
                stage_guard.disarm();
                packs_installed.push(clean_id);
            } else {
                packs_rejected.push(clean_id);
            }
        }

        Ok(SoundPackSyncReport {
            peer_id: canonical_peer_id,
            peer_name,
            packs_installed,
            packs_skipped_existing,
            packs_rejected,
        })
    }
}

struct StageDirGuard(Option<PathBuf>);

impl StageDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// List all valid local in-home generated Sound Packs (`generated = true`) under `packs_dir` with
/// deterministic relative file paths and SHA-256 digests.
pub fn list_local_generated_sound_packs(
    packs_dir: &Path,
) -> Result<Vec<GeneratedSoundPackEntry>, String> {
    if !packs_dir.exists() {
        return Ok(Vec::new());
    }
    let root_meta =
        fs::symlink_metadata(packs_dir).map_err(|e| format!("stat packs_dir: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err("packs_dir must be a real directory".into());
    }
    let root_canon =
        fs::canonicalize(packs_dir).map_err(|e| format!("canonicalize packs_dir: {e}"))?;

    let mut dir_names: Vec<String> = fs::read_dir(&root_canon)
        .map_err(|e| format!("read packs_dir: {e}"))?
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    dir_names.sort();

    let mut out = Vec::new();
    for raw_name in dir_names {
        if out.len() >= MAX_SYNC_SOUND_PACKS {
            break;
        }
        let Ok(pack_id) = validate_sound_pack_id(&raw_name) else {
            continue;
        };
        let pack_dir = root_canon.join(&pack_id);
        let Ok(meta) = fs::symlink_metadata(&pack_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Ok(pack_canon) = fs::canonicalize(&pack_dir) else {
            continue;
        };
        if !pack_canon.starts_with(&root_canon) {
            continue;
        }
        let Ok(Some(title)) = read_generated_pack_title(&pack_canon) else {
            continue;
        };
        let Ok((files, total_bytes)) = collect_sound_pack_files(&pack_canon) else {
            continue;
        };
        if files.is_empty() {
            continue;
        }
        let bundle_sha256 = compute_pack_bundle_sha256(&files);
        out.push(GeneratedSoundPackEntry {
            pack_id,
            title,
            generated: true,
            bundle_sha256,
            total_bytes,
            files,
        });
    }
    Ok(out)
}

fn validate_sound_pack_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 64 {
        return Err("sound pack id must be 1..=64 characters".into());
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err("sound pack id must start with lowercase a-z or 0-9".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("sound pack id may only contain lowercase a-z, 0-9, _ or -".into());
    }
    Ok(id.to_string())
}

fn is_disposable_pack_filename(name: &str) -> bool {
    name.ends_with(".tmp")
        || name.contains(".tmp.")
        || name.ends_with(".bak")
        || name.ends_with(".wal")
        || name.ends_with(".shm")
}

fn validate_sound_pack_rel_path(raw: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw.len() > 128
        || raw.contains('\\')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || raw.starts_with('/')
        || raw.ends_with('/')
    {
        return Err(format!("invalid sound pack file path: {raw:?}"));
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| "non-UTF8 sound pack path segment".to_string())?;
                if s.is_empty()
                    || s == "."
                    || s == ".."
                    || s.starts_with('.')
                    || is_disposable_pack_filename(s)
                {
                    return Err(format!("unsafe sound pack path segment in {raw:?}"));
                }
                parts.push(s.to_string());
            }
            Component::RootDir | Component::Prefix(_) | Component::ParentDir | Component::CurDir => {
                return Err(format!("disallowed path component in sound pack path: {raw:?}"));
            }
        }
    }
    if parts.is_empty() || parts.len() > MAX_SYNC_PACK_REL_DEPTH {
        return Err(format!("invalid sound pack relative depth: {raw:?}"));
    }
    let normalized = parts.join("/");
    if normalized != raw {
        return Err(format!("non-canonical sound pack path: {raw:?}"));
    }
    Ok(normalized)
}

fn read_generated_pack_title(pack_canon: &Path) -> Result<Option<String>, String> {
    let toml_path = pack_canon.join("pack.toml");
    if let Ok(meta) = fs::symlink_metadata(&toml_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("pack.toml must be a regular non-symlink file".into());
        }
        if meta.len() > MAX_PACK_MANIFEST_BYTES {
            return Err("pack.toml exceeds maximum manifest size".into());
        }
        let raw = fs::read_to_string(&toml_path).map_err(|e| format!("read pack.toml: {e}"))?;
        let parsed: SoundPackTomlManifest =
            toml::from_str(&raw).map_err(|e| format!("parse pack.toml: {e}"))?;
        // Companion publishes reviewed pairs only to the owner's chosen rooms.
        if !parsed.generated || parsed.tags.iter().any(|tag| tag == "companion-reviewed") {
            return Ok(None);
        }
        crate::sound_source::verify_takes(pack_canon, &parsed.takes)?;
        let title = if !parsed.title.trim().is_empty() {
            parsed.title
        } else if let Some(en) = parsed.titles.get("en").filter(|s| !s.trim().is_empty()) {
            en.clone()
        } else if !parsed.subject.trim().is_empty() {
            parsed.subject
        } else {
            pack_canon
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sound")
                .to_string()
        };
        return Ok(Some(sanitize_text(title.trim(), 96)));
    }

    let json_path = pack_canon.join("manifest.json");
    if let Ok(meta) = fs::symlink_metadata(&json_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err("manifest.json must be a regular non-symlink file".into());
        }
        if meta.len() > MAX_PACK_MANIFEST_BYTES {
            return Err("manifest.json exceeds maximum manifest size".into());
        }
        let raw =
            fs::read_to_string(&json_path).map_err(|e| format!("read manifest.json: {e}"))?;
        let parsed: Value =
            serde_json::from_str(&raw).map_err(|e| format!("parse manifest.json: {e}"))?;
        crate::sound_source::verify_takes(pack_canon, &[])?;
        if let Some(name) = parsed["audio_file"].as_str() {
            let path = crate::sounds_pipeline::resolve_safe_stage_path(pack_canon, name)?;
            if !crate::sound_source::file_allowed(&path) {
                return Err("rejected Sound Pack recording".into());
            }
        }
        if parsed["provenance_audio"]
            .as_str()
            .is_some_and(crate::sound_source::pronunciation)
        {
            return Err("rejected Sound Pack recording".into());
        }
        if parsed.get("generated").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let title = parsed
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| parsed.get("subject").and_then(Value::as_str))
            .unwrap_or("sound");
        return Ok(Some(sanitize_text(title.trim(), 96)));
    }

    Ok(None)
}

fn collect_sound_pack_files(
    pack_canon: &Path,
) -> Result<(Vec<GeneratedSoundPackFile>, u64), String> {
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(pack_canon.to_path_buf(), String::new(), 0)];

    while let Some((cur_dir, prefix, depth)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&cur_dir)
            .map_err(|e| format!("read sound pack dir: {e}"))?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat sound pack entry: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err("symlink inside sound pack is forbidden".into());
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') || is_disposable_pack_filename(&name) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.file_type().is_dir() {
                if depth + 1 >= MAX_SYNC_PACK_REL_DEPTH {
                    return Err("sound pack exceeds maximum directory depth".into());
                }
                let dir_canon = fs::canonicalize(&path)
                    .map_err(|e| format!("canonicalize sound pack subdir: {e}"))?;
                if !dir_canon.starts_with(pack_canon) {
                    return Err("sound pack subdir escapes pack root".into());
                }
                stack.push((dir_canon, rel, depth + 1));
            } else if meta.file_type().is_file() {
                let clean_rel = validate_sound_pack_rel_path(&rel)?;
                if files.len() >= MAX_SYNC_PACK_FILES {
                    return Err("sound pack exceeds maximum file count".into());
                }
                if meta.len() > MAX_SYNC_PACK_FILE_BYTES as u64 {
                    return Err("sound pack file exceeds maximum sync size".into());
                }
                let file_canon = fs::canonicalize(&path)
                    .map_err(|e| format!("canonicalize sound pack file: {e}"))?;
                if !file_canon.starts_with(pack_canon) {
                    return Err("sound pack file escapes pack root".into());
                }
                let bytes = fs::read(&file_canon)
                    .map_err(|e| format!("read sound pack file {clean_rel}: {e}"))?;
                if crate::sound_source::blocked_file_name(&file_canon)
                    || crate::sound_source::known_spoken(&bytes)
                {
                    return Err("rejected Sound Pack recording".into());
                }
                let size_bytes = bytes.len() as u64;
                if size_bytes > MAX_SYNC_PACK_FILE_BYTES as u64 {
                    return Err("sound pack file exceeds maximum sync size".into());
                }
                total_bytes = total_bytes.saturating_add(size_bytes);
                if total_bytes > MAX_SYNC_PACK_TOTAL_BYTES {
                    return Err("sound pack exceeds maximum total sync size".into());
                }
                files.push(GeneratedSoundPackFile {
                    rel_path: clean_rel,
                    size_bytes,
                    sha256: sha256_hex(&bytes),
                });
            }
        }
    }

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((files, total_bytes))
}

fn compute_pack_bundle_sha256(files: &[GeneratedSoundPackFile]) -> String {
    let mut sorted: Vec<&GeneratedSoundPackFile> = files.iter().collect();
    sorted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let mut hasher = Sha256::new();
    hasher.update(b"quack-sound-pack-v1\0");
    for f in sorted {
        hasher.update(f.rel_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(f.size_bytes.to_le_bytes());
        hasher.update(f.sha256.as_bytes());
        hasher.update(b"\n");
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn is_synced_pack_image_path(rel_path: &str) -> bool {
    Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        })
}

fn is_allowed_synced_pack_rel_path(rel_path: &str) -> bool {
    if rel_path == "pack.toml" || rel_path == "manifest.json" {
        return true;
    }
    Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "wav" | "ogg" | "opus"
            )
        })
}

fn validate_catalog_sound_pack(
    entry: &GeneratedSoundPackEntry,
) -> Result<Vec<GeneratedSoundPackFile>, String> {
    if !entry.generated {
        return Err("pack is not marked generated".into());
    }
    if entry.files.is_empty() || entry.files.len() > MAX_SYNC_PACK_FILES {
        return Err("pack file count out of bounds".into());
    }
    if !is_sha256_hex(&entry.bundle_sha256) {
        return Err("invalid bundle_sha256".into());
    }

    let mut seen = HashSet::new();
    let mut total_bytes = 0u64;
    let mut has_manifest = false;
    let mut validated = Vec::with_capacity(entry.files.len());
    for file in &entry.files {
        let rel_path = validate_sound_pack_rel_path(&file.rel_path)?;
        if !is_allowed_synced_pack_rel_path(&rel_path) {
            return Err(format!("disallowed file extension in pack catalog: {rel_path}"));
        }
        if !seen.insert(rel_path.clone()) {
            return Err(format!("duplicate file in pack catalog: {rel_path}"));
        }
        if !is_sha256_hex(&file.sha256) {
            return Err(format!("invalid sha256 for {rel_path}"));
        }
        if file.size_bytes > MAX_SYNC_PACK_FILE_BYTES as u64 {
            return Err(format!("file {rel_path} exceeds size cap"));
        }
        total_bytes = total_bytes.saturating_add(file.size_bytes);
        if total_bytes > MAX_SYNC_PACK_TOTAL_BYTES {
            return Err("pack exceeds total size cap".into());
        }
        if rel_path == "pack.toml" || rel_path == "manifest.json" {
            has_manifest = true;
        }
        validated.push(GeneratedSoundPackFile {
            rel_path,
            size_bytes: file.size_bytes,
            sha256: file.sha256.clone(),
        });
    }
    if !has_manifest {
        return Err("pack catalog missing manifest".into());
    }
    if entry.total_bytes != total_bytes {
        return Err("pack total_bytes mismatch".into());
    }
    if compute_pack_bundle_sha256(&validated) != entry.bundle_sha256 {
        return Err("pack bundle_sha256 mismatch".into());
    }
    Ok(validated)
}

fn safe_staged_pack_file_path(stage_canon: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let clean = validate_sound_pack_rel_path(rel_path)?;
    let mut dst = stage_canon.to_path_buf();
    for seg in clean.split('/') {
        dst.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&dst)
            && meta.file_type().is_symlink()
        {
            return Err("refusing to write through symlink".into());
        }
    }
    Ok(dst)
}

fn format_celebration_title(u: &UpcomingFamilyEvent) -> String {
    match u.years_count {
        Some(yrs) if yrs > 0 => format!("{} ({yrs})", u.event.title),
        _ => u.event.title.clone(),
    }
}

fn find_peer_by_id_or_name<'a>(
    peers: &'a [StoredPeer],
    id_or_name: &str,
) -> Option<&'a StoredPeer> {
    let q = id_or_name.trim();
    if let Some(exact) = peers.iter().find(|p| p.id == q) {
        return Some(exact);
    }
    let mut name_matches = peers.iter().filter(|p| p.name.eq_ignore_ascii_case(q));
    let first = name_matches.next()?;
    if name_matches.next().is_none() {
        Some(first)
    } else {
        None
    }
}

fn collect_shared_feed_photos(photos_root: &Path, shared_albums: &[String]) -> Vec<FeedSharedPhoto> {
    let mut out = Vec::new();
    for slug in shared_albums {
        let Ok(clean_slug) = validate_album_slug(slug) else {
            continue;
        };
        let album_dir = photos_root.join(&clean_slug);
        let manifest_path = album_dir.join("manifest.json");
        let Ok(raw_manifest) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<CompanionAlbumManifest>(&raw_manifest) else {
            continue;
        };
        for asset in manifest.assets {
            if !is_sha256_hex(&asset.sha256) {
                continue;
            }
            let meta = read_companion_photo_meta(&album_dir, &asset.filename);
            let location_label = meta.as_ref().and_then(|m| {
                let raw = m
                    .location
                    .as_deref()
                    .or(m.location_label.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(r) = raw {
                    return Some(sanitize_text(r, 96));
                }
                match (
                    m.city.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    m.country.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                ) {
                    (Some(c), Some(k)) => Some(sanitize_text(&format!("{c}, {k}"), 96)),
                    (Some(c), None) => Some(sanitize_text(c, 96)),
                    (None, Some(k)) => Some(sanitize_text(k, 96)),
                    (None, None) => None,
                }
            });
            let focal_x = meta.as_ref().and_then(|m| m.focal_x).and_then(sanitize_focal_coord);
            let focal_y = meta.as_ref().and_then(|m| m.focal_y).and_then(sanitize_focal_coord);
            let focal_source = if focal_x.is_some() && focal_y.is_some() {
                sanitize_focal_source(meta.as_ref().and_then(|m| m.focal_source.as_deref()))
            } else {
                None
            };
            out.push(FeedSharedPhoto {
                album_slug: clean_slug.clone(),
                sha256: asset.sha256,
                filename: asset.filename,
                caption: meta
                    .as_ref()
                    .and_then(|m| m.caption.as_deref())
                    .map(|s| sanitize_text(s.trim(), 240))
                    .filter(|s| !s.is_empty()),
                taken_at_epoch: meta.as_ref().and_then(|m| m.taken_at_epoch),
                location_label,
                people: meta
                    .map(|m| {
                        m.people
                            .into_iter()
                            .map(|p| sanitize_text(p.trim(), 48))
                            .filter(|p| !p.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
                focal_x,
                focal_y,
                focal_source,
            });
        }
    }
    out
}

fn read_companion_photo_meta(album_dir: &Path, filename: &str) -> Option<LocalPhotoMeta> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return None;
    }
    let meta_path = album_dir.join(format!("{filename}.json"));
    let meta = fs::symlink_metadata(&meta_path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(&meta_path).ok()?;
    serde_json::from_str::<LocalPhotoMeta>(&raw).ok()
}

fn count_peer_photos(state_dir: &Path, peer_id: &str) -> usize {
    if !is_safe_peer_dir_name(peer_id) {
        return 0;
    }
    let dir = state_dir.join(LINKED_PHOTOS_DIR).join(peer_id);
    fs::read_dir(dir)
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg"))
                })
                .count()
        })
        .unwrap_or(0)
}

fn resolve_occurrence_date(year: i32, month: u8, day: u8) -> Option<NaiveDate> {
    if month == 2 && day == 29 && NaiveDate::from_ymd_opt(year, 2, 29).is_none() {
        return NaiveDate::from_ymd_opt(year, 2, 28);
    }
    NaiveDate::from_ymd_opt(year, u32::from(month), u32::from(day))
}

fn validate_event_date(
    month: u8,
    day: u8,
    year: Option<i32>,
    recurring_yearly: bool,
) -> Result<(), String> {
    if !(1..=12).contains(&month) {
        return Err("month must be 1..=12".into());
    }
    let max_day = match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day < 1 || day > max_day {
        return Err(format!("day {day} is invalid for month {month}"));
    }
    if let Some(y) = year {
        if !(1850..=2200).contains(&y) {
            return Err("year must be between 1850 and 2200".into());
        }
        if !recurring_yearly && NaiveDate::from_ymd_opt(y, u32::from(month), u32::from(day)).is_none() {
            return Err(format!("date {y:04}-{month:02}-{day:02} does not exist"));
        }
    } else if !recurring_yearly {
        return Err("non-recurring events require a year".into());
    }
    Ok(())
}

fn validate_peer_url(
    raw: &str,
    scope: LinkScope,
    allow_loopback_http_for_tests: bool,
) -> Result<Url, String> {
    let scheme = if scope == LinkScope::FamilyHome {
        if allow_loopback_http_for_tests {
            crate::security::HttpSchemePolicy::HttpsOrLoopbackHttp
        } else {
            crate::security::HttpSchemePolicy::HttpsOnly
        }
    } else {
        crate::security::HttpSchemePolicy::HttpAndHttps
    };
    let policy = crate::security::SsrfPolicy {
        scheme,
        allow_loopback: allow_loopback_http_for_tests,
        allow_private_lan: true,
        allow_cgnat: true,
        allow_query_or_fragment: false,
        block_local_tld: false,
        block_internal_tld: true,
        block_env_placeholders: true,
    };
    crate::security::validate_ssrf_url(raw, policy).map_err(|e| e.to_string())
}

async fn read_response_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("peer response exceeds {max_bytes} byte limit"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read peer response chunk: {e}"))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("peer response exceeds {max_bytes} byte limit"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Atomically creates `link_path` (`0600`) via temp-file + `hard_link` so concurrent
/// `FamilyLinkService::new` callers on a fresh directory agree on one persisted `unit_id`
/// and never observe a half-written file.
fn persist_initial_link_state_exclusively(
    state_dir: &Path,
    link_path: &Path,
    fresh: StoredLinkState,
) -> StoredLinkState {
    use std::io::Write;
    let Ok(bytes) = serde_json::to_vec_pretty(&fresh) else {
        return fresh;
    };
    if let Err(err) = fs::create_dir_all(state_dir) {
        log::warn!(
            event = "family_link_persist_failed",
            error = err.to_string();
            "failed to create state directory for initial linked-units.json"
        );
        return fresh;
    }
    let tmp_path = state_dir.join(format!(".linked-units-init-{}.tmp", Uuid::new_v4()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = opts.open(&tmp_path).and_then(|mut f| {
        f.write_all(&bytes)?;
        f.sync_all()
    });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        log::warn!(
            event = "family_link_persist_failed",
            error = err.to_string();
            "failed to stage initial linked-units.json"
        );
        return fresh;
    }
    let link_res = fs::hard_link(&tmp_path, link_path);
    let _ = fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => {
            #[cfg(unix)]
            if let Ok(dir) = fs::File::open(state_dir) {
                let _ = dir.sync_all();
            }
            fresh
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Some((winner, _)) = load_link_state_with_bak(link_path) {
                return winner;
            }
            log::warn!(
                event = "family_link_unreadable_preserved";
                "existing linked-units file could not be parsed; preserving on disk"
            );
            fresh
        }
        Err(err) => {
            log::warn!(
                event = "family_link_persist_failed",
                error = err.to_string();
                "failed to link initial linked-units.json"
            );
            fresh
        }
    }
}

/// Loads `StoredLinkState` from primary or `.bak`, requiring a non-empty `unit_id` so an empty
/// `{}` primary never shadows a valid recovery `.bak`. Returns `(state, loaded_from_backup)`.
fn load_link_state_with_bak(path: &Path) -> Option<(StoredLinkState, bool)> {
    let candidates: [(Option<PathBuf>, bool); 2] = [
        (Some(path.to_path_buf()), false),
        (backup_sidecar_path(path).ok(), true),
    ];
    for (maybe_path, is_backup) in candidates {
        let Some(candidate) = maybe_path else { continue };
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&candidate) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<StoredLinkState>(&raw)
            && !parsed.unit_id.trim().is_empty()
        {
            return Some((parsed, is_backup));
        }
    }
    None
}

fn load_json_with_bak<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    for candidate in [Some(path.to_path_buf()), backup_sidecar_path(path).ok()]
        .into_iter()
        .flatten()
    {
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&candidate) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<T>(&raw) {
            return Some(parsed);
        }
    }
    None
}

fn validate_album_slug(raw: &str) -> Result<String, String> {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 48 {
        return Err("album slug must be 1..=48 characters".into());
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err("album slug may only contain lowercase a-z, 0-9, _ or -".into());
    }
    Ok(slug.to_string())
}

fn is_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_peer_dir_name(peer_id: &str) -> bool {
    !peer_id.is_empty()
        && peer_id.len() <= 64
        && peer_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn sanitize_label(raw: &str, max_chars: usize) -> Option<String> {
    let clean = sanitize_text(raw.trim(), max_chars).trim().to_string();
    (!clean.is_empty()).then_some(clean)
}

fn sanitize_identifier(raw: &str, max_len: usize) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(max_len)
        .collect();
    let trimmed = cleaned.trim_matches('_').to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn unique_peer_id(unit_id: &str, peers: &[StoredPeer]) -> String {
    let base = sanitize_identifier(unit_id, 36).unwrap_or_else(|| "peer".into());
    if !peers.iter().any(|p| p.id == base) {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{base}_{n}");
        if !peers.iter().any(|p| p.id == candidate) {
            return candidate;
        }
    }
    format!("peer_{}", Uuid::new_v4().simple())
}

use crate::security::{constant_time_eq, sha256_hex};

fn is_peer_token(token: &str) -> bool {
    token.len() == 43 && URL_SAFE_NO_PAD.decode(token).is_ok_and(|bytes| bytes.len() == 32)
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    constant_time_eq(a, b)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; N];
    rng.fill(&mut buf)
        .map_err(|_| "system CSPRNG failure".to_string())?;
    Ok(buf)
}

fn decode_hex_32(hex_str: &str) -> Option<[u8; 32]> {
    let trimmed = hex_str.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::tempdir;

    #[test]
    fn ha_flock_disconnect_requires_an_explicit_tombstone() {
        let revision = json!({"timestamp_ms": 1, "unit_id": Uuid::nil()});
        assert!(serde_json::from_value::<HaFlockUpdate>(json!({"revision": revision})).is_err());
        let update = serde_json::from_value::<HaFlockUpdate>(
            json!({"revision": revision, "credentials": null})
        ).unwrap();
        assert!(update.credentials.is_none());
    }

    #[test]
    fn legacy_same_home_invites_cannot_enroll_ha_sync() {
        let dir = tempfile::tempdir().unwrap();
        let service = FamilyLinkService::new(dir.path().to_path_buf(), "Test".into(), false);
        let invite = service.create_invite(LinkScope::SameHome, None, None).unwrap();
        let response = service.accept_invite_with_transport(AcceptInviteRequest {
            code: invite.code,
            peer_unit_id: Uuid::new_v4().to_string(),
            peer_name: "Peer".into(),
            peer_url: Some("https://ha.example".into()),
            return_token: Some(URL_SAFE_NO_PAD.encode([1; 32])),
            scope: Some(LinkScope::SameHome),
        }, true).unwrap();
        assert!(!response.ha_sync_trusted);
        let peer = service.authenticate_peer_token(&response.peer_token).unwrap();
        assert!(!service.can_sync_ha(&peer));
        assert!(service.ha_peer_url("http://192.0.2.10").is_none());
    }

    #[test]
    fn leap_year_birthday_ages_ordering_and_clock_glance_focus_rules() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);

        // Feb 29 leap-year birthday + normal birthday + anniversary + milestone.
        svc.add_or_update_event(FamilyEventInput {
            id: Some("leap_bday".into()),
            title: "Sam's Birthday".into(),
            kind: FamilyEventKind::Birthday,
            month: 2,
            day: 29,
            year: Some(2000),
            recurring_yearly: Some(true),
            person: Some("Sam".into()),
            share_with_linked: Some(true),
        })
        .unwrap();
        svc.add_or_update_event(FamilyEventInput {
            id: Some("alex_bday".into()),
            title: "Alex's Birthday".into(),
            kind: FamilyEventKind::Birthday,
            month: 3,
            day: 2,
            year: Some(1990),
            recurring_yearly: Some(true),
            person: Some("Alex".into()),
            share_with_linked: Some(true),
        })
        .unwrap();
        svc.add_or_update_event(FamilyEventInput {
            id: Some("anniv".into()),
            title: "Wedding Anniversary".into(),
            kind: FamilyEventKind::Anniversary,
            month: 3,
            day: 1,
            year: Some(2016),
            recurring_yearly: Some(true),
            person: None,
            share_with_linked: Some(true),
        })
        .unwrap();

        // Non-leap year 2026: Feb 29 maps to Feb 28!
        let feb_28 = NaiveDate::from_ymd_opt(2026, 2, 28).unwrap();
        let upcoming = svc.upcoming_events(feb_28, 5);
        assert_eq!(upcoming.len(), 3);
        assert_eq!(upcoming[0].event.id, "leap_bday");
        assert!(upcoming[0].is_today);
        assert_eq!(upcoming[0].days_until, 0);
        assert_eq!(upcoming[0].years_count, Some(26));
        assert_eq!(upcoming[0].when_label, "Today");

        assert_eq!(upcoming[1].event.id, "anniv");
        assert_eq!(upcoming[1].days_until, 1);
        assert_eq!(upcoming[1].years_count, Some(10));
        assert_eq!(upcoming[1].when_label, "Tomorrow");

        assert_eq!(upcoming[2].event.id, "alex_bday");
        assert_eq!(upcoming[2].days_until, 2);
        assert_eq!(upcoming[2].years_count, Some(36));
        assert_eq!(upcoming[2].when_label, "In 2 days");

        // Clock glance priority: Sleep -> None, Off -> Note > Today's celebration > Calendar > Upcoming 3d.
        let now_feb_28 = Utc.with_ymd_and_hms(2026, 2, 28, 10, 0, 0).unwrap();
        let cal_next = NextCalendarEvent {
            title: "Dentist".into(),
            when_label: "Today 14:00".into(),
            all_day: false,
            starts_at_unix: now_feb_28.timestamp() + 14400,
        };
        let peer = AuthenticatedPeer {
            peer_id: "parents".into(),
            unit_id: "unit-parents".into(),
            name: "Parents House".into(),
            scope: LinkScope::FamilyHome,
            capabilities: PeerCapabilities::for_scope(LinkScope::FamilyHome),
        };
        let note = svc
            .receive_peer_note(&peer, "Thinking of you!", None, Some(12))
            .unwrap();

        // Sleep suppresses everything.
        assert!(svc.clock_glance(now_feb_28, Some(&cal_next), FocusMode::Sleep).is_none());

        // Off shows Note first.
        let g_off = svc.clock_glance(now_feb_28, Some(&cal_next), FocusMode::Off).unwrap();
        assert_eq!(g_off.kind, "note");
        assert_eq!(g_off.title, "Thinking of you!");
        assert_eq!(g_off.note_id.as_deref(), Some(note.id.as_str()));

        // DoNotDisturb suppresses Note, falls back to Today's celebration.
        let g_dnd = svc
            .clock_glance(now_feb_28, Some(&cal_next), FocusMode::DoNotDisturb)
            .unwrap();
        assert_eq!(g_dnd.kind, "celebration");
        assert_eq!(g_dnd.title, "Sam's Birthday (26)");

        // Dismiss note -> Off also shows Today's celebration.
        assert!(svc.dismiss_note(&note.id).unwrap());
        let g_after_dismiss = svc.clock_glance(now_feb_28, Some(&cal_next), FocusMode::Off).unwrap();
        assert_eq!(g_after_dismiss.kind, "celebration");

        // Remove today's celebration -> Calendar takes priority over upcoming 1-day anniversary.
        assert!(svc.remove_event("leap_bday").unwrap());
        let g_cal = svc.clock_glance(now_feb_28, Some(&cal_next), FocusMode::Off).unwrap();
        assert_eq!(g_cal.kind, "calendar");
        assert_eq!(g_cal.title, "Dentist");

        // No calendar -> Upcoming celebration within 3 days!
        let g_up = svc.clock_glance(now_feb_28, None, FocusMode::Off).unwrap();
        assert_eq!(g_up.kind, "celebration");
        assert_eq!(g_up.when_label, "Tomorrow");
    }

    #[test]
    fn invite_single_use_expiry_constant_time_auth_and_debug_redaction() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);

        // Expired invite fails closed.
        let expired = svc.create_invite(LinkScope::FamilyHome, Some(0), None).unwrap();
        let err = svc
            .accept_invite(AcceptInviteRequest {
                code: expired.code.clone(),
                peer_unit_id: "unit-b".into(),
                peer_name: "Parents House".into(),
                peer_url: Some("https://peer.example.home".into()),
                return_token: Some("return-secret-value-123".into()),
                scope: None,
            })
            .unwrap_err();
        assert!(err.contains("expired"));

        // Valid invite: wrong code rejected, right code works ONCE, second use rejected.
        let inv = svc
            .create_invite(
                LinkScope::FamilyHome,
                Some(300),
                Some("https://kitchen.example.home"),
            )
            .unwrap();
        assert!(format!("{inv:?}").contains("<redacted>"));
        assert!(!format!("{inv:?}").contains(&inv.code));

        assert!(
            svc.accept_invite(AcceptInviteRequest {
                code: "wrong-code".into(),
                peer_unit_id: "unit-b".into(),
                peer_name: "Parents House".into(),
                peer_url: Some("https://peer.example.home".into()),
                return_token: None,
                scope: None,
            })
            .is_err()
        );

        let req = AcceptInviteRequest {
            code: inv.code.clone(),
            peer_unit_id: "unit-b".into(),
            peer_name: "Parents House".into(),
            peer_url: Some("https://peer.example.home".into()),
            return_token: Some("outbound-secret-token-xyz".into()),
            scope: None,
        };
        assert!(!format!("{req:?}").contains(&inv.code));
        assert!(!format!("{req:?}").contains("outbound-secret-token-xyz"));

        let resp = svc.accept_invite(req.clone()).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.scope, LinkScope::FamilyHome);
        assert!(!resp.capabilities.sync_focus);
        assert!(!format!("{resp:?}").contains(&resp.peer_token));

        // Second use of the same invite code MUST fail.
        assert!(svc.accept_invite(req).is_err());

        // Constant-time authentication works for returned peer_token and rejects wrong tokens.
        let authed = svc.authenticate_peer_token(&resp.peer_token).unwrap();
        assert_eq!(authed.name, "Parents House");
        assert_eq!(authed.scope, LinkScope::FamilyHome);
        assert!(svc.authenticate_peer_token("invalid-token").is_none());

        // Debug on FamilyLinkService & summary never leaks tokens.
        let dbg = format!("{svc:?}");
        assert!(!dbg.contains(&resp.peer_token));
        assert!(!dbg.contains("outbound-secret-token-xyz"));
        let peers_json = serde_json::to_string(&svc.list_peers_redacted()).unwrap();
        assert!(!peers_json.contains(&resp.peer_token));
        assert!(!peers_json.contains("outbound-secret-token-xyz"));
    }

    #[test]
    fn scope_and_ssrf_url_validation_reject_unsafe_targets() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);

        // FamilyHome rejects plain http://
        assert!(
            validate_peer_url("http://peer.example.home:8787", LinkScope::FamilyHome, false)
                .is_err()
        );
        // SameHome allows http:// on non-forbidden IP/host
        assert!(
            validate_peer_url("http://192.0.2.25:8787", LinkScope::SameHome, false).is_ok()
        );
        // Reject SSRF targets on both scopes
        let link_local_url = format!(
            "http://{}/latest/meta-data",
            std::net::Ipv4Addr::new(169, 254, 169, 254)
        );
        for bad in [
            "ftp://peer.example.home",
            "https://user:pass@peer.example.home",
            "https://0.0.0.0:8787",
            link_local_url.as_str(),
            "https://[fe80::1]:8787",
            "https://[::]:8787",
            "https://[ff02::1]:8787",
            "https://peer.example.home?token=abc",
            "https://peer.example.home\n",
            "http://metadata.google.internal/computeMetadata/v1/",
            "https://peer.example.home/${SECRET}",
        ] {
            assert!(
                validate_peer_url(bad, LinkScope::SameHome, true).is_err(),
                "expected rejection for {bad}"
            );
            assert!(
                validate_peer_url(bad, LinkScope::FamilyHome, true).is_err(),
                "expected rejection for {bad}"
            );
        }
        assert!(
            validate_peer_url("http://127.0.0.1:8787", LinkScope::SameHome, false).is_err(),
            "loopback must be blocked when allow_loopback_http_for_tests is false"
        );

        // FamilyHome hard-blocks sync_focus = true in update_peer.
        let inv = svc.create_invite(LinkScope::FamilyHome, Some(300), None).unwrap();
        svc.accept_invite(AcceptInviteRequest {
            code: inv.code,
            peer_unit_id: "unit-family".into(),
            peer_name: "Parents House".into(),
            peer_url: Some("https://peer.example.home".into()),
            return_token: None,
            scope: None,
        })
        .unwrap();
        let peer_id = svc.list_peers_redacted()[0].id.clone();
        let err = svc
            .update_peer(
                &peer_id,
                PeerCapabilitiesPatch {
                    sync_focus: Some(true),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(err.contains("sync_focus"));
    }

    #[test]
    fn companion_bulk_sync_replaces_companion_events_and_preserves_manual() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);

        svc.add_or_update_event(FamilyEventInput {
            id: Some("manual_1".into()),
            title: "Manual Milestone".into(),
            kind: FamilyEventKind::Milestone,
            month: 5,
            day: 10,
            year: Some(2020),
            recurring_yearly: Some(true),
            person: None,
            share_with_linked: Some(true),
        })
        .unwrap();

        let res1 = svc
            .sync_companion_events(
                "iOS Birthdays",
                vec![
                    CompanionEventInput {
                        external_id: "ext-1".into(),
                        title: "Alex's Birthday".into(),
                        kind: FamilyEventKind::Birthday,
                        month: 6,
                        day: 15,
                        year: Some(1992),
                        recurring_yearly: Some(true),
                        person: Some("Alex".into()),
                        share_with_linked: Some(false),
                    },
                    CompanionEventInput {
                        external_id: "ext-2".into(),
                        title: "Old Event".into(),
                        kind: FamilyEventKind::Event,
                        month: 7,
                        day: 20,
                        year: None,
                        recurring_yearly: Some(true),
                        person: None,
                        share_with_linked: Some(false),
                    },
                ],
            )
            .unwrap();
        assert_eq!(res1.synced_count, 2);
        assert_eq!(res1.replaced_count, 0);

        let res2 = svc
            .sync_companion_events(
                "iOS Birthdays",
                vec![CompanionEventInput {
                    external_id: "ext-1".into(),
                    title: "Alex's Birthday".into(),
                    kind: FamilyEventKind::Birthday,
                    month: 6,
                    day: 15,
                    year: Some(1992),
                    recurring_yearly: Some(true),
                    person: Some("Alex".into()),
                    share_with_linked: Some(false),
                }],
            )
            .unwrap();
        assert_eq!(res2.synced_count, 1);
        assert_eq!(res2.replaced_count, 2);

        let all = svc.list_events();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|e| e.id == "manual_1"));
        assert!(all.iter().any(|e| e.title == "Alex's Birthday"));
    }

    #[test]
    fn shared_photo_path_rejects_traversal_and_unshared_albums() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);
        let photos_root = svc.companion_photos_root();
        let shared_dir = photos_root.join("family");
        let private_dir = photos_root.join("private");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::create_dir_all(&private_dir).unwrap();

        let valid_sha = "a".repeat(64);
        let private_sha = "b".repeat(64);
        fs::write(shared_dir.join(format!("{valid_sha}.jpg")), b"jpegdata").unwrap();
        fs::write(private_dir.join(format!("{private_sha}.jpg")), b"secret").unwrap();

        svc.set_shared_photo_albums(vec!["family".into()]).unwrap();
        let peer = AuthenticatedPeer {
            peer_id: "parents".into(),
            unit_id: "unit-parents".into(),
            name: "Parents House".into(),
            scope: LinkScope::FamilyHome,
            capabilities: PeerCapabilities::for_scope(LinkScope::FamilyHome),
        };

        assert!(
            svc.resolve_shared_photo_path(&peer, &photos_root, "family", &valid_sha)
                .is_ok()
        );
        assert!(
            svc.resolve_shared_photo_path(&peer, &photos_root, "private", &private_sha)
                .is_err()
        );
        assert!(
            svc.resolve_shared_photo_path(&peer, &photos_root, "../private", &private_sha)
                .is_err()
        );
        assert!(
            svc.resolve_shared_photo_path(&peer, &photos_root, "family", "../secret")
                .is_err()
        );
    }

    #[test]
    fn unlink_purges_token_events_notes_and_photos_directory() {
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);
        let inv = svc.create_invite(LinkScope::SameHome, Some(300), None).unwrap();
        let accepted = svc
            .accept_invite(AcceptInviteRequest {
                code: inv.code,
                peer_unit_id: "unit-bedroom".into(),
                peer_name: "Bedroom".into(),
                peer_url: Some("http://192.0.2.40:8787".into()),
                return_token: None,
                scope: None,
            })
            .unwrap();
        let peer = svc.authenticate_peer_token(&accepted.peer_token).unwrap();

        svc.receive_peer_note(&peer, "Dinner at 7", None, Some(6)).unwrap();

        let peer_photos = dir.path().join(LINKED_PHOTOS_DIR).join(&peer.peer_id);
        fs::create_dir_all(&peer_photos).unwrap();
        fs::write(peer_photos.join("photo.jpg"), b"x").unwrap();

        // Inject a peer-sourced event directly and persist.
        {
            let mut ev_st = svc.events_state.lock().unwrap();
            ev_st.events.push(FamilyEvent {
                id: format!("peer:{}:1", peer.peer_id),
                title: "Peer Event".into(),
                kind: FamilyEventKind::Event,
                month: 8,
                day: 12,
                year: Some(2026),
                recurring_yearly: true,
                person: None,
                share_with_linked: false,
                source: FamilyEventSource::LinkedPeer {
                    peer_id: peer.peer_id.clone(),
                    peer_name: peer.name.clone(),
                },
                updated_at_unix: 1,
            });
            svc.persist_events_state_locked(&ev_st).unwrap();
        }

        assert!(svc.unlink_peer(&peer.peer_id, None).unwrap());
        assert!(svc.authenticate_peer_token(&accepted.peer_token).is_none());
        assert!(svc.list_events().is_empty());
        assert!(svc.list_notes(now_unix_secs()).is_empty());
        assert!(!peer_photos.exists());
    }

    #[test]
    fn peer_capabilities_sync_sounds_defaults_and_backward_compat_json() {
        let same = PeerCapabilities::for_scope(LinkScope::SameHome);
        assert!(same.sync_focus);
        assert!(same.sync_sounds);
        assert!(same.sync_media);

        let family = PeerCapabilities::for_scope(LinkScope::FamilyHome);
        assert!(!family.sync_focus);
        assert!(!family.sync_sounds);
        assert!(!family.sync_media);

        // Legacy persisted JSON without `sync_sounds` or `sync_media` deserializes cleanly (fail-closed false).
        let legacy: PeerCapabilities = serde_json::from_str(
            r#"{"share_events":true,"share_photos":false,"share_notes":true,"sync_focus":true}"#,
        )
        .unwrap();
        assert!(legacy.share_events);
        assert!(!legacy.share_photos);
        assert!(legacy.share_notes);
        assert!(legacy.sync_focus);
        assert!(!legacy.sync_sounds);
        assert!(!legacy.sync_media);

        // `update_peer_sync_sounds` allows toggling on SameHome and hard-blocks FamilyHome.
        let dir = tempdir().unwrap();
        let svc = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), false);

        let inv_same = svc.create_invite(LinkScope::SameHome, Some(300), None).unwrap();
        let acc_same = svc
            .accept_invite(AcceptInviteRequest {
                code: inv_same.code,
                peer_unit_id: "unit-living".into(),
                peer_name: "Living Room".into(),
                peer_url: Some("http://192.0.2.41:8787".into()),
                return_token: None,
                scope: None,
            })
            .unwrap();
        assert!(acc_same.capabilities.sync_sounds);
        let same_peer_id = svc.authenticate_peer_token(&acc_same.peer_token).unwrap().peer_id;
        let disabled = svc.update_peer_sync_sounds(&same_peer_id, false).unwrap();
        assert!(!disabled.capabilities.sync_sounds);
        let reenabled = svc.update_peer_sync_sounds(&same_peer_id, true).unwrap();
        assert!(reenabled.capabilities.sync_sounds);

        let inv_fam = svc.create_invite(LinkScope::FamilyHome, Some(300), None).unwrap();
        let acc_fam = svc
            .accept_invite(AcceptInviteRequest {
                code: inv_fam.code,
                peer_unit_id: "unit-parents".into(),
                peer_name: "Parents House".into(),
                peer_url: Some("https://peer.example.home".into()),
                return_token: None,
                scope: None,
            })
            .unwrap();
        assert!(!acc_fam.capabilities.sync_sounds);
        let fam_peer_id = svc.authenticate_peer_token(&acc_fam.peer_token).unwrap().peer_id;
        let err = svc.update_peer_sync_sounds(&fam_peer_id, true).unwrap_err();
        assert!(err.contains("sync_sounds"));
    }

    #[test]
    fn sync_scope_classifiers_enforce_device_local_vs_household_shared_boundary() {
        for key in [
            "clock_face",
            "accent",
            "volume",
            "brightness",
            "muted",
            "mic_muted",
            "orientation",
            "orientation_mode",
            "presence_auto_wake",
            "presence_dark_sleep",
            "presence_wave_gestures",
            "presence_ultrasonic",
            "presence_empty_sleep_secs",
            "screensaver_style",
            "screensaver_idle_seconds",
            "wake_sensitivity",
            "wake_chime",
            "thinking_chime",
            "conversation_end_chime",
            "device_name",
            "room_name",
            "unknown_future_room_knob",
        ] {
            assert_eq!(
                classify_setting_key(key),
                SyncScope::DeviceLocal,
                "setting key '{key}' must be DeviceLocal"
            );
        }

        for key in [
            "focus_mode",
            "spoken_languages",
            "locale",
            "generated_sound_packs",
            "weather_location_name",
        ] {
            assert_eq!(
                classify_setting_key(key),
                SyncScope::HouseholdShared,
                "setting key '{key}' must be HouseholdShared"
            );
        }

        for path in [
            "airplay/uxplay.pem",
            "state/airplay/uxplay.pem",
            "companion-sessions.json",
            "state/companion-sessions.json",
            "backup-recovery.key",
            "speaker-profiles.json",
            "speaker-music-prefs.json",
            "voice-notebook.json",
            "timers.json",
            "agent-timers.json",
            "state/agent-timers.json",
            "alarms.json",
            "linked-units.json",
            "settings.json",
            "youtube-policy.json",
            "state/youtube-policy.json",
            "youtube-history.json",
            "youtube-visitor.json",
            "youtube-clients.json",
            "music-pinned",
            "music-pinned/a.ogg",
            "state/music-pinned/a.ogg",
            "../ai-auth.json",
        ] {
            assert_eq!(
                classify_state_file(path),
                SyncScope::DeviceLocal,
                "state file '{path}' must be DeviceLocal"
            );
        }

        // Rolling-upgrade backward compatibility for MusicTransferPayload.
        let legacy: MusicTransferPayload =
            serde_json::from_str(r#"{"query":"Morning Jazz","position_ms":12000}"#).unwrap();
        assert_eq!(legacy.query, "Morning Jazz");
        assert_eq!(legacy.position_ms, 12_000);
        assert_eq!(legacy.media_kind, None);
        assert_eq!(legacy.video_id, None);
        assert!(!legacy.audio_only);

        let yt: MusicTransferPayload = serde_json::from_str(
            r#"{"media_kind":"youtube","video_id":"dQw4w9WgXcQ","position_ms":42000,"audio_only":true}"#,
        )
        .unwrap();
        assert_eq!(yt.media_kind.as_deref(), Some("youtube"));
        assert_eq!(yt.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(yt.position_ms, 42_000);
        assert!(yt.audio_only);

        for path in [
            "dynamic-albums.json",
            "screensaver-albums.json",
            "companion-photos",
            "companion-photos/family/abc.jpg",
            "ai-auth.json",
            "state/ai-auth.json",
            "family-events.json",
            "generated_sound_packs",
            "ha-setup.json",
            "packs/tiny-alien/pack.toml",
        ] {
            assert_eq!(
                classify_state_file(path),
                SyncScope::HouseholdShared,
                "state file '{path}' must be HouseholdShared"
            );
        }
    }

    fn write_test_sound_pack(packs_dir: &Path, id: &str, generated: bool) {
        let dir = packs_dir.join(id);
        fs::create_dir_all(dir.join("takes")).unwrap();
        let mut jpeg_bytes = Vec::new();
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([120, 140, 160]));
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 80)
            .encode(img.as_raw(), 16, 16, image::ExtendedColorType::Rgb8)
            .unwrap();
        fs::write(dir.join("visual.jpg"), jpeg_bytes).unwrap();
        fs::write(dir.join("takes/take1.wav"), b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        let manifest = format!(
            "schema_version = 2\nid = \"{id}\"\nsubject = \"{id}\"\ntitle = \"Test {id}\"\ngenerated = {generated}\n\n[[images]]\nid = \"{id}-img-1\"\npath = \"visual.jpg\"\ngenerated = {generated}\n\n[[takes]]\nid = \"{id}-take-1\"\npath = \"takes/take1.wav\"\ngenerated = {generated}\n"
        );
        fs::write(dir.join("pack.toml"), manifest).unwrap();
    }

    #[test]
    fn audio_source_no_spoken_takes_in_peer_transfer() {
        let tmp = tempfile::tempdir().unwrap();
        write_test_sound_pack(tmp.path(), "marmot", true);
        let dir = tmp.path().join("marmot");
        assert!(read_generated_pack_title(&dir).unwrap().is_some());
        assert!(collect_sound_pack_files(&dir).is_ok());
        let bad = dir.join("Nl-grijze_marmot.wav");
        fs::copy(dir.join("takes/take1.wav"), &bad).unwrap();
        assert!(collect_sound_pack_files(&dir).is_err());
        assert!(read_generated_pack_title(&dir).is_err());
        fs::remove_file(&bad).unwrap();
        let file = dir.join("pack.toml");
        let mut text = fs::read_to_string(&file).unwrap();
        text.push_str("\n[[takes]]\npath=\"takes/take1.wav\"\nsource_url=\"https://example.org/File:Nl-grijze_marmot.ogg\"\n");
        fs::write(&file, text).unwrap();
        assert!(read_generated_pack_title(&dir).is_err());
        fs::remove_file(file).unwrap();
        fs::copy(dir.join("takes/take1.wav"), &bad).unwrap();
        fs::write(
            dir.join("manifest.json"),
            r#"{"generated":true,"audio_file":"Nl-grijze_marmot.wav"}"#,
        )
        .unwrap();
        assert!(read_generated_pack_title(&dir).is_err());
    }

    fn percent_decode_query_val(raw: &str) -> String {
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
            if bytes[i] == b'+' {
                out.push(b' ');
            } else {
                out.push(bytes[i]);
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[derive(Clone, Copy)]
    enum MockPackFault {
        None,
        CorruptAudioBytes,
        InjectTraversalCatalog,
    }

    async fn spawn_mock_sound_pack_peer(
        svc: std::sync::Arc<FamilyLinkService>,
        packs_dir: PathBuf,
        fault: MockPackFault,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let svc = std::sync::Arc::clone(&svc);
                let packs_dir = packs_dir.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = req.lines();
                    let first = lines.next().unwrap_or("");
                    let target = first.split_whitespace().nth(1).unwrap_or("/");
                    let bearer = lines
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("authorization")
                                .then(|| v.trim().strip_prefix("Bearer ").map(str::trim))
                                .flatten()
                        })
                        .unwrap_or("");

                    let Some(peer) = svc.authenticate_peer_token(bearer) else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    };

                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let (status, content_type, body): (&str, &str, Vec<u8>) = match path {
                        "/api/link/sound-packs" => {
                            match svc.build_peer_sound_packs_catalog(&peer, &packs_dir) {
                                Ok(mut catalog) => {
                                    if matches!(fault, MockPackFault::InjectTraversalCatalog) {
                                        let evil_sha = sha256_hex(b"evil");
                                        let evil_files = vec![GeneratedSoundPackFile {
                                            rel_path: "../escape.txt".into(),
                                            size_bytes: 4,
                                            sha256: evil_sha,
                                        }];
                                        let bundle = compute_pack_bundle_sha256(&evil_files);
                                        catalog.packs.push(GeneratedSoundPackEntry {
                                            pack_id: "evil-pack".into(),
                                            title: "Evil".into(),
                                            generated: true,
                                            bundle_sha256: bundle,
                                            total_bytes: 4,
                                            files: evil_files,
                                        });
                                    }
                                    (
                                        "200 OK",
                                        "application/json",
                                        serde_json::to_vec(&catalog).unwrap(),
                                    )
                                }
                                Err(err) => ("403 Forbidden", "text/plain", err.into_bytes()),
                            }
                        }
                        "/api/link/sound-pack-file" => {
                            let mut pack_id = String::new();
                            let mut rel_path = String::new();
                            for pair in query.split('&') {
                                if let Some((k, v)) = pair.split_once('=') {
                                    if k == "pack" {
                                        pack_id = percent_decode_query_val(v);
                                    } else if k == "path" {
                                        rel_path = percent_decode_query_val(v);
                                    }
                                }
                            }
                            match svc.resolve_shared_sound_pack_file(
                                &peer,
                                &packs_dir,
                                &pack_id,
                                &rel_path,
                            ) {
                                Ok(file_path) => {
                                    let mut bytes = fs::read(file_path).unwrap();
                                    if matches!(fault, MockPackFault::CorruptAudioBytes)
                                        && rel_path.ends_with(".wav")
                                    {
                                        bytes[0] ^= 0xff;
                                    }
                                    ("200 OK", "application/octet-stream", bytes)
                                }
                                Err(err) => ("403 Forbidden", "text/plain", err.into_bytes()),
                            }
                        }
                        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                    };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    fn link_local_test_peers(
        peer_a: &FamilyLinkService,
        peer_b: &FamilyLinkService,
        peer_a_url: &str,
        scope: LinkScope,
    ) -> String {
        let inv = peer_a.create_invite(scope, Some(300), None).unwrap();
        let accepted = peer_a
            .accept_invite(AcceptInviteRequest {
                code: inv.code,
                peer_unit_id: peer_b.unit_id(),
                peer_name: peer_b.unit_name(),
                peer_url: None,
                return_token: None,
                scope: Some(scope),
            })
            .unwrap();
        let mut st = peer_b.link_state.lock().unwrap();
        let peer_id = unique_peer_id(&accepted.unit_id, &st.peers);
        st.peers.push(StoredPeer {
            id: peer_id.clone(),
            unit_id: accepted.unit_id,
            name: accepted.unit_name,
            scope,
            peer_url: Some(peer_a_url.to_string()),
            capabilities: PeerCapabilities::for_scope(scope),
            incoming_token_sha256: sha256_hex(b"unused-incoming"),
            outbound_token: Some(accepted.peer_token),
            ha_sync_trusted: false,
            linked_at_unix: now_unix_secs(),
            last_synced_at_unix: None,
            last_sync_error: None,
            synced_event_count: 0,
            synced_photo_count: 0,
        });
        peer_b.persist_link_state_locked(&st).unwrap();
        peer_id
    }

    #[tokio::test]
    async fn wake_election_offline_and_stalled_peers_share_one_deadline() {
        let dir = tempdir().unwrap();
        let service = FamilyLinkService::new(dir.path().join("local"), "Office".into(), true);
        let mut stalled = Vec::new();
        for i in 0..3 {
            let other = FamilyLinkService::new(dir.path().join(format!("peer{i}")), "Peer".into(), true);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            link_local_test_peers(&other, &service, &url, LinkScope::SameHome);
            if i != 0 {
                stalled.push(listener);
            }
        }
        let tracker = WakeArbitrationTracker::default();
        let bid = PeerWakeBid::new(service.unit_id(), 0.8, 0.4, -24.0, 20.0);
        assert_eq!(WAKE_ELECTION_TIMEOUT, Duration::from_millis(180));
        let won = tokio::time::timeout(
            WAKE_ELECTION_TIMEOUT,
            service.arbitrate_wake_with_peers(&tracker, &bid),
        ).await.expect("offline peers must not exceed the wake deadline");
        assert!(won && tracker.try_begin_local().is_some());
        for listener in stalled {
            tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn same_home_generated_sound_pack_sync_e2e_and_security_gates() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let packs_a = dir_a.path().join("packs");
        let packs_b = dir_b.path().join("packs");
        write_test_sound_pack(&packs_a, "tiny-alien", true);
        write_test_sound_pack(&packs_a, "duck", false);

        // Local listing exports ONLY `generated = true` packs (never stock curated packs).
        let local_gen = list_local_generated_sound_packs(&packs_a).unwrap();
        assert_eq!(local_gen.len(), 1);
        assert_eq!(local_gen[0].pack_id, "tiny-alien");
        assert!(local_gen[0].generated);
        assert!(local_gen[0].files.iter().any(|f| f.rel_path == "pack.toml"));
        assert!(local_gen[0].files.iter().any(|f| f.rel_path == "takes/take1.wav"));

        let svc_a = std::sync::Arc::new(FamilyLinkService::new(
            dir_a.path().to_path_buf(),
            "Kitchen".into(),
            true,
        ));
        let svc_b = FamilyLinkService::new(dir_b.path().to_path_buf(), "Bedroom".into(), true);

        // 1. Happy path + traversal catalog rejection against mock HTTP server.
        let (url, server) = spawn_mock_sound_pack_peer(
            std::sync::Arc::clone(&svc_a),
            packs_a.clone(),
            MockPackFault::InjectTraversalCatalog,
        )
        .await;
        let peer_id = link_local_test_peers(&svc_a, &svc_b, &url, LinkScope::SameHome);

        let report = svc_b
            .sync_generated_sound_packs_from_peer(&peer_id, &packs_b)
            .await
            .unwrap();
        assert_eq!(report.packs_installed, vec!["tiny-alien".to_string()]);
        assert_eq!(report.packs_rejected, vec!["evil-pack".to_string()]);
        assert!(!packs_b.join("duck").exists(), "stock curated pack must not sync");
        assert!(!packs_b.join("evil-pack").exists());
        assert!(!dir_b.path().join("escape.txt").exists());
        let installed_entry = SoundPackEntry::from_pack_dir(&packs_b.join("tiny-alien")).unwrap();
        assert!(installed_entry.generated);

        // Re-running skips already-installed pack idempotently.
        let report_again = svc_b
            .sync_generated_sound_packs_from_peer(&peer_id, &packs_b)
            .await
            .unwrap();
        assert!(report_again.packs_installed.is_empty());
        assert_eq!(report_again.packs_skipped_existing, vec!["tiny-alien".to_string()]);
        server.abort();

        // 2. SHA-256 mismatch rejection: corrupted audio bytes must reject pack & leave packs_dir clean.
        let dir_c = tempdir().unwrap();
        let packs_c = dir_c.path().join("packs");
        let svc_c = FamilyLinkService::new(dir_c.path().to_path_buf(), "Office".into(), true);
        let (corrupt_url, corrupt_server) = spawn_mock_sound_pack_peer(
            std::sync::Arc::clone(&svc_a),
            packs_a.clone(),
            MockPackFault::CorruptAudioBytes,
        )
        .await;
        let peer_id_c = link_local_test_peers(&svc_a, &svc_c, &corrupt_url, LinkScope::SameHome);
        let corrupt_report = svc_c
            .sync_generated_sound_packs_from_peer(&peer_id_c, &packs_c)
            .await
            .unwrap();
        assert!(corrupt_report.packs_installed.is_empty());
        assert_eq!(corrupt_report.packs_rejected, vec!["tiny-alien".to_string()]);
        assert!(!packs_c.join("tiny-alien").exists());
        // No staging leftovers left behind.
        assert_eq!(fs::read_dir(&packs_c).unwrap().count(), 0);
        corrupt_server.abort();

        // 3. Server-side traversal & non-generated pack checks.
        let same_peer = AuthenticatedPeer {
            peer_id: "bedroom".into(),
            unit_id: "unit-bedroom".into(),
            name: "Bedroom".into(),
            scope: LinkScope::SameHome,
            capabilities: PeerCapabilities::for_scope(LinkScope::SameHome),
        };
        assert!(
            svc_a
                .resolve_shared_sound_pack_file(&same_peer, &packs_a, "tiny-alien", "../duck/pack.toml")
                .is_err()
        );
        assert!(
            svc_a
                .resolve_shared_sound_pack_file(&same_peer, &packs_a, "../etc", "passwd")
                .is_err()
        );
        assert!(
            svc_a
                .resolve_shared_sound_pack_file(&same_peer, &packs_a, "duck", "pack.toml")
                .is_err(),
            "curated non-generated pack must not be served"
        );
        #[cfg(unix)]
        {
            let secret_outside = dir_a.path().join("outside-secret.txt");
            fs::write(&secret_outside, b"top-secret").unwrap();
            let sym_path = packs_a.join("tiny-alien").join("leak.txt");
            std::os::unix::fs::symlink(&secret_outside, &sym_path).unwrap();
            assert!(
                svc_a
                    .resolve_shared_sound_pack_file(&same_peer, &packs_a, "tiny-alien", "leak.txt")
                    .is_err(),
                "symlink inside sound pack must be rejected"
            );
            assert!(
                list_local_generated_sound_packs(&packs_a).unwrap().is_empty(),
                "pack containing a symlink must not be exported in catalog"
            );
            fs::remove_file(&sym_path).unwrap();
        }

        // Disabling `sync_sounds` on a SameHome peer blocks sync cleanly before network I/O.
        svc_b.update_peer_sync_sounds(&peer_id, false).unwrap();
        let disabled_err = svc_b
            .sync_generated_sound_packs_from_peer(&peer_id, &packs_b)
            .await
            .unwrap_err();
        assert!(disabled_err.contains("disabled"));

        // 4. FamilyHome scope refusal (both client-side and server-side).
        let family_peer = AuthenticatedPeer {
            peer_id: "parents".into(),
            unit_id: "unit-parents".into(),
            name: "Parents House".into(),
            scope: LinkScope::FamilyHome,
            capabilities: PeerCapabilities::for_scope(LinkScope::FamilyHome),
        };
        assert!(
            svc_a
                .build_peer_sound_packs_catalog(&family_peer, &packs_a)
                .is_err()
        );
        assert!(
            svc_a
                .resolve_shared_sound_pack_file(&family_peer, &packs_a, "tiny-alien", "pack.toml")
                .is_err()
        );

        let dir_d = tempdir().unwrap();
        let svc_d = FamilyLinkService::new(dir_d.path().to_path_buf(), "Parents".into(), true);
        let fam_peer_id = link_local_test_peers(
            &svc_a,
            &svc_d,
            "https://kitchen.example.home",
            LinkScope::FamilyHome,
        );
        let fam_err = svc_d
            .sync_generated_sound_packs_from_peer(&fam_peer_id, &dir_d.path().join("packs"))
            .await
            .unwrap_err();
        assert!(fam_err.contains("same_home"));
    }

    #[tokio::test]
    async fn same_home_sound_pack_sync_rejects_unsafe_extension_and_shadowing_id() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let packs_a = dir_a.path().join("packs");
        let packs_b = dir_b.path().join("packs");

        // 1. Pack containing an unsafe `.sh` file.
        write_test_sound_pack(&packs_a, "script-pack", true);
        fs::write(packs_a.join("script-pack/payload.sh"), b"#!/bin/sh\necho pwn\n").unwrap();

        // 2. Pack whose `pack.toml` declares `id = "duck"` inside directory `shadow-pack`.
        write_test_sound_pack(&packs_a, "shadow-pack", true);
        let shadow_toml = fs::read_to_string(packs_a.join("shadow-pack/pack.toml"))
            .unwrap()
            .replace("id = \"shadow-pack\"", "id = \"duck\"");
        fs::write(packs_a.join("shadow-pack/pack.toml"), shadow_toml).unwrap();

        let svc_a = std::sync::Arc::new(FamilyLinkService::new(
            dir_a.path().to_path_buf(),
            "Kitchen".into(),
            true,
        ));
        let svc_b = FamilyLinkService::new(dir_b.path().to_path_buf(), "Bedroom".into(), true);

        let (url, server) = spawn_mock_sound_pack_peer(
            std::sync::Arc::clone(&svc_a),
            packs_a.clone(),
            MockPackFault::None,
        )
        .await;
        let peer_id = link_local_test_peers(&svc_a, &svc_b, &url, LinkScope::SameHome);

        let report = svc_b
            .sync_generated_sound_packs_from_peer(&peer_id, &packs_b)
            .await
            .unwrap();
        assert!(report.packs_installed.is_empty());
        assert!(report.packs_rejected.contains(&"script-pack".to_string()));
        assert!(report.packs_rejected.contains(&"shadow-pack".to_string()));
        assert!(!packs_b.join("script-pack").exists());
        assert!(!packs_b.join("shadow-pack").exists());
        assert!(!packs_b.join("duck").exists());

        server.abort();
    }

    #[test]
    fn agent_timers_backup_restores_on_same_device_and_preserves_local_on_new_room_unit() {
        use crate::backup::{
            BackupOptions, RestoreMode, RestoreOptions, ensure_recovery_key,
            export_encrypted_backup, restore_encrypted_backup_with_options,
        };
        use crate::state::AGENT_TIMERS_FILENAME;

        let src_dir = tempdir().unwrap();
        let src_state = src_dir.path();
        let src_timers = br#"{"next_id":2,"timers":[{"id":"timer-2","label":"Kitchen Tea","duration_secs":180,"created_at":"2026-12-02T10:00:00Z","fires_at":"2026-12-02T10:03:00Z"}]}"#;
        fs::write(src_state.join(AGENT_TIMERS_FILENAME), src_timers).unwrap();

        let key = ensure_recovery_key(src_state).unwrap();
        let exported = export_encrypted_backup(
            src_state,
            &BackupOptions {
                include_packs: false,
                config_path: None,
            },
        )
        .unwrap();

        // SameDevice restores agent-timers.json cleanly.
        let same_dir = tempdir().unwrap();
        restore_encrypted_backup_with_options(
            same_dir.path(),
            &exported.bytes,
            &key,
            None,
            &RestoreOptions {
                mode: RestoreMode::SameDevice,
                preserve_device_local: false,
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(same_dir.path().join(AGENT_TIMERS_FILENAME)).unwrap(),
            src_timers
        );

        // NewRoomUnit preserves target unit's local agent-timers.json.
        let room_dir = tempdir().unwrap();
        let dst_timers = br#"{"next_id":5,"timers":[{"id":"timer-5","label":"Bedroom Nap","duration_secs":600,"created_at":"2026-12-02T10:00:00Z","fires_at":"2026-12-02T10:10:00Z"}]}"#;
        fs::write(room_dir.path().join(AGENT_TIMERS_FILENAME), dst_timers).unwrap();
        restore_encrypted_backup_with_options(
            room_dir.path(),
            &exported.bytes,
            &key,
            None,
            &RestoreOptions {
                mode: RestoreMode::NewRoomUnit,
                preserve_device_local: true,
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(room_dir.path().join(AGENT_TIMERS_FILENAME)).unwrap(),
            dst_timers
        );
    }

    #[test]
    fn unit_id_persists_across_restarts_even_without_linked_peers() {
        let dir = tempdir().unwrap();
        let first = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), true);
        let first_id = first.unit_id();
        assert!(!first_id.is_empty());
        assert!(dir.path().join(LINKED_UNITS_FILE).is_file());
        drop(first);

        let second = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), true);
        assert_eq!(second.unit_id(), first_id, "unit_id must stay stable across restarts");
    }

    #[test]
    fn concurrent_fresh_constructors_agree_on_one_persisted_unit_id() {
        let dir = tempdir().unwrap();
        let p1 = dir.path().to_path_buf();
        let p2 = dir.path().to_path_buf();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b1 = std::sync::Arc::clone(&barrier);
        let b2 = std::sync::Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            b1.wait();
            FamilyLinkService::new(p1, "Kitchen".into(), true).unit_id()
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            FamilyLinkService::new(p2, "Kitchen".into(), true).unit_id()
        });
        let id1 = t1.join().unwrap();
        let id2 = t2.join().unwrap();
        let reopened = FamilyLinkService::new(dir.path().to_path_buf(), "Kitchen".into(), true).unit_id();
        assert_eq!(id1, id2, "concurrent startup must agree on one unit_id");
        assert_eq!(id1, reopened);
    }

    #[test]
    fn startup_preserves_partial_and_corrupt_linked_units_files() {
        // 1. Missing unit_name in existing linked-units.json keeps saved unit_id and shared albums.
        let dir_partial = tempdir().unwrap();
        let partial_path = dir_partial.path().join(LINKED_UNITS_FILE);
        fs::write(
            &partial_path,
            r#"{"unit_id":"saved-id-123","shared_photo_albums":["summer"]}"#,
        )
        .unwrap();
        let svc = FamilyLinkService::new(dir_partial.path().to_path_buf(), "Kitchen".into(), true);
        assert_eq!(svc.unit_id(), "saved-id-123");
        assert_eq!(svc.unit_name(), "Kitchen");
        assert_eq!(svc.shared_photo_albums(), vec!["summer".to_string()]);

        // 2. Unparseable existing file is never overwritten on startup.
        let dir_corrupt = tempdir().unwrap();
        let corrupt_path = dir_corrupt.path().join(LINKED_UNITS_FILE);
        fs::write(&corrupt_path, b"{corrupt-recoverable-json").unwrap();
        let _svc2 = FamilyLinkService::new(dir_corrupt.path().to_path_buf(), "Kitchen".into(), true);
        assert_eq!(fs::read(&corrupt_path).unwrap(), b"{corrupt-recoverable-json");

        // 3. Empty `{}` primary falls back to valid `.bak` without overwriting `.bak` with `{}`.
        let dir_empty = tempdir().unwrap();
        let primary_path = dir_empty.path().join(LINKED_UNITS_FILE);
        let bak_path = backup_sidecar_path(&primary_path).unwrap();
        let bak_json = r#"{"unit_id":"bak-id-999","unit_name":"Kitchen","shared_photo_albums":["trips"]}"#;
        fs::write(&primary_path, b"{}").unwrap();
        fs::write(&bak_path, bak_json).unwrap();
        let svc3 = FamilyLinkService::new(dir_empty.path().to_path_buf(), "Kitchen".into(), true);
        assert_eq!(svc3.unit_id(), "bak-id-999");
        assert_eq!(svc3.shared_photo_albums(), vec!["trips".to_string()]);
        assert_eq!(fs::read_to_string(&bak_path).unwrap(), bak_json);
    }
}
