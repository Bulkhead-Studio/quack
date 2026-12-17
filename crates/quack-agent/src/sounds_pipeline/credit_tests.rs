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
    image_pipeline(root, Arc::new(chain), audio)
}

fn image_pipeline(
    root: &Path,
    visual: Arc<dyn VisualProvider>,
    audio: Arc<Recording>,
) -> Arc<SoundsPipeline> {
    Arc::new(
        SoundsPipeline::new(
            root.join("packs"),
            Some(root.join("archive")),
            PackBudget::default(),
            visual,
            audio,
            Arc::new(SoundsCatalog::empty()),
            Arc::new(PackIndex::open_in_memory().unwrap()),
            Arc::new(SessionManager::default()),
            Arc::new(JobRegistry::new()),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn audio_source_first_marmot_take_is_the_field_recording_even_with_a_generator() {
    let tmp = tempdir().unwrap();
    let audio = Arc::new(Recording::default());
    let p = image_pipeline(
        tmp.path(),
        Arc::new(FixtureVisualProvider::default()),
        audio.clone(),
    );
    let done = p.create_and_wait("marmot", None, false).await.unwrap();
    assert!(
        matches!(done.state, CreateJobState::Installed),
        "{:?}",
        done.failure_code
    );
    assert_eq!(audio.calls.load(Ordering::SeqCst), 0);
    let dir = p.installed_dir().join(done.pack_id.unwrap());
    let entry = SoundPackEntry::from_pack_dir(&dir).unwrap();
    let take = &entry.takes[0];
    assert_eq!(
        std::fs::read(&take.path).unwrap(),
        crate::sound_source::MARMOT
    );
    assert!(!take.generated);
    assert!(
        take.provenance
            .as_deref()
            .unwrap()
            .contains("Adult_marmot_whistling")
    );
    // A specific variation must not just loop the curated recording.
    let another = p
        .create_and_wait_with_metadata(
            "marmot",
            None,
            false,
            CreatePackMetadata {
                add_take: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(another.state, CreateJobState::Installed),
        "{:?}",
        another.failure_code
    );
    assert_eq!(audio.calls.load(Ordering::SeqCst), 1);
    let pack = SoundPackEntry::from_pack_dir(&dir).unwrap();
    assert_eq!(pack.takes.len(), 2);
    assert_ne!(
        std::fs::read(&pack.takes[1].path).unwrap(),
        crate::sound_source::MARMOT
    );

    let loose = dir.join("Nl-grijze_marmot.wav");
    std::fs::copy(&take.path, &loose).unwrap();
    assert!(verify_staged_pack(&dir).unwrap_err().contains("rejected"));
    std::fs::remove_file(loose).unwrap();
    // An archive cannot smuggle a dictionary recording behind a valid first take.
    let file = dir.join("pack.toml");
    let mut doc = std::fs::read_to_string(&file)
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    doc["takes"].as_array_mut().unwrap()[1]
        .as_table_mut()
        .unwrap()
        .insert(
            "source_url".into(),
            "https://example.org/File:Nl-grijze_marmot.ogg".into(),
        );
    std::fs::write(file, toml::to_string(&doc).unwrap()).unwrap();
    assert!(verify_staged_pack(&dir).unwrap_err().contains("rejected"));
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
    assert_eq!(
        audio.calls.load(Ordering::SeqCst),
        0,
        "no recording without approved artwork"
    );
    let stats = p.creation_stats();
    assert_eq!((stats.installed, stats.failed, stats.pending), (0, 5, 0));
    assert!(stats.visual_credits_paused);
    assert_eq!(stats.failures["visual_credits_depleted"], 5);
    assert!(
        !serde_json::to_string(&stats)
            .unwrap()
            .contains("private marker")
    );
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
    assert_eq!(
        (stats.installed, stats.reused_visual, stats.failed),
        (1, 1, 0)
    );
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
    assert_eq!(paid.calls.load(Ordering::SeqCst), 0);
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
        VisualQuotaExceeded,
        VisualUnconfigured,
        VisualBusy,
        VisualUnavailable,
        VisualRejected,
        PolicyBlocked,
        AudioUnavailable,
        AudioNotFound,
        AudioDecodeFailed,
        AudioSpeechDetected,
        AudioReviewUnavailable,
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
            Some(SoundCreateFailure::AudioUnavailable),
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

struct ImageSource {
    data: &'static str,
    calls: AtomicUsize,
}

impl ImageSource {
    fn new(data: &'static str) -> Arc<Self> {
        Arc::new(Self {
            data,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl VisualProvider for ImageSource {
    async fn fetch_visual(&self, prompt: &str, _: Option<&str>) -> Result<VisualAsset, String> {
        assert_eq!(prompt, "watercolor owl");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(VisualAsset {
            bytes: match self.data {
                "invalid" => vec![0],
                "large" => vec![0; crate::cloud_media::MAX_VISUAL_BODY_BYTES + 1],
                _ => encode_solid_jpeg(1280, 800, [41, 75, 111], 82)?,
            },
            extension: "jpg".into(),
            generated: self.data != "stock",
            provenance: match self.data {
                "stock" => "wikimedia-commons:photo",
                "untrusted" => "personal",
                "fixture" => "fixture-visual:owl",
                "wrong_service" => "gemini-image:example",
                "query" => "openai-images:model?private=value",
                _ => "openai-images:gpt-image-2.6-flare",
            }
            .into(),
        })
    }
}

struct Reviewer(AtomicUsize);

#[async_trait]
impl crate::cloud_media::VisualCritic for Reviewer {
    async fn inspect(
        &self,
        scene: &str,
        _: Option<&str>,
        image_bytes: &[u8],
    ) -> Result<crate::cloud_media::VisualCriticVerdict, String> {
        assert_eq!(scene, "watercolor owl");
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(validate_visual_bytes(image_bytes).unwrap(), (1280, 800));
        Ok(crate::cloud_media::VisualCriticVerdict {
            family_safe: true,
            subject_match: true,
            reason: "matches".into(),
        })
    }
}

#[tokio::test]
async fn generate_image_only_returns_approved_bounded_bytes_without_pack_or_recording() {
    for data in [
        "valid",
        "stock",
        "untrusted",
        "fixture",
        "wrong_service",
        "query",
        "invalid",
        "large",
    ] {
        let tmp = tempdir().unwrap();
        let source = ImageSource::new(data);
        let reviewer = Arc::new(Reviewer(AtomicUsize::new(0)));
        let audio = Arc::new(Recording::default());
        let chain = ChainedVisualProvider::new(vec![("openai-images".into(), source.clone())])
            .with_critic(Some(reviewer.clone()));
        let pipeline = image_pipeline(tmp.path(), Arc::new(chain), audio.clone());
        let result = pipeline
            .generate_image(
                "watercolor owl Alice owner@ha.example",
                &["Alice".into()],
                &|| false,
            )
            .await;
        if data == "valid" {
            let image = result.unwrap();
            assert_eq!(
                (image.width, image.height, image.mime_type),
                (1280, 800, "image/jpeg")
            );
            assert_eq!(image.provenance, "openai-images:gpt-image-2.6-flare");
            assert_eq!(validate_visual_bytes(&image.bytes).unwrap(), (1280, 800));
            assert_eq!(
                image::guess_format(&image.bytes).unwrap(),
                ImageFormat::Jpeg
            );
            assert!(image.bytes.len() <= crate::cloud_media::MAX_VISUAL_BODY_BYTES);
        } else {
            assert_eq!(
                result.unwrap_err(),
                SoundCreateFailure::VisualRejected,
                "{data}"
            );
        }
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reviewer.0.load(Ordering::SeqCst),
            usize::from(data == "valid")
        );
        assert_eq!(audio.calls.load(Ordering::SeqCst), 0);
        assert!(pipeline.jobs.lock().unwrap().is_empty());
        assert!(pipeline.catalog.list_packs().is_empty());
        assert!(pipeline.pop_ready_event().is_none());
        assert_eq!(
            std::fs::read_dir(pipeline.staging_dir()).unwrap().count(),
            0
        );
    }
}

#[tokio::test]
async fn generate_image_fails_closed_before_payment_on_policy_cancellation_or_missing_config() {
    let tmp = tempdir().unwrap();
    let source = ImageSource::new("valid");
    let audio = Arc::new(Recording::default());
    let chain = ChainedVisualProvider::new(vec![("openai-images".into(), source.clone())]);
    let pipeline = image_pipeline(tmp.path(), Arc::new(chain), audio.clone());
    for (prompt, cancel, expected) in [
        (
            "watercolor owl",
            false,
            SoundCreateFailure::VisualUnconfigured,
        ),
        (
            "explicit porn gore",
            false,
            SoundCreateFailure::PolicyBlocked,
        ),
        ("owner@ha.example", false, SoundCreateFailure::PolicyBlocked),
        ("watercolor owl", true, SoundCreateFailure::Cancelled),
    ] {
        assert_eq!(
            pipeline
                .generate_image(prompt, &[], &|| cancel)
                .await
                .unwrap_err(),
            expected
        );
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    let bare = image_pipeline(
        tmp.path(),
        Arc::new(FixtureVisualProvider::default()),
        audio.clone(),
    );
    assert_eq!(
        bare.generate_image("watercolor owl", &[], &|| false)
            .await
            .unwrap_err(),
        SoundCreateFailure::VisualUnconfigured,
    );
    assert_eq!(audio.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn visual_errors_reach_terminal_job_without_unrelated_audio() {
    use SoundCreateFailure::*;
    struct Report(SoundCreateFailure);
    #[async_trait]
    impl VisualProvider for Report {
        async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
            Err(self.0.code().into())
        }
    }
    for (reason, retryable) in [
        (VisualUnconfigured, false),
        (PolicyBlocked, false),
        (VisualRejected, false),
        (VisualQuotaExceeded, false),
        (VisualCreditsDepleted, false),
        (TimedOut, true),
        (RateLimited, true),
        (VisualBusy, true),
        (NetworkError, true),
    ] {
        let tmp = tempdir().unwrap();
        let audio = Arc::new(Recording::default());
        let p = image_pipeline(tmp.path(), Arc::new(Report(reason)), audio.clone());
        let done = p.create_and_wait("owl", None, false).await.unwrap();
        assert_eq!(done.failure_code, Some(reason));
        assert!(matches!(done.state, CreateJobState::Failed));
        assert_eq!(reason.is_retryable(), retryable);
        let job = p.job_registry.get(&done.job_id).unwrap();
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.error.as_deref(), Some(reason.code()));
        assert!(job.result_ref.is_none());
        assert!(p.pop_ready_event().is_none());
        assert_eq!(audio.calls.load(Ordering::SeqCst), 0);
    }
}
