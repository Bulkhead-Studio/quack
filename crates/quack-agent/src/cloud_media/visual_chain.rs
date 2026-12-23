// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Image-only, reference-edit and Pack requests share one billing and review gate.
//! An explicit service owns generation and review. Auto can try a configured
//! alternate on service failure, never to override a verdict or malformed response.

use super::visual_config::{ConfiguredVisuals, VisualConfigSource, gemini_entries};
use super::*;
use std::sync::atomic::AtomicU64;

type Provider = (String, Arc<dyn VisualProvider>);
type Reviewer = Arc<dyn VisualCritic>;

pub struct ChainedVisualProvider {
    providers: Vec<Provider>,
    critics: Vec<Reviewer>,
    selection: Arc<dyn Fn() -> ImageProviderChoice + Send + Sync>,
    decisions: Option<Arc<DecisionSelector>>,
    source: Option<VisualConfigSource>,
    configured: Mutex<ConfiguredVisuals>,
    revision: AtomicU64,
    // Bound simultaneous decoded images and serialize the first post-cooldown probe.
    issuance: tokio::sync::Mutex<()>,
    pub(super) cooldowns: Mutex<BTreeMap<String, (Instant, SoundCreateFailure)>>,
}

#[test]
fn explicit_openai_can_review_without_gemini_and_auto_does_not_buy_a_reviewer() {
    use crate::ai_auth_store::{StoredAuthCredential, save_provider_credential};
    let dir = tempfile::tempdir().unwrap();
    let save = |provider| {
        save_provider_credential(
            dir.path(),
            provider,
            StoredAuthCredential {
                credential: "synthetic".into(),
                source: "saved".into(),
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };
    save("openai");
    let chain = ChainedVisualProvider::from_state_dir(dir.path()).unwrap();
    let hint = MediaFetchHint {
        require_generated: true,
        ..Default::default()
    };
    let auto = chain.routes(&hint, ImageProviderChoice::Auto);
    assert!(auto.critics.is_empty());
    assert_eq!(
        chain.blocked(&auto),
        Some(SoundCreateFailure::VisualUnconfigured)
    );
    let ready = || {
        let pinned = chain.routes(&hint, ImageProviderChoice::OpenAi);
        assert_eq!(pinned.providers.len(), 1);
        assert_eq!(pinned.critics.len(), 1);
        assert_eq!(pinned.critics[0].service(), "openai-images");
        assert_eq!(chain.blocked(&pinned), None);
    };
    ready();
    save("gemini");
    chain.reload_visual_config();
    chain.pause("gemini", SoundCreateFailure::VisualCreditsDepleted);
    ready();
    let gemini = chain.routes(&hint, ImageProviderChoice::Gemini);
    assert_eq!(
        chain.blocked(&gemini),
        Some(SoundCreateFailure::VisualCreditsDepleted)
    );
    // If VisualCritic initialization fails for a configured account, transient web photo search
    // must fail closed (`blocked_by_config = true`) instead of serving unreviewed Tier 1 photos.
    chain.configured.lock().unwrap().critic_init_failed = true;
    let (_, blocked_by_config) = chain.web_photo_routes(ImageProviderChoice::Auto);
    assert!(blocked_by_config);
}

struct Routes {
    providers: Vec<Provider>,
    critics: Vec<Reviewer>,
    require_critic: bool,
}

fn service(name: &str) -> &str {
    generator_service(name).unwrap_or(name)
}

fn reason_rank(reason: SoundCreateFailure) -> u8 {
    use SoundCreateFailure::*;
    match reason {
        Cancelled => 6,
        PolicyBlocked => 5,
        VisualRejected => 4,
        VisualQuotaExceeded | VisualUnconfigured => 3,
        VisualCreditsDepleted => 0,
        VisualUnavailable => 1,
        _ => 2,
    }
}

fn remember(prior: &mut Option<SoundCreateFailure>, reason: SoundCreateFailure) {
    if prior.is_none_or(|old| reason_rank(reason) > reason_rank(old)) {
        *prior = Some(reason);
    }
}

impl ChainedVisualProvider {
    pub fn new(providers: Vec<Provider>) -> Self {
        Self {
            providers,
            critics: Vec::new(),
            selection: Arc::new(|| ImageProviderChoice::Auto),
            decisions: None,
            source: None,
            configured: Mutex::default(),
            revision: AtomicU64::new(0),
            issuance: tokio::sync::Mutex::new(()),
            cooldowns: Mutex::default(),
        }
    }

    pub fn with_image_providers(
        mut self,
        selection: Arc<dyn Fn() -> ImageProviderChoice + Send + Sync>,
        xai: Option<Arc<dyn VisualProvider>>,
    ) -> Self {
        self.selection = selection;
        self.providers.retain(|(name, _)| name != "xai-images");
        if let Some(provider) = xai {
            self.providers.push(("xai-images".into(), provider));
        }
        self
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    pub fn with_critic(mut self, critic: Option<Reviewer>) -> Self {
        self.critics = critic.into_iter().collect();
        self
    }

    pub fn with_alternate_critic(mut self, critic: Reviewer) -> Self {
        self.critics.push(critic);
        self
    }

    /// Primary and optional distinct secondary native image model on one Gemini account.
    pub fn gemini_visual_chain_entries(
        api_key: &str,
        primary_model: Option<&str>,
    ) -> Result<Vec<Provider>, String> {
        Self::gemini_visual_chain_entries_with_usage(api_key, primary_model, None)
    }

    pub fn gemini_visual_chain_entries_with_usage(
        api_key: &str,
        primary_model: Option<&str>,
        usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Vec<Provider>, String> {
        Ok(gemini_entries(api_key, primary_model, usage)?
            .into_iter()
            .map(|(name, provider)| (name.to_owned(), provider))
            .collect())
    }

    pub fn from_state_dir(state_dir: &Path) -> Result<Self, String> {
        Self::from_state_dir_with_usage(state_dir, None)
    }

    pub fn from_state_dir_with_usage(
        state_dir: &Path,
        usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
    ) -> Result<Self, String> {
        Self::from_state_dir_with_usage_and_env(state_dir, usage, "GEMINI_API_KEY")
    }

    pub fn from_state_dir_with_usage_and_env(
        state_dir: &Path,
        usage: Option<Arc<crate::api_usage::ApiUsageStore>>,
        gemini_key_env: &str,
    ) -> Result<Self, String> {
        let source = VisualConfigSource {
            state_dir: state_dir.into(),
            gemini_key_env: if gemini_key_env.trim().is_empty() {
                "GEMINI_API_KEY".into()
            } else {
                gemini_key_env.trim().into()
            },
            usage,
        };
        let mut chain = Self::new(Vec::new());
        chain.configured = Mutex::new(source.load()?);
        chain.source = Some(source);
        Ok(chain)
    }

    pub fn from_env() -> Result<Self, String> {
        let mut chain = Self::new(Vec::new());
        chain.configured = Mutex::new(ConfiguredVisuals::from_env()?);
        Ok(chain)
    }

    #[cfg(test)]
    pub(super) fn has_critic(&self) -> bool {
        !self.configured.lock().unwrap().critics.is_empty() || !self.critics.is_empty()
    }

    pub fn provider_names(&self) -> Vec<&str> {
        self.configured
            .lock()
            .unwrap()
            .providers
            .iter()
            .map(|(name, _)| *name)
            .chain(self.providers.iter().map(|(name, _)| name.as_str()))
            .collect()
    }

    pub(super) fn pause(&self, account: &str, reason: SoundCreateFailure) {
        use SoundCreateFailure::*;
        if !matches!(reason, VisualCreditsDepleted | VisualQuotaExceeded) {
            return;
        }
        let mut deadlines = self.cooldowns.lock().unwrap();
        let now = Instant::now();
        if deadlines
            .get(account)
            .is_some_and(|(until, _)| now < *until)
        {
            return;
        }
        deadlines.insert(account.to_owned(), (now + VISUAL_RECHECK_AFTER, reason));
        drop(deadlines);
        let provider = match account {
            "gemini"
            | "openai-images"
            | "xai-images"
            | "direct-url"
            | "visual-critic"
            | "pexels"
            | "openverse-images"
            | "brave-images" => account,
            _ => "other",
        };
        if reason == VisualCreditsDepleted {
            log::warn!(event = "sounds_visual_credits_depleted", provider,
                retry_after_secs = VISUAL_RECHECK_AFTER.as_secs();
                "Paused visual provider after credit depletion");
        } else {
            log::warn!(event = "sounds_visual_quota_exceeded", provider,
                retry_after_secs = VISUAL_RECHECK_AFTER.as_secs();
                "Paused visual provider after reaching a quota limit");
        }
    }

    fn paused(&self, account: &str) -> Option<SoundCreateFailure> {
        self.cooldowns
            .lock()
            .unwrap()
            .get(account)
            .filter(|(until, _)| Instant::now() < *until)
            .map(|(_, reason)| *reason)
    }

    fn all_paused<'a>(
        &self,
        accounts: impl Iterator<Item = &'a str>,
    ) -> Option<SoundCreateFailure> {
        let mut failure = None;
        for account in accounts {
            remember(&mut failure, self.paused(account)?);
        }
        failure
    }

    fn routes(&self, hint: &MediaFetchHint, pin: ImageProviderChoice) -> Routes {
        let configured = self.configured.lock().unwrap();
        let mut providers: Vec<Provider> = configured
            .providers
            .iter()
            .map(|(name, provider)| ((*name).to_owned(), Arc::clone(provider)))
            .chain(self.providers.iter().cloned())
            .filter(|(name, _)| {
                let generator = generator_service(name);
                !web_photo::is_transient_canvas_only_provider(name)
                    && pin.allows(service(name))
                    && (!hint.require_generated || generator.is_some())
                    && (hint.reference_image_bytes.is_none() || generator == Some("gemini"))
            })
            .collect();
        if hint.prefer_generated {
            providers.sort_by_key(|(name, _)| generator_service(name).is_none());
        }
        let critics: Vec<_> = configured
            .critics
            .iter()
            .chain(&self.critics)
            .chain(
                configured
                    .pinned_openai
                    .iter()
                    .filter(|_| pin == ImageProviderChoice::OpenAi),
            )
            .filter(|critic| pin.allows(critic.service()))
            .cloned()
            .collect();
        let require_critic = configured.requires_critic
            || hint.require_generated
            || hint.reference_image_bytes.is_some()
            || pin != ImageProviderChoice::Auto;
        Routes {
            providers,
            critics,
            require_critic,
        }
    }

    fn blocked(&self, routes: &Routes) -> Option<SoundCreateFailure> {
        if routes.providers.is_empty() || (routes.require_critic && routes.critics.is_empty()) {
            return Some(SoundCreateFailure::VisualUnconfigured);
        }
        self.all_paused(routes.critics.iter().map(|critic| critic.service()))
            .or_else(|| self.all_paused(routes.providers.iter().map(|(name, _)| service(name))))
    }

    async fn review(
        &self,
        critics: &[Reviewer],
        subject: &str,
        qualifier: Option<&str>,
        bytes: &[u8],
        names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<VisualCriticVerdict>, SoundCreateFailure> {
        use SoundCreateFailure::*;
        let mut failure = None;
        for critic in critics {
            if cancelled() {
                return Err(Cancelled);
            }
            let account = critic.service();
            if let Some(reason) = self.paused(account) {
                remember(&mut failure, reason);
                continue;
            }
            match critic
                .inspect_with_pii(subject, qualifier, bytes, names)
                .await
            {
                Ok(verdict) => return Ok(Some(verdict)),
                Err(error) => {
                    let reason = SoundCreateFailure::visual(&error);
                    self.pause(account, reason);
                    if !reason.is_retryable()
                        && !matches!(
                            reason,
                            VisualCreditsDepleted | VisualQuotaExceeded | VisualUnconfigured
                        )
                    {
                        return Err(match reason {
                            PolicyBlocked | Cancelled => reason,
                            _ => VisualRejected,
                        });
                    }
                    remember(&mut failure, reason);
                }
            }
        }
        match failure {
            Some(reason) => Err(reason),
            None => Ok(None), // No reviewer was required for this licensed Pack source.
        }
    }

    async fn request(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        pin: ImageProviderChoice,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        use SoundCreateFailure::*;
        check_media_cancelled(cancelled)?;
        let routes = self.routes(hint, pin);
        let mut order: Vec<_> = (0..routes.providers.len()).collect();
        let mut failure = None;
        if let Some(reason) = self.blocked(&routes) {
            return Err(reason.code().into());
        }
        for attempt in 0..order.len() {
            check_media_cancelled(cancelled)?;
            // A credit failure may have disabled the only possible approval path.
            if let Some(reason) = self.blocked(&routes) {
                remember(&mut failure, reason);
                break;
            }
            let (name, provider) = &routes.providers[order[attempt]];
            let account = service(name);
            if let Some(reason) = self.paused(account) {
                remember(&mut failure, reason);
                continue;
            }
            let result = provider
                .fetch_visual_planned(subject, qualifier, hint, cancelled)
                .await
                .map_err(|err| SoundCreateFailure::visual(&err));
            if let Err(reason) = result {
                self.pause(account, reason);
            }
            check_media_cancelled(cancelled)?;
            let reason = match result {
                Err(reason) => reason,
                Ok(asset)
                    if asset.bytes.len() > MAX_VISUAL_BODY_BYTES
                        || (hint.require_generated
                            && generated_service(&asset) != Some(account))
                        || validate_visual_bytes(&asset.bytes).is_err() =>
                {
                    VisualRejected
                }
                Ok(asset) => {
                    let verdict = self
                        .review(
                            &routes.critics,
                            subject,
                            qualifier,
                            &asset.bytes,
                            &hint.blocked_pii_names,
                            cancelled,
                        )
                        .await;
                    check_media_cancelled(cancelled)?;
                    match verdict {
                        Ok(Some(v)) if !v.family_safe => PolicyBlocked,
                        Ok(Some(v)) if !v.subject_match => VisualRejected,
                        Ok(_) => return Ok(asset),
                        Err(reason) => {
                            // Buying a different candidate cannot restore a failed reviewer.
                            remember(&mut failure, reason);
                            break;
                        }
                    }
                }
            };
            if reason == Cancelled || (reason == PolicyBlocked && hint.require_generated) {
                return Err(reason.code().into());
            }
            if reason != VisualUnavailable || !matches!(name.as_str(), "wikimedia" | "inaturalist")
            {
                remember(&mut failure, reason);
            }
            log::warn!(event = "sounds_visual_attempt_failed", reason = reason.code();
                "Visual candidate unavailable");
            if attempt == 0
                && !hint.require_generated
                && !self.planning_paused()
                && !cancelled()
                && let Some(decisions) = &self.decisions
            {
                prioritize_recovery(
                    decisions,
                    &routes.providers,
                    &mut order[1..],
                    "visual",
                    reason.code(),
                    subject,
                    qualifier,
                )
                .await;
            }
        }
        check_media_cancelled(cancelled)?;
        Err(failure.unwrap_or(VisualUnavailable).code().into())
    }
    fn web_photo_routes(&self, pin: ImageProviderChoice) -> (Routes, bool) {
        let configured = self.configured.lock().unwrap();
        let mut providers: Vec<Provider> = configured
            .providers
            .iter()
            .map(|(name, provider)| ((*name).to_owned(), Arc::clone(provider)))
            .chain(self.providers.iter().cloned())
            .filter(|(name, _)| web_photo::web_photo_tier(name).is_some())
            .collect();
        providers.sort_by_key(|(name, _)| web_photo::web_photo_order_key(name));
        let critics: Vec<_> = configured
            .critics
            .iter()
            .chain(&self.critics)
            .chain(
                configured
                    .pinned_openai
                    .iter()
                    .filter(|_| pin == ImageProviderChoice::OpenAi),
            )
            .filter(|critic| pin.allows(critic.service()))
            .cloned()
            .collect();
        let blocked_by_config = configured.reload_failed
            || configured.critic_disabled_by_env
            || configured.critic_init_failed
            || (critics.is_empty()
                && (!configured.critics.is_empty() || pin != ImageProviderChoice::Auto));
        (
            Routes {
                providers,
                critics,
                require_critic: blocked_by_config,
            },
            blocked_by_config,
        )
    }

    async fn request_web_photo(
        &self,
        query: &str,
        blocked_pii_names: &[String],
        pin: ImageProviderChoice,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WebPhotoAsset, WebPhotoFailure> {
        use SoundCreateFailure::*;
        if cancelled() {
            return Err(WebPhotoFailure::Cancelled);
        }
        let started = Instant::now();
        let (routes, blocked_by_config) = self.web_photo_routes(pin);
        if blocked_by_config {
            return Err(WebPhotoFailure::CriticFailed(VisualUnconfigured));
        }
        if routes.providers.is_empty() {
            return Err(WebPhotoFailure::SearchMiss(VisualUnconfigured));
        }
        // If a VisualCritic IS configured, never bypass it during a billing/quota pause.
        if !routes.critics.is_empty()
            && let Some(reason) = self.all_paused(routes.critics.iter().map(|c| c.service()))
        {
            return Err(WebPhotoFailure::CriticFailed(reason));
        }
        // Catalogs match on a subject, not a sentence. The critic still judges the full brief.
        let subject = web_photo::web_photo_subject(query);
        // INVARIANT: shortening can join words the brief kept apart, so check the result again.
        if !web_photo::is_visual_metadata_family_safe(&subject) {
            return Err(WebPhotoFailure::PolicyBlocked);
        }
        let hint = MediaFetchHint {
            search_query: Some(subject.clone()),
            web_photo_search: true,
            blocked_pii_names: blocked_pii_names.to_vec(),
            ..Default::default()
        };
        let mut failure: Option<SoundCreateFailure> = None;
        for (name, provider) in &routes.providers {
            if cancelled() {
                return Err(WebPhotoFailure::Cancelled);
            }
            let Some(tier) = web_photo::web_photo_tier(name) else {
                continue;
            };
            // Tier 2 (general web) is strictly fail-closed when no VisualCritic is configured
            // or all configured critics are paused/unavailable.
            if tier == WebPhotoTier::Tier2GeneralWeb {
                if routes.critics.is_empty() {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    log::warn!(
                        event = "canvas_photo_tier_skipped",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = "critic_unavailable",
                        elapsed_ms;
                        "Skipped Tier 2 general-web photo search without an active VisualCritic"
                    );
                    remember(&mut failure, VisualUnconfigured);
                    continue;
                }
                if let Some(paused_reason) =
                    self.all_paused(routes.critics.iter().map(|c| c.service()))
                {
                    return Err(WebPhotoFailure::CriticFailed(paused_reason));
                }
            }
            if !routes.critics.is_empty()
                && let Some(paused_reason) =
                    self.all_paused(routes.critics.iter().map(|c| c.service()))
            {
                return Err(WebPhotoFailure::CriticFailed(paused_reason));
            }
            let account = service(name);
            if self.paused(account).is_some() {
                remember(&mut failure, VisualUnavailable);
                continue;
            }
            let attempt_started = Instant::now();
            let result = provider
                .fetch_visual_planned(&subject, None, &hint, cancelled)
                .await
                .map_err(|err| SoundCreateFailure::visual(&err));
            if let Err(reason) = result {
                self.pause(account, reason);
            }
            if cancelled() {
                return Err(WebPhotoFailure::Cancelled);
            }
            let asset = match result {
                Ok(asset)
                    if !asset.generated
                        && asset.bytes.len() <= MAX_VISUAL_BODY_BYTES
                        && validate_visual_bytes(&asset.bytes).is_ok() =>
                {
                    asset
                }
                Ok(_) => {
                    remember(&mut failure, VisualRejected);
                    continue;
                }
                Err(Cancelled) => return Err(WebPhotoFailure::Cancelled),
                Err(PolicyBlocked) => {
                    let elapsed_ms = attempt_started.elapsed().as_millis() as u64;
                    log::warn!(
                        event = "canvas_photo_provider_failed",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = "unsafe_metadata",
                        elapsed_ms;
                        "Web photo provider blocked query by safety policy"
                    );
                    return Err(WebPhotoFailure::PolicyBlocked);
                }
                Err(reason) => {
                    let elapsed_ms = attempt_started.elapsed().as_millis() as u64;
                    log::info!(
                        event = "canvas_photo_provider_failed",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = reason.code(),
                        elapsed_ms;
                        "Web photo provider returned no usable candidate"
                    );
                    // Search-provider billing/quota limits pause that catalog for 15m but must
                    // NOT block graceful fallback to a healthy configured AI image account.
                    let recorded = if matches!(reason, VisualCreditsDepleted | VisualQuotaExceeded)
                    {
                        VisualUnavailable
                    } else {
                        reason
                    };
                    if recorded != VisualUnavailable || tier != WebPhotoTier::Tier1Curated {
                        remember(&mut failure, recorded);
                    }
                    continue;
                }
            };

            if routes.critics.is_empty() {
                // Only curated Tier 1 sources can reach here (Tier 2 was gated above).
                let elapsed_ms = started.elapsed().as_millis() as u64;
                log::info!(
                    event = "canvas_photo_search_ready",
                    source_tier = tier.as_str(),
                    provider = name.as_str(),
                    critic = "unconfigured_curated_only",
                    elapsed_ms;
                    "Selected curated Tier 1 web photo"
                );
                return Ok(WebPhotoAsset {
                    asset,
                    tier,
                    critic_reviewed: false,
                });
            }

            let verdict = self
                .review(
                    &routes.critics,
                    query,
                    None,
                    &asset.bytes,
                    blocked_pii_names,
                    cancelled,
                )
                .await;
            if cancelled() {
                return Err(WebPhotoFailure::Cancelled);
            }
            match verdict {
                Ok(Some(v)) if v.family_safe && v.subject_match => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    log::info!(
                        event = "canvas_photo_search_ready",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        critic = "approved",
                        elapsed_ms;
                        "Approved web photo via VisualCritic"
                    );
                    return Ok(WebPhotoAsset {
                        asset,
                        tier,
                        critic_reviewed: true,
                    });
                }
                Ok(Some(v)) if !v.family_safe => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    log::warn!(
                        event = "canvas_photo_critic_rejected",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = "critic_unsafe",
                        elapsed_ms;
                        "VisualCritic rejected web photo for child safety"
                    );
                    // Fail closed immediately on unsafe content; never escalate to Tier 2 or AI.
                    return Err(WebPhotoFailure::PolicyBlocked);
                }
                Ok(Some(_)) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    log::info!(
                        event = "canvas_photo_critic_rejected",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = "critic_mismatch",
                        elapsed_ms;
                        "VisualCritic rejected web photo for subject mismatch"
                    );
                    remember(&mut failure, VisualRejected);
                    continue;
                }
                Ok(None) => {
                    // Should not happen with non-empty critics; fail closed defensively.
                    return Err(WebPhotoFailure::CriticFailed(VisualRejected));
                }
                Err(Cancelled) => return Err(WebPhotoFailure::Cancelled),
                Err(PolicyBlocked) => return Err(WebPhotoFailure::PolicyBlocked),
                Err(reason) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    log::warn!(
                        event = "canvas_photo_critic_rejected",
                        source_tier = tier.as_str(),
                        provider = name.as_str(),
                        reject_reason = "critic_unavailable",
                        elapsed_ms;
                        "VisualCritic unavailable during web photo review (failing closed)"
                    );
                    return Err(WebPhotoFailure::CriticFailed(reason));
                }
            }
        }
        if cancelled() {
            return Err(WebPhotoFailure::Cancelled);
        }
        Err(WebPhotoFailure::SearchMiss(
            failure.unwrap_or(VisualUnavailable),
        ))
    }
}

#[async_trait]
impl VisualProvider for ChainedVisualProvider {
    fn reload_visual_config(&self) {
        let Some(source) = &self.source else { return };
        let mut configured = self.configured.lock().unwrap();
        let next = source.load().unwrap_or_else(|_| {
            log::warn!(event = "visual_reload_failed"; "Disabled unreadable image provider configuration");
            ConfiguredVisuals {
                requires_critic: true,
                reload_failed: true,
                ..Default::default()
            }
        });
        if configured.account_ids != next.account_ids {
            self.revision.fetch_add(1, Ordering::AcqRel);
            let mut pauses = self.cooldowns.lock().unwrap();
            for (index, name) in ["gemini", "openai-images", "pexels", "brave-images"]
                .into_iter()
                .enumerate()
            {
                if configured.account_ids[index].is_some()
                    && next.account_ids[index].is_some()
                    && configured.account_ids[index] != next.account_ids[index]
                {
                    pauses.remove(name);
                }
            }
        }
        *configured = next;
    }

    fn credits_paused(&self) -> bool {
        self.blocked(&self.routes(&MediaFetchHint::default(), (self.selection)()))
            == Some(SoundCreateFailure::VisualCreditsDepleted)
    }

    fn planning_paused(&self) -> bool {
        self.cooldowns
            .lock()
            .unwrap()
            .iter()
            .any(|(account, (until, _))| {
                !web_photo::is_transient_canvas_only_provider(account) && Instant::now() < *until
            })
    }

    async fn fetch_generated_visual(
        &self,
        prompt: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        let prompt = crate::policy::sanitize_for_cloud_visual(prompt, blocked_pii_names)
            .map_err(|_| SoundCreateFailure::PolicyBlocked.code())?;
        let hint = MediaFetchHint {
            generation_prompt: Some(prompt.clone()),
            prefer_generated: true,
            require_generated: true,
            blocked_pii_names: blocked_pii_names.to_vec(),
            ..Default::default()
        };
        self.fetch_visual_planned(&prompt, None, &hint, cancelled)
            .await
    }

    async fn fetch_web_photo(
        &self,
        query: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WebPhotoAsset, WebPhotoFailure> {
        let safe_query = crate::policy::sanitize_for_cloud_visual(query, blocked_pii_names)
            .map_err(|_| WebPhotoFailure::PolicyBlocked)?;
        if !web_photo::is_visual_metadata_family_safe(&safe_query) {
            return Err(WebPhotoFailure::PolicyBlocked);
        }
        let revision = self.revision.load(Ordering::Acquire);
        let pin = (self.selection)();
        let stop = || cancelled() || self.revision.load(Ordering::Acquire) != revision;
        let operation = async {
            let _guard = self.issuance.lock().await;
            if (self.selection)() != pin {
                return Err(WebPhotoFailure::Cancelled);
            }
            self.request_web_photo(&safe_query, blocked_pii_names, pin, &stop)
                .await
        };
        let result = tokio::select! {
            biased;
            _ = wait_for_media_cancellation(&stop) => Err(WebPhotoFailure::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(16), operation) =>
                result.unwrap_or(Err(WebPhotoFailure::SearchMiss(SoundCreateFailure::TimedOut))),
        };
        if stop() {
            return Err(WebPhotoFailure::Cancelled);
        }
        result
    }

    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_for_job(subject, qualifier, &|| false)
            .await
    }

    async fn fetch_visual_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_planned(subject, qualifier, &MediaFetchHint::default(), cancelled)
            .await
    }

    async fn fetch_visual_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        let revision = self.revision.load(Ordering::Acquire);
        let pin = (self.selection)();
        let stop = || cancelled() || self.revision.load(Ordering::Acquire) != revision;
        let operation = async {
            let _guard = self.issuance.lock().await;
            // A queued prompt may not be forwarded to an account selected later.
            if (self.selection)() != pin {
                return Err("cancelled".into());
            }
            self.request(subject, qualifier, hint, pin, &stop).await
        };
        let result = tokio::select! {
            biased;
            _ = wait_for_media_cancellation(&stop) => Err("cancelled".into()),
            result = tokio::time::timeout(Duration::from_secs(80), operation) =>
                result.unwrap_or_else(|_| Err(SoundCreateFailure::TimedOut.code().into())),
        };
        check_media_cancelled(&stop)?;
        result
    }
}
