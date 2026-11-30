// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Local anonymous profiles for voice personalization. Access to private facts remains
//! per request and requires a match against an already established profile.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::{Uuid, Variant};

pub const EMBEDDING_DIMENSIONS: usize = 192;
pub const SPEAKER_PROFILES_FILE: &str = "speaker-profiles.json";
pub const SPEAKER_EMBEDDING_MODEL: &str = "3dspeaker-campplus-zh-en-v1";
const DISK_VERSION: u32 = 2;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_PROFILES: usize = 8;
const MAX_PENDING: usize = 8;
const SAMPLE_COUNT: usize = 3;
const QUARANTINE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// These cosine thresholds were selected using four-second LibriSpeech clips for
// this model. Leave a gap between novelty and confidence, and require the weaker
// anchor to clear the runner-up margin.
const NOVELTY_CEILING: f32 = 0.50;
const MATCH_FLOOR: f32 = 0.60;
const PROMOTION_FLOOR: f32 = 0.60;
const RUNNER_UP_MARGIN: f32 = 0.15;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpeakerProfileId(String);

impl SpeakerProfileId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Decode an existing ID from local storage. This does not establish a voice match.
    pub fn parse(value: &str) -> Option<Self> {
        let uuid = Uuid::parse_str(value).ok()?;
        (uuid.get_version_num() == 4
            && uuid.get_variant() == Variant::RFC4122
            && uuid.hyphenated().to_string() == value)
            .then(|| Self(value.to_owned()))
    }
}

#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct SpeakerEmbedding(Vec<f32>);

impl<'de> Deserialize<'de> for SpeakerEmbedding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let embedding = Self(Vec::deserialize(deserializer)?);
        if embedding.valid_on_disk() {
            Ok(embedding)
        } else {
            Err(serde::de::Error::custom("invalid unit speaker embedding"))
        }
    }
}

impl SpeakerEmbedding {
    pub fn new(values: &[f32]) -> Option<Self> {
        let norm_squared = norm_squared(values)?;
        if norm_squared <= f64::EPSILON {
            return None;
        }
        let norm = norm_squared.sqrt();
        Some(Self(
            values
                .iter()
                .map(|v| (f64::from(*v) / norm) as f32)
                .collect(),
        ))
    }

    fn valid_on_disk(&self) -> bool {
        norm_squared(&self.0).is_some_and(|norm| (norm - 1.0).abs() <= 0.001)
    }

    fn cosine(&self, other: &Self) -> f32 {
        self.0.iter().zip(&other.0).map(|(x, y)| x * y).sum()
    }
}

fn norm_squared(values: &[f32]) -> Option<f64> {
    if values.len() != EMBEDDING_DIMENSIONS {
        return None;
    }
    let squared = values.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    squared.is_finite().then_some(squared)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    id: String,
    owner: String,
    samples: [SpeakerEmbedding; SAMPLE_COUNT],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile<M, P> {
    version: u32,
    model: M,
    profiles: P,
}

struct Candidate {
    started: Instant,
    owner: String,
    samples: Vec<SpeakerEmbedding>,
}

impl Candidate {
    fn active(&self, now: Instant) -> bool {
        now.checked_duration_since(self.started)
            .is_some_and(|age| age < QUARANTINE_TTL)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpeakerProfileError {
    #[error("speaker profile storage I/O failed")]
    Io(#[from] io::Error),
    #[error("invalid or incompatible speaker profile storage")]
    InvalidState,
    #[error("invalid speaker profile seed owner")]
    InvalidSeedOwner,
}

/// A single runtime owns the profile file. Quarantine lives only in memory.
pub struct SpeakerProfiles {
    path: PathBuf,
    profiles: Vec<Profile>,
    pending: Vec<Candidate>,
    last_request: Option<u64>,
    write_failed: bool,
}

impl SpeakerProfiles {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SpeakerProfileError> {
        let path = path.as_ref();
        let profiles = match crate::backup::read_private_regular_file(path, MAX_FILE_BYTES as usize)
        {
            Ok(Some(bytes)) => {
                let disk: ProfileFile<&str, Vec<Profile>> = serde_json::from_slice(&bytes)
                    .map_err(|_| SpeakerProfileError::InvalidState)?;
                if disk.version != DISK_VERSION
                    || disk.model != SPEAKER_EMBEDDING_MODEL
                    || disk.profiles.len() > MAX_PROFILES
                    || !valid_profiles(&disk.profiles)
                {
                    return Err(SpeakerProfileError::InvalidState);
                }
                disk.profiles
            }
            Ok(None) => Vec::new(),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData
                ) =>
            {
                return Err(SpeakerProfileError::InvalidState);
            }
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            path: path.to_owned(),
            profiles,
            pending: Vec::new(),
            last_request: None,
            write_failed: false,
        })
    }

    /// Match the current request without training or retaining a voice scope.
    pub fn identify(&self, embedding: &SpeakerEmbedding) -> Option<SpeakerProfileId> {
        if self.write_failed {
            return None;
        }
        let (best, runner) = self.rank_observation(embedding, Instant::now());
        self.established_match(best?, runner)
    }

    /// Return the paired principal that consented to seed this established profile.
    pub fn owner_for(&self, id: &SpeakerProfileId) -> Option<&str> {
        if self.write_failed {
            return None;
        }
        self.profiles
            .iter()
            .find(|profile| profile.id == id.as_str())
            .map(|profile| profile.owner.as_str())
    }

    /// Inventory the established scopes associated with the paired principal.
    pub fn owned_profiles(&self, owner: &str) -> Vec<SpeakerProfileId> {
        self.profiles
            .iter()
            .filter(|profile| profile.owner == owner)
            .map(|profile| SpeakerProfileId(profile.id.clone()))
            .collect()
    }

    /// Revoke only this principal's voice profiles and unconfirmed candidates.
    pub fn forget_owner(&mut self, owner: &str) -> Result<(), SpeakerProfileError> {
        if !valid_owner(owner) {
            return Err(SpeakerProfileError::InvalidSeedOwner);
        }
        self.pending.retain(|candidate| candidate.owner != owner);
        if self.write_failed {
            return Err(SpeakerProfileError::InvalidState);
        }
        let remaining: Vec<_> = self
            .profiles
            .iter()
            .filter(|profile| profile.owner != owner)
            .collect();
        if remaining.len() == self.profiles.len() {
            return Ok(());
        }
        if let Err(error) = self.persist(&remaining) {
            // The write may have reached rename before a sync failed.
            self.write_failed = true;
            return Err(error);
        }
        self.profiles.retain(|profile| profile.owner != owner);
        Ok(())
    }

    /// Call once per request with a fresh monotonic ID. A verified paired principal
    /// may seed a candidate with explicit speaker consent. Later ordinary requests
    /// may confirm an existing candidate. Absence, ambiguity, stale request IDs
    /// and the request that completes a promotion all resolve to None.
    pub fn observe(
        &mut self,
        request_id: u64,
        embedding: Option<&SpeakerEmbedding>,
        now: Instant,
        seed_owner: Option<&str>,
    ) -> Result<Option<SpeakerProfileId>, SpeakerProfileError> {
        self.observe_with_gate(request_id, embedding, now, seed_owner, |commit| commit())
    }

    /// Linearized variant whose `commit_gate` runs atomically around the final
    /// `rename` (or state mutation when no promotion writes disk). If `commit_gate`
    /// declines before `rename`, in-memory and on-disk state remain untouched.
    pub(crate) fn observe_with_gate<F>(
        &mut self,
        request_id: u64,
        embedding: Option<&SpeakerEmbedding>,
        now: Instant,
        seed_owner: Option<&str>,
        commit_gate: F,
    ) -> Result<Option<SpeakerProfileId>, SpeakerProfileError>
    where
        F: FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        if seed_owner.is_some_and(|owner| !valid_owner(owner)) {
            return Err(SpeakerProfileError::InvalidSeedOwner);
        }
        if self.write_failed {
            return Err(SpeakerProfileError::InvalidState);
        }
        if self.last_request.is_some_and(|last| request_id <= last) {
            return Ok(None);
        }
        let Some(embedding) = embedding else {
            commit_gate(&mut || Ok(()))?;
            self.pending.retain(|candidate| candidate.active(now));
            self.last_request = Some(request_id);
            return Ok(None);
        };

        let (best, runner) = self.rank_observation(embedding, now);
        if let Some(best) = best {
            if let Some(id) = self.established_match(best, runner) {
                commit_gate(&mut || Ok(()))?;
                self.pending.retain(|candidate| candidate.active(now));
                self.last_request = Some(request_id);
                return Ok(Some(id));
            }
            if self.profiles.len() == MAX_PROFILES {
                commit_gate(&mut || Ok(()))?;
                self.pending.retain(|candidate| candidate.active(now));
                self.last_request = Some(request_id);
                return Ok(None);
            }
            if best.index >= self.profiles.len()
                && best.weakest >= PROMOTION_FLOOR
                && runner <= NOVELTY_CEILING
                && best.weakest - runner >= RUNNER_UP_MARGIN
            {
                let index = best.index - self.profiles.len();
                self.confirm_with_gate(index, embedding, now, request_id, commit_gate)?;
                return Ok(None);
            }
            if best.strongest > NOVELTY_CEILING {
                commit_gate(&mut || Ok(()))?;
                self.pending.retain(|candidate| candidate.active(now));
                self.last_request = Some(request_id);
                return Ok(None);
            }
        }
        commit_gate(&mut || Ok(()))?;
        self.pending.retain(|candidate| candidate.active(now));
        self.last_request = Some(request_id);
        if let Some(owner) = seed_owner
            && self.profiles.len() < MAX_PROFILES
            && self.pending.len() < MAX_PENDING
        {
            self.pending.push(Candidate {
                started: now,
                owner: owner.to_owned(),
                samples: vec![embedding.clone()],
            });
        }
        Ok(None)
    }

    fn rank_observation(
        &self,
        embedding: &SpeakerEmbedding,
        now: Instant,
    ) -> (Option<RankedScore>, f32) {
        let established = self
            .profiles
            .iter()
            .map(|profile| Some(&profile.samples[..]));
        let pending = self.pending.iter().map(|candidate| {
            candidate
                .active(now)
                .then_some(candidate.samples.as_slice())
        });
        rank(
            established
                .chain(pending)
                .enumerate()
                .filter_map(|(index, anchors)| {
                    let (weakest, strongest) = score(embedding, anchors?);
                    Some(RankedScore {
                        index,
                        weakest,
                        strongest,
                    })
                }),
        )
    }

    fn established_match(&self, best: RankedScore, runner: f32) -> Option<SpeakerProfileId> {
        let profile = self.profiles.get(best.index)?;
        (best.weakest >= MATCH_FLOOR && best.weakest - runner >= RUNNER_UP_MARGIN)
            .then(|| SpeakerProfileId(profile.id.clone()))
    }

    fn confirm_with_gate<F>(
        &mut self,
        index: usize,
        embedding: &SpeakerEmbedding,
        now: Instant,
        request_id: u64,
        commit_gate: F,
    ) -> Result<(), SpeakerProfileError>
    where
        F: FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        if self.pending[index]
            .samples
            .iter()
            .any(|sample| sample.0 == embedding.0)
        {
            commit_gate(&mut || Ok(()))?;
            self.pending.retain(|candidate| candidate.active(now));
            self.last_request = Some(request_id);
            return Ok(());
        }
        if self.pending[index].samples.len() + 1 < SAMPLE_COUNT {
            commit_gate(&mut || Ok(()))?;
            self.pending[index].samples.push(embedding.clone());
            self.pending.retain(|candidate| candidate.active(now));
            self.last_request = Some(request_id);
            return Ok(());
        }

        let mut promoted_samples = self.pending[index].samples.clone();
        promoted_samples.push(embedding.clone());
        let new_profile = Profile {
            id: Uuid::new_v4().hyphenated().to_string(),
            owner: self.pending[index].owner.clone(),
            samples: promoted_samples
                .try_into()
                .ok()
                .expect("complete candidate"),
        };
        let mut next_refs: Vec<&Profile> = self.profiles.iter().collect();
        next_refs.push(&new_profile);
        let mut gate_called = false;
        let mut commit_attempted = false;
        let res = self.persist_with_gate(&next_refs, |commit| {
            gate_called = true;
            commit_gate(&mut || {
                commit_attempted = true;
                commit()
            })
        });
        if let Err(error) = res {
            // A real disk/persistence failure (temp write/sync/chmod, rename, or parent sync)
            // poisons the store so it fails closed. Only a deliberate pre-commit gate denial
            // (where the gate ran and declined to call `commit`) leaves the store intact.
            if !gate_called || commit_attempted {
                self.write_failed = true;
            }
            return Err(error);
        }
        self.pending.swap_remove(index);
        self.pending.retain(|candidate| candidate.active(now));
        self.profiles.push(new_profile);
        self.last_request = Some(request_id);
        Ok(())
    }

    fn persist(&self, profiles: &[impl Serialize]) -> Result<(), SpeakerProfileError> {
        self.persist_with_gate(profiles, |commit| commit())
    }

    fn persist_with_gate<F>(
        &self,
        profiles: &[impl Serialize],
        commit_gate: F,
    ) -> Result<(), SpeakerProfileError>
    where
        F: FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
    {
        let bytes = serde_json::to_vec(&ProfileFile {
            version: DISK_VERSION,
            model: SPEAKER_EMBEDDING_MODEL,
            profiles,
        })
        .map_err(|_| SpeakerProfileError::InvalidState)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(SpeakerProfileError::InvalidState);
        }
        crate::backup::write_file_atomic_durable_with_commit_gate(
            &self.path,
            &bytes,
            0o600,
            commit_gate,
        )?;
        Ok(())
    }
}

fn valid_owner(owner: &str) -> bool {
    owner.len() == 64
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_profiles(profiles: &[Profile]) -> bool {
    profiles.iter().enumerate().all(|(index, profile)| {
        SpeakerProfileId::parse(&profile.id).is_some()
            && valid_owner(&profile.owner)
            && profile
                .samples
                .iter()
                .enumerate()
                .all(|(sample_index, sample)| {
                    profile.samples[..sample_index]
                        .iter()
                        .all(|prior| sample.0 != prior.0 && sample.cosine(prior) >= PROMOTION_FLOOR)
                })
            && profiles[..index].iter().all(|prior| {
                profile.id != prior.id
                    && profile
                        .samples
                        .iter()
                        .all(|sample| score(sample, &prior.samples).1 <= NOVELTY_CEILING)
            })
    })
}

fn score(sample: &SpeakerEmbedding, anchors: &[SpeakerEmbedding]) -> (f32, f32) {
    anchors.iter().map(|anchor| sample.cosine(anchor)).fold(
        (f32::INFINITY, f32::NEG_INFINITY),
        |(weakest, strongest), cosine| (weakest.min(cosine), strongest.max(cosine)),
    )
}

#[derive(Clone, Copy)]
struct RankedScore {
    index: usize,
    weakest: f32,
    strongest: f32,
}

fn rank(scores: impl Iterator<Item = RankedScore>) -> (Option<RankedScore>, f32) {
    let mut best: Option<RankedScore> = None;
    let mut runner = f32::NEG_INFINITY;
    for score in scores {
        if let Some(current) = best {
            if score.strongest <= current.strongest {
                runner = runner.max(score.strongest);
                continue;
            }
            runner = runner.max(current.strongest);
        }
        best = Some(score);
    }
    (best, runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_OWNER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn voice(x: f32, y: f32, variation: f32) -> SpeakerEmbedding {
        let mut values = vec![0.0; EMBEDDING_DIMENSIONS];
        values[..3].copy_from_slice(&[x, y, variation]);
        SpeakerEmbedding::new(&values).unwrap()
    }

    fn observe(
        store: &mut SpeakerProfiles,
        id: u64,
        sample: Option<&SpeakerEmbedding>,
        now: Instant,
    ) -> Option<SpeakerProfileId> {
        store.observe(id, sample, now, None).unwrap()
    }

    fn seed(
        store: &mut SpeakerProfiles,
        id: u64,
        sample: &SpeakerEmbedding,
        now: Instant,
    ) -> Option<SpeakerProfileId> {
        store.observe(id, Some(sample), now, Some(OWNER)).unwrap()
    }

    fn promote(
        store: &mut SpeakerProfiles,
        first: u64,
        x: f32,
        y: f32,
        now: Instant,
    ) -> SpeakerProfileId {
        promote_owned(store, first, x, y, now, OWNER)
    }

    fn promote_owned(
        store: &mut SpeakerProfiles,
        first: u64,
        x: f32,
        y: f32,
        now: Instant,
        owner: &str,
    ) -> SpeakerProfileId {
        assert_eq!(
            store
                .observe(first, Some(&voice(x, y, 0.0)), now, Some(owner))
                .unwrap(),
            None
        );
        for (offset, variation) in [0.02, -0.02].into_iter().enumerate() {
            assert_eq!(
                observe(
                    store,
                    first + 1 + offset as u64,
                    Some(&voice(x, y, variation)),
                    now
                ),
                None
            );
        }
        observe(store, first + 3, Some(&voice(x, y, 0.01)), now).unwrap()
    }

    #[test]
    fn forget_owner_removes_all_matching_state_and_preserves_other_owners() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let first = promote(&mut store, 1, 1.0, 0.0, now);
        let second = promote_owned(&mut store, 5, 0.0, 1.0, now, OTHER_OWNER);
        let third = promote(&mut store, 9, -1.0, 0.0, now);
        seed(&mut store, 13, &voice(0.0, -1.0, 0.0), now);
        store
            .observe(14, Some(&voice(0.0, 0.0, 1.0)), now, Some(OTHER_OWNER))
            .unwrap();

        assert_eq!(store.owned_profiles(OWNER), [first.clone(), third.clone()]);
        assert_eq!(store.owned_profiles(OTHER_OWNER), [second.clone()]);
        store.forget_owner(OWNER).unwrap();
        assert!(store.owned_profiles(OWNER).is_empty());
        assert_eq!(store.pending.len(), 1);
        assert_eq!(store.pending[0].owner, OTHER_OWNER);
        assert_eq!(store.owner_for(&first), None);
        assert_eq!(store.owner_for(&third), None);
        assert_eq!(store.owner_for(&second), Some(OTHER_OWNER));
        assert_eq!(store.identify(&voice(0.0, 1.0, 0.0)), Some(second.clone()));

        let reopened = SpeakerProfiles::open(&path).unwrap();
        assert!(reopened.owned_profiles(OWNER).is_empty());
        assert_eq!(reopened.owned_profiles(OTHER_OWNER), [second]);
    }

    #[test]
    fn failed_owner_forget_disables_profile_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let id = promote(&mut store, 1, 1.0, 0.0, now);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(store.forget_owner(OWNER).is_err());
        assert_eq!(store.owner_for(&id), None);
        assert_eq!(store.identify(&voice(1.0, 0.0, 0.0)), None);
        assert!(
            store
                .observe(5, Some(&voice(1.0, 0.0, 0.0)), now, None)
                .is_err()
        );
    }

    #[test]
    fn consented_seed_then_two_ordinary_requests_promote_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let id = promote(&mut store, 1, 1.0, 0.0, now);
        assert_eq!(SpeakerProfileId::parse(id.as_str()), Some(id.clone()));
        assert_eq!(store.owner_for(&id), Some(OWNER));
        assert_eq!(observe(&mut store, 5, None, now), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }

        let mut reopened = SpeakerProfiles::open(&path).unwrap();
        assert_eq!(reopened.owner_for(&id), Some(OWNER));
        assert_eq!(
            observe(&mut reopened, 1, Some(&voice(1.0, 0.0, 0.05)), now),
            Some(id)
        );
    }

    #[test]
    fn ambiguous_matches_leave_profile_file_and_quarantine_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let first = promote(&mut store, 1, 1.0, 0.0, now);
        let second = promote(&mut store, 5, 0.48, 0.88, now);
        let before = fs::read(&path).unwrap();
        for request in 9..20 {
            let ambiguous = voice(0.86, 0.51, 0.001 * request as f32);
            assert_eq!(store.identify(&ambiguous), None);
            assert_eq!(observe(&mut store, request, Some(&ambiguous), now), None);
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(store.pending.is_empty());
        assert_eq!(
            observe(&mut store, 20, Some(&voice(1.0, 0.0, 0.0)), now),
            Some(first)
        );
        assert_eq!(
            observe(&mut store, 21, Some(&voice(0.48, 0.88, 0.0)), now),
            Some(second)
        );
    }

    #[test]
    fn same_request_repeated_embedding_and_expired_candidates_cannot_promote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let sample = voice(1.0, 0.0, 0.0);
        assert_eq!(seed(&mut store, 2, &sample, now), None);
        assert_eq!(
            observe(&mut store, 2, Some(&voice(1.0, 0.0, 0.01)), now),
            None
        );
        assert_eq!(
            observe(&mut store, 1, Some(&voice(1.0, 0.0, 0.02)), now),
            None
        );
        assert_eq!(observe(&mut store, 3, Some(&sample), now), None);
        assert_eq!(
            observe(&mut store, 4, Some(&voice(1.0, 0.0, 0.03)), now),
            None
        );
        assert_eq!(
            observe(
                &mut store,
                5,
                Some(&voice(1.0, 0.0, 0.04)),
                now + QUARANTINE_TTL
            ),
            None
        );
        assert!(store.pending.is_empty());
        assert!(!path.exists());
        assert_eq!(seed(&mut store, 6, &sample, now + QUARANTINE_TTL), None);
        assert_eq!(store.pending.len(), 1);
        assert_eq!(store.pending[0].samples.len(), 1);
    }

    #[test]
    fn owner_validation_and_corroboration_preserve_the_original_consent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let sample = voice(1.0, 0.0, 0.0);
        for owner in ["invalid", &OWNER.to_uppercase()] {
            assert!(matches!(
                store.observe(1, Some(&sample), now, Some(owner)),
                Err(SpeakerProfileError::InvalidSeedOwner)
            ));
        }
        assert_eq!(seed(&mut store, 1, &sample, now), None);
        assert_eq!(
            store
                .observe(2, Some(&voice(1.0, 0.0, 0.02)), now, Some(OTHER_OWNER))
                .unwrap(),
            None
        );
        assert_eq!(
            observe(&mut store, 3, Some(&voice(1.0, 0.0, -0.02)), now),
            None
        );
        let id = store.identify(&sample).unwrap();
        assert_eq!(store.owner_for(&id), Some(OWNER));

        let mut disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        disk["version"] = serde_json::json!(1);
        disk["profiles"][0].as_object_mut().unwrap().remove("owner");
        crate::backup::write_file_atomic_durable(&path, &serde_json::to_vec(&disk).unwrap(), 0o600)
            .unwrap();
        assert!(matches!(
            SpeakerProfiles::open(&path),
            Err(SpeakerProfileError::InvalidState)
        ));
    }

    #[test]
    fn one_hundred_ordinary_guest_requests_cannot_seed_or_promote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        for id in 1..=100 {
            let guest = voice(1.0, 0.0, 0.0001 * id as f32);
            assert_eq!(observe(&mut store, id, Some(&guest), now), None);
            assert_eq!(store.identify(&guest), None);
            assert!(store.pending.is_empty());
        }
        assert!(!path.exists());
    }

    #[test]
    fn candidate_near_ties_and_uncertain_samples_do_not_train() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        for (request, sample) in [
            voice(1.0, 0.0, 0.0),
            voice(0.48, 0.88, 0.0),
            voice(0.86, 0.51, 0.01),
            voice(0.86, 0.51, 0.02),
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(seed(&mut store, request as u64, sample, now), None);
        }
        assert_eq!(store.pending.len(), 2);
        assert!(
            store
                .pending
                .iter()
                .all(|candidate| candidate.samples.len() == 1)
        );
        assert!(!path.exists());
    }

    #[test]
    fn bounded_quarantine_and_profile_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let sample = |index: usize, variation: f32| {
            let mut values = vec![0.0; EMBEDDING_DIMENSIONS];
            values[index] = 1.0;
            values[EMBEDDING_DIMENSIONS - 1] = variation;
            SpeakerEmbedding::new(&values).unwrap()
        };
        for index in 0..MAX_PENDING + 1 {
            assert_eq!(
                seed(&mut store, index as u64, &sample(index, 0.0), now),
                None
            );
        }
        assert_eq!(store.pending.len(), MAX_PENDING);
        let mut request = (MAX_PENDING + 1) as u64;
        for index in 0..MAX_PENDING {
            for variation in [0.01, -0.01] {
                assert_eq!(
                    observe(&mut store, request, Some(&sample(index, variation)), now),
                    None
                );
                request += 1;
            }
        }
        assert_eq!(store.profiles.len(), MAX_PROFILES);
        assert_eq!(
            seed(&mut store, request, &sample(MAX_PENDING, 0.0), now),
            None
        );
        assert!(store.pending.is_empty());
        assert_eq!(
            SpeakerProfiles::open(&path).unwrap().profiles.len(),
            MAX_PROFILES
        );
    }

    #[test]
    fn promotion_write_error_disables_even_established_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        promote(&mut store, 1, 1.0, 0.0, now);
        let moved_path = dir.path().join("displaced.json");
        fs::rename(&path, &moved_path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(seed(&mut store, 5, &voice(0.0, 1.0, 0.01), now), None);
        assert_eq!(
            observe(&mut store, 6, Some(&voice(0.0, 1.0, 0.02)), now),
            None
        );
        assert!(
            store
                .observe(7, Some(&voice(0.0, 1.0, -0.02)), now, None)
                .is_err()
        );
        assert!(
            store
                .observe(8, Some(&voice(1.0, 0.0, 0.0)), now, None)
                .is_err()
        );
    }

    #[test]
    fn read_only_identify_requires_an_established_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = SpeakerProfiles::open(&path).unwrap();
        let now = Instant::now();
        let sample = voice(1.0, 0.0, 0.0);

        assert_eq!(seed(&mut store, 1, &sample, now), None);
        assert_eq!(store.identify(&sample), None);
        assert_eq!(store.pending[0].samples.len(), 1);
        assert_eq!(
            observe(&mut store, 2, Some(&voice(1.0, 0.0, 0.02)), now),
            None
        );
        assert_eq!(store.identify(&sample), None);
        assert_eq!(
            observe(&mut store, 3, Some(&voice(1.0, 0.0, -0.02)), now),
            None
        );
        assert!(store.identify(&sample).is_some());
        assert_eq!(store.identify(&voice(0.0, 1.0, 0.0)), None);
    }

    #[test]
    fn invalid_embedding_and_corrupt_store_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        assert!(SpeakerEmbedding::new(&[]).is_none());
        assert!(SpeakerEmbedding::new(&[0.0; EMBEDDING_DIMENSIONS]).is_none());
        assert!(SpeakerEmbedding::new(&[f32::NAN; EMBEDDING_DIMENSIONS]).is_none());
        for bytes in [
            b"bad json".as_slice(),
            br#"{"version":2,"model":"wrong","profiles":[]}"#,
        ] {
            crate::backup::write_file_atomic_durable(&path, bytes, 0o600).unwrap();
            assert!(SpeakerProfiles::open(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_rejects_symlinks_hardlinks_and_non_0600_modes() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let now = Instant::now();
        {
            let mut store = SpeakerProfiles::open(&path).unwrap();
            promote(&mut store, 1, 1.0, 0.0, now);
        }
        assert!(SpeakerProfiles::open(&path).is_ok());

        // Reject hardlink (nlink == 2).
        let hard_link = dir.path().join("profiles-hardlink.json");
        fs::hard_link(&path, &hard_link).unwrap();
        assert!(SpeakerProfiles::open(&path).is_err());
        fs::remove_file(&hard_link).unwrap();
        assert!(SpeakerProfiles::open(&path).is_ok());

        // Reject symlink.
        let link = dir.path().join("profiles-symlink.json");
        symlink(&path, &link).unwrap();
        assert!(SpeakerProfiles::open(&link).is_err());
        fs::remove_file(&link).unwrap();

        // Reject non-0600 mode (0644).
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(SpeakerProfiles::open(&path).is_err());
    }
}
