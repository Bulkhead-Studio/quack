// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Centralized cross-process transactional store for `<state_dir>/ai-auth.json` (`0600`).
//!
//! All writers (`codex_auth`, `xai_auth`, Phone Companion, `quackctl`, and SameHome Flock sync)
//! mutate `<state_dir>/ai-auth.json` exclusively through this module under a two-tier lock:
//! 1. In-process per-canonical-`state_dir` mutex (serializes threads in the same daemon).
//! 2. OS advisory file lock (`File::lock()` on `<state_dir>/ai-auth.lock`, `0600`, serializes
//!    cross-process CLI tools such as `quackctl` against a running `quack` daemon).
//!
//! Per-provider Lamport revisions, explicit disconnect tombstones, and an independent
//! `voice_prefs_revision` prevent:
//! - Concurrent OAuth refresh completion from resurrecting a disconnected account or clobbering
//!   another provider's credentials;
//! - A voice-name / routing preference change in one room from rolling back a completed single-use
//!   OAuth refresh-token rotation in another room;
//! - CLI logins (`quackctl codex-login` / `xai-login`) from staying invisible to Flock sync.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::family_link::{AiAuthFlockRevision, AiAuthFlockUpdate, SyncedAiAuthEntry};

const AI_AUTH_FILE: &str = "ai-auth.json";
const AI_AUTH_LOCK_FILE: &str = "ai-auth.lock";
const MAX_AI_AUTH_BYTES: usize = 512 * 1024;
const STANDALONE_UNIT_UUID: &str = "00000000-0000-4000-8000-000000000001";

/// Stored per-provider AI credential entry persisted inside `<state_dir>/ai-auth.json`.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct StoredAuthCredential {
    pub credential: String,
    #[serde(default)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_unit_id: Option<String>,
}

impl fmt::Debug for StoredAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAuthCredential")
            .field("credential", &"<redacted>")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("source", &self.source)
            .field("updated_at", &self.updated_at)
            .field("expires_at", &self.expires_at)
            .field("owner_unit_id", &self.owner_unit_id)
            .finish()
    }
}

/// Authoritative persisted `<state_dir>/ai-auth.json` payload with independent per-provider
/// Lamport revisions, disconnect tombstones, and voice-preference revision.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PersistedAiAuth {
    #[serde(default)]
    pub providers: BTreeMap<String, StoredAuthCredential>,
    /// Per-provider LWW revision tracking the latest credential save, OAuth rotation, or disconnect.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_revisions: BTreeMap<String, AiAuthFlockRevision>,
    /// Explicit per-provider disconnect tombstones so stale snapshots cannot resurrect removed accounts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tombstones: BTreeMap<String, AiAuthFlockRevision>,
    /// Independent LWW revision for voice provider / voice name preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_prefs_revision: Option<AiAuthFlockRevision>,
    /// Last known Lamport revision of `<state_dir>/ai-config.json` for `max_revision()` tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_config_revision: Option<AiAuthFlockRevision>,
}

impl PersistedAiAuth {
    /// Highest known revision across all providers, tombstones, voice preferences, and `ai-config.json`.
    pub fn max_revision(&self) -> Option<AiAuthFlockRevision> {
        self.provider_revisions
            .values()
            .chain(self.tombstones.values())
            .chain(self.voice_prefs_revision.iter())
            .chain(self.ai_config_revision.iter())
            .max()
            .cloned()
    }

    /// Effective local revision for a single provider (active grant or disconnect tombstone).
    pub fn effective_provider_revision(&self, provider_id: &str) -> Option<&AiAuthFlockRevision> {
        match (
            self.provider_revisions.get(provider_id),
            self.tombstones.get(provider_id),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// True if the store carries any credentials, disconnect tombstones, or synced revisions.
    pub fn has_syncable_state(&self) -> bool {
        !self.providers.is_empty()
            || !self.tombstones.is_empty()
            || !self.provider_revisions.is_empty()
            || self.voice_prefs_revision.is_some()
            || self.ai_config_revision.is_some()
    }
}

/// Typed outcome of a Flock owner-brokered OAuth refresh attempt.
///
/// Crucially distinguishes "this unit is the authority" from "a trusted SameHome owner exists
/// but could not be reached / timed out", so followers NEVER concurrently consume the owner's
/// single-use refresh token on a slow network or transient broker timeout.
#[derive(Debug, Clone)]
pub enum FlockRefreshOutcome<T> {
    /// This unit owns the grant (or has no trusted SameHome owner peer); rotate locally.
    LocalOwner,
    /// The SameHome owner unit performed the coalesced refresh and returned the rotated grant.
    Brokered(T),
    /// A trusted SameHome peer owns this grant, but the broker call failed or timed out.
    /// Callers MUST NOT fall back to local single-use rotation.
    OwnerUnavailable(String),
}

/// Result of attempting to commit a refreshed OAuth credential using compare-and-swap against
/// the grant observed before the remote `/token` HTTP call started.
#[derive(Debug, Clone)]
pub enum RefreshCommitOutcome {
    /// Disk still matched the original grant; the rotated credential and bumped revision were saved.
    Committed(StoredAuthCredential),
    /// The account was disconnected while the refresh HTTP request was in flight; nothing was written.
    Disconnected,
    /// Another rotation or fresh sign-in already updated this provider while refresh was in flight.
    /// Returns the newer on-disk credential without overwriting it.
    Superseded(StoredAuthCredential),
}

/// Result of merging an incoming `SameHome` Flock `AiAuthFlockUpdate` into local `ai-auth.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlockMergeOutcome {
    /// At least one provider entry, disconnect tombstone, voice preference, or runtime AI config was strictly newer.
    Applied {
        voice_prefs_updated: bool,
        ai_config_updated: bool,
        applied_providers: usize,
    },
    /// Every component in the incoming snapshot matched local state (duplicate / gossip stop).
    AlreadyCurrent,
    /// Nothing was newer and at least one component (or overall watermark) was strictly stale.
    Stale,
}

pub fn ai_auth_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AI_AUTH_FILE)
}

fn ai_auth_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(AI_AUTH_LOCK_FILE)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1)
        .max(1)
}

fn in_process_file_lock(state_dir: &Path) -> Arc<StdMutex<()>> {
    static LOCKS: OnceLock<StdMutex<BTreeMap<PathBuf, Arc<StdMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let key = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let mut guard = map.lock().unwrap();
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(StdMutex::new(()))),
    )
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create_dir_all {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn acquire_cross_process_lock(state_dir: &Path) -> Result<File, String> {
    ensure_dir_0700(state_dir)?;
    let lock_path = ai_auth_lock_path(state_dir);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
    }
    file.lock()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    Ok(file)
}

fn read_ai_auth_unlocked(state_dir: &Path) -> Result<PersistedAiAuth, String> {
    let path = ai_auth_path(state_dir);
    let Some(bytes) = crate::backup::read_private_regular_file(&path, MAX_AI_AUTH_BYTES)
        .map_err(|e| format!("read ai-auth.json: {e}"))?
    else {
        return Ok(PersistedAiAuth::default());
    };
    serde_json::from_slice::<PersistedAiAuth>(&bytes)
        .map_err(|e| format!("parse ai-auth.json: {e}"))
}

fn write_ai_auth_unlocked(state_dir: &Path, data: &PersistedAiAuth) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(data)
        .map_err(|e| format!("serialize ai-auth.json: {e}"))?;
    crate::backup::write_file_atomic_durable(&ai_auth_path(state_dir), &bytes, 0o600)
        .map_err(|e| format!("write ai-auth.json: {e}"))
}

/// Resolve a valid UUID representing this unit for revision stamping.
/// Reads `<state_dir>/linked-units.json` when available (so standalone CLI tools like `quackctl`
/// stamp the exact SameHome `unit_id` used by the running daemon), falling back to a deterministic
/// standalone UUID.
pub fn resolve_local_unit_id(state_dir: &Path) -> String {
    let link_path = state_dir.join("linked-units.json");
    if let Ok(Some(bytes)) = crate::backup::read_private_regular_file(&link_path, 256 * 1024)
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(uid) = val.get("unit_id").and_then(serde_json::Value::as_str)
        && uuid::Uuid::parse_str(uid.trim()).is_ok()
    {
        return uid.trim().to_string();
    }
    STANDALONE_UNIT_UUID.to_string()
}

fn normalize_unit_id(state_dir: &Path, unit_id: Option<&str>) -> String {
    if let Some(uid) = unit_id.map(str::trim).filter(|s| !s.is_empty())
        && uuid::Uuid::parse_str(uid).is_ok()
    {
        return uid.to_string();
    }
    resolve_local_unit_id(state_dir)
}

fn next_monotonic_revision(store: &PersistedAiAuth, unit_id: &str) -> AiAuthFlockRevision {
    let prev_ms = store.max_revision().map(|r| r.timestamp_ms).unwrap_or(0);
    let now_ms = now_epoch_ms();
    AiAuthFlockRevision {
        timestamp_ms: prev_ms.saturating_add(1).max(now_ms),
        unit_id: unit_id.to_string(),
    }
}

/// Read `<state_dir>/ai-auth.json` safely under the cross-process lock (no mutation).
pub fn read_ai_auth_readonly(state_dir: &Path) -> Result<PersistedAiAuth, String> {
    let path = ai_auth_path(state_dir);
    if !path.exists() {
        return Ok(PersistedAiAuth::default());
    }
    let in_proc = in_process_file_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_lock(state_dir)?;
    read_ai_auth_unlocked(state_dir)
}

/// Execute an atomic read-modify-write transaction on `<state_dir>/ai-auth.json` under both
/// the in-process mutex and the OS cross-process advisory file lock.
pub fn with_ai_auth_transaction<T, F>(state_dir: &Path, f: F) -> Result<T, String>
where
    F: FnOnce(&mut PersistedAiAuth) -> Result<(bool, T), String>,
{
    let in_proc = in_process_file_lock(state_dir);
    let _in_guard = in_proc.lock().unwrap();
    let _file_lock = acquire_cross_process_lock(state_dir)?;
    let mut store = read_ai_auth_unlocked(state_dir)?;
    let (dirty, out) = f(&mut store)?;
    if dirty {
        write_ai_auth_unlocked(state_dir, &store)?;
    }
    Ok(out)
}

/// Save or replace a single provider credential atomically, clearing any prior disconnect
/// tombstone and advancing ONLY that provider's Lamport revision.
pub fn save_provider_credential(
    state_dir: &Path,
    provider_id: &str,
    mut entry: StoredAuthCredential,
    unit_id: Option<&str>,
) -> Result<AiAuthFlockRevision, String> {
    let uid = normalize_unit_id(state_dir, unit_id);
    if entry.source == "oauth" && entry.owner_unit_id.as_deref().unwrap_or("").trim().is_empty() {
        // If `linked-units.json` has a real unit_id (or caller passed one), stamp ownership so
        // CLI logins (`quackctl`) participate cleanly in single-owner Flock refresh brokering.
        let resolved = unit_id
            .map(str::trim)
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
            .map(str::to_string)
            .or_else(|| {
                let candidate = resolve_local_unit_id(state_dir);
                (candidate != STANDALONE_UNIT_UUID).then_some(candidate)
            });
        entry.owner_unit_id = resolved;
    }
    with_ai_auth_transaction(state_dir, |store| {
        let rev = next_monotonic_revision(store, &uid);
        store.providers.insert(provider_id.to_string(), entry);
        store.tombstones.remove(provider_id);
        store.provider_revisions.insert(provider_id.to_string(), rev.clone());
        Ok((true, rev))
    })
}

/// Remove a single provider credential atomically and record an explicit disconnect tombstone
/// with a strictly newer Lamport revision so neither in-flight refreshes nor stale Flock peers
/// can resurrect the disconnected account.
pub fn disconnect_provider_credential(
    state_dir: &Path,
    provider_id: &str,
    unit_id: Option<&str>,
) -> Result<AiAuthFlockRevision, String> {
    let uid = normalize_unit_id(state_dir, unit_id);
    let rev = with_ai_auth_transaction(state_dir, |store| {
        let rev = next_monotonic_revision(store, &uid);
        store.providers.remove(provider_id);
        store.tombstones.insert(provider_id.to_string(), rev.clone());
        store.provider_revisions.insert(provider_id.to_string(), rev.clone());
        Ok((true, rev))
    })?;
    if provider_id == "xai_oauth" {
        crate::voice_xai_grok::clear_cached_xai_client_secret();
    }
    Ok(rev)
}

/// Atomically compare-and-swap a completed OAuth refresh against the grant observed before the
/// remote `/token` HTTP call started.
///
/// - If the provider was disconnected in the meantime, refuses to reinsert and returns
///   [`RefreshCommitOutcome::Disconnected`].
/// - If another rotation or new login already replaced the grant, leaves disk intact and returns
///   [`RefreshCommitOutcome::Superseded`].
/// - Otherwise updates ONLY `provider_id`, bumps ONLY `provider_revisions[provider_id]`, and
///   persists atomically (`0600`).
pub fn commit_provider_refresh(
    state_dir: &Path,
    provider_id: &str,
    expected_access_token: &str,
    expected_refresh_token: Option<&str>,
    expected_revision: Option<&AiAuthFlockRevision>,
    mut new_entry: StoredAuthCredential,
    incoming_revision: Option<AiAuthFlockRevision>,
    unit_id: Option<&str>,
) -> Result<RefreshCommitOutcome, String> {
    let uid = normalize_unit_id(state_dir, unit_id);
    with_ai_auth_transaction(state_dir, |store| {
        let Some(existing) = store.providers.get(provider_id) else {
            return Ok((false, RefreshCommitOutcome::Disconnected));
        };
        let current_rev = store.provider_revisions.get(provider_id);
        let unchanged = existing.credential == expected_access_token
            && existing.refresh_token.as_deref() == expected_refresh_token
            && current_rev == expected_revision;
        if !unchanged {
            // If an explicit broker response carries a strictly newer revision than what is
            // currently on disk, accept it; otherwise keep the newer on-disk credential.
            let broker_is_newer = match (&incoming_revision, current_rev) {
                (Some(inc), Some(cur)) => inc > cur,
                (Some(_), None) => true,
                _ => false,
            };
            if !broker_is_newer {
                return Ok((false, RefreshCommitOutcome::Superseded(existing.clone())));
            }
        }
        if new_entry.owner_unit_id.is_none() {
            new_entry.owner_unit_id = existing.owner_unit_id.clone();
        }
        let rev = match incoming_revision {
            Some(inc) if current_rev.is_none_or(|cur| inc > *cur) => inc,
            _ => next_monotonic_revision(store, &uid),
        };
        store
            .providers
            .insert(provider_id.to_string(), new_entry.clone());
        store.tombstones.remove(provider_id);
        store.provider_revisions.insert(provider_id.to_string(), rev);
        Ok((true, RefreshCommitOutcome::Committed(new_entry)))
    })
}

/// Advance ONLY `voice_prefs_revision` without touching any provider credentials or provider
/// revisions, so changing voice routing / voice names can never roll back an OAuth rotation.
pub fn bump_voice_prefs_revision(
    state_dir: &Path,
    unit_id: &str,
) -> Result<AiAuthFlockRevision, String> {
    let uid = normalize_unit_id(state_dir, Some(unit_id));
    with_ai_auth_transaction(state_dir, |store| {
        let rev = next_monotonic_revision(store, &uid);
        store.voice_prefs_revision = Some(rev.clone());
        Ok((true, rev))
    })
}

/// Build an outbound `SameHome` Flock snapshot containing per-provider revisions, explicit
/// disconnect tombstones, and the independent `voice_prefs_revision`.
pub fn build_flock_snapshot(
    state_dir: &Path,
    unit_id: &str,
    settings: &crate::state::DeviceSettings,
) -> Result<Option<AiAuthFlockUpdate>, String> {
    let uid = normalize_unit_id(state_dir, Some(unit_id));
    let local_ai_cfg = crate::ai_config::load_ai_config_readonly(state_dir);
    let has_ai_config = local_ai_cfg.revision.is_some();
    with_ai_auth_transaction(state_dir, |store| {
        if !store.has_syncable_state() && !has_ai_config {
            return Ok((false, None));
        }
        // Backfill missing per-provider revisions for any legacy `ai-auth.json` written before
        // per-provider versioning was introduced.
        let mut dirty = false;
        let missing_rev_keys: Vec<String> = store
            .providers
            .keys()
            .filter(|k| !store.provider_revisions.contains_key(*k))
            .cloned()
            .collect();
        for key in missing_rev_keys {
            let rev = next_monotonic_revision(store, &uid);
            store.provider_revisions.insert(key, rev);
            dirty = true;
        }
        if let Some(ref cfg_rev) = local_ai_cfg.revision
            && store.ai_config_revision.as_ref().is_none_or(|cur| cfg_rev > cur)
        {
            store.ai_config_revision = Some(cfg_rev.clone());
            dirty = true;
        }
        let overall_rev = store
            .max_revision()
            .unwrap_or_else(|| next_monotonic_revision(store, &uid));
        let providers = store
            .providers
            .iter()
            .map(|(k, v)| {
                let owner_unit_id = if v.source == "oauth" {
                    v.owner_unit_id.clone().or_else(|| Some(uid.clone()))
                } else {
                    v.owner_unit_id.clone()
                };
                let entry_rev = store
                    .provider_revisions
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| overall_rev.clone());
                (
                    k.clone(),
                    SyncedAiAuthEntry {
                        credential: v.credential.clone(),
                        refresh_token: v.refresh_token.clone(),
                        source: v.source.clone(),
                        updated_at: v.updated_at,
                        expires_at: v.expires_at,
                        account_id: v.account_id.clone(),
                        residency: v.residency.clone(),
                        token_endpoint: v.token_endpoint.clone(),
                        owner_unit_id,
                        revision: Some(entry_rev),
                    },
                )
            })
            .collect();
        let include_voice_prefs = store.voice_prefs_revision.is_some();
        let ai_config = has_ai_config.then(|| local_ai_cfg.clone());
        let overall_rev = match ai_config.as_ref().and_then(|c| c.revision.as_ref()) {
            Some(cfg_rev) if cfg_rev > &overall_rev => cfg_rev.clone(),
            _ => overall_rev,
        };
        let update = AiAuthFlockUpdate {
            revision: overall_rev,
            providers,
            tombstones: store.tombstones.clone(),
            voice_prefs_revision: store.voice_prefs_revision.clone(),
            voice_provider: include_voice_prefs.then(|| settings.voice_provider.clone()),
            codex_voice: (include_voice_prefs && settings.codex_voice_explicit)
                .then(|| settings.codex_voice.clone()),
            xai_voice: (include_voice_prefs && settings.xai_voice_explicit)
                .then(|| settings.xai_voice.clone()),
            ai_config,
        };
        Ok((dirty, Some(update)))
    })
}

/// Merge an incoming `SameHome` Flock snapshot into `<state_dir>/ai-auth.json` per-provider
/// with explicit disconnect tombstones and independent voice-preference versioning.
pub fn merge_flock_update(
    state_dir: &Path,
    update: &AiAuthFlockUpdate,
) -> Result<FlockMergeOutcome, String> {
    let mut xai_oauth_disconnected = false;
    let outcome = with_ai_auth_transaction(state_dir, |store| {
        let mut applied_providers = 0usize;
        let mut voice_prefs_updated = false;
        let mut saw_strictly_older = false;

        // Collect every provider mentioned by either active entries or disconnect tombstones.
        let mut keys: BTreeSet<&str> = BTreeSet::new();
        for k in update.providers.keys() {
            keys.insert(k.as_str());
        }
        for k in update.tombstones.keys() {
            keys.insert(k.as_str());
        }

        for provider_id in keys {
            let local_rev = store.effective_provider_revision(provider_id).cloned();
            let inc_entry = update.providers.get(provider_id);
            let inc_tomb = update.tombstones.get(provider_id);
            let inc_entry_rev = inc_entry
                .map(|e| e.revision.as_ref().unwrap_or(&update.revision));

            // Determine winning incoming state for this provider (tombstone vs active entry).
            enum IncomingProvider<'a> {
                Active(&'a SyncedAiAuthEntry, &'a AiAuthFlockRevision),
                Tombstone(&'a AiAuthFlockRevision),
            }
            let incoming = match (inc_entry, inc_entry_rev, inc_tomb) {
                (Some(entry), Some(e_rev), Some(t_rev)) => {
                    if t_rev >= e_rev {
                        IncomingProvider::Tombstone(t_rev)
                    } else {
                        IncomingProvider::Active(entry, e_rev)
                    }
                }
                (Some(entry), Some(e_rev), None) => IncomingProvider::Active(entry, e_rev),
                (_, _, Some(t_rev)) => IncomingProvider::Tombstone(t_rev),
                _ => continue,
            };

            match incoming {
                IncomingProvider::Active(entry, inc_rev) => match local_rev.as_ref() {
                    Some(cur) if inc_rev < cur => {
                        saw_strictly_older = true;
                    }
                    Some(cur) if inc_rev == cur => {}
                    _ => {
                        store.providers.insert(
                            provider_id.to_string(),
                            StoredAuthCredential {
                                credential: entry.credential.clone(),
                                refresh_token: entry.refresh_token.clone(),
                                source: entry.source.clone(),
                                updated_at: entry.updated_at,
                                expires_at: entry.expires_at,
                                account_id: entry.account_id.clone(),
                                residency: entry.residency.clone(),
                                token_endpoint: entry.token_endpoint.clone(),
                                owner_unit_id: entry.owner_unit_id.clone(),
                            },
                        );
                        store.tombstones.remove(provider_id);
                        store
                            .provider_revisions
                            .insert(provider_id.to_string(), inc_rev.clone());
                        applied_providers += 1;
                    }
                },
                IncomingProvider::Tombstone(t_rev) => match local_rev.as_ref() {
                    Some(cur) if t_rev < cur => {
                        saw_strictly_older = true;
                    }
                    Some(cur) if t_rev == cur => {}
                    _ => {
                        if provider_id == "xai_oauth" {
                            xai_oauth_disconnected = true;
                        }
                        store.providers.remove(provider_id);
                        store
                            .tombstones
                            .insert(provider_id.to_string(), t_rev.clone());
                        store
                            .provider_revisions
                            .insert(provider_id.to_string(), t_rev.clone());
                        applied_providers += 1;
                    }
                },
            }
        }

        // Handle legacy whole-snapshot disconnects (an older peer with no `tombstones` field and
        // no per-provider revisions sending a strictly newer overall revision omitting a provider).
        // Require `update.ai_config.is_none() && !update.providers.is_empty()` so an `ai_config`-only
        // Flock snapshot can NEVER wipe/tombstone existing household credentials.
        let is_legacy_whole_snapshot = update.ai_config.is_none()
            && !update.providers.is_empty()
            && update.tombstones.is_empty()
            && update.voice_prefs_revision.is_none()
            && update.providers.values().all(|e| e.revision.is_none());
        if is_legacy_whole_snapshot {
            let local_keys: Vec<String> = store.providers.keys().cloned().collect();
            for provider_id in local_keys {
                if !update.providers.contains_key(&provider_id) {
                    let local_rev = store.effective_provider_revision(&provider_id);
                    if local_rev.is_none_or(|cur| update.revision > *cur) {
                        if provider_id == "xai_oauth" {
                            xai_oauth_disconnected = true;
                        }
                        store.providers.remove(&provider_id);
                        store
                            .tombstones
                            .insert(provider_id.clone(), update.revision.clone());
                        store
                            .provider_revisions
                            .insert(provider_id, update.revision.clone());
                        applied_providers += 1;
                    } else if local_rev.is_some_and(|cur| update.revision < *cur) {
                        saw_strictly_older = true;
                    }
                }
            }
        }

        // Merge independent voice preferences revision.
        let has_voice_prefs = update.voice_provider.is_some()
            || update.codex_voice.is_some()
            || update.xai_voice.is_some();
        if has_voice_prefs {
            let incoming_voice_rev = update
                .voice_prefs_revision
                .as_ref()
                .or_else(|| is_legacy_whole_snapshot.then_some(&update.revision));
            if let Some(inc_vrev) = incoming_voice_rev {
                match store.voice_prefs_revision.as_ref() {
                    Some(cur) if inc_vrev < cur => {
                        saw_strictly_older = true;
                    }
                    Some(cur) if inc_vrev == cur => {}
                    _ => {
                        store.voice_prefs_revision = Some(inc_vrev.clone());
                        voice_prefs_updated = true;
                    }
                }
            }
        }

        // Merge independent runtime Local AI / System 2 configuration if newer.
        let local_ai_cfg = crate::ai_config::load_ai_config_readonly(state_dir);
        let mut ai_config_updated = false;
        let mut ai_config_rev_changed = false;
        if let Some(inc_cfg) = update.ai_config.as_ref() {
            if let Some(inc_rev) = inc_cfg.revision.as_ref()
                && let Some(cur_rev) = local_ai_cfg.revision.as_ref()
                && inc_rev < cur_rev
            {
                saw_strictly_older = true;
            }
            if crate::ai_config::merge_flock_ai_config(state_dir, inc_cfg)? {
                ai_config_updated = true;
                if let Some(inc_rev) = inc_cfg.revision.clone() {
                    store.ai_config_revision = Some(inc_rev);
                    ai_config_rev_changed = true;
                }
            }
        }

        let effective_max_rev = store
            .max_revision()
            .into_iter()
            .chain(local_ai_cfg.revision)
            .max();

        if applied_providers > 0 || voice_prefs_updated || ai_config_updated {
            Ok((
                applied_providers > 0 || voice_prefs_updated || ai_config_rev_changed,
                FlockMergeOutcome::Applied {
                    voice_prefs_updated,
                    ai_config_updated,
                    applied_providers,
                },
            ))
        } else if saw_strictly_older
            || effective_max_rev.is_some_and(|cur| update.revision < cur)
        {
            Ok((false, FlockMergeOutcome::Stale))
        } else {
            Ok((false, FlockMergeOutcome::AlreadyCurrent))
        }
    })?;
    if xai_oauth_disconnected {
        crate::voice_xai_grok::clear_cached_xai_client_secret();
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn rev(ms: u64, unit: &str) -> AiAuthFlockRevision {
        AiAuthFlockRevision {
            timestamp_ms: ms,
            unit_id: unit.to_string(),
        }
    }

    fn cred(tok: &str, refresh: Option<&str>, owner: Option<&str>) -> StoredAuthCredential {
        StoredAuthCredential {
            credential: tok.to_string(),
            refresh_token: refresh.map(str::to_string),
            source: "oauth".to_string(),
            updated_at: 100,
            expires_at: Some(9_999_999_999),
            account_id: None,
            residency: None,
            token_endpoint: None,
            owner_unit_id: owner.map(str::to_string),
        }
    }

    #[test]
    fn commit_refresh_refuses_to_resurrect_disconnected_account_or_clobber_other_provider() {
        let dir = tempdir().unwrap();
        let unit_a = uuid::Uuid::new_v4().to_string();
        let tok_1 = ["acc", "codex", "1"].join("-");
        let ref_1 = ["rt", "codex", "1"].join("-");
        let tok_2 = ["acc", "codex", "2"].join("-");
        let ref_2 = ["rt", "codex", "2"].join("-");
        let xai_tok = ["acc", "xai", "keep"].join("-");

        let initial_rev = save_provider_credential(
            dir.path(),
            "openai_codex",
            cred(&tok_1, Some(&ref_1), Some(&unit_a)),
            Some(&unit_a),
        )
        .unwrap();
        save_provider_credential(
            dir.path(),
            "xai_oauth",
            cred(&xai_tok, None, Some(&unit_a)),
            Some(&unit_a),
        )
        .unwrap();

        // Disconnect openai_codex while an in-flight refresh of (tok_1, ref_1) is still running.
        disconnect_provider_credential(dir.path(), "openai_codex", Some(&unit_a)).unwrap();

        let outcome = commit_provider_refresh(
            dir.path(),
            "openai_codex",
            &tok_1,
            Some(&ref_1),
            Some(&initial_rev),
            cred(&tok_2, Some(&ref_2), Some(&unit_a)),
            None,
            Some(&unit_a),
        )
        .unwrap();
        assert!(matches!(outcome, RefreshCommitOutcome::Disconnected));

        let on_disk = read_ai_auth_readonly(dir.path()).unwrap();
        assert!(
            !on_disk.providers.contains_key("openai_codex"),
            "disconnected provider must never be resurrected by a stale refresh"
        );
        assert!(on_disk.tombstones.contains_key("openai_codex"));
        assert_eq!(
            on_disk.providers.get("xai_oauth").map(|e| e.credential.as_str()),
            Some(xai_tok.as_str()),
            "other provider credentials must stay intact"
        );
    }

    #[test]
    fn voice_pref_change_cannot_roll_back_newer_oauth_rotation_across_rooms() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();
        let unit_a = uuid::Uuid::new_v4().to_string();
        let unit_b = uuid::Uuid::new_v4().to_string();
        let old_tok = ["acc", "old", "1"].join("-");
        let old_rt = ["rt", "old", "1"].join("-");
        let new_tok = ["acc", "rot", "2"].join("-");
        let new_rt = ["rt", "rot", "2"].join("-");

        let r1 = save_provider_credential(
            dir_a.path(),
            "openai_codex",
            cred(&old_tok, Some(&old_rt), Some(&unit_a)),
            Some(&unit_a),
        )
        .unwrap();

        // Sync initial state to Room B.
        let mut settings_a = crate::state::DeviceSettings::default();
        let snap1 = build_flock_snapshot(dir_a.path(), &unit_a, &settings_a)
            .unwrap()
            .unwrap();
        assert!(matches!(
            merge_flock_update(dir_b.path(), &snap1).unwrap(),
            FlockMergeOutcome::Applied { .. }
        ));

        // Room A rotates openai_codex (new refresh token, newer provider revision).
        let commit = commit_provider_refresh(
            dir_a.path(),
            "openai_codex",
            &old_tok,
            Some(&old_rt),
            Some(&r1),
            cred(&new_tok, Some(&new_rt), Some(&unit_a)),
            None,
            Some(&unit_a),
        )
        .unwrap();
        assert!(matches!(commit, RefreshCommitOutcome::Committed(_)));

        // Concurrently, BEFORE seeing Room A's rotation, Room B changes codex_voice to "breeze"
        // with a timestamp strictly ahead of Room A's rotation.
        let mut settings_b = crate::state::DeviceSettings::default();
        settings_b.codex_voice = "breeze".to_string();
        settings_b.codex_voice_explicit = true;
        let ahead = rev(
            read_ai_auth_readonly(dir_a.path())
                .unwrap()
                .max_revision()
                .unwrap()
                .timestamp_ms
                + 50,
            &unit_b,
        );
        with_ai_auth_transaction(dir_b.path(), |store| {
            store.voice_prefs_revision = Some(ahead.clone());
            Ok((true, ()))
        })
        .unwrap();
        let snap_b = build_flock_snapshot(dir_b.path(), &unit_b, &settings_b)
            .unwrap()
            .unwrap();

        // Room A merges Room B's snapshot: voice prefs MUST update, rotated OAuth token MUST survive!
        let merge_a = merge_flock_update(dir_a.path(), &snap_b).unwrap();
        assert_eq!(
            merge_a,
            FlockMergeOutcome::Applied {
                voice_prefs_updated: true,
                ai_config_updated: false,
                applied_providers: 0,
            }
        );
        let a_after = read_ai_auth_readonly(dir_a.path()).unwrap();
        let a_codex = a_after.providers.get("openai_codex").unwrap();
        assert_eq!(a_codex.credential, new_tok);
        assert_eq!(a_codex.refresh_token.as_deref(), Some(new_rt.as_str()));

        // Room A gossips merged snapshot back to Room B -> Room B adopts the rotated token!
        settings_a.codex_voice = "breeze".to_string();
        settings_a.codex_voice_explicit = true;
        let snap_a_merged = build_flock_snapshot(dir_a.path(), &unit_a, &settings_a)
            .unwrap()
            .unwrap();
        let merge_b = merge_flock_update(dir_b.path(), &snap_a_merged).unwrap();
        assert_eq!(
            merge_b,
            FlockMergeOutcome::Applied {
                voice_prefs_updated: false,
                ai_config_updated: false,
                applied_providers: 1,
            }
        );
        let b_after = read_ai_auth_readonly(dir_b.path()).unwrap();
        assert_eq!(
            b_after.providers.get("openai_codex").unwrap().refresh_token.as_deref(),
            Some(new_rt.as_str())
        );

        // Re-sending the same snapshot is a no-op (gossip loop stops cleanly).
        assert_eq!(
            merge_flock_update(dir_b.path(), &snap_a_merged).unwrap(),
            FlockMergeOutcome::AlreadyCurrent
        );
    }

    #[test]
    fn cli_save_advances_existing_provider_revision_for_flock_visibility() {
        let dir = tempdir().unwrap();
        let unit_a = uuid::Uuid::new_v4().to_string();
        let t1 = ["cli", "tok", "1"].join("-");
        let t2 = ["cli", "tok", "2"].join("-");

        let r1 = save_provider_credential(
            dir.path(),
            "openai_codex",
            cred(&t1, None, Some(&unit_a)),
            Some(&unit_a),
        )
        .unwrap();
        // Simulated CLI save without explicit unit_id still advances provider revision.
        let r2 = save_provider_credential(
            dir.path(),
            "openai_codex",
            cred(&t2, None, None),
            None,
        )
        .unwrap();
        assert!(r2 > r1, "CLI save must strictly advance provider revision");
    }
}
