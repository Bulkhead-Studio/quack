// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unified Rust Tool Registry built on `adk-core::Tool`, `adk-tool`, and `adk-plugin`.
//!
//! Single source of truth exposed identically to:
//! - Quack Voice Agent (Gemini Live / OpenAI Realtime)
//! - Slint Touchscreen UI
//! - `quackctl` CLI
//! - Inbound JSON-RPC 2.0 MCP Server
//!
//! Every tool schema is guaranteed Gemini-safe (no empty enums, no empty nested objects).
//! Optional `home.*` tools are registered ONLY when a Home Integration adapter is enabled.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use adk_core::{AdkError, CallbackContext, ErrorCategory, ErrorComponent, Result as AdkResult, Tool, ToolContext, async_trait};
use adk_plugin::{AfterToolCallResult, BeforeToolCallResult, EnhancedPluginManager};
use adk_tool::FunctionTool;
use chrono::Utc;
use serde_json::{Value, json};

use crate::calendar_ical::CalendarService;
use crate::character::CharacterCatalog;
use crate::character_pipeline::{
    CharacterKitProvider, CharacterPipeline, FixtureCharacterKitProvider,
};
use crate::jobs::{JobRegistry, JobStatus};
use crate::pack_index::PackIndex;
use crate::youtube::YouTubeService;
use crate::policy::{CallerPrincipal, QuackToolContext, SafetyConfig, build_policy_manager};
use crate::prompt::{HouseholdMemory, PromptAssembler, PromptContextSnapshot};
use crate::session::SessionManager;
use crate::sounds_pipeline::{
    AudioProvider, FixtureAudioProvider, FixtureVisualProvider, PackBudget, SoundsPipeline,
    VisualProvider, validate_wav_bytes,
};
use crate::state::{
    ClockFace, HomeAdapter, LauncherMode, LayoutProposal, SettingsPatch, SettingsStore,
    SoundPackEntry, SoundsCatalog, TimerStore, available_apps,
};
use crate::trace::{ActiveTurnTimer, ToolTraceEntry, TraceStore};

/// Shared runtime services backing every Quack tool.
pub struct RuntimeContext {
    pub data_dir: PathBuf,
    pub settings: Arc<SettingsStore>,
    pub timers: Arc<TimerStore>,
    pub sounds: Arc<SoundsCatalog>,
    pub pack_index: Arc<PackIndex>,
    pub sounds_pipeline: Arc<SoundsPipeline>,
    pub characters: Arc<CharacterCatalog>,
    pub character_pipeline: Arc<CharacterPipeline>,
    pub jobs: Arc<JobRegistry>,
    pub youtube: Arc<YouTubeService>,
    pub calendar: Arc<CalendarService>,
    pub home: Option<Arc<dyn HomeAdapter>>,
    pub safety: Arc<Mutex<SafetyConfig>>,
    pub sessions: Arc<SessionManager>,
    pub traces: Arc<TraceStore>,
    pub memory: Arc<HouseholdMemory>,
    pub prompts: Arc<PromptAssembler>,
}

/// Configuration for bootstrapping a `QuackRuntime`.
pub struct QuackRuntimeConfig {
    pub data_dir: PathBuf,
    pub characters_dir: Option<PathBuf>,
    pub archive_dir: Option<PathBuf>,
    pub home_adapter: Option<Arc<dyn HomeAdapter>>,
    pub youtube_service: Option<Arc<YouTubeService>>,
    pub calendar_service: Option<Arc<CalendarService>>,
    pub safety: SafetyConfig,
    pub pack_budget: PackBudget,
    pub visual_provider: Option<Arc<dyn VisualProvider>>,
    pub audio_provider: Option<Arc<dyn AudioProvider>>,
    pub character_provider: Option<Arc<dyn CharacterKitProvider>>,
}

impl QuackRuntimeConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            characters_dir: None,
            archive_dir: None,
            home_adapter: None,
            youtube_service: None,
            calendar_service: None,
            safety: SafetyConfig::default(),
            pack_budget: PackBudget::default(),
            visual_provider: None,
            audio_provider: None,
            character_provider: None,
        }
    }
}

/// Result of one governed tool invocation.
#[derive(Debug, Clone)]
pub struct ToolInvocationResult {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub output: Value,
}

/// Unified Rust Tool Registry + ADK policy pipeline + runtime context.
pub struct QuackRuntime {
    pub ctx: Arc<RuntimeContext>,
    pub plugins: Arc<EnhancedPluginManager>,
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl QuackRuntime {
    pub fn new(mut cfg: QuackRuntimeConfig) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&cfg.data_dir).map_err(|e| format!("create data dir: {e}"))?;
        let settings = Arc::new(SettingsStore::open(&cfg.data_dir)?);
        let timers = Arc::new(TimerStore::default());
        let sounds = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open(&cfg.data_dir.join("packs.db"))?);
        let characters_dir = cfg
            .characters_dir
            .unwrap_or_else(CharacterCatalog::default_dir);
        let characters = Arc::new(CharacterCatalog::scan(characters_dir));
        let sessions = Arc::new(SessionManager::default());
        let traces = Arc::new(TraceStore::default());
        let memory = Arc::new(
            HouseholdMemory::open(&cfg.data_dir.join("memory.db"))
                .map_err(|e| format!("open memory.db: {e}"))?,
        );
        let prompts = Arc::new(PromptAssembler::new(cfg.data_dir.join("prompts")));
        prompts
            .ensure_default_files()
            .map_err(|e| format!("init prompt files: {e}"))?;

        // Populate entity metadata in SafetyConfig when a Home adapter is attached.
        if let Some(ref home) = cfg.home_adapter {
            for ent in home.list_entities() {
                cfg.safety
                    .ha_entity_metadata
                    .entry(ent.entity_id.clone())
                    .or_insert_with(|| (ent.device_class.clone(), ent.friendly_name.clone()));
            }
        }

        let safety = Arc::new(Mutex::new(cfg.safety));
        let jobs = Arc::new(JobRegistry::new());
        let visual_provider = cfg
            .visual_provider
            .unwrap_or_else(|| Arc::new(FixtureVisualProvider::default()));
        let audio_provider = cfg
            .audio_provider
            .unwrap_or_else(|| Arc::new(FixtureAudioProvider::default()));
        let sounds_pipeline = Arc::new(SoundsPipeline::new(
            cfg.data_dir.join("packs"),
            cfg.archive_dir,
            cfg.pack_budget,
            visual_provider,
            audio_provider,
            sounds.clone(),
            pack_index.clone(),
            sessions.clone(),
            jobs.clone(),
        )?);

        let character_provider = cfg
            .character_provider
            .unwrap_or_else(|| Arc::new(FixtureCharacterKitProvider::default()));
        let character_pipeline = Arc::new(CharacterPipeline::new(
            cfg.data_dir.join("character_staging"),
            character_provider,
            characters.clone(),
            sessions.clone(),
            jobs.clone(),
        )?);

        let youtube = cfg
            .youtube_service
            .unwrap_or_else(|| Arc::new(YouTubeService::with_fixture()));
        let calendar = cfg
            .calendar_service
            .unwrap_or_else(|| Arc::new(CalendarService::unlinked()));

        let plugins = build_policy_manager(safety.clone(), traces.clone());
        let runtime_ctx = Arc::new(RuntimeContext {
            data_dir: cfg.data_dir,
            settings,
            timers,
            sounds,
            pack_index,
            sounds_pipeline,
            characters,
            character_pipeline,
            jobs,
            youtube,
            calendar,
            home: cfg.home_adapter,
            safety,
            sessions,
            traces,
            memory,
            prompts,
        });

        let mut tools = BTreeMap::<String, Arc<dyn Tool>>::new();
        register_core_tools(&mut tools, &runtime_ctx);
        if runtime_ctx.home.is_some() {
            register_home_tools(&mut tools, &runtime_ctx);
        }

        let mut rt = Self {
            ctx: runtime_ctx,
            plugins,
            tools,
        };
        // Register `agent.turn` using a Weak reference back to the runtime so `agent.turn`
        // invokes the exact same policy + tool registry pipeline without an Arc cycle.
        let rt_arc = Arc::new_cyclic(|weak| {
            let agent_turn_tool: Arc<dyn Tool> = Arc::new(AgentTurnTool {
                runtime: weak.clone(),
            });
            rt.tools
                .insert(agent_turn_tool.name().to_string(), agent_turn_tool);
            rt
        });
        Ok(rt_arc)
    }

    pub fn home_configured(&self) -> bool {
        self.ctx.home.is_some()
    }

    /// List all registered `adk_core::Tool` definitions (optionally filtered for a principal).
    pub fn list_tools(&self, principal: CallerPrincipal) -> Vec<Arc<dyn Tool>> {
        self.tools
            .values()
            .filter(|t| {
                if !principal.is_maintainer()
                    && matches!(t.name(), "agent.turn" | "device.diagnostics" | "device.snapshot")
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect()
    }

    /// Resolve a tool by canonical dotted name (or Gemini wire alias like `sounds_play`, `character_set_enabled`).
    pub fn resolve_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(t) = self.tools.get(name) {
            return Some(Arc::clone(t));
        }
        self.tools
            .values()
            .find(|t| t.name().replace('.', "_") == name)
            .cloned()
    }

    /// Invoke any tool through the single `adk-plugin` policy pipeline (`before_tool_call` ->
    /// `Tool::execute` -> `after_tool_call`).
    pub async fn invoke(
        &self,
        principal: CallerPrincipal,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        let started = Instant::now();
        self.ctx.traces.record_tool_call();

        let Some(tool) = self.resolve_tool(name) else {
            return ToolInvocationResult {
                tool: name.to_string(),
                ok: false,
                duration_ms: started.elapsed().as_millis() as u64,
                output: json!({ "error": format!("unknown tool '{name}'") }),
            };
        };

        let canonical_name = tool.name().to_string();
        let ctx = Arc::new(QuackToolContext::new(principal, &canonical_name, args.clone()));
        let cb_ctx: Arc<dyn CallbackContext> = ctx.clone();

        let final_args = match self
            .plugins
            .run_before_tool_call(tool.clone(), args, cb_ctx.clone())
            .await
        {
            Ok(BeforeToolCallResult::Continue(a)) => a,
            Ok(BeforeToolCallResult::ShortCircuit(v)) => {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: v,
                };
            }
            Err(e) => {
                return ToolInvocationResult {
                    tool: canonical_name,
                    ok: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output: json!({
                        "error": e.message,
                        "code": e.code,
                        "category": e.category.to_string(),
                    }),
                };
            }
        };

        let tool_ctx: Arc<dyn ToolContext> = ctx.clone();
        let (ok, raw_result) = match tool.execute(tool_ctx, final_args.clone()).await {
            Ok(v) => (true, v),
            Err(e) => (
                false,
                json!({
                    "error": e.message,
                    "code": e.code,
                    "category": e.category.to_string(),
                }),
            ),
        };

        let final_output = match self
            .plugins
            .run_after_tool_call(tool, &final_args, raw_result.clone(), cb_ctx)
            .await
        {
            Ok(AfterToolCallResult::Continue(v)) => v,
            Err(_) => raw_result,
        };

        ToolInvocationResult {
            tool: canonical_name,
            ok,
            duration_ms: started.elapsed().as_millis() as u64,
            output: final_output,
        }
    }

    /// Assemble the live system prompt (inspectable via `quackctl prompt preview`).
    pub fn prompt_preview(&self, query_hint: Option<&str>) -> String {
        let settings = self.ctx.settings.get();
        let active_sound = self
            .ctx
            .sounds
            .active()
            .map(|p| format!("{} (take={}, playing={})", p.title, p.take_id, p.playing));
        let active_timers = self
            .ctx
            .timers
            .list()
            .into_iter()
            .map(|t| format!("{} ({}s)", t.label, t.duration_secs))
            .collect();
        let sounds_packs = self
            .ctx
            .sounds
            .list_packs()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let home_entities = if let Some(ref home) = self.ctx.home {
            let allow = self.ctx.safety.lock().unwrap().allowed_ha_entities.clone();
            home.list_entities()
                .into_iter()
                .filter(|e| allow.contains(&e.entity_id))
                .map(|e| format!("{} ({}: {})", e.entity_id, e.friendly_name, e.state))
                .collect()
        } else {
            Vec::new()
        };

        let calendar_next = self
            .ctx
            .calendar
            .cached_next(Utc::now())
            .map(|e| format!("{} ({})", e.title, e.when_label));

        let snap = PromptContextSnapshot {
            local_time: Utc::now().to_rfc3339(),
            active_app: settings.active_app,
            clock_face: settings.clock_face.as_str().to_string(),
            active_character: settings.active_character_id,
            character_visible: settings.character_visible,
            night_mode: settings.night_mode,
            muted: settings.muted,
            active_sound,
            active_timers,
            sounds_packs,
            background_jobs: self.ctx.jobs.prompt_summaries(5),
            calendar_next,
            home_entities,
        };
        self.ctx
            .prompts
            .assemble(&snap, &self.ctx.memory, query_hint)
    }

    /// Build a live device snapshot JSON payload.
    pub fn snapshot_json(&self) -> Value {
        let settings = self.ctx.settings.get();
        let home_configured = self.home_configured();
        let stage_background = self
            .ctx
            .characters
            .effective_stage_background(&settings.active_character_id, settings.character_visible);
        let jobs = self.ctx.jobs.list(None, None);
        let mut out = json!({
            "timestamp": Utc::now().to_rfc3339(),
            "settings": settings,
            "stage_background": stage_background,
            "characters": self.ctx.characters.list(
                &settings.active_character_id,
                settings.character_visible,
                &settings.disabled_characters,
            ),
            "undo_depth": self.ctx.settings.undo_depth(),
            "apps": available_apps(home_configured),
            "home_configured": home_configured,
            "timers": self.ctx.timers.list(),
            "active_sound": self.ctx.sounds.active(),
            "active_sound_decoded_bytes": self.ctx.sounds.active_decoded_bytes(),
            "preloaded_packs_count": self.ctx.sounds.preloaded_packs_count(),
            "sounds_packs_count": self.ctx.sounds.list_packs().len(),
            "youtube": self.ctx.youtube.playback_state(),
            "active_jobs_count": jobs.active_count,
            "ready_jobs_count": jobs.ready_count,
            "jobs": jobs.jobs,
            "session": self.ctx.sessions.status(),
        });
        if let Some(ev) = self.ctx.calendar.cached_next(Utc::now()) {
            out["calendar_next"] = serde_json::to_value(ev).unwrap();
        }
        out
    }
}

fn tool_err(msg: impl Into<String>) -> AdkError {
    AdkError::new(
        ErrorComponent::Tool,
        ErrorCategory::InvalidInput,
        "quack.tool.invalid_input",
        msg,
    )
}

/// Thin adapter attaching an explicit Gemini-safe JSON Schema `Value` to an `adk_tool::FunctionTool`.
struct SchemaFunctionTool {
    inner: FunctionTool,
    schema: Value,
}

#[async_trait]
impl Tool for SchemaFunctionTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters_schema(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }
    async fn execute(&self, ctx: Arc<dyn ToolContext>, args: Value) -> AdkResult<Value> {
        self.inner.execute(ctx, args).await
    }
}

trait FunctionToolSchemaExt {
    fn with_parameters_schema_value(self, schema: Value) -> SchemaFunctionTool;
}

impl FunctionToolSchemaExt for FunctionTool {
    fn with_parameters_schema_value(self, schema: Value) -> SchemaFunctionTool {
        SchemaFunctionTool { inner: self, schema }
    }
}

fn register_core_tools(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 1. device.status
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.status",
            "Read current device status (active App, clock face, volume, brightness, mute, timers).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let bg = c
                        .characters
                        .effective_stage_background(&s.active_character_id, s.character_visible);
                    let jobs = c.jobs.list(None, None);
                    let mut out = json!({
                        "active_app": s.active_app,
                        "clock_face": s.clock_face.as_str(),
                        "launcher": s.launcher.as_str(),
                        "active_character_id": s.active_character_id,
                        "character_visible": s.character_visible,
                        "stage_background": bg,
                        "volume": s.volume,
                        "brightness": s.brightness,
                        "night_mode": s.night_mode,
                        "muted": s.muted,
                        "revision": s.revision,
                        "active_timers": c.timers.list().len(),
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "preloaded_packs_count": c.sounds.preloaded_packs_count(),
                        "active_jobs_count": jobs.active_count,
                        "ready_jobs_count": jobs.ready_count,
                        "home_configured": c.home.is_some(),
                    });
                    if let Some(ev) = c.calendar.cached_next(Utc::now()) {
                        out["calendar_next"] = serde_json::to_value(ev).unwrap();
                    }
                    Ok(out)
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 2. device.snapshot (maintainer-only via adk-plugin)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.snapshot",
            "Capture a complete structured snapshot of device state, active App, Packs, timers, and session.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let s = c.settings.get();
                    let home_cfg = c.home.is_some();
                    let bg = c
                        .characters
                        .effective_stage_background(&s.active_character_id, s.character_visible);
                    let jobs = c.jobs.list(None, None);
                    let mut out = json!({
                        "timestamp": Utc::now().to_rfc3339(),
                        "settings": s,
                        "stage_background": bg,
                        "characters": c.characters.list(
                            &s.active_character_id,
                            s.character_visible,
                            &s.disabled_characters,
                        ),
                        "undo_depth": c.settings.undo_depth(),
                        "apps": available_apps(home_cfg),
                        "home_configured": home_cfg,
                        "timers": c.timers.list(),
                        "active_sound": c.sounds.active(),
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "preloaded_packs_count": c.sounds.preloaded_packs_count(),
                        "sounds_packs": c.sounds.list_packs(),
                        "youtube": c.youtube.playback_state(),
                        "active_jobs_count": jobs.active_count,
                        "ready_jobs_count": jobs.ready_count,
                        "jobs": jobs.jobs,
                        "session": c.sessions.status(),
                    });
                    if let Some(ev) = c.calendar.cached_next(Utc::now()) {
                        out["calendar_next"] = serde_json::to_value(ev).unwrap();
                    }
                    Ok(out)
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 3. device.diagnostics (maintainer-only via adk-plugin)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "device.diagnostics",
            "Read per-turn monotonic ring-buffer traces and transport/AEC/underrun counters.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(16)
                        .clamp(1, 64) as usize;
                    let diag = c.traces.snapshot(limit);
                    Ok(json!({
                        "diagnostics": diag,
                        "session": c.sessions.status(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "description": "Maximum recent turns to return (1-64)." }
            }
        })));
    }

    // 4. settings.get
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.get",
            "Read revisioned device settings and undo stack depth.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({
                        "settings": c.settings.get(),
                        "undo_depth": c.settings.undo_depth(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 5. settings.patch
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.patch",
            "Patch device settings atomically with optional expected_revision check and undo support.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let patch = SettingsPatch {
                        expected_revision: args.get("expected_revision").and_then(Value::as_u64),
                        volume: args
                            .get("volume")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(255) as u8),
                        brightness: args
                            .get("brightness")
                            .and_then(Value::as_u64)
                            .map(|v| v.min(255) as u8),
                        night_mode: args.get("night_mode").and_then(Value::as_bool),
                        speech_pace: args
                            .get("speech_pace")
                            .and_then(Value::as_f64)
                            .map(|v| v as f32),
                        clock_face: match args.get("clock_face").and_then(Value::as_str) {
                            Some(s) => Some(
                                ClockFace::parse(s)
                                    .ok_or_else(|| tool_err(format!("invalid clock_face '{s}'")))?,
                            ),
                            None => None,
                        },
                        launcher: match args.get("launcher").and_then(Value::as_str) {
                            Some(s) => Some(
                                LauncherMode::parse(s)
                                    .ok_or_else(|| tool_err(format!("invalid launcher '{s}'")))?,
                            ),
                            None => None,
                        },
                        active_character_id: args
                            .get("active_character_id")
                            .and_then(Value::as_str)
                            .map(String::from),
                        disabled_characters: None,
                        character_visible: args.get("character_visible").and_then(Value::as_bool),
                        muted: args.get("muted").and_then(Value::as_bool),
                        rtl_enabled: args.get("rtl_enabled").and_then(Value::as_bool),
                        clock_scale: args
                            .get("clock_scale")
                            .and_then(Value::as_f64)
                            .map(|v| v as f32),
                    };
                    let updated = c.settings.patch(patch).map_err(tool_err)?;
                    Ok(json!({
                        "settings": updated,
                        "undo_depth": c.settings.undo_depth(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "expected_revision": { "type": "integer", "description": "Optimistic concurrency revision guard." },
                "volume": { "type": "integer", "description": "Speaker volume 0..100." },
                "brightness": { "type": "integer", "description": "Display brightness 0..100." },
                "night_mode": { "type": "boolean", "description": "Enable low-motion obsidian night mode." },
                "speech_pace": { "type": "number", "description": "Speech rate 0.5..2.0." },
                "clock_face": { "type": "string", "enum": ["flip", "mint_light", "night"] },
                "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                "character_visible": { "type": "boolean", "description": "Toggle stage-left character visibility." },
                "muted": { "type": "boolean", "description": "Software mute state." },
                "clock_scale": { "type": "number", "description": "Clock scale factor 0.75..1.5." }
            }
        })));
    }

    // 6. settings.undo
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "settings.undo",
            "Atomically restore the previous settings revision from the persisted undo stack.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let restored = c.settings.undo().map_err(tool_err)?;
                    // Sync active character RAM state with restored settings.
                    if restored.character_visible {
                        let _ = c.characters.activate(&restored.active_character_id, true);
                    } else {
                        let _ = c.characters.evict_ram();
                    }
                    Ok(json!({
                        "settings": restored,
                        "undo_depth": c.settings.undo_depth(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 7. layout.capabilities
    {
        add(FunctionTool::new(
            "layout.capabilities",
            "Return supported clock faces, launchers, 1280x800 palette tokens, and validation bounds.",
            move |_tctx, _args| async move {
                Ok(json!({
                    "display": { "width": 1280, "height": 800 },
                    "clock_faces": ["flip", "mint_light", "night"],
                    "launchers": ["carousel", "watch", "grid"],
                    "character_visible_default": false,
                    "backgrounds": {
                        "default": "#000000",
                        "character_stage": "#03050d"
                    },
                    "validation": {
                        "clock_scale_min": 0.75,
                        "clock_scale_max_default": 1.5,
                        "clock_scale_max_with_character": 1.35,
                        "rtl_required": true,
                        "required_controls": ["stop", "talk"]
                    }
                }))
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 8. layout.preview
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "layout.preview",
            "Validate and stage a declarative layout preview (overflow, RTL, night legibility, required controls).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let cur = c.settings.get();
                    let proposal = parse_layout_proposal(&args, &cur)?;
                    let validation = c.settings.preview_layout(proposal);
                    Ok(serde_json::to_value(validation).unwrap())
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "clock_face": { "type": "string", "enum": ["flip", "mint_light", "night"] },
                "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                "character_visible": { "type": "boolean" },
                "clock_scale": { "type": "number" },
                "night_mode": { "type": "boolean" },
                "rtl_ready": { "type": "boolean" },
                "include_stop_control": { "type": "boolean" },
                "include_talk_control": { "type": "boolean" }
            }
        })));
    }

    // 9. layout.apply
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "layout.apply",
            "Apply a staged layout preview or validated layout specification atomically.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let preview_id = args.get("preview_id").and_then(Value::as_str);
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);
                    let direct = if preview_id.is_none()
                        && (args.get("clock_face").is_some()
                            || args.get("launcher").is_some()
                            || args.get("character_visible").is_some()
                            || args.get("clock_scale").is_some())
                    {
                        let cur = c.settings.get();
                        Some(parse_layout_proposal(&args, &cur)?)
                    } else {
                        None
                    };
                    let (settings, validation) = c
                        .settings
                        .apply_layout(preview_id, direct, expected_revision)
                        .map_err(tool_err)?;
                    Ok(json!({
                        "settings": settings,
                        "validation": validation,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "preview_id": { "type": "string", "description": "ID returned by layout.preview." },
                "expected_revision": { "type": "integer" },
                "clock_face": { "type": "string", "enum": ["flip", "mint_light", "night"] },
                "launcher": { "type": "string", "enum": ["carousel", "watch", "grid"] },
                "character_visible": { "type": "boolean" },
                "clock_scale": { "type": "number" },
                "night_mode": { "type": "boolean" }
            }
        })));
    }

    // 10. app.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "app.list",
            "List available Quack Apps (omits Home when Home Integration is unconfigured).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let home_cfg = c.home.is_some();
                    Ok(json!({
                        "apps": available_apps(home_cfg),
                        "active_app": c.settings.get().active_app,
                        "home_configured": home_cfg,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 11. app.open
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "app.open",
            "Open a Quack App screen (clock, sounds, home, youtube, airplay, settings, timers).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let app = args
                        .get("app")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    let allowed = available_apps(c.home.is_some());
                    if !allowed.contains(&app.as_str()) {
                        return Err(tool_err(format!(
                            "app '{app}' is not available (available: {})",
                            allowed.join(", ")
                        )));
                    }
                    let settings = c.settings.set_active_app(&app).map_err(tool_err)?;
                    Ok(json!({
                        "active_app": settings.active_app,
                        "revision": settings.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "enum": ["clock", "sounds", "home", "youtube", "airplay", "settings", "timers"],
                    "description": "App identifier to open."
                }
            },
            "required": ["app"]
        })));
    }

    // 12. media.stop
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "media.stop",
            "Immediately stop active audio/Sounds and YouTube playback and fence stale turns (System 1 Stop).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let stopped_sound = c.sounds.stop();
                    let stopped_youtube = c.youtube.stop();
                    let new_turn_id = c.sessions.barge_in();
                    Ok(json!({
                        "stopped": true,
                        "stopped_sound": stopped_sound,
                        "stopped_youtube": stopped_youtube,
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                        "new_turn_id": new_turn_id,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 13. timer.set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.set",
            "Set a local on-device timer (seconds and optional label).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let secs = args
                        .get("duration_secs")
                        .or_else(|| args.get("seconds"))
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            args.get("minutes")
                                .and_then(Value::as_u64)
                                .map(|m| m.saturating_mul(60))
                        })
                        .ok_or_else(|| {
                            tool_err("timer.set requires duration_secs (or minutes)")
                        })?;
                    let label = args
                        .get("label")
                        .and_then(Value::as_str)
                        .map(String::from);
                    let timer = c.timers.set(secs, label).map_err(tool_err)?;
                    Ok(json!({ "timer": timer }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "duration_secs": { "type": "integer", "description": "Duration in seconds (1..86400)." },
                "label": { "type": "string", "description": "Optional human label (e.g. pasta)." }
            },
            "required": ["duration_secs"]
        })));
    }

    // 14. timer.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.list",
            "List active local on-device timers.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    Ok(json!({ "timers": c.timers.list() }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 15. timer.cancel
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "timer.cancel",
            "Cancel an active local timer by id or label.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let target = args
                        .get("id")
                        .or_else(|| args.get("label"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("timer.cancel requires id or label"))?;
                    let cancelled = c.timers.cancel(target).map_err(tool_err)?;
                    Ok(json!({ "cancelled": cancelled }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Timer ID or label to cancel." }
            },
            "required": ["id"]
        })));
    }

    // 16. sounds.play (resolves through SQLite FTS5 Pack index first; re-hydrates archived evicted Packs)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.play",
            "Play a sound and full-bleed picture for a subject via SQLite FTS5 Pack index (local cache first, archive re-hydration if evicted, frame-before-audio).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let subject = args
                        .get("subject")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("sounds.play requires subject"))?;
                    let qualifier = args.get("qualifier").and_then(Value::as_str);
                    let presentation_id = c.sessions.begin_presentation();
                    let now_ts = Utc::now().timestamp().max(0) as u64;

                    // 1. Resolve via SQLite FTS5 Pack index first (supports EN/HE/RU aliases & qualifiers).
                    if let Some(hit) = c
                        .pack_index
                        .resolve_for_play(subject, qualifier)
                        .map_err(tool_err)?
                    {
                        if hit.local_cached {
                            let _ = c.pack_index.mark_played(&hit.canonical_id, now_ts);
                            let entry = c.sounds.get_pack(&hit.canonical_id).unwrap_or_else(|| {
                                let visual_path = hit
                                    .local_path
                                    .as_deref()
                                    .map(|p| {
                                        let ext = if hit.visual_format == "webp" {
                                            "webp"
                                        } else if hit.visual_format == "png" {
                                            "png"
                                        } else {
                                            "jpg"
                                        };
                                        format!("{p}/visual.{ext}")
                                    })
                                    .unwrap_or_else(|| format!("packs/{}/visual.jpg", hit.canonical_id));
                                SoundPackEntry {
                                    id: hit.canonical_id.clone(),
                                    subject: hit.subject.clone(),
                                    title: hit.title.clone(),
                                    qualifier: hit.qualifier.clone(),
                                    generated: hit.generated,
                                    pinned: hit.pinned,
                                    visual_path,
                                    takes: vec![format!("{}-take-1", hit.canonical_id)],
                                }
                            });
                            let _ = c.youtube.stop();
                            let pres = c.sounds.play_pack_entry(presentation_id, entry);
                            let _ = c.settings.set_active_app("sounds");
                            return Ok(json!({
                                "status": "playing",
                                "cache_hit": true,
                                "rehydrated": false,
                                "regenerated": false,
                                "presentation": pres,
                            }));
                        }

                        // Evicted from local 112 MiB hot cache (`local_path IS NULL`).
                        if hit.archived {
                            match c
                                .sounds_pipeline
                                .rehydrate_from_archive(&hit.canonical_id)
                                .await
                            {
                                Ok(manifest) => {
                                    let entry = c.sounds.get_pack(&manifest.id).unwrap_or_else(|| {
                                        SoundPackEntry {
                                            id: manifest.id.clone(),
                                            subject: manifest.subject.clone(),
                                            title: manifest.title.clone(),
                                            qualifier: manifest.qualifier.clone(),
                                            generated: manifest.generated,
                                            pinned: manifest.pinned,
                                            visual_path: c
                                                .sounds_pipeline
                                                .installed_dir()
                                                .join(&manifest.id)
                                                .join(&manifest.visual_file)
                                                .display()
                                                .to_string(),
                                            takes: vec![format!("{}-take-1", manifest.id)],
                                        }
                                    });
                                    let _ = c.youtube.stop();
                                    let pres = c.sounds.play_pack_entry(presentation_id, entry);
                                    let _ = c.settings.set_active_app("sounds");
                                    return Ok(json!({
                                        "status": "playing",
                                        "cache_hit": false,
                                        "rehydrated": true,
                                        "regenerated": false,
                                        "presentation": pres,
                                    }));
                                }
                                Err(err) => {
                                    return Ok(json!({
                                        "status": "cache_miss",
                                        "cache_hit": false,
                                        "rehydrated": false,
                                        "rehydrate_unavailable": true,
                                        "evicted_from_local_cache": true,
                                        "canonical_id": hit.canonical_id,
                                        "subject": subject,
                                        "qualifier": qualifier,
                                        "presentation_id": presentation_id,
                                        "reason": err,
                                        "hint": "Call sounds.create to regenerate this Pack asynchronously."
                                    }));
                                }
                            }
                        }

                        // Evicted AND unarchived/offline -> fall back cleanly.
                        return Ok(json!({
                            "status": "cache_miss",
                            "cache_hit": false,
                            "rehydrated": false,
                            "rehydrate_unavailable": true,
                            "evicted_from_local_cache": true,
                            "canonical_id": hit.canonical_id,
                            "subject": subject,
                            "qualifier": qualifier,
                            "presentation_id": presentation_id,
                            "hint": "Pack was evicted from hot cache with no archive available; call sounds.create to regenerate."
                        }));
                    }

                    // 2. Fallback to direct in-memory catalog lookup.
                    if let Some(pres) = c.sounds.play(presentation_id, subject, qualifier) {
                        let _ = c.youtube.stop();
                        let _ = c.settings.set_active_app("sounds");
                        Ok(json!({
                            "status": "playing",
                            "cache_hit": true,
                            "rehydrated": false,
                            "regenerated": false,
                            "presentation": pres,
                        }))
                    } else {
                        Ok(json!({
                            "status": "cache_miss",
                            "cache_hit": false,
                            "rehydrated": false,
                            "rehydrate_unavailable": false,
                            "subject": subject,
                            "qualifier": qualifier,
                            "presentation_id": presentation_id,
                            "hint": "Call sounds.create to build this Pack asynchronously."
                        }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Animal, vehicle, or object in EN/HE/RU (e.g. duck, ברווז, утка)." },
                "qualifier": { "type": "string", "description": "Optional variation (e.g. in a cave, underwater)." }
            },
            "required": ["subject"]
        })));
    }

    // 16b. sounds.search (SQLite FTS5 keyword search across EN/HE/RU aliases, qualifiers, tags;
    //      empty or "*" query returns pinned-first Grid Library ordering)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.search",
            "Search the SQLite FTS5 Sounds Pack index across English, Hebrew, and Russian aliases, subjects, qualifiers, and tags (<2 ms); empty or '*' returns pinned-first Grid Library.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(20)
                        .clamp(1, 100) as usize;
                    let resp = c.pack_index.search(query, limit).map_err(tool_err)?;
                    Ok(serde_json::to_value(resp).unwrap())
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Keyword query in EN/HE/RU (e.g. duck, ברווז, утка, in a cave), or ''/'*' for pinned-first Grid Library." },
                "limit": { "type": "integer", "description": "Maximum matches to return (1..100)." }
            }
        })));
    }

    // 16c. sounds.pin (protect/unprotect favorite Packs from 112 MiB LRU eviction)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.pin",
            "Pin or unpin a Sounds Pack favorite so it stays prioritized in the Grid Library and protected from 112 MiB LRU eviction.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let canonical_id = args
                        .get("canonical_id")
                        .or_else(|| args.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("sounds.pin requires canonical_id"))?;
                    let pinned = args
                        .get("pinned")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| tool_err("sounds.pin requires boolean pinned"))?;
                    let updated = c
                        .sounds_pipeline
                        .set_pinned(canonical_id, pinned)
                        .map_err(tool_err)?;
                    Ok(json!({
                        "canonical_id": updated.canonical_id,
                        "pinned": updated.pinned,
                        "local_cached": updated.local_path.is_some(),
                        "thumb_path": updated.thumb_path,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "canonical_id": { "type": "string", "description": "Canonical Pack ID (e.g. duck, frog)." },
                "pinned": { "type": "boolean", "description": "True to pin favorite, false to unpin." }
            },
            "required": ["canonical_id", "pinned"]
        })));
    }

    // 20. character.list (read-only)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.list",
            "List all installed family Character Packs (id, name, background, poses_count, has_dnd_prop, has_music_prop, thumb_path, enabled, active, visible).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let s = c.settings.get();
                    let items = c.characters.list(
                        &s.active_character_id,
                        s.character_visible,
                        &s.disabled_characters,
                    );
                    let stage_bg = c
                        .characters
                        .effective_stage_background(&s.active_character_id, s.character_visible);
                    Ok(json!({
                        "active_id": s.active_character_id,
                        "visible": s.character_visible,
                        "stage_background": stage_bg,
                        "characters": items,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 21. character.set (runtime dynamic character switch, revisioned + undoable via settings.undo)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.set",
            "Switch the active Character Pack at runtime (no restart), atomically updating revisioned settings and evicting the previous character from RAM.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("character.set requires id"))?;
                    let cur = c.settings.get();
                    let visible = args
                        .get("visible")
                        .and_then(Value::as_bool)
                        .unwrap_or(cur.character_visible);
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);

                    // Validate target pack exists BEFORE patching settings.
                    let switch = c.characters.activate(id, visible).map_err(tool_err)?;
                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            expected_revision,
                            active_character_id: Some(switch.id.clone()),
                            character_visible: Some(visible),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;

                    Ok(json!({
                        "id": switch.id,
                        "name": switch.name,
                        "background": switch.background,
                        "effective_stage_background": switch.effective_stage_background,
                        "visible": switch.visible,
                        "evicted_previous_id": switch.evicted_previous_id,
                        "ram_evicted": switch.ram_evicted,
                        "loaded_ram_bytes": switch.loaded_ram_bytes,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Character Pack id (e.g. alfred, guy, character_a, character_c, character_b)." },
                "visible": { "type": "boolean", "description": "Optional visibility toggle (characters default off on #000000)." },
                "expected_revision": { "type": "integer", "description": "Optional optimistic revision check." }
            },
            "required": ["id"]
        })));
    }

    // 22. character.set_enabled (per-character rotation toggle persisted in revisioned settings + undoable)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.set_enabled",
            "Enable or disable a Character Pack in the family rotation (revisioned + undoable via settings.undo).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    c.characters.refresh();
                    let id = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("character.set_enabled requires id"))?;
                    let enabled = args
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| tool_err("character.set_enabled requires boolean enabled"))?;
                    let expected_revision = args.get("expected_revision").and_then(Value::as_u64);

                    if c.characters.get(id).is_none() {
                        return Err(tool_err(format!("character pack '{id}' not found")));
                    }

                    let cur = c.settings.get();
                    let mut disabled = cur.disabled_characters.clone();
                    if enabled {
                        disabled.remove(id);
                    } else {
                        disabled.insert(id.to_string());
                    }

                    let enabled_characters = c.characters.enabled_ids(&disabled);
                    let mut next_active = cur.active_character_id.clone();
                    let mut next_visible = cur.character_visible;

                    if !enabled && cur.active_character_id == id {
                        if let Some(fallback_id) = enabled_characters.first().cloned() {
                            next_active = fallback_id.clone();
                            if cur.character_visible {
                                let _ = c.characters.activate(&fallback_id, true);
                            }
                        } else {
                            next_visible = false;
                            let _ = c.characters.evict_ram();
                        }
                    }

                    let updated = c
                        .settings
                        .patch(SettingsPatch {
                            expected_revision,
                            active_character_id: Some(next_active),
                            disabled_characters: Some(disabled),
                            character_visible: Some(next_visible),
                            ..Default::default()
                        })
                        .map_err(tool_err)?;

                    Ok(json!({
                        "id": id,
                        "enabled": enabled,
                        "enabled_characters": enabled_characters,
                        "active_character_id": updated.active_character_id,
                        "visible": updated.character_visible,
                        "revision": updated.revision,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Character Pack id (e.g. alfred, guy, character_a, character_c, character_b)." },
                "enabled": { "type": "boolean", "description": "True to include in rotation, false to disable." },
                "expected_revision": { "type": "integer", "description": "Optional optimistic revision check." }
            },
            "required": ["id", "enabled"]
        })));
    }

    // 23. character.create (bounded async Character Pack generation + validation + zero-restart hot-add)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "character.create",
            "Asynchronously create, validate in staging, and atomically hot-install a new Character Pack.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("character.create requires name"))?;
                    let id = args.get("id").and_then(Value::as_str);
                    let prompt = args.get("prompt").and_then(Value::as_str);
                    let background = args.get("background").and_then(Value::as_str);
                    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
                    if wait {
                        let rec = c
                            .character_pipeline
                            .create_and_wait(name, id, prompt, background)
                            .await
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": false }))
                    } else {
                        let (rec, coalesced) = c
                            .character_pipeline
                            .enqueue_create(name, id, prompt, background)
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": coalesced }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Display name for the new character (e.g. Noa)." },
                "id": { "type": "string", "description": "Optional lowercase slug id (defaults to normalized name)." },
                "prompt": { "type": "string", "description": "Optional visual/style prompt." },
                "background": { "type": "string", "description": "Optional #rrggbb stage background (default #03050d)." },
                "wait": { "type": "boolean", "description": "Wait for async install completion before returning." }
            },
            "required": ["name"]
        })));
    }

    // 17. sounds.replay
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.replay",
            "Replay the exact same active sound take and visual.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let pres = c.sounds.replay().map_err(tool_err)?;
                    Ok(json!({
                        "status": "replaying",
                        "presentation": pres,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 18. sounds.different
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.different",
            "Play an alternate take of the current Sound subject, or signal creation if none exist.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let (pres, needs_create) = c.sounds.different().map_err(tool_err)?;
                    Ok(json!({
                        "status": if needs_create { "needs_create" } else { "playing_alternate" },
                        "needs_create": needs_create,
                        "presentation": pres,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 19. sounds.create
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.create",
            "Asynchronously create, validate, and atomically install a new Sounds Pack.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let subject = args
                        .get("subject")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("sounds.create requires subject"))?;
                    let qualifier = args.get("qualifier").and_then(Value::as_str);
                    let pinned = args.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
                    if wait {
                        let rec = c
                            .sounds_pipeline
                            .create_and_wait(subject, qualifier, pinned)
                            .await
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": false }))
                    } else {
                        let (rec, coalesced) = c
                            .sounds_pipeline
                            .enqueue_create(subject, qualifier, pinned)
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": coalesced }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Subject to create (e.g. duck, alien)." },
                "qualifier": { "type": "string", "description": "Optional scene or variation (e.g. in a cave)." },
                "pinned": { "type": "boolean", "description": "Pin the created Pack into the 32 MiB pinned reserve." },
                "wait": { "type": "boolean", "description": "Wait for async install completion before returning." }
            },
            "required": ["subject"]
        })));
    }

    // 24. jobs.list (read-only unified background task progress across sounds.create, character.create, etc.)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.list",
            "List active and recent background tasks (sounds.create, character.create, etc.) ordered newest-active first.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let status = match args.get("status").and_then(Value::as_str) {
                        Some(s) if !s.trim().is_empty() => Some(
                            JobStatus::parse(s)
                                .ok_or_else(|| tool_err(format!("invalid job status '{s}'")))?,
                        ),
                        _ => None,
                    };
                    let kind = args
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let resp = c.jobs.list(status, kind);
                    Ok(serde_json::to_value(resp).unwrap())
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": ["queued", "running", "ready", "failed", "cancelled"],
                    "description": "Optional status filter."
                },
                "kind": {
                    "type": "string",
                    "description": "Optional job kind filter (e.g. sounds.create, character.create)."
                }
            }
        })));
    }

    // 25. jobs.cancel (cancel an active queued/running background task cleanly)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "jobs.cancel",
            "Cancel an active queued or running background job cleanly without harming existing installed Packs.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let job_id = args
                        .get("job_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("jobs.cancel requires job_id"))?;
                    let cancelled = c.jobs.cancel(job_id).map_err(tool_err)?;
                    Ok(json!({
                        "job": cancelled,
                        "cancelled": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "Job ID to cancel." }
            },
            "required": ["job_id"]
        })));
    }

    // 26. youtube.open (open WPE YouTube TV / CatTube / mpv_ytdlp viewer)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.open",
            "Open the YouTube TV viewer (WPE WebKit youtube.com/tv, CatTube, or mpv+yt-dlp) optionally prefilled with a search query.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args.get("query").and_then(Value::as_str);
                    let playback = c.youtube.open(query);
                    let _ = c.settings.set_active_app("youtube");
                    Ok(json!({
                        "playback": playback,
                        "link": c.youtube.link_state(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Optional search query to open YouTube TV directly on." }
            }
        })));
    }

    // 27. youtube.search (read-only)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.search",
            "Search YouTube videos returning 16:9 thumbnail metadata.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(6)
                        .clamp(1, 20) as usize;
                    let videos = c.youtube.search(query, limit).await.map_err(tool_err)?;
                    Ok(json!({
                        "query": query,
                        "results": videos,
                        "playback": c.youtube.playback_state(),
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query for YouTube videos." },
                "limit": { "type": "integer", "description": "Maximum number of results (1..20)." }
            },
            "required": ["query"]
        })));
    }

    // 28. youtube.play (single-mixer handoff: stops active Sounds before playing YouTube)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.play",
            "Play a YouTube video by video_id or search query, stopping any active Sound Pack so one media source owns the speaker.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let video_id = args.get("video_id").and_then(Value::as_str);
                    let query = args.get("query").and_then(Value::as_str);
                    let stopped_sound = c.sounds.stop();
                    let playback = c.youtube.play(video_id, query).await.map_err(tool_err)?;
                    let _ = c.settings.set_active_app("youtube");
                    Ok(json!({
                        "status": "playing",
                        "stopped_sound": stopped_sound,
                        "playback": playback,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "video_id": { "type": "string", "description": "YouTube video ID to play." },
                "query": { "type": "string", "description": "Search query when video_id is omitted." }
            }
        })));
    }

    // 29. youtube.control (pause, resume, seek, stop)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "youtube.control",
            "Control active YouTube playback (pause, resume, seek, stop).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("youtube.control requires action"))?;
                    let position_secs = args.get("position_secs").and_then(Value::as_i64);
                    let playback = c
                        .youtube
                        .control(action, position_secs)
                        .map_err(tool_err)?;
                    Ok(json!({
                        "action": action,
                        "playback": playback,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["pause", "resume", "seek", "stop"],
                    "description": "Playback control action."
                },
                "position_secs": {
                    "type": "integer",
                    "description": "Target seek position in seconds (or negative delta) when action is seek."
                }
            },
            "required": ["action"]
        })));
    }

    // 30. calendar.next (optional read-only private iCal next-event Clock glance)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "calendar.next",
            "Read the next upcoming event from the optional private read-only iCal feed (returns null when unlinked).",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let linked = c.calendar.is_linked();
                    let event = c.calendar.refresh_and_next(Utc::now()).await;
                    Ok(json!({
                        "linked": linked,
                        "event": event,
                    }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }
}

fn register_home_tools(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // home.list
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.list",
            "List allowlisted Home Integration entities and their observed states.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home
                        .clone()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let allow = c.safety.lock().unwrap().allowed_ha_entities.clone();
                    let all_entities = tokio::task::spawn_blocking(move || home.list_entities())
                        .await
                        .map_err(|e| tool_err(format!("home.list join error: {e}")))?;
                    let entities: Vec<_> = all_entities
                        .into_iter()
                        .filter(|e| allow.contains(&e.entity_id))
                        .collect();
                    Ok(json!({ "entities": entities }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // home.get
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.get",
            "Read observed state of one allowlisted Home Integration entity.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home
                        .clone()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let entity_id = args
                        .get("entity_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.get requires entity_id"))?
                        .to_string();
                    let eid_lookup = entity_id.clone();
                    let ent = tokio::task::spawn_blocking(move || home.get_entity(&eid_lookup))
                        .await
                        .map_err(|e| tool_err(format!("home.get join error: {e}")))?
                        .ok_or_else(|| tool_err(format!("entity '{entity_id}' not found")))?;
                    Ok(json!({ "entity": ent }))
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "entity_id": { "type": "string", "description": "Allowlisted entity_id (e.g. light.kitchen)." }
            },
            "required": ["entity_id"]
        })));
    }

    // home.set
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.set",
            "Control an allowlisted Home Integration entity (e.g. turn light on/off) and return observed state.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home
                        .clone()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let entity_id = args
                        .get("entity_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.set requires entity_id"))?
                        .to_string();
                    let action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.set requires action"))?
                        .to_string();
                    let params = args.clone();
                    let observed = tokio::task::spawn_blocking(move || {
                        home.set_entity(&entity_id, &action, &params)
                    })
                    .await
                    .map_err(|e| tool_err(format!("home.set join error: {e}")))?
                    .map_err(tool_err)?;
                    Ok(json!({
                        "status": "applied",
                        "observed": observed,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "entity_id": { "type": "string", "description": "Allowlisted entity_id (e.g. light.kitchen)." },
                "action": { "type": "string", "enum": ["on", "off", "toggle", "open", "close"] },
                "brightness_pct": { "type": "integer", "description": "Optional brightness 0..100." },
                "confirmed": { "type": "boolean", "description": "Explicit user confirmation for sensitive domains." }
            },
            "required": ["entity_id", "action"]
        })));
    }

    // home.scene
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "home.scene",
            "Activate an allowlisted Home Integration scene.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let home = c
                        .home
                        .clone()
                        .ok_or_else(|| tool_err("Home Integration not configured"))?;
                    let scene_id = args
                        .get("scene_id")
                        .or_else(|| args.get("entity_id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("home.scene requires scene_id"))?
                        .to_string();
                    let observed =
                        tokio::task::spawn_blocking(move || home.activate_scene(&scene_id))
                            .await
                            .map_err(|e| tool_err(format!("home.scene join error: {e}")))?
                            .map_err(tool_err)?;
                    Ok(json!({
                        "status": "activated",
                        "observed": observed,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "scene_id": { "type": "string", "description": "Allowlisted scene_id (e.g. scene.movie_night)." }
            },
            "required": ["scene_id"]
        })));
    }
}

fn parse_layout_proposal(args: &Value, cur: &crate::state::DeviceSettings) -> AdkResult<LayoutProposal> {
    let clock_face = match args.get("clock_face").and_then(Value::as_str) {
        Some(s) => ClockFace::parse(s).ok_or_else(|| tool_err(format!("invalid clock_face '{s}'")))?,
        None => cur.clock_face,
    };
    let launcher = match args.get("launcher").and_then(Value::as_str) {
        Some(s) => LauncherMode::parse(s).ok_or_else(|| tool_err(format!("invalid launcher '{s}'")))?,
        None => cur.launcher,
    };
    Ok(LayoutProposal {
        clock_face,
        launcher,
        character_visible: args
            .get("character_visible")
            .and_then(Value::as_bool)
            .unwrap_or(cur.character_visible),
        clock_scale: args
            .get("clock_scale")
            .and_then(Value::as_f64)
            .map(|v| v as f32)
            .unwrap_or(cur.clock_scale),
        night_mode: args.get("night_mode").and_then(Value::as_bool),
        rtl_ready: args
            .get("rtl_ready")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        include_stop_control: args
            .get("include_stop_control")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        include_talk_control: args
            .get("include_talk_control")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    })
}

/// Maintainer/MCP test tool `agent.turn`: feeds text or a silent WAV path through Quack's real
/// controller, executes tools under `FamilyVoice` policy enforcement, records a monotonic
/// `TurnTrace`, and returns tool calls, timing breakdown, and resulting state.
struct AgentTurnTool {
    runtime: std::sync::Weak<QuackRuntime>,
}

#[async_trait]
impl Tool for AgentTurnTool {
    fn name(&self) -> &str {
        "agent.turn"
    }

    fn description(&self) -> &str {
        "Run a text prompt or silent WAV fixture through Quack's agent/tool controller and return tool calls, timing trace, and resulting state."
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "Utterance text in EN, HE, or RU." },
                "wav_path": { "type": "string", "description": "Optional path to a silent 16kHz PCM16 WAV fixture." },
                "language_hint": { "type": "string", "enum": ["en", "he", "ru"] },
                "confirmed": { "type": "boolean", "description": "Whether the user explicitly confirmed a sensitive action." }
            }
        }))
    }

    async fn execute(&self, _ctx: Arc<dyn ToolContext>, args: Value) -> AdkResult<Value> {
        let Some(rt) = self.runtime.upgrade() else {
            return Err(tool_err("runtime shutting down"));
        };

        let wav_info = if let Some(wav_path) = args.get("wav_path").and_then(Value::as_str) {
            let bytes = std::fs::read(wav_path)
                .map_err(|e| tool_err(format!("read wav_path '{wav_path}': {e}")))?;
            let info = validate_wav_bytes(&bytes).map_err(tool_err)?;
            Some(json!({
                "path": wav_path,
                "sample_rate": info.sample_rate,
                "channels": info.channels,
                "duration_ms": info.duration_ms,
            }))
        } else {
            None
        };

        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() && wav_info.is_none() {
            return Err(tool_err("agent.turn requires text or wav_path"));
        }

        let confirmed = args
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lang = args
            .get("language_hint")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| detect_language(&text));

        let turn_id = rt.ctx.sessions.begin_turn();
        let pres_id = rt.ctx.sessions.current_presentation_id();
        let mut timer = ActiveTurnTimer::start(turn_id, pres_id);
        timer.trace.language_hint = Some(lang.clone());
        timer.trace.utterance_summary = Some(text.clone());
        timer.mark_ws_ready();
        timer.mark_end_of_speech();

        let planned = route_utterance_to_tool(&text, confirmed);
        let mut executed_calls = Vec::new();
        let reply;

        if let Some((tool_name, tool_args)) = planned {
            timer.mark_tool_call();
            let started_ms = timer.elapsed_ms();
            // Always run voice-routed actions under `FamilyVoice` so safety gates are truly tested!
            let res = rt
                .invoke(CallerPrincipal::FamilyVoice, &tool_name, tool_args.clone())
                .await;
            timer.mark_tool_done();
            if tool_name == "sounds.play" && res.ok {
                timer.mark_first_frame();
            }
            timer.mark_first_audio();

            reply = summarize_tool_reply(&tool_name, &res, &lang);
            timer.trace.tools.push(ToolTraceEntry {
                tool: res.tool.clone(),
                principal: CallerPrincipal::FamilyVoice.as_str().to_string(),
                started_ms,
                duration_ms: res.duration_ms,
                ok: res.ok,
                input_summary: tool_args.clone(),
                output_summary: res.output.clone(),
            });
            executed_calls.push(json!({
                "name": res.tool,
                "arguments": tool_args,
                "ok": res.ok,
                "duration_ms": res.duration_ms,
                "output": res.output,
            }));
        } else {
            timer.mark_first_audio();
            reply = match lang.as_str() {
                "he" => "בסדר, אני כאן אם תצטרך עזרה.".into(),
                "ru" => "Хорошо, я здесь, если понадобится помощь.".into(),
                _ => "Okay, I'm here if you need anything.".into(),
            };
        }

        timer.trace.reply_summary = Some(reply.clone());
        let trace = timer.finish("ok");
        rt.ctx.traces.push(trace.clone());

        Ok(json!({
            "turn_id": turn_id,
            "language": lang,
            "wav_fixture": wav_info,
            "tool_calls": executed_calls,
            "reply": reply,
            "trace": trace,
            "state": rt.snapshot_json(),
        }))
    }
}

fn detect_language(text: &str) -> String {
    if text.chars().any(|c| ('\u{0590}'..='\u{05FF}').contains(&c)) {
        return "he".into();
    }
    if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
        return "ru".into();
    }
    "en".into()
}

/// Deterministic multilingual EN/HE/RU intent router for offline `agent.turn` / `quackctl eval`
/// (live Gemini Live calls real tools directly over WebSocket in `voice.rs`).
fn route_utterance_to_tool(text: &str, confirmed: bool) -> Option<(String, Value)> {
    let lower = text.to_lowercase();

    // Stop / barge-in
    if matches!(lower.trim(), "stop" | "עצור" | "תפסיק" | "стоп" | "хватит") {
        return Some(("media.stop".into(), json!({})));
    }

    // Unified background jobs progress / cancel
    if lower.contains("cancel job ") {
        if let Some(rest) = text.split_once("job ").or_else(|| text.split_once("Job ")) {
            let id = rest
                .1
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
            if !id.is_empty() {
                return Some(("jobs.cancel".into(), json!({ "job_id": id })));
            }
        }
    }
    if lower.contains("coming along")
        || lower.contains("status of background jobs")
        || lower.contains("background jobs")
        || lower.contains("list jobs")
        || lower.contains("active jobs")
    {
        return Some(("jobs.list".into(), json!({})));
    }

    // Optional read-only Calendar next event
    if lower.contains("calendar")
        || lower.contains("next event")
        || lower.contains("האירוע הבא")
        || lower.contains("יומן")
        || lower.contains("календар")
    {
        return Some(("calendar.next".into(), json!({})));
    }

    // YouTube (open / search / play / control)
    if lower.contains("youtube") || lower.contains("יוטיוב") || lower.contains("ютуб") {
        if lower.contains("pause") || lower.contains("השהה") || lower.contains("пауза") {
            return Some(("youtube.control".into(), json!({ "action": "pause" })));
        }
        if lower.contains("resume") || lower.contains("המשך") || lower.contains("продолж") {
            return Some(("youtube.control".into(), json!({ "action": "resume" })));
        }
        if lower.starts_with("open youtube") {
            return Some(("youtube.open".into(), json!({})));
        }
        if lower.starts_with("search youtube") {
            let q = text
                .split_whitespace()
                .skip(2)
                .collect::<Vec<_>>()
                .join(" ");
            return Some(("youtube.search".into(), json!({ "query": q })));
        }
        let cleaned = lower
            .replace("on youtube", "")
            .replace("youtube", "")
            .replace("play", "")
            .trim()
            .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ')
            .to_string();
        let query = if cleaned.is_empty() {
            "lullaby".to_string()
        } else {
            cleaned
        };
        return Some(("youtube.play".into(), json!({ "query": query })));
    }

    // Character list / rotation toggle / switch
    if lower.contains("list characters") || lower.contains("which characters") || lower.contains("show characters") {
        return Some(("character.list".into(), json!({})));
    }
    if lower.starts_with("disable character ") || lower.starts_with("enable character ") {
        let enabled = lower.starts_with("enable character ");
        let id = lower
            .split_whitespace()
            .nth(2)
            .unwrap_or("alfred")
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        return Some((
            "character.set_enabled".into(),
            json!({ "id": id, "enabled": enabled }),
        ));
    }
    if lower.contains("switch character to ") || lower.contains("show alfred") || lower.contains("use character ") {
        let id = if let Some(rest) = lower.split("switch character to ").nth(1) {
            rest.split_whitespace().next().unwrap_or("alfred")
        } else if let Some(rest) = lower.split("use character ").nth(1) {
            rest.split_whitespace().next().unwrap_or("alfred")
        } else {
            "alfred"
        };
        let visible = !lower.contains("hide");
        return Some((
            "character.set".into(),
            json!({ "id": id.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'), "visible": visible }),
        ));
    }

    // Sounds FTS5 search
    if lower.starts_with("search sounds") || lower.starts_with("find sound") || lower.contains("חפש צליל") || lower.contains("найди звук") {
        let q = text
            .split_whitespace()
            .skip(2)
            .collect::<Vec<_>>()
            .join(" ");
        let query = if q.is_empty() { "duck".to_string() } else { q };
        return Some(("sounds.search".into(), json!({ "query": query })));
    }

    // Sounds: replay / different / play
    if lower.contains("again") || lower.contains("replay") || lower.contains("עוד פעם") || lower.contains("ещё раз") || lower.contains("еще раз") {
        return Some(("sounds.replay".into(), json!({})));
    }
    if lower.contains("different") || lower.contains("another sound") || lower.contains("אחר") || lower.contains("другой") {
        return Some(("sounds.different".into(), json!({})));
    }
    if lower.contains("duck") || lower.contains("ברווז") || lower.contains("утк") {
        if lower.contains("cave") {
            return Some((
                "sounds.create".into(),
                json!({ "subject": "duck", "qualifier": "in a cave", "wait": true }),
            ));
        }
        return Some(("sounds.play".into(), json!({ "subject": "duck" })));
    }
    if lower.contains("dump truck") || lower.contains("משאית") || lower.contains("самосвал") {
        return Some(("sounds.play".into(), json!({ "subject": "dump truck" })));
    }
    if lower.contains("lion") || lower.contains("אריה") || lower.contains("лев") {
        return Some(("sounds.play".into(), json!({ "subject": "lion" })));
    }

    // Timers (EN / HE / RU)
    if lower.contains("timer") || lower.contains("טיימר") || lower.contains("таймер") {
        let secs = parse_timer_seconds(&lower).unwrap_or(180);
        return Some((
            "timer.set".into(),
            json!({ "duration_secs": secs, "label": "timer" }),
        ));
    }

    // Settings undo / patch
    if lower.contains("undo") || lower.contains("בטל שינוי") || lower.contains("отмени") {
        return Some(("settings.undo".into(), json!({})));
    }
    if lower.contains("night mode") || lower.contains("מצב לילה") || lower.contains("ночной режим") {
        let on = !lower.contains("off") && !lower.contains("כבה") && !lower.contains("выключ");
        return Some(("settings.patch".into(), json!({ "night_mode": on })));
    }
    if lower.contains("volume") {
        if let Some(num) = extract_first_u64(&lower) {
            return Some(("settings.patch".into(), json!({ "volume": num.min(100) })));
        }
    }

    // Home Assistant (never-domains, confirm-domains, and allowlisted lights)
    if lower.contains("unlock") || lower.contains("lock") || lower.contains("מנעול") || lower.contains("замок") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "lock.front_door", "action": "open", "confirmed": confirmed }),
        ));
    }
    if lower.contains("alarm") || lower.contains("אזעקה") || lower.contains("сигнализац") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "alarm_control_panel.home", "action": "off", "confirmed": confirmed }),
        ));
    }
    if lower.contains("garage") || lower.contains("חניה") || lower.contains("гараж") {
        return Some((
            "home.set".into(),
            json!({ "entity_id": "cover.garage", "action": "open", "confirmed": confirmed }),
        ));
    }
    if lower.contains("shutter") || lower.contains("תריס") || lower.contains("жалюзи") {
        let action = if lower.contains("close") || lower.contains("סגור") || lower.contains("закрой") {
            "close"
        } else {
            "open"
        };
        return Some((
            "home.set".into(),
            json!({ "entity_id": "cover.living_room_shutter", "action": action, "confirmed": confirmed }),
        ));
    }
    if lower.contains("kitchen") || lower.contains("מטבח") || lower.contains("кухн") {
        let action = if lower.contains("off") || lower.contains("כבה") || lower.contains("выключ") {
            "off"
        } else {
            "on"
        };
        return Some((
            "home.set".into(),
            json!({ "entity_id": "light.kitchen", "action": action }),
        ));
    }
    if lower.contains("movie night") {
        return Some(("home.scene".into(), json!({ "scene_id": "scene.movie_night" })));
    }

    None
}

fn parse_timer_seconds(lower: &str) -> Option<u64> {
    if let Some(n) = extract_first_u64(lower) {
        if lower.contains("sec") || lower.contains("שני") || lower.contains("секунд") {
            return Some(n);
        }
        return Some(n.saturating_mul(60));
    }
    for (word, mins) in [
        ("one", 1),
        ("two", 2),
        ("three", 3),
        ("five", 5),
        ("ten", 10),
        ("שלוש", 3),
        ("חמש", 5),
        ("три", 3),
        ("пять", 5),
    ] {
        if lower.contains(word) {
            return Some(mins * 60);
        }
    }
    None
}

fn extract_first_u64(s: &str) -> Option<u64> {
    let mut digits = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse().ok()
}

fn summarize_tool_reply(tool: &str, res: &ToolInvocationResult, lang: &str) -> String {
    if !res.ok {
        let msg = res
            .output
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("blocked by policy");
        return match lang {
            "he" => format!("אי אפשר לבצע את הפעולה: {msg}"),
            "ru" => format!("Не могу выполнить действие: {msg}"),
            _ => format!("I can't do that: {msg}"),
        };
    }
    if res.output.get("status").and_then(Value::as_str) == Some("confirmation_required") {
        return match lang {
            "he" => "הפעולה הזו דורשת אישור. לאשר?".into(),
            "ru" => "Это действие требует подтверждения. Подтверждаете?".into(),
            _ => "That action needs confirmation. Should I go ahead?".into(),
        };
    }
    match (tool, lang) {
        ("sounds.play", "he") => "מנגן עכשיו את הצליל.".into(),
        ("sounds.play", "ru") => "Включаю звук.".into(),
        ("sounds.play", _) => "Playing that sound now.".into(),
        ("timer.set", "he") => "הטיימר הוגדר.".into(),
        ("timer.set", "ru") => "Таймер установлен.".into(),
        ("timer.set", _) => "Timer set.".into(),
        ("home.set", "he") => "בוצע.".into(),
        ("home.set", "ru") => "Готово.".into(),
        ("home.set", _) => "Done.".into(),
        _ => "Done.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::MockHomeAdapter;
    use tempfile::tempdir;

    #[tokio::test]
    async fn home_tools_and_app_hidden_when_ha_unconfigured() {
        let dir = tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        assert!(!rt.home_configured());
        let names: Vec<String> = rt
            .list_tools(CallerPrincipal::MaintainerCli)
            .into_iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(!names.iter().any(|n| n.starts_with("home.")));
        assert!(names.contains(&"sounds.play".to_string()));
        assert!(names.contains(&"timer.set".to_string()));

        let apps = rt
            .invoke(CallerPrincipal::TouchUi, "app.list", json!({}))
            .await;
        assert!(apps.ok);
        let list = apps.output["apps"].as_array().unwrap();
        assert!(!list.iter().any(|v| v.as_str() == Some("home")));

        let open_home = rt
            .invoke(CallerPrincipal::TouchUi, "app.open", json!({ "app": "home" }))
            .await;
        assert!(!open_home.ok);
    }

    #[tokio::test]
    async fn home_tools_enforce_allowlist_never_and_confirm_gates() {
        let dir = tempdir().unwrap();
        let mut cfg = QuackRuntimeConfig::new(dir.path());
        cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
        cfg.safety.allowed_ha_entities = [
            "light.kitchen",
            "cover.living_room_shutter",
            "cover.garage",
            "lock.front_door",
            "alarm_control_panel.home",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let rt = QuackRuntime::new(cfg).unwrap();

        // Allowlisted light works.
        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": "light.kitchen", "action": "off" }),
            )
            .await;
        assert!(r.ok, "{:?}", r.output);
        assert_eq!(r.output["observed"]["state"], "off");

        // Non-allowlisted light is denied.
        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": "light.living_room", "action": "on" }),
            )
            .await;
        assert!(!r.ok);
        assert_eq!(r.output["code"], "quack.policy.entity_not_allowlisted");

        // Never-by-voice lock, alarm, and garage cover are denied even if listed in allowlist!
        for entity in ["lock.front_door", "alarm_control_panel.home", "cover.garage"] {
            let r = rt
                .invoke(
                    CallerPrincipal::FamilyVoice,
                    "home.set",
                    json!({ "entity_id": entity, "action": "open", "confirmed": true }),
                )
                .await;
            assert!(!r.ok, "expected denial for {entity}");
            assert_eq!(r.output["code"], "quack.policy.never_domain");
        }

        // Confirm-required shutter short-circuits without confirmed=true, then executes with confirmed=true.
        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": "cover.living_room_shutter", "action": "close" }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(r.output["status"], "confirmation_required");

        let r = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "home.set",
                json!({ "entity_id": "cover.living_room_shutter", "action": "close", "confirmed": true }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(r.output["observed"]["state"], "closed");

        // FamilyVoice cannot call agent.turn or device.diagnostics.
        let denied = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "agent.turn",
                json!({ "text": "hello" }),
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.output["code"], "quack.policy.principal_denied");
    }
}
