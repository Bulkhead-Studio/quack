// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Project Quack pure-Rust appliance bridge: connects `quack-agent`'s unified `QuackRuntime`,
//! direct realtime `VoiceSession` loop, and inbound Streamable HTTP MCP server to the Slint
//! `Screen` (`CompanionWindow`) and dynamic `CharacterSwitcher`.
//!
//! Design guarantees:
//! - **Zero Wyoming / Zero Vosk Reflex dependency:** Direct voice turns stream PCM16 / prompts
//!   straight to `VoiceSession` and execute tool calls against `QuackRuntime` (`FamilyVoice`).
//! - **Clean No-HA Boot:** `HttpHomeAssistantAdapter` is attached ONLY when `home_assistant.url`
//!   is configured; otherwise `home.*` tools and Home UI tiles stay hidden cleanly.
//! - **Single Source of Truth:** Voice, Slint touchscreen callbacks (`TouchUi`), `quackctl`, and
//!   inbound MCP (`ExternalMcp`) all route through the exact same `QuackRuntime` Tool Registry.
//! - **100% Silent in Tests:** `run_direct_voice_turn` never opens ALSA/speakers; audio deltas
//!   are accounted for without touching audio hardware.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quack_agent::calendar_ical::CalendarService;
use quack_agent::home_ha::HttpHomeAssistantAdapter;
use quack_agent::jobs::JobStatus;
use quack_agent::lyrics::{SyncedLyrics, active_lyric_window};
use quack_agent::mcp_server;
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::{ClockFace, LauncherMode};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig, ToolInvocationResult};
use quack_agent::trace::{ActiveTurnTimer, ToolTraceEntry};
use quack_agent::voice::{VoiceEvent, VoiceSession};
use quack_agent::youtube::{
    FixtureYouTubeProvider, YouTubeLinkState, YouTubeService, YouTubeStatus, YouTubeViewerBackend,
};
use serde_json::{Value, json};
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::config::Config;
use crate::ui::character_switch::CharacterSwitcher;
use crate::ui::{
    CardView, CharacterTileView, HomeSceneView, HomeTileView, JobCardView, QuackSettingsView,
    Screen, SoundPackTileView, TimerLineView,
};

/// 20 ms of 16 kHz mono 16-bit PCM = 320 samples = 640 bytes.
const VOICE_PCM16_CHUNK_BYTES: usize = 640;

/// Default timeout while awaiting the next `VoiceEvent` during a direct voice turn.
const DIRECT_VOICE_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Structured outcome of one direct voice turn (bypassing Wyoming and Vosk reflexes).
#[derive(Debug, Clone)]
pub struct DirectVoiceTurnOutcome {
    pub turn_id: u64,
    pub presentation_id: u64,
    pub interrupted: bool,
    pub input_transcript: String,
    pub output_transcript: String,
    pub text_deltas: Vec<String>,
    pub audio_pcm24k_bytes: usize,
    pub tool_calls: Vec<ToolInvocationResult>,
    pub stale_events_dropped: usize,
}

struct ActiveLyricsState {
    lyrics: SyncedLyrics,
    position_ms: u64,
}

/// Top-level Project Quack controller owning the shared Tokio runtime, `QuackRuntime`,
/// optional inbound MCP HTTP server handle, and UI projection state.
pub struct QuackApplianceController {
    tokio_rt: tokio::runtime::Runtime,
    runtime: Arc<QuackRuntime>,
    language: String,
    characters_dir: PathBuf,
    airplay_device_name: String,
    airplay_hls_enabled: bool,
    mcp_server: Mutex<Option<(SocketAddr, tokio::task::JoinHandle<()>)>>,
    active_lyrics: Mutex<Option<ActiveLyricsState>>,
}

impl QuackApplianceController {
    /// Construct a controller directly from `home-companion`'s `Config`.
    pub fn from_config(cfg: &Config) -> Result<Arc<Self>, String> {
        Self::from_config_with_override(cfg, None)
    }

    /// Construct a controller from `Config` with an optional explicit `QuackRuntimeConfig` override
    /// (useful for deterministic offline/headless tests).
    pub fn from_config_with_override(
        cfg: &Config,
        override_rt_cfg: Option<QuackRuntimeConfig>,
    ) -> Result<Arc<Self>, String> {
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("quack-tokio")
            .enable_all()
            .build()
            .map_err(|e| format!("create quack tokio runtime: {e}"))?;

        let characters_dir = resolve_characters_dir(cfg);
        let rt_cfg = match override_rt_cfg {
            Some(c) => c,
            None => build_runtime_config(cfg, &characters_dir)?,
        };
        let runtime = QuackRuntime::new(rt_cfg)?;

        let language = if cfg.character.language.trim().is_empty() {
            "en".to_string()
        } else {
            cfg.character.language.clone()
        };

        Ok(Arc::new(Self {
            tokio_rt,
            runtime,
            language,
            characters_dir,
            airplay_device_name: cfg.satellite.name.clone(),
            airplay_hls_enabled: cfg.airplay.enabled,
            mcp_server: Mutex::new(None),
            active_lyrics: Mutex::new(None),
        }))
    }

    pub fn runtime(&self) -> &Arc<QuackRuntime> {
        &self.runtime
    }

    pub fn characters_dir(&self) -> &Path {
        &self.characters_dir
    }

    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.tokio_rt.handle().clone()
    }

    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.tokio_rt.block_on(f)
    }

    /// Synchronously invoke any Quack tool through the single governed `QuackRuntime` registry.
    pub fn invoke_sync(
        &self,
        principal: CallerPrincipal,
        name: &str,
        args: Value,
    ) -> ToolInvocationResult {
        self.tokio_rt
            .block_on(self.runtime.invoke(principal, name, args))
    }

    /// Update the active synced lyrics state projected onto the Music Lyrics 4-line window.
    pub fn set_active_lyrics(&self, lyrics: Option<SyncedLyrics>, position_ms: u64) {
        let mut guard = self.active_lyrics.lock().unwrap();
        *guard = lyrics.map(|l| ActiveLyricsState {
            lyrics: l,
            position_ms,
        });
    }

    /// Start the inbound Streamable HTTP JSON-RPC 2.0 MCP server on `bind_addr`
    /// (supports `"127.0.0.1:0"` for ephemeral test ports) and return the bound `SocketAddr`.
    pub fn start_mcp_http(&self, bind_addr: &str) -> Result<SocketAddr, String> {
        let (listener, local_addr) = self
            .tokio_rt
            .block_on(mcp_server::bind_http(bind_addr))
            .map_err(|e| format!("bind quack MCP HTTP on {bind_addr}: {e}"))?;

        let runtime = Arc::clone(&self.runtime);
        let handle = self.tokio_rt.spawn(async move {
            if let Err(e) =
                mcp_server::serve_http(runtime, CallerPrincipal::ExternalMcp, listener, Vec::new())
                    .await
            {
                log::warn!(event = "quack_mcp_stopped", error = e.to_string().as_str(); "quack MCP HTTP stopped: {e}");
            }
        });

        let mut slot = self.mcp_server.lock().unwrap();
        if let Some((_, prev)) = slot.replace((local_addr, handle)) {
            prev.abort();
        }
        Ok(local_addr)
    }

    /// Return the bound MCP HTTP socket address if the server is currently running.
    pub fn mcp_addr(&self) -> Option<SocketAddr> {
        self.mcp_server.lock().unwrap().as_ref().map(|(a, _)| *a)
    }

    /// Stop the inbound MCP HTTP server if running.
    pub fn stop_mcp_http(&self) {
        if let Some((_, handle)) = self.mcp_server.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Execute one direct voice turn bypassing Wyoming and Alfred's blocking Vosk `crates/reflex`
    /// pipeline completely.
    ///
    /// Streams optional 16 kHz PCM16 audio chunks and/or a text prompt directly to `session`,
    /// dispatches any `VoiceEvent::ToolCall` against `QuackRuntime` (`CallerPrincipal::FamilyVoice`),
    /// returns tool results back to `session`, enforces monotonic `turn_id` fencing on barge-in /
    /// interrupt, and records the completed `TurnTrace` in `runtime.ctx.traces`.
    pub fn run_direct_voice_turn(
        &self,
        session: &dyn VoiceSession,
        user_input: &str,
        pcm_fixture: Option<&[u8]>,
    ) -> Result<DirectVoiceTurnOutcome, String> {
        self.tokio_rt.block_on(async {
            let sessions = &self.runtime.ctx.sessions;
            let turn_id = sessions.begin_turn();
            let presentation_id = sessions.current_presentation_id();
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            if !user_input.trim().is_empty() {
                timer.trace.utterance_summary = Some(user_input.to_string());
            }

            // Stream optional 16 kHz PCM16 audio fixture directly (zero Vosk reflex buffering).
            if let Some(pcm) = pcm_fixture {
                for chunk in pcm.chunks(VOICE_PCM16_CHUNK_BYTES) {
                    session.send_pcm16_16k(chunk).await?;
                }
                session.commit_audio().await?;
            }
            if !user_input.trim().is_empty() {
                session.send_text(user_input).await?;
            }
            timer.mark_end_of_speech();

            let mut interrupted = false;
            let mut input_transcript = String::new();
            let mut output_transcript = String::new();
            let mut text_deltas = Vec::new();
            let mut audio_pcm24k_bytes = 0usize;
            let mut tool_calls = Vec::new();
            let mut stale_events_dropped = 0usize;

            loop {
                let maybe_evt = session.next_event(DIRECT_VOICE_EVENT_TIMEOUT).await?;
                let Some(evt) = maybe_evt else {
                    break;
                };

                match evt {
                    VoiceEvent::SessionReady => {
                        timer.mark_ws_ready();
                    }
                    VoiceEvent::ResumeToken(tok) => {
                        sessions.set_resume_token(tok);
                    }
                    VoiceEvent::InputTranscript(s) => {
                        input_transcript.push_str(&s);
                        if timer.trace.utterance_summary.is_none() && !input_transcript.is_empty() {
                            timer.trace.utterance_summary = Some(input_transcript.clone());
                        }
                    }
                    VoiceEvent::OutputTranscript(s) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        output_transcript.push_str(&s);
                    }
                    VoiceEvent::TextDelta(s) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        text_deltas.push(s);
                    }
                    VoiceEvent::AudioPcm24k(bytes) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            self.runtime.ctx.traces.record_dropped_stale_audio(1);
                            continue;
                        }
                        timer.mark_first_audio();
                        audio_pcm24k_bytes += bytes.len();
                    }
                    VoiceEvent::ToolCall {
                        call_id,
                        name,
                        arguments,
                    } => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        timer.mark_tool_call();
                        let started_ms = timer.elapsed_ms();
                        let res = self
                            .runtime
                            .invoke(CallerPrincipal::FamilyVoice, &name, arguments.clone())
                            .await;
                        timer.mark_tool_done();
                        if res.tool == "sounds.play" && res.ok {
                            timer.mark_first_frame();
                        }
                        timer.trace.tools.push(ToolTraceEntry {
                            tool: res.tool.clone(),
                            principal: CallerPrincipal::FamilyVoice.as_str().to_string(),
                            started_ms,
                            duration_ms: res.duration_ms,
                            ok: res.ok,
                            input_summary: arguments,
                            output_summary: res.output.clone(),
                        });
                        // Only deliver tool output back if this turn has not been superseded.
                        if sessions.is_turn_current(turn_id) {
                            session
                                .send_tool_response(&call_id, &name, res.output.clone())
                                .await?;
                        } else {
                            stale_events_dropped += 1;
                        }
                        tool_calls.push(res);
                    }
                    VoiceEvent::Interrupted => {
                        sessions.barge_in();
                        timer.mark_barge_in();
                        interrupted = true;
                        break;
                    }
                    VoiceEvent::TurnComplete => {
                        break;
                    }
                    VoiceEvent::Error(err_msg) => {
                        timer.trace.reply_summary = Some(err_msg.clone());
                        self.runtime.ctx.traces.push(timer.finish("error"));
                        return Err(err_msg);
                    }
                }
            }

            let reply_summary = if !output_transcript.is_empty() {
                Some(output_transcript.clone())
            } else if !text_deltas.is_empty() {
                Some(text_deltas.join(""))
            } else {
                None
            };
            timer.trace.reply_summary = reply_summary;
            let status = if interrupted { "interrupted" } else { "ok" };
            self.runtime.ctx.traces.push(timer.finish(status));

            Ok(DirectVoiceTurnOutcome {
                turn_id,
                presentation_id,
                interrupted,
                input_transcript,
                output_transcript,
                text_deltas,
                audio_pcm24k_bytes,
                tool_calls,
                stale_events_dropped,
            })
        })
    }

    /// Synchronously project the current `QuackRuntime` state onto a Slint `Screen`
    /// (and optional dynamic `CharacterSwitcher`).
    pub fn sync_runtime_to_screen(
        &self,
        screen: &impl Screen,
        char_switcher: Option<&mut CharacterSwitcher>,
    ) {
        let ctx = &self.runtime.ctx;
        let settings = ctx.settings.get();
        let undo_depth = ctx.settings.undo_depth();
        let ha_configured = self.runtime.home_configured();

        // 1. Settings, clock face, launcher mode, Night mode, volume, and Quack Settings page.
        let ui_clock_face = clock_face_to_ui(settings.clock_face);
        let ui_launcher = launcher_to_ui(settings.launcher);
        let is_night = settings.night_mode || settings.clock_face == ClockFace::Night;

        screen.set_ha_configured(ha_configured);
        screen.set_clock_face(ui_clock_face);
        screen.set_apps_layout(ui_launcher);
        screen.set_night(is_night, "", false);
        screen.set_volume(settings.volume, false);

        let yt_link_state = ctx.youtube.link_state();
        let yt_status = match &yt_link_state {
            YouTubeLinkState::Unlinked => "TV code".to_string(),
            YouTubeLinkState::PendingCode { user_code, .. } => format!("Code {user_code}"),
            YouTubeLinkState::Linked { account_label } => format!("Linked · {account_label}"),
        };
        let cal_status = if ctx.calendar.is_linked() {
            "Linked"
        } else {
            "Not linked"
        };
        let ha_status = if ha_configured {
            "Connected"
        } else {
            "Not configured"
        };
        let airplay_status = if self.airplay_hls_enabled {
            "HLS ready"
        } else {
            "Off"
        };

        screen.set_quack_settings(&QuackSettingsView {
            clock_face: ui_clock_face.to_string(),
            apps_layout: ui_launcher.to_string(),
            speech_pace: speech_pace_label(settings.speech_pace).to_string(),
            volume: settings.volume as i32,
            brightness: settings.brightness as i32,
            night_schedule: "23:00 – 07:00".to_string(),
            ha_status: ha_status.to_string(),
            youtube_status: yt_status,
            calendar_status: cal_status.to_string(),
            airplay_status: airplay_status.to_string(),
            revision: settings.revision as i32,
            can_undo: undo_depth > 0,
        });
        screen.set_airplay_meta(&self.airplay_device_name, self.airplay_hls_enabled);

        // 2. Active Character & Character Library (off-by-default on pure #000000).
        ctx.characters.refresh();
        screen.set_character_id(&settings.active_character_id);
        if settings.character_visible {
            if let Some(switcher) = char_switcher {
                if switcher.active_id() != Some(settings.active_character_id.as_str()) {
                    if switcher
                        .request_switch(screen, &settings.active_character_id, &self.language)
                        .is_ok()
                    {
                        let _ = switcher.wait_and_apply(
                            screen,
                            character::State::Idle,
                            Duration::from_secs(3),
                        );
                        switcher.finish_transition(screen);
                    }
                }
            } else if let Some(pack) = ctx.characters.get(&settings.active_character_id) {
                screen.set_character_name(&pack.name);
                if let Some((r, g, b)) = parse_hex_rgb(&pack.background) {
                    screen.set_character_background(Color::from_rgb_u8(r, g, b));
                }
            }
            screen.set_character_visible(true);
        } else {
            screen.set_character_visible(false);
            if let Some(switcher) = char_switcher
                && switcher.active_id().is_some()
            {
                switcher.evict_active(screen);
            }
        }

        let char_tiles: Vec<CharacterTileView> = ctx
            .characters
            .list(
                &settings.active_character_id,
                settings.character_visible,
                &settings.disabled_characters,
            )
            .into_iter()
            .map(|c| {
                let (r, g, b) = parse_hex_rgb(&c.background).unwrap_or((0x03, 0x05, 0x0d));
                CharacterTileView {
                    id: c.id,
                    name: c.name,
                    bg: Color::from_rgb_u8(r, g, b),
                    thumb: Image::default(),
                    active: c.active,
                    enabled: c.enabled,
                    generating: false,
                    stage: String::new(),
                    progress: 1.0,
                    just_settled: false,
                }
            })
            .collect();
        screen.set_character_library_tiles(&char_tiles);

        // 3. Unified JobRegistry -> Clock & Jobs sheet.
        let job_views: Vec<JobCardView> = ctx
            .jobs
            .list(None, None)
            .jobs
            .into_iter()
            .map(|j| {
                let status = job_status_str(j.status).to_string();
                let action_label = if j.status == JobStatus::Ready {
                    match j.kind.as_str() {
                        "sounds.create" => "Play".to_string(),
                        "character.create" => "Meet".to_string(),
                        _ => "Open".to_string(),
                    }
                } else {
                    String::new()
                };
                JobCardView {
                    id: j.job_id,
                    kind: j.kind,
                    label: j.label,
                    status,
                    stage: j.stage,
                    progress: j.progress.clamp(0.0, 1.0),
                    action_label,
                    error: j.error.unwrap_or_default(),
                }
            })
            .collect();
        screen.set_jobs(&job_views);

        // 4. Active Timers -> Clock CardView rows + Timers page rows.
        let timers = ctx.timers.list();
        let mut cards = Vec::with_capacity(timers.len());
        let mut timer_rows = Vec::with_capacity(timers.len());
        for t in timers {
            let rem_secs = t.remaining_secs();
            let fraction = if t.duration_secs > 0 {
                (rem_secs as f32 / t.duration_secs as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let left = fmt_mmss(rem_secs);
            cards.push(CardView {
                kind: "timer",
                title: t.label.clone(),
                text: String::new(),
                left: left.clone(),
                remaining: fraction,
                paused: false,
            });
            timer_rows.push(TimerLineView {
                id: t.id,
                name: t.label,
                detail: fmt_mmss(t.duration_secs),
                left,
                remaining: fraction,
                paused: false,
            });
        }
        screen.set_cards(&cards);
        screen.set_timer_rows(&timer_rows);

        // 5. Optional CalendarService -> Clock next-event glance (hidden cleanly when unlinked).
        if let Some(ev) = ctx.calendar.cached_next_now() {
            screen.set_calendar_glance(true, &ev.title, &ev.when_label);
        } else {
            screen.set_calendar_glance(false, "", "");
        }

        // 6. Optional HomeAdapter -> Home App tiles & scenes (empty/hidden when HA unconfigured).
        if let Some(home) = &ctx.home {
            let allow = ctx.safety.lock().unwrap().allowed_ha_entities.clone();
            let entities = home.list_entities();
            let mut tiles = Vec::new();
            let mut scenes = Vec::new();
            for ent in entities {
                if !allow.is_empty() && !allow.contains(&ent.entity_id) {
                    continue;
                }
                if ent.domain == "scene" {
                    scenes.push(HomeSceneView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                    });
                } else {
                    let is_on = matches!(
                        ent.state.to_ascii_lowercase().as_str(),
                        "on" | "open" | "playing" | "heat" | "cool"
                    );
                    let detail = ent
                        .attributes
                        .get("brightness_pct")
                        .and_then(Value::as_u64)
                        .map(|pct| format!("{pct}%"))
                        .unwrap_or_else(|| ent.state.clone());
                    tiles.push(HomeTileView {
                        id: ent.entity_id,
                        name: ent.friendly_name,
                        room: ent.device_class,
                        kind: ent.domain,
                        on: is_on,
                        detail,
                    });
                }
            }
            screen.set_home_tiles(&tiles);
            screen.set_home_scenes(&scenes);
        } else {
            screen.set_home_tiles(&[]);
            screen.set_home_scenes(&[]);
        }

        // 7. YouTubeService playback state.
        let yt = ctx.youtube.playback_state();
        let yt_playing = matches!(yt.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        let yt_paused = yt.status == YouTubeStatus::Paused;
        let yt_progress = if yt.duration_secs > 0 {
            (yt.position_secs as f32 / yt.duration_secs as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        screen.set_youtube_playback(
            yt_playing,
            Image::default(),
            yt.title.as_deref().unwrap_or(""),
            yt.channel.as_deref().unwrap_or(""),
            &fmt_mmss(yt.position_secs),
            &fmt_mmss(yt.duration_secs),
            yt_progress,
            yt_paused,
        );

        // 8. Sounds active stage + Grid Library metadata.
        let sound_tiles: Vec<SoundPackTileView> = ctx
            .sounds
            .list_packs()
            .into_iter()
            .map(|p| SoundPackTileView {
                id: p.id,
                title: p.title,
                subtitle: p.subject,
                thumb: Image::default(),
                pinned: p.pinned,
                generated: p.generated,
                generating: false,
                stage: String::new(),
                progress: 1.0,
                just_settled: false,
            })
            .collect();
        screen.set_sounds_library_packs(&sound_tiles);

        if let Some(active_sound) = ctx.sounds.active() {
            if active_sound.playing {
                let img = load_image_if_exists(Path::new(&active_sound.visual_path));
                screen.set_sounds_fullbleed(
                    &active_sound.title,
                    &active_sound.take_id,
                    img,
                    active_sound.generated,
                    "",
                );
            } else {
                screen.clear_sounds_fullbleed();
            }
        } else {
            screen.clear_sounds_fullbleed();
        }

        // 9. Synced Lyrics 4-line window (Apple Music–style).
        if let Some(ref lyr) = *self.active_lyrics.lock().unwrap() {
            let win = active_lyric_window(&lyr.lyrics.lines, lyr.position_ms);
            screen.set_music_lyrics(
                win.prev_line.as_deref().unwrap_or(""),
                win.current_line.as_deref().unwrap_or(""),
                win.next_line.as_deref().unwrap_or(""),
                win.next_line_2.as_deref().unwrap_or(""),
            );
        } else {
            screen.set_music_lyrics("", "", "", "");
        }
    }

    /// Bind Slint touchscreen callbacks straight into `QuackRuntime` (`CallerPrincipal::TouchUi`)
    /// so touch, voice, `quackctl`, and MCP share ONE single governed Rust Tool Registry.
    pub fn wire_screen_callbacks(screen: &impl Screen, controller: Arc<QuackApplianceController>) {
        {
            let c = Arc::clone(&controller);
            screen.on_character_visible_changed(move |visible| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "character_visible": visible }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_switch_requested(move |id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "character.set",
                    json!({ "id": id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_character_enabled_toggled(move |id, enabled| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "character.set_enabled",
                    json!({ "id": id, "enabled": enabled }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_apps_layout_changed(move |layout| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "launcher": layout }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_app_opened(move |app| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "app.open",
                    json!({ "app": app }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_pin_toggled(move |pack_id| {
                let currently_pinned = c
                    .runtime()
                    .ctx
                    .sounds
                    .get_pack(&pack_id)
                    .is_some_and(|p| p.pinned);
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "sounds.pin",
                    json!({ "canonical_id": pack_id, "pinned": !currently_pinned }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_again(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "sounds.replay", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_different(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "sounds.different", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_sounds_stop(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_job_cancel_clicked(move |job_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "jobs.cancel",
                    json!({ "job_id": job_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_settings_undo(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_voice_tool_undo(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "settings.undo", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_clock_face_changed(move |face| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "clock_face": face }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_volume_changed(move |vol| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "volume": vol.clamp(0, 100) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_brightness_changed(move |b| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "settings.patch",
                    json!({ "brightness": b.clamp(0, 100) }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_tile_toggled(move |entity_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "home.set",
                    json!({ "entity_id": entity_id, "action": "toggle" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_home_scene_clicked(move |scene_id| {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "home.scene",
                    json!({ "scene_id": scene_id }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_youtube_stop(move || {
                let _ = c.invoke_sync(
                    CallerPrincipal::TouchUi,
                    "youtube.control",
                    json!({ "action": "stop" }),
                );
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_stop_clicked(move || {
                let _ = c.invoke_sync(CallerPrincipal::TouchUi, "media.stop", json!({}));
            });
        }
    }
}

impl Drop for QuackApplianceController {
    fn drop(&mut self) {
        self.stop_mcp_http();
    }
}

fn resolve_characters_dir(cfg: &Config) -> PathBuf {
    if !cfg.quack.characters_dir.trim().is_empty() {
        return PathBuf::from(&cfg.quack.characters_dir);
    }
    if let Some(parent) = Path::new(&cfg.character.dir)
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
    {
        return parent.to_path_buf();
    }
    character::repo_characters()
}

fn build_runtime_config(cfg: &Config, characters_dir: &Path) -> Result<QuackRuntimeConfig, String> {
    let data_dir = cfg.state_dir();
    let mut rt_cfg = QuackRuntimeConfig::new(data_dir);
    rt_cfg.characters_dir = Some(characters_dir.to_path_buf());
    rt_cfg.archive_dir = (!cfg.quack.archive_dir.trim().is_empty())
        .then(|| PathBuf::from(&cfg.quack.archive_dir));

    // Home Assistant adapter: ONLY wired when `home_assistant.url` is configured.
    // Clean no-HA boot when empty (zero HA credentials or server required).
    if !cfg.home_assistant.url.trim().is_empty() {
        let token = std::env::var("QUACK_HA_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let p = Path::new(&cfg.home_assistant.token_file);
                std::fs::read_to_string(p)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        if let Some(tok) = token {
            let adapter = HttpHomeAssistantAdapter::new(&cfg.home_assistant.url, tok, None)?;
            rt_cfg.home_adapter = Some(Arc::new(adapter));
        } else {
            log::warn!(
                "home_assistant.url is set but no token found in QUACK_HA_TOKEN or {}: starting without Home tools",
                cfg.home_assistant.token_file
            );
        }
    }
    if !cfg.quack.ha_allowed_entities.is_empty() {
        rt_cfg.safety.allowed_ha_entities = cfg.quack.ha_allowed_entities.iter().cloned().collect();
    }

    // Optional read-only iCal Calendar service (hidden cleanly when URL is empty).
    if !cfg.quack.calendar_ics_url.trim().is_empty() {
        let cal = CalendarService::from_feed_url(&cfg.quack.calendar_ics_url, None)?;
        rt_cfg.calendar_service = Some(Arc::new(cal));
    }

    // YouTube TV viewer backend (`wpe_tv` | `cattube` | `mpv_ytdlp`).
    let viewer_backend = match cfg.quack.youtube_viewer.trim().to_ascii_lowercase().as_str() {
        "cattube" => YouTubeViewerBackend::CatTube,
        "mpv_ytdlp" => YouTubeViewerBackend::MpvYtDlp,
        _ => YouTubeViewerBackend::WpeTv,
    };
    let yt = YouTubeService::with_backend(
        Arc::new(FixtureYouTubeProvider::default()),
        viewer_backend,
        None,
    )?;
    rt_cfg.youtube_service = Some(Arc::new(yt));

    Ok(rt_cfg)
}

fn clock_face_to_ui(face: ClockFace) -> &'static str {
    match face {
        ClockFace::Flip => "flip",
        ClockFace::MintLight => "minimal",
        ClockFace::Night => "night",
    }
}

fn launcher_to_ui(mode: LauncherMode) -> &'static str {
    match mode {
        LauncherMode::Carousel => "carousel",
        LauncherMode::Watch => "watch",
        LauncherMode::Grid => "grid",
    }
}

fn speech_pace_label(pace: f32) -> &'static str {
    if pace < 0.9 {
        "calm"
    } else if pace > 1.1 {
        "brisk"
    } else {
        "normal"
    }
}

fn job_status_str(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::Ready => "ready",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

fn fmt_mmss(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
    let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
    let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
    Some((r, g, b))
}

fn load_image_if_exists(path: &Path) -> Image {
    if !path.is_file() {
        return Image::default();
    }
    let Ok(dyn_img) = image::open(path) else {
        return Image::default();
    };
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let out = buf.make_mut_slice();
    for (dst, px) in out.iter_mut().zip(rgba.pixels()) {
        *dst = Rgba8Pixel {
            r: px[0],
            g: px[1],
            b: px[2],
            a: px[3],
        };
    }
    Image::from_rgba8(buf)
}
