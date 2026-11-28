// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Linked Units, Multi-Home Family Link, Shared Family Events & Calm Notes (ADR 0027).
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
use std::fmt::{self, Write as _};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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
use crate::policy::sanitize_text;
use crate::screensaver::{
    DEFAULT_MAX_LONG_EDGE, LocalPhotoMeta, ScreensaverService, process_and_strip_photo,
};
use crate::state::FocusMode;
use crate::voice::ensure_rustls_crypto_provider;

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
const MAX_NOTE_CHARS: usize = 140;
const DEFAULT_NOTE_TTL_HOURS: u64 = 24;
const MAX_ACTIVE_NOTES: usize = 32;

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
    unit_id: String,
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
    allow_loopback_http_for_tests: bool,
    http: Client,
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

        let clean_default_name = sanitize_label(&unit_name, 48).unwrap_or_else(|| "Quack".into());
        let link_path = state_dir.join(LINKED_UNITS_FILE);
        let loaded_links: Option<StoredLinkState> = load_json_with_bak(&link_path);
        let link_state = match loaded_links {
            Some(mut st) => {
                if st.unit_id.trim().is_empty() {
                    st.unit_id = Uuid::new_v4().to_string();
                }
                if st.unit_name.trim().is_empty() {
                    st.unit_name = clean_default_name;
                }
                st
            }
            None => StoredLinkState {
                unit_id: Uuid::new_v4().to_string(),
                unit_name: clean_default_name,
                peers: Vec::new(),
                shared_photo_albums: Vec::new(),
            },
        };

        let events_path = state_dir.join(FAMILY_EVENTS_FILE);
        let events_state: StoredEventsState =
            load_json_with_bak(&events_path).unwrap_or_default();

        Self {
            state_dir,
            allow_loopback_http_for_tests,
            http,
            link_state: Mutex::new(link_state),
            events_state: Mutex::new(events_state),
            pending_invites: Mutex::new(Vec::new()),
            invite_failures: Mutex::new(Vec::new()),
        }
    }

    pub fn unit_id(&self) -> String {
        self.link_state.lock().unwrap().unit_id.clone()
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
        let resp = self
            .http
            .post(&endpoint)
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
        let mut caps = accepted.capabilities;
        if accepted.scope == LinkScope::FamilyHome {
            caps.sync_focus = false;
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
            for ev in feed.events {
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
            for item in feed.shared_photos {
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
    if raw.chars().any(char::is_control) {
        return Err("peer URL contains control characters".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("peer URL is empty".into());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "invalid peer URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("peer URL must not embed credentials".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("peer base URL must not contain query or fragment".into());
    }
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("peer URL scheme must be http or https".into());
    }

    let Some(raw_host) = parsed.host_str().map(str::trim).filter(|h| !h.is_empty()) else {
        return Err("peer URL missing host".into());
    };
    let host_unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let is_loopback = if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err("peer URL points to a forbidden IP range".into());
        }
        ip.is_loopback()
    } else {
        let lower = host_unbracketed.to_ascii_lowercase();
        if lower == "0.0.0.0" {
            return Err("peer URL has invalid host".into());
        }
        lower == "localhost" || lower.ends_with(".localhost")
    };

    if scope == LinkScope::FamilyHome
        && scheme != "https"
        && !(allow_loopback_http_for_tests && is_loopback)
    {
        return Err("family_home peer URLs require https://".into());
    }

    Ok(parsed)
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_unspecified() || v6.is_multicast() || is_link_local
        }
    }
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

#[allow(deprecated)]
fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; N];
    rng.fill(&mut buf)
        .map_err(|_| "system CSPRNG failure".to_string())?;
    Ok(buf)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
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
}
