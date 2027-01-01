// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adk_core::async_trait;
use serde::{Deserialize, Serialize};

use super::agent_turn::detect_language;
use super::home::{HomeCacheState, SceneSelection};
use crate::ambient::AmbientController;
use crate::calendar_ical::CalendarService;
use crate::canvas::CanvasService;
use crate::character::CharacterCatalog;
use crate::character_pipeline::CharacterPipeline;
use crate::events::QuackEventBus;
use crate::family_link::FamilyLinkService;
use crate::jobs::JobRegistry;
use crate::music::MusicService;
use crate::pack_index::{PackIndex, PackRecord, multilingual_aliases_for};
use crate::policy::{ApprovalSource, HardwareApprovalStore, McpClientScope, SafetyConfig};
use crate::prompt::{HouseholdMemory, PromptAssembler};
use crate::screensaver::ScreensaverService;
use crate::session::SessionManager;
use crate::sounds_pipeline::SoundsPipeline;
use crate::state::{
    AlarmToolBackend, DisplayOrientationSnapshot, HomeAdapter, LocaleConfig, SettingsStore,
    SoundPackEntry, SoundsCatalog, TimerStore, WakeToolBackend, normalize_lang_tag,
};
use crate::system2::{System2Config, System2Router};
use crate::trace::TraceStore;
use crate::voice_inbox::VoiceInbox;
use crate::weather::WeatherService;
use crate::web_search::WebSearchService;
use crate::youtube::YouTubeService;


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeakerVolumeAction {
    SetPercent(u8),
    AdjustLevels(i8),
    Mute,
    Unmute,
    Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeakerVolumeState {
    pub percent: u8,
    pub muted: bool,
}

pub type SpeakerVolumeReply = tokio::sync::oneshot::Sender<Result<SpeakerVolumeState, String>>;
pub(super) type SpeakerVolumeHandler = dyn Fn(SpeakerVolumeAction, SpeakerVolumeReply) -> Result<(), String>
    + Send + Sync;

/// Shared runtime services backing every Quack tool.
pub struct RuntimeContext {
    pub data_dir: PathBuf,
    pub settings: Arc<SettingsStore>,
    pub timers: Arc<TimerStore>,
    pub sounds: Arc<SoundsCatalog>,
    pub ambient: Arc<AmbientController>,
    pub pack_index: Arc<PackIndex>,
    pub voice_prefetch: Arc<crate::voice::prefetch::PausePartialPrefetcher>,
    pub sound_requests: crate::sound_requests::SoundRequests,
    pub sounds_pipeline: Arc<SoundsPipeline>,
    pub characters: Arc<CharacterCatalog>,
    pub character_pipeline: Arc<CharacterPipeline>,
    pub jobs: Arc<JobRegistry>,
    pub system2: Arc<System2Router>,
    pub voice_inbox: Arc<VoiceInbox>,
    pub canvas: Arc<CanvasService>,
    pub youtube: Arc<YouTubeService>,
    pub youtube_policy: Arc<crate::youtube_policy::YouTubePolicyStore>,
    pub youtube_history: Arc<crate::youtube_policy::YouTubeHistoryStore>,
    pub music: Arc<MusicService>,
    pub pinned_music: Arc<crate::music_pinned::PinnedAudioCache>,
    pub calendar: Arc<CalendarService>,
    pub screensaver: Arc<ScreensaverService>,
    pub family_link: Arc<FamilyLinkService>,
    pub events: Arc<QuackEventBus>,
    pub weather: Arc<WeatherService>,
    pub web_search: Arc<WebSearchService>,
    pub cameras: Arc<Mutex<crate::cameras::CamerasState>>,
    pub camera_aggregator: Arc<std::sync::RwLock<Option<Arc<crate::cameras::CameraAggregator>>>>,
    pub(super) speaker_volume: std::sync::RwLock<Option<Arc<SpeakerVolumeHandler>>>,
    pub(super) wake_backend: std::sync::RwLock<Option<Arc<dyn WakeToolBackend>>>,
    pub(super) alarm_backend: std::sync::RwLock<Option<Arc<dyn AlarmToolBackend>>>,
    pub(super) standalone_alarms_lock: Mutex<()>,
    pub(super) home: std::sync::RwLock<Option<Arc<dyn HomeAdapter>>>,
    pub home_refresh: tokio::sync::Notify,
    pub(super) home_refresh_failed: std::sync::atomic::AtomicBool,
    pub(super) home_config_generation: AtomicU64,
    pub(super) allow_loopback_http: bool,
    pub safety: Arc<Mutex<SafetyConfig>>,
    pub mcp_scope: Arc<Mutex<McpClientScope>>,
    pub hardware_approvals: Arc<HardwareApprovalStore>,
    pub second_opinion: Arc<std::sync::RwLock<Option<Arc<crate::decisions::DecisionSelector>>>>,
    pub sessions: Arc<SessionManager>,
    pub traces: Arc<TraceStore>,
    pub wake_telemetry: Arc<crate::trace::WakeTelemetryStore>,
    pub device_logs: Arc<crate::device_log::DeviceLogStore>,
    pub wake_arbitration: Arc<crate::mobile_priority::WakeArbitrationTracker>,
    pub api_usage: Arc<crate::api_usage::ApiUsageStore>,
    pub memory: Arc<HouseholdMemory>,
    pub voice_memory: Arc<crate::voice_memory::VoiceMemory>,
    pub prompts: Arc<PromptAssembler>,
    /// Runtime locale configuration (`[quack.locale]`).
    pub(super) locale: std::sync::RwLock<LocaleConfig>,
    /// Optional room name where this unit is placed (from `[quack] room`).
    pub room: Option<String>,
    /// When true, `sounds.play` requires real media files on disk (never plays synthetic stubs).
    pub(super) strict_disk_packs: AtomicBool,
    /// A governed media stop is pending for playback owned by the appliance bridge.
    pub(super) media_stop_requested: AtomicBool,
    /// Symmetric single-stop rendezvous between `music.play` and UI `project_music` so a local
    /// music start stops YouTube at most once across either ordering.
    pub(super) music_youtube_stop: Mutex<Option<(u64, Option<u64>, bool)>>,
    /// Serializes sound presentation commits (`commit_sound_over_youtube_opt`) against
    /// navigation/close/stop fences (`app.open`, `sounds.close`, `media.stop`) so a superseded
    /// async remix can never interleave and overwrite `active_app` or stop media after navigation.
    pub(super) sound_surface_lock: Mutex<()>,
    /// `turn_id` on which `conversation.end` was most recently invoked.
    pub(super) conversation_ended_turn_id: AtomicU64,
    /// Last successful Home entity listing and failure backoff timestamp.
    pub(super) home_cache: Mutex<HomeCacheState>,
    pub(super) home_action_version: AtomicU64,
    /// Separate monotonic counter for external push updates (HA WS / Keel SSE) so UI redraws
    /// advance immediately without starving or discarding in-flight full listings.
    pub(super) home_external_version: AtomicU64,
    /// Entity IDs whose `SafetyConfig::ha_entity_metadata` was pre-seeded by operator config
    /// before runtime startup (never overwritten by provider polls, while provider-discovered
    /// entries refresh cleanly on every listing).
    pub(super) operator_home_metadata_keys: HashSet<String>,
    pub(super) scene_command: Mutex<()>,
    pub(super) scene_selection: Mutex<SceneSelection>,
    pub(super) home_recent: Mutex<std::collections::VecDeque<String>>,
    /// Live runtime display orientation telemetry updated by the UI/board layer.
    pub(super) orientation_status: std::sync::RwLock<DisplayOrientationSnapshot>,
    /// Live non-personal UI surface metadata observed from Slint (Sounds Library filters,
    /// AirPlay mirroring status, Weather detail drawer) for `# Live Device State` and silent deltas.
    pub(super) live_surface_state: Mutex<LiveScreenSurfaceState>,
    /// Monotonic generation bumped on every Screen Eyes surface/overlay transition so async
    /// frame decoders revalidate authorization before transmitting.
    pub(super) screen_surface_gen: std::sync::atomic::AtomicU64,
    /// Static `quack.toml` System 2 base config preserved for zero-restart `reload_system2_from_disk`.
    pub(super) system2_base_config: System2Config,
    /// Default Gemini API key env var name used for System 2 fallback resolution.
    pub(super) default_gemini_api_key_env: String,
    /// Live runtime voice provider telemetry surfaced to Companion (`active_voice_backend`, cooldowns).
    pub(super) voice_runtime_status: std::sync::RwLock<VoiceRuntimeStatus>,
    /// Hook wired by Companion server to mark UI dirty and schedule Flock sync after MCP AI edits.
    pub(super) ai_flock_sync_hook: std::sync::RwLock<Option<Arc<dyn Fn(bool) + Send + Sync>>>,
}

/// Live runtime voice provider health & cooldown telemetry exposed in Companion `GET /api/state`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceRuntimeStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    /// Active provider cooldown deadlines (`provider_id -> unix_epoch_secs`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cooldowns_until: BTreeMap<String, u64>,
}

/// Live non-personal UI surface metadata mirrored from Slint into `QuackRuntime`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveScreenSurfaceState {
    pub observed: Option<crate::screen_context::ScreenObservation>,
    pub sounds_library_filter: Option<String>,
    pub sounds_library_visible_ids: Vec<String>,
    pub sounds_library_packs_revision: Option<u64>,
    pub sounds_library_query: Option<crate::pack_index::PackLibraryQuery>,
    pub mirror_active: bool,
    pub mirror_source: Option<String>,
}

/// Authoritative composite token capturing every live state that can affect Screen Eyes
/// privacy authorization (`settings.revision`, `active_app`, `focus_mode`, `screensaver_active`,
/// `mirror_active`, `cameras_open`, `surface_gen`, `sounds_packs_revision`, `active_sound_key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenEyeSurfaceToken {
    pub settings_revision: u64,
    pub active_app: String,
    pub focus_mode: crate::state::FocusMode,
    pub screensaver_active: bool,
    pub mirror_active: bool,
    pub cameras_open: bool,
    pub surface_gen: u64,
    pub sounds_packs_revision: u64,
    pub active_sound_key: Option<(String, usize)>,
}


#[async_trait]
impl crate::canvas::picture::PictureSource for std::sync::Weak<RuntimeContext> {
    async fn render(
        &self,
        brief: &str,
        mode: crate::canvas::picture::PictureMode,
        cancel: &AtomicBool,
    ) -> Result<crate::canvas::picture::RenderedPicture, crate::sounds_pipeline::SoundCreateFailure>
    {
        use crate::canvas::picture::{PictureMode, PictureSourceTier, RenderedPicture};
        use crate::sounds_pipeline::SoundCreateFailure;
        let ctx = self.upgrade().ok_or(SoundCreateFailure::Cancelled)?;
        let terms = ctx.private_visual_terms();
        let pipeline = Arc::clone(&ctx.sounds_pipeline);
        drop(ctx);
        match mode {
            PictureMode::Photo => {
                pipeline
                    .search_web_photo_or_generate(brief, &terms, &|| cancel.load(Ordering::Acquire))
                    .await
            }
            PictureMode::Drawing => {
                let picture = pipeline
                    .generate_image(brief, &terms, &|| cancel.load(Ordering::Acquire))
                    .await?;
                Ok(RenderedPicture {
                    bytes: picture.bytes,
                    source_tier: PictureSourceTier::AiGenerated,
                    critic_reviewed: true,
                })
            }
        }
    }
}

impl RuntimeContext {
    pub(crate) fn private_visual_terms(&self) -> Vec<String> {
        let peers = self.family_link.list_peers_redacted();
        self.room
            .iter()
            .cloned()
            .chain(std::iter::once(self.family_link.unit_name()))
            .chain(peers.into_iter().map(|p| p.name))
            .filter(|value| !value.trim().is_empty())
            .collect()
    }


    pub fn scene_selection(&self) -> SceneSelection {
        self.scene_selection.lock().unwrap().clone()
    }

    /// Register the appliance queue sender. The handler enqueues synchronously and the core
    /// replies after reading the applied state. Closed reply channels indicate cancellation.
    pub fn set_speaker_volume_handler(
        &self,
        handler: impl Fn(SpeakerVolumeAction, SpeakerVolumeReply) -> Result<(), String>
            + Send + Sync + 'static,
    ) {
        *self.speaker_volume.write().unwrap() = Some(Arc::new(handler));
    }

    pub fn orientation_snapshot(&self) -> DisplayOrientationSnapshot {
        self.orientation_status.read().unwrap().clone()
    }

    pub fn set_orientation_snapshot(&self, snap: DisplayOrientationSnapshot) {
        *self.orientation_status.write().unwrap() = snap;
    }

    /// Replace the active [`McpClientScope`] governing `CallerPrincipal::ExternalMcp`.
    pub fn set_mcp_scope(&self, scope: McpClientScope) {
        *self.mcp_scope.lock().unwrap() = scope;
    }

    /// Snapshot the active [`McpClientScope`] governing `CallerPrincipal::ExternalMcp`.
    pub fn mcp_scope(&self) -> McpClientScope {
        self.mcp_scope.lock().unwrap().clone()
    }

    /// Mint a single-use hardware/Owner-Companion approval token for a risky `ExternalMcp` tool.
    /// Rejects [`ApprovalSource::SpokenVoice`] unconditionally.
    pub fn grant_hardware_approval(
        &self,
        source: ApprovalSource,
        tool_name: &str,
        ttl: Duration,
    ) -> Result<String, &'static str> {
        self.hardware_approvals.grant(source, tool_name, ttl)
    }

    /// Enable or disable the optional asymmetric local `SecondOpinion` veto on `ExternalMcp` writes.
    pub fn set_second_opinion(
        &self,
        selector: Option<Arc<crate::decisions::DecisionSelector>>,
    ) {
        if let Ok(mut slot) = self.second_opinion.write() {
            *slot = selector;
        }
    }


    pub fn locale(&self) -> LocaleConfig {
        self.locale.read().unwrap().clone()
    }

    pub fn set_locale(&self, locale: LocaleConfig) {
        *self.locale.write().unwrap() = locale.normalized();
    }

    pub fn language_for_transcript(&self, transcript: &str) -> String {
        self.language_for_transcript_with_hint(transcript, None)
    }

    pub fn language_for_transcript_with_hint(
        &self,
        transcript: &str,
        wake_hint: Option<&str>,
    ) -> String {
        let locale = self.locale();
        if locale.follow_spoken_language && !transcript.trim().is_empty() {
            let lang = detect_language(transcript);
            if locale.spoken_languages.contains(&lang) {
                return lang;
            }
        }
        if let Some(hint) = wake_hint.map(normalize_lang_tag).filter(|h| !h.is_empty())
            && locale.spoken_languages.contains(&hint)
        {
            return hint;
        }
        locale.ui_language
    }

    pub fn attach_wake_backend(&self, backend: Arc<dyn WakeToolBackend>) {
        *self.wake_backend.write().unwrap() = Some(backend);
    }

    pub fn wake_backend(&self) -> Option<Arc<dyn WakeToolBackend>> {
        self.wake_backend.read().unwrap().clone()
    }

    pub fn attach_alarm_backend(&self, backend: Arc<dyn AlarmToolBackend>) {
        *self.alarm_backend.write().unwrap() = Some(backend);
    }

    pub fn alarm_backend(&self) -> Option<Arc<dyn AlarmToolBackend>> {
        self.alarm_backend.read().unwrap().clone()
    }

    pub fn request_media_stop(&self) {
        self.media_stop_requested.store(true, Ordering::Release);
    }

    pub fn take_media_stop_requested(&self) -> bool {
        self.media_stop_requested.swap(false, Ordering::AcqRel)
    }

    pub fn stop_youtube_once_for_music_epoch(
        &self,
        music_epoch: u64,
        expected_stop_fence: u64,
    ) -> Option<u64> {
        self.stop_youtube_once_for_music_epoch_and_run(music_epoch, expected_stop_fence, || ())
            .0
    }

    pub(super) fn stop_youtube_once_for_music_epoch_and_run(
        &self,
        music_epoch: u64,
        expected_stop_fence: u64,
        on_still_active: impl FnOnce(),
    ) -> (Option<u64>, bool) {
        let mut guard = self.music_youtube_stop.lock().unwrap();
        if self.music.stop_fence_epoch() != expected_stop_fence
            || self.music.playback_session_epoch() != music_epoch
        {
            return (None, false);
        }
        let already_stopped = guard.is_some_and(|(ep, _, _)| ep >= music_epoch);
        let mut new_stop_rev = None;
        let mut still_active = false;
        let _ = self.youtube.stop_if_current(|commit| {
            self.music
                .with_session_locked_if_current(music_epoch, expected_stop_fence, || {
                    if !already_stopped {
                        commit();
                        let yt_stop_rev = self.youtube.stop_revision();
                        new_stop_rev = Some(yt_stop_rev);
                        *guard = Some((music_epoch, Some(yt_stop_rev), false));
                    }
                    still_active = true;
                    on_still_active();
                });
        });
        (new_stop_rev, still_active)
    }

    /// Stop YouTube playback, ambient, and local music atomically under `YouTubeService::playback`
    /// only when `publish` succeeds, eliminating any window where an older `youtube.play` lookup
    /// can observe the pre-stop revision and silence the newly published sound presentation.
    pub(super) fn commit_sound_over_youtube<T, E>(
        &self,
        set_active_app: bool,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.commit_sound_over_youtube_opt(set_active_app, || publish().map(Some))
            .map(|opt| opt.expect("unconditional commit_sound_over_youtube returns Some"))
    }

    /// Atomically fence presentations and stop competing Sound Pack, Ambient, YouTube, and local
    /// Music playback under `sound_surface_lock` without closing an active Canvas/game session.
    pub fn stop_competing_media_preserving_canvas(&self) -> (bool, bool, bool, bool) {
        let _surface_guard = self.sound_surface_lock.lock().unwrap();
        let _ = self.sessions.begin_presentation();
        (
            self.sounds.stop(),
            self.ambient.stop(),
            self.youtube.stop(),
            self.music.stop_local(),
        )
    }

    /// Take back one Sound Pack that will not play after all, and show where it was asked from.
    /// A newer choice stays untouched.
    pub fn withdraw_sound(&self, presentation_id: u64) -> bool {
        let _surface_guard = self.sound_surface_lock.lock().unwrap();
        if self.sounds.active().is_none_or(|sound| sound.presentation_id != presentation_id) {
            return false;
        }
        let (_, parent) = self.sounds.close();
        let _ = self.ambient.stop_if_owner(presentation_id);
        let _ = self.settings.set_active_app(if parent == "sounds" { "sounds" } else { "clock" });
        true
    }

    /// Atomically fence presentations, stop active Sound Pack playback, and tear down any
    /// Sound Pack-owned ambient bed under `sound_surface_lock` (used by the offline Stop word).
    pub fn stop_sound_for_offline_stop_word(&self) {
        let _surface_guard = self.sound_surface_lock.lock().unwrap();
        let _ = self.sessions.begin_presentation();
        let active_pid = self.sounds.active().map(|p| p.presentation_id);
        let _ = self.sounds.stop();
        if let Some(pid) = active_pid {
            let _ = self.ambient.stop_if_owner(pid);
        }
    }

    /// Like `commit_sound_over_youtube`, but only commits side effects (stopping YouTube,
    /// ambient, music, and setting `active_app = "sounds"`) when `publish()` returns `Ok(Some(_))`.
    pub(super) fn commit_sound_over_youtube_opt<T, E>(
        &self,
        set_active_app: bool,
        publish: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let _surface_guard = self.sound_surface_lock.lock().unwrap();
        let mut outcome = None;
        let _ = self.youtube.stop_if_current(|commit_yt| {
            let res = publish();
            if matches!(res, Ok(Some(_))) {
                commit_yt();
                let _ = self.ambient.stop();
                let _ = self.music.stop_local();
                if set_active_app {
                    let _ = self.settings.set_active_app("sounds");
                }
            }
            outcome = Some(res);
        });
        outcome.expect("stop_if_current always invokes closure")
    }

    pub fn reconcile_music_youtube_stop_for_epoch(
        &self,
        music_epoch: u64,
        expected_stop_fence: u64,
        stop_now_if_current: impl FnOnce(u64, u64) -> Option<u64>,
        reconcile_idle: impl FnOnce(u64) -> u64,
    ) -> Option<u64> {
        let mut guard = self.music_youtube_stop.lock().unwrap();
        if self.music.stop_fence_epoch() != expected_stop_fence
            || self.music.playback_session_epoch() != music_epoch
        {
            return None;
        }
        match *guard {
            Some((ep, Some(yt_stop_rev), false)) if ep == music_epoch => {
                *guard = Some((music_epoch, Some(yt_stop_rev), true));
                drop(guard);
                Some(reconcile_idle(yt_stop_rev))
            }
            Some((ep, _, true)) if ep >= music_epoch => None,
            _ => {
                // Keep `music_youtube_stop` held across `stop_now_if_current` (canonical order:
                // `music_youtube_stop -> L1 -> L2 -> L3 -> leaves`) so a concurrent `music.play`
                // cannot observe an uncommitted claim, skip its own stop, and let UI `StopNow`
                // advance `stop_revision` beneath the next touch tap.
                if let Some(yt_stop_rev) = stop_now_if_current(music_epoch, expected_stop_fence) {
                    *guard = Some((music_epoch, Some(yt_stop_rev), true));
                    Some(yt_stop_rev)
                } else {
                    None
                }
            }
        }
    }

    pub fn strict_disk_packs(&self) -> bool {
        self.strict_disk_packs.load(Ordering::Acquire)
    }

    pub fn set_strict_disk_packs(&self, strict: bool) {
        self.strict_disk_packs.store(strict, Ordering::Release);
    }

    /// Clear any saved Gemini Live session-resumption token so the next wake/Talk session
    /// starts completely fresh with zero stale context bleed.
    pub fn clear_resume_token(&self) {
        self.sessions.clear_resume_token();
    }

    /// Retrieve the active non-empty session resumption token, if any.
    pub fn effective_resume_token(&self) -> Option<String> {
        self.sessions
            .resume_token()
            .filter(|tok| !tok.trim().is_empty())
    }

    /// Record that `conversation.end` closed the current conversation turn (clearing resume token).
    pub fn mark_conversation_ended(&self) -> u64 {
        self.mark_conversation_ended_with_options(false)
    }

    /// Record that `conversation.end` closed the current conversation turn, optionally preserving
    /// the saved session `resume_token` (used for silent `not_addressed` step-back).
    pub fn mark_conversation_ended_with_options(&self, preserve_resume: bool) -> u64 {
        let tid = self.sessions.end_conversation(preserve_resume);
        self.conversation_ended_turn_id
            .store(tid.max(1), Ordering::Release);
        tid
    }

    /// True if `conversation.end` was called for `turn_id` (or a newer turn).
    pub fn is_conversation_ended(&self, turn_id: u64) -> bool {
        let ended = self.conversation_ended_turn_id.load(Ordering::Acquire);
        (ended != 0 && ended >= turn_id) || self.sessions.is_conversation_ended(turn_id)
    }

    /// True if `conversation.end` closed `turn_id` with `preserve_resume = true` (`not_addressed`).
    pub fn conversation_ended_preserves_resume(&self, turn_id: u64) -> bool {
        self.sessions.conversation_ended_preserves_resume(turn_id)
    }

    /// Reconcile SQLite `pack_index` and in-memory `sounds` catalog against real files in
    /// `packs_dir`, purging phantom/stale DB rows and enabling strict on-disk playback checks.
    pub fn reconcile_sound_packs(&self, packs_dir: &Path) -> Result<Vec<String>, String> {
        let purged = self.pack_index.reconcile_disk(packs_dir)?;
        for existing in self.sounds.list_packs() {
            if !existing.has_media_on_disk() {
                self.sounds.remove_pack(&existing.id);
            }
        }
        if let Ok(rd) = std::fs::read_dir(packs_dir) {
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| !n.starts_with('.') && n != "staging" && n != "archive")
                })
                .collect();
            dirs.sort();
            for dir in dirs {
                if let Ok(mut entry) = SoundPackEntry::from_pack_dir(&dir) {
                    let existing_row = self.pack_index.get(&entry.id)?;
                    let (def_en, def_he, def_ru) = multilingual_aliases_for(&entry.subject);
                    let toml_meta = std::fs::read_to_string(dir.join("pack.toml"))
                        .ok()
                        .and_then(|raw| toml::from_str::<crate::state::SoundPackTomlManifest>(&raw).ok());
                    let merge_aliases = |lang: &str, fallback: String, existing: Option<&str>| -> String {
                        let mut terms: Vec<String> = toml_meta
                            .as_ref()
                            .and_then(|m| m.aliases.get(lang))
                            .cloned()
                            .unwrap_or_default();
                        if let Some(t) = entry.titles.get(lang)
                            && !t.trim().is_empty()
                            && !terms.iter().any(|x| x.eq_ignore_ascii_case(t))
                        {
                            terms.push(t.clone());
                        }
                        if terms.is_empty()
                            && let Some(prev) = existing.map(str::trim).filter(|s| !s.is_empty())
                        {
                            return prev.to_string();
                        }
                        if terms.is_empty() {
                            return fallback;
                        }
                        if lang == "en" {
                            let spaced = entry.id.replace(['-', '_'], " ");
                            if !terms.iter().any(|x| x.eq_ignore_ascii_case(&spaced)) {
                                terms.push(spaced);
                            }
                        }
                        terms.join(", ")
                    };
                    let aliases_en = merge_aliases(
                        "en",
                        def_en,
                        existing_row.as_ref().map(|r| r.aliases_en.as_str()),
                    );
                    let aliases_he = merge_aliases(
                        "he",
                        def_he,
                        existing_row.as_ref().map(|r| r.aliases_he.as_str()),
                    );
                    let aliases_ru = merge_aliases(
                        "ru",
                        def_ru,
                        existing_row.as_ref().map(|r| r.aliases_ru.as_str()),
                    );
                    if let Some(row) = &existing_row {
                        entry.pinned = row.pinned;
                    }
                    let mut variant_labels_vec: Vec<String> = Vec::new();
                    for lbl in entry
                        .images
                        .iter()
                        .filter_map(|i| i.variant_label.as_deref().map(str::trim))
                        .filter(|s| !s.is_empty())
                    {
                        if !variant_labels_vec.iter().any(|x| x.eq_ignore_ascii_case(lbl)) {
                            variant_labels_vec.push(lbl.to_string());
                        }
                    }
                    let variant_labels = variant_labels_vec.join(", ");
                    let mut tags_vec = entry.tags.clone();
                    for lbl in &variant_labels_vec {
                        if !tags_vec.iter().any(|t| t.eq_ignore_ascii_case(lbl)) {
                            tags_vec.push(lbl.clone());
                        }
                    }
                    let tags = if !tags_vec.is_empty() {
                        tags_vec.join(", ")
                    } else {
                        existing_row
                            .as_ref()
                            .map(|r| r.tags.clone())
                            .unwrap_or_default()
                    };
                    let category = entry
                        .category
                        .as_deref()
                        .map(crate::state::normalize_pack_category)
                        .or_else(|| {
                            existing_row
                                .as_ref()
                                .map(|r| r.category.as_str())
                                .filter(|c| !c.trim().is_empty())
                                .map(crate::state::normalize_pack_category)
                        })
                        .unwrap_or("everyday")
                        .to_string();
                    let duration_ms = entry
                        .takes
                        .iter()
                        .map(|t| t.duration_ms)
                        .find(|&d| d > 0)
                        .or_else(|| existing_row.as_ref().map(|r| r.duration_ms))
                        .unwrap_or(0);
                    let created_at_unix = existing_row
                        .as_ref()
                        .map(|r| r.created_at_unix)
                        .filter(|&ts| ts > 0)
                        .or_else(|| {
                            std::fs::metadata(&dir)
                                .and_then(|m| m.modified())
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                        })
                        .unwrap_or(0);
                    self.pack_index.upsert(&PackRecord {
                        canonical_id: entry.id.clone(),
                        subject: entry.subject.clone(),
                        title: entry.title.clone(),
                        aliases_en,
                        aliases_he,
                        aliases_ru,
                        qualifier: entry.qualifier.clone().unwrap_or_default(),
                        tags,
                        category,
                        duration_ms,
                        play_count: existing_row.as_ref().map(|r| r.play_count).unwrap_or(0),
                        created_at_unix,
                        variant_labels,
                        generated: entry.generated,
                        pinned: entry.pinned,
                        size_bytes: existing_row.as_ref().map(|r| r.size_bytes).unwrap_or(0),
                        last_played_at: existing_row.as_ref().map(|r| r.last_played_at).unwrap_or(1),
                        local_path: Some(dir.display().to_string()),
                        thumb_path: entry
                            .images
                            .first()
                            .and_then(|i| i.thumb_path.clone()),
                        archive_uri: existing_row.and_then(|r| r.archive_uri),
                        sha256: String::new(),
                        visual_format: Path::new(&entry.visual_path)
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("jpeg")
                            .to_string(),
                        audio_format: entry
                            .takes
                            .first()
                            .and_then(|t| Path::new(&t.path).extension().and_then(|e| e.to_str()))
                            .unwrap_or("wav")
                            .to_string(),
                    })?;
                    self.sounds.register_pack(entry);
                }
            }
        }
        self.set_strict_disk_packs(true);
        Ok(purged)
    }

    pub fn allow_loopback_http(&self) -> bool {
        self.allow_loopback_http
    }

}
