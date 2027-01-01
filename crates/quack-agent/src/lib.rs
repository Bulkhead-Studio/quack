// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Project Quack pure-Rust voice agent, unified tool registry, MCP server, Character catalog,
//! SQLite FTS5 Pack index, and Sounds Pack pipeline.
//!
//! Built on cherry-picked modular `adk-rust 2.3.0` crates (`adk-core`, `adk-tool`,
//! `adk-plugin`) with zero WebRTC/LiveKit/Opus bloat.

pub mod ai_auth_store;
pub mod ai_config;
pub mod ambient;
pub mod api_usage;
pub mod asr_filter;
pub mod backup;
pub mod board;
pub mod calendar_ical;
pub mod cameras;
pub mod cameras_providers;
pub mod canvas;
pub mod canvas_templates;
pub mod character;
pub mod character_pipeline;
pub mod cloud_media;
pub mod codex_auth;
pub mod companion;
pub mod decisions;
pub mod device_log;
pub mod duplex;
pub mod eval;
pub mod events;
pub mod family_link;
pub mod health;
pub mod home_ha;
pub mod home_keel;
pub mod home_multi;
pub mod jobs;
pub mod lyrics;
pub mod mcp_server;
pub mod memory_eval;
pub mod mobile_priority;
pub mod music;
pub mod music_cache;
pub mod music_pinned;
pub mod notebook;
pub mod pack_index;
pub mod policy;
mod private_voice_grant;
pub mod prompt;
pub mod screen_context;
pub mod screensaver;
pub mod security;
pub mod session;
pub mod sound_requests;
mod sound_source;
pub mod sounds_pipeline;
pub mod speaker_profiles;
pub mod state;
pub mod stock_packs;
pub mod system2;
pub mod tools;
pub mod trace;
pub mod voice;
pub mod voice_facade;
pub mod voice_inbox;
pub mod voice_memory;
pub mod voice_modular;
pub mod voice_openai_codex;
pub mod voice_openai_realtime;
pub mod voice_replay;
pub mod voice_xai_grok;
pub mod weather;
pub mod web_search;
pub mod xai_auth;
pub mod youtube;
pub mod youtube_enrichment;
pub mod youtube_policy;

pub use ai_auth_store::FlockRefreshOutcome;
pub use ai_config::{
    AI_CONFIG_FILE, AiServerCapabilities, AiServerProbeResult, DiscoveredAiModel,
    LocalModularVoiceConfig, LocalRealtimeVoiceConfig, LocalServerProfile, RecommendedAiModels,
    RuntimeAiConfig, RuntimeSystem2Config, System2RoleOverride, ai_config_path,
    load_ai_config_readonly, merge_flock_ai_config, probe_ai_server, save_ai_config,
    update_ai_config,
};
pub use ambient::{
    AmbientController, AmbientPlaybackBackend, AmbientPreset, AmbientSessionState, SleepTarget,
    SleepTimerAction, match_ambient_preset, night_fallback_preset,
};
pub use api_usage::{
    API_USAGE_FILE, ApiUsageEvent, ApiUsageStore, ApiUsageSummary, DEFAULT_BUDGET_RESET_DAY,
    MODEL_PRICING, ModelPricing, ModelUsageStats, PRICING_ESTIMATE_NOTE, TurnTokenUsage,
    UsageModality, UsageTotalsSummary, billing_cycle_bounds, estimate_event_cost_usd,
    lookup_model_pricing, validate_budget_reset_day, validate_monthly_budget_usd,
};
pub use asr_filter::{AsrFilterOutcome, classify_input_transcript, sanitize_input_transcript};
pub use backup::{
    BackupOptions, BackupStatus, ExportedBackup, RecoveryKeyReveal, RestoreSummary,
    RotateRecoveryKeyError,
};
pub use calendar_ical::{CalendarEvent, CalendarService, NextCalendarEvent, next_event, parse_ics};
pub use canvas::{
    BUILTIN_DUCK_STORY_ID, BUILTIN_GUESS_SOUND_ID, BUILTIN_SOUND_MEMORY_ID, CanvasGenerator,
    CanvasLibraryItem, CanvasPackIndex, CanvasPackRecord, CanvasService, CanvasSessionSnapshot,
    CanvasShowRequest, CanvasVoiceSink, FixtureCanvasGenerator, PictureMode, canvas_tools,
};
pub use canvas_templates::{
    CANVAS_CSP, CanvasCommandSpec, CreativeCanvasPayload,
    FastPackPayload, MAX_CANVAS_HTML_BYTES, TemplateKind, render_template_html,
    sanitize_and_wrap_creative_html, validate_fast_pack,
};
pub use character::{CharacterCatalog, CharacterListItem, CharacterPack, CharacterSwitchResult};
pub use character_pipeline::{
    CharacterCreateJobRecord, CharacterKitProvider, CharacterKitRequest, CharacterPipeline,
    FixtureCharacterKitProvider, GeneratedCharacterKit, SkillCommandCharacterKitProvider,
};
pub use cloud_media::{
    AudioBackend, DEFAULT_BRAVE_IMAGES_ENDPOINT, DEFAULT_CLOUD_MEDIA_TIMEOUT,
    DEFAULT_OPENVERSE_IMAGES_ENDPOINT, DEFAULT_PEXELS_SEARCH_ENDPOINT, HttpAudioProvider,
    HttpVisualProvider, MAX_AUDIO_BODY_BYTES, MAX_VISUAL_BODY_BYTES, VisualBackend, WebPhotoAsset,
    WebPhotoFailure, WebPhotoTier,
};
pub use codex_auth::{
    CODEX_AUTH_PROVIDER_ID, CODEX_BACKEND_BASE_URL, CODEX_OAUTH_CLIENT_ID, CODEX_OAUTH_ISSUER,
    CodexAuthError, CodexDeviceChallenge, CodexDevicePollOutcome, CodexFlockRefreshHook,
    CodexJwtClaims, CodexOAuthTokens, codex_request_headers, decode_codex_jwt_claims,
    exchange_device_authorization_code, has_codex_credentials, load_codex_tokens_readonly,
    poll_device_code_once, refresh_codex_tokens, resolve_codex_access_token,
    resolve_codex_access_token_after_unauthorized, resolve_codex_access_token_with_flock,
    save_codex_tokens, start_device_code_login,
};
pub use companion::{
    CompanionConfig, CompanionServerHandle, CompanionUiSnapshot, DeviceRole, PairedDeviceSummary,
    PendingPairRequest, mdns_fqdn, push_local_ai_auth_to_flock, resolve_provider_api_key,
    start_companion_server,
};
pub use device_log::{
    DEFAULT_DEVICE_LOG_CAPACITY, DEVICE_LOGS_FILE, DeviceLogRecord, DeviceLogStore,
    DeviceLogsCounts, DeviceLogsQuery, DeviceLogsResponse, LogEntryType, LogSeverity,
    LogTimeframe, UnifiedLogItem, query_device_logs, scrub_log_text,
};
pub use duplex::{
    DuplexState, DuplexTurnController, DuplexVadAction, DuplexVadUpdate, FollowupPolicy,
    MediaSourceId, ToolTurnOutcome, TurnClosurePolicy, VoiceAckMode, classify_turn_closure,
    classify_voice_ack, classify_voice_ack_for_media, receipt_needs_confirmation,
    should_chime_only_ack,
};
pub use mobile_priority::{
    MobileSyncBundle, SyncedHomeEntity, SyncedTimerSummary, VoiceClaimAction, VoiceClaimReply,
    VoiceClaimRequest, VOICE_CLAIM_TTL, WakeArbitrationTracker, WakePhaseSnapshot,
};
pub use events::{
    AmbientMoment, AmbientMomentKind, EventBusSnapshot, EventEnvelope, MomentPolicy, QuackEvent,
    QuackEventBus,
};
pub use family_link::{
    AcceptInviteRequest, AcceptInviteResponse, AiAuthFlockRevision, AiAuthFlockUpdate,
    AiAuthRefreshRequest, AiAuthRefreshResponse, AuthenticatedPeer, ClockFamilyGlance,
    CompanionEventInput, CompanionEventsSyncResult, FamilyEvent, FamilyEventInput,
    FamilyEventKind, FamilyEventSource, FamilyLinkService, FamilyNote, LinkInviteView,
    LinkScope, LinkedPeerSummary, MusicTransferPayload, PeerCapabilities, PeerCapabilitiesPatch,
    PeerSyncReport, SyncedAiAuthEntry, UpcomingFamilyEvent,
};
pub use health::{
    HealthScorecard, HealthShaRollup, HealthViolation, ToolHealthRate, classify_transcript_script,
    compute_self_echo_ratio, detect_duplicate_tts_phrase, evaluate_health_window,
    export_failure_fixtures,
};
pub use home_ha::{DEFAULT_HA_TIMEOUT, HttpHomeAssistantAdapter};
pub use jobs::{JobEvent, JobListResponse, JobRecord, JobRegistry, JobStatus};
pub use lyrics::{
    DEFAULT_LRCLIB_BASE_URL, DEFAULT_LYRICS_TIMEOUT, LyricLine, LyricWindow, SyncedLyrics,
    active_lyric_window, fetch_synced_lyrics, parse_lrc,
};
pub use music::{
    AccountLinkChallenge, AccountLinkPoll, AppleMusicProvider, AuthMethod, ClockConfidence,
    DiscoveryAdvertisement, DiscoveryMode, HttpPluginMusicProvider, MusicAccount,
    MusicAccountPublic, MusicAccountStore, MusicAuthConfig, MusicCapabilities, MusicConfig,
    MusicError, MusicProvider, MusicProviderKind, MusicRefusal, MusicService, MusicSourceConfig,
    MusicTrack, MusicTransportAction, NowPlayingState, OAuthRefreshConfig, PendingExternalControl,
    PlaybackClock, PlaybackDispatch, ProviderSummary, ResolvedAudioStream,
    SPEAKER_MUSIC_PREFS_FILE, SpeakerMusicPref, SpeakerMusicPrefStore, SpotifyProvider,
    YouTubeAudioStreamResolver, YouTubeMusicProvider,
};
pub use music_cache::{
    MUSIC_CACHE_DB_FILE, MAX_RECENT_TRACK_ROWS, PREFETCH_TTL, PrefetchHit,
    SpeculativePlayIntent, SpeculativePrefetchCache, TRACK_CACHE_TTL_SECS, TrackMemoryCache,
    extract_speculative_play_intent, extract_speculative_play_query,
};
pub use music_pinned::{
    MAX_PINNED_CACHE_BYTES, MAX_PINNED_FILE_BYTES, PINNED_MUSIC_DIR, PinnedAudioCache,
    PinnedMusicEntry, ensure_ogg_opus_bytes,
};
pub use pack_index::{PackIndex, PackRecord, PackSearchHit, PackSearchResponse};
pub use policy::{
    ApprovalSource, CallerPrincipal, Gate, HardwareApprovalStore, McpClientScope, SafetyConfig,
    SecondOpinionVerdict, combine_deterministic_gate_with_second_opinion, evaluate_second_opinion,
};
pub use screen_context::{
    AffordanceRole, MAX_SCREEN_AFFORDANCES, RiskTier, ScreenAffordance, ScreenLookView,
    ScreenObservation, VisibleScreenSnapshot,
};
pub use screensaver::{
    AlbumSummary, GooglePhotosSharedAlbumProvider, GoogleSharedPhotoEntry, HttpPluginPhotoProvider,
    IcloudSharedAlbumProvider, KenBurnsMotion, LocalFolderPhotoProvider, PhotoAsset, PhotoManifest,
    PhotoProvider, PhotoScheduler, ProcessedPhoto, QrLinkSession, ScreensaverConfig,
    ScreensaverError, ScreensaverService, ScreensaverSourceConfig, SlidePhoto, SlidePresentation,
    compute_on_this_day_years_ago, create_demo_albums, format_memory_badge,
    format_slide_subtitle, is_opaque_filename_stem, parse_google_photos_share_html,
    parse_google_photos_share_url,
    parse_icloud_shared_album_token, process_and_strip_photo, sanitize_coarse_location,
    validate_google_cdn_url, validate_icloud_cdn_host, validate_image_dimensions,
    validate_sharedstreams_host,
};
pub use session::{LifecycleAction, SessionLifecycleConfig, SessionManager};
pub use sounds_pipeline::{PackBudget, SoundsPipeline};
pub use home_keel::{
    DEFAULT_KEEL_MAP_TIMEOUT, DEFAULT_KEEL_TIMEOUT, KEEL_GUEST_MODE_ENTITY_ID, KeelHomeAdapter,
    KeelStreamEvent, KeelTokenProvider, SseFrame, SseFrameParser, build_keel_checked_client,
    validate_keel_resolved_ip,
};
pub use home_multi::{
    CompositeHomeAdapter, HM_UUID_ATTR, HomeConfig, HomeProviderConfig, HomeProviderEntry,
    HomeProviderKind, PlatformHomeAdapters, normalize_tls_pin_sha256,
};
pub use state::{
    AlarmSummary, AlarmTarget, AlarmToolBackend, ClockFace, DeviceSettings, DisplayOrientationSnapshot,
    FocusMode, HomeAdapter, LauncherMode, MockHomeAdapter, OrientationMode,
};
pub use system2::{
    System2Config, System2Error, System2Provider, System2Request, System2Response, System2Role,
    System2Router, System2SourceConfig,
};
pub use tools::{QuackRuntime, QuackRuntimeConfig, ToolInvocationResult};
pub use trace::{
    BargeInSource, DEFAULT_PERSISTED_TRACE_CAPACITY, DiagnosticsCounters, DiagnosticsSnapshot,
    TraceStore, TranscriptClass, TurnTrace, VOICE_TRACES_FILE, WAKE_TELEMETRY_FILE,
    WakeFeedbackKind, WakeTelemetryEvent, WakeTelemetryStore, build_git_sha,
};
pub use voice::{
    DEFAULT_GEMINI_LIVE_MODEL, LiveSpikeReport, TungsteniteGeminiLiveSession, VoiceConnectOptions,
    VoiceEvent, VoiceSession, VoiceSessionConfig, VoiceVadConfig, granular_voice_tool_definitions,
    run_live_spike, voice_tool_definitions,
};
pub use voice_facade::{
    MAX_FACADE_SCHEMA_BYTES, MAX_FACADE_TOOL_COUNT, ToolDefinition, VoiceToolMetrics,
    measure_tool_definitions, resolve_voice_facade_call, voice_facade_tool_definitions,
};
pub use voice_inbox::{CanvasStateSnapshot, DEFAULT_PROMPT_DEBOUNCE, VoiceInbox, VoiceInboxEvent};
pub use voice_modular::{
    DEFAULT_LOCAL_ASR_MODEL, DEFAULT_LOCAL_BRAIN_MODEL, DEFAULT_LOCAL_TTS_MODEL,
    ModularVoiceConnectOptions, ModularVoiceError, ModularVoiceSession,
};
pub use voice_openai_codex::{
    CHATGPT_LIVE_VOICES, CodexLiveError, CodexResponsesClient, CodexVoiceConnectOptions,
    CodexVoiceSpikeOptions, CodexVoiceSpikeReport, DEFAULT_CODEX_BRAIN_MODEL,
    DEFAULT_CODEX_LIVE_MODEL, DEFAULT_CODEX_LIVE_VOICE, OpenAiCodexLiveSession, VoiceProviderKind,
    VoiceProviderPreference, build_chatgpt_live_session_json, build_delegation_voice_instructions,
    is_gemini_fallback_error, is_silent_only_spike_tool_calls, ordered_voice_providers,
    ordered_voice_providers_with_local, resolve_chatgpt_live_voice, run_codex_voice_spike,
    run_codex_voice_spike_with_options,
};
pub use voice_openai_realtime::{
    DEFAULT_LOCAL_REALTIME_MODEL, DEFAULT_LOCAL_SILENCE_MS, DEFAULT_LOCAL_UPLINK_BATCH_MS,
    DEFAULT_LOCAL_VOICE, LOCAL_CANONICAL_VOICES, LocalRealtimeConnectOptions, LocalRealtimeError,
    OpenAiRealtimeVoiceSession, build_local_realtime_session_update, build_local_realtime_ws_url,
    parse_local_realtime_frame, resolve_local_voice,
};
pub use voice_xai_grok::{
    DEFAULT_XAI_LIVE_MODEL, DEFAULT_XAI_LIVE_VOICE, GROK_LIVE_VOICES, GrokRealtimeVoiceSession,
    GrokStandby, XaiLiveError, XaiVoiceConnectOptions, XaiVoiceSpikeOptions, XaiVoiceSpikeReport,
    build_grok_session_update, build_grok_voice_instructions, mint_xai_client_secret,
    resolve_xai_live_voice, run_xai_voice_spike, run_xai_voice_spike_with_options,
    run_xai_voice_spike_with_prompt,
};
pub use weather::{
    AutoLocationWeatherProvider, DailyForecast, DiscoveredLocation, GeocodedPlace, HourlyForecast,
    OpenMeteoWeatherProvider, WeatherConfig, WeatherProvider, WeatherService, WeatherSnapshot,
    WeatherSourceConfig, fetch_weather_for_place, geocode_place, geocoding_candidates,
    parse_geojs_location, parse_ha_config_location, parse_open_meteo_geocoding_json,
    parse_open_meteo_json, wmo_code_to_condition,
};
pub use web_search::{
    CodexGroundedSearchProvider, DEFAULT_WEB_SEARCH_MODEL, DEFAULT_WEB_SEARCH_TIMEOUT_SECS,
    DEFAULT_XAI_WEB_SEARCH_MODEL, FallbackWebSearchProvider, FixtureWebSearchProvider,
    GeminiGroundedSearchProvider, MAX_WEB_SEARCH_BODY_BYTES, UnconfiguredWebSearchProvider,
    WEB_SEARCH_MODEL_ENV, WebSearchConfig, WebSearchProvider, WebSearchResult, WebSearchService,
    WebSearchSource, XAI_WEB_SEARCH_MODEL_ENV, XaiGroundedSearchProvider,
};
pub use xai_auth::{
    XAI_API_BASE_URL, XAI_AUTH_PROVIDER_ID, XAI_OAUTH_CLIENT_ID, XAI_OAUTH_ISSUER, XAI_OAUTH_SCOPE,
    XaiAuthError, XaiDeviceChallenge, XaiDevicePollOutcome, XaiFlockRefreshHook, XaiOAuthTokens,
    discover_xai_token_endpoint, has_xai_oauth_credentials, load_xai_tokens_readonly,
    poll_xai_device_code_once, refresh_xai_tokens, resolve_xai_access_token,
    resolve_xai_access_token_after_unauthorized, resolve_xai_access_token_with_flock,
    save_xai_tokens, start_xai_device_code_login,
};
pub use youtube::{
    FixtureYouTubeProvider, HttpInvidiousProvider, ResolvedYouTubeStreams, SponsorSkipSegment,
    YOUTUBE_DEVICE_SCOPES, YOUTUBE_TV_URL, YouTubeCaptionCue, YouTubeCaptionTrack,
    YouTubeCatalogProvider, YouTubeChapter, YouTubeDeviceFlowConfig, YouTubeLinkState,
    YouTubePlaybackState, YouTubeService, YouTubeStatus, YouTubeVideo, YouTubeViewerBackend,
};
pub use youtube_policy::{
    AllowedYouTubeChannel, RoomYouTubePolicy, YOUTUBE_HISTORY_FILE, YOUTUBE_POLICY_FILE,
    YouTubeHistoryEntry, YouTubeHistoryStore, YouTubePolicyRevision, YouTubePolicySnapshot,
    YouTubePolicyStatus, YouTubePolicyStore, YouTubePolicyUpdate,
};
