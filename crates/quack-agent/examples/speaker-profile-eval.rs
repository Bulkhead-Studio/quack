// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Replay public LibriSpeech vectors emitted by tools/speaker/bench.py.
//! Usage: cargo run -p quack-agent --example speaker-profile-eval -- CLEAN_JSON MIXED_JSON

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use quack_agent::speaker_profiles::{SPEAKER_PROFILES_FILE, SpeakerEmbedding, SpeakerProfiles};
use serde::{Deserialize, Serialize};

type EvalResult<T> = Result<T, Box<dyn Error>>;

const SEED_REQUESTS: usize = 3;
const CLIPS: usize = 5;
const GROUP_LIMIT: usize = 8;
const MIXED_SCENARIOS: [&str; 3] = ["equal_level", "quieter_second_speaker", "speaker_switch"];

#[derive(Deserialize)]
struct Reader {
    speaker: String,
    clips: [Clip; CLIPS],
}

#[derive(Deserialize)]
struct Clip {
    embedding: Option<Vec<f32>>,
}

#[derive(Deserialize)]
struct Mixture {
    scenario: String,
    speakers: [String; 2],
    embedding: Option<Vec<f32>>,
}

// Read the frozen local profile file to attribute each persisted anchor to
// the labeled input that actually supplied it. Predictions never define truth.
#[derive(Deserialize)]
struct StoredProfiles {
    profiles: Vec<StoredProfile>,
}

#[derive(Deserialize)]
struct StoredProfile {
    id: String,
    samples: [Vec<f32>; SEED_REQUESTS],
}

#[derive(Default, Serialize)]
struct Counts {
    eligible_embeddings: usize,
    correct: usize,
    wrong: usize,
    unknown: usize,
}

impl Counts {
    fn record(
        &mut self,
        embedding: Option<&SpeakerEmbedding>,
        store: &SpeakerProfiles,
        expected: Option<&str>,
        owners: &BTreeMap<String, Option<&str>>,
    ) {
        self.eligible_embeddings += usize::from(embedding.is_some());
        let Some(id) = embedding.and_then(|sample| store.identify(sample)) else {
            self.unknown += 1;
            return;
        };
        if expected.is_some() && owners.get(id.as_str()).copied().flatten() == expected {
            self.correct += 1;
        } else {
            self.wrong += 1;
        }
    }
}

#[derive(Default, Serialize)]
struct Phase {
    readers: usize,
    eligible_seed_embeddings: usize,
    promoted_after_three: usize,
    enrollment_misses: usize,
    mixed_profiles: usize,
    member_probes: Counts,
    nonmember_probes: Counts,
    mixed_by_scenario: BTreeMap<String, Counts>,
}

impl Phase {
    fn passes(&self) -> bool {
        self.promoted_after_three > 0
            && self.mixed_profiles == 0
            && self.member_probes.correct > 0
            && self.member_probes.wrong == 0
            && self.nonmember_probes.eligible_embeddings > 0
            && self.nonmember_probes.wrong == 0
            && MIXED_SCENARIOS
                .iter()
                .all(|scenario| self.mixed_by_scenario.contains_key(*scenario))
            && self
                .mixed_by_scenario
                .values()
                .all(|counts| counts.unknown > 0 && counts.wrong == 0)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> EvalResult<bool> {
    let [clean, mixed]: [PathBuf; 2] = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: speaker-profile-eval CLEAN_JSON MIXED_JSON")?;
    let mut readers: Vec<Reader> = serde_json::from_slice(&fs::read(clean)?)?;
    readers.sort_by(|left, right| left.speaker.cmp(&right.speaker));
    let mixtures: Vec<Mixture> = serde_json::from_slice(&fs::read(mixed)?)?;
    let labels: BTreeSet<_> = readers
        .iter()
        .map(|reader| reader.speaker.as_str())
        .collect();
    if labels.len() != readers.len()
        || mixtures.iter().any(|mixture| {
            mixture.speakers[0] == mixture.speakers[1]
                || mixture
                    .speakers
                    .iter()
                    .any(|speaker| !labels.contains(speaker.as_str()))
        })
    {
        return Err("invalid or duplicate corpus speaker labels".into());
    }

    let scratch = tempfile::tempdir()?;
    let development = evaluate(&readers, &mixtures, scratch.path(), 0)?;
    let holdout = evaluate(&readers, &mixtures, scratch.path(), 1)?;
    let passed = development.passes() && holdout.passes();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "status": if passed { "pass" } else { "fail" },
            "model": quack_agent::speaker_profiles::SPEAKER_EMBEDDING_MODEL,
            "development": development,
            "holdout": holdout,
        }))?
    );
    Ok(passed)
}

fn evaluate(
    readers: &[Reader],
    mixtures: &[Mixture],
    scratch: &Path,
    split: usize,
) -> EvalResult<Phase> {
    let cohort: Vec<_> = readers.iter().skip(split).step_by(2).collect();
    let mut phase = Phase {
        readers: cohort.len(),
        ..Phase::default()
    };
    for (index, group) in cohort.chunks(GROUP_LIMIT).enumerate() {
        let dir = scratch.join(format!("{split}-{index}"));
        let path = dir.join(SPEAKER_PROFILES_FILE);
        let mut store = SpeakerProfiles::open(&path)?;
        let mut id = 0;
        let now = Instant::now();
        for clip in 0..SEED_REQUESTS {
            for reader in group {
                id += 1;
                let embedding = decode(&reader.clips[clip].embedding)?;
                // Each reader consents on their first request. A rejected seed
                // is an enrollment miss, so later requests cannot recreate it.
                let seed_owner = (clip == 0).then(|| format!("{id:064x}"));
                phase.eligible_seed_embeddings +=
                    usize::from(seed_owner.is_some() && embedding.is_some());
                store.observe(id, embedding.as_ref(), now, seed_owner.as_deref())?;
            }
        }
        let owners = enrolled_owners(&path, group)?;
        phase.promoted_after_three += owners.values().filter(|owner| owner.is_some()).count();
        phase.mixed_profiles += owners.values().filter(|owner| owner.is_none()).count();

        for reader in readers {
            let is_member = group.iter().any(|member| member.speaker == reader.speaker);
            let (counts, expect) = if is_member {
                (&mut phase.member_probes, Some(reader.speaker.as_str()))
            } else {
                (&mut phase.nonmember_probes, None)
            };
            for clip in &reader.clips[SEED_REQUESTS..] {
                let embedding = decode(&clip.embedding)?;
                counts.record(embedding.as_ref(), &store, expect, &owners);
            }
        }
        for mixture in mixtures {
            let embedding = decode(&mixture.embedding)?;
            phase
                .mixed_by_scenario
                .entry(mixture.scenario.clone())
                .or_default()
                .record(embedding.as_ref(), &store, None, &owners);
        }
    }
    phase.enrollment_misses = phase.readers - phase.promoted_after_three;
    Ok(phase)
}

fn decode(raw: &Option<Vec<f32>>) -> EvalResult<Option<SpeakerEmbedding>> {
    raw.as_deref()
        .map(|values| {
            SpeakerEmbedding::new(values).ok_or_else(|| "invalid corpus embedding".into())
        })
        .transpose()
}

fn enrolled_owners<'a>(
    path: &Path,
    group: &[&'a Reader],
) -> EvalResult<BTreeMap<String, Option<&'a str>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    let stored: StoredProfiles = serde_json::from_slice(&bytes)?;
    let mut owners = BTreeMap::new();
    for profile in stored.profiles {
        let mut source_labels = BTreeSet::new();
        for anchor in &profile.samples {
            let mut matched_source = false;
            for reader in group {
                for sample in reader.clips[..SEED_REQUESTS]
                    .iter()
                    .filter_map(|clip| clip.embedding.as_ref())
                {
                    if close_to_anchor(anchor, sample) {
                        source_labels.insert(reader.speaker.as_str());
                        matched_source = true;
                    }
                }
            }
            if !matched_source {
                return Err("could not attribute a profile anchor to a labeled source clip".into());
            }
        }
        let owner = (source_labels.len() == 1).then(|| *source_labels.first().unwrap());
        owners.insert(profile.id, owner);
    }
    Ok(owners)
}

fn close_to_anchor(anchor: &[f32], source: &[f32]) -> bool {
    if anchor.len() != source.len() {
        return false;
    }
    let norm = source
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt();
    anchor
        .iter()
        .zip(source)
        .all(|(&left, &right)| (f64::from(left) - f64::from(right) / norm).abs() < 0.000_001)
}
