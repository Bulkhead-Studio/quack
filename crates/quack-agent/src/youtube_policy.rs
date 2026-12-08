// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube Kids/Calm policy engine and bounded local watch history.
//!
//! Scope invariant (`DECISIONS.md`):
//! - `household_allowlist` is Household-Shared and synced across `SameHome` peers with
//!   monotonic `(timestamp_ms, unit_id)` revision fencing.
//! - `room` (Kids Mode toggle, Calm Browse, daily cap, bedtime schedule, external receiver
//!   blocking) is strictly Device-Local and never overwritten by household allowlist sync.
//! - Watch-time budget uses monotonic elapsed seconds and forward-only NTP-sane date
//!   rollover (`current_ymd > stored_ymd && current_year >= 2025`), so cold boots before
//!   NTP sync never reset daily limits.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Datelike, Timelike};
use serde::{Deserialize, Serialize};

use crate::backup::{read_private_regular_file, write_file_atomic_durable};
use crate::policy::sanitize_text;

pub const YOUTUBE_POLICY_FILE: &str = "youtube-policy.json";
pub const YOUTUBE_HISTORY_FILE: &str = "youtube-history.json";
pub const MAX_YOUTUBE_HISTORY_ENTRIES: usize = 30;
pub const MAX_ALLOWLIST_CHANNELS: usize = 200;
const MAX_POLICY_FILE_BYTES: usize = 128 * 1024;
const MAX_HISTORY_FILE_BYTES: usize = 128 * 1024;
const MIN_NTP_SANE_YEAR: i32 = 2025;
const WATCH_PERSIST_INTERVAL_SECS: u64 = 30;

/// Clock callback returning `(year, yyyymmdd, local_hour_0_to_23)`.
pub type PolicyClockFn = Arc<dyn Fn() -> (i32, u32, u8) + Send + Sync>;

fn system_local_date_hour() -> (i32, u32, u8) {
    let now = chrono::Local::now();
    let year = now.year();
    let ymd = if year > 0 {
        (year as u32)
            .saturating_mul(10_000)
            .saturating_add(now.month().saturating_mul(100))
            .saturating_add(now.day())
    } else {
        0
    };
    (year, ymd, now.hour().min(23) as u8)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn now_unix_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// Validate a canonical YouTube channel ID (`UC...` or `^[A-Za-z0-9_-]{8,40}$`).
pub fn is_valid_channel_id(raw: &str) -> bool {
    let len = raw.len();
    (8..=40).contains(&len)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// One household-curated YouTube channel allowlisted for Kids Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedYouTubeChannel {
    pub channel_id: String,
    pub name: String,
}

impl AllowedYouTubeChannel {
    pub fn validated(channel_id: &str, name: &str) -> Result<Self, String> {
        let clean_id = channel_id.trim();
        if !is_valid_channel_id(clean_id) {
            return Err("invalid YouTube channel_id (expected 8..=40 ASCII [A-Za-z0-9_-])".into());
        }
        let clean_name = sanitize_text(name.trim(), 80);
        let final_name = if clean_name.trim().is_empty() {
            clean_id.to_string()
        } else {
            clean_name
        };
        Ok(Self {
            channel_id: clean_id.to_string(),
            name: final_name,
        })
    }
}

fn validate_allowlist(raw: Vec<AllowedYouTubeChannel>) -> Result<Vec<AllowedYouTubeChannel>, String> {
    if raw.len() > MAX_ALLOWLIST_CHANNELS {
        return Err(format!(
            "household_allowlist exceeds maximum of {MAX_ALLOWLIST_CHANNELS} channels"
        ));
    }
    let mut seen = HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let valid = AllowedYouTubeChannel::validated(&entry.channel_id, &entry.name)?;
        if seen.insert(valid.channel_id.clone()) {
            out.push(valid);
        }
    }
    Ok(out)
}

/// Lamport-style monotonic revision matching `HaFlockRevision` lexicographical order `(timestamp_ms, unit_id)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct YouTubePolicyRevision {
    pub timestamp_ms: u64,
    pub unit_id: String,
}

fn default_daily_limit_mins() -> u32 {
    30
}

fn default_bedtime_start_hour() -> u8 {
    20
}

fn default_bedtime_end_hour() -> u8 {
    7
}

fn default_true() -> bool {
    true
}

/// Device-Local room schedule and Kids/Calm policy controls (never overwritten by household sync).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomYouTubePolicy {
    #[serde(default)]
    pub calm_browse: bool,
    #[serde(default)]
    pub kids_mode_enabled: bool,
    #[serde(default = "default_daily_limit_mins")]
    pub daily_limit_mins: u32,
    #[serde(default = "default_bedtime_start_hour")]
    pub bedtime_start_hour: u8,
    #[serde(default = "default_bedtime_end_hour")]
    pub bedtime_end_hour: u8,
    #[serde(default)]
    pub count_audio_only_towards_limit: bool,
    #[serde(default)]
    pub allow_music_during_bedtime: bool,
    #[serde(default = "default_true")]
    pub block_external_receivers_in_kids_mode: bool,
}

impl Default for RoomYouTubePolicy {
    fn default() -> Self {
        Self {
            calm_browse: false,
            kids_mode_enabled: false,
            daily_limit_mins: default_daily_limit_mins(),
            bedtime_start_hour: default_bedtime_start_hour(),
            bedtime_end_hour: default_bedtime_end_hour(),
            count_audio_only_towards_limit: false,
            allow_music_during_bedtime: false,
            block_external_receivers_in_kids_mode: true,
        }
    }
}

impl RoomYouTubePolicy {
    pub fn normalized(mut self) -> Self {
        self.daily_limit_mins = self.daily_limit_mins.min(600);
        self.bedtime_start_hour = self.bedtime_start_hour.min(23);
        self.bedtime_end_hour = self.bedtime_end_hour.min(23);
        self
    }

    fn daily_limit_secs(&self) -> u64 {
        u64::from(self.daily_limit_mins.min(600)).saturating_mul(60)
    }
}

/// Returns `true` when `current_hour` falls inside `[start_hour, end_hour)` with overnight wrap-around.
pub fn is_in_bedtime_window(start_hour: u8, end_hour: u8, current_hour: u8) -> bool {
    let start = start_hour.min(23);
    let end = end_hour.min(23);
    let hour = current_hour.min(23);
    if start == end {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YouTubePolicyStatus {
    pub used_secs_today: u64,
    pub remaining_secs_today: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    pub unlocked_for_today: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YouTubePolicySnapshot {
    pub revision: YouTubePolicyRevision,
    pub household_allowlist: Vec<AllowedYouTubeChannel>,
    pub room: RoomYouTubePolicy,
    pub status: YouTubePolicyStatus,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YouTubePolicyUpdate {
    #[serde(default)]
    pub household_allowlist: Option<Vec<AllowedYouTubeChannel>>,
    #[serde(default)]
    pub room: Option<RoomYouTubePolicy>,
    #[serde(default)]
    pub unlock_today: Option<bool>,
    #[serde(default)]
    pub reset_used_today: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedYouTubePolicy {
    #[serde(default)]
    revision: YouTubePolicyRevision,
    #[serde(default)]
    household_allowlist: Vec<AllowedYouTubeChannel>,
    #[serde(default)]
    room: RoomYouTubePolicy,
    #[serde(default)]
    used_secs_today: u64,
    #[serde(default)]
    usage_date_ymd: u32,
    #[serde(default)]
    unlocked_for_today: bool,
}

impl PersistedYouTubePolicy {
    fn normalized(mut self) -> Self {
        self.room = self.room.normalized();
        let mut seen = HashSet::new();
        self.household_allowlist = self
            .household_allowlist
            .into_iter()
            .filter_map(|c| AllowedYouTubeChannel::validated(&c.channel_id, &c.name).ok())
            .filter(|c| seen.insert(c.channel_id.clone()))
            .take(MAX_ALLOWLIST_CHANNELS)
            .collect();
        self
    }

    fn is_kids_mode_active(&self) -> bool {
        self.room.kids_mode_enabled && !self.unlocked_for_today
    }

    /// Forward-only NTP-sane date rollover. Never resets usage if `current_year < 2025`
    /// (e.g., cold boot at 1970-01-01 before NTP sync).
    fn maybe_rollover(&mut self, current_year: i32, current_ymd: u32) -> bool {
        if current_year < MIN_NTP_SANE_YEAR || current_ymd == 0 {
            return false;
        }
        if self.usage_date_ymd == 0 {
            self.usage_date_ymd = current_ymd;
            return true;
        }
        if current_ymd > self.usage_date_ymd {
            self.used_secs_today = 0;
            self.unlocked_for_today = false;
            self.usage_date_ymd = current_ymd;
            return true;
        }
        false
    }

    fn blocked_reason_at(&self, is_audio_only: bool, is_music: bool, hour: u8) -> Option<String> {
        if !self.is_kids_mode_active() {
            return None;
        }
        if is_in_bedtime_window(self.room.bedtime_start_hour, self.room.bedtime_end_hour, hour)
            && !(is_music && self.room.allow_music_during_bedtime)
        {
            return Some("bedtime".to_string());
        }
        let limit_secs = self.room.daily_limit_secs();
        let counts_toward_limit = !is_audio_only || self.room.count_audio_only_towards_limit;
        if limit_secs > 0 && counts_toward_limit && self.used_secs_today >= limit_secs {
            return Some("daily_limit".to_string());
        }
        None
    }

    fn to_snapshot(&self, hour: u8) -> YouTubePolicySnapshot {
        let limit_secs = self.room.daily_limit_secs();
        let remaining_secs_today = limit_secs.saturating_sub(self.used_secs_today);
        let blocked_reason = self.blocked_reason_at(false, false, hour);
        YouTubePolicySnapshot {
            revision: self.revision.clone(),
            household_allowlist: self.household_allowlist.clone(),
            room: self.room.clone(),
            status: YouTubePolicyStatus {
                used_secs_today: self.used_secs_today,
                remaining_secs_today,
                blocked_reason,
                unlocked_for_today: self.unlocked_for_today,
            },
        }
    }
}

struct PolicyStoreInner {
    persisted: PersistedYouTubePolicy,
    unsaved_watch_secs: u64,
    last_persist_at: Option<Instant>,
}

/// Thread-safe, atomically persisted YouTube Kids/Calm policy store.
pub struct YouTubePolicyStore {
    path: Option<PathBuf>,
    unit_id: String,
    inner: Mutex<PolicyStoreInner>,
    clock: std::sync::RwLock<PolicyClockFn>,
}

impl YouTubePolicyStore {
    pub fn open(state_dir: &Path, unit_id: String) -> Self {
        let path = state_dir.join(YOUTUBE_POLICY_FILE);
        let persisted = read_private_regular_file(&path, MAX_POLICY_FILE_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<PersistedYouTubePolicy>(&bytes).ok())
            .map(PersistedYouTubePolicy::normalized)
            .unwrap_or_default();
        Self {
            path: Some(path),
            unit_id,
            inner: Mutex::new(PolicyStoreInner {
                persisted,
                unsaved_watch_secs: 0,
                last_persist_at: None,
            }),
            clock: std::sync::RwLock::new(Arc::new(system_local_date_hour)),
        }
    }

    pub fn in_memory(unit_id: String) -> Self {
        Self {
            path: None,
            unit_id,
            inner: Mutex::new(PolicyStoreInner {
                persisted: PersistedYouTubePolicy::default(),
                unsaved_watch_secs: 0,
                last_persist_at: None,
            }),
            clock: std::sync::RwLock::new(Arc::new(system_local_date_hour)),
        }
    }

    /// Override the `(year, yyyymmdd, hour)` clock source for deterministic testing.
    pub fn with_clock(self, clock: PolicyClockFn) -> Self {
        *self.clock.write().unwrap() = clock;
        self
    }

    /// Update the `(year, yyyymmdd, hour)` clock source at runtime for deterministic testing.
    pub fn set_clock(&self, clock: PolicyClockFn) {
        *self.clock.write().unwrap() = clock;
    }

    fn current_date_hour(&self) -> (i32, u32, u8) {
        let clock = Arc::clone(&self.clock.read().unwrap());
        clock()
    }

    fn persist_snapshot(&self, persisted: &PersistedYouTubePolicy) -> Result<(), String> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(persisted)
            .map_err(|e| format!("serialize youtube policy: {e}"))?;
        write_file_atomic_durable(path, &bytes, 0o600)
            .map_err(|e| format!("persist youtube policy: {e}"))
    }

    pub fn snapshot(&self) -> YouTubePolicySnapshot {
        let (year, ymd, hour) = self.current_date_hour();
        let (snap, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let snap = inner.persisted.to_snapshot(hour);
            let to_persist = rolled.then(|| inner.persisted.clone());
            (snap, to_persist)
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        snap
    }

    pub fn apply_owner_update(
        &self,
        update: YouTubePolicyUpdate,
    ) -> Result<YouTubePolicySnapshot, String> {
        let validated_allowlist = match update.household_allowlist {
            Some(list) => Some(validate_allowlist(list)?),
            None => None,
        };
        let normalized_room = match update.room {
            Some(room) => {
                if room.bedtime_start_hour > 23 || room.bedtime_end_hour > 23 {
                    return Err("bedtime hours must be within 0..=23".into());
                }
                Some(room.normalized())
            }
            None => None,
        };
        let (year, ymd, hour) = self.current_date_hour();
        let (snap, persisted_clone, kids_enabled, calm_browse, allowlist_len) = {
            let mut inner = self.inner.lock().unwrap();
            let _ = inner.persisted.maybe_rollover(year, ymd);
            let allowlist_changed = validated_allowlist.is_some();
            if let Some(list) = validated_allowlist {
                inner.persisted.household_allowlist = list;
            }
            if let Some(room) = normalized_room {
                inner.persisted.room = room;
            }
            if let Some(unlock) = update.unlock_today {
                inner.persisted.unlocked_for_today = unlock;
            }
            if update.reset_used_today == Some(true) {
                inner.persisted.used_secs_today = 0;
            }
            // Only advance the Household-Shared allowlist sync revision when `household_allowlist`
            // is updated; Device-Local room edits must never cause `409 stale_revision` conflicts
            // against peer household allowlist pushes.
            if allowlist_changed {
                let next_ts =
                    now_unix_ms().max(inner.persisted.revision.timestamp_ms.saturating_add(1));
                inner.persisted.revision = YouTubePolicyRevision {
                    timestamp_ms: next_ts,
                    unit_id: self.unit_id.clone(),
                };
            }
            inner.unsaved_watch_secs = 0;
            inner.last_persist_at = Some(Instant::now());
            let snap = inner.persisted.to_snapshot(hour);
            (
                snap,
                inner.persisted.clone(),
                inner.persisted.room.kids_mode_enabled,
                inner.persisted.room.calm_browse,
                inner.persisted.household_allowlist.len(),
            )
        };
        self.persist_snapshot(&persisted_clone)?;
        tracing::info!(
            event = "yt_policy_updated",
            kids_mode_enabled = kids_enabled,
            calm_browse = calm_browse,
            allowlist_len = allowlist_len,
            "updated youtube kids/calm policy"
        );
        Ok(snap)
    }

    /// Apply a `SameHome` household allowlist sync revision.
    ///
    /// Strictly updates ONLY `household_allowlist` + `revision` and preserves Device-Local `room`
    /// settings and local daily watch usage. Returns `Err("stale_revision")` when
    /// `(incoming_rev.timestamp_ms, &incoming_rev.unit_id) <= (cur.timestamp_ms, &cur.unit_id)`.
    pub fn apply_household_allowlist_sync(
        &self,
        incoming_rev: YouTubePolicyRevision,
        allowlist: Vec<AllowedYouTubeChannel>,
    ) -> Result<bool, String> {
        let clean_unit = sanitize_text(incoming_rev.unit_id.trim(), 128);
        if clean_unit.is_empty() {
            return Err("incoming revision missing unit_id".into());
        }
        let validated_allowlist = validate_allowlist(allowlist)?;
        let normalized_rev = YouTubePolicyRevision {
            timestamp_ms: incoming_rev.timestamp_ms,
            unit_id: clean_unit,
        };
        let (persisted_clone, allowlist_len) = {
            let mut inner = self.inner.lock().unwrap();
            let cur = &inner.persisted.revision;
            if (normalized_rev.timestamp_ms, normalized_rev.unit_id.as_str())
                <= (cur.timestamp_ms, cur.unit_id.as_str())
            {
                return Err("stale_revision".into());
            }
            inner.persisted.household_allowlist = validated_allowlist;
            inner.persisted.revision = normalized_rev;
            let len = inner.persisted.household_allowlist.len();
            (inner.persisted.clone(), len)
        };
        self.persist_snapshot(&persisted_clone)?;
        tracing::info!(
            event = "yt_policy_allowlist_synced",
            allowlist_len = allowlist_len,
            "synced household youtube allowlist"
        );
        Ok(true)
    }

    /// Reload `youtube-policy.json` from disk (e.g. after encrypted backup restore).
    ///
    /// Returns `Ok(true)` if `kids_mode_enabled` transitioned `true -> false` or if the
    /// `household_allowlist` widened with previously disallowed channel IDs so the caller
    /// can surface an anti-downgrade warning.
    pub fn reload_from_disk_with_antidowngrade(&self) -> Result<bool, String> {
        let Some(ref path) = self.path else {
            return Ok(false);
        };
        let Some(bytes) = read_private_regular_file(path, MAX_POLICY_FILE_BYTES)
            .map_err(|e| format!("read youtube policy from disk: {e}"))?
        else {
            return Ok(false);
        };
        let mut loaded = serde_json::from_slice::<PersistedYouTubePolicy>(&bytes)
            .map_err(|e| format!("parse youtube policy from disk: {e}"))?
            .normalized();

        let (downgraded, kids_disabled, allowlist_widened, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let prev = &inner.persisted;
            let kids_disabled = prev.room.kids_mode_enabled && !loaded.room.kids_mode_enabled;
            let prev_ids: HashSet<&str> = prev
                .household_allowlist
                .iter()
                .map(|c| c.channel_id.as_str())
                .collect();
            let allowlist_widened = loaded
                .household_allowlist
                .iter()
                .any(|c| !prev_ids.contains(c.channel_id.as_str()));
            // Preserve monotonic daily watch usage if backup predates or matches today's usage date,
            // and persist the merged file durably so an immediate restart cannot lose preserved usage.
            let mut usage_preserved = false;
            if prev.usage_date_ymd > 0 && loaded.usage_date_ymd <= prev.usage_date_ymd {
                let merged_used = loaded.used_secs_today.max(prev.used_secs_today);
                if loaded.usage_date_ymd != prev.usage_date_ymd
                    || merged_used != loaded.used_secs_today
                {
                    loaded.usage_date_ymd = prev.usage_date_ymd;
                    loaded.used_secs_today = merged_used;
                    usage_preserved = true;
                }
            }
            let to_persist = usage_preserved.then(|| loaded.clone());
            inner.persisted = loaded;
            inner.unsaved_watch_secs = 0;
            inner.last_persist_at = Some(Instant::now());
            (
                kids_disabled || allowlist_widened,
                kids_disabled,
                allowlist_widened,
                to_persist,
            )
        };
        if let Some(merged) = to_persist {
            self.persist_snapshot(&merged)?;
        }
        if downgraded {
            tracing::warn!(
                event = "yt_policy_restore_downgrade",
                kids_disabled = kids_disabled,
                allowlist_widened = allowlist_widened,
                "youtube policy reload relaxed kids mode or widened allowlist"
            );
        }
        Ok(downgraded)
    }

    pub fn is_kids_mode_active(&self) -> bool {
        let (year, ymd, _) = self.current_date_hour();
        let (active, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let active = inner.persisted.is_kids_mode_active();
            (active, rolled.then(|| inner.persisted.clone()))
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        active
    }

    pub fn is_calm_browse(&self) -> bool {
        let (year, ymd, _) = self.current_date_hour();
        let (calm, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let calm = inner.persisted.room.calm_browse || inner.persisted.is_kids_mode_active();
            (calm, rolled.then(|| inner.persisted.clone()))
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        calm
    }

    pub fn should_block_external_receivers(&self) -> bool {
        let (year, ymd, _) = self.current_date_hour();
        let (block, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let block = inner.persisted.is_kids_mode_active()
                && inner.persisted.room.block_external_receivers_in_kids_mode;
            (block, rolled.then(|| inner.persisted.clone()))
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        block
    }

    pub fn blocked_reason(&self, is_audio_only: bool, is_music: bool) -> Option<String> {
        let (year, ymd, hour) = self.current_date_hour();
        let (reason, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let reason = inner.persisted.blocked_reason_at(is_audio_only, is_music, hour);
            (reason, rolled.then(|| inner.persisted.clone()))
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        reason
    }

    /// Deterministic helper evaluating bedtime & daily limits at an explicit local `hour` (`0..=23`).
    pub fn blocked_reason_at_hour(
        &self,
        is_audio_only: bool,
        is_music: bool,
        hour: u8,
    ) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .persisted
            .blocked_reason_at(is_audio_only, is_music, hour)
    }

    /// Fail-closed allowlist check: returns `true` when Kids Mode is inactive; in Kids Mode,
    /// returns `false` whenever `channel_id` is `None`, blank, or not an exact case-sensitive
    /// match in `household_allowlist`.
    pub fn is_channel_allowed(&self, channel_id: Option<&str>) -> bool {
        let (year, ymd, _) = self.current_date_hour();
        let (allowed, to_persist) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            let allowed = if !inner.persisted.is_kids_mode_active() {
                true
            } else {
                match channel_id.map(str::trim).filter(|s| !s.is_empty()) {
                    None => false,
                    Some(cid) => inner
                        .persisted
                        .household_allowlist
                        .iter()
                        .any(|c| c.channel_id == cid),
                }
            };
            (allowed, rolled.then(|| inner.persisted.clone()))
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        allowed
    }

    /// Accumulate daily Kids Mode watch seconds using monotonic elapsed seconds (never wall-clock diffs).
    ///
    /// Performs forward-only NTP-sane date rollover (`current_ymd > stored_ymd && current_year >= 2025`),
    /// persists periodically and on cap hit, and returns `Some("daily_limit")` when the daily limit is reached.
    pub fn record_monotonic_watch_secs(
        &self,
        delta_secs: u64,
        is_audio_only: bool,
    ) -> Option<String> {
        let (year, ymd, _) = self.current_date_hour();
        let (blocked, to_persist, used_secs) = {
            let mut inner = self.inner.lock().unwrap();
            let rolled = inner.persisted.maybe_rollover(year, ymd);
            if !inner.persisted.is_kids_mode_active() {
                return if rolled {
                    let clone = inner.persisted.clone();
                    drop(inner);
                    let _ = self.persist_snapshot(&clone);
                    None
                } else {
                    None
                };
            }
            let counts = !is_audio_only || inner.persisted.room.count_audio_only_towards_limit;
            let limit_secs = inner.persisted.room.daily_limit_secs();
            let mut hit_threshold_now = false;
            if counts && delta_secs > 0 {
                let was_below = limit_secs > 0 && inner.persisted.used_secs_today < limit_secs;
                inner.persisted.used_secs_today =
                    inner.persisted.used_secs_today.saturating_add(delta_secs);
                inner.unsaved_watch_secs = inner.unsaved_watch_secs.saturating_add(delta_secs);
                if was_below && inner.persisted.used_secs_today >= limit_secs {
                    hit_threshold_now = true;
                }
            }
            let at_cap = limit_secs > 0 && counts && inner.persisted.used_secs_today >= limit_secs;
            let periodic_due = inner.unsaved_watch_secs >= WATCH_PERSIST_INTERVAL_SECS
                || (inner.unsaved_watch_secs > 0
                    && inner.last_persist_at.is_none_or(|t| {
                        t.elapsed() >= Duration::from_secs(WATCH_PERSIST_INTERVAL_SECS)
                    }));
            let should_persist = rolled || hit_threshold_now || periodic_due;
            let to_persist = if should_persist {
                inner.unsaved_watch_secs = 0;
                inner.last_persist_at = Some(Instant::now());
                Some(inner.persisted.clone())
            } else {
                None
            };
            let blocked = at_cap.then(|| "daily_limit".to_string());
            (blocked, to_persist, inner.persisted.used_secs_today)
        };
        if let Some(p) = to_persist {
            let _ = self.persist_snapshot(&p);
        }
        if blocked.is_some() {
            tracing::info!(
                event = "yt_kids_daily_limit_reached",
                used_secs_today = used_secs,
                "youtube kids daily watch cap reached"
            );
        }
        blocked
    }

    /// Convenience helper converting a monotonic [`Instant`] elapsed duration into watch seconds.
    pub fn record_monotonic_elapsed_since(
        &self,
        started_at: Instant,
        is_audio_only: bool,
    ) -> Option<String> {
        self.record_monotonic_watch_secs(started_at.elapsed().as_secs(), is_audio_only)
    }
}

/// One local YouTube watch-history / resume entry (excluded from shared backups).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YouTubeHistoryEntry {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub position_secs: u64,
    pub duration_secs: u64,
    #[serde(default)]
    pub audio_only: bool,
    pub updated_at_epoch: i64,
}

/// Bounded local watch history (`youtube-history.json`, max 30 entries, newest first).
pub struct YouTubeHistoryStore {
    path: Option<PathBuf>,
    entries: Mutex<Vec<YouTubeHistoryEntry>>,
}

impl YouTubeHistoryStore {
    pub fn open(state_dir: &Path) -> Self {
        let path = state_dir.join(YOUTUBE_HISTORY_FILE);
        let mut loaded = read_private_regular_file(&path, MAX_HISTORY_FILE_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Vec<YouTubeHistoryEntry>>(&bytes).ok())
            .unwrap_or_default();
        loaded.retain(|e| crate::youtube::is_valid_youtube_video_id(e.video_id.trim()));
        loaded.sort_by(|a, b| b.updated_at_epoch.cmp(&a.updated_at_epoch));
        loaded.truncate(MAX_YOUTUBE_HISTORY_ENTRIES);
        Self {
            path: Some(path),
            entries: Mutex::new(loaded),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Mutex::new(Vec::new()),
        }
    }

    pub fn record_position(&self, mut entry: YouTubeHistoryEntry) {
        let vid = entry.video_id.trim().to_string();
        if !crate::youtube::is_valid_youtube_video_id(&vid) {
            return;
        }
        entry.video_id = vid;
        entry.title = sanitize_text(entry.title.trim(), 160);
        if entry.title.is_empty() {
            entry.title = "YouTube Video".to_string();
        }
        entry.channel = sanitize_text(entry.channel.trim(), 96);
        if entry.channel.is_empty() {
            entry.channel = "YouTube".to_string();
        }
        entry.channel_id = entry
            .channel_id
            .as_deref()
            .map(str::trim)
            .filter(|cid| is_valid_channel_id(cid))
            .map(ToString::to_string);
        if entry.duration_secs > 0 {
            entry.position_secs = entry.position_secs.min(entry.duration_secs);
        }
        if entry.updated_at_epoch <= 0 {
            entry.updated_at_epoch = now_unix_epoch_secs();
        }

        let snapshot = {
            let mut list = self.entries.lock().unwrap();
            if entry.channel_id.is_none()
                && let Some(prev) = list.iter().find(|e| e.video_id == entry.video_id)
            {
                entry.channel_id = prev.channel_id.clone();
            }
            list.retain(|e| e.video_id != entry.video_id);
            list.insert(0, entry);
            list.truncate(MAX_YOUTUBE_HISTORY_ENTRIES);
            list.clone()
        };
        if let Some(ref path) = self.path
            && let Ok(bytes) = serde_json::to_vec_pretty(&snapshot)
        {
            let _ = write_file_atomic_durable(path, &bytes, 0o600);
        }
    }

    pub fn latest(&self) -> Option<YouTubeHistoryEntry> {
        self.entries.lock().unwrap().first().cloned()
    }

    pub fn list(&self, limit: usize) -> Vec<YouTubeHistoryEntry> {
        let cap = limit.min(MAX_YOUTUBE_HISTORY_ENTRIES);
        self.entries
            .lock()
            .unwrap()
            .iter()
            .take(cap)
            .cloned()
            .collect()
    }

    /// Erase all in-memory history and unlink `youtube-history.json` (called on Unpair-All).
    pub fn erase_all(&self) -> Result<(), String> {
        self.entries.lock().unwrap().clear();
        if let Some(ref path) = self.path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove youtube history: {e}")),
            }
        }
        tracing::info!(
            event = "yt_history_erased",
            "erased local youtube watch history"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, Ordering};
    use tempfile::tempdir;

    fn make_clock(
        year: i32,
        ymd: u32,
        hour: u8,
    ) -> (
        PolicyClockFn,
        Arc<AtomicI32>,
        Arc<AtomicU32>,
        Arc<AtomicU8>,
    ) {
        let y = Arc::new(AtomicI32::new(year));
        let d = Arc::new(AtomicU32::new(ymd));
        let h = Arc::new(AtomicU8::new(hour));
        let yc = Arc::clone(&y);
        let dc = Arc::clone(&d);
        let hc = Arc::clone(&h);
        let clock: PolicyClockFn = Arc::new(move || {
            (
                yc.load(Ordering::Acquire),
                dc.load(Ordering::Acquire),
                hc.load(Ordering::Acquire),
            )
        });
        (clock, y, d, h)
    }

    #[test]
    fn allowlist_is_fail_closed_on_none_and_case_sensitive_in_kids_mode() {
        let (clock, _, _, _) = make_clock(2026, 20261208, 14);
        let store = YouTubePolicyStore::in_memory("unit-a".into()).with_clock(clock);

        // Kids mode off: everything allowed including None.
        assert!(!store.is_kids_mode_active());
        assert!(store.is_channel_allowed(None));
        assert!(store.is_channel_allowed(Some("UC1234567890123456789012")));

        // Enable Kids Mode with one allowlisted channel.
        store
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCAllowedChannel00000001".into(),
                    name: "Science Kids".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert!(store.is_kids_mode_active());
        assert!(store.is_calm_browse());
        assert!(store.should_block_external_receivers());

        // Fail-closed on None, empty, wrong case, and unknown channels.
        assert!(!store.is_channel_allowed(None));
        assert!(!store.is_channel_allowed(Some("")));
        assert!(!store.is_channel_allowed(Some("   ")));
        assert!(!store.is_channel_allowed(Some("ucallowedchannel00000001")));
        assert!(!store.is_channel_allowed(Some("UCOtherChannel0000000002")));
        assert!(store.is_channel_allowed(Some("UCAllowedChannel00000001")));

        // Invalid channel ID rejected on update.
        assert!(
            store
                .apply_owner_update(YouTubePolicyUpdate {
                    household_allowlist: Some(vec![AllowedYouTubeChannel {
                        channel_id: "bad!".into(),
                        name: "Bad".into(),
                    }]),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn household_allowlist_sync_rejects_stale_revision_and_preserves_device_local_room() {
        let dir = tempdir().unwrap();
        let (clock, _, _, _) = make_clock(2026, 20261208, 12);
        let store = YouTubePolicyStore::open(dir.path(), "unit-kitchen".into()).with_clock(clock);

        let local_room = RoomYouTubePolicy {
            calm_browse: true,
            kids_mode_enabled: true,
            daily_limit_mins: 45,
            bedtime_start_hour: 19,
            bedtime_end_hour: 8,
            count_audio_only_towards_limit: true,
            allow_music_during_bedtime: true,
            block_external_receivers_in_kids_mode: false,
        };
        let initial = store
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCInitialChannel00000001".into(),
                    name: "Initial".into(),
                }]),
                room: Some(local_room.clone()),
                ..Default::default()
            })
            .unwrap();

        // Stale timestamp or identical (timestamp_ms, unit_id) must fail with "stale_revision".
        let err_same = store
            .apply_household_allowlist_sync(initial.revision.clone(), vec![])
            .unwrap_err();
        assert_eq!(err_same, "stale_revision");

        let err_older = store
            .apply_household_allowlist_sync(
                YouTubePolicyRevision {
                    timestamp_ms: initial.revision.timestamp_ms.saturating_sub(1),
                    unit_id: "unit-zzz".into(),
                },
                vec![],
            )
            .unwrap_err();
        assert_eq!(err_older, "stale_revision");

        // Newer revision updates ONLY household_allowlist + revision and preserves Device-Local room.
        let newer_rev = YouTubePolicyRevision {
            timestamp_ms: initial.revision.timestamp_ms + 50,
            unit_id: "unit-living".into(),
        };
        let applied = store
            .apply_household_allowlist_sync(
                newer_rev.clone(),
                vec![AllowedYouTubeChannel {
                    channel_id: "UCSyncedChannel000000002".into(),
                    name: "Synced Channel".into(),
                }],
            )
            .unwrap();
        assert!(applied);

        let after = store.snapshot();
        assert_eq!(after.revision, newer_rev);
        assert_eq!(after.room, local_room);
        assert_eq!(after.household_allowlist.len(), 1);
        assert_eq!(
            after.household_allowlist[0].channel_id,
            "UCSyncedChannel000000002"
        );
    }

    #[test]
    fn monotonic_watch_budget_survives_pre_ntp_reboot_and_rolls_over_forward_only() {
        let dir = tempdir().unwrap();
        let (clock, y, d, _h) = make_clock(2026, 20261208, 15);
        let store = YouTubePolicyStore::open(dir.path(), "unit-kids".into()).with_clock(clock);

        store
            .apply_owner_update(YouTubePolicyUpdate {
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    daily_limit_mins: 1, // 60 seconds
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(store.record_monotonic_watch_secs(40, false), None);
        assert_eq!(store.snapshot().status.used_secs_today, 40);
        assert_eq!(store.snapshot().status.remaining_secs_today, 20);

        // Hit daily cap (40 + 25 = 65 >= 60), persisted immediately on cap hit.
        assert_eq!(
            store.record_monotonic_watch_secs(25, false).as_deref(),
            Some("daily_limit")
        );
        assert_eq!(store.blocked_reason(false, false).as_deref(), Some("daily_limit"));

        // Simulate power-cycle before NTP sync (clock reads 1970-01-01, then 2024-06-01).
        let (reboot_clock, ry, rd, rh) = make_clock(1970, 19700101, 12);
        let reopened =
            YouTubePolicyStore::open(dir.path(), "unit-kids".into()).with_clock(reboot_clock);
        assert_eq!(reopened.snapshot().status.used_secs_today, 65);
        assert_eq!(
            reopened.blocked_reason(false, false).as_deref(),
            Some("daily_limit")
        );

        ry.store(2024, Ordering::Release);
        rd.store(20240601, Ordering::Release);
        assert_eq!(reopened.snapshot().status.used_secs_today, 65);
        assert_eq!(
            reopened.blocked_reason(false, false).as_deref(),
            Some("daily_limit")
        );

        // NTP syncs to same day 2026-12-08: budget still preserved!
        ry.store(2026, Ordering::Release);
        rd.store(20261208, Ordering::Release);
        assert_eq!(reopened.snapshot().status.used_secs_today, 65);

        // Unlock for today clears active lock until tomorrow.
        reopened
            .apply_owner_update(YouTubePolicyUpdate {
                unlock_today: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(!reopened.is_kids_mode_active());
        assert_eq!(reopened.blocked_reason(false, false), None);

        // Forward rollover to 2026-12-09 resets used_secs_today AND unlocked_for_today!
        rd.store(20261209, Ordering::Release);
        rh.store(10, Ordering::Release);
        let next_day = reopened.snapshot();
        assert_eq!(next_day.status.used_secs_today, 0);
        assert_eq!(next_day.status.remaining_secs_today, 60);
        assert!(!next_day.status.unlocked_for_today);
        assert!(reopened.is_kids_mode_active());
        assert_eq!(reopened.blocked_reason(false, false), None);
        let _ = (y, d);
    }

    #[test]
    fn bedtime_wraparound_and_audio_only_music_exceptions_work() {
        let (clock, _y, _d, h) = make_clock(2026, 20261208, 19);
        let store = YouTubePolicyStore::in_memory("unit-bed".into()).with_clock(clock);

        store
            .apply_owner_update(YouTubePolicyUpdate {
                room: Some(RoomYouTubePolicy {
                    calm_browse: false,
                    kids_mode_enabled: true,
                    daily_limit_mins: 1, // 60s
                    bedtime_start_hour: 20,
                    bedtime_end_hour: 7,
                    count_audio_only_towards_limit: false,
                    allow_music_during_bedtime: true,
                    block_external_receivers_in_kids_mode: true,
                }),
                ..Default::default()
            })
            .unwrap();

        // Hour 19: awake.
        assert_eq!(store.blocked_reason(false, false), None);
        // Hour 20, 23, 0, 6: bedtime blocks video & non-music audio, allows music.
        for bed_hour in [20u8, 23, 0, 6] {
            h.store(bed_hour, Ordering::Release);
            assert_eq!(
                store.blocked_reason(false, false).as_deref(),
                Some("bedtime"),
                "hour {bed_hour} must block video"
            );
            assert_eq!(
                store.blocked_reason(true, false).as_deref(),
                Some("bedtime"),
                "hour {bed_hour} must block non-music audio"
            );
            assert_eq!(
                store.blocked_reason(true, true),
                None,
                "hour {bed_hour} allows music when allow_music_during_bedtime=true"
            );
        }
        // Hour 7: morning, bedtime ended.
        h.store(7, Ordering::Release);
        assert_eq!(store.blocked_reason(false, false), None);

        // Audio-only watch seconds do NOT count when count_audio_only_towards_limit=false.
        assert_eq!(store.record_monotonic_watch_secs(120, true), None);
        assert_eq!(store.snapshot().status.used_secs_today, 0);

        // Video watch hits cap; audio-only remains unblocked while count_audio_only_towards_limit=false.
        assert_eq!(
            store.record_monotonic_watch_secs(60, false).as_deref(),
            Some("daily_limit")
        );
        assert_eq!(store.blocked_reason(false, false).as_deref(), Some("daily_limit"));
        assert_eq!(store.blocked_reason(true, false), None);
        assert_eq!(store.blocked_reason(true, true), None);

        // Enabling count_audio_only_towards_limit enforces cap on audio-only too.
        store
            .apply_owner_update(YouTubePolicyUpdate {
                room: Some(RoomYouTubePolicy {
                    calm_browse: false,
                    kids_mode_enabled: true,
                    daily_limit_mins: 1,
                    bedtime_start_hour: 20,
                    bedtime_end_hour: 7,
                    count_audio_only_towards_limit: true,
                    allow_music_during_bedtime: false,
                    block_external_receivers_in_kids_mode: true,
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.blocked_reason(true, false).as_deref(), Some("daily_limit"));
        assert_eq!(store.blocked_reason(true, true).as_deref(), Some("daily_limit"));
        h.store(21, Ordering::Release);
        assert_eq!(store.blocked_reason(true, true).as_deref(), Some("bedtime"));
    }

    #[test]
    fn reload_from_disk_flags_antidowngrade_when_kids_disabled_or_allowlist_widened() {
        let dir = tempdir().unwrap();
        let store = YouTubePolicyStore::open(dir.path(), "unit-a".into());
        store
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCAllowedChannel00000001".into(),
                    name: "Ch1".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        // Reload identical file -> no downgrade.
        assert!(!store.reload_from_disk_with_antidowngrade().unwrap());

        // Overwrite disk with widened allowlist -> flagged as downgrade.
        let widened = serde_json::json!({
            "revision": {"timestamp_ms": 9999, "unit_id": "unit-a"},
            "household_allowlist": [
                {"channel_id": "UCAllowedChannel00000001", "name": "Ch1"},
                {"channel_id": "UCExtraChannel0000000002", "name": "Ch2"}
            ],
            "room": {"kids_mode_enabled": true}
        });
        write_file_atomic_durable(
            &dir.path().join(YOUTUBE_POLICY_FILE),
            &serde_json::to_vec(&widened).unwrap(),
            0o600,
        )
        .unwrap();
        assert!(store.reload_from_disk_with_antidowngrade().unwrap());

        // Overwrite disk disabling kids_mode_enabled -> flagged as downgrade.
        let disabled = serde_json::json!({
            "revision": {"timestamp_ms": 10000, "unit_id": "unit-a"},
            "household_allowlist": [
                {"channel_id": "UCAllowedChannel00000001", "name": "Ch1"}
            ],
            "room": {"kids_mode_enabled": false}
        });
        write_file_atomic_durable(
            &dir.path().join(YOUTUBE_POLICY_FILE),
            &serde_json::to_vec(&disabled).unwrap(),
            0o600,
        )
        .unwrap();
        assert!(store.reload_from_disk_with_antidowngrade().unwrap());
        assert!(!store.is_kids_mode_active());
    }

    #[test]
    fn history_store_bounds_30_entries_persists_and_erases_cleanly() {
        let dir = tempdir().unwrap();
        let store = YouTubeHistoryStore::open(dir.path());
        for i in 0..35u64 {
            let vid = format!("qkHist{i:05}");
            store.record_position(YouTubeHistoryEntry {
                video_id: vid,
                title: format!("Video {i}"),
                channel: "Channel".into(),
                channel_id: Some("UCAllowedChannel00000001".into()),
                position_secs: i * 10,
                duration_secs: 600,
                audio_only: i % 2 == 0,
                updated_at_epoch: 1_760_000_000 + i as i64,
            });
        }
        assert_eq!(store.list(50).len(), MAX_YOUTUBE_HISTORY_ENTRIES);
        assert_eq!(store.latest().unwrap().video_id, "qkHist00034");
        assert_eq!(store.latest().unwrap().position_secs, 340);

        // Reload from disk preserves newest-first order.
        let reloaded = YouTubeHistoryStore::open(dir.path());
        assert_eq!(reloaded.list(50).len(), MAX_YOUTUBE_HISTORY_ENTRIES);
        assert_eq!(reloaded.latest().unwrap().video_id, "qkHist00034");

        // Erase all removes file and clears memory.
        reloaded.erase_all().unwrap();
        assert!(reloaded.latest().is_none());
        assert!(!dir.path().join(YOUTUBE_HISTORY_FILE).exists());
    }

    #[test]
    fn daily_limit_zero_means_unlimited_room_edit_preserves_allowlist_revision_and_antidowngrade_persists() {
        let dir = tempdir().unwrap();
        let (clock, _, _, _) = make_clock(2026, 20261208, 12);
        let store = YouTubePolicyStore::open(dir.path(), "unit-a".into()).with_clock(clock.clone());

        // 1. daily_limit_mins == 0 means unlimited (never hard-blocks with daily_limit).
        let snap0 = store
            .apply_owner_update(YouTubePolicyUpdate {
                household_allowlist: Some(vec![AllowedYouTubeChannel {
                    channel_id: "UCAllowedChannel00000001".into(),
                    name: "Ch1".into(),
                }]),
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    daily_limit_mins: 0,
                    bedtime_start_hour: 21,
                    bedtime_end_hour: 7,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(snap0.status.blocked_reason, None);
        assert_eq!(store.blocked_reason(false, false), None);
        assert_eq!(store.record_monotonic_watch_secs(3600, false), None);
        assert_eq!(store.blocked_reason(false, false), None);

        // 2. Device-Local-only room edit does NOT bump the Household-Shared allowlist revision.
        let rev_after_allowlist = store.snapshot().revision;
        let after_room_edit = store
            .apply_owner_update(YouTubePolicyUpdate {
                room: Some(RoomYouTubePolicy {
                    kids_mode_enabled: true,
                    daily_limit_mins: 60,
                    bedtime_start_hour: 20,
                    bedtime_end_hour: 7,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(after_room_edit.revision, rev_after_allowlist);

        // 3. reload_from_disk_with_antidowngrade persists preserved used_secs_today durably to disk.
        let _ = store.record_monotonic_watch_secs(120, false);
        assert_eq!(store.snapshot().status.used_secs_today, 3720);
        let stale_backup = serde_json::json!({
            "revision": {"timestamp_ms": rev_after_allowlist.timestamp_ms, "unit_id": "unit-a"},
            "household_allowlist": [{"channel_id": "UCAllowedChannel00000001", "name": "Ch1"}],
            "room": {"kids_mode_enabled": true, "daily_limit_mins": 60, "bedtime_start_hour": 20, "bedtime_end_hour": 7},
            "used_secs_today": 10,
            "usage_date_ymd": 20261208
        });
        write_file_atomic_durable(
            &dir.path().join(YOUTUBE_POLICY_FILE),
            &serde_json::to_vec(&stale_backup).unwrap(),
            0o600,
        )
        .unwrap();
        assert!(!store.reload_from_disk_with_antidowngrade().unwrap());
        // Cold reopen simulates restart after backup restore — preserved 3720s must survive!
        let reopened = YouTubePolicyStore::open(dir.path(), "unit-a".into()).with_clock(clock);
        assert_eq!(reopened.snapshot().status.used_secs_today, 3720);
    }
}
