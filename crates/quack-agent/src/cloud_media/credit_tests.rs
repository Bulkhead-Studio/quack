// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Network-free visual generation and critic responses. The chain sees synthetic
//! statuses and images, and the expiry check avoids a wall-clock delay.

use super::*;
use std::sync::atomic::{AtomicU16, AtomicUsize};

struct Response {
    status: AtomicU16,
    calls: AtomicUsize,
}

impl Response {
    fn new(status: u16) -> Arc<Self> {
        Arc::new(Self {
            status: AtomicU16::new(status),
            calls: AtomicUsize::new(0),
        })
    }

    fn respond(&self) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let status = reqwest::StatusCode::from_u16(self.status.load(Ordering::SeqCst)).unwrap();
        check_visual_credits(status)?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: body marker mentions HTTP 402"));
        }
        Ok(())
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl VisualProvider for Response {
    async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
        self.respond()?;
        Ok(VisualAsset {
            bytes: crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [17, 31, 40], 82)?,
            extension: "jpg".into(),
            generated: false,
            provenance: "curated:synthetic".into(),
        })
    }
}

#[async_trait]
impl VisualCritic for Response {
    async fn inspect(
        &self,
        _: &str,
        _: Option<&str>,
        _: &[u8],
    ) -> Result<VisualCriticVerdict, String> {
        self.respond()?;
        let status = self.status.load(Ordering::SeqCst);
        Ok(VisualCriticVerdict {
            family_safe: status != 201,
            subject_match: status != 202,
            reason: "private critic marker".into(),
        })
    }
}

#[tokio::test]
async fn visual_credits_skip_only_spent_models_and_recheck_after_expiry() {
    let (paid, sibling, licensed, critic) = (
        Response::new(402),
        Response::new(200),
        Response::new(200),
        Response::new(200),
    );
    let chain = ChainedVisualProvider::new(vec![
        ("wikimedia".into(), licensed.clone()),
        ("gemini-image".into(), paid.clone()),
        ("gemini-image-fallback".into(), sibling.clone()),
        ("gemini-imagen".into(), sibling.clone()),
    ])
    .with_critic(Some(critic.clone()));
    let mut hint = MediaFetchHint {
        prefer_generated: true,
        ..Default::default()
    };
    for _ in 0..5 {
        chain
            .fetch_visual_planned("owl", None, &hint, &|| false)
            .await
            .unwrap();
    }
    assert_eq!(
        (
            paid.count(),
            sibling.count(),
            licensed.count(),
            critic.count()
        ),
        (1, 0, 5, 5)
    );
    let until = chain.depleted_until.lock().unwrap()["gemini"];
    assert!(until > Instant::now() && until <= Instant::now() + VISUAL_RECHECK_AFTER);
    chain.pause("gemini");
    assert_eq!(chain.depleted_until.lock().unwrap()["gemini"], until);

    hint.reference_image_bytes = Some(vec![1]);
    assert_eq!(
        chain
            .fetch_visual_planned("owl", None, &hint, &|| false)
            .await
            .unwrap_err(),
        VISUAL_DEPLETED
    );
    assert_eq!(
        licensed.count(),
        5,
        "stock must never substitute for a remix"
    );
    assert_eq!(
        chain
            .fetch_visual_planned("owl", None, &hint, &|| true)
            .await
            .unwrap_err(),
        "cancelled"
    );
    paid.status.store(200, Ordering::SeqCst);
    chain
        .depleted_until
        .lock()
        .unwrap()
        .insert("gemini".into(), Instant::now());
    chain
        .fetch_visual_planned("owl", None, &hint, &|| false)
        .await
        .unwrap();
    assert_eq!(
        (
            paid.count(),
            sibling.count(),
            licensed.count(),
            critic.count()
        ),
        (2, 0, 5, 6)
    );
}

#[tokio::test]
async fn visual_credits_require_http_status_and_preserve_critic_decisions() {
    for status in [400, 401, 403, 404, 429, 503] {
        let source = Response::new(status);
        let chain = ChainedVisualProvider::new(vec![("openai-images".into(), source.clone())]);
        for _ in 0..2 {
            let err = chain
                .fetch_visual("private subject", None)
                .await
                .unwrap_err();
            assert_eq!(err, "visual_unavailable");
        }
        assert_eq!(source.count(), 2, "incorrect cooldown for HTTP {status}");
    }
    for (status, expected) in [
        (201, "policy_blocked"),
        (202, "visual_rejected"),
        (503, "visual_rejected"),
        (402, VISUAL_DEPLETED),
    ] {
        let (paid, licensed, critic) = (
            Response::new(402),
            Response::new(200),
            Response::new(status),
        );
        let chain = ChainedVisualProvider::new(vec![
            ("openai-images".into(), paid.clone()),
            ("wikimedia".into(), licensed.clone()),
        ])
        .with_critic(Some(critic.clone()));
        for _ in 0..2 {
            assert_eq!(
                chain
                    .fetch_visual("private subject", None)
                    .await
                    .unwrap_err(),
                expected
            );
        }
        assert_eq!(paid.count(), 1);
        assert_eq!(critic.count(), if status == 402 { 1 } else { 2 });
        assert_eq!(
            licensed.count(),
            critic.count(),
            "never bypass a required critic"
        );
    }
}
