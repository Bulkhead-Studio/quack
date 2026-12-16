// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Network-free visual generation and critic responses. The chain sees synthetic
//! statuses and images, and the expiry check avoids a wall-clock delay.

use super::tests::spawn_mock_json_server;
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
    let until = chain.cooldowns.lock().unwrap()["gemini"].0;
    assert!(until > Instant::now() && until <= Instant::now() + VISUAL_RECHECK_AFTER);
    chain.pause("gemini", SoundCreateFailure::VisualCreditsDepleted);
    assert_eq!(chain.cooldowns.lock().unwrap()["gemini"].0, until);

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
    chain.cooldowns.lock().unwrap().insert(
        "gemini".into(),
        (Instant::now(), SoundCreateFailure::VisualCreditsDepleted),
    );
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
        // The first source is paid. Its initial 402 opens the cooldown before
        // the second source produces an image for the independent reviewer.
        assert_eq!(paid.count(), 1, "reviewer status {status}");
        assert_eq!(critic.count(), if status == 402 { 1 } else { 2 });
        assert_eq!(
            licensed.count(),
            critic.count(),
            "never bypass a required critic"
        );
    }
}

#[tokio::test]
async fn visual_credits_reviewer_outage_prevents_new_generation_in_both_service_orders() {
    for paid_first in [true, false] {
        for (status, expected) in [(503, "visual_busy"), (402, VISUAL_DEPLETED)] {
            let paid = Response::new(402);
            let stock = Response::new(200);
            let mut sources: Vec<(String, Arc<dyn VisualProvider>)> = vec![
                ("openai-images".into(), paid.clone()),
                ("wikimedia".into(), stock.clone()),
            ];
            if !paid_first {
                sources.reverse();
            }
            // Exercise the critic's actual HTTP classifier. A 503 body that mentions
            // credits must not be confused with an explicit payment-required status.
            let body = json!({"error":{"message":"HTTP 402 private marker"}}).to_string();
            let (endpoint, reviews) = spawn_mock_json_server(vec![(status, body); 2]).await;
            let critic =
                GeminiVisualCritic::with_endpoint(endpoint, "k", DEFAULT_VISUAL_CRITIC_MODEL)
                    .unwrap();
            let chain = ChainedVisualProvider::new(sources).with_critic(Some(Arc::new(critic)));
            for round in 1..=2 {
                assert_eq!(chain.fetch_visual("owl", None).await.unwrap_err(), expected);
                let reviewed = if status == 402 { 1 } else { round };
                assert_eq!(
                    (paid.count(), stock.count(), reviews.lock().unwrap().len()),
                    (usize::from(paid_first), reviewed, reviewed),
                    "paid_first={paid_first}, reviewer={status}, round={round}"
                );
                assert_eq!(chain.credits_paused(), status == 402);
            }
        }
    }
}

struct Failure(&'static str);

#[async_trait]
impl VisualProvider for Failure {
    async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
        Err(self.0.into())
    }
}

#[tokio::test]
async fn visual_credits_do_not_overwrite_a_distinct_provider_failure_in_either_order() {
    for reason in [
        "visual_busy",
        "visual_unconfigured",
        "timed_out",
        "rate_limited",
        "network_error",
        "visual_quota_exceeded",
        "policy_blocked",
        "visual_rejected",
        "visual_unavailable",
    ] {
        for reverse in [false, true] {
            let mut providers: Vec<(String, Arc<dyn VisualProvider>)> = vec![
                ("openai-images".into(), Arc::new(Failure(reason))),
                ("gemini-image".into(), Arc::new(Failure(VISUAL_DEPLETED))),
            ];
            if reverse {
                providers.reverse();
            }
            let chain = ChainedVisualProvider::new(providers);
            for _ in 0..2 {
                assert_eq!(chain.fetch_visual("owl", None).await.unwrap_err(), reason);
            }
        }
    }
}

#[tokio::test]
async fn visual_credits_gemini_outage_blocks_paid_and_free_sources_requiring_its_critic() {
    let paid = Response::new(402);
    let fallback = Response::new(200);
    let (endpoint, judge) = spawn_mock_json_server(vec![(402, String::new())]).await;
    let chain = ChainedVisualProvider::new(vec![
        ("gemini-image".into(), paid.clone()),
        ("openai-images".into(), fallback.clone()),
        ("wikimedia".into(), fallback.clone()),
    ])
    .with_critic(Some(Arc::new(
        GeminiVisualCritic::with_endpoint(endpoint, "k", DEFAULT_VISUAL_CRITIC_MODEL).unwrap(),
    )));
    for _ in 0..5 {
        assert_eq!(
            chain.fetch_visual("owl", None).await.unwrap_err(),
            VISUAL_DEPLETED
        );
        assert!(chain.credits_paused());
    }
    assert_eq!(
        (paid.count(), fallback.count(), judge.lock().unwrap().len()),
        (1, 0, 0)
    );
}

#[tokio::test]
async fn visual_credits_concurrent_jobs_make_only_one_depletion_probe() {
    struct SlowFailure(AtomicUsize);
    #[async_trait]
    impl VisualProvider for SlowFailure {
        async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Err(VISUAL_DEPLETED.into())
        }
    }
    let paid = Arc::new(SlowFailure(AtomicUsize::new(0)));
    let chain = ChainedVisualProvider::new(vec![("gemini-image".into(), paid.clone())]);
    let (one, two, three) = tokio::join!(
        chain.fetch_visual("owl", None),
        chain.fetch_visual("cat", None),
        chain.fetch_visual("duck", None),
    );
    for result in [one, two, three] {
        assert_eq!(result.unwrap_err(), VISUAL_DEPLETED);
    }
    assert_eq!(paid.0.load(Ordering::SeqCst), 1);
}

fn http_image(endpoint: String, gemini: bool) -> HttpVisualProvider {
    let backend = if gemini {
        VisualBackend::GeminiGenerateImage {
            endpoint,
            api_key: "k".into(),
            model: DEFAULT_GEMINI_IMAGE_MODEL.into(),
        }
    } else {
        VisualBackend::OpenAiImages {
            endpoint,
            api_key: "k".into(),
            model: "gpt-image-2.6-flare".into(),
        }
    };
    HttpVisualProvider::new(backend, Some(Duration::from_secs(4)), None, None)
        .unwrap()
        .with_retry_delays([Duration::ZERO; 2])
}

#[tokio::test]
async fn visual_credits_http_status_and_structured_codes_bound_attempts_without_body_leaks() {
    for (gemini, status, code, expected, attempts) in [
        (true, 402, "rate_limit_exceeded", VISUAL_DEPLETED, 1),
        (true, 400, "invalid_argument", "visual_unconfigured", 1),
        (true, 403, "permission_denied", "visual_unconfigured", 1),
        (true, 429, "credit_balance_exhausted", "rate_limited", 3),
        (true, 429, "quota_exceeded", "visual_quota_exceeded", 1),
        (true, 503, "service_unavailable", "visual_busy", 3),
        (
            false,
            401,
            "credit_balance_exhausted",
            "visual_unconfigured",
            1,
        ),
        (false, 404, "model_not_found", "visual_unconfigured", 1),
        (false, 429, "credit_balance_exhausted", VISUAL_DEPLETED, 1),
        (false, 429, "insufficient_quota", "visual_quota_exceeded", 1),
        (
            false,
            429,
            "project_spend_limit_exceeded",
            "visual_quota_exceeded",
            1,
        ),
        (
            false,
            400,
            "billing_hard_limit_reached",
            "visual_quota_exceeded",
            1,
        ),
        (false, 400, "content_policy_violation", "policy_blocked", 1),
        (false, 429, "rate_limit_exceeded", "rate_limited", 3),
        (false, 503, "server_is_overloaded", "visual_busy", 3),
    ] {
        let body = json!({"error":{
            "code":code, "message":"private marker IMAGE_SAFETY HTTP 402 insufficient_quota"
        }})
        .to_string();
        let (endpoint, calls) = spawn_mock_json_server(vec![(status, body); 7]).await;
        let result = http_image(endpoint, gemini).fetch_visual("owl", None).await;
        assert_eq!(result.unwrap_err(), expected, "{status} {code}");
        assert_eq!(calls.lock().unwrap().len(), attempts, "{status} {code}");
    }
}

#[tokio::test]
async fn visual_credits_http_cancellation_drops_inflight_request_and_prevents_retries() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/image", listener.local_addr().unwrap());
    let provider = http_image(endpoint, true);
    let cancelled = AtomicBool::new(false);
    let check = || cancelled.load(Ordering::Acquire);
    let hint = MediaFetchHint::default();
    let (result, _stream) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            provider.fetch_visual_planned("owl", None, &hint, &check),
            async {
                let (stream, _) = listener.accept().await.unwrap();
                cancelled.store(true, Ordering::Release);
                stream
            }
        )
    })
    .await
    .expect("a cancelled job must not wait for the HTTP deadline");
    assert_eq!(result.unwrap_err(), "cancelled");
}

struct Guard(&'static str, &'static str, AtomicUsize);

impl Guard {
    fn new(service: &'static str, result: &'static str) -> Arc<Self> {
        Arc::new(Self(service, result, AtomicUsize::new(0)))
    }
    fn count(&self) -> usize {
        self.2.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl VisualCritic for Guard {
    fn service(&self) -> &'static str {
        self.0
    }
    async fn inspect(
        &self,
        _: &str,
        _: Option<&str>,
        bytes: &[u8],
    ) -> Result<VisualCriticVerdict, String> {
        self.2.fetch_add(1, Ordering::SeqCst);
        let thumb = encode_critic_thumbnail_jpeg(bytes)?;
        assert_eq!(
            crate::sounds_pipeline::check_image_header_bounds(&thumb, "thumbnail")?,
            (320, 200)
        );
        match self.1 {
            "yes" | "unsafe" | "mismatch" => Ok(VisualCriticVerdict {
                family_safe: self.1 != "unsafe",
                subject_match: self.1 != "mismatch",
                reason: "fixture".into(),
            }),
            other => Err(other.into()),
        }
    }
}

#[async_trait]
impl VisualProvider for Guard {
    async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
        self.2.fetch_add(1, Ordering::SeqCst);
        if self.1 != "yes" {
            return Err(self.1.into());
        }
        Ok(VisualAsset {
            generated: true,
            provenance: format!("{}:example", self.0),
            bytes: crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [40, 65, 80], 82)?,
            extension: "jpg".into(),
        })
    }
}

#[tokio::test]
async fn generate_image_selection_is_live_and_never_leaks_to_an_unselected_provider() {
    use ImageProviderChoice::*;
    let selection = Arc::new(Mutex::new(Auto));
    let read = Arc::clone(&selection);
    let gemini = Guard::new("gemini-image", "visual_busy");
    let openai = Guard::new("openai-images", "yes");
    let xai = Guard::new("xai-images", "yes");
    let xai_judge = Guard::new("xai-images", "yes");
    let openai_judge = Guard::new("openai-images", "yes");
    let judge = Guard::new("gemini", "yes");
    let stock = Response::new(200);
    let chain = ChainedVisualProvider::new(vec![
        ("wikimedia".into(), stock.clone()),
        ("gemini-image".into(), gemini.clone()),
        ("openai-images".into(), openai.clone()),
    ])
    .with_critic(Some(judge.clone()))
    .with_image_providers(Arc::new(move || *read.lock().unwrap()), Some(xai.clone()))
    .with_alternate_critic(xai_judge.clone())
    .with_alternate_critic(openai_judge.clone());
    for (choice, wire, expected) in [
        (Auto, "auto", "openai-images:example"),
        (Gemini, "gemini", "visual_busy"),
        (OpenAi, "openai", "openai-images:example"),
        (Xai, "xai", "xai-images:example"),
    ] {
        assert_eq!(serde_json::to_value(choice).unwrap(), wire);
        *selection.lock().unwrap() = choice;
        let result = chain.fetch_generated_visual("owl", &[], &|| false).await;
        assert_eq!(result.map(|a| a.provenance).unwrap_or_else(|e| e), expected);
    }
    assert_eq!(
        (gemini.count(), openai.count(), xai.count(), stock.count()),
        (2, 2, 1, 0)
    );
    assert_eq!(
        (judge.count(), openai_judge.count(), xai_judge.count()),
        (1, 1, 1)
    );
}

#[tokio::test]
async fn generate_image_subscription_requires_explicit_selection_and_independent_approval() {
    use ImageProviderChoice::*;
    // Isolate the two permissions. A usable reviewer must not make a subscription
    // generator eligible in Auto, nor may an ordinary generator enable its reviewer.
    for (choice, generator, reviewer, expected, calls) in [
        (Auto, "xai-images", "gemini", "visual_unconfigured", 0),
        (OpenAi, "openai-images", "gemini", "visual_unconfigured", 0),
        (Xai, "xai-images", "gemini", "visual_unconfigured", 0),
        (
            Gemini,
            "gemini-image",
            "openai-images",
            "visual_unconfigured",
            0,
        ),
        (
            Auto,
            "openai-images",
            "xai-images",
            "visual_unconfigured",
            0,
        ),
        (Auto, "xai-images", "xai-images", "visual_unconfigured", 0),
        (Gemini, "xai-images", "xai-images", "visual_unconfigured", 0),
        (Xai, "xai-images", "xai-images", "xai-images:example", 1),
    ] {
        let source = Guard::new(generator, "yes");
        let judge = Guard::new(reviewer, "yes");
        let (providers, xai) = if generator == "xai-images" {
            (Vec::new(), Some(source.clone() as Arc<dyn VisualProvider>))
        } else {
            (
                vec![(generator.into(), source.clone() as Arc<dyn VisualProvider>)],
                None,
            )
        };
        let chain = ChainedVisualProvider::new(providers)
            .with_image_providers(Arc::new(move || choice), xai)
            .with_alternate_critic(judge.clone());
        let result = chain.fetch_generated_visual("owl", &[], &|| false).await;
        assert_eq!(result.map(|a| a.provenance).unwrap_or_else(|e| e), expected);
        assert_eq!((source.count(), judge.count()), (calls, calls));
    }
}

#[tokio::test]
async fn generate_image_alternate_critic_only_for_service_failure_never_negative_verdict() {
    for (reply, expected, alternates) in [
        (VISUAL_DEPLETED, "openai-images:example", 1),
        ("visual_busy", "openai-images:example", 1),
        ("unsafe", "policy_blocked", 0),
        ("mismatch", "visual_rejected", 0),
        ("malformed private data", "visual_rejected", 0),
        ("cancelled", "cancelled", 0),
    ] {
        let source = Guard::new("openai-images", "yes");
        let primary = Guard::new("gemini", reply);
        let alternate = Guard::new("openai-images", "yes");
        let chain = ChainedVisualProvider::new(vec![("openai-images".into(), source.clone())])
            .with_critic(Some(primary.clone()))
            .with_alternate_critic(alternate.clone());
        let result = chain.fetch_generated_visual("owl", &[], &|| false).await;
        assert_eq!(result.map(|a| a.provenance).unwrap_or_else(|e| e), expected);
        assert_eq!(
            (source.count(), primary.count(), alternate.count()),
            (1, 1, alternates)
        );
    }
}

#[test]
fn visual_models_use_distinct_endpoints_and_no_retired_imagen_fallback() {
    let names: Vec<_> = ChainedVisualProvider::gemini_visual_chain_entries("k", None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.0)
        .collect();
    assert_eq!(names, ["gemini-image", "gemini-image-fallback"]);
    for base in [
        "https://proxy.example/v1beta",
        "https://proxy.example/v1beta/models/",
        "https://proxy.example/v1beta/models/primary:generateContent",
    ] {
        for model in [
            DEFAULT_GEMINI_IMAGE_MODEL,
            DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL,
            DEFAULT_VISUAL_CRITIC_MODEL,
        ] {
            let expected = format!("https://proxy.example/v1beta/models/{model}:generateContent");
            assert_eq!(gemini_visual_endpoint(Some(base), model).unwrap(), expected);
        }
    }
    assert!(
        gemini_visual_endpoint(
            Some("https://proxy.example/unknown:generateContent"),
            DEFAULT_VISUAL_CRITIC_MODEL
        )
        .is_err()
    );
}

#[tokio::test]
async fn visual_critic_openai_uses_a_separate_thumbnail_and_requires_complete_strict_verdict() {
    let jpeg = crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [31, 42, 85], 82).unwrap();
    let good = json!({"family_safe":true,"subject_match":true,"reason":"clear match"});
    for (finish, refusal, verdict, expected) in [
        ("stop", Value::Null, good.clone(), "ok"),
        ("length", Value::Null, good.clone(), "visual_rejected"),
        (
            "content_filter",
            Value::Null,
            good.clone(),
            "policy_blocked",
        ),
        ("stop", json!("declined"), good, "policy_blocked"),
        (
            "stop",
            Value::Null,
            json!({"family_safe":true,"subject_match":true}),
            "visual_rejected",
        ),
        (
            "stop",
            Value::Null,
            json!({"family_safe":"true","subject_match":true,"reason":"yes"}),
            "visual_rejected",
        ),
    ] {
        let response = json!({"choices":[{"finish_reason":finish,
            "message":{"content":verdict.to_string(),"refusal":refusal}}]});
        let (endpoint, calls) = spawn_mock_json_server(vec![(200, response.to_string())]).await;
        let critic = OpenAiVisualCritic::new("k", "gpt-4.1-mini", None).unwrap();
        let critic = OpenAiVisualCritic { endpoint, ..critic };
        let result = critic
            .inspect_with_pii("owl Alice", None, &jpeg, &["Alice".into()])
            .await;
        assert_eq!(
            result
                .map(|v| if v.family_safe && v.subject_match {
                    "ok".into()
                } else {
                    "rejected".into()
                })
                .unwrap_or_else(|e| e),
            expected
        );
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body = &requests[0];
        assert_eq!(body["store"], false);
        assert_eq!(body["response_format"]["json_schema"]["strict"], true);
        assert!(
            !body["messages"][1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Alice")
        );
        let data = body
            .pointer("/messages/1/content/1/image_url/url")
            .and_then(Value::as_str)
            .unwrap()
            .strip_prefix("data:image/jpeg;base64,")
            .unwrap();
        let thumb = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        assert_eq!(
            crate::sounds_pipeline::check_image_header_bounds(&thumb, "thumbnail").unwrap(),
            (320, 200)
        );
    }
}

#[tokio::test]
async fn visual_critic_gemini_excludes_thoughts_and_never_approves_a_partial_verdict() {
    let jpeg = crate::sounds_pipeline::encode_solid_jpeg(1280, 800, [40, 65, 99], 82).unwrap();
    let good = json!({"family_safe":true,"subject_match":true,"reason":"ok"}).to_string();
    for (finish, parts, expected) in [
        (
            "STOP",
            json!([{"thought":true,"text":"draft"},{"text":good}]),
            "ok",
        ),
        ("STOP", json!([{"thought":false,"text":good}]), "ok"),
        (
            "STOP",
            json!([{"thought":"false","text":good}]),
            "visual_rejected",
        ),
        ("MAX_TOKENS", json!([{"text":good}]), "visual_rejected"),
        (
            "STOP",
            json!([{"thought":true,"text":good}]),
            "visual_rejected",
        ),
    ] {
        let response = json!({"candidates":[{"finishReason":finish,"content":{"parts":parts}}]});
        let (endpoint, _) = spawn_mock_json_server(vec![(200, response.to_string())]).await;
        let critic =
            GeminiVisualCritic::with_endpoint(endpoint, "k", DEFAULT_VISUAL_CRITIC_MODEL).unwrap();
        let result = critic.inspect("owl", None, &jpeg).await;
        assert_eq!(
            result
                .map(|v| if v.family_safe && v.subject_match {
                    "ok".into()
                } else {
                    "rejected".into()
                })
                .unwrap_or_else(|e| e),
            expected
        );
    }
}

#[test]
fn generate_image_only_final_unblocked_gemini_parts_are_eligible() {
    let parts = json!([
        {"thought":true,"inlineData":{"data":"draft"}},
        {"thought":false,"inlineData":{"data":"final"}}
    ]);
    for (finish, expected) in [
        ("STOP", Ok(Some("final"))),
        ("IMAGE_SAFETY", Err(SoundCreateFailure::PolicyBlocked)),
        ("MAX_TOKENS", Err(SoundCreateFailure::VisualUnavailable)),
        ("NO_IMAGE", Ok(None)),
    ] {
        let response = json!({"candidates":[{"finishReason":finish,"content":{"parts":parts}}]});
        assert_eq!(gemini_image_data(&response), expected);
    }
    let response = json!({"promptFeedback":{"blockReason":"SAFETY"},
        "candidates":[{"finishReason":"STOP","content":{"parts":parts}}]});
    assert_eq!(
        gemini_image_data(&response),
        Err(SoundCreateFailure::PolicyBlocked)
    );
    assert!(GeminiVisualCritic::new("k", Some(DEFAULT_GEMINI_IMAGE_MODEL)).is_err());
    assert!(GeminiVisualCritic::new("k", Some(DEFAULT_GEMINI_IMAGE_FALLBACK_MODEL)).is_err());
}

#[tokio::test]
async fn visual_credits_reload_preserves_subscription_selection_and_account_cooldowns() {
    use crate::ai_auth_store::{StoredAuthCredential, save_provider_credential};
    let dir = tempfile::tempdir().unwrap();
    let save = || {
        save_provider_credential(
            dir.path(),
            "gemini",
            StoredAuthCredential {
                credential: "synthetic".into(),
                source: "saved".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };
    save();
    let source = Guard::new("xai-images", "yes");
    let reviewer = Guard::new("xai-images", "yes");
    let selection = Arc::new(Mutex::new(ImageProviderChoice::Gemini));
    let read = selection.clone();
    let chain = ChainedVisualProvider::from_state_dir(dir.path())
        .unwrap()
        .with_image_providers(
            Arc::new(move || *read.lock().unwrap()),
            Some(source.clone()),
        )
        .with_alternate_critic(reviewer.clone());
    chain.pause("gemini", SoundCreateFailure::VisualCreditsDepleted);
    let until = chain.cooldowns.lock().unwrap()["gemini"].0;
    for _ in 0..3 {
        save();
        chain.reload_visual_config();
        assert_eq!(chain.cooldowns.lock().unwrap()["gemini"].0, until);
        assert!(chain.credits_paused());
    }
    *selection.lock().unwrap() = ImageProviderChoice::Xai;
    chain.reload_visual_config();
    let result = chain
        .fetch_generated_visual("owl", &[], &|| false)
        .await
        .unwrap();
    assert_eq!(result.provenance, "xai-images:example");
    assert_eq!((source.count(), reviewer.count()), (1, 1));
}

#[tokio::test]
async fn visual_credits_cancelled_response_still_pauses_the_spent_service() {
    struct CancelAfterResponse(AtomicBool);
    #[async_trait]
    impl VisualProvider for CancelAfterResponse {
        async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
            self.0.store(true, Ordering::SeqCst);
            Err(VISUAL_DEPLETED.into())
        }
    }
    let source = Arc::new(CancelAfterResponse(AtomicBool::new(false)));
    let chain = ChainedVisualProvider::new(vec![("gemini-image".into(), source.clone())]);
    let stop = || source.0.load(Ordering::SeqCst);
    assert_eq!(
        chain
            .fetch_visual_for_job("owl", None, &stop)
            .await
            .unwrap_err(),
        "cancelled"
    );
    assert!(chain.credits_paused());
}

#[tokio::test]
async fn generate_image_pin_change_cancels_waiting_request_before_another_account_is_used() {
    use ImageProviderChoice::{Gemini, OpenAi};
    struct Held {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl VisualProvider for Held {
        async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
            self.started.notify_one();
            self.release.notified().await;
            Err("visual_busy".into())
        }
    }
    let primary = Arc::new(Held {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let other = Guard::new("openai-images", "yes");
    let selection = Arc::new(Mutex::new(Gemini));
    let read = selection.clone();
    let chain = ChainedVisualProvider::new(vec![
        ("gemini-image".into(), primary.clone()),
        ("openai-images".into(), other.clone()),
    ])
    .with_critic(Some(Guard::new("gemini", "yes")))
    .with_image_providers(Arc::new(move || *read.lock().unwrap()), None);
    let waiting = async {
        primary.started.notified().await;
        let queued = chain.fetch_generated_visual("duck", &[], &|| false);
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("the first request still holds the issuance lock"),
            _ = std::future::ready(()) => {}
        }
        *selection.lock().unwrap() = OpenAi;
        primary.release.notify_one();
        queued.await
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(chain.fetch_generated_visual("owl", &[], &|| false), waiting)
    })
    .await
    .unwrap();
    assert_eq!(first.unwrap_err(), "visual_busy");
    assert_eq!(second.unwrap_err(), "cancelled");
    assert_eq!(other.count(), 0);
}
