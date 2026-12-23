// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A generated picture is a transient screen, not a document or Sound Pack.
//! No prompt, image bytes or household context enter the job log or wire summary.
//! Decode before acknowledging success. A replaced surface can never take focus.

use super::*;
use crate::sounds_pipeline::SoundCreateFailure as Failure;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Clone)]
pub struct Picture(Arc<[u8]>);

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Picture(1280x800)")
    }
}

impl Picture {
    pub fn rgba(&self) -> &[u8] {
        &self.0
    }

    fn decode(bytes: Vec<u8>) -> Result<Self, Failure> {
        if bytes.len() > crate::cloud_media::MAX_VISUAL_BODY_BYTES {
            return Err(Failure::VisualRejected);
        }
        let jpeg = image::ImageFormat::Jpeg;
        let reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), jpeg);
        if reader.into_dimensions().ok() != Some((1280, 800)) {
            return Err(Failure::VisualRejected);
        }
        let image = image::load_from_memory_with_format(&bytes, jpeg)
            .map_err(|_| Failure::VisualRejected)?;
        Ok(Self(image.into_rgba8().into_raw().into()))
    }
}

const PHOTO_INLINE_WAIT: Duration = Duration::from_millis(1_500);

/// Mode of a transient Canvas picture request (`tier="photo"` vs `tier="image"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureMode {
    /// Real-world safe web photo lookup (`$0` Tier 1 -> critic-gated Tier 2 -> optional AI fallback).
    Photo,
    /// Imaginative/custom AI illustration (`pipeline.generate_image`).
    Drawing,
}

impl PictureMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Drawing => "drawing",
        }
    }
}

/// Zero-PII source tier of a decoded transient Canvas picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureSourceTier {
    Tier1Curated,
    Tier2GeneralWeb,
    AiGenerated,
}

impl PictureSourceTier {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Curated => "tier1_curated",
            Self::Tier2GeneralWeb => "tier2_general_web",
            Self::AiGenerated => "ai_generated",
        }
    }

    /// What the viewer is looking at, whatever was asked for.
    const fn kind(self) -> PictureMode {
        match self {
            Self::Tier1Curated | Self::Tier2GeneralWeb => PictureMode::Photo,
            Self::AiGenerated => PictureMode::Drawing,
        }
    }
}

pub(crate) struct RenderedPicture {
    pub bytes: Vec<u8>,
    pub source_tier: PictureSourceTier,
    pub critic_reviewed: bool,
}

impl std::fmt::Debug for RenderedPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedPicture")
            .field("byte_count", &self.bytes.len())
            .field("source_tier", &self.source_tier)
            .field("critic_reviewed", &self.critic_reviewed)
            .finish()
    }
}

#[async_trait]
pub(crate) trait PictureSource: Send + Sync {
    async fn render(
        &self,
        brief: &str,
        mode: PictureMode,
        cancel: &AtomicBool,
    ) -> Result<RenderedPicture, Failure>;
}

fn local<'a>(lang: &str, en: &'a str, he: &'a str, ru: &'a str) -> &'a str {
    match lang {
        "he" => he,
        "ru" => ru,
        _ => en,
    }
}

fn kind_title(lang: &str, kind: PictureMode) -> &'static str {
    match kind {
        PictureMode::Photo => local(lang, "Photo", "תמונה", "Фото"),
        PictureMode::Drawing => local(lang, "Drawing", "ציור", "Рисунок"),
    }
}

fn reason(lang: &str, mode: PictureMode, code: &str) -> &'static str {
    match code {
        "visual_credits_depleted" => local(
            lang,
            "The image service is out of credits.",
            "נגמרה המכסה ליצירת תמונות.",
            "У сервиса изображений закончились средства.",
        ),
        "visual_unconfigured" => local(
            lang,
            "Image generation needs to be set up.",
            "צריך להגדיר שירות ליצירת תמונות.",
            "Сначала настройте создание изображений.",
        ),
        "visual_rejected" | "policy_blocked" => local(
            lang,
            "I couldn't use that picture. Try another idea.",
            "לא ניתן להציג את התמונה. אפשר לנסות רעיון אחר.",
            "Эту картинку показать нельзя. Попробуем другую идею?",
        ),
        "visual_quota_exceeded" => local(
            lang,
            "The image service limit has been reached.",
            "השירות הגיע למגבלת יצירת התמונות.",
            "Достигнут лимит создания изображений.",
        ),
        "visual_busy" | "rate_limited" => local(
            lang,
            "The image service is busy. Try again later.",
            "שירות התמונות עמוס. כדאי לנסות שוב מאוחר יותר.",
            "Сервис занят. Попробуйте позже.",
        ),
        "timed_out" | "network_error" => local(
            lang,
            "The image service didn't respond in time.",
            "שירות התמונות לא ענה בזמן.",
            "Сервис не успел ответить.",
        ),
        _ if mode == PictureMode::Photo => local(
            lang,
            "I couldn't find a picture for that.",
            "לא מצאתי תמונה מתאימה.",
            "Не удалось найти картинку.",
        ),
        _ => local(
            lang,
            "I couldn't make the picture.",
            "לא הצלחתי ליצור את התמונה.",
            "Не получилось создать картинку.",
        ),
    }
}

impl CanvasService {
    /// Terminal status, not enqueue success. Only retained job counts and
    /// typed failure categories are safe for diagnostics.
    pub(crate) fn picture_stats(&self) -> Value {
        use crate::jobs::JobStatus;
        let mut counts = json!({"pending":0,"ready":0,"failed":0,"cancelled":0,"failures":{}});
        for job in self.jobs.list(None, Some("canvas.image")).jobs {
            let key = match job.status {
                JobStatus::Running | JobStatus::Queued => "pending",
                JobStatus::Ready => "ready",
                JobStatus::Cancelled => "cancelled",
                JobStatus::Failed => {
                    let code = job
                        .error
                        .as_deref()
                        .and_then(Failure::from_job_error)
                        .map_or("unknown", Failure::code);
                    let failures = &mut counts["failures"];
                    failures[code] = json!(failures[code].as_u64().unwrap_or(0) + 1);
                    "failed"
                }
            };
            counts[key] = json!(counts[key].as_u64().unwrap_or(0) + 1);
        }
        counts
    }

    pub(crate) fn set_picture_source(&self, source: Arc<dyn PictureSource>) {
        *self.picture_source.write().unwrap() = Some(source);
    }

    /// Enqueue once. A playback tap, a provider retry or a duplicate turn
    /// never creates another paid job while this picture is pending.
    pub async fn show_picture(
        self: &Arc<Self>,
        prompt: &str,
        lang: &str,
        wait: bool,
    ) -> Result<Value, String> {
        self.show_picture_with_mode(prompt, lang, PictureMode::Drawing, wait)
            .await
    }

    /// Enqueue a transient picture display in either real-world photo lookup mode
    /// (`PictureMode::Photo`) or AI illustration mode (`PictureMode::Drawing`).
    pub async fn show_picture_with_mode(
        self: &Arc<Self>,
        prompt: &str,
        lang: &str,
        mode: PictureMode,
        wait: bool,
    ) -> Result<Value, String> {
        self.ensure_not_sleep()?;
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.chars().count() > 1500 || check_family_safe(prompt).is_err()
        {
            return Err(Failure::PolicyBlocked.code().into());
        }
        let source = self
            .picture_source
            .read()
            .unwrap()
            .clone()
            .ok_or("visual_unconfigured")?;
        let lang = normalize_canvas_lang(lang).to_string();
        let label = local(&lang, "Picture", "תמונה", "Картинка");
        let subtitle = match mode {
            PictureMode::Photo => local(
                &lang,
                "Finding a photo…",
                "מחפש תמונה…",
                "Ищу фото…",
            ),
            PictureMode::Drawing => local(
                &lang,
                "Drawing your picture…",
                "מכין את התמונה…",
                "Рисую картинку…",
            ),
        };
        let stage_label = match mode {
            PictureMode::Photo => "Searching",
            PictureMode::Drawing => "Drawing",
        };
        let job = format!("picture-{}", uuid::Uuid::new_v4().simple());
        let started = Instant::now();
        let (sid, cancel) = {
            let mut state = self.inner.lock().unwrap();
            if state.snapshot.tier == "drawing"
                && let Some(existing) = state.generating.as_ref()
            {
                return Err(if self.jobs.is_cancelled(existing) {
                    "cancelled"
                } else {
                    "visual_busy"
                }
                .into());
            }
            self.check_job_concurrency_cap()?;
            let cancel = self
                .jobs
                .register(job.clone(), "canvas.image", label, stage_label, 0.1, 0);
            state.next_session_id += 1;
            let id = state.next_session_id;
            state.generating = Some(job.clone());
            state.last_activity = Some(started);
            state.memory_deck.clear();
            state.pending_bridge_commands.clear();
            state.last_brief.clear();
            state.narration_summary.clear();
            state.snapshot = CanvasSessionSnapshot {
                active: true,
                session_id: id,
                round_id: 1,
                tier: "drawing".into(),
                title: kind_title(&lang, mode).into(),
                subtitle: subtitle.into(),
                lang: lang.clone(),
                rtl: lang == "he",
                render_state: "loading".into(),
                ..Default::default()
            };
            (id, cancel)
        };
        log::info!(event="canvas_image_started",mode=mode.as_str(); "Requested a picture");
        let service = self.clone();
        let key = job.clone();
        let prompt = prompt.to_owned();
        let mut handle = tokio::spawn(async move {
            let current = || {
                let state = service.inner.lock().unwrap();
                state.generating.as_ref() == Some(&key) && state.snapshot.session_id == sid
            };
            let work = async {
                let rendered = source.render(&prompt, mode, &cancel).await?;
                let bytes = rendered.bytes;
                let picture = tokio::task::spawn_blocking(move || Picture::decode(bytes))
                    .await
                    .map_err(|_| Failure::VisualRejected)??;
                Ok::<_, Failure>((picture, rendered.source_tier, rendered.critic_reviewed))
            };
            // Stop work even if a provider is waiting inside an HTTP read.
            let result = tokio::select! {
                answer=tokio::time::timeout(Duration::from_secs(80),work) =>
                    answer.unwrap_or(Err(Failure::TimedOut)),
                _=async {
                    while !cancel.load(Ordering::Acquire) && current() && service.ensure_not_sleep().is_ok() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                } => Err(Failure::Cancelled),
            };
            let sleep = service.ensure_not_sleep().is_err();
            let mut state = service.inner.lock().unwrap();
            let owner = state.generating.as_ref() == Some(&key) && state.snapshot.session_id == sid;
            let elapsed = started.elapsed().as_millis() as u64;
            if !owner
                || sleep
                || matches!(&result, Err(Failure::Cancelled))
                || !service.jobs.try_begin_commit(&key)
            {
                if owner {
                    state.generating = None;
                    state.snapshot = CanvasSessionSnapshot::default();
                }
                drop(state);
                let _ = service.jobs.cancel(&key);
                log::info!(
                    event="canvas_image_terminal",
                    mode=mode.as_str(),
                    status="cancelled",
                    elapsed_ms=elapsed;
                    "Picture retired"
                );
                return Err("cancelled".to_owned());
            }
            state.generating = None;
            let frame = &mut state.snapshot;
            frame.round_id += 1;
            frame.subtitle.clear();
            match result {
                Ok((picture, source_tier, critic_reviewed)) => {
                    // INVARIANT: the title names what is shown. A photo request can end in a drawing.
                    let kind = source_tier.kind();
                    frame.title = kind_title(&lang, kind).into();
                    frame.picture = Some(picture);
                    frame.tier = "picture".into();
                    let critic = if critic_reviewed {
                        "approved"
                    } else {
                        "unconfigured_curated_only"
                    };
                    let mut output = json!({
                        "status":"ready",
                        "kind":kind.as_str(),
                        "session":frame.summary_json(),
                        "job_id":key,
                        "source_tier":source_tier.as_str(),
                    });
                    if mode == PictureMode::Photo && kind == PictureMode::Drawing {
                        output["hint"] =
                            json!("No real photo was found. Say that this is a drawing.");
                    }
                    service.jobs.mark_ready(&key, label);
                    log::info!(
                        event="canvas_image_terminal",
                        mode=mode.as_str(),
                        status="ready",
                        source_tier=source_tier.as_str(),
                        critic,
                        elapsed_ms=elapsed;
                        "Decoded a picture"
                    );
                    Ok(output)
                }
                Err(failure) => {
                    let code = failure.code();
                    frame.tier = "error".into();
                    frame.picture_failure = Some(failure);
                    frame.render_state = "failed".into();
                    frame.feedback = reason(&lang, mode, code).into();
                    service.jobs.mark_failed(&key, code);
                    log::warn!(
                        event="canvas_image_terminal",
                        mode=mode.as_str(),
                        status="failed",
                        reason=code,
                        elapsed_ms=elapsed;
                        "Picture unavailable"
                    );
                    Err(code.to_owned())
                }
            }
        });
        if wait {
            handle.await.map_err(|_| "visual_unavailable".to_owned())?
        } else if mode == PictureMode::Photo {
            match tokio::time::timeout(PHOTO_INLINE_WAIT, &mut handle).await {
                Ok(joined) => joined.map_err(|_| "visual_unavailable".to_owned())?,
                Err(_) => Ok(json!({
                    "status":"started",
                    "job_id":job,
                    "tier":"photo",
                    "hint":"Picture lookup started (may fall back to a drawing if no real photo is found). Do not claim a photo is ready."
                })),
            }
        } else {
            Ok(json!({"status":"started","job_id":job,"tier":"image",
                "hint":"Drawing started. Do not claim the picture is ready."}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fixture {
        called: AtomicUsize,
        result: Result<Vec<u8>, Failure>,
        hold: bool,
    }

    #[async_trait]
    impl PictureSource for Fixture {
        async fn render(
            &self,
            _: &str,
            mode: PictureMode,
            _: &AtomicBool,
        ) -> Result<RenderedPicture, Failure> {
            self.called.fetch_add(1, Ordering::SeqCst);
            if self.hold {
                std::future::pending::<()>().await;
            }
            let bytes = self.result.clone()?;
            Ok(RenderedPicture {
                bytes,
                source_tier: match mode {
                    PictureMode::Photo => PictureSourceTier::Tier1Curated,
                    PictureMode::Drawing => PictureSourceTier::AiGenerated,
                },
                critic_reviewed: true,
            })
        }
    }

    #[tokio::test]
    async fn a_picture_is_visible_only_after_decode_and_never_enters_storage_or_a_job_label() {
        let (_root, svc, sink) = super::super::tests::make_service();
        let valid =
            crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [17, 130, 205], 84).unwrap();
        for (lang, status, result) in [
            (
                "he",
                "visual_credits_depleted",
                Err(Failure::VisualCreditsDepleted),
            ),
            ("ru", "visual_rejected", Ok(vec![0; 12])),
            (
                "en",
                "visual_rejected",
                Ok(crate::sounds_pipeline::encode_solid_jpeg(49, 28, [24, 36, 180], 85).unwrap()),
            ),
            ("en", "ready", Ok(valid)),
        ] {
            svc.set_picture_source(Arc::new(Fixture {
                called: 0.into(),
                result,
                hold: false,
            }));
            let receipt = svc
                .show_picture("illustration-input-sentinel", lang, true)
                .await;
            let frame = svc.snapshot();
            assert!(frame.active && frame.html.is_empty() && frame.payload.is_none());
            assert_eq!(frame.picture.is_some(), status == "ready");
            assert_eq!(frame.lang, lang);
            assert!(frame.pending_sfx.is_empty());
            assert!(frame.commands.is_empty());
            assert!(sink.sfx.lock().unwrap().is_empty());
            let jobs = svc.jobs.list(None, None);
            assert!(
                jobs.jobs
                    .iter()
                    .all(|j| !j.status.is_active() && !j.label.contains("sentinel"))
            );
            let wire = serde_json::to_string(&frame).unwrap();
            assert!(!wire.contains("sentinel") && !wire.contains("pixels") && wire.len() < 2000);
            if status == "ready" {
                assert_eq!(receipt.unwrap()["status"], "ready");
                assert_eq!(frame.picture.as_ref().unwrap().rgba().len(), 1280 * 800 * 4);
                assert_eq!(frame.tier, "picture");
            } else {
                assert_eq!(receipt.unwrap_err(), status);
                assert_eq!(frame.tier, "error");
                assert!(jobs.jobs.iter().any(|j| j.error.as_deref() == Some(status)));
                let info = svc.telemetry().unwrap();
                assert!(info.picture);
                assert_eq!(info.picture_failure.unwrap().code(), status);
                assert!(!frame.feedback.is_empty());
            }
            assert!(svc.save_active_pack(None, None, None).is_err());
            svc.close();
            assert!(svc.snapshot().picture.is_none());
        }
        assert_eq!(
            svc.picture_stats(),
            json!({"pending":0,"ready":1,"cancelled":0,"failed":3,
            "failures":{"visual_rejected":2,"visual_credits_depleted":1}})
        );
        svc.jobs.register(
            "extra",
            "canvas.image",
            "sentinel",
            "Drawing",
            0.1,
            0,
        );
        svc.jobs.mark_failed("extra", "sentinel");
        assert_eq!(svc.picture_stats()["failures"]["unknown"], 1);
        assert!(!svc.picture_stats().to_string().contains("sentinel"));
    }

    #[tokio::test]
    async fn closing_or_replacing_a_pending_picture_cancels_once_and_never_reclaims_the_screen() {
        let (_root, svc, _) = super::super::tests::make_service();
        for close in [false, true] {
            let source = Arc::new(Fixture {
                called: 0.into(),
                result: Err(Failure::VisualRejected),
                hold: true,
            });
            svc.set_picture_source(source.clone());
            let accepted = svc
                .show_picture("a red umbrella", "en", false)
                .await
                .unwrap();
            assert_eq!(accepted["status"], "started");
            let id = accepted["job_id"].as_str().unwrap();
            assert_eq!(svc.snapshot().tier, "drawing");
            assert_eq!(
                svc.show_picture("a red umbrella", "en", false)
                    .await
                    .unwrap_err(),
                "visual_busy"
            );
            tokio::task::yield_now().await;
            assert_eq!(source.called.load(Ordering::Acquire), 1);
            if close {
                svc.close();
            } else {
                svc.open_builtin_or_pack(BUILTIN_DUCK_STORY_ID, "ru", None)
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while svc.jobs.get(id).is_some_and(|j| j.status.is_active()) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let frame = svc.snapshot();
            assert_eq!(frame.active, !close);
            if !close {
                assert_eq!(frame.pack_id.as_deref(), Some(BUILTIN_DUCK_STORY_ID));
            }
            assert!(frame.picture.is_none());
            assert!(svc.jobs.is_cancelled(id));
        }
    }

    struct FromTier(PictureSourceTier);

    #[async_trait]
    impl PictureSource for FromTier {
        async fn render(
            &self,
            _: &str,
            _: PictureMode,
            _: &AtomicBool,
        ) -> Result<RenderedPicture, Failure> {
            Ok(RenderedPicture {
                bytes: crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [17, 130, 205], 84)
                    .unwrap(),
                source_tier: self.0,
                critic_reviewed: true,
            })
        }
    }

    #[tokio::test]
    async fn title_and_receipt_name_what_is_shown_not_what_was_asked_for() {
        use PictureMode::{Drawing, Photo};
        let (_root, svc, _) = super::super::tests::make_service();
        for (lang, photo, drawing) in [
            ("en", "Photo", "Drawing"),
            ("he", "תמונה", "ציור"),
            ("ru", "Фото", "Рисунок"),
        ] {
            for (mode, tier, title, kind, hinted) in [
                (Photo, PictureSourceTier::Tier1Curated, photo, "photo", false),
                (Photo, PictureSourceTier::Tier2GeneralWeb, photo, "photo", false),
                (Photo, PictureSourceTier::AiGenerated, drawing, "drawing", true),
                (Drawing, PictureSourceTier::AiGenerated, drawing, "drawing", false),
            ] {
                svc.set_picture_source(Arc::new(FromTier(tier)));
                let receipt = svc
                    .show_picture_with_mode("giraffe", lang, mode, true)
                    .await
                    .unwrap();
                assert_eq!(svc.snapshot().title, title);
                assert_eq!(receipt["session"]["title"], title);
                assert_eq!(receipt["kind"], kind);
                assert_eq!(receipt.get("hint").is_some(), hinted, "{mode:?} from {tier:?}");
                svc.close();
            }
        }
    }
}
