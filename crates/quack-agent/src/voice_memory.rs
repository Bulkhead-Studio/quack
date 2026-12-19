// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Local opt-in speaker memory. Each physical request owns its audio, evidence and
//! attribution. A name, device character, language or tool argument cannot select a person.

use crate::backup::write_file_atomic_durable;
use crate::notebook::{Notebook, NotebookEntry, NotebookKind, NotebookScope, NotebookTurn};
use crate::speaker_profiles::{
    SPEAKER_EMBEDDING_MODEL, SPEAKER_PROFILES_FILE, SpeakerEmbedding, SpeakerProfiles,
};
use crate::system2::System2Router;
use crate::voice_facade::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

pub const NOTEBOOK_FILE: &str = "voice-notebook.json";
pub(crate) const CONSENT_FILE: &str = "voice-learning-consent";
const HELPER: &str = "/opt/quack/speaker/quack-speaker";
const PCM_BYTES: usize = 6 * 16_000 * 2;
const MIN_BYTES: usize = 5 * 16_000;
const TIME_LIMIT: Duration = Duration::from_secs(12);
const PRELOAD_LIMIT: Duration = Duration::from_secs(30);

// Two low bits hold the opt-in mode. Each switch advances the generation, even
// when a household switches away and back before an old request completes.
const MODE_MASK: u64 = 3;
const OFF: u64 = 0;
const ROOM: u64 = 1;
const PERSONAL: u64 = 2;

// A paired device may claim exactly one ordinary request for its own speaker.
// The tentative embedding exists in RAM only until the same phone confirms it.
struct Consent {
    principal: String,
    expires: Instant,
    request: Option<u64>,
    seed: Option<SpeakerEmbedding>,
    expiry: tokio::task::AbortHandle,
}

impl Drop for Consent {
    fn drop(&mut self) {
        self.expiry.abort();
    }
}

struct RequestAuth {
    cancelled: bool,
    tools_open: bool,
}

// Single authorization linearization point for mode/generation transitions,
// acoustic onset, cancellation, provider tool-boundary closure, paired-phone
// consent/grants, and atomic on-disk commits. Never held across slow I/O.
struct AuthState {
    generation: u64,
    serial: u64,
    latest_onset: u64,
    requests: HashMap<u64, RequestAuth>,
    consent: Option<Consent>,
}

impl AuthState {
    fn mode(&self) -> u64 {
        self.generation & MODE_MASK
    }

    fn prune_consent(&mut self) {
        if self
            .consent
            .as_ref()
            .is_some_and(|c| Instant::now() >= c.expires)
        {
            self.consent = None;
        }
    }
}

enum PcmState {
    Disabled,
    Open(Vec<u8>),
    Sealed,
}

struct ActiveWorker {
    request_id: u64,
    seal_tx: Option<tokio::sync::oneshot::Sender<(Arc<VoiceMemoryRequest>, Vec<u8>)>>,
    cancel_tx: watch::Sender<bool>,
}

struct Stores {
    profiles: Option<SpeakerProfiles>,
    notes: Notebook,
}

impl Stores {
    fn profiles(&self) -> Result<&SpeakerProfiles, String> {
        self.profiles
            .as_ref()
            .ok_or_else(|| "Personal learning is off.".into())
    }

    fn profiles_mut(&mut self) -> Result<&mut SpeakerProfiles, String> {
        self.profiles
            .as_mut()
            .ok_or_else(|| "Personal learning is off.".into())
    }
}

pub struct VoiceMemory {
    dir: PathBuf,
    helper: PathBuf,
    // Lock hierarchy: `stores` (outer, optional) -> `auth` (inner, brief) -> `grants`.
    // `worker` and request-local locks (`pcm`, `final_input`, `budget`) are leaf locks
    // never nested with `auth`/`grants` (and `worker` never acquires another lock).
    auth: Mutex<AuthState>,
    grants: crate::private_voice_grant::Grants,
    stores: Mutex<Option<Stores>>,
    inference: Arc<Semaphore>,
    worker: Mutex<Option<ActiveWorker>>,
    #[cfg(test)]
    before_commit_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    test_helper: Mutex<Option<PathBuf>>,
}

impl VoiceMemory {
    pub fn open(dir: &Path) -> Arc<Self> {
        Self::new(dir, Path::new(HELPER), None)
    }

    pub(crate) fn for_runtime(dir: &Path, router: Arc<System2Router>) -> Arc<Self> {
        Self::new(dir, Path::new(HELPER), Some(router))
    }

    pub(crate) fn new(dir: &Path, helper: &Path, _reasoning: Option<Arc<System2Router>>) -> Arc<Self> {
        let service = Arc::new(Self {
            dir: dir.to_owned(),
            helper: helper.to_owned(),
            auth: Mutex::new(AuthState {
                generation: OFF,
                serial: 0,
                latest_onset: 0,
                requests: HashMap::new(),
                consent: None,
            }),
            grants: Default::default(),
            stores: Mutex::new(None),
            inference: Arc::new(Semaphore::new(1)),
            worker: Mutex::new(None),
            #[cfg(test)]
            before_commit_lock: Mutex::new(None),
            #[cfg(test)]
            test_helper: Mutex::new(None),
        });
        let consent_path = dir.join(CONSENT_FILE);
        // Restore cannot opt in another appliance. Malformed, public, symlinked,
        // hardlinked, and non-regular local consent files leave capture disabled.
        if let Ok(Some(bytes)) = crate::backup::read_private_regular_file(&consent_path, 7) {
            let mode = match bytes.as_slice() {
                b"enabled" => PERSONAL,
                b"room" => ROOM,
                _ => OFF,
            };
            if mode != OFF
                && let Ok(stores) = service.open_stores(mode)
            {
                *service.stores.lock().unwrap() = Some(stores);
                service.auth.lock().unwrap().generation = mode;
            }
        }
        service
    }

    fn open_stores(&self, mode: u64) -> Result<Stores, String> {
        let profiles = if mode == PERSONAL {
            Some(
                SpeakerProfiles::open(self.dir.join(SPEAKER_PROFILES_FILE))
                    .map_err(|_| "Cannot open local voice profiles.")?,
            )
        } else {
            None
        };
        Ok(Stores {
            profiles,
            notes: Notebook::open(&self.dir.join(NOTEBOOK_FILE))
                .map_err(|_| "Cannot open local voice memory.")?,
        })
    }

    fn mode(&self) -> u64 {
        self.auth.lock().unwrap().mode()
    }

    // Caller holds `stores` and `auth`, serializing mode changes and commits.
    fn switch_locked(&self, auth: &mut AuthState, mode: u64) {
        auth.generation = (auth.generation & !MODE_MASK).wrapping_add(4) | mode;
        self.grants.clear();
        auth.consent = None;
    }

    fn cancel_active_worker(&self) {
        let prev = self.worker.lock().unwrap().take();
        if let Some(worker) = prev {
            worker.cancel_tx.send_replace(true);
        }
    }

    fn cancel_worker_if(&self, request_id: u64) {
        let prev = {
            let mut slot = self.worker.lock().unwrap();
            if slot.as_ref().is_some_and(|w| w.request_id == request_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(worker) = prev {
            worker.cancel_tx.send_replace(true);
        }
    }

    fn clear_worker_if(&self, request_id: u64) {
        let mut slot = self.worker.lock().unwrap();
        if slot.as_ref().is_some_and(|w| w.request_id == request_id) {
            *slot = None;
        }
    }

    pub fn enabled(&self) -> bool {
        self.mode() == PERSONAL
    }

    pub fn room_listening(&self) -> bool {
        self.mode() != OFF
    }

    pub fn available(&self) -> bool {
        #[cfg(test)]
        if let Some(helper) = self.test_helper.lock().unwrap().as_ref() {
            return helper.is_file();
        }
        self.helper.is_file()
    }

    #[cfg(test)]
    pub(crate) fn set_test_helper(&self, helper: PathBuf) {
        *self.test_helper.lock().unwrap() = Some(helper);
    }

    /// Called only by the paired Companion settings route. Consent is local to this
    /// installation, so restoring a backup on another appliance cannot enable capture.
    pub fn configure(&self, action: &str) -> Result<(), String> {
        let mut stores = self.stores.lock().unwrap();
        let consent = self.dir.join(CONSENT_FILE);
        match action {
            "enable" | "room" => {
                let (mode, content): (u64, &[u8]) = if action == "room" {
                    (ROOM, b"room")
                } else {
                    if !self.available() {
                        return Err("Speaker recognition is unavailable on this display.".into());
                    }
                    (PERSONAL, b"enabled")
                };
                if self.mode() != mode {
                    let opened = self.open_stores(mode)?;
                    write_file_atomic_durable(&consent, content, 0o600)
                        .map_err(|_| "Cannot save voice learning consent.")?;
                    {
                        let mut auth = self.auth.lock().unwrap();
                        self.switch_locked(&mut auth, mode);
                    }
                    self.cancel_active_worker();
                    *stores = Some(opened);
                }
            }
            "pause" | "erase" => {
                write_file_atomic_durable(&consent, b"paused", 0o600)
                    .map_err(|_| "Cannot save voice learning consent.")?;
                {
                    let mut auth = self.auth.lock().unwrap();
                    self.switch_locked(&mut auth, OFF);
                }
                self.cancel_active_worker();
                *stores = None;
                if action == "erase" {
                    for file in [SPEAKER_PROFILES_FILE, NOTEBOOK_FILE] {
                        match std::fs::remove_file(self.dir.join(file)) {
                            Ok(()) => {}
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(_) => return Err("Could not erase all local voice memory.".into()),
                        }
                    }
                    remove_orphaned_voice_temps(&self.dir)?;
                    std::fs::File::open(&self.dir)
                        .and_then(|d| d.sync_all())
                        .map_err(|_| "Could not finish erasing local voice memory.")?;
                }
            }
            _ => return Err("Unknown voice learning setting.".into()),
        }
        Ok(())
    }

    pub(crate) fn during_restore<T>(
        &self,
        restore: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let mut stores = self.stores.lock().unwrap();
        let mode = {
            let mut auth = self.auth.lock().unwrap();
            let mode = auth.mode();
            self.switch_locked(&mut auth, OFF);
            mode
        };
        self.cancel_active_worker();
        *stores = None;
        let result = restore();
        if mode != OFF {
            *stores = Some(self.open_stores(mode)?);
            let mut auth = self.auth.lock().unwrap();
            self.switch_locked(&mut auth, mode);
        }
        result
    }

    pub fn consent_status(&self, principal: &str) -> &'static str {
        let mut auth = self.auth.lock().unwrap();
        auth.prune_consent();
        match auth.consent.as_ref().filter(|c| c.principal == principal) {
            Some(c) if c.seed.is_some() => "confirm",
            Some(c) if c.request.is_some() => "listening",
            Some(_) => "armed",
            None => "idle",
        }
    }

    pub fn consent_step(self: &Arc<Self>, principal: &str, action: &str) -> Result<(), String> {
        let mut stores = self.stores.lock().unwrap();
        if action == "forget_me" {
            {
                let mut auth = self.auth.lock().unwrap();
                self.grants.forget_owner(principal);
                auth.prune_consent();
                if auth
                    .consent
                    .as_ref()
                    .is_some_and(|consent| consent.principal == principal)
                {
                    auth.consent = None;
                }
            }
            let mut offline;
            let stores = match stores.as_mut().filter(|active| active.profiles.is_some()) {
                Some(active) => active,
                None => {
                    offline = self.open_stores(PERSONAL)?;
                    &mut offline
                }
            };
            // Erase shelves before removing their owner mapping so failures remain retryable.
            for profile in stores.profiles()?.owned_profiles(principal) {
                stores
                    .notes
                    .forget_person(profile.as_str())
                    .map_err(|_| "Could not erase your personal notes.")?;
            }
            stores
                .profiles_mut()?
                .forget_owner(principal)
                .map_err(|_| "Could not erase your voice profile.")?;
            remove_orphaned_voice_temps(&self.dir)?;
            return Ok(());
        }
        if action == "confirm" {
            let (id, seed) = {
                let mut auth = self.auth.lock().unwrap();
                if auth.mode() != PERSONAL {
                    return Err("Personal learning is off.".into());
                }
                auth.prune_consent();
                if principal.is_empty()
                    || auth.consent.as_ref().is_some_and(|c| c.principal != principal)
                {
                    return Err("Voice learning is unavailable for this phone right now.".into());
                }
                let c = auth.consent.as_ref().ok_or("Voice request expired.")?;
                let (Some(id), Some(seed)) = (c.request, c.seed.as_ref()) else {
                    return Err("Finish your voice request first.".into());
                };
                (id, seed.clone())
            };
            let active_stores = stores.as_mut().ok_or("Voice learning is paused.")?;
            let mut committed = false;
            active_stores
                .profiles_mut()?
                .observe_with_gate(id, Some(&seed), Instant::now(), Some(principal), |commit| {
                    let mut auth = self.auth.lock().unwrap();
                    auth.prune_consent();
                    let still_valid = auth.mode() == PERSONAL
                        && auth
                            .consent
                            .as_ref()
                            .is_some_and(|c| c.principal == principal && c.request == Some(id));
                    if !still_valid {
                        return Err(io::Error::new(
                            ErrorKind::PermissionDenied,
                            "voice consent expired",
                        ));
                    }
                    commit()?;
                    auth.consent = None;
                    committed = true;
                    Ok(())
                })
                .map_err(|_| "Could not learn this voice.")?;
            if !committed {
                let mut auth = self.auth.lock().unwrap();
                if auth
                    .consent
                    .as_ref()
                    .is_some_and(|c| c.principal == principal && c.request == Some(id))
                {
                    auth.consent = None;
                }
                return Err(
                    "A newer voice request superseded this confirmation. Please try again.".into(),
                );
            }
            return Ok(());
        }

        let mut auth = self.auth.lock().unwrap();
        if auth.mode() != PERSONAL {
            return Err("Personal learning is off.".into());
        }
        if stores.is_none() {
            return Err("Voice learning is paused.".into());
        }
        auth.prune_consent();
        if principal.is_empty() || auth.consent.as_ref().is_some_and(|c| c.principal != principal) {
            return Err("Voice learning is unavailable for this phone right now.".into());
        }
        match action {
            "arm" if auth.consent.is_none() => {
                let expires = Instant::now() + Duration::from_secs(90);
                let weak = Arc::downgrade(self);
                let rt = tokio::runtime::Handle::try_current()
                    .map_err(|_| "Voice learning unavailable.")?;
                let expiry = rt
                    .spawn(async move {
                        tokio::time::sleep_until(expires.into()).await;
                        if let Some(service) = weak.upgrade() {
                            service.auth.lock().unwrap().prune_consent();
                        }
                    })
                    .abort_handle();
                auth.consent = Some(Consent {
                    principal: principal.to_owned(),
                    expires,
                    expiry,
                    request: None,
                    seed: None,
                });
            }
            "cancel" => auth.consent = None,
            _ => return Err("Voice learning is unavailable right now.".into()),
        }
        Ok(())
    }

    pub async fn recent_room_play_keys(self: &Arc<Self>) -> Vec<String> {
        if !self.room_listening() {
            return Vec::new();
        }
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let stores = service.stores.lock().unwrap();
            let Some(stores) = stores.as_ref() else {
                return Vec::new();
            };
            stores
                .notes
                .recent_listening(NotebookScope::Household)
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| entry.aliases.first())
                .map(|s| {
                    s.split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase()
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    pub fn private_request(&self, principal: &str) -> Option<String> {
        let _auth = self.auth.lock().unwrap();
        self.grants.pending(principal)
    }

    pub fn private_decision(
        &self,
        principal: &str,
        request: &str,
        allow: bool,
    ) -> Result<(), String> {
        let auth = self.auth.lock().unwrap();
        if auth.mode() == PERSONAL && self.grants.decide(principal, request, allow) {
            Ok(())
        } else {
            Err("This request is no longer awaiting your approval.".into())
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_private_request(&self, principal: &str) -> String {
        let _auth = self.auth.lock().unwrap();
        let nonce = Uuid::new_v4().to_string();
        self.grants
            .offer(principal, &nonce, Duration::from_secs(20));
        nonce
    }

    #[cfg(test)]
    fn arm_before_commit_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_commit_lock.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn fire_before_commit_hook(&self) {
        let hook = self.before_commit_lock.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn begin_request(self: &Arc<Self>) -> Arc<VoiceMemoryRequest> {
        let (generation, id) = {
            let mut auth = self.auth.lock().unwrap();
            auth.serial = auth.serial.wrapping_add(1);
            let id = auth.serial;
            let generation = auth.generation;
            auth.requests.insert(
                id,
                RequestAuth {
                    cancelled: false,
                    tools_open: true,
                },
            );
            (generation, id)
        };
        let (result, _) = watch::channel(None);
        Arc::new(VoiceMemoryRequest {
            service: Arc::clone(self),
            id,
            generation,
            source: Uuid::new_v4().to_string(),
            time: chrono::Utc::now().timestamp(),
            pcm: Mutex::new(if generation & MODE_MASK == PERSONAL {
                PcmState::Open(Vec::new())
            } else {
                PcmState::Disabled
            }),
            result,
            finished: AtomicBool::new(false),
            used: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
            onset: AtomicBool::new(false),
            preloaded: AtomicBool::new(false),
            skip_text: AtomicBool::new(false),
            final_input: Mutex::new(String::new()),
            budget: Mutex::new(4),
            alarm_toggles: Default::default(),
        })
    }
}

pub struct VoiceMemoryRequest {
    service: Arc<VoiceMemory>,
    id: u64,
    generation: u64,
    source: String,
    time: i64,
    pcm: Mutex<PcmState>,
    result: watch::Sender<Option<Option<SpeakerEmbedding>>>,
    finished: AtomicBool,
    used: AtomicBool,
    claimed: AtomicBool,
    onset: AtomicBool,
    preloaded: AtomicBool,
    skip_text: AtomicBool,
    final_input: Mutex<String>,
    budget: Mutex<u8>,
    // Ephemeral request identity only. No alarm data is stored in voice memory.
    pub(crate) alarm_toggles: crate::state::AlarmToggles,
}

impl Drop for VoiceMemoryRequest {
    fn drop(&mut self) {
        if let Ok(mut auth) = self.service.auth.lock() {
            auth.requests.remove(&self.id);
        }
        self.service.cancel_worker_if(self.id);
    }
}

impl VoiceMemoryRequest {
    /// True for the lifetime of an opted-in biometric transport, even if consent is later revoked.
    pub fn enabled(&self) -> bool {
        self.generation & MODE_MASK == PERSONAL
    }

    fn is_current_consent_locked(&self, auth: &AuthState) -> bool {
        auth.generation == self.generation
            && auth.requests.get(&self.id).is_some_and(|r| !r.cancelled)
    }

    fn is_active_locked(&self, auth: &AuthState) -> bool {
        self.generation & MODE_MASK != OFF && self.is_current_consent_locked(auth)
    }

    fn is_onset_current_locked(&self, auth: &AuthState) -> bool {
        self.is_active_locked(auth) && auth.latest_onset == self.id
    }

    fn is_tools_open_and_active_locked(&self, auth: &AuthState) -> bool {
        self.is_active_locked(auth)
            && auth.requests.get(&self.id).is_some_and(|r| r.tools_open)
    }

    fn is_tools_current_locked(&self, auth: &AuthState) -> bool {
        self.is_tools_open_and_active_locked(auth)
            && (!self.enabled() || auth.latest_onset == self.id)
    }

    fn active(&self) -> bool {
        let auth = self.service.auth.lock().unwrap();
        self.is_active_locked(&auth)
    }

    pub fn allows_shared_history(&self) -> bool {
        !self.enabled() && self.is_current_consent()
    }

    pub fn is_current_consent(&self) -> bool {
        let auth = self.service.auth.lock().unwrap();
        self.is_current_consent_locked(&auth)
    }

    /// Stop accepting tools at the provider boundary. Finalized input can still
    /// follow the notebook's independent persistence and phone consent path.
    pub fn close_tools(&self) {
        let mut auth = self.service.auth.lock().unwrap();
        if let Some(req) = auth.requests.get_mut(&self.id) {
            req.tools_open = false;
        }
    }

    pub fn tools_current(&self) -> bool {
        let auth = self.service.auth.lock().unwrap();
        self.is_tools_current_locked(&auth)
    }

    pub fn used_memory(&self) -> bool {
        self.used.load(Ordering::Acquire) || self.claimed.load(Ordering::Acquire)
    }

    /// Non-blocking check returning an already-computed CAM++ speaker profile ID when the request
    /// is still active and authorized, without unlocking or prompting private `VoiceMemory`.
    pub fn matched_speaker_id_if_ready(&self) -> Option<String> {
        if !self.enabled() || !self.tools_current() {
            return None;
        }
        let embedding = self
            .result
            .borrow()
            .as_ref()
            .and_then(|inner| inner.as_ref())
            .cloned()?;
        let mut stores = self.service.stores.try_lock().ok()?;
        let stores = stores.as_mut()?;
        let profiles = stores.profiles().ok()?;
        profiles
            .identify(&embedding)
            .map(|id| id.as_str().to_string())
    }

    pub fn push_pcm(&self, bytes: &[u8]) {
        if !self.enabled() || bytes.is_empty() {
            return;
        }
        {
            let pcm = self.pcm.lock().unwrap();
            match &*pcm {
                PcmState::Disabled => return,
                PcmState::Sealed => {
                    drop(pcm);
                    // Speech admitted after sealing falls outside the biometric sample
                    // and disqualifies private attribution for this request.
                    self.cancel();
                    return;
                }
                PcmState::Open(_) => {}
            }
        }
        let first_onset = !self.onset.swap(true, Ordering::AcqRel);
        if first_onset {
            // Follow-up slots may be allocated before anyone speaks. Linearize onset,
            // prior grant revocation, and one-shot phone consent binding under `auth`.
            let stale_onset = {
                let mut auth = self.service.auth.lock().unwrap();
                if !self.is_active_locked(&auth) {
                    return;
                }
                if auth.latest_onset > self.id {
                    if let Some(req) = auth.requests.get_mut(&self.id) {
                        req.cancelled = true;
                        req.tools_open = false;
                    }
                    self.service.grants.cancel(&self.source);
                    true
                } else {
                    auth.latest_onset = self.id;
                    self.service.grants.clear();
                    auth.prune_consent();
                    if let Some(c) = auth.consent.as_mut() {
                        if c.request.is_none() {
                            c.request = Some(self.id);
                            self.claimed.store(true, Ordering::Release);
                        } else if c.request != Some(self.id) {
                            auth.consent = None;
                        }
                    }
                    false
                }
            };
            if stale_onset {
                *self.pcm.lock().unwrap() = PcmState::Disabled;
                self.final_input.lock().unwrap().clear();
                self.result.send_replace(Some(None));
                return;
            }
        } else if !self.active() {
            return;
        }
        let mut accepted = false;
        let mut overflowed = false;
        let mut sealed_race = false;
        {
            let mut pcm = self.pcm.lock().unwrap();
            match &mut *pcm {
                PcmState::Open(buffer) => {
                    if bytes.len() % 2 != 0 || bytes.len() > PCM_BYTES - buffer.len() {
                        // Truncating could attribute the end of a multi-speaker request to its first voice.
                        *pcm = PcmState::Disabled;
                        self.result.send_replace(Some(None));
                        overflowed = true;
                    } else {
                        buffer.extend_from_slice(bytes);
                        accepted = true;
                    }
                }
                PcmState::Sealed => sealed_race = true,
                PcmState::Disabled => {}
            }
        }
        if sealed_race {
            self.cancel();
            return;
        }
        if overflowed {
            if first_onset {
                self.service.cancel_active_worker();
            } else {
                self.service.cancel_worker_if(self.id);
            }
            return;
        }
        if first_onset && accepted && self.spawn_worker_and_deliver(None) {
            self.preloaded.store(true, Ordering::Release);
        }
    }

    pub fn cancel(&self) {
        {
            let mut auth = self.service.auth.lock().unwrap();
            if let Some(req) = auth.requests.get_mut(&self.id) {
                req.cancelled = true;
                req.tools_open = false;
            }
            self.service.grants.cancel(&self.source);
            auth.prune_consent();
            if auth
                .consent
                .as_ref()
                .is_some_and(|c| c.request == Some(self.id))
            {
                auth.consent = None;
            }
        }
        self.service.cancel_worker_if(self.id);
        *self.pcm.lock().unwrap() = PcmState::Disabled;
        self.final_input.lock().unwrap().clear();
        self.result.send_replace(Some(None));
    }

    fn is_onset_current(&self) -> bool {
        let auth = self.service.auth.lock().unwrap();
        self.is_onset_current_locked(&auth)
    }

    fn spawn_worker_and_deliver(
        &self,
        immediate: Option<(Arc<VoiceMemoryRequest>, Vec<u8>)>,
    ) -> bool {
        if !self.enabled() || !self.is_onset_current() {
            return false;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let (seal_tx, seal_rx) = tokio::sync::oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let seal_slot = match immediate {
            Some(payload) => {
                let _ = seal_tx.send(payload);
                None
            }
            None => Some(seal_tx),
        };
        let prev = {
            let mut slot = self.service.worker.lock().unwrap();
            if slot.as_ref().is_some_and(|w| w.request_id > self.id) {
                return false;
            }
            slot.replace(ActiveWorker {
                request_id: self.id,
                seal_tx: seal_slot,
                cancel_tx,
            })
        };
        if let Some(prev) = prev {
            prev.cancel_tx.send_replace(true);
        }
        rt.spawn(run_worker_task(
            Arc::clone(&self.service),
            self.id,
            seal_rx,
            cancel_rx,
        ));
        // If `cancel()` or a mode switch raced with slot insertion, tear down now.
        if !self.is_onset_current() {
            self.service.cancel_worker_if(self.id);
            return false;
        }
        true
    }

    /// Only finalized user input can support a durable personal note.
    pub fn set_final_input(&self, text: &str) {
        if self.enabled() && self.active() && !text.is_empty() && text.len() <= 2400 {
            *self.final_input.lock().unwrap() = text.trim().to_owned();
        }
    }

    pub fn seal(self: &Arc<Self>) {
        let bytes = {
            let mut pcm = self.pcm.lock().unwrap();
            match std::mem::replace(&mut *pcm, PcmState::Sealed) {
                PcmState::Open(bytes) => bytes,
                PcmState::Disabled => {
                    *pcm = PcmState::Disabled;
                    return;
                }
                PcmState::Sealed => return,
            }
        };
        if !self.active() || bytes.len() < MIN_BYTES {
            self.service.cancel_worker_if(self.id);
            self.result.send_replace(Some(None));
            return;
        }
        let delivered = if self.preloaded.load(Ordering::Acquire) {
            let seal_tx = {
                let mut slot = self.service.worker.lock().unwrap();
                slot.as_mut()
                    .filter(|w| w.request_id == self.id)
                    .and_then(|w| w.seal_tx.take())
            };
            match seal_tx {
                Some(tx) => tx.send((Arc::clone(self), bytes)).is_ok(),
                None => false,
            }
        } else {
            self.spawn_worker_and_deliver(Some((Arc::clone(self), bytes)))
        };
        if !delivered {
            self.service.cancel_worker_if(self.id);
            self.result.send_replace(Some(None));
        }
    }

    pub(crate) async fn embedding(&self) -> Option<SpeakerEmbedding> {
        if !self.active() {
            return None;
        }
        let mut result = self.result.subscribe();
        let value = tokio::time::timeout(TIME_LIMIT, result.wait_for(|v| v.is_some()))
            .await
            .ok()?
            .ok()?
            .clone()
            .flatten();
        value.filter(|_| self.active())
    }

    fn with_current<T>(
        &self,
        f: impl FnOnce(&mut Stores) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut stores = self.service.stores.lock().unwrap();
        if !self.active() {
            return Err("Voice memory unavailable for this request.".into());
        }
        f(stores.as_mut().ok_or("Voice memory paused.")?)
    }

    fn with_current_tool<T>(
        &self,
        f: impl FnOnce(&mut Stores) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut stores = self.service.stores.lock().unwrap();
        if !self.tools_current() {
            return Err("This voice request has ended.".into());
        }
        let result = f(stores.as_mut().ok_or("Voice memory paused.")?)?;
        if !self.tools_current() {
            return Err("This voice request has ended.".into());
        }
        Ok(result)
    }

    fn commit_under_auth(
        &self,
        authorize: impl FnOnce(&AuthState) -> bool,
        commit: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(test)]
        self.service.fire_before_commit_hook();
        let auth = self.service.auth.lock().unwrap();
        if !authorize(&auth) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "voice request authorization revoked before commit",
            ));
        }
        commit()
    }

    async fn allow_private(&self, owner: &str, timeout: Duration) -> bool {
        let mut rx = {
            let auth = self.service.auth.lock().unwrap();
            if !self.is_onset_current_locked(&auth) {
                return false;
            }
            if self.service.grants.approved(owner, &self.source) {
                return true;
            }
            self.service.grants.offer(owner, &self.source, timeout)
        };
        let approved = matches!(
            tokio::time::timeout(timeout, rx.wait_for(|v| v.is_some())).await,
            Ok(Ok(value)) if *value == Some(true)
        );
        if !approved {
            return false;
        }
        let auth = self.service.auth.lock().unwrap();
        self.is_onset_current_locked(&auth) && self.service.grants.approved(owner, &self.source)
    }

    pub fn finish(self: &Arc<Self>, heard: &str) {
        self.finalize(heard);
    }

    pub(crate) fn finalize(self: &Arc<Self>, heard: &str) -> Option<tokio::task::JoinHandle<()>> {
        if !self.enabled()
            || !self.active()
            || self.finished.swap(true, Ordering::AcqRel)
            || heard.trim().is_empty()
        {
            return None;
        }
        self.seal();
        self.set_final_input(heard);
        let request = self.clone();
        Some(tokio::spawn(async move {
            let embedding = request.embedding().await;
            if request.claimed.load(Ordering::Acquire) {
                let mut auth = request.service.auth.lock().unwrap();
                auth.prune_consent();
                let active = request.is_active_locked(&auth);
                if let Some(c) = auth.consent.as_mut().filter(|c| c.request == Some(request.id)) {
                    if active && embedding.is_some() {
                        c.seed = embedding;
                    } else {
                        auth.consent = None;
                    }
                }
                return;
            }
            let Some(embedding) = embedding else { return };
            let task = request.clone();
            let matched = tokio::task::spawn_blocking(move || {
                task.with_current(|stores| {
                    let id = stores
                        .profiles_mut()?
                        .observe_with_gate(
                            task.id,
                            Some(&embedding),
                            Instant::now(),
                            None,
                            |commit| task.commit_under_auth(|auth| task.is_active_locked(auth), commit),
                        )
                        .map_err(|_| "Speaker profile unavailable.")?;
                    let profiles = stores.profiles()?;
                    Ok(id.and_then(|id| {
                        profiles
                            .owner_for(&id)
                            .map(|owner| (id.clone(), owner.to_owned()))
                    }))
                })
            })
            .await;
            let approved_for_finalize = |owner: &str| {
                let auth = request.service.auth.lock().unwrap();
                request.is_onset_current_locked(&auth)
                    && request.service.grants.approved(owner, &request.source)
            };
            if let Ok(Ok(Some((id, owner)))) = matched
                && !request.skip_text.load(Ordering::Acquire)
                && (!request.used_memory() || approved_for_finalize(&owner))
                && request.allow_private(&owner, Duration::from_secs(90)).await
            {
                let task = request.clone();
                let profile = id.clone();
                let saved_owner = owner.clone();
                let recorded = tokio::task::spawn_blocking(move || {
                    task.with_current(|stores| {
                        if stores.profiles()?.owner_for(&profile) != Some(saved_owner.as_str()) {
                            return Ok(None);
                        }
                        {
                            let auth = task.service.auth.lock().unwrap();
                            if !task.is_onset_current_locked(&auth)
                                || !task.service.grants.approved(&saved_owner, &task.source)
                            {
                                return Ok(None);
                            }
                        }
                        let text = task.final_input.lock().unwrap().clone();
                        if text.is_empty() {
                            return Ok(None);
                        }
                        stores
                            .notes
                            .record_turn_with_gate(
                                NotebookScope::Personal(profile.as_str()),
                                NotebookTurn {
                                    source: task.source.clone(),
                                    text: text.clone(),
                                    unix_time: task.time,
                                },
                                |commit| {
                                    task.commit_under_auth(
                                        |auth| {
                                            task.is_onset_current_locked(auth)
                                                && task
                                                    .service
                                                    .grants
                                                    .approved(&saved_owner, &task.source)
                                        },
                                        commit,
                                    )
                                },
                            )
                            .map_err(|_| "Cannot save the finalized request.")?;
                        Ok(Some(text))
                    })
                })
                .await;
                let _ = recorded;
            }
        }))
    }

    fn track(&self, output: &Value) -> Option<NotebookEntry> {
        if !output.pointer("/dispatch/started")?.as_bool()? {
            return None;
        }
        let track = output.get("track")?;
        let title = track.get("title")?.as_str()?.trim();
        let artist = track.get("artist")?.as_str()?.trim();
        let track_id = track.get("track_id")?.as_str()?;
        if title.is_empty() || track_id.is_empty() {
            return None;
        }
        let mut aliases = Vec::new();
        let mut summary = format!("הושמע השיר {title}");
        if !artist.is_empty() {
            summary.push_str(&format!(" — {artist}"));
        }
        // Many tracks share an artist. The primary alias is the recording, never the artist.
        let key = format!("{title} {artist}").trim().to_owned();
        aliases.push(key);
        // Only store an opaque catalog ID. A handoff URL can contain credentials.
        if track_id.len() <= 90
            && track_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_:".contains(&c))
        {
            aliases.push(format!("id {track_id}"));
        }
        Some(NotebookEntry {
            kind: NotebookKind::Listening,
            summary_he: summary,
            aliases,
            source: format!("play-{}", Uuid::new_v4()),
            unix_time: self.time,
        })
    }

    pub(crate) async fn played(self: &Arc<Self>, output: &Value) {
        {
            let auth = self.service.auth.lock().unwrap();
            if !self.is_tools_open_and_active_locked(&auth) {
                return;
            }
        }
        let Some(entry) = self.track(output) else {
            return;
        };
        let room = self.clone();
        let room_entry = entry.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let mut stores = room.service.stores.lock().unwrap();
            let Some(stores) = stores.as_mut() else {
                return Err("Voice memory paused.".to_owned());
            };
            stores
                .notes
                .record_with_gate(NotebookScope::Household, room_entry, |commit| {
                    room.commit_under_auth(
                        |auth| room.is_tools_open_and_active_locked(auth),
                        commit,
                    )
                })
                .map_err(|_| "Cannot save shared play.".to_owned())
        })
        .await;
        if !self.enabled() {
            return;
        }
        // Keep unapproved plays strictly in Household scope; personal listening
        // history requires an onset-current request with paired-phone approval.
        let approved_owner = {
            let auth = self.service.auth.lock().unwrap();
            if !self.is_onset_current_locked(&auth) {
                return;
            }
            self.service.grants.approved_owner(&self.source)
        };
        let Some(approved_owner) = approved_owner else {
            return;
        };
        let request = self.clone();
        tokio::spawn(async move {
            let Some(embedding) = request.embedding().await else {
                return;
            };
            let _ = tokio::task::spawn_blocking(move || {
                request.with_current(|stores| {
                    let profiles = stores.profiles()?;
                    if let Some(id) = profiles
                        .identify(&embedding)
                        .filter(|id| profiles.owner_for(id) == Some(approved_owner.as_str()))
                    {
                        stores
                            .notes
                            .record_with_gate(
                                NotebookScope::Personal(id.as_str()),
                                entry,
                                |commit| {
                                    request.commit_under_auth(
                                        |auth| {
                                            request.is_onset_current_locked(auth)
                                                && request
                                                    .service
                                                    .grants
                                                    .approved(&approved_owner, &request.source)
                                        },
                                        commit,
                                    )
                                },
                            )
                            .map_err(|_| "Cannot save personal play.")?;
                    }
                    Ok(())
                })
            })
            .await;
        });
    }
}

fn remove_orphaned_voice_temps(dir: &Path) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("Could not clean temporary voice memory files.".into()),
    };
    let prefixes = [
        format!("{SPEAKER_PROFILES_FILE}.tmp."),
        format!("{NOTEBOOK_FILE}.tmp."),
        format!("{CONSENT_FILE}.tmp."),
    ];
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err("Could not clean temporary voice memory files.".into()),
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Extracted {
    model: String,
    embedding: Vec<f32>,
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|cancelled| *cancelled).await;
}

async fn reap_child(child: &mut tokio::process::Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
}

async fn run_worker_task(
    service: Arc<VoiceMemory>,
    request_id: u64,
    mut seal_rx: tokio::sync::oneshot::Receiver<(Arc<VoiceMemoryRequest>, Vec<u8>)>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let permit = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            service.clear_worker_if(request_id);
            if let Ok((request, _)) = seal_rx.try_recv() {
                request.result.send_replace(Some(None));
            }
            return;
        }
        acquired = service.inference.clone().acquire_owned() => {
            match acquired {
                Ok(permit) => permit,
                Err(_) => {
                    service.clear_worker_if(request_id);
                    if let Ok((request, _)) = seal_rx.try_recv() {
                        request.result.send_replace(Some(None));
                    }
                    return;
                }
            }
        }
    };
    let _permit = permit;
    if *cancel_rx.borrow() {
        service.clear_worker_if(request_id);
        if let Ok((request, _)) = seal_rx.try_recv() {
            request.result.send_replace(Some(None));
        }
        return;
    }
    let Ok(mut child) = tokio::process::Command::new(&service.helper)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        // Leave `result` untouched unless `seal()` already delivered PCM, so
        // test fixtures with a non-executable helper can inject vectors.
        service.clear_worker_if(request_id);
        if let Ok((request, _)) = seal_rx.try_recv() {
            request.result.send_replace(Some(None));
        }
        return;
    };

    let sealed = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => None,
        _ = tokio::time::sleep(PRELOAD_LIMIT) => None,
        msg = &mut seal_rx => msg.ok(),
    };
    let Some((request, bytes)) = sealed else {
        reap_child(&mut child).await;
        service.clear_worker_if(request_id);
        if let Ok((request, _)) = seal_rx.try_recv() {
            request.result.send_replace(Some(None));
        }
        return;
    };

    let embedding = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => None,
        res = tokio::time::timeout(TIME_LIMIT, finish_extract(&mut child, bytes)) => {
            res.ok().flatten()
        }
    };
    reap_child(&mut child).await;
    service.clear_worker_if(request_id);
    request
        .result
        .send_replace(Some(embedding.filter(|_| request.active())));
}

async fn finish_extract(
    child: &mut tokio::process::Child,
    bytes: Vec<u8>,
) -> Option<SpeakerEmbedding> {
    let mut input = child.stdin.take()?;
    input.write_all(&bytes).await.ok()?;
    drop(input);
    drop(bytes);
    let mut json = Vec::new();
    child
        .stdout
        .take()?
        .take(8193)
        .read_to_end(&mut json)
        .await
        .ok()?;
    if json.len() > 8192 || !child.wait().await.ok()?.success() {
        return None;
    }
    let extracted: Extracted = serde_json::from_slice(&json).ok()?;
    (extracted.model == SPEAKER_EMBEDDING_MODEL)
        .then(|| SpeakerEmbedding::new(&extracted.embedding))?
}

tokio::task_local! {
    pub(crate) static CURRENT_REQUEST: Arc<VoiceMemoryRequest>;
}

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition::new("memory")
        .with_description("Call if asked: plays/variety=room; personal=approval; writes: summary_he+evidence")
        .with_parameters(json!({"type":"object","required":["action"],"properties":{
            "action":{"type":"string","enum":["plays","remove_play","variety","recent","search","favorites","save","correct","forget"]},
            "shared":{"type":"boolean"},"terms":{"type":"array","items":{"type":"string"}},
            "day":{"type":"string","description":"YYYY-MM-DD"},"summary_he":{"type":"string"},"evidence":{"type":"string"},"favorite":{"type":"boolean"}
        }}))
}

pub(crate) fn room_definition() -> ToolDefinition {
    ToolDefinition::new("memory")
        .with_description("Room listening history only (personal notes off): plays=recent songs, variety=avoid repeats.")
        .with_parameters(json!({"type":"object","required":["action"],"properties":{
            "action":{"type":"string","enum":["plays","variety"]},
            "terms":{"type":"array","items":{"type":"string"}},
            "day":{"type":"string","description":"YYYY-MM-DD"}
        }}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    action: String,
    #[serde(default)]
    shared: bool,
    #[serde(default)]
    terms: Vec<String>,
    #[serde(default)]
    summary_he: String,
    #[serde(default)]
    evidence: String,
    #[serde(default)]
    favorite: bool,
    #[serde(default)]
    day: Option<chrono::NaiveDate>,
}

impl VoiceMemoryRequest {
    pub(crate) async fn call(
        self: &Arc<Self>,
        args: Value,
        _router: &System2Router,
    ) -> Result<Value, String> {
        if self.enabled() {
            self.used.store(true, Ordering::Release);
        }
        let within_budget = {
            let mut left = self.budget.lock().unwrap();
            let allowed = *left > 0;
            *left = left.saturating_sub(1);
            allowed
        };
        let tools_open = {
            let auth = self.service.auth.lock().unwrap();
            self.is_tools_open_and_active_locked(&auth)
        };
        if !tools_open || !within_budget {
            return Err("Memory unavailable for this request.".into());
        }
        let q: Query = serde_json::from_value(args).map_err(|_| "Invalid memory request.")?;
        if q.terms.len() > 8
            || q.terms
                .iter()
                .any(|s| s.is_empty() || s.chars().count() > 96)
        {
            return Err("Invalid search terms.".into());
        }
        if !self.enabled() {
            if !matches!(q.action.as_str(), "plays" | "variety") {
                return Err("Only shared room listening history is enabled.".into());
            }
            return self.call_shared_read(q).await;
        }
        if q.shared && matches!(q.action.as_str(), "save" | "correct" | "forget") {
            return Err("Shared memory contains only room playback events.".into());
        }
        if q.shared && matches!(q.action.as_str(), "plays" | "variety" | "recent" | "search" | "favorites")
        {
            return self.call_shared_read(q).await;
        }

        // `plays` and `variety` stay strictly in shared Household room scope unless
        // this exact request already holds paired-phone approval from the matched owner.
        // Acoustic matching alone must never disclose a profile-specific listening subset.
        if matches!(q.action.as_str(), "plays" | "variety") {
            let approved_owner = {
                let auth = self.service.auth.lock().unwrap();
                if !self.is_tools_open_and_active_locked(&auth) {
                    return Err("This voice request has ended.".into());
                }
                self.is_tools_current_locked(&auth)
                    .then(|| self.service.grants.approved_owner(&self.source))
                    .flatten()
            };
            let Some(approved_owner) = approved_owner else {
                return self.call_shared_read(q).await;
            };
            self.seal();
            let embedding = self.embedding().await;
            let request = self.clone();
            return tokio::task::spawn_blocking(move || {
                let mut stores = request.service.stores.lock().unwrap();
                let stores = stores.as_mut().ok_or("Voice memory paused.")?;
                let auth_ok = |auth: &AuthState| {
                    request.is_tools_current_locked(auth)
                        && request.service.grants.approved(&approved_owner, &request.source)
                };
                let pre_ok = {
                    let auth = request.service.auth.lock().unwrap();
                    if !request.is_tools_open_and_active_locked(&auth) {
                        return Err("This voice request has ended.".into());
                    }
                    auth_ok(&auth)
                };
                let personal_id = if pre_ok {
                    embedding.as_ref().and_then(|emb| {
                        let profiles = stores.profiles().ok()?;
                        let id = profiles.identify(emb)?;
                        (profiles.owner_for(&id) == Some(approved_owner.as_str())).then_some(id)
                    })
                } else {
                    None
                };
                let scope = match personal_id.as_ref() {
                    Some(id) => NotebookScope::Personal(id.as_str()),
                    None => NotebookScope::Household,
                };
                let value = request.apply_read(stores, scope, &q)?;
                let auth = request.service.auth.lock().unwrap();
                let still_ok = if personal_id.is_some() {
                    auth_ok(&auth)
                } else {
                    request.is_tools_open_and_active_locked(&auth)
                };
                if !still_ok {
                    return Err("This voice request has ended.".into());
                }
                Ok(value)
            })
            .await
            .map_err(|_| "Memory worker unavailable.")?;
        }

        // Every personal read/write and every `remove_play` (room or personal) requires
        // an acoustic match to an owned profile AND explicit paired-phone approval.
        self.seal();
        let embedding = self
            .embedding()
            .await
            .ok_or("Speaker unknown. Shared plays are available.")?;
        let matched = {
            let request = self.clone();
            tokio::task::spawn_blocking(move || {
                request.with_current_tool(|stores| {
                    let profiles = stores.profiles()?;
                    Ok(profiles.identify(&embedding).and_then(|id| {
                        profiles
                            .owner_for(&id)
                            .map(|owner| (id.clone(), owner.to_owned()))
                    }))
                })
            })
            .await
            .map_err(|_| "Memory worker unavailable.")??
        };
        let (id, owner) = matched.ok_or("Speaker unknown. Shared plays are available.")?;
        if !self.allow_private(&owner, Duration::from_secs(20)).await {
            self.skip_text.store(true, Ordering::Release);
            return Err(
                "The paired phone did not approve personal memory for this request.".into(),
            );
        }

        let request = self.clone();
        let is_read = matches!(q.action.as_str(), "recent" | "search" | "favorites");
        tokio::task::spawn_blocking(move || {
            let mut stores = request.service.stores.lock().unwrap();
            let stores = stores.as_mut().ok_or("Voice memory paused.")?;
            if stores.profiles()?.owner_for(&id) != Some(owner.as_str()) {
                return Err("This voice request has ended.".into());
            }
            let authorized = |auth: &AuthState| {
                request.is_tools_current_locked(auth)
                    && request.service.grants.approved(&owner, &request.source)
            };
            {
                let auth = request.service.auth.lock().unwrap();
                if !authorized(&auth) {
                    return Err("This voice request has ended.".into());
                }
            }
            let scope = if q.shared && q.action == "remove_play" {
                NotebookScope::Household
            } else {
                NotebookScope::Personal(id.as_str())
            };
            if is_read {
                // Personal recall stays strictly local: never egress private notes or
                // raw finalized turns to a remote System 2 ranking hop.
                let value = request.apply_read(stores, scope, &q)?;
                let auth = request.service.auth.lock().unwrap();
                if !authorized(&auth) {
                    return Err("This voice request has ended.".into());
                }
                Ok(value)
            } else {
                request.apply_write(stores, scope, &q, |commit| {
                    request.commit_under_auth(authorized, commit)
                })
            }
        })
        .await
        .map_err(|_| "Memory worker unavailable.")?
    }

    async fn call_shared_read(self: &Arc<Self>, q: Query) -> Result<Value, String> {
        let request = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut stores = request.service.stores.lock().unwrap();
            let stores = stores.as_mut().ok_or("Voice memory paused.")?;
            {
                let auth = request.service.auth.lock().unwrap();
                if !request.is_tools_open_and_active_locked(&auth) {
                    return Err("This voice request has ended.".into());
                }
            }
            let value = request.apply_read(stores, NotebookScope::Household, &q)?;
            let auth = request.service.auth.lock().unwrap();
            if !request.is_tools_open_and_active_locked(&auth) {
                return Err("This voice request has ended.".into());
            }
            Ok(value)
        })
        .await
        .map_err(|_| "Memory worker unavailable.")?
    }

    fn apply_read(
        &self,
        stores: &Stores,
        scope: NotebookScope<'_>,
        q: &Query,
    ) -> Result<Value, String> {
        let notes = &stores.notes;
        let unavailable = |_| "Notebook unavailable or invalid input.".to_owned();
        match q.action.as_str() {
            "search" | "recent" => {
                if q.action == "search" && q.terms.is_empty() {
                    return Err("Supply original and Hebrew search terms.".into());
                }
                let found = notes
                    .lookup(scope, &q.terms, q.action == "recent")
                    .map_err(unavailable)?;
                Ok(json!({"entries":found.entries, "turns":found.turns}))
            }
            "favorites" => {
                let entries: Vec<_> = notes
                    .entries(scope)
                    .map_err(unavailable)?
                    .into_iter()
                    .filter(|e| e.kind == NotebookKind::Favorite)
                    .take(4)
                    .collect();
                Ok(json!({"explicit_favorites":entries}))
            }
            "plays" => {
                let plays = notes.plays(scope, &q.terms, q.day).map_err(unavailable)?;
                Ok(
                    json!({"plays":plays,"scope":if matches!(scope, NotebookScope::Household) { "room" } else { "speaker" }}),
                )
            }
            "variety" => {
                let entries: Vec<_> = notes
                    .recent_listening(scope)
                    .map_err(unavailable)?
                    .into_iter()
                    .take(5)
                    .map(|e| e.summary_he)
                    .collect();
                Ok(json!({"avoid_repeating":entries}))
            }
            _ => Err("Unknown memory action.".into()),
        }
    }

    fn apply_write<F>(
        &self,
        stores: &Stores,
        scope: NotebookScope<'_>,
        q: &Query,
        commit_gate: F,
    ) -> Result<Value, String>
    where
        F: FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        let notes = &stores.notes;
        let unavailable = |_| "Notebook unavailable or invalid input.".to_owned();
        match q.action.as_str() {
            "remove_play" => {
                if !self.final_input.lock().unwrap().contains(&q.evidence)
                    || q.evidence.trim().chars().count() < 2
                {
                    return Err("Quote the current correction.".into());
                }
                let source = q.terms.first().ok_or("Supply the exact play reference.")?;
                let (target_scope, resolved_source) = if source
                    .strip_prefix("play-")
                    .is_some_and(|s| Uuid::parse_str(s).is_ok())
                {
                    (scope, source.clone())
                } else {
                    let mut target_scope = scope;
                    let mut matches = notes.plays(scope, &q.terms, q.day).map_err(unavailable)?;
                    if matches.is_empty() && !matches!(scope, NotebookScope::Household) {
                        let room_matches = notes
                            .plays(NotebookScope::Household, &q.terms, q.day)
                            .map_err(unavailable)?;
                        if !room_matches.is_empty() {
                            target_scope = NotebookScope::Household;
                            matches = room_matches;
                        }
                    }
                    match matches.as_slice() {
                        [] => return Ok(json!({"removed": false})),
                        [only] => (target_scope, only.source.clone()),
                        _ => {
                            return Err(
                                "Multiple matching plays; call plays first and supply the exact play reference."
                                    .into(),
                            );
                        }
                    }
                };
                let removed = notes
                    .remove_play_with_gate(target_scope, &resolved_source, commit_gate)
                    .map_err(unavailable)?;
                Ok(json!({"removed":removed}))
            }
            "save" | "correct" | "forget" => {
                if q.shared {
                    return Err("Shared memory contains only room playback events.".into());
                }
                let input = self.final_input.lock().unwrap();
                if q.evidence.trim().chars().count() < 2 || !input.contains(q.evidence.trim()) {
                    return Err("A finalized quote from this request is required.".into());
                }
                drop(input);
                let alias = q.terms.first().ok_or("A subject is required.")?;
                if q.action == "forget" {
                    let n = notes
                        .forget_with_gate(scope, alias, commit_gate)
                        .map_err(unavailable)?;
                    self.skip_text.store(true, Ordering::Release);
                    return Ok(json!({"removed":n}));
                }
                let entry = NotebookEntry {
                    kind: if q.favorite {
                        NotebookKind::Favorite
                    } else {
                        NotebookKind::Fact
                    },
                    summary_he: q.summary_he.clone(),
                    aliases: q.terms.clone(),
                    source: self.source.clone(),
                    unix_time: self.time,
                };
                if q.action == "correct" {
                    let replaced = notes
                        .correct_with_gate(scope, alias, entry, commit_gate)
                        .map_err(unavailable)?;
                    self.skip_text.store(true, Ordering::Release);
                    Ok(json!({"corrected":replaced}))
                } else {
                    notes
                        .record_with_gate(scope, entry, commit_gate)
                        .map_err(unavailable)?;
                    Ok(json!({"saved":true}))
                }
            }
            _ => Err("Unknown memory action.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system2::{System2Error, System2Provider, System2Request, System2Response, System2Role};
    use crate::{CallerPrincipal, QuackRuntime, QuackRuntimeConfig};
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;
    const TEST_OWNER: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn with_memory() -> (tempfile::TempDir, Arc<VoiceMemory>) {
        let dir = tempdir().unwrap();
        let helper = dir.path().join("unused-helper");
        std::fs::write(&helper, []).unwrap();
        let service = VoiceMemory::new(dir.path(), &helper, None);
        service.configure("enable").unwrap();
        (dir, service)
    }

    // These inputs exercise authorization logic only; speaker accuracy is measured with public speech.
    fn policy_embedding(axis: usize, request: u64) -> SpeakerEmbedding {
        let mut values = vec![0.; crate::speaker_profiles::EMBEDDING_DIMENSIONS];
        values[axis] = 1.0;
        values[0] = request as f32 / 100.;
        SpeakerEmbedding::new(&values).unwrap()
    }

    fn scoped_request(memory: &Arc<VoiceMemory>, axis: usize) -> Arc<VoiceMemoryRequest> {
        let request = memory.begin_request();
        request.push_pcm(&[0, 0]);
        *request.pcm.lock().unwrap() = PcmState::Sealed;
        request
            .result
            .send_replace(Some(Some(policy_embedding(axis, request.id))));
        request
    }

    fn enroll_owner(service: &Arc<VoiceMemory>, axis: usize) -> crate::speaker_profiles::SpeakerProfileId {
        for i in 0..3 {
            let req = scoped_request(service, axis);
            service
                .stores
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .profiles_mut()
                .unwrap()
                .observe(
                    req.id,
                    Some(&policy_embedding(axis, req.id)),
                    Instant::now(),
                    (i == 0).then_some(TEST_OWNER),
                )
                .unwrap();
        }
        service
            .stores
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .profiles()
            .unwrap()
            .identify(&policy_embedding(axis, 99))
            .unwrap()
    }

    fn assert_no_temp_files(dir: &Path) {
        let temps: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(temps.is_empty(), "leftover atomic temp files: {temps:?}");
    }

    #[tokio::test]
    async fn provider_boundary_revokes_shared_and_private_tool_access() {
        let (_dir, service) = with_memory();
        let request = scoped_request(&service, 1);
        assert!(request.tools_current());
        assert!(request.with_current_tool(|_| Ok(())).is_ok());

        request.close_tools();
        assert!(request.is_current_consent());
        assert!(!request.tools_current());
        assert!(request.with_current_tool(|_| Ok(())).is_err());
        // Finalized transcript persistence has a separate scope.
        assert!(request.with_current(|_| Ok(())).is_ok());

        let router = System2Router::with_providers(vec![], 1, 1);
        for shared in [true, false] {
            assert!(
                request
                    .call(json!({"action": "recent", "shared": shared}), &router)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn consent_belongs_to_one_phone_request_and_stale_turns_lose_access() {
        let (_dir, service) = with_memory();
        service.consent_step(TEST_OWNER, "arm").unwrap();
        let first = scoped_request(&service, 1);
        assert!(first.used_memory());
        assert_eq!(service.consent_status("phone-b"), "idle");
        first.finish("one ordinary request");
        tokio::task::yield_now().await;
        assert_eq!(service.consent_status(TEST_OWNER), "confirm");
        assert!(service.consent_step("phone-b", "confirm").is_err());
        service.consent_step(TEST_OWNER, "confirm").unwrap();
        for _ in 0..2 {
            let r = scoped_request(&service, 1);
            let mut stores = service.stores.lock().unwrap();
            stores
                .as_mut()
                .unwrap()
                .profiles_mut()
                .unwrap()
                .observe(r.id, Some(&policy_embedding(1, r.id)), Instant::now(), None)
                .unwrap();
        }
        assert!(
            service
                .stores
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .profiles()
                .unwrap()
                .identify(&policy_embedding(1, 4))
                .is_some()
        );
        service.consent_step("phone-b", "arm").unwrap();
        let interrupted = scoped_request(&service, 2);
        interrupted.cancel();
        assert!(service.consent_step("phone-b", "confirm").is_err());
        service.configure("pause").unwrap();
        let disabled = service.begin_request();
        assert!(disabled.allows_shared_history());
        service.configure("enable").unwrap();
        assert!(!disabled.allows_shared_history());
        assert!(!first.is_current_consent());
        assert!(first.with_current(|_| Ok(())).is_err());
        service.configure("erase").unwrap();
        assert!(!service.dir.join(SPEAKER_PROFILES_FILE).exists());
    }

    #[tokio::test]
    async fn room_only_mode_records_and_serves_room_plays_without_biometric_helper() {
        let dir = tempdir().unwrap();
        // Missing helper: personal mode must stay unavailable, while room-only works cleanly.
        let service = VoiceMemory::new(dir.path(), &dir.path().join("missing-helper"), None);
        assert!(!service.available());
        assert!(service.configure("enable").is_err());
        service.configure("room").unwrap();
        assert!(!service.enabled());
        assert!(service.room_listening());

        let req = service.begin_request();
        assert!(!req.enabled());
        assert!(req.allows_shared_history());
        assert!(req.tools_current());
        let play = json!({
            "track": {"track_id": "track-room-1", "title": "Autumn", "artist": "Quartet"},
            "dispatch": {"started": true}
        });
        req.played(&play).await;

        let router = System2Router::with_providers(vec![], 1, 1);
        let plays = req.call(json!({"action": "plays"}), &router).await.unwrap();
        assert_eq!(plays["scope"], "room");
        assert!(plays.to_string().contains("Autumn"));
        let variety = req
            .call(json!({"action": "variety"}), &router)
            .await
            .unwrap();
        assert!(variety.to_string().contains("Autumn"));
        assert!(!req.used_memory());

        // Personal actions remain blocked in room-only mode.
        for action in ["favorites", "recent", "search", "save", "correct", "forget", "remove_play"]
        {
            assert!(
                req.call(json!({"action": action, "terms": ["Autumn"]}), &router)
                    .await
                    .is_err(),
                "room-only mode must block {action}"
            );
        }
        assert!(!dir.path().join(SPEAKER_PROFILES_FILE).exists());
        assert_eq!(service.recent_room_play_keys().await, vec!["autumn quartet"]);

        // Provider boundary closure still revokes room-only tool access.
        req.close_tools();
        assert!(req.call(json!({"action": "plays"}), &router).await.is_err());
    }

    #[tokio::test]
    async fn guest_cannot_select_someone_elses_notebook_and_plays_do_not_train_favorites() {
        let (_dir, service) = with_memory();
        let router = System2Router::with_providers(vec![], 1, 1);
        enroll_owner(&service, 1);

        let owner = scoped_request(&service, 1);
        owner.set_final_input("My favorite track is Blue Wave");
        let note = json!({"action":"save","terms":["Blue Wave","גל כחול"],"summary_he":"השיר המועדף הוא גל כחול",
            "evidence":"My favorite track is Blue Wave","favorite":true});
        let approval = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    assert!(
                        service
                            .private_decision("other-phone", &nonce, true)
                            .is_err()
                    );
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (saved, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(owner.call(note.clone(), &router), approval)
        })
        .await
        .expect("the authorized owner should be offered a private grant");
        saved.unwrap();
        let result = owner
            .call(json!({"action":"search","terms":["גל כחול"]}), &router)
            .await
            .unwrap();
        assert_eq!(result["entries"][0]["source"], owner.source);
        let play = json!({"track":{"track_id":"catalog-1","title":"Afternoon","artist":"Band"},
                          "dispatch":{"started":true}});
        let e = owner.track(&play).unwrap();
        assert_eq!(e.kind, NotebookKind::Listening);
        assert!(e.source.starts_with("play-"));
        assert!(
            owner
                .track(&json!({"dispatch":{"started":false}}))
                .is_none()
        );
        owner.set_final_input("Forget Blue Wave");
        owner
            .call(
                json!({"action":"forget","terms":["Blue Wave"],"evidence":"Forget Blue Wave"}),
                &router,
            )
            .await
            .unwrap();
        assert!(owner.skip_text.load(Ordering::Acquire));
        assert_eq!(
            owner
                .call(json!({"action":"favorites"}), &router)
                .await
                .unwrap()["explicit_favorites"],
            json!([])
        );
        let guest = scoped_request(&service, 2);
        guest.set_final_input("My favorite track is Blue Wave");
        assert!(guest.call(note, &router).await.is_err());
        assert!(
            guest
                .call(json!({"action":"favorites","profile":"someone"}), &router)
                .await
                .is_err()
        );
        let shared = guest
            .call(json!({"action":"favorites","shared":true}), &router)
            .await
            .unwrap();
        assert_eq!(shared["explicit_favorites"], json!([]));
    }

    #[tokio::test]
    async fn plays_and_variety_never_disclose_personal_subset_without_phone_approval() {
        let (_dir, service) = with_memory();
        let router = System2Router::with_providers(vec![], 1, 1);
        let profile = enroll_owner(&service, 1);
        let personal_play_source = format!("play-{}", Uuid::new_v4());
        {
            let stores = service.stores.lock().unwrap();
            let notes = &stores.as_ref().unwrap().notes;
            notes
                .record(
                    NotebookScope::Household,
                    NotebookEntry {
                        kind: NotebookKind::Listening,
                        summary_he: "הושמע השיר Room Song — Room Band".into(),
                        aliases: vec!["Room Song Room Band".into()],
                        source: format!("play-{}", Uuid::new_v4()),
                        unix_time: chrono::Utc::now().timestamp(),
                    },
                )
                .unwrap();
            notes
                .record(
                    NotebookScope::Personal(profile.as_str()),
                    NotebookEntry {
                        kind: NotebookKind::Listening,
                        summary_he: "הושמע השיר Secret Subset — Private Artist".into(),
                        aliases: vec!["Secret Subset Private Artist".into()],
                        source: personal_play_source.clone(),
                        unix_time: chrono::Utc::now().timestamp(),
                    },
                )
                .unwrap();
        }

        // Acoustic match alone without phone approval MUST stay in room scope.
        let acoustic_only = scoped_request(&service, 1);
        let plays = acoustic_only
            .call(json!({"action": "plays"}), &router)
            .await
            .unwrap();
        assert_eq!(plays["scope"], "room");
        assert!(!plays.to_string().contains("Secret Subset"));
        assert!(plays.to_string().contains("Room Song"));

        let variety = acoustic_only
            .call(json!({"action": "variety"}), &router)
            .await
            .unwrap();
        assert!(!variety.to_string().contains("Secret Subset"));
        assert!(variety.to_string().contains("Room Song"));

        // Removing a personal play MUST require paired-phone approval.
        acoustic_only.set_final_input("Remove Secret Subset from plays");
        let deny = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, false).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let remove_call = acoustic_only.call(
            json!({
                "action": "remove_play",
                "terms": [personal_play_source],
                "evidence": "Remove Secret Subset"
            }),
            &router,
        );
        let (removed, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(remove_call, deny)
        })
        .await
        .expect("personal remove_play must request paired-phone approval");
        assert!(removed.is_err());

        // Once the owning phone explicitly approves a request, personal plays/variety unlock.
        let approved_req = scoped_request(&service, 1);
        let approve = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (favs, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(approved_req.call(json!({"action": "favorites"}), &router), approve)
        })
        .await
        .unwrap();
        favs.unwrap();
        let personal_plays = approved_req
            .call(json!({"action": "plays"}), &router)
            .await
            .unwrap();
        assert_eq!(personal_plays["scope"], "speaker");
        assert!(personal_plays.to_string().contains("Secret Subset"));
    }

    #[tokio::test]
    async fn personal_search_never_calls_remote_system2_router() {
        struct SpyProvider(AtomicUsize);
        #[async_trait::async_trait]
        impl System2Provider for SpyProvider {
            fn id(&self) -> &str {
                "remote-spy"
            }
            fn roles(&self) -> &[System2Role] {
                &[System2Role::Reasoning]
            }
            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(System2Response {
                    provider_id: "remote-spy".into(),
                    model: "spy".into(),
                    text: "[]".into(),
                    json: None,
                    latency_ms: 0,
                })
            }
        }

        let (_dir, service) = with_memory();
        let spy = Arc::new(SpyProvider(AtomicUsize::new(0)));
        let router = System2Router::with_providers(vec![spy.clone()], 1, 10);
        let profile = enroll_owner(&service, 1);
        let owner = scoped_request(&service, 1);
        owner.set_final_input("Cello rehearsal on Friday and cello strings backup");
        let approve = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (first_save, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                owner.call(
                    json!({
                        "action": "save",
                        "terms": ["cello", "צ׳לו"],
                        "summary_he": "חזרת צ׳לו ביום שישי",
                        "evidence": "Cello rehearsal on Friday"
                    }),
                    &router
                ),
                approve
            )
        })
        .await
        .unwrap();
        first_save.unwrap();
        {
            let stores = service.stores.lock().unwrap();
            stores
                .as_ref()
                .unwrap()
                .notes
                .record_turn(
                    NotebookScope::Personal(profile.as_str()),
                    NotebookTurn {
                        source: "turn-second".into(),
                        text: "Remember cello strings for Friday".into(),
                        unix_time: 10,
                    },
                )
                .unwrap();
        }
        let found = owner
            .call(json!({"action": "search", "terms": ["cello"]}), &router)
            .await
            .unwrap();
        assert_eq!(found["entries"].as_array().unwrap().len(), 1);
        assert_eq!(found["turns"].as_array().unwrap().len(), 1);
        assert_eq!(
            spy.0.load(Ordering::SeqCst),
            0,
            "personal search must never egress private records to System2"
        );
    }

    #[tokio::test]
    async fn post_seal_pcm_cancels_private_attribution() {
        let (_dir, service) = with_memory();
        let req = service.begin_request();
        req.push_pcm(&vec![0u8; MIN_BYTES]);
        req.seal();
        assert!(req.is_current_consent());
        // Additional audio admitted after seal must revoke private eligibility.
        req.push_pcm(&[1, 0, 2, 0]);
        assert!(
            !req.is_current_consent(),
            "audio admitted after seal must cancel private eligibility"
        );
        assert!(!req.tools_current());
    }

    #[tokio::test]
    async fn commit_linearization_blocks_writes_on_cancel_new_onset_and_close_tools() {
        #[derive(Clone, Copy)]
        enum Interruption {
            Cancel,
            NewOnset,
            CloseTools,
        }

        for (action, interruption) in [
            ("save", Interruption::Cancel),
            ("correct", Interruption::NewOnset),
            ("forget", Interruption::CloseTools),
        ] {
            let (dir, service) = with_memory();
            let router = System2Router::with_providers(vec![], 1, 1);
            let profile = enroll_owner(&service, 1);
            // Seed an existing entry so `correct` and `forget` both attempt real disk mutations.
            {
                let stores = service.stores.lock().unwrap();
                stores
                    .as_ref()
                    .unwrap()
                    .notes
                    .record(
                        NotebookScope::Personal(profile.as_str()),
                        NotebookEntry {
                            kind: NotebookKind::Fact,
                            summary_he: "רשומה ראשונית על גיטרה".into(),
                            aliases: vec!["guitar".into(), "גיטרה".into()],
                            source: "seed-source".into(),
                            unix_time: 1,
                        },
                    )
                    .unwrap();
            }
            let notebook_path = dir.path().join(NOTEBOOK_FILE);
            let before_bytes = std::fs::read(&notebook_path).unwrap();

            let owner = scoped_request(&service, 1);
            owner.set_final_input("Update guitar or save piano or forget guitar now");
            // Pre-approve the exact request so the write proceeds straight to the commit barrier.
            let approve = async {
                loop {
                    if let Some(nonce) = service.private_request(TEST_OWNER) {
                        service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            };
            let (favs, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(owner.call(json!({"action": "favorites"}), &router), approve)
            })
            .await
            .unwrap();
            favs.unwrap();

            let entered_commit = Arc::new(Barrier::new(2));
            let release_commit = Arc::new(Barrier::new(2));
            let b_in = Arc::clone(&entered_commit);
            let b_out = Arc::clone(&release_commit);
            service.arm_before_commit_hook(move || {
                b_in.wait();
                b_out.wait();
            });

            let call_args = match action {
                "save" => json!({
                    "action": "save",
                    "terms": ["piano", "פסנתר"],
                    "summary_he": "מנגן בפסנתר בערב",
                    "evidence": "save piano"
                }),
                "correct" => json!({
                    "action": "correct",
                    "terms": ["guitar", "גיטרה"],
                    "summary_he": "רשומה מעודכנת על גיטרה",
                    "evidence": "Update guitar"
                }),
                "forget" => json!({
                    "action": "forget",
                    "terms": ["guitar"],
                    "evidence": "forget guitar"
                }),
                _ => unreachable!(),
            };

            let owner_bg = Arc::clone(&owner);
            let router_bg = System2Router::with_providers(vec![], 1, 1);
            let write_task = tokio::spawn(async move { owner_bg.call(call_args, &router_bg).await });

            // Wait deterministically until temp file is written+synced right before `auth` + `rename`.
            let waiter = tokio::task::spawn_blocking(move || entered_commit.wait());
            tokio::time::timeout(Duration::from_secs(3), waiter)
                .await
                .expect("write should reach commit gate")
                .unwrap();

            // Perform the concurrent interruption BEFORE releasing the commit gate.
            // Because `auth` is NOT held during disk I/O, none of these block!
            match interruption {
                Interruption::Cancel => owner.cancel(),
                Interruption::NewOnset => {
                    let next_speaker = service.begin_request();
                    next_speaker.push_pcm(&[1, 0, 2, 0]);
                }
                Interruption::CloseTools => owner.close_tools(),
            }

            let releaser = tokio::task::spawn_blocking(move || release_commit.wait());
            tokio::time::timeout(Duration::from_secs(3), releaser)
                .await
                .unwrap()
                .unwrap();

            let outcome = tokio::time::timeout(Duration::from_secs(3), write_task)
                .await
                .unwrap()
                .unwrap();
            assert!(
                outcome.is_err(),
                "{action} must fail closed when revoked before commit linearization"
            );
            assert_eq!(
                std::fs::read(&notebook_path).unwrap(),
                before_bytes,
                "{action} must not mutate voice-notebook.json after revocation"
            );
            assert_no_temp_files(dir.path());
        }
    }

    #[tokio::test]
    async fn commit_linearization_blocks_profile_promotion_on_cancel_without_poisoning_store() {
        let (dir, service) = with_memory();
        // Seed 2 samples so the 3rd observation attempts an on-disk promotion write.
        for i in 0..2 {
            let req = scoped_request(&service, 1);
            service
                .stores
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .profiles_mut()
                .unwrap()
                .observe(
                    req.id,
                    Some(&policy_embedding(1, req.id)),
                    Instant::now(),
                    (i == 0).then_some(TEST_OWNER),
                )
                .unwrap();
        }
        let profiles_path = dir.path().join(SPEAKER_PROFILES_FILE);
        assert!(!profiles_path.exists());

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let b_in = Arc::clone(&entered);
        let b_out = Arc::clone(&release);
        service.arm_before_commit_hook(move || {
            b_in.wait();
            b_out.wait();
        });

        let third = scoped_request(&service, 1);
        let handle = third.finalize("third ordinary request").unwrap();

        tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || entered.wait()),
        )
        .await
        .expect("promotion should reach commit gate")
        .unwrap();

        // Cancel right before rename.
        third.cancel();

        tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || release.wait()),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .unwrap()
            .unwrap();

        assert!(
            !profiles_path.exists(),
            "cancelled promotion must not write speaker-profiles.json"
        );
        assert_no_temp_files(dir.path());

        // Store must NOT be poisoned: a subsequent valid 3rd observation still promotes cleanly.
        let fourth = scoped_request(&service, 1);
        service
            .stores
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .profiles_mut()
            .unwrap()
            .observe(
                fourth.id,
                Some(&policy_embedding(1, fourth.id)),
                Instant::now(),
                None,
            )
            .unwrap();
        assert!(profiles_path.exists());
        assert!(
            service
                .stores
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .profiles()
                .unwrap()
                .identify(&policy_embedding(1, 99))
                .is_some()
        );
    }

    /// Validate the end-to-end persistence/consent path using the first clean reader
    /// from the separate public corpus harness. Aggregate coverage belongs to that
    /// harness, including every unrecognized reader. Text here is scripted tool input.
    #[tokio::test]
    #[ignore = "requires ARM64 speaker bundle and public target-qa.py dev-clean fixture"]
    async fn public_audio_request_reaches_paired_recall() {
        let dir = tempdir().unwrap();
        let fixture = PathBuf::from(std::env::var_os("QUACK_PUBLIC_SPEECH_FIXTURE").unwrap());
        let service = VoiceMemory::open(dir.path());
        service.configure("enable").unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let memory = &rt.ctx.voice_memory;
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(fixture.join("manifest.json")).unwrap()).unwrap();
        let clean: Vec<_> = manifest["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["kind"] == "clean")
            .collect();
        let owner = &clean[0]["speakers"][0];
        let own: Vec<_> = clean
            .iter()
            .filter(|c| c["speakers"][0] == *owner)
            .take(4)
            .collect();
        let capture = |case: &Value| {
            let bytes = std::fs::read(fixture.join(case["file"].as_str().unwrap())).unwrap();
            let request = memory.begin_request();
            for frame in bytes.chunks(640) {
                request.push_pcm(frame);
            }
            request.seal();
            request
        };
        memory.consent_step(TEST_OWNER, "arm").unwrap();
        for (n, case) in own[..3].iter().enumerate() {
            let request = capture(case);
            assert!(request.embedding().await.is_some());
            tokio::time::timeout(
                Duration::from_secs(3),
                request.finalize("ordinary request").unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
            if n == 0 {
                memory.consent_step(TEST_OWNER, "confirm").unwrap();
            }
        }
        let fourth = capture(own[3]);
        fourth.set_final_input("My favorite song is Blue Wave");
        let call = rt.invoke_for_voice(
            &fourth,
            "memory",
            json!({
                "action":"save","favorite":true,"evidence":"My favorite song is Blue Wave",
                "terms":["Blue Wave","גל כחול"],"summary_he":"השיר המועדף הוא גל כחול"
            }),
        );
        let approval = async {
            while memory.private_request(TEST_OWNER).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            memory
                .private_decision(TEST_OWNER, &fourth.source, true)
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(call, approval)
        })
        .await
        .unwrap();
        assert!(result.ok, "{}", result.output);
        let read = rt
            .invoke_for_voice(
                &fourth,
                "memory",
                json!({"action":"search","terms":["גל כחול"]}),
            )
            .await;
        assert_eq!(read.output["entries"][0]["source"], fourth.source);
        let other = capture(clean.iter().find(|c| c["speakers"][0] != *owner).unwrap());
        let other_read = rt
            .invoke_for_voice(&other, "memory", json!({"action":"favorites"}))
            .await;
        assert!(!other_read.ok && !other_read.output.to_string().contains("Blue Wave"));
        assert!(memory.private_request(TEST_OWNER).is_none());
    }

    #[tokio::test]
    async fn incomplete_or_overlong_input_and_unbound_callers_stay_unknown() {
        let (dir, service) = with_memory();
        let r = service.begin_request();
        r.push_pcm(&vec![0; PCM_BYTES]);
        r.push_pcm(&[0, 0]);
        r.seal();
        assert!(r.embedding().await.is_none());
        let r = service.begin_request();
        r.push_pcm(&[1]);
        r.seal();
        assert!(r.embedding().await.is_none());
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        for caller in [
            CallerPrincipal::FamilyVoice,
            CallerPrincipal::TouchUi,
            CallerPrincipal::ExternalMcp,
            CallerPrincipal::MaintainerCli,
        ] {
            assert!(
                !rt.invoke(caller, "memory", json!({"action":"favorites"}))
                    .await
                    .ok
            );
        }
    }

    fn write_spy_helper(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let helper = dir.join("spy-speaker-helper");
        let spawn_log = dir.join("spawns.log");
        let overlap_log = dir.join("overlap.log");
        let lock_file = dir.join("active.lock");
        let script = [
            "#!/usr/bin/python3".to_string(),
            "import fcntl, json, os, sys".to_string(),
            format!("lock = open({:?}, 'w')", lock_file.to_str().unwrap()),
            "try:".to_string(),
            "    fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)".to_string(),
            "except BlockingIOError:".to_string(),
            format!("    with open({:?}, 'a') as f:", overlap_log.to_str().unwrap()),
            "        f.write(f'{os.getpid()}\\n')".to_string(),
            "    sys.exit(1)".to_string(),
            format!("with open({:?}, 'a') as f:", spawn_log.to_str().unwrap()),
            "    f.write(f'{os.getpid()}\\n')".to_string(),
            "    f.flush()".to_string(),
            "data = sys.stdin.buffer.read()".to_string(),
            format!("if len(data) < {MIN_BYTES}:"),
            "    sys.exit(2)".to_string(),
            format!(
                "emb = [1.0] + [0.0] * ({} - 1)",
                crate::speaker_profiles::EMBEDDING_DIMENSIONS
            ),
            format!(
                "sys.stdout.write(json.dumps({{'model': {:?}, 'embedding': emb}}) + '\\n')",
                SPEAKER_EMBEDDING_MODEL
            ),
            "sys.stdout.flush()".to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        (helper, spawn_log, overlap_log)
    }

    async fn wait_for_spawn_count(spawn_log: &Path, expected: usize) -> Vec<u32> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(content) = std::fs::read_to_string(spawn_log) {
                let pids: Vec<u32> = content
                    .lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .collect();
                if pids.len() >= expected {
                    return pids;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} worker spawn(s)"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_pid_reaped(pid: u32) {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(3);
        while proc_dir.exists() {
            assert!(
                Instant::now() < deadline,
                "worker pid {pid} was not killed and reaped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn preload_spawns_at_onset_and_reuses_child_on_seal() {
        let dir = tempdir().unwrap();
        let (helper, spawn_log, overlap_log) = write_spy_helper(dir.path());
        let service = VoiceMemory::new(dir.path(), &helper, None);
        service.configure("enable").unwrap();

        let req = service.begin_request();
        // First PCM chunk triggers per-request preload BEFORE seal() is called.
        req.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 1).await;
        assert_eq!(pids.len(), 1);
        assert!(PathBuf::from(format!("/proc/{}", pids[0])).exists());

        // Sealing reuses the already-preloaded child instead of spawning a second one.
        req.push_pcm(&vec![0u8; MIN_BYTES - 2]);
        req.seal();
        assert!(req.embedding().await.is_some());
        wait_pid_reaped(pids[0]).await;

        let final_pids = wait_for_spawn_count(&spawn_log, 1).await;
        assert_eq!(final_pids.len(), 1, "seal() must reuse the onset-preloaded child");
        assert!(!overlap_log.exists(), "must never overlap two speaker workers");
        assert!(service.worker.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn preload_cleans_up_child_on_cancel_drop_pause_and_onset_replacement() {
        let dir = tempdir().unwrap();
        let (helper, spawn_log, overlap_log) = write_spy_helper(dir.path());
        let service = VoiceMemory::new(dir.path(), &helper, None);
        service.configure("enable").unwrap();

        // 1. cancel() kills and reaps the preloaded child immediately.
        let r1 = service.begin_request();
        r1.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 1).await;
        let pid1 = pids[0];
        r1.cancel();
        wait_pid_reaped(pid1).await;
        assert!(r1.embedding().await.is_none());

        // 2. New onset kills and reaps prior child BEFORE spawning the replacement (<= 1 active).
        let r2 = service.begin_request();
        r2.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 2).await;
        let pid2 = pids[1];

        let r3 = service.begin_request();
        r3.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 3).await;
        let pid3 = pids[2];
        wait_pid_reaped(pid2).await;
        assert!(!overlap_log.exists(), "onset replacement must reap old child before spawning new");

        // r3 completes cleanly when sealed.
        r3.push_pcm(&vec![0u8; MIN_BYTES - 2]);
        r3.seal();
        assert!(r3.embedding().await.is_some());
        wait_pid_reaped(pid3).await;

        // 3. Dropping an unsealed request kills and reaps its preloaded child (0 MiB idle RAM).
        let r4 = service.begin_request();
        r4.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 4).await;
        let pid4 = pids[3];
        drop(r4);
        wait_pid_reaped(pid4).await;

        // 4. Switching to room-only or pause kills and reaps any active preloaded child.
        let r5 = service.begin_request();
        r5.push_pcm(&[0, 0]);
        let pids = wait_for_spawn_count(&spawn_log, 5).await;
        let pid5 = pids[4];
        service.configure("room").unwrap();
        wait_pid_reaped(pid5).await;

        assert!(!overlap_log.exists(), "must never run >1 worker concurrently");
        assert!(service.worker.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn room_only_mode_never_spawns_speaker_helper() {
        let dir = tempdir().unwrap();
        let (helper, spawn_log, _) = write_spy_helper(dir.path());
        let service = VoiceMemory::new(dir.path(), &helper, None);
        service.configure("room").unwrap();
        assert!(service.room_listening());
        assert!(!service.enabled());

        let req = service.begin_request();
        req.push_pcm(&vec![0u8; MIN_BYTES]);
        req.seal();
        req.played(&json!({
            "track": {"track_id": "track-room-preload", "title": "Noon", "artist": "Trio"},
            "dispatch": {"started": true}
        }))
        .await;
        let router = System2Router::with_providers(vec![], 1, 1);
        let plays = req.call(json!({"action": "plays"}), &router).await.unwrap();
        assert_eq!(plays["scope"], "room");
        assert!(plays.to_string().contains("Noon"));
        req.finish("play something else");
        drop(req);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !spawn_log.exists(),
            "room-only mode must never spawn the speaker helper"
        );
        assert!(service.worker.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn finish_and_search_never_egress_personal_text_to_service_reasoning_router() {
        struct SpyProvider(AtomicUsize);
        #[async_trait::async_trait]
        impl System2Provider for SpyProvider {
            fn id(&self) -> &str {
                "remote-spy"
            }
            fn roles(&self) -> &[System2Role] {
                &[System2Role::Reasoning]
            }
            async fn generate(
                &self,
                _req: &System2Request,
            ) -> Result<System2Response, System2Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(System2Response {
                    provider_id: "remote-spy".into(),
                    model: "spy".into(),
                    text: "{}".into(),
                    json: Some(json!({
                        "kind": "fact",
                        "evidence": "My dog is Comet",
                        "summary_he": "הכלב שלי הוא קומט",
                        "aliases": ["Comet"]
                    })),
                    latency_ms: 0,
                })
            }
        }

        let dir = tempdir().unwrap();
        let helper = dir.path().join("unused-helper");
        std::fs::write(&helper, []).unwrap();
        let spy = Arc::new(SpyProvider(AtomicUsize::new(0)));
        let router = Arc::new(System2Router::with_providers(vec![spy.clone()], 1, 10));
        let service = VoiceMemory::new(dir.path(), &helper, Some(Arc::clone(&router)));
        service.configure("enable").unwrap();
        let profile = enroll_owner(&service, 1);

        // Approved ordinary turn via finalize() must save the turn locally without
        // sending personal transcript text to the service's System2Router.
        let req = scoped_request(&service, 1);
        let handle = req.finalize("My dog is Comet").unwrap();
        let approve = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            let (res, ()) = tokio::join!(handle, approve);
            res.unwrap();
        })
        .await
        .expect("finalize must complete after approval");

        // Personal turn is saved locally, and search stays strictly local too.
        let found = req
            .call(json!({"action": "search", "terms": ["Comet"]}), &router)
            .await
            .unwrap();
        assert!(found.to_string().contains("My dog is Comet"));
        assert_eq!(
            spy.0.load(Ordering::SeqCst),
            0,
            "personal finish() and search must never egress transcripts to System2Router"
        );
        let entries = service
            .stores
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .notes
            .entries(NotebookScope::Personal(profile.as_str()))
            .unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn acoustic_only_played_writes_only_to_household_never_personal() {
        let (_dir, service) = with_memory();
        let profile = enroll_owner(&service, 1);

        // Unapproved acoustic-only play must record ONLY to Household, never Personal.
        let acoustic_only = scoped_request(&service, 1);
        let play = json!({
            "track": {"track_id": "track-guest-1", "title": "Guest Song", "artist": "Band"},
            "dispatch": {"started": true}
        });
        acoustic_only.played(&play).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let stores = service.stores.lock().unwrap();
        let notes = &stores.as_ref().unwrap().notes;
        let room_plays = notes.recent_listening(NotebookScope::Household).unwrap();
        assert_eq!(room_plays.len(), 1);
        assert!(room_plays[0].summary_he.contains("Guest Song"));
        let personal_plays = notes
            .recent_listening(NotebookScope::Personal(profile.as_str()))
            .unwrap();
        assert!(
            personal_plays.is_empty(),
            "acoustic-only played() must never write into Personal listening history"
        );
        drop(stores);

        // With explicit paired-phone approval for this exact request, played() may
        // record into Personal scope as well as Household.
        let approved = scoped_request(&service, 1);
        let router = System2Router::with_providers(vec![], 1, 1);
        let approve = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (rec, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(approved.call(json!({"action": "favorites"}), &router), approve)
        })
        .await
        .expect("approved request should unlock personal grant");
        rec.unwrap();

        let owner_play = json!({
            "track": {"track_id": "track-owner-1", "title": "Owner Song", "artist": "Quartet"},
            "dispatch": {"started": true}
        });
        approved.played(&owner_play).await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let personal_plays = service
                .stores
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .notes
                .recent_listening(NotebookScope::Personal(profile.as_str()))
                .unwrap();
            if !personal_plays.is_empty() {
                assert!(personal_plays[0].summary_he.contains("Owner Song"));
                break;
            }
            assert!(Instant::now() < deadline, "approved play did not persist to Personal");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn superseded_confirm_returns_error_and_erase_cleans_orphaned_temps() {
        let (dir, service) = with_memory();
        // L3: if a newer request advances profiles.last_request before confirm(),
        // confirm() must fail explicitly and clear the superseded consent.
        service.consent_step(TEST_OWNER, "arm").unwrap();
        let req1 = scoped_request(&service, 1);
        req1.finalize("first voice sample").unwrap().await.unwrap();
        assert_eq!(service.consent_status(TEST_OWNER), "confirm");

        let newer = scoped_request(&service, 2);
        {
            let mut stores = service.stores.lock().unwrap();
            stores
                .as_mut()
                .unwrap()
                .profiles_mut()
                .unwrap()
                .observe(newer.id, Some(&policy_embedding(2, newer.id)), Instant::now(), None)
                .unwrap();
        }
        assert!(
            service.consent_step(TEST_OWNER, "confirm").is_err(),
            "superseded confirmation must return an explicit error"
        );
        assert_eq!(service.consent_status(TEST_OWNER), "idle");

        // L4: orphaned atomic `.tmp.*` crash files are cleaned on forget_me and erase.
        let orphan_prof = dir.path().join(format!("{SPEAKER_PROFILES_FILE}.tmp.99999.1"));
        let orphan_note = dir.path().join(format!("{NOTEBOOK_FILE}.tmp.99999.2"));
        std::fs::write(&orphan_prof, b"stale").unwrap();
        std::fs::write(&orphan_note, b"stale").unwrap();
        service.consent_step(TEST_OWNER, "forget_me").unwrap();
        assert!(!orphan_prof.exists());
        assert!(!orphan_note.exists());

        let orphan_consent = dir.path().join(format!("{CONSENT_FILE}.tmp.99999.3"));
        std::fs::write(&orphan_consent, b"stale").unwrap();
        service.configure("erase").unwrap();
        assert!(!orphan_consent.exists());

        // L5: symlinked or hardlinked voice-learning-consent leaves capture disabled.
        let consent_path = dir.path().join(CONSENT_FILE);
        write_file_atomic_durable(&consent_path, b"enabled", 0o600).unwrap();
        let hard = dir.path().join("consent-hardlink");
        std::fs::hard_link(&consent_path, &hard).unwrap();
        let reopened = VoiceMemory::new(dir.path(), &dir.path().join("unused-helper"), None);
        assert!(!reopened.enabled());
        assert!(!reopened.room_listening());
        std::fs::remove_file(&hard).unwrap();
    }

    #[tokio::test]
    async fn remove_play_resolves_single_unambiguous_play_and_rejects_ambiguous_or_non_play() {
        let (_dir, service) = with_memory();
        let router = System2Router::with_providers(vec![], 1, 1);
        enroll_owner(&service, 1);

        // Seed 1 unique room play, 2 ambiguous jazz room plays, and 1 personal favorite.
        for (id, title, artist) in [
            ("t1", "Yellow Submarine", "The Beatles"),
            ("t2", "Evening Jazz One", "Quartet"),
            ("t3", "Morning Jazz Two", "Quartet"),
        ] {
            let r = scoped_request(&service, 1);
            r.played(&json!({
                "track": {"track_id": id, "title": title, "artist": artist},
                "dispatch": {"started": true}
            }))
            .await;
        }
        let save_req = scoped_request(&service, 1);
        save_req.set_final_input("My favorite song is Blue Wave");
        let approve_save = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (saved, ()) = tokio::join!(
            save_req.call(
                json!({
                    "action": "save",
                    "terms": ["Blue Wave"],
                    "summary_he": "שיר אהוב: גל כחול",
                    "evidence": "My favorite song is Blue Wave",
                    "favorite": true
                }),
                &router
            ),
            approve_save
        );
        assert!(saved.unwrap()["saved"] == json!(true));

        let req = scoped_request(&service, 1);
        req.set_final_input("Remove Yellow Submarine or Jazz or Blue Wave from recent plays");
        let approve = async {
            loop {
                if let Some(nonce) = service.private_request(TEST_OWNER) {
                    service.private_decision(TEST_OWNER, &nonce, true).unwrap();
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        let (removed_unique, ()) = tokio::join!(
            req.call(
                json!({
                    "action": "remove_play",
                    "terms": ["Yellow Submarine"],
                    "evidence": "Remove Yellow Submarine"
                }),
                &router
            ),
            approve
        );
        assert_eq!(removed_unique.unwrap()["removed"], json!(true));

        // Ambiguous title matching 2 plays MUST error without deleting either.
        let ambiguous = req
            .call(
                json!({
                    "action": "remove_play",
                    "terms": ["Jazz"],
                    "evidence": "Remove Yellow Submarine or Jazz"
                }),
                &router
            )
            .await;
        assert!(ambiguous.is_err());

        // Non-play personal favorite MUST NOT be touched by remove_play.
        let non_play = req
            .call(
                json!({
                    "action": "remove_play",
                    "terms": ["Blue Wave"],
                    "evidence": "Blue Wave"
                }),
                &router
            )
            .await
            .unwrap();
        assert_eq!(non_play["removed"], json!(false));

        let favs = req
            .call(json!({"action": "favorites"}), &router)
            .await
            .unwrap();
        assert!(favs.to_string().contains("Blue Wave"));

        let room_plays = scoped_request(&service, 1)
            .call(json!({"action": "plays", "shared": true}), &router)
            .await
            .unwrap();
        let text = room_plays.to_string();
        assert!(!text.contains("Yellow Submarine"));
        assert!(text.contains("Evening Jazz One"));
        assert!(text.contains("Morning Jazz Two"));
    }
}
