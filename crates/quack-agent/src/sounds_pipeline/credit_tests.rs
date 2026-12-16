// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Synthetic provider responses and an inert Opus container exercise dispatch,
//! terminal publication, and reuse of an installed, attributed photograph.

use super::*;
use crate::cloud_media::ChainedVisualProvider;
use crate::jobs::JobEvent;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::tempdir;

#[derive(Default)]
struct Depleted(AtomicUsize);

#[async_trait]
impl VisualProvider for Depleted {
    async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(SoundCreateFailure::VisualCreditsDepleted.code().into())
    }
}

#[derive(Default)]
struct Recording {
    calls: AtomicUsize,
    fault: Option<&'static str>,
}

#[async_trait]
impl AudioProvider for Recording {
    async fn fetch_audio(&self, _: &str, _: Option<&str>) -> Result<AudioAsset, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let bytes = match self.fault {
            Some("invalid") => vec![0],
            Some("fixture") | None => encode_minimal_ogg_opus_fixture(48_000, 1, 256),
            Some(err) => return Err(err.into()),
        };
        Ok(AudioAsset {
            bytes,
            generated: false,
            provenance: if self.fault == Some("fixture") {
                "fixture-audio"
            } else {
                "curated:second"
            }
            .into(),
        })
    }
}

fn pipeline(root: &Path, visual: Arc<Depleted>, audio: Arc<Recording>) -> Arc<SoundsPipeline> {
    let chain = ChainedVisualProvider::new(vec![("gemini-image".into(), visual)]);
    Arc::new(
        SoundsPipeline::new(
            root.join("packs"),
            Some(root.join("archive")),
            PackBudget::default(),
            Arc::new(chain),
            audio,
            Arc::new(SoundsCatalog::empty()),
            Arc::new(PackIndex::open_in_memory().unwrap()),
            Arc::new(SessionManager::default()),
            Arc::new(JobRegistry::new()),
        )
        .unwrap(),
    )
}

fn seed_pack(pipeline: &SoundsPipeline, source: &str) -> PathBuf {
    let pack = pipeline.installed_dir().join("owl");
    std::fs::create_dir_all(pack.join("photos")).unwrap();
    let image = encode_solid_jpeg(1280, 800, [19, 30, 40], 82).unwrap();
    std::fs::write(pack.join("photos/one.jpg"), &image).unwrap();
    std::fs::write(
        pack.join("first.ogg"),
        encode_minimal_ogg_opus_fixture(48_000, 1, 128),
    )
    .unwrap();
    let raw = format!(
        r#"schema_version = 2
canonical_id = "owl"
pinned = true
[titles]
en = "Owl"
[[photos]]
file = "photos/one.jpg"
source = "{source}"
sha256 = "{}"
license = "CC0"
author = "test attribution"
[[takes]]
id = "first"
file = "first.ogg"
source = "curated:first"
"#,
        sha256_hex(&image)
    );
    std::fs::write(pack.join("pack.toml"), raw).unwrap();
    pipeline
        .catalog
        .register_pack(SoundPackEntry::from_pack_dir(&pack).unwrap());
    pack
}

#[tokio::test]
async fn visual_credits_five_accepted_jobs_publish_five_safe_failures_once_each() {
    let tmp = tempdir().unwrap();
    let visual = Arc::new(Depleted::default());
    let audio = Arc::new(Recording::default());
    let p = pipeline(tmp.path(), visual.clone(), audio.clone());
    let mut rx = p.job_registry.subscribe();
    for n in 0..5 {
        let subject = format!("private marker {n}");
        let (queued, coalesced) = p.enqueue_create(&subject, None, false).unwrap();
        assert!(matches!(queued.state, CreateJobState::Pending) && !coalesced);
        let done = p.create_and_wait(&subject, None, false).await.unwrap();
        assert_eq!(done.job_id, queued.job_id);
        assert!(matches!(done.state, CreateJobState::Failed));
        assert_eq!(
            done.failure_code,
            Some(SoundCreateFailure::VisualCreditsDepleted)
        );
        assert_eq!(done.error.as_deref(), Some("visual credits depleted"));
        assert!(done.pack_id.is_none() && done.ready_decision.is_none() && !done.reused_visual);
        let mut registered = 0;
        let mut failed = 0;
        while let Ok(event) = rx.try_recv() {
            assert_eq!(event.record().job_id, queued.job_id);
            match event {
                JobEvent::Registered(_) => registered += 1,
                JobEvent::Failed(job) => {
                    failed += 1;
                    assert_eq!(job.error.as_deref(), Some("visual_credits_depleted"));
                    assert_eq!(
                        SoundCreateFailure::from_job_error(&job.error.unwrap()),
                        done.failure_code
                    );
                    assert!(job.result_ref.is_none());
                }
                JobEvent::StageUpdated(_) => {}
                _ => panic!("unexpected terminal event"),
            }
        }
        assert_eq!((registered, failed), (1, 1));
    }
    assert_eq!(visual.0.load(Ordering::SeqCst), 1);
    assert_eq!(audio.calls.load(Ordering::SeqCst), 1, "no paid work during a known outage");
    let stats = p.creation_stats();
    assert_eq!((stats.installed, stats.failed, stats.pending), (0, 5, 0));
    assert!(stats.visual_credits_paused);
    assert_eq!(stats.failures["visual_credits_depleted"], 5);
    assert!(!serde_json::to_string(&stats).unwrap().contains("private marker"));
    assert!(p.pop_ready_event().is_none() && p.catalog.list_packs().is_empty());
    assert_eq!(std::fs::read_dir(p.staging_dir()).unwrap().count(), 0);
}

#[tokio::test]
async fn visual_credits_reuse_only_the_installed_image_and_preserve_the_recording() {
    let tmp = tempdir().unwrap();
    let p = pipeline(tmp.path(), Arc::default(), Arc::default());
    let pack = seed_pack(&p, "curated");
    let before = std::fs::read(pack.join("photos/one.jpg")).unwrap();
    let mut rx = p.job_registry.subscribe();
    let done = p.create_and_wait("owl", None, false).await.unwrap();
    assert!(matches!(done.state, CreateJobState::Installed), "{done:?}");
    assert!(done.reused_visual && done.failure_code.is_none() && done.error.is_none());
    let stats = p.creation_stats();
    assert_eq!((stats.installed, stats.reused_visual, stats.failed), (1, 1, 0));
    let mut ready = 0;
    while let Ok(event) = rx.try_recv() {
        if let JobEvent::Ready(job) = event {
            assert_eq!(job.result_ref.as_deref(), Some("owl"));
            assert!(job.error.is_none());
            ready += 1;
        }
    }
    assert_eq!(ready, 1);
    assert!(p.pop_ready_event().unwrap().is_new_take);
    let entry = p.catalog.get_pack("owl").unwrap();
    assert!(entry.pinned);
    assert_eq!((entry.images.len(), entry.takes.len()), (1, 2));
    assert_eq!(
        entry.takes[1].image_id.as_deref(),
        Some(entry.images[0].id.as_str())
    );
    assert_eq!(entry.takes[1].provenance.as_deref(), Some("curated:second"));
    assert_eq!(std::fs::read(&entry.images[0].path).unwrap(), before);
    for (take, size) in entry.takes.iter().zip([128, 256]) {
        assert_eq!(
            std::fs::read(&take.path).unwrap(),
            encode_minimal_ogg_opus_fixture(48_000, 1, size)
        );
    }
    let text = std::fs::read_to_string(pack.join("pack.toml")).unwrap();
    assert!(text.contains("test attribution") && text.contains("CC0"));
    let local = verify_staged_pack(&pack).unwrap();
    let archived = verify_staged_pack(&tmp.path().join("archive/owl")).unwrap();
    assert_eq!(local.visual_sha256, archived.visual_sha256);
    let index = p.pack_index.get("owl").unwrap().unwrap();
    assert_eq!(
        index.sha256,
        bundle_sha256(&archived.visual_sha256, &archived.audio_sha256)
    );
    assert_eq!(index.size_bytes, dir_size_bytes(&pack));
}

#[tokio::test]
async fn visual_credits_refuse_wrong_untrusted_or_damaged_artwork() {
    let tmp = tempdir().unwrap();
    let p = pipeline(tmp.path(), Arc::default(), Arc::default());
    let pack = seed_pack(&p, "personal");
    for qualifier in [None, Some("in a cave")] {
        let done = p.create_and_wait("owl", qualifier, false).await.unwrap();
        assert_eq!(
            done.failure_code,
            Some(if qualifier.is_some() {
                SoundCreateFailure::VisualCreditsDepleted
            } else {
                SoundCreateFailure::VisualRejected
            })
        );
    }
    seed_pack(&p, "curated");
    std::fs::write(pack.join("photos/one.jpg"), b"different").unwrap();
    let done = p.create_and_wait("owl", None, false).await.unwrap();
    assert_eq!(
        done.failure_code,
        Some(SoundCreateFailure::ChecksumMismatch)
    );
    assert!(!pack.join("take-2.ogg").exists());
    assert!(p.pop_ready_event().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn visual_credits_rejected_artwork_never_restarts_a_paid_recording_during_cooldown() {
    let tmp = tempdir().unwrap();
    let paid = Arc::new(Recording::default());
    let p = pipeline(tmp.path(), Arc::default(), paid.clone());
    let pack = seed_pack(&p, "curated");
    let path = pack.join("pack.toml");
    let mut source = std::fs::read_to_string(&path).unwrap();
    source = source.replace("source = \"curated\"", "");
    std::fs::write(&path, source).unwrap();
    for _ in 0..4 {
        let done = p.create_and_wait("owl", None, false).await.unwrap();
        assert_eq!(done.failure_code, Some(SoundCreateFailure::VisualRejected));
        assert!(p.creation_stats().visual_credits_paused);
    }
    assert_eq!(paid.calls.load(Ordering::SeqCst), 1);
    assert!(p.pop_ready_event().is_none());
}

#[tokio::test]
async fn visual_credits_refuse_a_swapped_photo_even_if_bytes_match() {
    let tmp = tempdir().unwrap();
    let p = pipeline(tmp.path(), Arc::default(), Arc::default());
    let pack = seed_pack(&p, "curated");
    let photo = pack.join("photos/one.jpg");
    let replacement = tmp.path().join("copy.jpg");
    std::fs::rename(&photo, &replacement).unwrap();
    std::os::unix::fs::symlink(replacement, photo).unwrap();
    let done = p.create_and_wait("owl", None, false).await.unwrap();
    assert_eq!(done.failure_code, Some(SoundCreateFailure::VisualRejected));
    assert!(p.pop_ready_event().is_none());
}

#[test]
fn visual_credits_registry_codes_round_trip_without_provider_prose() {
    use SoundCreateFailure::*;
    for reason in [
        VisualCreditsDepleted,
        VisualUnavailable,
        VisualRejected,
        PolicyBlocked,
        AudioUnavailable,
        AudioNotFound,
        AudioDecodeFailed,
        AudioAndVisualUnavailable,
        TimedOut,
        RateLimited,
        NetworkError,
        ChecksumMismatch,
        StorageLimit,
        InstallFailed,
        Cancelled,
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), reason.code());
        assert_eq!(
            SoundCreateFailure::from_job_error(reason.code()),
            Some(reason)
        );
    }
    assert_eq!(SoundCreateFailure::from_job_error("HTTP 402 body"), None);
    assert_eq!(
        SoundCreateFailure::audio("MP3 decode error: marker"),
        AudioDecodeFailed
    );
}

#[tokio::test]
async fn visual_credits_cannot_mask_audio_failure_or_cancellation() {
    for (fault, expected) in [
        ("invalid", Some(SoundCreateFailure::AudioDecodeFailed)),
        ("fixture", Some(SoundCreateFailure::AudioUnavailable)),
        (
            "private provider detail",
            Some(SoundCreateFailure::AudioAndVisualUnavailable),
        ),
        ("cancelled", None),
    ] {
        let tmp = tempdir().unwrap();
        let audio = Arc::new(Recording {
            fault: Some(fault),
            ..Default::default()
        });
        let p = pipeline(tmp.path(), Arc::default(), audio);
        let pack = seed_pack(&p, "curated");
        let done = p.create_and_wait("owl", None, false).await.unwrap();
        let registry = p.job_registry.get(&done.job_id).unwrap();
        assert_eq!(done.failure_code, expected);
        let (state, code) = match expected {
            None => (JobStatus::Cancelled, "cancelled"),
            Some(reason) => (JobStatus::Failed, reason.code()),
        };
        assert_eq!(registry.status, state);
        assert_eq!(registry.error.as_deref(), Some(code));
        assert!(!done.error.unwrap().contains("private"));
        assert!(!pack.join("take-2.ogg").exists());
        assert!(p.pop_ready_event().is_none());
    }
}
