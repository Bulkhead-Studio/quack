// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Direct and live voice turn execution, audio draining, and VoiceFacade helpers.

use quack_agent::health::{
    classify_transcript_script, compute_self_echo_ratio, detect_duplicate_tts_phrase,
    launch_tool_family,
};
use quack_agent::jobs::JobEvent;
use quack_agent::trace::{
    BargeInSource, BargeInVadTelemetry, TranscriptClass, TurnTrace, VoiceCue, WakeFeedbackKind,
};
use quack_agent::voice::VoiceToolCallIds;
use quack_agent::voice_memory::VoiceMemoryRequest;

use super::*;
use crate::core::DialogueUpdate;

/// Self-echo overlap ratio threshold (`>= 0.65`) within [`SELF_ECHO_TAIL_WINDOW`] after assistant
/// playback stops, suppressing verbatim acoustic echo loops without blocking intentional repeats.
const SELF_ECHO_SUPPRESS_THRESHOLD: f32 = 0.65;
const SELF_ECHO_TAIL_WINDOW: Duration = Duration::from_millis(2_500);

use turn_fences::{
    CloseClaim, LocalVadEosFallback, SetTraceBargeInSource, SetTraceF32, SetTraceString,
    SetTraceTranscriptClass, SetTraceWakeFeedback, SilentAckCloseFence, confirm_turn_wake_once,
    is_turn_confirmable_for_wake,
};
pub(crate) use turn_fences::should_clear_resume_token_on_exit;

fn compute_wake_pack_sha256(pack: Option<&wakeword::WhisperWakePack>) -> Option<String> {
    let sums_path = pack?.dir.join("SHA256SUMS");
    let bytes = std::fs::read(sums_path).ok()?;
    (!bytes.is_empty()).then(|| quack_agent::security::sha256_hex(&bytes))
}

const LOCAL_REALTIME_UNREACHABLE_COOLDOWN: Duration = Duration::from_secs(300);

fn normalize_git_sha(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
        .map(str::to_owned)
}

fn resolve_runtime_git_sha() -> Option<String> {
    normalize_git_sha(option_env!("QUACK_GIT_SHA"))
        .or_else(|| normalize_git_sha(option_env!("GIT_SHA")))
        .or_else(|| {
            std::env::var("QUACK_GIT_SHA")
                .ok()
                .and_then(|s| normalize_git_sha(Some(&s)))
        })
        .or_else(|| normalize_git_sha(Some(quack_agent::build_git_sha())))
}

fn local_realtime_error_allows_fallback(
    err: &quack_agent::LocalRealtimeError,
    pref: quack_agent::VoiceProviderPreference,
    has_more: bool,
) -> bool {
    has_more
        && (err.is_fallback_eligible()
            || (pref == quack_agent::VoiceProviderPreference::Auto
                && err.is_auto_fallback_eligible()))
}

fn compute_native_revision_deadline(
    now: tokio::time::Instant,
    last_input_transcript_at: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    let wait = Duration::from_millis(quack_agent::voice::spoken::REVISION_WAIT_MS);
    let remaining = match last_input_transcript_at {
        Some(last) => wait.saturating_sub(now.saturating_duration_since(last)),
        None => wait,
    };
    (!remaining.is_zero()).then(|| now + remaining)
}

fn slide_native_revision_deadline(
    current: tokio::time::Instant,
    cap: tokio::time::Instant,
    now: tokio::time::Instant,
) -> tokio::time::Instant {
    let wait = Duration::from_millis(quack_agent::voice::spoken::REVISION_WAIT_MS);
    current.max((now + wait).min(cap))
}

fn local_realtime_config_fingerprint(
    ai_cfg: &quack_agent::RuntimeAiConfig,
    api_key_env: &str,
    resolved_api_key: Option<&str>,
) -> String {
    let (lan, loopback, tailscale) = ai_cfg.effective_realtime_lan_policy();
    let key_hash = resolved_api_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| quack_agent::security::sha256_hex(k.as_bytes()))
        .unwrap_or_default();
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        ai_cfg.local_realtime.enabled,
        ai_cfg.local_realtime.use_shared_server,
        ai_cfg.effective_realtime_base_url(),
        ai_cfg.local_realtime.model.trim(),
        api_key_env.trim(),
        key_hash,
        lan,
        loopback,
        tailscale
    )
}

#[allow(clippy::too_many_arguments)]
fn stamp_session_trace_metadata(
    trace: &mut TurnTrace,
    git_sha: Option<&str>,
    wake_pack_sha256: Option<&str>,
    voice_model_id: &str,
    prompt_sha256: &str,
    session_id: &str,
    wake_detection: Option<&wakeword::WakeDetection>,
    wake_mode: Option<&str>,
) {
    if let Some(sha) = git_sha {
        trace.git_sha.set_trace_str(sha.to_string());
    }
    if let Some(pack_sha) = wake_pack_sha256 {
        trace.wake_pack_sha256.set_trace_str(pack_sha.to_string());
    }
    trace.voice_model_id.set_trace_str(voice_model_id.to_string());
    trace.prompt_sha256.set_trace_str(prompt_sha256.to_string());
    trace.session_id = session_id
        .rsplit('-')
        .next()
        .and_then(|raw| raw.parse::<u64>().ok());
    if let Some(det) = wake_detection {
        trace
            .wake_engine
            .set_trace_str(det.engine.as_str().to_string());
        trace.wake_phrase_id.set_trace_str(det.id.clone());
        trace.wake_score.set_trace_f32(det.score);
        trace.wake_threshold.set_trace_f32(det.threshold);
    }
    if let Some(mode) = wake_mode {
        trace.wake_mode.set_trace_str(mode.to_string());
    }
}

#[allow(clippy::too_many_arguments)]
fn stamp_turn_transcript_telemetry(
    trace: &mut TurnTrace,
    heard: &str,
    answer: &str,
    saw_user_input_transcript: bool,
    turn_self_echo_ratio: f32,
    has_prev_assistant_output: bool,
    local_barge_in_retracted: bool,
) -> (TranscriptClass, TranscriptClass) {
    let input_class = classify_transcript_script(heard);
    let output_class = classify_transcript_script(answer);
    trace.saw_input_transcript = saw_user_input_transcript || !heard.trim().is_empty();
    trace
        .input_transcript_class
        .set_trace_transcript_class(input_class);
    trace
        .output_transcript_class
        .set_trace_transcript_class(output_class);
    trace.duplicate_tts_phrase = detect_duplicate_tts_phrase(answer);
    if turn_self_echo_ratio > 0.0 || has_prev_assistant_output {
        trace.self_echo_ratio.set_trace_f32(turn_self_echo_ratio);
    }
    trace.local_barge_in_retracted = local_barge_in_retracted;
    (input_class, output_class)
}

/// 20 ms of 16 kHz mono 16-bit PCM = 320 samples = 640 bytes.
pub(super) const VOICE_PCM16_CHUNK_BYTES: usize = 640;

/// Default timeout while awaiting the next `VoiceEvent` during a direct voice turn.
pub(super) const DIRECT_VOICE_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Returns `true` when `conversation.end` tool output explicitly requests preserving the session
/// resumption token (e.g. `reason = "not_addressed"` ambient dismissal).
pub(crate) fn conversation_end_preserves_resume(output: &Value) -> bool {
    output.get("preserve_resume") == Some(&Value::Bool(true))
}

/// Deterministic resume-token teardown guard for live voice turns.
#[allow(clippy::too_many_arguments)]
pub(crate) struct InFlightTool {
    pub(crate) canonical_tool: String,
    pub(crate) canonical_args: Value,
    pub(crate) wire_name: String,
    pub(crate) handle: tokio::task::JoinHandle<()>,
}

#[path = "voice/game_stage.rs"]
mod game_stage;
mod heard_sound;
mod turn_fences;
use game_stage::{is_superseded_by_media_stop, only_asks_to_stop, take_superseded_media_tools};

/// Maximum grace window to keep the voice bar alive after `youtube.play` while waiting for the
/// native `quack-video-player` helper to connect (`yt_player_ready` / first visible frame) so
/// `quack_voice_terminal_close` never hides the voice bar 200-700 ms before playback connects.
const YOUTUBE_PLAY_READY_HOLD_MAX: Duration = Duration::from_millis(2_500);

fn should_defer_youtube_play_terminal_close(
    hold_deadline: Option<tokio::time::Instant>,
    has_native_youtube_player: bool,
    youtube_status: quack_agent::youtube::YouTubeStatus,
    native_video_visible: bool,
    now: tokio::time::Instant,
) -> bool {
    has_native_youtube_player
        && matches!(youtube_status, quack_agent::youtube::YouTubeStatus::Playing)
        && !native_video_visible
        && hold_deadline.is_some_and(|cap| now < cap)
}

fn youtube_video_ready_for_terminal_close() -> bool {
    #[cfg(feature = "qa")]
    if !crate::youtube_player::is_active() && crate::ui::webview::qa_youtube_active() {
        return true;
    }
    crate::youtube_player::is_visible()
}

/// Final trace status label recorded when a live voice turn closes.
pub(crate) fn live_voice_trace_status(
    cancelled: bool,
    preserve_idle: bool,
    not_addressed_closed: bool,
    idle_timeout_closed: bool,
    outcome_ok: bool,
) -> &'static str {
    if cancelled && !preserve_idle {
        "interrupted"
    } else if not_addressed_closed {
        "not_addressed"
    } else if idle_timeout_closed {
        "idle_timeout"
    } else if outcome_ok {
        "ok"
    } else {
        "error"
    }
}

const EMPTY_POST_EOS_TIMEOUT: Duration = Duration::from_secs(5);
const POST_EOS_DEADLINE_CAP_HEADROOM: Duration = Duration::from_secs(3);

/// Arm or slide `post_eos_response_deadline` while clamping to a single per-turn hard ceiling
/// (`provider_timeout + 3 s` from first arm). When no user speech words have arrived yet, uses
/// `EMPTY_POST_EOS_TIMEOUT.min(provider_timeout)` (`5 s` in production) and extends normally
/// (still clamped by `cap`) once transcript or live-snapshot words arrive before expiry.
fn arm_or_slide_post_eos_deadline(
    deadline: &mut Option<tokio::time::Instant>,
    cap: &mut Option<tokio::time::Instant>,
    now: tokio::time::Instant,
    provider_timeout: Duration,
    has_user_words: bool,
) {
    let ceiling =
        *cap.get_or_insert_with(|| now + provider_timeout + POST_EOS_DEADLINE_CAP_HEADROOM);
    let step = if has_user_words {
        provider_timeout
    } else {
        EMPTY_POST_EOS_TIMEOUT.min(provider_timeout)
    };
    *deadline = Some((now + step).min(ceiling));
}

fn voice_sound_owning_speaker(
    runtime: &QuackRuntime,
    pending_sound: Option<u64>,
    draining_sound: Option<u64>,
    sound_boundary: &AtomicU64,
    voice_sound: Option<u64>,
) -> bool {
    pending_sound.is_some()
        || draining_sound.is_some()
        || sound_boundary.load(Ordering::Acquire) != 0
        || voice_sound.is_some_and(|id| {
            runtime
                .ctx
                .sounds
                .active()
                .is_some_and(|sound| sound.presentation_id == id && sound.playing && !sound.audio_stopped)
        })
}


#[path = "voice/not_addressed.rs"]
mod not_addressed;
use not_addressed::{
    NotAddressedKeep, PendingNotAddressedCall, SIDE_TALK_TURN_COMPLETE_WAIT,
    classify_not_addressed, deferred_not_addressed_response, ignored_side_talk_response,
};

struct VoiceAudioFeeder {
    tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}

/// How long the provider may take to start the words it was asked for a second time.
const SOUND_REINTRODUCTION_WAIT: Duration = Duration::from_millis(2_000);

fn domain_reply_already_spoken(
    in_flight_tools_empty: bool,
    audio_chunks_post_tool: u32,
    audio_chunks_pre_tool: u32,
    speaking_notified: bool,
    has_active_sound: bool,
) -> bool {
    in_flight_tools_empty
        && (audio_chunks_post_tool > 0
            || (has_active_sound && (speaking_notified || audio_chunks_pre_tool > 0)))
}

/// Strip acoustic take labels, internal file paths, and unrequested breed/variant labels from
/// Sound tool results before sending `toolResponse` to Gemini Live, keeping lead-ins crisp (2–4
/// words naming only the general subject) while preserving full metadata in `# Live Device State`
/// and Screen Eyes for follow-up visual Q&A.
fn shape_tool_response_for_voice(tool: &str, mut output: Value) -> Value {
    if matches!(tool, "canvas.show" | "canvas.interact" | "screen.act") {
        // The tool acknowledges a mutation. Only an installed frame proves visibility.
        for path in ["/board", "/session/board", "/result/board", "/result/session/board"] {
            if let Some(board) = output.pointer_mut(path) {
                *board = Value::String(quack_agent::screen_context::board_content(board));
            }
        }
    }
    if matches!(tool, "sounds.play" | "sounds.different" | "screen.act")
        && let Some(question) = output["ask_parent"].as_str()
    {
        let status = if tool == "screen.act" { &output["result"]["status"] } else { &output["status"] };
        return json!({
            "ok": true, "status": status, "reply_lang": output["reply_lang"],
            "ask_parent": question, "hint": output["hint"],
        });
    }
    if matches!(tool, "sounds.play" | "sounds.replay" | "sounds.different") {
        let variant_matched = output
            .get("variant_matched")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let status = output.get("status").and_then(Value::as_str).unwrap_or("");
        let ok_not_false = output.get("ok").and_then(Value::as_bool) != Some(false)
            && output.get("error").is_none();
        let explicit_reply_lang = output
            .get("reply_lang")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let reply_lang = explicit_reply_lang
            .as_deref()
            .unwrap_or("en")
            .to_string();
        let mut localized_sound_title: Option<String> = None;
        let computed_lead_in = if ok_not_false
            && matches!(status, "playing" | "replaying" | "playing_alternate")
        {
            output.get("presentation").and_then(|pres| {
                let playing = pres.get("playing").and_then(Value::as_bool) == Some(true);
                let pres_id = pres
                    .get("presentation_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if !playing || pres_id == 0 {
                    return None;
                }
                let base_lang = reply_lang
                    .split(['-', '_'])
                    .next()
                    .unwrap_or("en")
                    .to_ascii_lowercase();
                // Only rewrite `presentation.title` from `titles` when `reply_lang` was explicitly
                // resolved for this turn — never overwrite with English fallback or raw `pack_id`.
                if let Some(ref explicit) = explicit_reply_lang
                    && let Some(titles) = pres.get("titles").and_then(Value::as_object)
                    && let Some(matched) = titles
                        .get(explicit.as_str())
                        .or_else(|| titles.get(base_lang.as_str()))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    localized_sound_title = Some(matched.to_string());
                }
                if let Some(title) = pres.get("reviewed_title").and_then(Value::as_str)
                    && quack_agent::voice::spoken_variant_label_for_lang(title, &reply_lang)
                {
                    return Some(quack_agent::voice::reviewed_sound_lead_in(title, Some(&reply_lang)));
                }
                let lead_in_subject = if variant_matched
                    && let Some(v) = pres
                        .get("variant_label")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| {
                            quack_agent::voice::spoken_variant_label_for_lang(v, &reply_lang)
                        })
                {
                    Some(v)
                } else {
                    pres.get("titles")
                        .and_then(Value::as_object)
                        .and_then(|titles| {
                            titles
                                .get(reply_lang.as_str())
                                .or_else(|| titles.get(base_lang.as_str()))
                                .or_else(|| titles.get("en"))
                                .and_then(Value::as_str)
                        })
                        .or_else(|| pres.get("title").and_then(Value::as_str))
                        .or_else(|| pres.get("subject").and_then(Value::as_str))
                        .or_else(|| pres.get("pack_id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                }?;
                Some(quack_agent::voice::format_sound_lead_in(
                    lead_in_subject,
                    Some(reply_lang.as_str()),
                ))
            })
        } else {
            None
        };
        if let Some(lead_in) = computed_lead_in
            && let Some(obj) = output.as_object_mut()
        {
            obj.insert("lead_in".to_string(), Value::String(lead_in));
        }
        if let Some(pres) = output.get_mut("presentation").and_then(Value::as_object_mut) {
            if let Some(title) = localized_sound_title {
                pres.insert("title".to_string(), Value::String(title));
            }
            for key in [
                "subtitle",
                "lang",
                "visual_path",
                "audio_path",
                "image_provenance",
                "focal_x",
                "focal_y",
                "portrait_mode",
                "take_id",
                "active_decoded_bytes",
                "previous_dropped",
                "preloaded_packs_count",
                "first_frame_ready",
                "audio_started_after_frame",
                "titles",
            ] {
                pres.remove(key);
            }
            if !variant_matched {
                pres.remove("variant_label");
            }
        }
    }
    output
}

fn is_canvas_inactive(runtime: &quack_agent::tools::QuackRuntime) -> bool {
    let snap = runtime.ctx.canvas.snapshot();
    !snap.active && !snap.parked && snap.payload.is_none()
}

fn has_sanitized_user_speech(runtime: &quack_agent::tools::QuackRuntime, heard: &str) -> bool {
    let spoken_langs = runtime.ctx.locale().spoken_languages;
    quack_agent::sanitize_input_transcript(heard, &spoken_langs)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Mutex-serialized per-session owner of both the active TTS `audio::Stream` and its
/// contribution to `controller.voice_audio_streams`. Keeping `stream`, `playing`, and `cancelled`
/// under one mutex makes concurrent `install` vs `abort_and_clear` vs `clear_if_same` races (and
/// refcount underflow/leak across overlapping voice sessions) structurally impossible.
pub(super) struct VoiceStreamSlot {
    stream: Option<Arc<audio::Stream>>,
    playing: bool,
    cancelled: bool,
    shared: Arc<std::sync::atomic::AtomicUsize>,
}

impl VoiceStreamSlot {
    pub(super) fn new(shared: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            stream: None,
            playing: false,
            cancelled: false,
            shared,
        }
    }

    pub(super) fn is_none(&self) -> bool {
        self.stream.is_none()
    }

    pub(super) fn is_some(&self) -> bool {
        self.stream.is_some()
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub(super) fn clone_stream(&self) -> Option<Arc<audio::Stream>> {
        self.stream.clone()
    }

    pub(super) fn install(&mut self, st: Arc<audio::Stream>) -> bool {
        if self.cancelled {
            st.abort();
            return false;
        }
        if let Some(prev) = self.stream.replace(st) {
            prev.abort();
        }
        if !self.playing {
            self.playing = true;
            self.shared.fetch_add(1, Ordering::AcqRel);
        }
        true
    }

    pub(super) fn abort_and_clear(&mut self, mark_cancelled: bool) {
        if mark_cancelled {
            self.cancelled = true;
        }
        if let Some(st) = self.stream.take() {
            st.abort();
        }
        self.clear_playing();
    }

    pub(super) fn clear_if_same(&mut self, drained: &Arc<audio::Stream>) {
        if self
            .stream
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, drained))
        {
            self.stream.take();
            self.clear_playing();
        }
    }

    pub(super) fn clear_if_none(&mut self) {
        if self.stream.is_none() {
            self.clear_playing();
        }
    }

    pub(super) fn clear_playing(&mut self) {
        if self.playing {
            self.playing = false;
            self.shared.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for VoiceStreamSlot {
    fn drop(&mut self) {
        self.clear_playing();
    }
}

fn abort_active_voice_playback(
    audio_drain_task: &mut Option<tokio::task::JoinHandle<()>>,
    audio_drain_rx: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    audio_feeder: &mut Option<VoiceAudioFeeder>,
    stream_bg: &Arc<Mutex<VoiceStreamSlot>>,
) {
    if let Some(handle) = audio_drain_task.take() {
        handle.abort();
    }
    *audio_drain_rx = None;
    if let Some(mut feeder) = audio_feeder.take() {
        feeder.tx.take();
        feeder.task.abort();
    }
    stream_bg.lock().unwrap().abort_and_clear(false);
}

// Keep live transcript snapshots small even when a provider sends a very long reply.
const LIVE_CAPTION_BYTES: usize = 16 * 1024;

fn resolve_initial_household_lang(
    wake_language_hint: Option<&str>,
    locale: &quack_agent::state::LocaleConfig,
) -> Option<String> {
    let hint = quack_agent::state::normalize_lang_tag(wake_language_hint?);
    locale.spoken_languages.iter()
        .find(|lang| lang.eq_ignore_ascii_case(&hint)
            && !(hint == "en" && locale.spoken_languages.len() > 1))
        .cloned()
}

#[derive(Default)]
struct TurnReplyLanguage(Option<String>);

impl TurnReplyLanguage {
    fn resolve(&mut self, heard: &str, locale: &quack_agent::state::LocaleConfig) -> Option<&str> {
        if !locale.follow_spoken_language {
            self.0 = Some(locale.ui_language.clone());
            return self.0.as_deref();
        }
        // Re-evaluate against the latest cumulative transcript so a streaming Latin wake/prefix
        // fragment or pre-correction partial never permanently latches the wrong language.
        self.0 = quack_agent::asr_filter::transcript_reply_language(heard, &locale.spoken_languages)
            .map(str::to_owned);
        self.0.as_deref()
    }

    fn tool_language(
        &mut self,
        args: &Value,
        heard: &str,
        locale: &quack_agent::state::LocaleConfig,
        session_language: Option<&str>,
    ) -> Option<String> {
        let has_explicit_lang_arg = args.get("lang").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        let arg_lang = args["lang"].as_str().and_then(|tag| {
            let norm = quack_agent::state::normalize_lang_tag(tag);
            if norm.is_empty() {
                return None;
            }
            locale
                .spoken_languages
                .iter()
                .find(|lang| lang.as_str() == norm)
                .cloned()
        });
        let session_lang = session_language
            .filter(|lang| locale.spoken_languages.iter().any(|known| known.as_str() == *lang))
            .map(str::to_owned);
        // Current-turn script evidence wins immediately. Otherwise:
        // - Any explicit non-English `args["lang"]` (normalized, e.g. `"ru-RU"` -> `"ru"`)
        //   overrides ANY prior session tag so `he <-> ru` switches immediately before
        //   `InputTranscript` arrives.
        // - When `args["lang"]` is absent (tools without a `lang` parameter such as `clock_now`,
        //   `timer`, `weather`, `home_control`) and no current-turn transcript has arrived yet in
        //   a multilingual household, return `None` instead of forcing a stale prior-turn
        //   `session_lang` cue over the user's live audio.
        // - When `args["lang"]` is the model's default `"en"` guess, a prior non-English session
        //   tag still holds until English words arrive.
        self.resolve(heard, locale)
            .map(str::to_owned)
            .or_else(|| {
                if arg_lang.as_deref().is_some_and(|lang| lang != "en") {
                    arg_lang.clone()
                } else if !has_explicit_lang_arg && locale.spoken_languages.len() > 1 {
                    None
                } else {
                    session_lang.or(arg_lang)
                }
            })
    }

    /// Language resolved by the latest [`Self::resolve`] call, if any.
    fn resolved(&self) -> Option<&str> {
        self.0.as_deref()
    }

    fn caption_languages<'a>(
        &'a self,
        locale: &'a quack_agent::state::LocaleConfig,
    ) -> &'a [String] {
        if !locale.follow_spoken_language {
            std::slice::from_ref(&locale.ui_language)
        } else {
            // Guard against unconfigured foreign scripts/languages without silently muting or
            // stripping legitimate multilingual replies in the household's configured languages.
            locale.spoken_languages.as_slice()
        }
    }
}

fn set_tool_reply_language(output: &mut Value, language: Option<&str>) {
    if let Some(result) = output.as_object_mut() {
        if let Some(language) = language {
            result.insert("reply_lang".into(), Value::from(language));
        } else {
            result.remove("reply_lang");
        }
    }
}

/// Honest receipt for a same-turn repeat of an already applied sound/canvas/media launch.
fn already_applied_launch_receipt() -> Value {
    json!({
        "ok": true,
        "deduplicated": true,
        "status": "already_applied",
        "retryable": false,
        "instruction": "Already applied in this turn; stay silent.",
    })
}

/// Whether a finished launch-family call actually started its effect. A sounds lookup miss
/// (`cache_miss` / `ambiguous_miss` / `needs_create`) or an error is a step, not a launch, so
/// the model may still follow the tool's hint with another launch in the same turn.
fn launch_applied(tool: &str, ok: bool, output: &Value) -> bool {
    if !ok
        || output.get("ok") == Some(&Value::Bool(false))
        || output["superseded"] == true
        || output["status"] == "superseded"
        || (tool == "music.play" && !quack_agent::duplex::music_play_started(output))
        || crate::duplex::receipt_needs_confirmation(output)
    {
        return false;
    }
    match tool {
        "sounds.play" | "sounds.replay" | "sounds.different" => {
            output["presentation"]["playing"] == true
                && !matches!(
                    output["status"].as_str(),
                    Some("no_alternate" | "creating_different" | "needs_create" | "cache_miss" | "ambiguous_miss")
                )
        }
        _ => launch_tool_family(tool).is_some(),
    }
}

/// Action launches whose clean success is itself the answer: after a pre-tool lead-in, any
/// post-tool chatter only repeats it. Data queries (`weather.get`, `web.search`, ...),
/// `sounds.create`, non-playing lookup misses (`ambiguous_miss`, `cache_miss`, `creating_different`,
/// `needs_create`), superseded calls, and failures are excluded so clarifications, creation notices,
/// and spoken post-tool answers stay audible.
fn is_clean_action_launch(tool: &str, ok: bool, output: &Value) -> bool {
    tool != "sounds.create"
        && output.get("status").and_then(Value::as_str) != Some("superseded")
        && output.get("error").is_none_or(Value::is_null)
        && launch_applied(tool, ok, output)
}

fn should_redirect_music_to_youtube(heard: &str, canonical_args: &Value) -> bool {
    if canonical_args["artist"]
        .as_str()
        .is_some_and(|artist| !artist.trim().is_empty())
    {
        return false;
    }
    let raw = heard.trim().to_lowercase();
    let trimmed = raw
        .strip_prefix("לא,")
        .or_else(|| raw.strip_prefix("no,"))
        .or_else(|| raw.strip_prefix("нет,"))
        .unwrap_or(&raw);
    let words = quack_agent::voice::spoken::key(trimmed);
    let padded = format!(" {words} ");
    let first_match = |phrases: &[&str]| phrases.iter().filter_map(|p| padded.find(p)).min();
    if first_match(&[
        " youtube music ",
        " yt music ",
        " יוטיוב מיוזיק ",
        " יוטיוב מוזיקה ",
        " ביוטיוב מיוזיק ",
        " ביוטיוב מוזיקה ",
        " מיוטיוב מיוזיק ",
        " מיוטיוב מוזיקה ",
        " ביו טיוב מיוזיק ",
        " ביו טיוב מוזיקה ",
        " ютуб мьюзик ",
        " ютуб музыка ",
    ])
    .is_some()
    {
        return false;
    }
    let marker_pos = first_match(&[
        " on youtube ",
        " in youtube ",
        " from youtube ",
        " ביוטיוב ",
        " מיוטיוב ",
        " ביו טיוב ",
        " на ютубе ",
        " в ютубе ",
        " на youtube ",
    ])
    .or_else(|| {
        // A title can itself contain the word "video" or a whole video phrase.
        (!words.contains(" by ")).then(|| {
            first_match(&[
                " youtube video ",
                " video of ",
                " video about ",
                " watch a video ",
                " show me a video ",
                " סרטון של ",
                " סרטון על ",
                " סרטונים של ",
                " סרטונים על ",
                " וידאו של ",
                " וידאו על ",
                " видео про ",
                " видео о ",
                " видео с ",
                " покажи видео ",
            ])
        })?
    });
    let Some(marker_pos) = marker_pos else {
        return false;
    };
    let prefix: Vec<&str> = padded[..marker_pos].split_whitespace().collect();
    !prefix.iter().enumerate().any(|(idx, &w)| {
        let next = prefix.get(idx + 1).copied();
        match w {
            // Musical opus/number ("Symphony No. 5 on YouTube").
            "no" => !next.is_some_and(|n| n.chars().next().is_some_and(|c| c.is_ascii_digit())),
            // Proper noun ("אל על" / El Al).
            "אל" => next != Some("על"),
            "not" | "don" | "dont" | "without" | "stop" | "close" | "instead" | "לא" | "בלי"
            | "עצור" | "תעצור" | "סגור" | "תסגור" | "תכבה" | "במקום" | "не" | "нет" | "без"
            | "выключи" | "останови" | "вместо" => true,
            _ => false,
        }
    })
}

/// Per-`provider_turn` guard against rapid-fire identical or looping media/device tool calls.
#[derive(Default)]
struct TurnToolLoopGuard {
    redirect: quack_agent::voice::spoken::Redirect,
    recording_retry: quack_agent::music::RecordingRetry,
    heard_sound_slip_blocked_in_turn: bool,
    video_medium_guard_used_in_turn: bool,
    music_play_attempted_in_turn: bool,
    timers: quack_agent::voice::TimerEffects,
    committed_ok: HashMap<(String, String), bool>,
    /// Launch family -> (canonical args of the admitted call, applied) for this provider turn.
    launches: HashMap<&'static str, (String, bool)>,
    media_control_count: u32,
}

impl TurnToolLoopGuard {
    fn effect_key(tool: &str, args: &Value) -> (String, String) {
        // HA folds command case. A second toggle would undo the first one.
        let key = match tool {
            "home.set"
                if args["action"]
                    .as_str()
                    .is_some_and(|a| a.trim().eq_ignore_ascii_case("toggle")) =>
            {
                args["entity_id"].to_string()
            }
            "home.scene" => args["scene_id"].to_string(),
            "alarm.set" => quack_agent::tools::alarm_set_key(args).unwrap_or_else(|| args.to_string()),
            _ => args.to_string(),
        };
        (tool.to_owned(), key)
    }

    fn reset(&mut self) {
        self.timers = Default::default();
        self.committed_ok.clear();
        self.launches.clear();
        self.media_control_count = 0;
        self.redirect = Default::default();
        self.recording_retry = Default::default();
        self.heard_sound_slip_blocked_in_turn = false;
        self.video_medium_guard_used_in_turn = false;
        self.music_play_attempted_in_turn = false;
    }

    fn redirect_video(&mut self, tool: &str, args: &Value, heard: &str) -> Option<Value> {
        if tool != "music.play"
            || self.video_medium_guard_used_in_turn
            || self.music_play_attempted_in_turn
            || !should_redirect_music_to_youtube(heard, args)
        {
            return None;
        }
        self.video_medium_guard_used_in_turn = true;
        Some(json!({
            "ok": false, "error": "video_medium_requested", "retryable": true,
            "hint": "The user explicitly asked for a video on YouTube. Call youtube(action=\"play\" or action=\"search\") instead of music.play."
        }))
    }

    fn record_success(&mut self, tool: &str, args: &Value, receipt: &Value) {
        if matches!(tool, "timer.set" | "timer.add_secs") {
            self.timers.record_success(tool, args, receipt);
        } else if let Some(committed) = self
            .committed_ok
            .get_mut(&Self::effect_key(tool, args))
        {
            *committed = true;
        }
    }

    /// Record a finished launch: an applied launch dedupes every later same-family call in this
    /// turn; a miss or failure frees the family so a corrected launch can still run.
    fn record_launch_outcome(&mut self, tool: &str, args: &Value, applied: bool) {
        let Some(family) = launch_tool_family(tool) else {
            return;
        };
        let args = args.to_string();
        if applied {
            self.launches.insert(family, (args, true));
        } else if self
            .launches
            .get(family)
            .is_some_and(|(pending, done)| !*done && *pending == args)
        {
            self.launches.remove(family);
        }
    }

    /// Release an unapplied pending launch when cancelled or superseded so a same-turn retry is
    /// not blocked behind `already_in_progress`.
    fn cancel_pending_launch(&mut self, tool: &str, args: &Value) {
        self.record_launch_outcome(tool, args, false);
    }

    /// True if `canvas.show` has already been admitted in this provider turn.
    fn has_canvas_launch(&self) -> bool {
        self.launches.contains_key("canvas.show")
    }

    /// Clear prior `media.stop` deduplication when genuine new user speech arrives in the same
    /// provider turn so a follow-up `"stop"` (e.g. after `[media.stop, canvas.show]` launched a
    /// game from the Music screen) is never blocked as `already_applied`.
    fn clear_media_stop_dedupe(&mut self) {
        self.committed_ok.retain(|k, _| k.0 != "media.stop");
    }

    /// Return an honest receipt for an already committed, pending, failed, or excess call.
    fn check_and_record(&mut self, canonical_tool: &str, canonical_args: &Value) -> Option<Value> {
        // Guard against a model hallucinating `sounds.close`, `canvas.close`, or `screen.act(close)`
        // milliseconds after launching `sounds.play` or `canvas.show` in the exact same provider turn,
        // which would destroy the presentation it just started and provoke a duplicate spoken intro.
        let is_screen_act_close = canonical_tool == "screen.act"
            && (canonical_args
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| a.eq_ignore_ascii_case("close"))
                || canonical_args
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.trim().eq_ignore_ascii_case("close")));
        if is_screen_act_close
            && [
                launch_tool_family("sounds.play"),
                launch_tool_family("canvas.show"),
            ]
            .into_iter()
            .flatten()
            .any(|family| self.launches.contains_key(family))
        {
            return Some(already_applied_launch_receipt());
        }
        let conflicting_launch_family = match canonical_tool {
            "sounds.close" => launch_tool_family("sounds.play"),
            "canvas.close" => launch_tool_family("canvas.show"),
            _ => None,
        };
        if let Some(family) = conflicting_launch_family
            && self.launches.contains_key(family)
        {
            return Some(already_applied_launch_receipt());
        }
        if let Some(family) = launch_tool_family(canonical_tool) {
            // INVARIANT: one sound/canvas/media launch per provider turn, so a duplicate call can
            // never open a second audio stream or send a second spoken `toolResponse`.
            let args = canonical_args.to_string();
            let state = self
                .launches
                .get(family)
                .map(|(pending, applied)| (*applied, *pending == args));
            return match state {
                Some((true, _)) => Some(already_applied_launch_receipt()),
                // Audio and video contend for the same player. Prevent a
                // speculative second launch even before the first settles.
                Some((false, same)) if same || family == "media.play" => Some(json!({
                    "ok": same,
                    "deduplicated": true,
                    "status": "already_in_progress",
                    "retryable": false,
                    "instruction": "Wait for the pending request. Do not launch another player.",
                })),
                _ => {
                    let blocked = match canonical_tool {
                        "music.play" => self.recording_retry.block(canonical_args),
                        "youtube.play" => self.recording_retry.block_video(),
                        _ => None,
                    };
                    if let Some(receipt) = blocked {
                        log::info!(event="quack_voice_recording_retry_blocked",
                            video = canonical_tool == "youtube.play";
                            "Refused to broaden a failed recording search");
                        return Some(receipt);
                    }
                    if canonical_tool == "music.play" {
                        self.music_play_attempted_in_turn = true;
                    }
                    self.launches.insert(family, (args, false));
                    None
                }
            };
        }
        if matches!(canonical_tool, "timer.set" | "timer.add_secs") {
            return self.timers.check_and_record(canonical_tool, canonical_args);
        }
        let is_guarded = matches!(
            canonical_tool,
            "youtube.control"
                | "music.control"
                | "media.stop"
                | "speaker.volume"
                | "alarm.set"
                | "alarm.toggle"
                | "alarm.cancel"
                | "clock.now"
                | "weather.get"
                | "calendar.next"
        ) || (canonical_tool == "home.set" && canonical_args["entity_id"].is_string())
            || (canonical_tool == "home.scene" && canonical_args["scene_id"].is_string());
        if !is_guarded {
            return None;
        }
        let key = Self::effect_key(canonical_tool, canonical_args);
        let is_media_transport = matches!(canonical_tool, "youtube.control" | "music.control");
        let is_readonly_query = matches!(
            canonical_tool,
            "clock.now" | "weather.get" | "calendar.next"
        );
        let committed = self.committed_ok.get(&key).copied();
        if committed.is_some() || (is_media_transport && self.media_control_count >= 3) {
            let ok = committed == Some(true);
            let mut receipt = json!({
                "ok": ok,
                "deduplicated": true,
                "status": if ok { "already_applied" } else { "duplicate_or_blocked" },
                "retryable": false,
            });
            if is_readonly_query {
                receipt["instruction"] =
                    json!("Already answered in this turn; do not repeat the confirmation.");
            } else if canonical_tool == "alarm.set" {
                receipt["instruction"] = json!("Do not repeat this action. Use the first call's result for one confirmation.");
            }
            return Some(receipt);
        }
        self.committed_ok.insert(key, false);
        if is_media_transport {
            self.media_control_count += 1;
        }
        None
    }
}

/// How long after a completed tool turn or Sound Pack clip an unprompted provider turn stays
/// fenced. Live unprompted turns landed 441-1,619 ms after `TurnComplete`/sound end; a genuine
/// follow-up needs speech plus model latency and lifts the fence earlier via user speech or
/// transcript.
const POST_TOOL_STRAY_TURN_WINDOW: Duration = Duration::from_millis(2_500);

/// Bounded fence against unprompted Gemini Live turns right after a completed tool turn.
///
/// Armed at `TurnComplete`; the window starts once that turn's playback completes. Lifted by new
/// user input, a barge-in, or a voice-inbox prompt. While active, provider output is dropped and
/// launch-family tool calls get an `already_applied` receipt.
#[derive(Default)]
struct PostToolStrayTurnFence {
    armed: bool,
    until: Option<Instant>,
}

impl PostToolStrayTurnFence {
    fn arm(&mut self) {
        self.armed = true;
        self.until = None;
    }

    fn start_window(&mut self, now: Instant) {
        if self.armed && self.until.is_none() {
            self.until = Some(now + POST_TOOL_STRAY_TURN_WINDOW);
        }
    }

    fn lift(&mut self) {
        *self = Self::default();
    }

    fn is_active(&mut self, now: Instant) -> bool {
        if self.until.is_some_and(|until| now >= until) {
            self.lift();
        }
        self.armed
    }

    /// Remaining positive duration before an active post-playback stray window expires, if started.
    /// Returns `None` once expired so callers never arm a zero-duration `select!` wakeup.
    fn remaining(&self, now: Instant) -> Option<Duration> {
        if !self.armed {
            return None;
        }
        self.until
            .and_then(|until| until.checked_duration_since(now).filter(|d| !d.is_zero()))
    }
}

/// Arm the stray-turn fence only after a domain tool succeeded AND its reply or action is done,
/// so a provider that rotates the turn before speaking a data answer is never silenced. Sound
/// turns keep the speaker-ownership `sound_post_turn_fence` instead.
fn should_arm_post_tool_stray_fence(
    succeeded_domain_tool: bool,
    sound_turn: bool,
    post_tool_output: bool,
    action_completed: bool,
) -> bool {
    succeeded_domain_tool && !sound_turn && (post_tool_output || action_completed)
}

/// Returns true when a completed turn ran a domain data-query tool whose reply has not yet been
/// voiced (and was not intentionally suppressed), so the immediate rotated follow-up turn is
/// expected to speak that tool result without new user speech.
fn should_await_unvoiced_tool_rotation_reply(
    succeeded_domain_tool: bool,
    sound_turn: bool,
    post_tool_output: bool,
    action_completed: bool,
    output_suppressed: bool,
) -> bool {
    succeeded_domain_tool
        && !sound_turn
        && !post_tool_output
        && !action_completed
        && !output_suppressed
}

/// Server VAD can generate audio, even a tool call, before asynchronous transcription.
/// Hold that response in wire order until this turn has words. Neither a speech endpoint
/// nor a tool generated by the model is evidence of a user request.
#[derive(Default)]
struct PendingRecognition {
    events: std::collections::VecDeque<VoiceEvent>,
    started: Option<tokio::time::Instant>,
    // Expired events have already been discarded. Only the previous
    // answer may finish. A fresh utterance clears this with the queue.
    close_after_playback: Option<quack_agent::voice::room::Admission>,
    bytes: usize,
    audio_chunks: u32,
    partial_words: bool,
}

impl PendingRecognition {
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.started.map(|at| {
            at + Duration::from_millis(quack_agent::voice::room::recognition_budget_ms(
                self.partial_words,
            ))
        })
    }

    fn note_partial_words(&mut self) {
        // No moving deadlines. Late text cannot revive an expired buffer.
        if self.started.is_none_or(|at| {
            at.elapsed().as_millis() < u128::from(quack_agent::voice::room::MAX_RECOGNITION_WAIT_MS)
        }) {
            self.partial_words = true;
        }
    }

    fn hold(&mut self, event: VoiceEvent) -> bool {
        let bytes = match &event {
            VoiceEvent::AudioPcm24k(data) => {
                self.audio_chunks += 1;
                data.len()
            }
            VoiceEvent::OutputTranscript(text) => text.len(),
            VoiceEvent::ToolCall { call_id, name, arguments } =>
                call_id.len() + name.len() + arguments.to_string().len(),
            VoiceEvent::ToolSpeechBlocked | VoiceEvent::TurnComplete => 0,
            _ => return false,
        };
        // Keep a bounded amount of bursty wire data even from a stalled or malformed peer.
        if self.events.len() >= 128 || self.bytes.saturating_add(bytes) > 192 * 1024 {
            return false;
        }
        self.started.get_or_insert_with(tokio::time::Instant::now);
        self.bytes += bytes;
        self.events.push_back(event);
        true
    }

    async fn pop(&mut self, trace: &mut TurnTrace, session: &dyn VoiceSession) -> Option<VoiceEvent> {
        if let Some(started) = self.started.take() {
            trace.recognition_wait_ms = Some(started.elapsed().as_millis() as u64);
        }
        let event = self.events.pop_front();
        if matches!(event, Some(VoiceEvent::AudioPcm24k(_))) {
            self.audio_chunks = self.audio_chunks.saturating_sub(1);
        }
        if matches!(event, Some(VoiceEvent::TurnComplete)) && !self.events.is_empty() {
            // One late recognition authorizes exactly one response. Retaining
            // the burst tail would attach it to the next unrelated request.
            self.discard(trace, session).await;
        } else if self.events.is_empty() {
            *self = Self::default();
        }
        event
    }

    async fn discard(&mut self, trace: &mut TurnTrace, session: &dyn VoiceSession) {
        trace.suppressed_audio_chunks = trace.suppressed_audio_chunks.saturating_add(self.audio_chunks);
        if let Some(started) = self.started {
            trace.recognition_wait_ms = Some(started.elapsed().as_millis() as u64);
        }
        // A retired tool has not executed. Release its transport batch slot
        // without a fabricated successful tool result or a second launch.
        let ids: Vec<_> = std::mem::take(self).events.into_iter().filter_map(|ev| match ev {
            VoiceEvent::ToolCall { call_id, .. } => Some(call_id),
            _ => None,
        }).collect();
        if !ids.is_empty() && session.settle_tool_call_batch(&ids).await.is_err() {
            log::warn!(event = "quack_voice_retired_tool_settle_failed", count = ids.len() as u64;
                "Unable to settle retired voice tools");
        }
    }
}

/// Signals proving that provider output inside a live voice turn was legitimately prompted.
#[derive(Debug, Clone, Copy, Default)]
struct FollowupTurnPromptEvidence {
    is_followup_turn: bool,
    saw_user_input_transcript: bool,
    local_speech_or_eos_seen: bool,
    server_vad_eos_seen: bool,
    proactive_prompt_sent: bool,
    awaiting_unvoiced_tool_rotation_reply: bool,
    tool_activity_in_turn: bool,
    next_input_complete: bool,
}

impl FollowupTurnPromptEvidence {
    /// Returns true when any user speech/transcript, local/server VAD endpoint, proactive inbox
    /// prompt, or tool activity/rotation justifies provider output or tool launches in this turn.
    fn has_prompt_or_speech_evidence(self) -> bool {
        self.saw_user_input_transcript
            || self.local_speech_or_eos_seen
            || self.server_vad_eos_seen
            || self.proactive_prompt_sent
            || self.awaiting_unvoiced_tool_rotation_reply
            || self.tool_activity_in_turn
            || self.next_input_complete
    }
}

/// Suppress unprompted phantom provider output on an in-session `followup` turn when ZERO user
/// speech/transcript, ZERO local/server VAD evidence, ZERO proactive inbox prompt, and ZERO
/// pending tool rotation/activity exist.
fn should_suppress_unprompted_followup_output(e: FollowupTurnPromptEvidence) -> bool {
    e.is_followup_turn && !e.has_prompt_or_speech_evidence()
}

/// Stamp `end_of_speech_ms` at most once per turn so later captions or secondary transcript
/// completions never overwrite an earlier end-of-speech timestamp.
fn stamp_end_of_speech_once(timer: &mut ActiveTurnTimer) {
    if timer.trace.end_of_speech_ms.is_none() {
        timer.mark_end_of_speech();
    }
}

/// Localize the segments of a committed tool pill (`"Media · Stopped"`) for Hebrew/Russian turns.
/// Unknown segments (friendly names, percentages, durations) pass through unchanged.
fn localize_committed_pill(pill: &str, lang: Option<&str>) -> String {
    let translate = |segment: &str| -> Option<&'static str> {
        let (he, ru) = match segment {
            "Playing" => ("מנגן", "Играет"),
            "Use AirPlay" => ("יש להשתמש ב-AirPlay", "Используйте AirPlay"),
            "Not started" => ("הנגינה לא התחילה", "Не запущено"),
            "Paused" => ("מושהה", "Пауза"),
            "Stopped" => ("נעצר", "Остановлено"),
            "Muted" => ("מושתק", "Без звука"),
            "Volume" => ("עוצמה", "Громкость"),
            "Brightness" => ("בהירות", "Яркость"),
            "Media" => ("מדיה", "Медиа"),
            "Music" => ("מוזיקה", "Музыка"),
            "YouTube" => ("יוטיוב", "Ютуб"),
            "Next" => ("הבא", "Далее"),
            "Previous" => ("הקודם", "Назад"),
            "Seek" => ("דילוג", "Перемотка"),
            "Captions" => ("כתוביות", "Субтитры"),
            "Audio" => ("אודיו", "Аудио"),
            "Autoplay" => ("ניגון אוטומטי", "Автоплей"),
            "Browse" => ("עיון", "Обзор"),
            "Continue" => ("המשך", "Продолжить"),
            "Transfer" => ("העברה", "Перенос"),
            "Updated" => ("עודכן", "Обновлено"),
            "Done" => ("בוצע", "Готово"),
            "Failed" => ("נכשל", "Ошибка"),
            "Confirm" => ("לאישור", "Подтвердите"),
            "Waiting for device" => ("ממתין למכשיר", "Ожидание устройства"),
            "Active" => ("פעיל", "Активно"),
            "On" => ("דולק", "Вкл"),
            "Off" => ("כבוי", "Выкл"),
            "Timer" => ("טיימר", "Таймер"),
            "Cancelled" => ("בוטל", "Отменено"),
            "Settings" => ("הגדרות", "Настройки"),
            "Focus" => ("מיקוד", "Фокус"),
            "Opened" => ("נפתח", "Открыто"),
            "Play" => ("ניגון", "Воспроизведение"),
            "Replay" => ("ניגון חוזר", "Повтор"),
            "Different" => ("צליל אחר", "Другой звук"),
            "Create" => ("יצירה", "Создание"),
            "Show" => ("הצגה", "Показ"),
            "Close" => ("סגירה", "Закрыто"),
            _ => return None,
        };
        match lang {
            Some("he") => Some(he),
            Some("ru") => Some(ru),
            _ => None,
        }
    };
    if !matches!(lang, Some("he" | "ru")) {
        return pill.to_string();
    }
    pill.split(" · ")
        .map(|segment| match translate(segment) {
            Some(localized) => localized,
            None => segment,
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn append_live_caption(caption: &mut String, delta: &str) {
    let mut end = delta.len().min(LIVE_CAPTION_BYTES.saturating_sub(caption.len()));
    while !delta.is_char_boundary(end) {
        end -= 1;
    }
    caption.push_str(&delta[..end]);
}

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

struct PendingSoundJob {
    subject: String,
    qualifier: Option<String>,
    lang: String,
    job_id: Option<String>,
    presentation_id: u64,
    original_app: String,
    announced: bool,
}

impl PendingSoundJob {
    fn from_cache_miss(output: &Value, lang: String, original_app: String) -> Option<Self> {
        Some(Self {
            subject: output["subject"].as_str()?.into(),
            qualifier: output["qualifier"].as_str().map(str::to_owned),
            lang,
            job_id: output["create_job"]["job"]["job_id"]
                .as_str()
                .map(str::to_owned),
            presentation_id: output["presentation_id"].as_u64()?,
            original_app,
            announced: false,
        })
    }

    fn apply_creation_result(&mut self, arguments: &Value, result: &Value) -> bool {
        let job = &result["job"];
        let matches = job["subject"].as_str() == Some(self.subject.as_str())
            && job["qualifier"].as_str() == self.qualifier.as_deref()
            && arguments["add_take"] != true;
        if matches {
            self.job_id = job["job_id"].as_str().map(str::to_owned);
        }
        matches && arguments["ready_preference"] == "quiet"
    }

    fn ready_pack(
        &self,
        runtime: &QuackRuntime,
        turn_id: u64,
    ) -> Option<quack_agent::state::SoundPackEntry> {
        let ctx = &runtime.ctx;
        let settings = ctx.settings.get();
        if settings.focus_mode.is_quiet()
            || settings.active_app != self.original_app
            || !ctx
                .sessions
                .can_surface_async_result(turn_id, self.presentation_id)
        {
            return None;
        }
        let job = ctx.jobs.get(self.job_id.as_deref()?)?;
        if job.status != JobStatus::Ready {
            return None;
        }
        ctx.sounds.get_pack(job.result_ref.as_deref()?)
    }
}

pub(super) struct VoiceActivity {
    pub(super) speaking: Arc<AtomicBool>,
    pub(super) turns: Arc<Mutex<usize>>,
}

impl Drop for VoiceActivity {
    fn drop(&mut self) {
        let mut turns = self.turns.lock().unwrap();
        *turns -= 1;
        self.speaking.store(*turns > 0, Ordering::Release);
    }
}

/// Steady-state uplink bound (5.12 s at 20 ms per frame).
pub const LIVE_VOICE_PCM_CHANNEL_CAPACITY: usize = 256;
const RECOVERY_REPLAY_LIMIT: usize = LIVE_VOICE_PCM_CHANNEL_CAPACITY / 2;
// One 15 s connection plus 10 s setup, recovery replay, pre-roll and endpoint markers.
const STARTUP_UPLINK_CAPACITY: usize =
    25_000 / audio::FRAME_MS as usize + RECOVERY_REPLAY_LIMIT + 32;

/// Maximum PCM16 bytes coalesced into a single uplink burst when draining queued cold-connect
/// backlog (16,000 B = 500 ms at 16 kHz mono PCM16). Steady-state live frames flush immediately at
/// 40 ms.
pub const LIVE_VOICE_MAX_BURST_BYTES: usize = 16_000;

/// Minimum wall-clock wait after cold-connect backlog drain finishes before a queued local-VAD
/// `EndOfSpeech` rescue commit may fire. Prevents capture-time local silence counters from
/// slamming `input_audio_buffer.commit` into server VAD 0–600 ms after `SessionReady` while the
/// provider is still processing drained Turn-1 audio.
const COLD_CONNECT_LOCAL_EOS_MIN_WAIT: Duration = Duration::from_millis(1_300);

/// Coalesced uplink chunk size (1,920 B = 60 ms) and byte budget (60 x 20 ms = 1,200 ms) used when
/// pacing a post-`local_barge_in` silence-prefix + pre-roll replay at ~3x realtime so Gemini Live's
/// streaming server-side VAD reliably triggers `START_OF_ACTIVITY_INTERRUPTS` on short commands
/// without slowing cold-connect backlog drains.
const BARGE_IN_PREROLL_BURST_BYTES: usize = 1_920;
const BARGE_IN_PREROLL_PACE_BUDGET_BYTES: usize = 60 * 640;

// Trim silence before speech without dropping any admitted frames after onset.
const SPEAKER_LEAD_IN_DBFS: f32 = -48.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CaptureWindow {
    Armed,
    WaitingForPlayback,
    /// Sealed before `InputTranscriptComplete` while PCM uplink may still be open;
    /// any further admitted PCM frame invalidates private attribution.
    SealedBeforeInputFinal,
    /// Sealed at the deterministic `InputTranscriptComplete` boundary; any later
    /// eligible speech onset admitted to uplink invalidates private attribution.
    SealedAtInputFinal,
    Cancelled,
}

struct VoiceCapture {
    request: Arc<VoiceMemoryRequest>,
    input_blocked: Arc<AtomicBool>,
    window: CaptureWindow,
    last_frame: Option<u64>,
}

impl VoiceCapture {
    fn new(
        request: Arc<VoiceMemoryRequest>,
        input_blocked: Arc<AtomicBool>,
        window: CaptureWindow,
    ) -> Self {
        Self {
            request,
            input_blocked,
            window,
            last_frame: None,
        }
    }

    fn arm_after_playback(&mut self) {
        if self.window == CaptureWindow::WaitingForPlayback && self.request.is_current_consent() {
            self.window = CaptureWindow::Armed;
        }
    }

    /// Inspect an admitted capture frame under the same lock that guards `input_blocked`.
    /// Returns `false` if PCM uplink was atomically blocked by a sensitive memory boundary.
    fn push(&mut self, frame: &audio::CaptureFrame, eligible: bool, bytes: &[u8]) -> bool {
        if self.input_blocked.load(Ordering::Acquire) {
            return false;
        }
        if !self.request.enabled() {
            return true;
        }
        let onset = frame.level.rms_dbfs >= SPEAKER_LEAD_IN_DBFS;
        match self.window {
            CaptureWindow::WaitingForPlayback => {
                if onset {
                    // The provider can transcribe this speech only after the previous drain.
                    // Reject the overlapped request before that transcript arrives.
                    self.cancel();
                }
            }
            CaptureWindow::Armed => {
                if !eligible {
                    if self.last_frame.is_some() {
                        // Ineligible audio (e.g. speaker playback) overlapped an active capture.
                        self.cancel();
                    }
                    return true;
                }
                if self.last_frame.is_none() && !onset {
                    return true;
                }
                if self.last_frame.is_some_and(|last| last.wrapping_add(1) != frame.index) {
                    self.cancel();
                    return true;
                }
                self.last_frame = Some(frame.index);
                self.request.push_pcm(bytes);
            }
            CaptureWindow::SealedBeforeInputFinal => {
                // Capture sealed before InputTranscriptComplete, yet more PCM is being
                // admitted to the provider socket. Fail closed on private attribution.
                self.cancel();
            }
            CaptureWindow::SealedAtInputFinal => {
                // New eligible speech admitted after InputTranscriptComplete could alter
                // provider context without entering the sealed biometric sample.
                if eligible && onset {
                    self.cancel();
                }
            }
            CaptureWindow::Cancelled => {}
        }
        true
    }

    fn push_unframed(&mut self) -> bool {
        if self.input_blocked.load(Ordering::Acquire) {
            return false;
        }
        if self.request.enabled() {
            self.cancel();
        }
        true
    }

    fn dropped(&mut self, frame: &audio::CaptureFrame, eligible: bool) {
        let onset = frame.level.rms_dbfs >= SPEAKER_LEAD_IN_DBFS;
        if self.request.enabled()
            && match self.window {
                CaptureWindow::Armed => eligible && (self.last_frame.is_some() || onset),
                CaptureWindow::WaitingForPlayback => onset,
                CaptureWindow::SealedBeforeInputFinal => true,
                CaptureWindow::SealedAtInputFinal => eligible && onset,
                CaptureWindow::Cancelled => false,
            }
        {
            self.cancel();
        }
    }

    fn seal_before_input_final(&mut self, overlaps_playback: bool) {
        if overlaps_playback && self.request.enabled() {
            self.cancel();
            return;
        }
        if matches!(
            self.window,
            CaptureWindow::Armed | CaptureWindow::WaitingForPlayback
        ) {
            self.window = CaptureWindow::SealedBeforeInputFinal;
            self.request.seal();
        }
    }

    fn seal_at_input_final(&mut self, overlaps_playback: bool) {
        if overlaps_playback && self.request.enabled() {
            self.cancel();
            return;
        }
        if self.window != CaptureWindow::Cancelled {
            self.window = CaptureWindow::SealedAtInputFinal;
            self.request.seal();
        }
    }

    fn seal_and_block_input(&mut self, overlaps_playback: bool, input_finalized: bool) {
        self.input_blocked.store(true, Ordering::Release);
        if overlaps_playback && self.request.enabled() {
            self.cancel();
            return;
        }
        if self.window != CaptureWindow::Cancelled {
            self.window = if input_finalized {
                CaptureWindow::SealedAtInputFinal
            } else {
                CaptureWindow::SealedBeforeInputFinal
            };
            self.request.seal();
        }
    }

    fn cancel(&mut self) {
        self.window = CaptureWindow::Cancelled;
        self.request.cancel();
    }
}

enum VoiceUplink {
    Pcm(Vec<u8>),
    EndOfSpeech(u64),
    AwaitInterruptBarrier(tokio::sync::oneshot::Receiver<()>),
}

/// A single FIFO keeps endpoints ordered with PCM. As setup audio drains, give
/// live capture 32 slots of slack and never restore the larger startup budget.
struct UplinkBudget(std::sync::atomic::AtomicUsize);

impl UplinkBudget {
    fn new() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(STARTUP_UPLINK_CAPACITY))
    }

    fn draining(&self, queued: usize) {
        if self.0.load(Ordering::Relaxed) > LIVE_VOICE_PCM_CHANNEL_CAPACITY {
            self.0.fetch_min((queued + 32).max(LIVE_VOICE_PCM_CHANNEL_CAPACITY), Ordering::Release);
        }
    }

    fn reserve<'a>(
        &self,
        tx: &'a tokio::sync::mpsc::Sender<VoiceUplink>,
    ) -> Result<tokio::sync::mpsc::Permit<'a, VoiceUplink>, tokio::sync::mpsc::error::TrySendError<()>> {
        let permit = tx.try_reserve()?;
        if tx.max_capacity() - tx.capacity() > self.0.load(Ordering::Acquire) {
            return Err(tokio::sync::mpsc::error::TrySendError::Full(()));
        }
        Ok(permit)
    }
}

/// Ownership state of the active post-AEC barge-in VAD telemetry window across turn boundaries
/// and post-`TurnComplete` buffered audio drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BargeInVadOwner {
    /// Active turn currently being accumulated in `timer`.
    CurrentTurn,
    /// Already-finalized speaking turn whose buffered TTS audio is still draining on speaker.
    DrainingTurn(quack_agent::trace::TraceTurnKey),
}

struct PlaybackTail {
    key: quack_agent::trace::TraceTurnKey,
    vad: Option<BargeInVadTelemetry>,
    aec_active: bool,
    erle_db: Option<f32>,
    pending_echo: Option<audio::EchoTail>,
}

/// Keep the echo measurement and barge-in frames with the turn that owns the speaker.
#[derive(Debug)]
pub(super) struct BargeInVadWindowState {
    voice_cues: Vec<VoiceCue>,
    next_epoch: u64,
    active_epoch: u64,
    owner: Option<BargeInVadOwner>,
    telemetry: Option<BargeInVadTelemetry>,
    echo: audio::EchoWindow,
}

impl BargeInVadWindowState {
    fn new(player: &audio::Player) -> Self {
        Self {
            voice_cues: Vec::new(),
            next_epoch: 2,
            active_epoch: 1,
            owner: Some(BargeInVadOwner::CurrentTurn),
            telemetry: None,
            echo: player.echo_window(),
        }
    }

    fn accepts_epoch(&self, epoch: Option<u64>) -> bool {
        if self.owner.is_none() {
            return false;
        }
        match epoch {
            Some(e) => e != 0 && e == self.active_epoch,
            None => true,
        }
    }

    fn record_grace_blocked(&mut self, epoch: Option<u64>, frame_ms: u32) {
        if !self.accepts_epoch(epoch) {
            return;
        }
        self.telemetry
            .get_or_insert_with(BargeInVadTelemetry::default)
            .record_grace_blocked(frame_ms);
    }

    fn record_armed_frame(
        &mut self,
        epoch: Option<u64>,
        frame_ms: u32,
        silero: bool,
        peak_rms_dbfs: Option<f32>,
        threshold_dbfs: Option<f32>,
        peak_prob: f32,
        streak_ms: u32,
        triggered: bool,
    ) {
        if !self.accepts_epoch(epoch) {
            return;
        }
        let telemetry = self.telemetry.get_or_insert_with(BargeInVadTelemetry::default);
        let applied = if silero { frame_ms } else { 0 };
        telemetry.silero_ms = Some(telemetry.silero_ms.unwrap_or_default().saturating_add(applied));
        telemetry.record_armed_frame(
            frame_ms,
            peak_rms_dbfs,
            threshold_dbfs,
            peak_prob,
            streak_ms,
            triggered,
        );
    }

    fn take_draining_and_close(&mut self) -> Option<PlaybackTail> {
        if let Some(BargeInVadOwner::DrainingTurn(key)) = self.owner {
            self.owner = None;
            self.active_epoch = 0;
            let vad = self
                .telemetry
                .take()
                .filter(BargeInVadTelemetry::has_window_activity);
            let (aec_active, erle_db) = self.echo.read();
            let pending_echo = if aec_active && erle_db.is_none() {
                self.echo.tail()
            } else {
                None
            };
            return (vad.is_some() || aec_active).then_some(PlaybackTail {
                key,
                vad,
                aec_active,
                erle_db,
                pending_echo,
            });
        }
        None
    }

    fn begin_current_turn(&mut self) -> (u64, Option<PlaybackTail>) {
        if self.owner == Some(BargeInVadOwner::CurrentTurn) {
            return (self.active_epoch, None);
        }
        let flushed = self.take_draining_and_close();
        self.echo.reset();
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        self.active_epoch = epoch;
        self.owner = Some(BargeInVadOwner::CurrentTurn);
        self.telemetry = None;
        (epoch, flushed)
    }

    fn take_current_and_close(&mut self) -> Option<BargeInVadTelemetry> {
        let out = if self.owner == Some(BargeInVadOwner::CurrentTurn) {
            self.telemetry.take()
        } else {
            None
        };
        self.owner = None;
        self.active_epoch = 0;
        self.telemetry = None;
        out
    }

    fn take_current_preserving_draining(&mut self) -> Option<BargeInVadTelemetry> {
        if self.owner == Some(BargeInVadOwner::CurrentTurn) {
            self.owner = None;
            self.active_epoch = 0;
            self.telemetry.take()
        } else {
            None
        }
    }

    fn take_current_and_drain(
        &mut self,
        key: quack_agent::trace::TraceTurnKey,
    ) -> Option<BargeInVadTelemetry> {
        let out = if self.owner == Some(BargeInVadOwner::CurrentTurn) {
            self.telemetry.take()
        } else {
            None
        };
        // Keep `active_epoch` unchanged so playback-tail frames emitted by Core under the
        // speaking turn's epoch continue landing in `DrainingTurn(key)` until AudioDrained.
        if self.active_epoch == 0 {
            let epoch = self.next_epoch;
            self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
            self.active_epoch = epoch;
        }
        self.owner = Some(BargeInVadOwner::DrainingTurn(key));
        self.telemetry = None;
        out
    }

    fn clear_current_only(&mut self) {
        if self.owner == Some(BargeInVadOwner::CurrentTurn) {
            self.telemetry = None;
            self.echo.reset();
        }
    }
}

/// Active live direct-voice turn handle held by `Core` for streaming 16 kHz mic PCM16
/// and instant (<1 ms) local Stop / barge-in cancellation.
pub struct LiveVoiceTurnHandle {
    pcm_tx: tokio::sync::mpsc::Sender<VoiceUplink>,
    uplink_budget: Arc<UplinkBudget>,
    memory_capture: Arc<Mutex<VoiceCapture>>,
    memory_input_blocked: Arc<AtomicBool>,
    dialogue_tx: std::sync::mpsc::Sender<UiCommand>,
    pub(super) cancel: Arc<AtomicBool>,
    /// Serializes `cancel` / `finish_idle` / `local_barge_in` flag publication against guarded
    /// outbound transport enqueueing (`sink -> settings -> outbound_fence -> sessions`).
    pub(super) outbound_fence: Arc<Mutex<()>>,
    pub(super) preserve_resume: Arc<AtomicBool>,
    pub(super) speech_seen_before_idle: Arc<AtomicBool>,
    pub(super) cancel_wake: Arc<tokio::sync::Notify>,
    pub(super) local_barge_in: Arc<AtomicBool>,
    pub(super) barge_in_pace_bytes: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) barge_in_wake: Arc<tokio::sync::Notify>,
    pub(super) voice_stream: Arc<Mutex<VoiceStreamSlot>>,
    pub(super) dropped_pcm_frames: Arc<AtomicU64>,
    pub(super) user_pcm_admitted: Arc<AtomicBool>,
    /// Final turn outcome for online wake-word adaptation:
    /// `0` = unknown/aborted, `1` = confirmed addressed turn, `2` = `not_addressed` false wake.
    pub(super) wake_outcome: Arc<std::sync::atomic::AtomicU8>,
    /// True once this live session is running on a resumed or multi-turn provider session.
    pub(super) was_resumed: Arc<AtomicBool>,
    /// Published before QuackVoiceDone. Only the matching handle can supply failure metadata.
    terminal_error: Arc<std::sync::OnceLock<(String, Option<u16>)>>,
    /// Set when the live session detected a wedged/non-resumable `ResumeToken` so `Core` can
    /// transparently reconnect on a fresh session instead of dropping `phase -> home`.
    pub(super) wedged_resume: Arc<AtomicBool>,
    /// Set when mid-turn `>1.5 s` digital-zero PCM24k dropout aborted the session so `Core`
    /// recovers cleanly without landing in `Phase::Error`.
    pub(super) pcm24k_zero_dropout: Arc<AtomicBool>,
    /// True once the provider delivered a non-echo sanitized user input transcript in the active
    /// provider turn.
    pub(super) saw_input_transcript: Arc<AtomicBool>,
    /// True when provider-side wedged-session evidence (`ResumeUnavailable` or spurious
    /// pre-output `Interrupted`) arrived in the active provider turn.
    pub(super) wedged_signal: Arc<AtomicBool>,
    /// Count of confirmed, non-empty, non-refusal addressed turns completed in this live session.
    pub(super) completed_confirmed_turns: Arc<std::sync::atomic::AtomicU32>,
    /// Explicit wake-feedback override set by `Core` (`0`=none, `1`=dead_air, `2`=stopped, `3`=rejected_fp).
    pub(super) wake_feedback_override: Arc<std::sync::atomic::AtomicU8>,
    /// True when `Core` retracted a local barge-in after no speech followed.
    pub(super) local_barge_in_retracted: Arc<AtomicBool>,
    /// True when the local stop-phrase detector triggered barge-in/cancellation.
    pub(super) stop_phrase_barge_in: Arc<AtomicBool>,
    /// Peak observed speech-over-noise SNR in dB (`f32::NAN.to_bits()` when unset).
    pub(super) mic_snr_db_bits: Arc<std::sync::atomic::AtomicU32>,
    /// Zero-PII post-AEC local barge-in VAD telemetry accumulated during `Speaking`/`Thinking`
    /// render playback, owned by either the active turn or its post-`TurnComplete` audio drain.
    pub(super) barge_in_vad: Arc<Mutex<BargeInVadWindowState>>,
    /// Monotonic session start used to align lock-free `local_vad_eos_ms` timestamps with the
    /// active turn timer (`0` = unset, `ms + 1` = ms elapsed since `session_origin`).
    session_origin: Instant,
    local_vad_eos_ms_since_session: Arc<AtomicU64>,
    /// Monotonic local-EOS generation counter and currently armed generation (`0` = disarmed).
    /// Server-side `InputSpeechEnded` and provisional-EOS retractions clear `local_eos_armed_gen`
    /// without erasing `local_vad_eos_ms_since_session` telemetry, permanently invalidating any
    /// deferred cold-connect `VoiceUplink::EndOfSpeech(gen)` timer.
    local_eos_seq: Arc<AtomicU64>,
    local_eos_armed_gen: Arc<AtomicU64>,
    local_vad_eos_explicit: Arc<AtomicBool>,
    local_speech_confirmed: Arc<AtomicBool>,
    local_vad_eos_fallback: Arc<Mutex<LocalVadEosFallback>>,
    silent_ack_fence: SilentAckCloseFence,
    in_flight_tool_active: Arc<AtomicBool>,
    ws_connected: Arc<AtomicBool>,
    pub(super) turn_id: u64,
}

impl LiveVoiceTurnHandle {
    /// True once the underlying live voice transport has finished connecting (`mark_ws_ready`).
    pub(crate) fn is_connected(&self) -> bool {
        self.ws_connected.load(Ordering::Acquire)
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn set_connected_for_test(&self, connected: bool) {
        self.ws_connected.store(connected, Ordering::Release);
    }

    /// Ignore provisional endpoints with no local or transcribed speech and closing turns.
    pub(crate) fn awaiting_reply(&self) -> bool {
        (self.local_speech_confirmed.load(Ordering::Acquire)
            || self.saw_input_transcript.load(Ordering::Acquire))
            && !self.cancel.load(Ordering::Acquire)
            && !self.is_silent_ack_closing()
            && !self.is_silent_ack_closed()
    }

    pub(crate) fn record_voice_cue(&self, cue: VoiceCue) {
        self.barge_in_vad.lock().unwrap().voice_cues.push(cue);
    }

    /// Returns the recorded post-turn wake outcome (`1` = confirmed addressed, `2` = false wake).
    pub fn wake_outcome(&self) -> u8 {
        self.wake_outcome.load(Ordering::Acquire)
    }

    /// Number of confirmed addressed turns completed so far in this live session.
    pub fn completed_confirmed_turns(&self) -> u32 {
        self.completed_confirmed_turns.load(Ordering::Acquire)
    }

    /// True if this live voice session connected with a resumed session token or entered a
    /// follow-up turn.
    pub fn was_resumed(&self) -> bool {
        self.was_resumed.load(Ordering::Acquire)
    }

    pub(crate) fn terminal_error(&self) -> (Option<&str>, Option<u16>) {
        self.terminal_error
            .get()
            .map(|(kind, code)| (Some(kind.as_str()), *code))
            .unwrap_or_default()
    }

    #[cfg(all(test, feature = "qa"))]
    pub(crate) fn mark_wedged_resume_for_test(&self) {
        self.wedged_resume.store(true, Ordering::Release);
    }

    /// True if this live voice session exited after detecting a wedged resumed session.
    pub fn wedged_resume_detected(&self) -> bool {
        self.wedged_resume.load(Ordering::Acquire)
    }

    /// True if this live voice session aborted due to mid-turn digital-zero PCM24k dropout and
    /// requested clean recovery (without crashing to `Phase::Error`).
    pub fn pcm24k_zero_dropout_detected(&self) -> bool {
        self.pcm24k_zero_dropout.load(Ordering::Acquire)
    }

    /// True if the active provider turn has provider-side evidence of a wedged resumed session
    /// (`InputTranscript`, `ResumeUnavailable`, or spurious pre-output `Interrupted`).
    pub fn has_wedged_resume_evidence(&self) -> bool {
        self.saw_input_transcript.load(Ordering::Acquire)
            || self.wedged_signal.load(Ordering::Acquire)
    }

    /// Records that `Core` retracted this wake due to dead air (no speech after wake).
    pub fn mark_wake_dead_air(&self) {
        self.wake_feedback_override.store(1, Ordering::Release);
    }

    /// Records that the user immediately stopped this wake before any turn succeeded.
    pub fn mark_wake_stopped(&self) {
        self.wake_feedback_override.store(2, Ordering::Release);
    }

    /// Records an explicit false-wake rejection from `Core`.
    pub fn mark_wake_rejected_fp(&self) {
        self.wake_feedback_override.store(3, Ordering::Release);
    }

    /// Records that a local barge-in was retracted because no follow-up speech arrived.
    pub fn mark_local_barge_in_retracted(&self) {
        self.local_barge_in_retracted.store(true, Ordering::Release);
    }

    /// Records that the local stop-phrase detector triggered barge-in/stop on this turn.
    pub fn mark_stop_phrase_barge_in(&self) {
        self.stop_phrase_barge_in.store(true, Ordering::Release);
    }

    /// Records observed mic speech-over-noise SNR in dB for `TurnTrace` telemetry.
    pub fn record_mic_snr_db(&self, snr_db: f32) {
        if !snr_db.is_finite() {
            return;
        }
        let cur = f32::from_bits(self.mic_snr_db_bits.load(Ordering::Acquire));
        if !cur.is_finite() || snr_db > cur {
            self.mic_snr_db_bits.store(snr_db.to_bits(), Ordering::Release);
        }
    }

    /// Current speaker window for epoch-stamped microphone events.
    pub fn current_barge_in_vad_epoch(&self) -> u64 {
        self.barge_in_vad.lock().unwrap().active_epoch
    }

    /// Records one capture frame blocked by the `Speaking`/`Thinking` barge-in onset grace window
    /// for zero-PII `TurnTrace` diagnostics.
    pub fn record_barge_in_vad_grace_blocked(&self, frame_ms: u32) {
        self.barge_in_vad
            .lock()
            .unwrap()
            .record_grace_blocked(None, frame_ms);
    }

    /// Epoch-fenced variant called by `Core::on_mic` so queued capture frames from a retired
    /// turn cannot escape into a successor turn even if the worker reopened ownership early.
    pub fn record_barge_in_vad_grace_blocked_for_epoch(&self, epoch: u64, frame_ms: u32) {
        self.barge_in_vad
            .lock()
            .unwrap()
            .record_grace_blocked(Some(epoch), frame_ms);
    }

    /// Records one armed post-AEC local barge-in VAD frame for zero-PII `TurnTrace` diagnostics.
    pub fn record_barge_in_vad_frame(
        &self,
        frame_ms: u32,
        update: audio::VadFrameUpdate,
        triggered: bool,
    ) {
        self.barge_in_vad.lock().unwrap().record_armed_frame(
            None,
            frame_ms,
            false,
            update.peak_rms_dbfs,
            update.barge_in_threshold_dbfs,
            update.peak_prob,
            update.barge_in_streak_ms,
            triggered,
        );
    }

    /// Epoch-fenced variant called by `Core::on_mic`.
    pub fn record_barge_in_vad_frame_for_epoch(
        &self,
        epoch: u64,
        frame_ms: u32,
        silero: bool,
        update: audio::VadFrameUpdate,
        triggered: bool,
    ) {
        self.barge_in_vad.lock().unwrap().record_armed_frame(
            Some(epoch),
            frame_ms,
            silero,
            update.peak_rms_dbfs,
            update.barge_in_threshold_dbfs,
            update.peak_prob,
            update.barge_in_streak_ms,
            triggered,
        );
    }

    /// Atomically consumes and clears the accumulated barge-in VAD window for the active turn.
    pub fn take_barge_in_vad_telemetry(&self) -> Option<BargeInVadTelemetry> {
        self.barge_in_vad.lock().unwrap().telemetry.take()
    }

    /// True while this turn is in the silent-ack `CloseMicPreserveSession` closing window.
    pub fn is_silent_ack_closing(&self) -> bool {
        self.silent_ack_fence.is_closing()
    }

    /// True once a silent-ack closing window has already committed terminal close.
    pub fn is_silent_ack_closed(&self) -> bool {
        self.silent_ack_fence.is_closed()
    }

    /// True while at least one tool call (`music.play`, `youtube.play`, etc.) is actively
    /// executing for the current turn, so `Core::on_mic` gates uplink audio behind local
    /// neural VAD instead of letting unconfirmed room noise trip cloud `server_vad`.
    pub fn is_tool_in_flight(&self) -> bool {
        self.in_flight_tool_active.load(Ordering::Acquire)
    }

    /// Triggers local barge-in under `outbound_fence` with a FIFO interrupt barrier and replays
    /// buffered consonant-onset frames strictly after `session.interrupt().await` completes.
    pub fn local_barge_in_with_replay(
        &self,
        controller: &QuackApplianceController,
        replay_frames: &[audio::CaptureFrame],
    ) {
        self.silent_ack_fence.arm_interrupt_barrier(|barrier_rx| {
            self.barge_in_pace_bytes
                .store(BARGE_IN_PREROLL_PACE_BUDGET_BYTES, Ordering::Release);
            self.local_eos_armed_gen.store(0, Ordering::Release);
            self.local_vad_eos_ms_since_session.store(0, Ordering::Release);
            self.local_speech_confirmed.store(false, Ordering::Release);
            self.local_barge_in.store(true, Ordering::Release);
            let _ = self
                .pcm_tx
                .try_send(VoiceUplink::AwaitInterruptBarrier(barrier_rx));
        });
        self.barge_in_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        self.voice_stream.lock().unwrap().abort_and_clear(false);
        controller.mark_ui_dirty();
        let silence = [0i16; 320];
        for _ in 0..crate::core::SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES {
            self.push_pcm(&silence);
        }
        for pre in replay_frames {
            self.push_capture_frame(pre, true);
        }
        log::info!(
            event = "quack_voice_local_barge_in",
            turn_id = self.turn_id;
            "Project Quack direct voice turn {} local barge-in flushed speaker audio",
            self.turn_id
        );
    }

    /// Marks this session as attached to `Core`'s local `RoomVad` from turn creation so even
    /// transcript-first music bleed before frame 0 cannot defeat the silent-ack closing window.
    pub fn enable_silent_ack_local_vad_gate(&self) {
        self.silent_ack_fence.enable_core_local_vad_gate();
    }

    /// Atomically claims the active silent-ack closing window for local barge-in under
    /// `outbound_fence`, enqueuing a FIFO interrupt barrier followed by `replay_frames` so the
    /// triggering speech onset is delivered strictly after `session.interrupt().await` completes.
    pub fn try_claim_silent_ack_local_barge_in(
        &self,
        controller: &QuackApplianceController,
        replay_frames: &[audio::CaptureFrame],
    ) -> bool {
        let claimed = self.silent_ack_fence.try_claim_local_barge_in(|barrier_rx| {
            self.barge_in_pace_bytes
                .store(BARGE_IN_PREROLL_PACE_BUDGET_BYTES, Ordering::Release);
            self.local_eos_armed_gen.store(0, Ordering::Release);
            self.local_vad_eos_ms_since_session.store(0, Ordering::Release);
            self.local_speech_confirmed.store(false, Ordering::Release);
            self.local_barge_in.store(true, Ordering::Release);
            let _ = self
                .pcm_tx
                .try_send(VoiceUplink::AwaitInterruptBarrier(barrier_rx));
        });
        if claimed {
            self.barge_in_wake.notify_one();
            controller.voice_sound_boundary.store(0, Ordering::Release);
            self.voice_stream.lock().unwrap().abort_and_clear(false);
            controller.mark_ui_dirty();
            let silence = [0i16; 320];
            for _ in 0..crate::core::SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES {
                self.push_pcm(&silence);
            }
            for pre in replay_frames {
                self.push_capture_frame(pre, true);
            }
        }
        claimed
    }

    /// Records when local neural VAD / `ListeningAudioGate` detects speech end for the active
    /// turn so `TurnTrace` can compute `eos_drag_ms = end_of_speech_ms - local_vad_eos_ms`.
    pub fn mark_local_vad_eos(&self) {
        let _fence = self.outbound_fence.lock().unwrap();
        let ms = self.session_origin.elapsed().as_millis() as u64;
        self.local_vad_eos_explicit.store(true, Ordering::Release);
        self.local_speech_confirmed.store(true, Ordering::Release);
        self.local_vad_eos_ms_since_session
            .store(ms.saturating_add(1), Ordering::Release);
        let eos_gen = self.local_eos_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.local_eos_armed_gen.store(eos_gen, Ordering::Release);
    }

    pub fn clear_local_vad_eos(&self) {
        let _fence = self.outbound_fence.lock().unwrap();
        self.local_eos_armed_gen.store(0, Ordering::Release);
        self.local_vad_eos_ms_since_session.store(0, Ordering::Release);
    }

    /// Enqueue the fallback behind the PCM it ends. A full queue leaves automatic VAD in charge.
    pub fn queue_input_end(&self) {
        let marker = self.local_eos_armed_gen.load(Ordering::Acquire);
        let _capture = self.memory_capture.lock().unwrap();
        if marker != 0
            && !self.cancel.load(Ordering::Acquire)
            && !self.memory_input_blocked.load(Ordering::Acquire)
            && let Ok(permit) = self.uplink_budget.reserve(&self.pcm_tx)
        {
            permit.send(VoiceUplink::EndOfSpeech(marker));
        }
    }

    /// Bounded, paced replay of buffered capture frames when recovering a wedged resumed session.
    /// Reserves half of [`LIVE_VOICE_PCM_CHANNEL_CAPACITY`] for live capture frames during cold
    /// reconnect so `dropped_pcm_frames` stays strictly `0`.
    pub fn push_recovery_replay(&self, frames: &[audio::CaptureFrame]) -> usize {
        let replay_slots = || {
            RECOVERY_REPLAY_LIMIT.saturating_sub(self.pcm_tx.max_capacity() - self.pcm_tx.capacity())
        };
        if frames.is_empty()
            || self.cancel.load(Ordering::Acquire)
            || self.memory_input_blocked.load(Ordering::Acquire)
        {
            return 0;
        }
        let available = replay_slots();
        if available == 0 {
            return 0;
        }
        let take = frames.len().min(available);
        let slice = &frames[frames.len() - take..];
        let mut pushed = 0usize;
        let mut replay_bytes = 0usize;
        for frame in slice {
            if replay_slots() == 0 {
                break;
            }
            self.push_capture_frame(frame, true);
            pushed += 1;
            replay_bytes = replay_bytes.saturating_add(frame.samples.len() * 2);
        }
        if replay_bytes > 0 {
            let pace_bytes = replay_bytes.min(BARGE_IN_PREROLL_PACE_BUDGET_BYTES);
            self.barge_in_pace_bytes
                .fetch_max(pace_bytes, Ordering::AcqRel);
        }
        pushed
    }

    /// Non-blocking enqueue of a 20 ms 16 kHz mono capture frame into the Gemini Live uplink.
    pub fn push_pcm(&self, samples: &[i16]) {
        self.queue_pcm(samples, None);
    }

    pub fn push_capture_frame(&self, frame: &audio::CaptureFrame, eligible: bool) {
        if eligible && !self.local_vad_eos_explicit.load(Ordering::Acquire) {
            let (confirmed_speech, backdate) = {
                let mut detector = self.local_vad_eos_fallback.lock().unwrap();
                let backdate = detector.observe(frame.level.rms_dbfs);
                (detector.has_confirmed_speech(), backdate)
            };
            if confirmed_speech {
                self.local_speech_confirmed.store(true, Ordering::Release);
            }
            if let Some(backdate_ms) = backdate {
                let ms = (self.session_origin.elapsed().as_millis() as u64)
                    .saturating_sub(backdate_ms);
                self.local_vad_eos_ms_since_session
                    .store(ms.saturating_add(1), Ordering::Release);
            }
        }
        self.queue_pcm(&frame.samples, Some((frame, eligible)));
    }

    fn queue_pcm(&self, samples: &[i16], frame: Option<(&audio::CaptureFrame, bool)>) {
        if self.cancel.load(Ordering::Acquire) || self.memory_input_blocked.load(Ordering::Acquire) {
            return;
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        match self.uplink_budget.reserve(&self.pcm_tx) {
            Ok(admitted) => {
                // Hold memory_capture lock across input_blocked check, push, and non-blocking
                // channel send so seal_and_block_input strictly linearizes uplink cutoff.
                let mut capture = self.memory_capture.lock().unwrap();
                let allow_send = match frame {
                    Some((frame, eligible)) => capture.push(frame, eligible, &bytes),
                    None => capture.push_unframed(),
                };
                if allow_send {
                    if samples.iter().any(|&s| s != 0) {
                        self.user_pcm_admitted.store(true, Ordering::Release);
                    }
                    admitted.send(VoiceUplink::Pcm(bytes));
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                self.dropped_pcm_frames.fetch_add(1, Ordering::Relaxed);
                if let Some((frame, eligible)) = frame {
                    self.memory_capture.lock().unwrap().dropped(frame, eligible);
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    fn cancel_memory_capture(&self) {
        let mut capture = self.memory_capture.lock().unwrap();
        let isolated = self.memory_input_blocked.load(Ordering::Acquire)
            || capture.request.used_memory();
        capture.cancel();
        if isolated {
            let _ = self.dialogue_tx.send(UiCommand::Dialogue {
                session_id: self.turn_id,
                update: DialogueUpdate::ForgetThread,
            });
        }
    }

    #[cfg(test)]
    pub(super) fn current_memory_request(&self) -> Arc<VoiceMemoryRequest> {
        self.memory_capture.lock().unwrap().request.clone()
    }

    #[cfg(test)]
    pub(super) fn last_captured_frame(&self) -> Option<u64> {
        self.memory_capture.lock().unwrap().last_frame
    }

    /// Monotonic turn identifier matching the initial turn on this live voice handle.
    pub fn turn_id(&self) -> u64 {
        self.turn_id
    }

    /// Number of capture frames dropped due to uplink channel saturation.
    pub fn dropped_pcm_frames(&self) -> u64 {
        self.dropped_pcm_frames.load(Ordering::Relaxed)
    }

    /// Immediately cancels the turn, bumps `turn_id` fencing, clears session resumption, and
    /// flushes/aborts speaker audio.
    pub fn cancel(&self, controller: &QuackApplianceController) {
        self.preserve_resume.store(false, Ordering::Release);
        {
            let _fence = self.outbound_fence.lock().unwrap();
            self.barge_in_vad.lock().unwrap().echo.seal();
            self.cancel.store(true, Ordering::Release);
            controller.runtime().ctx.sessions.barge_in();
        }
        self.cancel_memory_capture();
        self.cancel_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        controller.runtime().ctx.clear_resume_token();
        self.voice_stream.lock().unwrap().abort_and_clear(true);
        controller.clear_voice_tool_pill();
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_cancelled",
            turn_id = self.turn_id,
            dropped_pcm_frames = self.dropped_pcm_frames();
            "Project Quack direct voice turn {} cancelled",
            self.turn_id
        );
    }

    /// Quietly closes an idle multi-turn session after follow-up timeout while preserving the
    /// latest `ResumeToken` so a follow-up wake retains conversational context.
    pub fn finish_idle(&self, controller: &QuackApplianceController) {
        self.finish_idle_with_speech_seen(controller, false);
    }

    /// Quietly closes an idle multi-turn session, recording whether confirmed user speech
    /// cleared the short dead-air retract timer without producing any model reply.
    pub fn finish_idle_with_speech_seen(
        &self,
        controller: &QuackApplianceController,
        speech_seen: bool,
    ) {
        self.speech_seen_before_idle
            .store(speech_seen, Ordering::Release);
        self.preserve_resume.store(true, Ordering::Release);
        {
            let _fence = self.outbound_fence.lock().unwrap();
            self.barge_in_vad.lock().unwrap().echo.seal();
            self.cancel.store(true, Ordering::Release);
        }
        self.cancel_memory_capture();
        self.cancel_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        self.voice_stream.lock().unwrap().abort_and_clear(true);
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_idle_closed",
            turn_id = self.turn_id,
            speech_seen = speech_seen,
            dropped_pcm_frames = self.dropped_pcm_frames();
            "Project Quack direct voice turn {} closed quietly (resume token preserved unless wedged)",
            self.turn_id
        );
    }

    /// Immediately flushes local speaker playback on post-AEC3 neural-VAD barge-in while keeping
    /// the live WebSocket session and mic uplink open so the provider hears the user cleanly.
    pub fn local_barge_in(&self, controller: &QuackApplianceController) {
        self.barge_in_pace_bytes
            .store(BARGE_IN_PREROLL_PACE_BUDGET_BYTES, Ordering::Release);
        {
            let _fence = self.outbound_fence.lock().unwrap();
            self.local_eos_armed_gen.store(0, Ordering::Release);
            self.local_vad_eos_ms_since_session.store(0, Ordering::Release);
            self.local_speech_confirmed.store(false, Ordering::Release);
            self.local_barge_in.store(true, Ordering::Release);
        }
        self.barge_in_wake.notify_one();
        controller.voice_sound_boundary.store(0, Ordering::Release);
        self.voice_stream.lock().unwrap().abort_and_clear(false);
        controller.mark_ui_dirty();
        log::info!(
            event = "quack_voice_local_barge_in",
            turn_id = self.turn_id;
            "Project Quack direct voice turn {} local barge-in flushed speaker audio",
            self.turn_id
        );
    }
}

pub(super) fn voice_provider_id_for_env(api_key_env: &str) -> Option<&'static str> {
    match api_key_env.trim() {
        "OPENAI_API_KEY"
        | "ANTHROPIC_API_KEY"
        | "OPENROUTER_API_KEY"
        | "FAL_KEY"
        | "ELEVENLABS_API_KEY" => None,
        // `start_live_voice_turn` connects strictly to Google Gemini Live, so only Gemini/custom
        // env names may resolve the `"gemini"` credential from `ai-auth.json`.
        "" | "GEMINI_API_KEY" | "GOOGLE_API_KEY" | _ => Some("gemini"),
    }
}

impl QuackApplianceController {
    /// Whether hands-free wake-word detections should play the soft audible `wake` chime
    /// (`true` by default; live-toggleable via `settings.patch { "wake_chime": bool }`).
    pub fn wake_chime(&self) -> bool {
        let s = self.runtime.ctx.settings.get();
        if s.wake_chime_explicit {
            s.wake_chime
        } else {
            self.wake_cfg.wake_chime
        }
    }

    /// Substitutes the transport for the next real Core-triggered voice turn.
    #[cfg(feature = "qa")]
    pub fn inject_qa_voice(&self, session: Arc<dyn VoiceSession>) {
        *self.qa_next_voice.lock().unwrap() = Some(session);
    }

    /// Enable or disable `CloseMicPreserveSession` session exit on injected QA transports.
    #[cfg(feature = "qa")]
    pub fn set_qa_close_on_terminal_turn(&self, close: bool) {
        self.qa_close_on_terminal_turn.store(close, Ordering::Release);
    }

    /// Resolves the live voice provider API key from `<state_dir>/ai-auth.json` first,
    /// falling back to `self.api_key_env` in the process environment.
    pub(super) fn resolve_voice_api_key(&self) -> Result<String, String> {
        let Some(provider_id) = voice_provider_id_for_env(&self.api_key_env) else {
            return Err(format!(
                "unsupported voice provider env {} (live voice only supports Gemini)",
                self.api_key_env
            ));
        };
        quack_agent::companion::resolve_provider_api_key(
            &self.state_dir,
            provider_id,
            &self.api_key_env,
        )
        .ok_or_else(|| {
            format!(
                "missing voice API key for provider '{provider_id}' (not in ai-auth.json or env {})",
                self.api_key_env
            )
        })
    }

    /// Resolve effective live voice provider preference: any explicit runtime Phone Companion
    /// setting (including `"auto"`, marked via `voice_provider_explicit`) overrides static
    /// `quack.toml` `voice.provider`; explicit TOML `"gemini"` / `"openai_codex"` / `"xai_grok"`
    /// applies only when runtime settings are still at default `"auto"` (`!voice_provider_explicit`).
    pub(super) fn effective_voice_provider_preference(
        &self,
    ) -> quack_agent::VoiceProviderPreference {
        let settings = self.runtime.ctx.settings.get();
        let settings_pref = quack_agent::VoiceProviderPreference::parse(&settings.voice_provider)
            .unwrap_or_default();
        if settings.voice_provider_explicit
            || settings_pref != quack_agent::VoiceProviderPreference::Auto
        {
            return settings_pref;
        }
        quack_agent::VoiceProviderPreference::parse(&self.voice_cfg.provider).unwrap_or_default()
    }

    /// Resolve a Bearer key for a local voice endpoint while preventing saved `"local_server"`
    /// credentials from leaking to unrelated third-party origins when `use_shared_server == false`.
    fn resolve_local_voice_api_key(
        state_dir: &std::path::Path,
        shared_server_url: &str,
        use_shared_server: bool,
        target_urls: &[&str],
        static_api_key_env: &str,
    ) -> Option<String> {
        let canonical_origin = |raw: &str| -> Option<(String, String, u16)> {
            let (scheme, host, port) = quack_agent::security::normalized_url_origin(raw)?;
            let mapped = match scheme.as_str() {
                "ws" => "http".to_string(),
                "wss" => "https".to_string(),
                other => other.to_string(),
            };
            Some((mapped, host, port))
        };
        let origin_matches_shared = if use_shared_server {
            true
        } else {
            let shared_origin = canonical_origin(shared_server_url);
            shared_origin.is_some()
                && !target_urls.is_empty()
                && target_urls
                    .iter()
                    .all(|raw| canonical_origin(raw) == shared_origin)
        };
        if origin_matches_shared {
            quack_agent::resolve_provider_api_key(state_dir, "local_server", static_api_key_env)
        } else {
            let env_name = static_api_key_env.trim();
            if env_name.is_empty() {
                None
            } else {
                std::env::var(env_name)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            }
        }
    }

    fn voice_provider_cooldown_duration(reason_tag: &str, err_msg: &str) -> Duration {
        let lower_reason = reason_tag.to_ascii_lowercase();
        let lower_err = err_msg.to_ascii_lowercase();
        if lower_reason.contains("quota")
            || lower_reason.contains("rate")
            || lower_reason.contains("billing")
            || lower_err.contains("429")
            || lower_err.contains("402")
            || lower_err.contains("depleted")
            || lower_err.contains("exhausted")
            || lower_err.contains("usage limit")
            || lower_err.contains("insufficient_quota")
            || lower_err.contains("rate_limit_exceeded")
        {
            Duration::from_secs(15 * 60)
        } else if lower_reason.contains("transport")
            || lower_reason.contains("unreachable")
            || lower_reason.contains("transient")
            || lower_err.contains("500")
            || lower_err.contains("502")
            || lower_err.contains("503")
            || lower_err.contains("504")
            || lower_err.contains("1011")
            || lower_err.contains("timeout")
            || lower_err.contains("timed out")
            || lower_err.contains("connect")
            || lower_err.contains("reset")
            || lower_err.contains("dns")
        {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(2 * 60)
        }
    }

    fn post_connect_failure_cooldown(error_kind: Option<&str>, no_response: bool) -> Option<Duration> {
        if !no_response {
            return None;
        }
        match error_kind {
            Some("billing_depleted") => Some(Duration::from_secs(15 * 60)),
            Some(
                "ws_reset"
                | "ws_closed"
                | "post_eos_timeout"
                | "post_eos_no_response"
                | "timeout"
                | "connect_failed"
                | "tls_handshake"
                | "provider_error",
            ) => Some(Duration::from_secs(60)),
            Some(kind) if kind.starts_with("ws_") && kind != "ws_1000" => {
                Some(Duration::from_secs(60))
            }
            _ => None,
        }
    }

    /// Stable-partition `candidates` so providers currently inside a quota/auth cooldown window
    /// are deprioritized behind healthy fallbacks (eliminating repeated 5 s 429 delays on every
    /// wake turn), while remaining at the tail as last-resort fallbacks if every other provider
    /// also fails.
    pub(super) fn prioritize_non_cooled_providers(
        candidates: &mut Vec<quack_agent::VoiceProviderKind>,
        cooldowns: &mut HashMap<quack_agent::VoiceProviderKind, Instant>,
        now: Instant,
    ) {
        cooldowns.retain(|_, until| *until > now);
        if candidates.len() <= 1 || cooldowns.is_empty() {
            return;
        }
        let mut healthy = Vec::with_capacity(candidates.len());
        let mut cooled = Vec::new();
        for kind in candidates.drain(..) {
            if cooldowns.get(&kind).is_some_and(|until| *until > now) {
                cooled.push(kind);
            } else {
                healthy.push(kind);
            }
        }
        healthy.extend(cooled);
        *candidates = healthy;
    }

    /// Merge persisted `<state_dir>/ai-config.json` with static TOML `[quack.voice.local_*]`
    /// fallbacks so either Phone Companion or `quack.toml` can configure Local Voice cleanly.
    fn effective_runtime_ai_config(&self) -> quack_agent::RuntimeAiConfig {
        Self::effective_runtime_ai_config_from(&self.state_dir, &self.voice_cfg)
    }

    fn effective_runtime_ai_config_from(
        state_dir: &Path,
        voice_cfg: &crate::config::QuackVoiceCfg,
    ) -> quack_agent::RuntimeAiConfig {
        let mut rt = quack_agent::load_ai_config_readonly(state_dir);
        if !rt.has_local_realtime() && voice_cfg.local_realtime.enabled {
            rt.local_realtime = voice_cfg.local_realtime.clone();
        }
        if !rt.has_local_modular() && voice_cfg.local_modular.enabled {
            rt.local_modular = voice_cfg.local_modular.clone();
        }
        rt
    }

    /// Resolve ordered live voice provider candidates and optional Gemini API key.
    pub(super) fn resolve_voice_candidates(
        &self,
    ) -> Result<(Option<String>, Vec<quack_agent::VoiceProviderKind>), String> {
        let pref = self.effective_voice_provider_preference();
        let ai_cfg = self.effective_runtime_ai_config();
        let local_realtime_url = ai_cfg.effective_realtime_base_url();
        let api_key_env = self.voice_cfg.local_realtime.api_key_env.as_str();
        let local_realtime_key = Self::resolve_local_voice_api_key(
            &self.state_dir,
            &ai_cfg.local_server.base_url,
            ai_cfg.local_realtime.use_shared_server,
            &[local_realtime_url.as_str()],
            api_key_env,
        );
        let local_fp = local_realtime_config_fingerprint(
            &ai_cfg,
            api_key_env,
            local_realtime_key.as_deref(),
        );
        let local_cfg_changed = if let Ok(mut prev) = self.local_ai_config_fingerprint.lock() {
            let changed = prev.as_deref().is_some_and(|old| old != local_fp);
            *prev = Some(local_fp);
            changed
        } else {
            false
        };
        let has_local_realtime = ai_cfg.has_local_realtime();
        let has_local_modular = ai_cfg.has_local_modular();
        let has_codex = quack_agent::has_codex_credentials(&self.state_dir);
        let has_xai = quack_agent::has_xai_oauth_credentials(&self.state_dir);
        let gemini_res = self.resolve_voice_api_key();
        let gemini_key = gemini_res.as_ref().ok().cloned();
        let mut candidates = quack_agent::ordered_voice_providers_with_local(
            pref,
            has_local_realtime,
            has_local_modular,
            has_codex,
            has_xai,
            gemini_key.is_some(),
        );
        if let Ok(mut cooldowns) = self.voice_provider_cooldowns.lock() {
            if local_cfg_changed {
                cooldowns.remove(&quack_agent::VoiceProviderKind::LocalRealtime);
            }
            Self::prioritize_non_cooled_providers(&mut candidates, &mut cooldowns, Instant::now());
        }
        if !candidates.is_empty() {
            return Ok((gemini_key, candidates));
        }
        match pref {
            quack_agent::VoiceProviderPreference::LocalRealtime => Err(
                "Local Realtime Voice server is not configured (set Server URL in Phone Companion)"
                    .into(),
            ),
            quack_agent::VoiceProviderPreference::LocalModular => Err(
                "Local Modular Voice endpoints are not configured (set Server URL in Phone Companion)"
                    .into(),
            ),
            quack_agent::VoiceProviderPreference::OpenAiCodex => Err(
                "Sign in with ChatGPT is not connected (connect in Phone Companion or `quackctl codex-login`)"
                    .into(),
            ),
            quack_agent::VoiceProviderPreference::XaiGrok => Err(
                "Sign in with xAI is not connected (connect in Phone Companion or `quackctl xai-login`)"
                    .into(),
            ),
            quack_agent::VoiceProviderPreference::Gemini
            | quack_agent::VoiceProviderPreference::Auto => Err(gemini_res.unwrap_err()),
        }
    }

    /// Pre-flight credential check: returns `true` when either a QA voice transport is
    /// injected or at least one configured live voice provider (`local_realtime`, `local_modular`,
    /// `openai_codex`, `xai_grok`, or `gemini`) has credentials/endpoints available under the
    /// active provider preference.
    pub fn has_voice_api_key(&self) -> bool {
        self.voice_config_diagnostic().is_none()
    }

    /// Returns `Some((provider, reason))` when live voice cannot start under the active provider
    /// preference (e.g. `("openai_codex", "Sign in with ChatGPT is not connected ...")`), or
    /// `None` when at least one candidate (or QA override) is ready.
    pub fn voice_config_diagnostic(&self) -> Option<(String, String)> {
        #[cfg(feature = "qa")]
        if self.qa_next_voice.lock().unwrap().is_some() {
            return None;
        }
        let pref = self.effective_voice_provider_preference();
        self.resolve_voice_candidates()
            .err()
            .map(|reason| (pref.as_str().to_string(), reason))
    }

    /// Short, calm household setup notice for the configured voice provider when no credential is set.
    pub fn voice_api_key_setup_notice(&self) -> String {
        match self.effective_voice_provider_preference() {
            quack_agent::VoiceProviderPreference::LocalRealtime
            | quack_agent::VoiceProviderPreference::LocalModular => {
                return "Local Voice needs a server URL — configure it in Phone Companion.".into();
            }
            quack_agent::VoiceProviderPreference::OpenAiCodex => {
                return "Voice needs Sign in with ChatGPT — connect it in Phone Companion.".into();
            }
            quack_agent::VoiceProviderPreference::XaiGrok => {
                return "Voice needs Sign in with xAI — connect it in Phone Companion.".into();
            }
            quack_agent::VoiceProviderPreference::Auto
            | quack_agent::VoiceProviderPreference::Gemini => {}
        }
        let (article, provider) = match voice_provider_id_for_env(&self.api_key_env) {
            Some("openai") => ("an", "OpenAI"),
            _ => ("a", "Gemini"),
        };
        format!("Voice needs {article} {provider} API key — add it in Phone Companion.")
    }

    /// Starts a live direct-voice turn on the shared Tokio runtime, streaming 16 kHz mic PCM16
    /// straight into `TungsteniteGeminiLiveSession` and playing returned 24 kHz audio through
    /// `audio::Player::open_voice_stream`.
    pub fn start_live_voice_turn(
        &self,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
        ui_tx: std::sync::mpsc::Sender<UiCommand>,
        wake_language_hint: Option<String>,
    ) -> Result<LiveVoiceTurnHandle, String> {
        self.start_live_voice_turn_with_wake(
            player,
            core_tx,
            ui_tx,
            wake_language_hint,
            None,
            None,
        )
    }

    /// Starts a live direct-voice turn with optional wake detection and mode metadata stamped onto
    /// every `TurnTrace` emitted during the session.
    pub fn start_live_voice_turn_with_wake(
        &self,
        player: Player,
        core_tx: std::sync::mpsc::Sender<CoreEvent>,
        ui_tx: std::sync::mpsc::Sender<UiCommand>,
        wake_language_hint: Option<String>,
        wake_detection: Option<wakeword::WakeDetection>,
        wake_mode: Option<&str>,
    ) -> Result<LiveVoiceTurnHandle, String> {
        #[cfg(feature = "qa")]
        let injected = self.qa_next_voice.lock().unwrap().take();
        #[cfg(not(feature = "qa"))]
        let injected: Option<Arc<dyn VoiceSession>> = None;
        #[cfg(feature = "qa")]
        let close_on_terminal_turn =
            injected.is_none() || self.qa_close_on_terminal_turn.load(Ordering::Acquire);
        #[cfg(not(feature = "qa"))]
        let close_on_terminal_turn = true;
        let (gemini_api_key, voice_candidates) = if injected.is_some() {
            (None, Vec::new())
        } else {
            self.resolve_voice_candidates()?
        };
        let voice_provider_pref = self.effective_voice_provider_preference();
        let state_dir_bg = self.state_dir.clone();
        let voice_cfg_bg = self.voice_cfg.clone();

        self.clear_voice_tool_pill();
        let pill_bridge = VoicePillBridge {
            pill: Arc::clone(&self.voice_tool_pill),
            ui_dirty: self.ui_dirty.clone(),
            tokio_handle: self.tokio_rt.handle().clone(),
        };
        let device_room = self.device_room.clone();

        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<VoiceUplink>(STARTUP_UPLINK_CAPACITY);
        let uplink_budget = Arc::new(UplinkBudget::new());
        let drain_budget = Arc::clone(&uplink_budget);
        let cancel = Arc::new(AtomicBool::new(false));
        let preserve_resume = Arc::new(AtomicBool::new(false));
        let speech_seen_before_idle = Arc::new(AtomicBool::new(false));
        let cancel_wake = Arc::new(tokio::sync::Notify::new());
        let wake_bg = Arc::clone(&cancel_wake);
        let local_barge_in = Arc::new(AtomicBool::new(false));
        let local_barge_in_bg = Arc::clone(&local_barge_in);
        let barge_in_pace_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let barge_in_pace_bg = Arc::clone(&barge_in_pace_bytes);
        let barge_in_wake = Arc::new(tokio::sync::Notify::new());
        let barge_in_wake_bg = Arc::clone(&barge_in_wake);
        let voice_stream = Arc::new(Mutex::new(VoiceStreamSlot::new(Arc::clone(
            &self.voice_audio_streams,
        ))));
        let dropped_pcm_frames = Arc::new(AtomicU64::new(0));
        let user_pcm_admitted = Arc::new(AtomicBool::new(false));
        let wake_outcome = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let wake_outcome_bg = Arc::clone(&wake_outcome);
        let was_resumed = Arc::new(AtomicBool::new(false));
        let was_resumed_bg = Arc::clone(&was_resumed);
        let terminal_error = Arc::new(std::sync::OnceLock::new());
        let terminal_error_bg = Arc::clone(&terminal_error);
        let wedged_resume = Arc::new(AtomicBool::new(false));
        let wedged_resume_bg = Arc::clone(&wedged_resume);
        let pcm24k_zero_dropout = Arc::new(AtomicBool::new(false));
        let pcm24k_zero_dropout_bg = Arc::clone(&pcm24k_zero_dropout);
        let saw_input_transcript = Arc::new(AtomicBool::new(false));
        let saw_input_transcript_bg = Arc::clone(&saw_input_transcript);
        let wedged_signal = Arc::new(AtomicBool::new(false));
        let wedged_signal_bg = Arc::clone(&wedged_signal);
        let completed_confirmed_turns = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let completed_confirmed_turns_bg = Arc::clone(&completed_confirmed_turns);
        let wake_feedback_override = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let wake_feedback_override_bg = Arc::clone(&wake_feedback_override);
        let local_barge_in_retracted = Arc::new(AtomicBool::new(false));
        let local_barge_in_retracted_bg = Arc::clone(&local_barge_in_retracted);
        let stop_phrase_barge_in = Arc::new(AtomicBool::new(false));
        let stop_phrase_barge_in_bg = Arc::clone(&stop_phrase_barge_in);
        let mic_snr_db_bits = Arc::new(std::sync::atomic::AtomicU32::new(f32::NAN.to_bits()));
        let mic_snr_db_bits_bg = Arc::clone(&mic_snr_db_bits);
        let barge_in_vad = Arc::new(Mutex::new(BargeInVadWindowState::new(&player)));
        let barge_in_vad_bg = Arc::clone(&barge_in_vad);
        let session_origin = Instant::now();
        let local_vad_eos_ms_since_session = Arc::new(AtomicU64::new(0));
        let local_vad_eos_ms_bg = Arc::clone(&local_vad_eos_ms_since_session);
        let local_eos_seq = Arc::new(AtomicU64::new(0));
        let local_eos_armed_gen = Arc::new(AtomicU64::new(0));
        let local_eos_armed_gen_bg = Arc::clone(&local_eos_armed_gen);
        let local_vad_eos_explicit = Arc::new(AtomicBool::new(false));
        let local_vad_eos_explicit_bg = Arc::clone(&local_vad_eos_explicit);
        let local_speech_confirmed = Arc::new(AtomicBool::new(false));
        let local_speech_confirmed_bg = Arc::clone(&local_speech_confirmed);
        let local_vad_eos_fallback = Arc::new(Mutex::new(LocalVadEosFallback::default()));
        let local_vad_eos_fallback_bg = Arc::clone(&local_vad_eos_fallback);
        let wake_mode_owned = wake_mode.map(str::to_owned);
        let wake_pack_sha256 =
            compute_wake_pack_sha256(self.whisper_wake_pack.lock().unwrap().as_ref());
        let git_sha = resolve_runtime_git_sha();
        let history_path = self.state_dir.join("conversations.json");
        let provider_cooldowns_bg = Arc::clone(&self.voice_provider_cooldowns);
        let grok_standby_bg = self.grok_standby.clone();
        let has_native_youtube_player = self.youtube_player.lock().unwrap().is_some();

        let runtime = Arc::clone(&self.runtime);
        let mut memory_request = runtime.ctx.voice_memory.begin_request();
        let memory_input_blocked = Arc::new(AtomicBool::new(false));
        let memory_input_blocked_bg = memory_input_blocked.clone();
        let memory_capture = Arc::new(Mutex::new(VoiceCapture::new(
            memory_request.clone(),
            memory_input_blocked.clone(),
            CaptureWindow::Armed,
        )));
        let capture_bg = memory_capture.clone();
        let initial_turn_id = runtime.ctx.sessions.begin_turn();
        let session_id = format!("live-{initial_turn_id}");
        let spatial_epoch = runtime.ctx.traces.begin_spatial_turn();
        let dialogue_tx = ui_tx.clone();
        let worker_dialogue = dialogue_tx.clone();
        let dialogue = move |update| {
            let _ = worker_dialogue.send(UiCommand::Dialogue {
                session_id: initial_turn_id,
                update,
            });
        };
        dialogue(DialogueUpdate::Start);
        let presentation_id = runtime.ctx.sessions.current_presentation_id();
        let model = self.model.clone();
        let packs_dir_for_eyes = self.packs_dir.clone();
        let ui_dirty = self.ui_dirty.clone();
        let sound_boundary = Arc::clone(&self.voice_sound_boundary);
        let cancel_bg = Arc::clone(&cancel);
        let outbound_fence = Arc::new(Mutex::new(()));
        let outbound_fence_bg = Arc::clone(&outbound_fence);
        let silent_ack_fence = SilentAckCloseFence::new(Arc::clone(&outbound_fence));
        let silent_ack_fence_bg = silent_ack_fence.clone();
        let in_flight_tool_active = Arc::new(AtomicBool::new(false));
        let in_flight_tool_active_bg = Arc::clone(&in_flight_tool_active);
        let ws_connected = Arc::new(AtomicBool::new(false));
        let ws_connected_bg = Arc::clone(&ws_connected);
        let preserve_resume_bg = Arc::clone(&preserve_resume);
        let speech_seen_before_idle_bg = Arc::clone(&speech_seen_before_idle);
        let stream_bg = Arc::clone(&voice_stream);
        let dropped_bg = Arc::clone(&dropped_pcm_frames);
        let user_pcm_admitted_bg = Arc::clone(&user_pcm_admitted);

        let activity = VoiceActivity {
            speaking: Arc::clone(&self.voice_speaking),
            turns: Arc::clone(&self.live_turns),
        };
        {
            let mut turns = activity.turns.lock().unwrap();
            *turns += 1;
            activity.speaking.store(true, Ordering::Release);
        }
        let _voice_done_guard =
            self.register_active_voice_task(Arc::clone(&cancel), Arc::clone(&cancel_wake));
        self.tokio_rt.spawn(async move {
            let _voice_done_guard = _voice_done_guard;
            struct StartedToolCall {
                provider_turn: u64,
                canonical_tool: String,
                canonical_args: Value,
            }
            struct CompletedToolCall {
                provider_turn: u64,
                call_id: String,
                wire_name: String,
                canonical_args: Value,
                previous_home: Option<PreviousHomeSnapshot>,
                started_ms: u64,
                arguments: Value,
                reply_lang: Option<String>,
                res: ToolInvocationResult,
                memory_request: Arc<VoiceMemoryRequest>,
            }
            enum LoopAction {
                Voice(Result<Option<VoiceEvent>, String>),
                LocalDisplayComplete,
                ToolStarted(StartedToolCall),
                ToolDone(CompletedToolCall),
                PrefetchPoll,
                AudioDrained,
                PlaybackComplete,
                OpeningGuardTimeout,
                UnrecognizedReply,
                PostEosTimeout,
                SilentAckCloseTimeout,
                PendingSoundReleaseTimeout,
                ScreenSyncReady,
                UplinkFailed(String),
                UplinkClosed,
                Job(Result<JobEvent, tokio::sync::broadcast::error::RecvError>),
                ScreenEvent(Result<quack_agent::events::EventEnvelope, tokio::sync::broadcast::error::RecvError>),
                InboxWake,
                GoAwayRotate,
                LocalBargeIn,
                Cancelled,
            }

            let mut turn_id = initial_turn_id;
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            let publish_terminal_error = |trace: &TurnTrace| {
                if let Some(kind) = &trace.error_kind {
                    let _ = terminal_error_bg.set((kind.clone(), trace.ws_close_code));
                }
            };
            let mut turn_origin_ms_since_session: u64 = 0;
            let stamp_local_vad_eos =
                |timer: &mut ActiveTurnTimer, turn_origin_ms: u64| {
                    let raw = local_vad_eos_ms_bg.load(Ordering::Acquire);
                    if raw > 0 {
                        let abs_ms = raw - 1;
                        if abs_ms >= turn_origin_ms {
                            timer.mark_local_vad_eos_ms(abs_ms - turn_origin_ms);
                        }
                    }
                };
            let server_input_ended = Arc::new(AtomicBool::new(false));
            let note_server_input_ended = || {
                let _fence = outbound_fence_bg.lock().unwrap();
                server_input_ended.store(true, Ordering::Release);
                local_eos_armed_gen_bg.store(0, Ordering::Release);
            };
            let reset_local_vad_eos_for_next_turn = || -> u64 {
                let _fence = outbound_fence_bg.lock().unwrap();
                server_input_ended.store(false, Ordering::Release);
                local_eos_armed_gen_bg.store(0, Ordering::Release);
                local_vad_eos_ms_bg.store(0, Ordering::Release);
                local_vad_eos_explicit_bg.store(false, Ordering::Release);
                local_speech_confirmed_bg.store(false, Ordering::Release);
                local_vad_eos_fallback_bg.lock().unwrap().reset();
                barge_in_vad_bg.lock().unwrap().clear_current_only();
                session_origin.elapsed().as_millis() as u64
            };
            let has_local_speech_or_eos = |timer: &ActiveTurnTimer, turn_origin_ms: u64| -> bool {
                local_speech_confirmed_bg.load(Ordering::Acquire)
                    || timer.trace.local_vad_eos_ms.is_some()
                    || {
                        let raw = local_vad_eos_ms_bg.load(Ordering::Acquire);
                        raw > 0 && (raw - 1) >= turn_origin_ms
                    }
            };
            let mut turn_usage = quack_agent::api_usage::TurnTokenUsage::default();
            let mut step_usage = quack_agent::api_usage::TurnTokenUsage::default();
            let mut turn_dropped_pcm_base: u64 = 0;
            let mut take_turn_dropped_pcm = || -> u64 {
                let total = dropped_bg.load(Ordering::Relaxed);
                let delta = total.saturating_sub(turn_dropped_pcm_base);
                turn_dropped_pcm_base = total;
                delta
            };
            timer.trace.spatial_epoch = Some(spatial_epoch);
            timer.trace.trigger = Some("live".to_string());
            timer.trace.language_hint = wake_language_hint.clone();
            let turn_lang_key =
                effective_turn_language_key(&runtime, wake_language_hint.as_deref());
            let (system_instruction, setup_screen) =
                runtime.voice_prompt_and_screen(wake_language_hint.as_deref());
            // The transport seeds dynamic context after setupComplete on supported models.
            // Keep the SHA of the actual system instruction, including provider fallbacks.
            let (prefix, _) = quack_agent::voice::gemini_live_prompt_parts(&model, &system_instruction);
            let mut prompt_sha256 = quack_agent::security::sha256_hex(prefix.as_bytes());
            let mut voice_model_id = model.clone();
            let mut active_usage_provider = "gemini";
            let flush_turn_usage = |session: &dyn VoiceSession,
                                    usage: &mut quack_agent::api_usage::TurnTokenUsage,
                                    step: &mut quack_agent::api_usage::TurnTokenUsage,
                                    timer: &mut ActiveTurnTimer,
                                    provider_name: &str,
                                    model_id: &str,
                                    completed_turn: bool| {
                timer.trace.reasoning = session.take_reasoning_activity();
                if let Some(wait_ms) = session.take_tool_buffer_wait_ms() {
                    timer.trace.tool_buffer_wait_ms = Some(
                        timer
                            .trace
                            .tool_buffer_wait_ms
                            .map_or(wait_ms, |prev| prev.max(wait_ms)),
                    );
                }
                if let Some(reason) = session.take_sound_intro_rejection() {
                    timer.trace.sound_intro_rejected = true;
                    timer.trace.sound_intro_reject_reason = Some(reason.to_string());
                }
                if session.take_pre_play_speech_suppressed() {
                    timer.trace.pre_play_speech_suppressed = true;
                }
                let stale_drops = session.take_stale_input_transcript_dropped();
                if stale_drops > 0 {
                    timer.trace.stale_input_transcript_dropped = timer
                        .trace
                        .stale_input_transcript_dropped
                        .saturating_add(stale_drops);
                }
                usage.add(&std::mem::take(step));
                let audio_secs = session.take_turn_audio_seconds();
                let is_subscription_voice = matches!(provider_name, "openai_codex" | "xai_grok");
                if !usage.is_empty() || audio_secs > 0.0 || (completed_turn && is_subscription_voice) {
                    let taken = std::mem::take(usage);
                    let billing_mode = if is_subscription_voice {
                        quack_agent::api_usage::BillingMode::SubscriptionIncluded
                    } else {
                        quack_agent::api_usage::BillingMode::Metered
                    };
                    let cost = runtime.ctx.api_usage.record_turn_event_with_turns(
                        provider_name,
                        model_id,
                        billing_mode,
                        taken.clone(),
                        audio_secs,
                        u64::from(completed_turn),
                    );
                    if !taken.is_empty() {
                        timer.record_token_usage(&taken, cost);
                    }
                    ui_dirty.mark();
                }
            };
            let log_barge_in_vad_window = |trace_turn_id: u64, vad: &BargeInVadTelemetry| {
                log::info!(
                    event = "barge_in_vad_window",
                    turn_id = trace_turn_id,
                    armed_ms = vad.armed_ms as u64,
                    grace_blocked_ms = vad.grace_blocked_ms as u64,
                    peak_rms_dbfs = vad.peak_rms_dbfs.map(f64::from),
                    min_threshold_dbfs = vad.min_threshold_dbfs.map(f64::from),
                    max_threshold_dbfs = vad.max_threshold_dbfs.map(f64::from),
                    peak_prob = vad.peak_prob.map(f64::from),
                    max_streak_ms = vad.max_streak_ms as u64,
                    triggered = vad.triggered;
                    "Post-AEC barge-in VAD window (armed={}ms, grace_blocked={}ms, peak_rms={:?}dBFS, max_thr={:?}dBFS, peak_prob={:?}, max_streak={}ms, triggered={})",
                    vad.armed_ms,
                    vad.grace_blocked_ms,
                    vad.peak_rms_dbfs,
                    vad.max_threshold_dbfs,
                    vad.peak_prob,
                    vad.max_streak_ms,
                    vad.triggered
                );
            };
            let merge_tail = |tail: PlaybackTail| {
                if let Some(vad) = &tail.vad {
                    log_barge_in_vad_window(tail.key.turn_id, vad);
                }
                let key = tail.key;
                runtime.ctx.traces.merge_playback_tail(
                    key, tail.vad, tail.aec_active, tail.erle_db,
                );
                if let Some(pending) = tail.pending_echo {
                    // AEC can converge after a short sound drains. Take one
                    // last reading without delaying speech or mic resumption.
                    let store = Arc::downgrade(&runtime.ctx.traces);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(
                            u64::from(audio::AEC_REVERB_TAIL_MS),
                        )).await;
                        if let Some(db) = pending.measurement()
                            && let Some(store) = store.upgrade()
                        {
                            store.merge_playback_tail(key, None, true, Some(db));
                        }
                    });
                }
            };
            let flush_draining_barge_in_vad = || {
                let flushed = barge_in_vad_bg.lock().unwrap().take_draining_and_close();
                if let Some(tail) = flushed {
                    merge_tail(tail);
                }
            };
            let begin_current_turn_barge_in_window = || {
                let (epoch, flushed) = barge_in_vad_bg.lock().unwrap().begin_current_turn();
                if let Some(tail) = flushed {
                    merge_tail(tail);
                }
                let _ = core_tx.send(CoreEvent::QuackVoiceBargeInEpoch(epoch));
            };
            let stamp_live_acoustics_with_mode =
                |trace: &mut TurnTrace,
                 drain_owner: Option<quack_agent::trace::TraceTurnKey>,
                 preserve_existing_drain: bool| {
                    // Consume per-turn acoustic readings atomically so a quiet follow-up or
                    // post-barge-in turn can never inherit stale ERLE/SNR/barge-in VAD telemetry
                    // from an earlier turn.
                    let snr = f32::from_bits(
                        mic_snr_db_bits_bg.swap(f32::NAN.to_bits(), Ordering::AcqRel),
                    );
                    if snr.is_finite() {
                        trace.mic_snr_db.set_trace_f32(snr);
                    }
                    let barge_in_vad = {
                        let mut state = barge_in_vad_bg.lock().unwrap();
                        trace.voice_cues.append(&mut state.voice_cues);
                        let (active, erle) = if state.owner == Some(BargeInVadOwner::CurrentTurn) {
                            state.echo.read()
                        } else {
                            // A quiet follow-up can close during its predecessor's drain.
                            // Leave the observation window entirely with the speaker.
                            (false, None)
                        };
                        trace.aec_active = Some(active);
                        trace.aec_erle_db = erle;
                        if let Some(drain_key) = drain_owner {
                            state.take_current_and_drain(drain_key)
                        } else if preserve_existing_drain {
                            state.take_current_preserving_draining()
                        } else {
                            state.take_current_and_close()
                        }
                    };
                    if let Some(barge_in_vad) = barge_in_vad
                        && barge_in_vad.has_window_activity()
                    {
                        log_barge_in_vad_window(trace.turn_id, &barge_in_vad);
                        trace.barge_in_vad = Some(barge_in_vad);
                    }
                };
            let stamp_live_acoustics = |trace: &mut TurnTrace| {
                flush_draining_barge_in_vad();
                stamp_live_acoustics_with_mode(trace, None, false);
            };
            stamp_session_trace_metadata(
                &mut timer.trace,
                git_sha.as_deref(),
                wake_pack_sha256.as_deref(),
                &voice_model_id,
                &prompt_sha256,
                &session_id,
                wake_detection.as_ref(),
                wake_mode_owned.as_deref(),
            );
            let tools = voice_tool_definitions(&runtime);
            let voice = resolve_live_voice(&runtime);
            let cfg = VoiceSessionConfig {
                model: model.clone(),
                system_instruction,
                voice,
                tools,
                manual_vad: false,
            };

            // Strict speaker-isolation privacy fence: when personal voice recognition is enabled,
            // never resume a prior provider session or store a ResumeToken across speakers
            // (even if the memory tool was not invoked on the turn). In room-only household mode
            // (`allows_shared_history() == true`), preserve ResumeToken cleanly across immediate
            // in-language follow-ups within 45 s.
            let recognition_transport = !memory_request.allows_shared_history();
            let resume_handle = if recognition_transport {
                runtime.ctx.clear_resume_token();
                None
            } else {
                runtime
                    .ctx
                    .sessions
                    .resume_token_for_language(Some(&turn_lang_key))
            };
            let prior_resume_handle = resume_handle.clone();
            timer.trace.resumed = resume_handle.is_some();
            let vad_cfg = quack_agent::voice::VoiceVadConfig::for_spoken_languages(
                &runtime.ctx.locale().spoken_languages,
            );
            let opts = VoiceConnectOptions::default()
                .with_resume_handle(resume_handle)
                .with_vad(Some(vad_cfg));
            let mut connected_provider_kind: Option<quack_agent::VoiceProviderKind> = None;
            enum ConnectOutcome {
                Connected(Arc<dyn VoiceSession>),
                Failed(String),
                Preempted,
            }
            let connection: ConnectOutcome = if let Some(session) = injected {
                ConnectOutcome::Connected(session)
            } else {
                let mut last_err = "no live voice provider candidates available".to_string();
                let mut connected_session: Option<Arc<dyn VoiceSession>> = None;
                let mut preempted = false;
                let total_candidates = voice_candidates.len();
                let make_flock_broadcast = || -> Arc<dyn Fn() + Send + Sync> {
                    let state_dir_cb = state_dir_bg.clone();
                    let rt_cb = Arc::clone(&runtime);
                    let handle_cb = tokio::runtime::Handle::current();
                    Arc::new(move || {
                        let state_dir_task = state_dir_cb.clone();
                        let rt_task = Arc::clone(&rt_cb);
                        handle_cb.spawn(async move {
                            quack_agent::push_local_ai_auth_to_flock(
                                &state_dir_task,
                                &rt_task.ctx.family_link,
                                &rt_task.ctx.settings,
                            )
                            .await;
                        });
                    })
                };
                for (idx, provider_kind) in voice_candidates.iter().copied().enumerate() {
                    let has_more = idx + 1 < total_candidates;
                    let next_provider = voice_candidates
                        .get(idx + 1)
                        .map(|k| k.as_str())
                        .unwrap_or("none");
                    match provider_kind {
                        quack_agent::VoiceProviderKind::LocalRealtime => {
                            let rt_ai =
                                Self::effective_runtime_ai_config_from(&state_dir_bg, &voice_cfg_bg);
                            let base_url = rt_ai.effective_realtime_base_url();
                            let (allow_lan_http, allow_loopback, allow_tailscale) =
                                rt_ai.effective_realtime_lan_policy();
                            let local_model = if rt_ai.local_realtime.model.trim().is_empty() {
                                quack_agent::DEFAULT_LOCAL_REALTIME_MODEL.to_string()
                            } else {
                                rt_ai.local_realtime.model.trim().to_string()
                            };
                            let local_voice =
                                quack_agent::resolve_local_voice(&rt_ai.local_realtime.voice);
                            let local_api_key = Self::resolve_local_voice_api_key(
                                &state_dir_bg,
                                &rt_ai.local_server.base_url,
                                rt_ai.local_realtime.use_shared_server,
                                &[base_url.as_str()],
                                &voice_cfg_bg.local_realtime.api_key_env,
                            );
                            voice_model_id = local_model.clone();
                            prompt_sha256 = quack_agent::security::sha256_hex(
                                cfg.system_instruction.as_bytes(),
                            );
                            active_usage_provider = "local_realtime";
                            timer.trace.resumed = false;
                            timer
                                .trace
                                .voice_model_id
                                .set_trace_str(voice_model_id.clone());
                            timer
                                .trace
                                .prompt_sha256
                                .set_trace_str(prompt_sha256.clone());
                            let local_cfg = VoiceSessionConfig {
                                model: local_model,
                                system_instruction: cfg.system_instruction.clone(),
                                voice: local_voice,
                                tools: cfg.tools.clone(),
                                manual_vad: false,
                            };
                            let local_opts = quack_agent::LocalRealtimeConnectOptions {
                                base_url,
                                api_key: local_api_key,
                                allow_lan_http,
                                allow_loopback,
                                allow_tailscale,
                                silence_duration_ms: rt_ai.local_realtime.silence_duration_ms,
                                uplink_batch_ms: rt_ai.local_realtime.uplink_batch_ms,
                                ..Default::default()
                            };
                            let res = tokio::select! {
                                r = quack_agent::OpenAiRealtimeVoiceSession::connect(
                                    local_cfg,
                                    local_opts,
                                ) => r,
                                _ = wake_bg.notified() => {
                                    preempted = true;
                                    break;
                                }
                            };
                            match res {
                                Ok(sess) => {
                                    if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                        cds.remove(&provider_kind);
                                    }
                                    connected_provider_kind = Some(provider_kind);
                                    runtime.ctx.record_voice_provider_connected(
                                        "local_realtime",
                                        &voice_model_id,
                                    );
                                    log::info!(
                                        event = "voice_provider_connected",
                                        provider = "local_realtime",
                                        model = voice_model_id.as_str();
                                        "live voice connected via Local Realtime WebSocket"
                                    );
                                    connected_session = Some(Arc::new(sess));
                                    break;
                                }
                                Err(err) => {
                                    let eligible = local_realtime_error_allows_fallback(
                                        &err,
                                        voice_provider_pref,
                                        has_more,
                                    );
                                    let reason_tag = err.kind_tag();
                                    last_err = err.to_string();
                                    if eligible {
                                        let cooldown = LOCAL_REALTIME_UNREACHABLE_COOLDOWN;
                                        if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                            cds.insert(provider_kind, Instant::now() + cooldown);
                                        }
                                        runtime.ctx.record_voice_provider_cooldown(
                                            "local_realtime",
                                            cooldown.as_secs(),
                                        );
                                        log::warn!(
                                            event = "voice_provider_fallback",
                                            from = "local_realtime",
                                            to = next_provider,
                                            reason = reason_tag,
                                            cooldown_secs = cooldown.as_secs();
                                            "Local Realtime unavailable ({reason_tag}); falling back to {next_provider} (cooldown {}s)",
                                            cooldown.as_secs()
                                        );
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                        quack_agent::VoiceProviderKind::LocalModular => {
                            let rt_ai =
                                Self::effective_runtime_ai_config_from(&state_dir_bg, &voice_cfg_bg);
                            let (asr_url, llm_url, tts_url) = rt_ai.effective_modular_urls();
                            let (allow_lan_http, allow_loopback, allow_tailscale) =
                                rt_ai.effective_modular_lan_policy();
                            let llm_model = if rt_ai.local_modular.llm_model.trim().is_empty() {
                                quack_agent::DEFAULT_LOCAL_BRAIN_MODEL.to_string()
                            } else {
                                rt_ai.local_modular.llm_model.trim().to_string()
                            };
                            let local_api_key = Self::resolve_local_voice_api_key(
                                &state_dir_bg,
                                &rt_ai.local_server.base_url,
                                rt_ai.local_modular.use_shared_server,
                                &[asr_url.as_str(), llm_url.as_str(), tts_url.as_str()],
                                &voice_cfg_bg.local_modular.api_key_env,
                            );
                            voice_model_id = llm_model.clone();
                            prompt_sha256 = quack_agent::security::sha256_hex(
                                cfg.system_instruction.as_bytes(),
                            );
                            active_usage_provider = "local_modular";
                            timer.trace.resumed = false;
                            timer
                                .trace
                                .voice_model_id
                                .set_trace_str(voice_model_id.clone());
                            timer
                                .trace
                                .prompt_sha256
                                .set_trace_str(prompt_sha256.clone());
                            let mod_cfg = VoiceSessionConfig {
                                model: llm_model.clone(),
                                system_instruction: cfg.system_instruction.clone(),
                                voice: quack_agent::resolve_local_voice(
                                    &rt_ai.local_modular.tts_voice,
                                ),
                                tools: cfg.tools.clone(),
                                manual_vad: false,
                            };
                            let mod_opts = quack_agent::ModularVoiceConnectOptions {
                                asr_base_url: asr_url,
                                asr_model: rt_ai.local_modular.asr_model.clone(),
                                llm_base_url: llm_url,
                                llm_model,
                                tts_base_url: tts_url,
                                tts_model: rt_ai.local_modular.tts_model.clone(),
                                tts_voice: rt_ai.local_modular.tts_voice.clone(),
                                tts_style_mode: rt_ai.local_modular.tts_style_mode.clone(),
                                api_key: local_api_key,
                                allow_lan_http,
                                allow_loopback,
                                allow_tailscale,
                                silence_duration_ms: rt_ai.local_modular.silence_duration_ms,
                                ..Default::default()
                            };
                            let res = tokio::select! {
                                r = quack_agent::ModularVoiceSession::connect(
                                    mod_cfg,
                                    mod_opts,
                                ) => r,
                                _ = wake_bg.notified() => {
                                    preempted = true;
                                    break;
                                }
                            };
                            match res {
                                Ok(sess) => {
                                    if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                        cds.remove(&provider_kind);
                                    }
                                    connected_provider_kind = Some(provider_kind);
                                    runtime.ctx.record_voice_provider_connected(
                                        "local_modular",
                                        &voice_model_id,
                                    );
                                    log::info!(
                                        event = "voice_provider_connected",
                                        provider = "local_modular",
                                        model = voice_model_id.as_str();
                                        "live voice connected via Local Modular Pipeline"
                                    );
                                    sess.attach_prefetcher(Arc::clone(&runtime.ctx.voice_prefetch));
                                    connected_session = Some(Arc::new(sess));
                                    break;
                                }
                                Err(err) => {
                                    let eligible = err.is_fallback_eligible();
                                    let reason_tag = err.kind_tag();
                                    last_err = err.to_string();
                                    if has_more && eligible {
                                        let cooldown = Duration::from_secs(60);
                                        if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                            cds.insert(provider_kind, Instant::now() + cooldown);
                                        }
                                        runtime.ctx.record_voice_provider_cooldown(
                                            "local_modular",
                                            cooldown.as_secs(),
                                        );
                                        log::warn!(
                                            event = "voice_provider_fallback",
                                            from = "local_modular",
                                            to = next_provider,
                                            reason = reason_tag,
                                            cooldown_secs = cooldown.as_secs();
                                            "Local Modular unavailable ({reason_tag}); falling back to {next_provider} (cooldown {}s)",
                                            cooldown.as_secs()
                                        );
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                        quack_agent::VoiceProviderKind::OpenAiCodex => {
                            let codex_model = quack_agent::voice_openai_codex::requested_live_model(
                                &voice_cfg_bg.codex_model,
                            ).to_string();
                            let settings_snap = runtime.ctx.settings.get();
                            let codex_voice = resolve_provider_voice_selection(
                                settings_snap.codex_voice_explicit,
                                &settings_snap.codex_voice,
                                &voice_cfg_bg.codex_voice,
                                quack_agent::resolve_chatgpt_live_voice,
                            );
                            let codex_instructions = quack_agent::prompt::with_voice_grammar(
                                quack_agent::build_delegation_voice_instructions(&cfg.system_instruction),
                                &codex_voice,
                            );
                            let codex_prompt_sha256 =
                                quack_agent::security::sha256_hex(codex_instructions.as_bytes());
                            // Stamp attempted provider model & actual serialized instruction digest
                            // BEFORE connecting so even failed connections record accurate metadata.
                            voice_model_id = codex_model.clone();
                            prompt_sha256 = codex_prompt_sha256;
                            active_usage_provider = "openai_codex";
                            timer.trace.resumed = false;
                            timer
                                .trace
                                .voice_model_id
                                .set_trace_str(voice_model_id.clone());
                            timer
                                .trace
                                .prompt_sha256
                                .set_trace_str(prompt_sha256.clone());
                            let codex_cfg = VoiceSessionConfig {
                                model: codex_model.clone(),
                                system_instruction: cfg.system_instruction.clone(),
                                voice: codex_voice,
                                tools: cfg.tools.clone(),
                                manual_vad: false,
                            };
                            let mut codex_opts = quack_agent::CodexVoiceConnectOptions::default();
                            if !voice_cfg_bg.codex_brain_model.trim().is_empty() {
                                codex_opts.brain_model =
                                    voice_cfg_bg.codex_brain_model.trim().to_string();
                            }
                            if !voice_cfg_bg.codex_base_url.trim().is_empty() {
                                codex_opts.base_url =
                                    voice_cfg_bg.codex_base_url.trim().to_string();
                            }
                            codex_opts.broker_from_owner =
                                Some(runtime.ctx.family_link.build_codex_flock_refresh_hook());
                            codex_opts.on_rotated_broadcast = Some(make_flock_broadcast());
                            let res = tokio::select! {
                                r = quack_agent::OpenAiCodexLiveSession::connect_from_state_dir(
                                    &state_dir_bg,
                                    codex_cfg,
                                    codex_opts,
                                ) => r,
                                _ = wake_bg.notified() => {
                                    preempted = true;
                                    break;
                                }
                            };
                            match res {
                                Ok(sess) => {
                                    if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                        cds.remove(&provider_kind);
                                    }
                                    connected_provider_kind = Some(provider_kind);
                                    runtime.ctx.record_voice_provider_connected(
                                        "openai_codex",
                                        &voice_model_id,
                                    );
                                    log::info!(
                                        event = "voice_provider_connected",
                                        provider = "openai_codex",
                                        model = voice_model_id.as_str();
                                        "live voice connected via Sign in with ChatGPT"
                                    );
                                    sess.attach_prefetcher(Arc::clone(&runtime.ctx.voice_prefetch));
                                    connected_session = Some(Arc::new(sess));
                                    break;
                                }
                                Err(err) => {
                                    let eligible = err.is_fallback_eligible();
                                    let reason_tag = err.kind_tag();
                                    last_err = err.to_string();
                                    if has_more && eligible {
                                        let cooldown = Self::voice_provider_cooldown_duration(
                                            reason_tag,
                                            &last_err,
                                        );
                                        if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                            cds.insert(provider_kind, Instant::now() + cooldown);
                                        }
                                        runtime.ctx.record_voice_provider_cooldown(
                                            "openai_codex",
                                            cooldown.as_secs(),
                                        );
                                        log::warn!(
                                            event = "voice_provider_fallback",
                                            from = "openai_codex",
                                            to = next_provider,
                                            reason = reason_tag,
                                            cooldown_secs = cooldown.as_secs();
                                            "ChatGPT Live unavailable ({reason_tag}); falling back to {next_provider} (cooldown {}s)",
                                            cooldown.as_secs()
                                        );
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                        quack_agent::VoiceProviderKind::XaiGrok => {
                            let xai_model = if voice_cfg_bg.xai_model.trim().is_empty() {
                                quack_agent::DEFAULT_XAI_LIVE_MODEL.to_string()
                            } else {
                                voice_cfg_bg.xai_model.trim().to_string()
                            };
                            let settings_snap = runtime.ctx.settings.get();
                            let xai_voice = resolve_provider_voice_selection(
                                settings_snap.xai_voice_explicit,
                                &settings_snap.xai_voice,
                                &voice_cfg_bg.xai_voice,
                                quack_agent::resolve_xai_live_voice,
                            );
                            let xai_instructions = quack_agent::prompt::with_voice_grammar(
                                quack_agent::build_grok_voice_instructions(&cfg.system_instruction),
                                &xai_voice,
                            );
                            let xai_prompt_sha256 =
                                quack_agent::security::sha256_hex(xai_instructions.as_bytes());
                            voice_model_id = xai_model.clone();
                            prompt_sha256 = xai_prompt_sha256;
                            active_usage_provider = "xai_grok";
                            timer.trace.resumed = false;
                            timer
                                .trace
                                .voice_model_id
                                .set_trace_str(voice_model_id.clone());
                            timer
                                .trace
                                .prompt_sha256
                                .set_trace_str(prompt_sha256.clone());
                            let xai_cfg = VoiceSessionConfig {
                                model: xai_model.clone(),
                                system_instruction: cfg.system_instruction.clone(),
                                voice: xai_voice,
                                tools: cfg.tools.clone(),
                                manual_vad: false,
                            };
                            let mut xai_opts = quack_agent::XaiVoiceConnectOptions::default();
                            if !voice_cfg_bg.xai_api_base_url.trim().is_empty() {
                                xai_opts.api_base_url =
                                    voice_cfg_bg.xai_api_base_url.trim().to_string();
                            }
                            xai_opts.broker_from_owner =
                                Some(runtime.ctx.family_link.build_xai_flock_refresh_hook());
                            xai_opts.on_rotated_broadcast = Some(make_flock_broadcast());
                            xai_opts.standby = Some(grok_standby_bg.clone());
                            let res = tokio::select! {
                                r = quack_agent::GrokRealtimeVoiceSession::connect_from_state_dir(
                                    &state_dir_bg,
                                    xai_cfg,
                                    xai_opts,
                                ) => r,
                                _ = wake_bg.notified() => {
                                    preempted = true;
                                    break;
                                }
                            };
                            match res {
                                Ok(sess) => {
                                    if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                        cds.remove(&provider_kind);
                                    }
                                    connected_provider_kind = Some(provider_kind);
                                    runtime.ctx.record_voice_provider_connected(
                                        "xai_grok",
                                        &voice_model_id,
                                    );
                                    log::info!(
                                        event = "voice_provider_connected",
                                        provider = "xai_grok",
                                        model = voice_model_id.as_str();
                                        "live voice connected via Sign in with xAI"
                                    );
                                    connected_session = Some(Arc::new(sess));
                                    break;
                                }
                                Err(err) => {
                                    let eligible = err.is_fallback_eligible();
                                    let reason_tag = err.kind_tag();
                                    last_err = err.to_string();
                                    if has_more && eligible {
                                        let cooldown = Self::voice_provider_cooldown_duration(
                                            reason_tag,
                                            &last_err,
                                        );
                                        if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                            cds.insert(provider_kind, Instant::now() + cooldown);
                                        }
                                        runtime.ctx.record_voice_provider_cooldown(
                                            "xai_grok",
                                            cooldown.as_secs(),
                                        );
                                        log::warn!(
                                            event = "voice_provider_fallback",
                                            from = "xai_grok",
                                            to = next_provider,
                                            reason = reason_tag,
                                            cooldown_secs = cooldown.as_secs();
                                            "Grok Voice unavailable ({reason_tag}); falling back to {next_provider} (cooldown {}s)",
                                            cooldown.as_secs()
                                        );
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                        quack_agent::VoiceProviderKind::Gemini => {
                            let Some(ref api_key) = gemini_api_key else {
                                last_err = "missing Gemini API key".into();
                                continue;
                            };
                            let gemini_cfg = cfg.clone().with_voice_grammar();
                            let (gemini_prefix, _) = quack_agent::voice::gemini_live_prompt_parts(
                                &model,
                                &gemini_cfg.system_instruction,
                            );
                            voice_model_id = model.clone();
                            prompt_sha256 =
                                quack_agent::security::sha256_hex(gemini_prefix.as_bytes());
                            active_usage_provider = "gemini";
                            timer.trace.resumed = prior_resume_handle.is_some();
                            timer
                                .trace
                                .voice_model_id
                                .set_trace_str(voice_model_id.clone());
                            timer
                                .trace
                                .prompt_sha256
                                .set_trace_str(prompt_sha256.clone());
                            let res = tokio::select! {
                                result = connect_voice_session(api_key, gemini_cfg, opts.clone()) => result,
                                _ = wake_bg.notified() => {
                                    preempted = true;
                                    break;
                                }
                            };
                            match res {
                                Ok(conn) => {
                                    if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                        cds.remove(&provider_kind);
                                    }
                                    connected_provider_kind = Some(provider_kind);
                                    if timer.trace.resumed && !conn.resumed {
                                        timer.trace.resumed = false;
                                        timer.trace.resume_fallback_reason = conn
                                            .resume_fallback_reason
                                            .as_deref()
                                            .map(redact_voice_error_for_log)
                                            .or_else(|| Some("fresh_session_fallback".to_string()));
                                    }
                                    prompt_sha256 = conn.system_instruction_sha256;
                                    timer
                                        .trace
                                        .prompt_sha256
                                        .set_trace_str(prompt_sha256.clone());
                                    active_usage_provider = "gemini";
                                    runtime.ctx.record_voice_provider_connected(
                                        "gemini",
                                        &voice_model_id,
                                    );
                                    connected_session = Some(conn.session);
                                    break;
                                }
                                Err(err) => {
                                    let eligible = quack_agent::is_gemini_fallback_error(&err);
                                    let billing_depleted =
                                        quack_agent::voice::is_billing_depleted_error(&err);
                                    last_err = err;
                                    if billing_depleted {
                                        let cooldown = Self::voice_provider_cooldown_duration(
                                            "gemini_quota_or_auth",
                                            &last_err,
                                        );
                                        runtime.ctx.record_voice_provider_billing_cooldown(
                                            "gemini",
                                            "billing_depleted",
                                            cooldown.as_secs(),
                                        );
                                    }
                                    if has_more && eligible {
                                        let reason_tag = if quack_agent::voice::is_billing_or_quota_error(&last_err) {
                                            "gemini_quota_or_auth"
                                        } else {
                                            "gemini_transport_error"
                                        };
                                        let cooldown = Self::voice_provider_cooldown_duration(
                                            reason_tag,
                                            &last_err,
                                        );
                                        if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                                            cds.insert(provider_kind, Instant::now() + cooldown);
                                        }
                                        if !billing_depleted {
                                            runtime.ctx.record_voice_provider_cooldown(
                                                "gemini",
                                                cooldown.as_secs(),
                                            );
                                        }
                                        log::warn!(
                                            event = "voice_provider_fallback",
                                            from = "gemini",
                                            to = next_provider,
                                            reason = reason_tag,
                                            cooldown_secs = cooldown.as_secs();
                                            "Gemini Live unavailable ({reason_tag}); falling back to {next_provider} (cooldown {}s)",
                                            cooldown.as_secs()
                                        );
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                if preempted {
                    ConnectOutcome::Preempted
                } else {
                    match connected_session {
                        Some(s) => ConnectOutcome::Connected(s),
                        None => ConnectOutcome::Failed(last_err),
                    }
                }
            };
            let session = match connection {
                ConnectOutcome::Connected(session) => session,
                ConnectOutcome::Preempted => {
                    let mut capture = capture_bg.lock().unwrap();
                    if capture.request.used_memory() {
                        dialogue(DialogueUpdate::ForgetThread);
                    }
                    capture.cancel();
                    timer.trace.error_kind = Some("connect_preempted".to_string());
                    stamp_live_acoustics(&mut timer.trace);
                    runtime.ctx.traces.push(timer.finish("cancelled"));
                    drop(activity);
                    return;
                }
                ConnectOutcome::Failed(err) => {
                    let mut capture = capture_bg.lock().unwrap();
                    if capture.request.used_memory() {
                        dialogue(DialogueUpdate::ForgetThread);
                    }
                    capture.cancel();
                    record_voice_error(&mut timer.trace, "quack_voice_connect_error", &err);
                    publish_terminal_error(&timer.trace);
                    stamp_live_acoustics(&mut timer.trace);
                    runtime.ctx.traces.push(timer.finish("connection_error"));
                    drop(activity);
                    if !cancel_bg.load(Ordering::Acquire) {
                        let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                            turn_id: initial_turn_id,
                            ok: false,
                        });
                    }
                    return;
                }
            };
            timer.mark_ws_ready();
            ws_connected_bg.store(true, Ordering::Release);
            runtime.ctx.sessions.mark_connected();

            // Subscribe and push initial resumed silent context + Screen Eyes BEFORE spawning
            // audio uplink so the provider receives current screen state ahead of user speech.
            let mut job_rx = runtime.ctx.jobs.subscribe();
            let mut event_rx = runtime.ctx.events.subscribe();
            let mut last_pushed_context = if timer.trace.resumed { String::new() } else { setup_screen };
            let sync_context = async |turn: u64, last: &mut String| {
                let generation = runtime.ctx.screen_generation();
                let delta = runtime.live_screen_context_delta();
                if delta == *last { return; }
                let authorize = |enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                    // INVARIANT: sink -> UI observation -> settings -> outbound fence -> sessions.
                    runtime.ctx.with_screen_generation(generation, || {
                        runtime.ctx.settings.with_awake_lock(|| {
                            let _fence = outbound_fence_bg.lock().unwrap();
                            if cancel_bg.load(Ordering::Acquire) || local_barge_in_bg.load(Ordering::Acquire) {
                                return Ok(false);
                            }
                            runtime.ctx.sessions.with_current_turn_lock(turn, || {
                                enqueue()?;
                                Ok(true)
                            }).unwrap_or(Ok(false))
                        }).unwrap_or(Ok(false))
                    }).unwrap_or(Ok(false))
                };
                match session.send_silent_context_guarded(&delta, &authorize).await {
                    Ok(true) => {
                        log::debug!(event = "quack_screen_context_sent", turn_id = turn,
                            chars = delta.chars().count(); "Sent visible screen context");
                        *last = delta;
                    }
                    Ok(false) => {}
                    Err(_) => log::debug!(event = "quack_screen_context_error", turn_id = turn;
                        "Could not deliver visible screen context"),
                }
            };
            sync_context(turn_id, &mut last_pushed_context).await;
            let mut last_pushed_visual_key: Option<(String, usize, String)> = None;
            let mut pending_screen_sync = false;
            maybe_push_non_personal_screen_eye(
                &runtime,
                &packs_dir_for_eyes,
                session.as_ref(),
                &mut last_pushed_visual_key,
            )
            .await;

            // Gate audio uplink on `setupComplete` (`SessionReady` or first non-error server
            // event for mocks), then coalesce queued one-shot connect backlog into bursts up to
            // `LIVE_VOICE_MAX_BURST_BYTES` (500 ms), while pacing post-`local_barge_in` pre-roll
            // replays in `BARGE_IN_PREROLL_BURST_BYTES` (60 ms) chunks at ~3x realtime.
            let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<()>();
            let uplink_session = Arc::clone(&session);
            let uplink_cancel = Arc::clone(&cancel_bg);
            let uplink_memory_blocked = memory_input_blocked_bg.clone();
            let uplink_cancel_wake = Arc::clone(&wake_bg);
            let uplink_barge_in_pace = Arc::clone(&barge_in_pace_bg);
            let uplink_user_pcm_admitted = Arc::clone(&user_pcm_admitted_bg);
            let uplink_local_eos_gen = Arc::clone(&local_eos_armed_gen_bg);
            let uplink_server_ended = Arc::clone(&server_input_ended);
            let uplink_outbound_fence = Arc::clone(&outbound_fence_bg);
            let uplink_capture = Arc::clone(&capture_bg);
            let (uplink_err_tx, uplink_err_rx) = tokio::sync::oneshot::channel::<String>();
            let mut uplink_err_rx_opt = Some(uplink_err_rx);
            let uplink_task = tokio::spawn(async move {
                let mut uplink_err_tx = Some(uplink_err_tx);
                // A one-shot retains readiness even when setup wins the first poll.
                tokio::select! {
                    ready = setup_rx => if ready.is_err() { return; },
                    _ = uplink_cancel_wake.notified() => return,
                }
                let mut pending = None;
                let mut initial_backlog_remaining = pcm_rx.len();
                let mut had_initial_backlog = initial_backlog_remaining > 0;
                let mut cold_eos_ready_at: Option<tokio::time::Instant> = None;
                let mut deferred_eos: Option<(u64, Option<tokio::time::Instant>)> = None;
                loop {
                    drain_budget.draining(pcm_rx.len());
                    if let Some((marker, _)) = deferred_eos
                        && (uplink_local_eos_gen.load(Ordering::Acquire) != marker
                            || uplink_server_ended.load(Ordering::Acquire))
                    {
                        deferred_eos = None;
                    }
                    let packet = match pending.take() {
                        Some(marker) => marker,
                        None => {
                            if let Some((marker, Some(deadline))) = deferred_eos {
                                tokio::select! {
                                    biased;
                                    _ = uplink_cancel_wake.notified() => break,
                                    _ = tokio::time::sleep_until(deadline) => {
                                        deferred_eos = None;
                                        VoiceUplink::EndOfSpeech(marker)
                                    }
                                    pkt = pcm_rx.recv() => match pkt {
                                        Some(packet) => {
                                            initial_backlog_remaining =
                                                initial_backlog_remaining.saturating_sub(1);
                                            packet
                                        }
                                        None => break,
                                    },
                                }
                            } else {
                                tokio::select! {
                                    biased;
                                    _ = uplink_cancel_wake.notified() => break,
                                    pkt = pcm_rx.recv() => match pkt {
                                        Some(packet) => {
                                            initial_backlog_remaining =
                                                initial_backlog_remaining.saturating_sub(1);
                                            packet
                                        }
                                        None => break,
                                    },
                                }
                            }
                        }
                    };
                    if uplink_cancel.load(Ordering::Acquire)
                        || uplink_memory_blocked.load(Ordering::Acquire)
                    {
                        break;
                    }
                    let (result, pace_after) = match packet {
                        VoiceUplink::AwaitInterruptBarrier(rx) => {
                            tokio::select! {
                                biased;
                                _ = uplink_cancel_wake.notified() => break,
                                res = rx => match res {
                                    Ok(()) => continue,
                                    Err(_) => break,
                                },
                            }
                        }
                        VoiceUplink::EndOfSpeech(marker) => {
                            if had_initial_backlog
                                && initial_backlog_remaining == 0
                                && cold_eos_ready_at.is_none()
                            {
                                // The initial backlog ended with this EOS (even if already
                                // revoked/stale): flush any sub-batch PCM tail and anchor the
                                // cold-connect grace window now so Turn 2's first PCM cannot
                                // start a fresh grace window later.
                                let flush_res = uplink_session.flush_pcm_uplink().await;
                                if uplink_cancel.load(Ordering::Acquire)
                                    || uplink_memory_blocked.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                let ready_at = tokio::time::Instant::now()
                                    + COLD_CONNECT_LOCAL_EOS_MIN_WAIT;
                                cold_eos_ready_at = Some(ready_at);
                                if let Some((_, ref mut deadline)) = deferred_eos {
                                    *deadline = Some(deadline.map_or(ready_at, |d| d.max(ready_at)));
                                }
                                if let Err(err) = flush_res {
                                    if !uplink_cancel.load(Ordering::Acquire)
                                        && let Some(tx) = uplink_err_tx.take()
                                    {
                                        let _ = tx.send(err);
                                    }
                                    break;
                                }
                            }
                            if uplink_local_eos_gen.load(Ordering::Acquire) != marker
                                || uplink_server_ended.load(Ordering::Acquire)
                            {
                                continue;
                            }
                            if had_initial_backlog {
                                if initial_backlog_remaining > 0 {
                                    deferred_eos = Some((marker, None));
                                    continue;
                                }
                                let now = tokio::time::Instant::now();
                                let ready_at = *cold_eos_ready_at
                                    .get_or_insert_with(|| now + COLD_CONNECT_LOCAL_EOS_MIN_WAIT);
                                if now < ready_at {
                                    deferred_eos = Some((marker, Some(ready_at)));
                                    log::debug!(
                                        event = "quack_live_local_eos_deferred",
                                        defer_ms = ready_at.saturating_duration_since(now).as_millis() as u64;
                                        "Deferred cold-connect local voice endpoint until post-drain grace elapses"
                                    );
                                    continue;
                                }
                                had_initial_backlog = false;
                                cold_eos_ready_at = None;
                            }
                            let outbound_fence = uplink_outbound_fence.clone();
                            let capture = uplink_capture.clone();
                            let cancel = uplink_cancel.clone();
                            let memory_blocked = uplink_memory_blocked.clone();
                            let local_eos_gen = uplink_local_eos_gen.clone();
                            let server_ended = uplink_server_ended.clone();
                            let result = uplink_session
                                .commit_audio_guarded(Arc::new(move |enqueue| {
                                    // The underlying socket takes this permit after backpressure.
                                    let _fence = outbound_fence.lock().unwrap();
                                    let _capture = capture.lock().unwrap();
                                    if cancel.load(Ordering::Acquire)
                                        || memory_blocked.load(Ordering::Acquire)
                                        || local_eos_gen.load(Ordering::Acquire) != marker
                                        || server_ended.load(Ordering::Acquire)
                                    {
                                        return Ok(false);
                                    }
                                    enqueue()?;
                                    Ok(true)
                                }))
                                .await;
                            if matches!(result, Ok(true)) {
                                log::info!(
                                    event = "quack_live_local_eos_fallback";
                                    "Sent the local voice endpoint after confirmed speech"
                                );
                            }
                            (result.map(|_| ()), false)
                        }
                        VoiceUplink::Pcm(mut chunk) => {
                            let pace_rem = uplink_barge_in_pace.load(Ordering::Acquire);
                            let burst_cap = if pace_rem > 0 {
                                BARGE_IN_PREROLL_BURST_BYTES
                            } else {
                                LIVE_VOICE_MAX_BURST_BYTES
                            };
                            while chunk.len() < burst_cap {
                                match pcm_rx.try_recv() {
                                    Ok(VoiceUplink::Pcm(next)) => {
                                        initial_backlog_remaining =
                                            initial_backlog_remaining.saturating_sub(1);
                                        chunk.extend_from_slice(&next);
                                    }
                                    Ok(
                                        marker @ (VoiceUplink::EndOfSpeech(_)
                                        | VoiceUplink::AwaitInterruptBarrier(_)),
                                    ) => {
                                        initial_backlog_remaining =
                                            initial_backlog_remaining.saturating_sub(1);
                                        pending = Some(marker);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if pace_rem > 0 {
                                let _ = uplink_barge_in_pace.compare_exchange(
                                    pace_rem,
                                    pace_rem.saturating_sub(chunk.len()),
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                );
                            }
                            if uplink_memory_blocked.load(Ordering::Acquire) {
                                break;
                            }
                            if chunk.chunks_exact(2).any(|b| b != [0, 0]) {
                                uplink_user_pcm_admitted.store(true, Ordering::Release);
                            }
                            let mut send_res = uplink_session.send_pcm16_16k(&chunk).await;
                            if send_res.is_ok()
                                && had_initial_backlog
                                && initial_backlog_remaining == 0
                                && cold_eos_ready_at.is_none()
                            {
                                // Flush any sub-batch PCM tail (e.g. a 640-byte remainder held in
                                // PcmUplinkBatcher) onto the transport before starting the
                                // post-drain grace window.
                                send_res = uplink_session.flush_pcm_uplink().await;
                                if send_res.is_ok() {
                                    let ready_at = tokio::time::Instant::now()
                                        + COLD_CONNECT_LOCAL_EOS_MIN_WAIT;
                                    cold_eos_ready_at = Some(ready_at);
                                    if let Some((_, ref mut deadline)) = deferred_eos {
                                        *deadline =
                                            Some(deadline.map_or(ready_at, |d| d.max(ready_at)));
                                    }
                                }
                            }
                            (
                                send_res,
                                pace_rem > 0 && chunk.len() >= BARGE_IN_PREROLL_BURST_BYTES,
                            )
                        }
                    };
                    if let Err(err) = result {
                        if !uplink_cancel.load(Ordering::Acquire)
                            && let Some(tx) = uplink_err_tx.take()
                        {
                            let _ = tx.send(err);
                        }
                        break;
                    }
                    if pace_after && !uplink_cancel.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            });

            let (tool_start_tx, mut tool_start_rx) =
                tokio::sync::mpsc::unbounded_channel::<StartedToolCall>();
            let (tool_res_tx, mut tool_res_rx) =
                tokio::sync::mpsc::unbounded_channel::<CompletedToolCall>();
            let mut in_flight_tools: HashMap<String, InFlightTool> = HashMap::new();
            let mut pending_tool_responses: Vec<(String, String, Value)> = Vec::new();
            let mut seen_tool_calls = VoiceToolCallIds::default();
            let mut restart_confirmation_requested = false;
            let inbox_notify = runtime.ctx.voice_inbox.notify_handle();

            let mut audio_feeder: Option<VoiceAudioFeeder> = None;
            let mut audio_drain_rx: Option<tokio::sync::oneshot::Receiver<()>> = None;
            let mut audio_drain_task: Option<tokio::task::JoinHandle<()>> = None;
            let mut go_away_received = false;
            let mut go_away_deadline: Option<tokio::time::Instant> = None;
            let mut go_away_rotated = false;
            let mut turn_complete_pending = false;
            let mut provider_turn = 0u64;
            // A server interruption can acknowledge the rotation already performed locally.
            let mut local_barge_in_generation = None;
            let mut barge_in_fence_until_input = false;
            let mut pending_interrupted_turn_complete = false;
            let mut tool_loop_guard = TurnToolLoopGuard::default();
            let mut heard = String::new();
            let mut finalized_input = false;
            let mut memory_socket_used = false;
            let mut private_reply_complete = false;
            let mut abort_playback = false;
            let mut answer = String::new();
            let mut speaking_notified = false;
            let mut thinking_notified = false;
            let mut thinking_from_provisional_eos = false;
            let mut next_input_complete = false;
            let mut pending_sound = None;
            let mut draining_sound = None;
            let mut voice_sound = None;
            let mut sound_job: Option<PendingSoundJob> = None;
            let mut succeeded_domain_tool_in_turn = false;
            let mut media_stop_succeeded_turn: Option<u64> = None;
            let mut media_stop_done_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
            let mut canvas_show_done_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
            let mut user_utterance_gen: u64 = 0;
            let mut canvas_show_gen: Option<u64> = None;
            let mut pending_not_addressed_calls: Vec<PendingNotAddressedCall> = Vec::new();
            let mut pending_not_addressed_audio: Vec<Vec<u8>> = Vec::new();
            let mut pending_not_addressed_captions: Vec<String> = Vec::new();
            let mut defer_end_until_reply = false;
            let mut tool_completed_in_turn = false;
            let mut silent_tool_turn_complete_skipped = false;
            let mut suppress_post_tool_sound_audio = false;
            let mut suppress_post_tool_action_audio = false;
            let mut suppress_post_tool_chime_audio = false;
            let mut suppress_post_tool_noise_output = false;
            let mut post_tool_output_suppressed = false;
            let mut saw_post_tool_caption = false;
            let mut turn_had_clean_action_launch = false;
            let mut turn_had_non_launch_tool = false;
            let mut turn_had_non_sound_tool = false;
            let mut turn_tool_outcomes: Vec<crate::duplex::ToolTurnOutcome> = Vec::new();
            let mut pending_turn_closure: Option<crate::duplex::TurnClosurePolicy> = None;
            let mut closed_for_terminal_action = false;
            let mut closed_for_silent_ack = false;
            let mut local_barge_in_suppress_output = false;
            let mut not_addressed_closed = false;
            let mut idle_timeout_closed = false;
            let mut empty_post_eos_closed = false;
            let mut outcome_ok = true;
            let mut post_connect_billing_depleted = false;
            let session_resumed_from_token = timer.trace.resumed;
            was_resumed_bg.store(session_resumed_from_token, Ordering::Release);
            let mut provider_responded_in_turn = false;
            let mut saw_user_input_transcript = false;
            let mut saw_live_snapshot_words = false;
            let mut spurious_pre_output_interrupt = false;
            let mut resume_temporarily_unavailable = false;
            let mut pcm24k_zero_dropout_triggered = false;
            let mut last_assistant_output = String::new();
            let mut previous_reply_audible = false;
            let mut last_assistant_playback_ended_at: Option<Instant> = None;
            let mut turn_self_echo_ratio: f32 = 0.0;
            let mut self_echo_suppressed_in_turn = false;
            let mut completed_confirmed_turns_in_session: u32 = 0;
            let mut turn_wake_confirmed = false;
            let mut turn_used_chime_ack = false;
            let mut turn_started_silent_media_playback = false;
            // The provider turn the model ruled out as side talk, and when it did.
            let mut side_talk: Option<(u64, Instant)> = None;
            let mut side_talk_dismissals: u32 = 0;
            let mut wake_tail_dismissals: u32 = 0;
            let mut wake_tail_ignored_turn: Option<u64> = None;
            let mut deferred_voice_event: Option<VoiceEvent> = None;
            let mut side_talk_superseded_by_speech = false;
            let mut ignore_next_stale_side_talk_turn_complete = false;
            let mut stale_side_talk_tail_fence = false;
            let mut reply_language = TurnReplyLanguage::default();
            let mut last_session_reply_lang: Option<String> = None;
            let mut opening_guard = OpeningResponseAudioGuard::default();
            let mut consecutive_zero_pcm_bytes = 0usize;
            let mut silent_ack_close_deadline: Option<tokio::time::Instant> = None;
            let mut post_eos_response_deadline: Option<tokio::time::Instant> = None;
            let mut post_eos_deadline_cap: Option<tokio::time::Instant> = None;
            let finish_dialogue = |heard: String,
                                   answer: String,
                                   playback_pending,
                                   save_shared_history: bool,
                                   spoken_languages| {
                let exchange_id = save_shared_history.then(crate::history::next_exchange_id);
                let cleanup = (save_shared_history
                    && crate::history::is_history_keep_enabled(&history_path))
                    .then(|| (heard.clone(), answer.clone()));
                dialogue(DialogueUpdate::Complete {
                    heard,
                    answer,
                    playback_pending,
                    save_shared_history,
                    exchange_id,
                });
                if let Some((heard, answer)) = cleanup {
                    crate::history::spawn_system2_cleanup(
                        &tokio::runtime::Handle::current(),
                        Some(Arc::clone(&runtime.ctx.system2)),
                        Some(history_path.clone()),
                        exchange_id,
                        heard,
                        answer,
                        spoken_languages,
                    );
                }
            };
            let complete_exchange = |heard: &str, answer: &str, receipt: Option<String>,
                                     delivered_audio: bool, playback_pending: bool,
                                     save_shared_history: bool, suppressed: bool,
                                     output_languages: &[String]| {
                let spoken = runtime.ctx.locale().spoken_languages;
                let heard = quack_agent::sanitize_input_transcript(heard, &spoken).unwrap_or_default();
                let caption = quack_agent::asr_filter::sanitize_output_caption_for_locale(
                    &quack_agent::voice::sanitize_transcript_text(answer), output_languages,
                ).unwrap_or_default();
                let spoken_answer = delivered_audio && !caption.is_empty() && !suppressed;
                let has_receipt = receipt.is_some();
                let answer = if caption.is_empty() { receipt.unwrap_or_default() } else { caption };
                if !heard.is_empty() || (!answer.is_empty() && !suppressed && !has_receipt) {
                    // An answer-only exchange uses History's existing answer/title fallback.
                    let save = save_shared_history && (!heard.is_empty() || spoken_answer);
                    finish_dialogue(heard, answer, playback_pending, save, spoken);
                } else if suppressed || has_receipt {
                    dialogue(DialogueUpdate::Heard(String::new()));
                }
            };
            let mut youtube_play_hold_deadline: Option<tokio::time::Instant> = None;
            let youtube_play_recheck_at = |hold_deadline: Option<tokio::time::Instant>| {
                let now = tokio::time::Instant::now();
                hold_deadline
                    .filter(|_| {
                        should_defer_youtube_play_terminal_close(
                            hold_deadline,
                            has_native_youtube_player,
                            runtime.ctx.youtube.playback_state().status,
                            youtube_video_ready_for_terminal_close(),
                            now,
                        )
                    })
                    .map(|cap| (now + Duration::from_millis(100)).min(cap))
            };
            let mut last_turn_pill_text = String::new();
            // Input up to the accepted call belongs to the acknowledged request. Keep it
            // for language selection and memory. New speech invalidates this boundary.
            let mut silent_ack_request_end: Option<usize> = None;
            let mut silent_ack_uttr_finalized = false;
            let mut pending_sound_release_deadline: Option<tokio::time::Instant> = None;
            let mut pending_sound_release_cap: Option<tokio::time::Instant> = None;
            // The words that introduce `pending_sound`, and the recording they were last asked for.
            let mut sound_introduction = String::new();
            let mut reintroduced_sound: Option<u64> = None;
            // Tracks unblocked voice audio played in the current turn; cleared if `discard_tool_speech!`
            // aborts rejected tool-syntax audio so aborted speech never authorizes a pending Sound Pack.
            let mut sound_announced_audio = false;
            let mut voiced_pre_tool_audio = false;
            // WHY: ChatGPT streams speech in real time. When the model ends the conversation in the
            // middle of its own sentence, the rest is still on its way and is not a repetition.
            const SAME_REPLY_GAP: Duration = Duration::from_millis(300);
            let mut reply_audio_at: Option<Instant> = None;
            let mut finishing_reply = false;
            let mut sound_post_turn_fence = false;
            let mut post_tool_stray_fence = PostToolStrayTurnFence::default();
            let mut proactive_prompt_sent_in_turn = false;
            let mut awaiting_unvoiced_tool_rotation_reply = false;
            use quack_agent::voice::room::{admit, Admission};
            let mut pending_recognition = PendingRecognition::default();
            let mut admission = Admission::Pending;
            let mut native_revision_until = None;
            let mut native_revision_cap: Option<tokio::time::Instant> = None;
            let mut last_input_transcript_at: Option<tokio::time::Instant> = None;
            let mut word_game = quack_agent::voice::spoken::WordGame::default();
            let mut word_game_before_turn: Option<quack_agent::voice::spoken::WordGame> = None;
            let mut activity_input = quack_agent::voice::activity::ActivityInput::default();
            let mut parent_question = None;
            let mut activity_completed_locally = false;
            #[derive(Clone, Copy, PartialEq, Eq)]
            enum AfterDisplay {
                Ordinary,
                RetiringReply,
                WaitingForWords,
            }
            let mut after_display = AfterDisplay::Ordinary;
            let mut asked_a_question = false;
            let mut unprompted_followup_logged_in_turn = false;
            let mut pending_silent_job_notes: Vec<PendingSilentJobNote> = Vec::new();
            let prefetcher = crate::quack_bridge::prefetch::SpeculativeMusicPrefetcher::new(
                Arc::clone(&runtime.ctx.music),
                tokio::runtime::Handle::current(),
            );
            let mut prefetch_deadline: Option<tokio::time::Instant> = None;

            let mut setup_tx = Some(setup_tx);
            let mut mark_setup_ready = || {
                if let Some(tx) = setup_tx.take() {
                    let _ = tx.send(());
                }
            };

            'live: loop {
                in_flight_tool_active_bg.store(!in_flight_tools.is_empty(), Ordering::Release);
                // Always lift an expired stray-turn fence before short-circuiting so non-launch
                // follow-up tools never leave an expired fence armed across iterations.
                let stray_fence_active = post_tool_stray_fence.is_active(Instant::now());
                pending_silent_job_notes.retain(|item| item.origin_turn_id == turn_id);
                // Flush deferred ScreenChanged context/Screen-Eye updates once tools, TTS playback,
                // Sound Pack lead-in drain, and any post-tool stray fence settle so a `role: "user"`
                // update never provokes a duplicate post-tool provider turn. Sound Packs flush right
                // after their lead-in drains (while `sound_post_turn_fence` stays armed during sound
                // playback); non-sound tool turns wake via `ScreenSyncReady` when the stray fence ends.
                if (pending_screen_sync || !pending_silent_job_notes.is_empty())
                    && !cancel_bg.load(Ordering::Acquire)
                    && !local_barge_in_bg.load(Ordering::Acquire)
                    && in_flight_tools.is_empty()
                    && pending_tool_responses.is_empty()
                    && !tool_completed_in_turn
                    && !speaking_notified
                    && audio_drain_rx.is_none()
                    && audio_feeder.is_none()
                    && pending_sound.is_none()
                    && draining_sound.is_none()
                    && !turn_complete_pending
                    && !stray_fence_active
                {
                    let sync_screen = std::mem::take(&mut pending_screen_sync);
                    let job_notes = std::mem::take(&mut pending_silent_job_notes);
                    if sync_screen {
                        sync_context(turn_id, &mut last_pushed_context).await;
                        maybe_push_non_personal_screen_eye(
                            &runtime,
                            &packs_dir_for_eyes,
                            session.as_ref(),
                            &mut last_pushed_visual_key,
                        )
                        .await;
                    }
                    for item in job_notes {
                        let authorize_and_enqueue =
                            |enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| -> Result<bool, String> {
                                // Strict lock order: sink -> settings -> outbound_fence -> sessions -> start_send.
                                // Holds all four guards across `enqueue()` so Sleep, cancel, local
                                // barge-in, or turn advancement can never interleave before `start_send`.
                                let Some(res) = runtime.ctx.settings.with_awake_lock(|| {
                                    let _fence = outbound_fence_bg.lock().unwrap();
                                    if item.origin_turn_id != turn_id
                                        || cancel_bg.load(Ordering::Acquire)
                                        || local_barge_in_bg.load(Ordering::Acquire)
                                    {
                                        return Ok(false);
                                    }
                                    runtime
                                        .ctx
                                        .sessions
                                        .with_current_turn_lock(turn_id, || {
                                            enqueue()?;
                                            Ok(true)
                                        })
                                        .unwrap_or(Ok(false))
                                }) else {
                                    return Ok(false);
                                };
                                res
                            };
                        match session
                            .send_silent_context_guarded(&item.note, &authorize_and_enqueue)
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => break,
                            Err(_) => {}
                        }
                    }
                }
                // A short reply may be released only at TurnComplete. Claim the
                // speaker at the same boundary for every source of approved PCM.
                // A silent turn leaves the previous stream free to finish.
                // A second telling of an answer the person has already heard is muted. The end of
                // the first is not.
                macro_rules! mute_repeated_reply {
                    () => {{
                        finishing_reply = reply_audio_at.is_some_and(|at| at.elapsed() < SAME_REPLY_GAP);
                        suppress_post_tool_sound_audio = !finishing_reply;
                    }};
                }
                macro_rules! play_reply_pcm {
                    ($bytes:expr) => {{
                        let pcm = $bytes;
                        if !pcm.is_empty() {
                            reply_audio_at = Some(Instant::now());
                            let has_voiced_pcm = pcm.chunks_exact(2).any(|b| b != [0, 0]);
                            if has_voiced_pcm {
                                if !tool_completed_in_turn
                                    && !answer.trim().is_empty()
                                    && !is_pre_tool_sound_filler(&answer)
                                {
                                    voiced_pre_tool_audio = true;
                                }
                                if pending_sound.is_some() {
                                    sound_announced_audio = true;
                                }
                                if let Some(job) = sound_job.as_mut() {
                                    job.announced = true;
                                }
                            }
                            if audio_drain_rx.is_some() || turn_complete_pending {
                                abort_active_voice_playback(
                                    &mut audio_drain_task, &mut audio_drain_rx,
                                    &mut audio_feeder, &stream_bg,
                                );
                                turn_complete_pending = false;
                                let had_final = std::mem::take(&mut next_input_complete);
                                dialogue(DialogueUpdate::PlaybackSettled);
                                if let Some(id) = draining_sound.take() {
                                    runtime.ctx.sounds.stop_audio_for_presentation(id);
                                    ui_dirty.mark();
                                }
                                log::debug!(event = "quack_voice_reply_preempted_drain", had_final;
                                    "New reply took over playback");
                            }
                            let chunks = if tool_completed_in_turn {
                                &mut timer.trace.audio_chunks_post_tool
                            } else {
                                &mut timer.trace.audio_chunks_pre_tool
                            };
                            *chunks = chunks.saturating_add(1);
                            begin_current_turn_barge_in_window();
                            push_voice_pcm_chunk(
                                &player, &stream_bg, &mut audio_feeder, &core_tx,
                                &mut speaking_notified, &mut timer, pcm,
                            );
                        }
                    }};
                }
                // Retract queued audio and captions together on every rejected reply.
                macro_rules! discard_tool_speech {
                    () => {{
                        if !timer.trace.tool_speech_blocked {
                            timer.trace.tool_speech_blocked = true;
                            log::warn!(
                                event = "quack_voice_tool_speech_blocked",
                                audio_started = speaking_notified;
                                "Suppressed tool syntax in provider speech"
                            );
                        }
                        // Only the current feeder can contain this turn's rejected speech.
                        // A drain belongs to a previously completed answer.
                        if audio_feeder.is_some() {
                            abort_active_voice_playback(
                                &mut audio_drain_task, &mut audio_drain_rx, &mut audio_feeder, &stream_bg,
                            );
                        }
                        sound_announced_audio = false;
                        voiced_pre_tool_audio = false;
                        if let Some(job) = sound_job.as_mut() {
                            job.announced = false;
                        }
                        if !answer.is_empty() {
                            answer.clear();
                            dialogue(DialogueUpdate::Answer(String::new()));
                        }
                    }};
                }
                // Every tool response uses the same transport failure path.
                macro_rules! send_response {
                    ($id:expr, $name:expr, $output:expr $(,)?) => {
                        if let Err(err) = session.send_tool_response($id, $name, $output).await {
                            post_connect_billing_depleted |= record_voice_error(
                                &mut timer.trace,
                                "quack_voice_tool_response_error",
                                &err,
                            );
                            outcome_ok = false;
                            abort_playback = true;
                            break 'live;
                        }
                        turn_usage.add(&std::mem::take(&mut step_usage));
                    };
                }
                macro_rules! finalize_tool_batch {
                    ($force:expr) => {
                        if ($force || in_flight_tools.is_empty()) && !pending_tool_responses.is_empty() {
                            // Never push `send_silent_context` (`role: "user"`, `turnComplete: false`)
                            // right before `toolResponse`: Gemini Live can treat the injected user
                            // context as a second turn and emit duplicate post-tool speech. Defer
                            // screen/Screen-Eye sync until the post-tool turn and fence settle.
                            pending_screen_sync = true;
                            let batch = std::mem::take(&mut pending_tool_responses);
                            // An incomplete name or argument must never join the
                            // answer that follows a real tool result.
                            if opening_guard.tool_speech.blocked() || opening_guard.tool_speech.partial() {
                                discard_tool_speech!();
                                opening_guard.reset();
                            }
                            if let Err(err) = session.send_tool_response_batch(batch).await {
                                post_connect_billing_depleted |= record_voice_error(
                                    &mut timer.trace,
                                    "quack_voice_tool_response_error",
                                    &err,
                                );
                                outcome_ok = false;
                                abort_playback = true;
                                break 'live;
                            }
                            turn_usage.add(&std::mem::take(&mut step_usage));
                        }
                        if pending_sound.is_some()
                            && in_flight_tools.is_empty()
                            && audio_feeder.is_none()
                            && audio_drain_rx.is_none()
                            && stream_bg.lock().unwrap().is_none()
                        {
                            let now = tokio::time::Instant::now();
                            pending_sound_release_cap
                                .get_or_insert_with(|| now + Duration::from_millis(5_000));
                            // Grok generates warm live agentic intros (`sound::MAX_WAIT = 3_200 ms`)
                            // inside the five-second cap; keep a crisp 1_400 ms initial budget for
                            // Codex/modular/silent providers (extended automatically up to 5 s as
                            // soon as captions arrive) so silent hangs recover inside the 2.2 s SLA.
                            let sound_release_ms =
                                if session.backend_name() == "xai-grok-realtime-ws" {
                                    3_400
                                } else {
                                    1_400
                                };
                            pending_sound_release_deadline
                                .get_or_insert_with(|| now + Duration::from_millis(sound_release_ms));
                        }
                        if close_on_terminal_turn
                            && silent_ack_request_end.is_some()
                            && in_flight_tools.is_empty()
                            && suppress_post_tool_chime_audio
                            && post_tool_output_suppressed
                            && pending_turn_closure
                                == Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession)
                            && pending_sound.is_none()
                            && draining_sound.is_none()
                            && audio_feeder.is_none()
                            && audio_drain_rx.is_none()
                            && stream_bg.lock().unwrap().is_none()
                        {
                            if !turn_used_chime_ack {
                                silent_ack_fence_bg.arm(turn_started_silent_media_playback);
                            }
                            silent_ack_close_deadline = Some(
                                tokio::time::Instant::now() + Duration::from_millis(600),
                            );
                        }
                    };
                }
                macro_rules! replay_deferred_reply {
                    () => {{
                        let captions = std::mem::take(&mut pending_not_addressed_captions);
                        let audio = std::mem::take(&mut pending_not_addressed_audio);
                        if !suppress_post_tool_sound_audio && !suppress_post_tool_chime_audio
                            && !suppress_post_tool_noise_output
                        {
                            let locale = runtime.ctx.locale();
                            reply_language.resolve(&heard, &locale);
                            let langs = reply_language.caption_languages(&locale);
                            let mut pcm = Vec::new();
                            for delta in captions {
                                pcm.extend(opening_guard.on_output_transcript(
                                    &delta, session.take_suppressed_meta_asr_output(), langs,
                                ));
                                if opening_guard.tool_speech.blocked() {
                                    discard_tool_speech!();
                                    pcm.clear();
                                    break;
                                }
                                if !opening_guard.suppressed {
                                    append_live_caption(&mut answer, &delta);
                                    if !opening_guard.tool_speech.partial()
                                        && let Some(safe) = quack_agent::asr_filter::sanitize_output_caption_for_locale(&answer, langs) {
                                        dialogue(DialogueUpdate::Answer(safe));
                                    }
                                }
                            }
                            for bytes in audio {
                                pcm.extend(opening_guard.on_pcm(bytes, session.take_suppressed_meta_asr_output()));
                            }
                            for bytes in pcm {
                                play_reply_pcm!(bytes);
                            }
                        }
                    }};
                }
                // INVARIANT: only this decides whether `conversation_end(not_addressed)` hangs up.
                // Once a request was answered it costs the one utterance, because chatter over a
                // sound must not end the game. A false wake still closes at once.
                macro_rules! finish_not_addressed {
                    ($calls:expr) => {{
                        let calls: Vec<PendingNotAddressedCall> = $calls;
                        pending_not_addressed_captions.clear();
                        pending_not_addressed_audio.clear();
                        let repeated = side_talk.is_some_and(|(turn, _)| turn == provider_turn);
                        let na_keep = classify_not_addressed(
                            timer.trace.trigger.as_deref(),
                            completed_confirmed_turns_in_session,
                            repeated,
                            side_talk_dismissals,
                            wake_tail_dismissals,
                            &heard,
                            runtime.stage_led_game_visible(),
                            runtime.ctx.is_conversation_ended(turn_id),
                        );
                        let keep_listening = na_keep != NotAddressedKeep::Close;
                        for call in calls {
                            // WHY: running `conversation.end` would mark the whole conversation
                            // ended, so an ignored utterance only gets a silent receipt.
                            let output = if keep_listening {
                                ignored_side_talk_response()
                            } else {
                                let res = runtime
                                    .invoke_for_voice(
                                        &memory_request,
                                        &call.wire_name,
                                        call.arguments,
                                    )
                                    .await;
                                timer
                                    .trace
                                    .tools
                                    .push(runtime.voice_tool_trace(&res, call.started_ms));
                                res.output
                            };
                            if !cancel_bg.load(Ordering::Acquire)
                                && runtime.ctx.sessions.is_turn_current(turn_id)
                            {
                                send_response!(&call.call_id, &call.wire_name, output);
                            }
                        }
                        if !keep_listening {
                            preserve_resume_bg.store(true, Ordering::Release);
                            not_addressed_closed = true;
                            abort_playback = true;
                            pill_bridge.clear();
                            abort_active_voice_playback(
                                &mut audio_drain_task,
                                &mut audio_drain_rx,
                                &mut audio_feeder,
                                &stream_bg,
                            );
                            break 'live;
                        }
                        // From here the turn finishes like any silent tool result: muted, at the
                        // provider's `TurnComplete`, which resets it for the next utterance.
                        if !repeated {
                            side_talk = Some((provider_turn, Instant::now()));
                            if na_keep == NotAddressedKeep::KeepWakeTailOnce {
                                wake_tail_dismissals += 1;
                                wake_tail_ignored_turn = Some(provider_turn);
                                log::info!(
                                    event = "quack_voice_wake_tail_not_addressed_ignored",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    wake_tail_dismissals = wake_tail_dismissals;
                                    "Ignored bare wake-phrase not_addressed once and kept listening"
                                );
                            } else {
                                side_talk_dismissals += 1;
                            }
                        }
                        if let Some(previous) = word_game_before_turn.take() {
                            word_game = previous;
                        }
                        provider_responded_in_turn = true;
                        thinking_from_provisional_eos = false;
                        // The introduction of a recording that just became ready is not a reply
                        // to the side talk.
                        if pending_sound.is_none() {
                            suppress_post_tool_chime_audio = true;
                            post_tool_output_suppressed = true;
                            // Only the feeder can hold words from this turn. A drain is the
                            // previous answer, which may finish.
                            if audio_feeder.is_some() {
                                abort_active_voice_playback(
                                    &mut audio_drain_task,
                                    &mut audio_drain_rx,
                                    &mut audio_feeder,
                                    &stream_bg,
                                );
                                speaking_notified = false;
                            }
                        }
                        if !answer.is_empty() {
                            answer.clear();
                            dialogue(DialogueUpdate::Answer(String::new()));
                        }
                        pending_sound_release_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + SIDE_TALK_TURN_COMPLETE_WAIT
                        });
                    }};
                }
                macro_rules! settle_pending_not_addressed_if_ready {
                    () => {
                        let pending_na_ids: Vec<&str> = pending_not_addressed_calls
                            .iter()
                            .map(|c| c.call_id.as_str())
                            .collect();
                        if in_flight_tools.is_empty()
                            && !pending_not_addressed_calls.is_empty()
                            && !session.has_pending_batch_siblings(&pending_na_ids)
                        {
                            let pending = std::mem::take(&mut pending_not_addressed_calls);
                            if succeeded_domain_tool_in_turn {
                                defer_end_until_reply = true;
                                let already_replied = domain_reply_already_spoken(
                                    in_flight_tools.is_empty(),
                                    timer.trace.audio_chunks_post_tool,
                                    timer.trace.audio_chunks_pre_tool,
                                    speaking_notified,
                                    pending_sound.is_some() || draining_sound.is_some(),
                                );
                                if already_replied {
                                    mute_repeated_reply!();
                                }
                                if !cancel_bg.load(Ordering::Acquire)
                                    && runtime.ctx.sessions.is_turn_current(turn_id)
                                {
                                    for call in pending {
                                        send_response!(
                                            &call.call_id,
                                            &call.wire_name,
                                            deferred_not_addressed_response(already_replied),
                                        );
                                    }
                                }
                                replay_deferred_reply!();
                            } else {
                                finish_not_addressed!(pending);
                            }
                        }
                    };
                }

                if cancel_bg.load(Ordering::Acquire)
                    || !runtime.ctx.sessions.is_turn_current(turn_id)
                {
                    break;
                }
                let revision_deadline = native_revision_until.filter(|at| {
                    !finalized_input && admission == Admission::NativeRequest
                        && *at > tokio::time::Instant::now()
                });
                let quoted = word_game.awaiting_cue()
                    || (!heard.is_empty() && !finalized_input
                        && quack_agent::voice::spoken::WordGame::setup_prefix(&heard));
                let side_talk_open = side_talk.is_some_and(|(turn, _)| turn == provider_turn);
                let awaiting_words = (session.requires_transcribed_input() || activity_input.waits_for_answer() || quoted
                    || after_display == AfterDisplay::WaitingForWords)
                    && !(((admission == Admission::NativeRequest || admission.is_local())
                            && revision_deadline.is_none()
                            && !activity_input.waits_for_answer() && !quoted)
                        || (admission.allows_reply() && saw_user_input_transcript && finalized_input))
                    && !proactive_prompt_sent_in_turn
                    && !awaiting_unvoiced_tool_rotation_reply;
                let sound_handoff = sound_post_turn_fence && voice_sound_owning_speaker(
                    &runtime, pending_sound, draining_sound, &sound_boundary, voice_sound,
                );
                // An interrupt can race response.created or be a no-op on
                // this transport. The retired response must never enter the
                // next user's recognition queue, even after a long clue.
                let display_tail = after_display == AfterDisplay::RetiringReply && !saw_user_input_transcript
                    && !proactive_prompt_sent_in_turn && admission != Admission::NativeRequest;
                let allow_followup_side_talk_bypass =
                    timer.trace.trigger.as_deref() == Some("followup")
                        && completed_confirmed_turns_in_session > 0
                        && !display_tail
                        && pending_recognition.close_after_playback.is_none()
                        && !(sound_handoff && !saw_user_input_transcript)
                        && !runtime.ctx.is_conversation_ended(turn_id);
                let is_not_addressed_tool_call = |ev: &VoiceEvent| {
                    matches!(
                        ev,
                        VoiceEvent::ToolCall { name, arguments, .. }
                            if (name == "conversation_end" || name == "conversation.end")
                                && arguments.get("reason").and_then(Value::as_str) == Some("not_addressed")
                    )
                };
                let recognition_deadline = pending_recognition.deadline();
                let turn_idle = recognition_deadline.is_none() && pending_recognition.events.is_empty()
                    && deferred_voice_event.is_none()
                    && heard.trim().is_empty()
                    && !provider_responded_in_turn
                    && !user_pcm_admitted_bg.load(Ordering::Acquire)
                    && pending_sound.is_none() && draining_sound.is_none()
                    && audio_feeder.is_none() && !turn_complete_pending
                    && !thinking_notified
                    && !speaking_notified
                    && audio_drain_rx.is_none()
                    && in_flight_tools.is_empty()
                    && opening_guard.buf.is_empty();
                let has_pending_inbox = runtime.ctx.voice_inbox.pending_count() > 0;
                let opening_flush_deadline = opening_guard.flush_deadline();
                pending_silent_job_notes.retain(|item| item.origin_turn_id == turn_id);
                let screen_sync_ready_except_fence =
                    (pending_screen_sync || !pending_silent_job_notes.is_empty())
                        && in_flight_tools.is_empty()
                        && pending_tool_responses.is_empty()
                        && !tool_completed_in_turn
                        && !speaking_notified
                        && audio_drain_rx.is_none()
                        && audio_feeder.is_none()
                        && pending_sound.is_none()
                        && draining_sound.is_none()
                        && !turn_complete_pending;
                let select_now = Instant::now();
                let stray_fence_still_active = post_tool_stray_fence.is_active(select_now);
                let inbox_ready =
                    turn_idle && !stray_fence_still_active && session.can_send_proactive_text();
                let waiting_on_stray_fence =
                    screen_sync_ready_except_fence || (has_pending_inbox && turn_idle);
                let stray_fence_sync_deadline = waiting_on_stray_fence
                    .then(|| post_tool_stray_fence.remaining(select_now))
                    .flatten()
                    .map(|rem| tokio::time::Instant::now() + rem);
                let mut bypassed_aside_side_talk = false;
                let action = if local_barge_in_bg.load(Ordering::Acquire) {
                    LoopAction::LocalBargeIn
                } else if std::mem::take(&mut activity_completed_locally) {
                    // A fast local move and a provider completion must rotate exactly once.
                    LoopAction::LocalDisplayComplete
                } else if pending_recognition.close_after_playback.is_some() && audio_drain_rx.is_none() {
                    LoopAction::UnrecognizedReply
                } else if turn_complete_pending && in_flight_tools.is_empty() {
                    turn_complete_pending = false;
                    LoopAction::PlaybackComplete
                } else if allow_followup_side_talk_bypass
                    && matches!(admission, Admission::Aside | Admission::Noise)
                    && let Some(pos) = pending_recognition.events.iter().position(is_not_addressed_tool_call)
                {
                    let ev = pending_recognition.events.remove(pos).unwrap();
                    pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                    bypassed_aside_side_talk = true;
                    LoopAction::Voice(Ok(Some(ev)))
                } else if !awaiting_words && let Some(ev) = pending_recognition.pop(&mut timer.trace, session.as_ref()).await {
                    LoopAction::Voice(Ok(Some(ev)))
                } else if let Some(ev) = deferred_voice_event.take() {
                    LoopAction::Voice(Ok(Some(ev)))
                } else if screen_sync_ready_except_fence && !stray_fence_still_active {
                    LoopAction::ScreenSyncReady
                } else {
                    tokio::select! {
                        biased;
                        _ = wake_bg.notified() => LoopAction::Cancelled,
                        _ = barge_in_wake_bg.notified() => LoopAction::LocalBargeIn,
                        _ = async {
                            if !turn_idle && let Some(at) = go_away_deadline {
                                tokio::time::sleep_until(at).await;
                            }
                        }, if go_away_received => LoopAction::GoAwayRotate,
                        uplink_res = async {
                            match uplink_err_rx_opt.as_mut() {
                                Some(rx) => rx.await,
                                None => std::future::pending().await,
                            }
                        }, if uplink_err_rx_opt.is_some() => {
                            uplink_err_rx_opt = None;
                            match uplink_res {
                                Ok(err) => LoopAction::UplinkFailed(err),
                                Err(_) => LoopAction::UplinkClosed,
                            }
                        }
                        Some(started) = tool_start_rx.recv() => LoopAction::ToolStarted(started),
                        Some(completed) = tool_res_rx.recv() => LoopAction::ToolDone(completed),
                        _ = async {
                            if let Some(at) = recognition_deadline {
                                tokio::time::sleep_until(at).await;
                            }
                        }, if recognition_deadline.is_some() => LoopAction::UnrecognizedReply,
                        event = session.next_event(Duration::from_secs(25)) => LoopAction::Voice(event),
                        _ = async {
                            if let Some(at) = revision_deadline {
                                tokio::time::sleep_until(at).await;
                            }
                        }, if revision_deadline.is_some() => continue,
                        _ = async {
                            if let Some(deadline) = opening_flush_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if opening_flush_deadline.is_some() => LoopAction::OpeningGuardTimeout,
                        _ = async {
                            if let Some(deadline) = post_eos_response_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if post_eos_response_deadline.is_some() => LoopAction::PostEosTimeout,
                        _ = async {
                            if let Some(deadline) = silent_ack_close_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if silent_ack_close_deadline.is_some() => LoopAction::SilentAckCloseTimeout,
                        _ = async {
                            if let Some(deadline) = pending_sound_release_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if pending_sound_release_deadline.is_some() => LoopAction::PendingSoundReleaseTimeout,
                        _ = async {
                            if let Some(deadline) = stray_fence_sync_deadline {
                                tokio::time::sleep_until(deadline).await;
                            }
                        }, if stray_fence_sync_deadline.is_some() => LoopAction::ScreenSyncReady,
                        _ = async {
                            if let Some(rx) = audio_drain_rx.as_mut() {
                                let _ = rx.await;
                            }
                        }, if audio_drain_rx.is_some() => LoopAction::AudioDrained,
                        _ = inbox_notify.notified(), if inbox_ready => LoopAction::InboxWake,
                        _ = tokio::time::sleep(Duration::from_millis(80)), if inbox_ready && has_pending_inbox => LoopAction::InboxWake,
                        _ = async {
                            if let Some(at) = prefetch_deadline {
                                tokio::time::sleep_until(at).await;
                            }
                        }, if prefetch_deadline.is_some() => LoopAction::PrefetchPoll,
                        job = job_rx.recv() => LoopAction::Job(job),
                        screen_ev = event_rx.recv() => LoopAction::ScreenEvent(screen_ev),
                    }
                };
                if cancel_bg.load(Ordering::Acquire) || !runtime.ctx.sessions.is_turn_current(turn_id) {
                    break;
                }
                let active_stale_side_talk_tail = stale_side_talk_tail_fence
                    && !proactive_prompt_sent_in_turn
                    && !saw_user_input_transcript
                    && !has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                let action = match action {
                    // Absorb one delayed original `TurnComplete` from an uncompleted
                    // side-talk turn that was already rotated by synthetic completion
                    // before any response events for the new turn arrived.
                    LoopAction::Voice(Ok(Some(VoiceEvent::TurnComplete)))
                        if ignore_next_stale_side_talk_turn_complete
                            && !provider_responded_in_turn
                            && in_flight_tools.is_empty()
                            && pending_recognition.events.is_empty() =>
                    {
                        ignore_next_stale_side_talk_turn_complete = false;
                        stale_side_talk_tail_fence = false;
                        continue;
                    }
                    // After the 3 s synthetic completion rotated an uncompleted side-talk
                    // turn with no fresh speech yet, drop any late stray output or reject
                    // any late stray tool call from that uncompleted turn without executing it.
                    LoopAction::Voice(Ok(Some(ev @ (VoiceEvent::AudioPcm24k(_)
                        | VoiceEvent::OutputTranscript(_) | VoiceEvent::ToolSpeechBlocked))))
                        if active_stale_side_talk_tail =>
                    {
                        if matches!(ev, VoiceEvent::AudioPcm24k(_)) {
                            timer.trace.suppressed_audio_chunks =
                                timer.trace.suppressed_audio_chunks.saturating_add(1);
                        }
                        continue;
                    }
                    LoopAction::Voice(Ok(Some(VoiceEvent::ToolCall { call_id, name, .. })))
                        if active_stale_side_talk_tail =>
                    {
                        send_response!(&call_id, &name, ignored_side_talk_response());
                        continue;
                    }
                    // On a dismissed side-talk turn, restrict bypassing recognition gating
                    // strictly to dismissal settlement, completion, and silent tail drops —
                    // never allow unaddressed domain tool calls to bypass admission.
                    LoopAction::Voice(Ok(Some(VoiceEvent::TurnComplete))) if side_talk_open => {
                        LoopAction::Voice(Ok(Some(VoiceEvent::TurnComplete)))
                    }
                    LoopAction::Voice(Ok(Some(ev @ (VoiceEvent::AudioPcm24k(_)
                        | VoiceEvent::OutputTranscript(_) | VoiceEvent::ToolSpeechBlocked))))
                        if side_talk_open && awaiting_words && pending_sound.is_none() =>
                    {
                        if matches!(ev, VoiceEvent::AudioPcm24k(_)) {
                            timer.trace.suppressed_audio_chunks =
                                timer.trace.suppressed_audio_chunks.saturating_add(1);
                        }
                        continue;
                    }
                    LoopAction::Voice(Ok(Some(ev)))
                        if bypassed_aside_side_talk
                            || (allow_followup_side_talk_bypass
                                && matches!(admission, Admission::Aside | Admission::Noise)
                                && is_not_addressed_tool_call(&ev))
                            || (side_talk_open && is_not_addressed_tool_call(&ev)) =>
                    {
                        if !bypassed_aside_side_talk
                            && matches!(admission, Admission::Aside | Admission::Noise)
                        {
                            pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                            bypassed_aside_side_talk = true;
                        }
                        LoopAction::Voice(Ok(Some(ev)))
                    }
                    LoopAction::Voice(Ok(Some(VoiceEvent::ToolCall { call_id, name, .. })))
                        if side_talk_open && awaiting_words =>
                    {
                        send_response!(&call_id, &name, ignored_side_talk_response());
                        continue;
                    }
                    // A local endpoint permits a read, never speculative audio.
                    // Do not queue it for release under a later correction.
                    LoopAction::Voice(Ok(Some(ev @ (VoiceEvent::AudioPcm24k(_) | VoiceEvent::OutputTranscript(_)
                        | VoiceEvent::ToolSpeechBlocked | VoiceEvent::TurnComplete))))
                        if admission == Admission::LocalLookup => {
                        if matches!(ev, VoiceEvent::AudioPcm24k(_)) {
                            timer.trace.suppressed_audio_chunks = timer.trace.suppressed_audio_chunks.saturating_add(1);
                        }
                        if !matches!(ev, VoiceEvent::TurnComplete) {
                            continue;
                        }
                        LoopAction::UnrecognizedReply
                    }
                    LoopAction::Voice(Ok(Some(ev @ (VoiceEvent::AudioPcm24k(_) | VoiceEvent::ToolSpeechBlocked
                        | VoiceEvent::OutputTranscript(_) | VoiceEvent::ToolCall { .. }
                        | VoiceEvent::TurnComplete)))) if awaiting_words || display_tail => {
                        if display_tail || pending_recognition.close_after_playback.is_some()
                            || (sound_handoff && !saw_user_input_transcript)
                        {
                            // A provider tail cannot claim a new turn while the
                            // microphone is paused for the preceding presentation.
                            // A real interrupt separately releases the speaker.
                            match ev {
                                VoiceEvent::ToolCall { call_id, .. } => {
                                    let _ = session.settle_tool_call_batch(&[call_id]).await;
                                }
                                VoiceEvent::AudioPcm24k(_) => {
                                    timer.trace.suppressed_audio_chunks =
                                        timer.trace.suppressed_audio_chunks.saturating_add(1);
                                    timer.trace.duplicate_leadin_suppressed |= sound_handoff;
                                }
                                _ => {}
                            }
                            continue;
                        }
                        if !saw_user_input_transcript && matches!(ev, VoiceEvent::ToolSpeechBlocked) {
                            // An orphan marker cannot block the next request. With
                            // partial words, keep it in order alongside the held audio.
                            admission = Admission::Noise;
                            pending_recognition.started.get_or_insert_with(tokio::time::Instant::now);
                            continue;
                        }
                        if saw_user_input_transcript && !finalized_input && !self_echo_suppressed_in_turn {
                            pending_recognition.note_partial_words();
                        }
                        if !matches!(ev, VoiceEvent::TurnComplete) {
                            ignore_next_stale_side_talk_turn_complete = false;
                        }
                        if pending_recognition.hold(ev) {
                            continue;
                        }
                        LoopAction::UnrecognizedReply
                    }
                    LoopAction::Voice(Ok(Some(VoiceEvent::ToolCallCancelled(ids)))) => {
                        pending_recognition.events.retain(|ev| !matches!(ev,
                            VoiceEvent::ToolCall { call_id, .. } if ids.contains(call_id)));
                        if pending_recognition.events.is_empty()
                            && !matches!(admission, Admission::Noise | Admission::Aside)
                        {
                            pending_recognition = PendingRecognition::default();
                        }
                        LoopAction::Voice(Ok(Some(VoiceEvent::ToolCallCancelled(ids))))
                    }
                    action @ LoopAction::Voice(Ok(Some(VoiceEvent::InputSpeechStarted)))
                        if !admission.allows_reply() => {
                        // A raw VAD bump cannot revoke a confirmed request. A new
                        // onset can retire an ungrounded response from older noise.
                        pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                        admission = Admission::Pending;
                        native_revision_until = None;
                        native_revision_cap = None;
                        last_input_transcript_at = None;
                        action
                    }
                    action => action,
                };
                if memory_request.used_memory() {
                    // The first accepted PCM can claim an enrollment. Atomically seal and block
                    // further uplink so no uncaptured frames reach the provider.
                    memory_socket_used = true;
                    if matches!(
                        &action,
                        LoopAction::Voice(Ok(Some(
                            VoiceEvent::InputTranscriptComplete(_)
                                | VoiceEvent::OutputTranscript(_)
                                | VoiceEvent::AudioPcm24k(_)
                                | VoiceEvent::ToolCall { .. }
                        )))
                    ) {
                        capture_bg.lock().unwrap().seal_and_block_input(
                            audio_drain_rx.is_some() || turn_complete_pending,
                            finalized_input,
                        );
                    }
                }
                sound_post_turn_fence = sound_handoff;
                let is_local_barge_in = matches!(action, LoopAction::LocalBargeIn);
                let local_display_complete = matches!(action, LoopAction::LocalDisplayComplete);
                let mut voice_event = None;
                match action {
                    LoopAction::Cancelled => break,
                    LoopAction::UnrecognizedReply => {
                        let reason = pending_recognition.close_after_playback.unwrap_or(admission);
                        pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                        if audio_drain_rx.is_some() {
                            // Expire speculative actions on schedule without cutting off
                            // approved playback or disabling a real interruption.
                            admission = Admission::Noise;
                            native_revision_until = None;
                            native_revision_cap = None;
                            last_input_transcript_at = None;
                            pending_recognition.close_after_playback = Some(reason);
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            continue;
                        }
                        timer.trace.unrecognized_reply_blocked = true;
                        timer.trace.room_response_filter = Some(reason);
                        log::info!(
                            event = "quack_voice_unrecognized_reply_blocked",
                            reason = reason.label(),
                            provider_turn = provider_turn,
                            suppressed_chunks = timer.trace.suppressed_audio_chunks,
                            wait_ms = timer.trace.recognition_wait_ms.unwrap_or(0);
                            "Closed an unaddressed room turn before playback or tool execution"
                        );
                        user_pcm_admitted_bg.store(false, Ordering::Release);
                        preserve_resume_bg.store(true, Ordering::Release);
                        not_addressed_closed = true;
                        abort_playback = true;
                        pill_bridge.clear();
                        break;
                    }
                    LoopAction::UplinkClosed => {}
                    LoopAction::UplinkFailed(err) => {
                        post_connect_billing_depleted |=
                            record_voice_error(&mut timer.trace, "quack_voice_uplink_error", &err);
                        outcome_ok = false;
                        abort_playback = true;
                        opening_guard.reset();
                        abort_active_voice_playback(
                            &mut audio_drain_task,
                            &mut audio_drain_rx,
                            &mut audio_feeder,
                            &stream_bg,
                        );
                        break;
                    }
                    LoopAction::PostEosTimeout => {
                        post_eos_response_deadline = None;
                        post_eos_deadline_cap = None;
                        let no_response = !provider_responded_in_turn
                            && !succeeded_domain_tool_in_turn
                            && in_flight_tools.is_empty();
                        if no_response && !self_echo_suppressed_in_turn {
                            if !saw_user_input_transcript
                                && !saw_live_snapshot_words
                                && !session.transcribes_after_speech_end()
                                && !resume_temporarily_unavailable
                                && !(session_resumed_from_token && spurious_pre_output_interrupt)
                            {
                                idle_timeout_closed = true;
                                empty_post_eos_closed = true;
                                outcome_ok = true;
                                log::info!(
                                    event = "quack_voice_empty_post_eos_closed",
                                    turn_id = turn_id,
                                    provider = active_usage_provider,
                                    elapsed_ms = timer.elapsed_ms();
                                    "Closed empty voice turn quietly after post-EOS deadline with no transcript words"
                                );
                                break;
                            }
                            timer.trace.error_kind = Some("post_eos_timeout".to_string());
                            log::warn!(
                                event = "quack_voice_post_eos_timeout",
                                turn_id = turn_id,
                                error_kind = "post_eos_timeout",
                                server_vad_eos_ms = timer.trace.server_vad_eos_ms;
                                "Direct voice provider produced no response within post-EOS deadline"
                            );
                            outcome_ok = false;
                            break;
                        }
                    }
                    LoopAction::OpeningGuardTimeout => {
                        let transport_meta = session.take_suppressed_meta_asr_output();
                        let local_speech_or_eos_seen =
                            has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                        let evidence = FollowupTurnPromptEvidence {
                            is_followup_turn: timer.trace.trigger.as_deref() == Some("followup"),
                            saw_user_input_transcript,
                            local_speech_or_eos_seen,
                            server_vad_eos_seen: timer.trace.server_vad_eos_ms.is_some(),
                            proactive_prompt_sent: proactive_prompt_sent_in_turn,
                            awaiting_unvoiced_tool_rotation_reply,
                            tool_activity_in_turn: !in_flight_tools.is_empty()
                                || tool_completed_in_turn
                                || succeeded_domain_tool_in_turn,
                            next_input_complete,
                        };
                        let sound_fenced = sound_post_turn_fence && !saw_user_input_transcript;
                        let stray_fenced = !evidence.has_prompt_or_speech_evidence()
                            && post_tool_stray_fence.is_active(Instant::now());
                        let unprompted_followup =
                            should_suppress_unprompted_followup_output(evidence);
                        if let Some(flushed) = opening_guard.flush_if_ready(transport_meta) {
                            let flushed_chunks = opening_guard.last_released_chunks.max(1);
                            if suppress_post_tool_sound_audio
                                || suppress_post_tool_action_audio
                                || suppress_post_tool_chime_audio
                                || suppress_post_tool_noise_output
                                || self_echo_suppressed_in_turn
                                || sound_fenced
                                || stray_fenced
                                || unprompted_followup
                            {
                                if unprompted_followup && !unprompted_followup_logged_in_turn {
                                    unprompted_followup_logged_in_turn = true;
                                    log::info!(
                                        event = "unprompted_followup_suppressed",
                                        turn_id = turn_id,
                                        provider_turn = provider_turn,
                                        elapsed_ms = timer.elapsed_ms(),
                                        sound_fenced = sound_fenced,
                                        stray_fenced = stray_fenced;
                                        "Suppressed unprompted phantom audio on silent followup turn"
                                    );
                                }
                                post_tool_output_suppressed = true;
                                timer.trace.suppressed_audio_chunks = timer
                                    .trace
                                    .suppressed_audio_chunks
                                    .saturating_add(flushed_chunks);
                                if suppress_post_tool_sound_audio
                                    || suppress_post_tool_action_audio
                                    || sound_fenced
                                    || stray_fenced
                                    || unprompted_followup
                                {
                                    timer.trace.duplicate_leadin_suppressed = true;
                                }
                            } else {
                                provider_responded_in_turn = true;
                                play_reply_pcm!(flushed);
                            }
                        }
                    }
                    LoopAction::SilentAckCloseTimeout => {
                        silent_ack_close_deadline = None;
                        if close_on_terminal_turn
                            && silent_ack_request_end
                                .and_then(|end| heard.get(end..))
                                .map_or(
                                    youtube_play_hold_deadline.is_some() && heard.is_empty(),
                                    |followup| followup.trim().is_empty(),
                                )
                            && in_flight_tools.is_empty()
                            && pending_turn_closure
                                == Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession)
                            && pending_sound.is_none()
                            && draining_sound.is_none()
                            && audio_feeder.is_none()
                            && audio_drain_rx.is_none()
                            && stream_bg.lock().unwrap().is_none()
                            && !go_away_received
                        {
                            if silent_ack_fence_bg.try_claim_close() == CloseClaim::SkipForLocalBargeIn {
                                continue;
                            }
                            if let Some(recheck) = youtube_play_recheck_at(youtube_play_hold_deadline) {
                                if !turn_used_chime_ack {
                                    silent_ack_fence_bg.arm(turn_started_silent_media_playback);
                                }
                                silent_ack_close_deadline = Some(recheck);
                                continue;
                            }
                            pill_bridge.finish_receipt(&runtime.ctx.settings.get().active_app);
                            if silent_ack_request_end.is_some() {
                                let save_shared_history = memory_request.allows_shared_history();
                                let spoken_langs = runtime.ctx.locale().spoken_languages;
                                let safe_heard =
                                    quack_agent::sanitize_input_transcript(&heard, &spoken_langs)
                                        .unwrap_or_default();
                                let action_answer = std::mem::take(&mut last_turn_pill_text);
                                if !safe_heard.trim().is_empty() {
                                    finish_dialogue(
                                        safe_heard,
                                        action_answer,
                                        false,
                                        save_shared_history,
                                        spoken_langs,
                                    );
                                } else {
                                    dialogue(DialogueUpdate::Heard(String::new()));
                                }
                                if std::mem::take(&mut finalized_input) {
                                    memory_request.finish(&heard);
                                } else {
                                    memory_request.cancel();
                                }
                            } else {
                                closed_for_terminal_action = true;
                            }
                            closed_for_silent_ack = true;
                            preserve_resume_bg.store(true, Ordering::Release);
                            outcome_ok = true;
                            log::info!(
                                event = "quack_voice_terminal_close",
                                turn_id = turn_id;
                                "closing live voice turn cleanly after silent/chime ack timeout (resume token preserved)"
                            );
                            break;
                        }
                        silent_ack_fence_bg.clear();
                    }
                    LoopAction::PrefetchPoll => {
                        prefetch_deadline = None;
                        prefetcher.poll(Instant::now());
                    }
                    LoopAction::LocalBargeIn => {
                        if !local_barge_in_bg.swap(false, Ordering::AcqRel) {
                            continue;
                        }
                        // For transports that require explicit cancellation (Codex delegated brain
                        // & Grok Realtime `response.cancel`), cancel in-flight provider state and
                        // flush stale pre-barge-in events while leaving Gemini server-VAD untouched.
                        if session.requires_explicit_local_barge_in_interrupt() {
                            let _ = session.interrupt().await;
                        }
                        silent_ack_fence_bg.release_interrupt_barrier();
                        voice_event = Some(Ok(Some(VoiceEvent::Interrupted)));
                    }
                    LoopAction::GoAwayRotate => {
                        go_away_rotated = true;
                        if !turn_idle {
                            abort_playback = true;
                            outcome_ok = false;
                            timer.trace.error_kind = Some("go_away_interrupted".to_string());
                        }
                        break;
                    }
                    LoopAction::AudioDrained => {
                        flush_draining_barge_in_vad();
                        silent_ack_fence_bg.clear();
                        silent_ack_close_deadline = None;
                        audio_drain_rx = None;
                        audio_drain_task = None;
                        stream_bg.lock().unwrap().clear_if_none();
                        if !last_assistant_output.is_empty() {
                            last_assistant_playback_ended_at = Some(Instant::now());
                        }
                        dialogue(DialogueUpdate::PlaybackSettled);
                        turn_complete_pending = true;
                    }
                    LoopAction::PlaybackComplete => {
                        flush_draining_barge_in_vad();
                        silent_ack_close_deadline = None;
                        post_eos_response_deadline = None;
                        post_eos_deadline_cap = None;
                        prefetch_deadline = None;
                        prefetcher.reset();
                        post_tool_stray_fence.start_window(Instant::now());
                        capture_bg.lock().unwrap().arm_after_playback();
                        if audio_feeder.is_none() && audio_drain_rx.is_none() {
                            stream_bg.lock().unwrap().clear_if_none();
                        }
                        let had_assistant_playback = speaking_notified;
                        speaking_notified = false;
                        if had_assistant_playback && !last_assistant_output.is_empty() {
                            last_assistant_playback_ended_at = Some(Instant::now());
                        }
                        restart_confirmation_requested = false;
                        thinking_notified = std::mem::take(&mut next_input_complete);
                        // This can be the end of the reply before it, with its own turn still open.
                        let ignored_side_talk =
                            side_talk.take_if(|(turn, _)| *turn != provider_turn);
                        let ignored_wake_tail = wake_tail_ignored_turn
                            .take_if(|turn| *turn != provider_turn)
                            .is_some();
                        let close_now = pending_turn_closure.take()
                            == Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession)
                            && close_on_terminal_turn
                            && !thinking_notified
                            && heard.is_empty()
                            && in_flight_tools.is_empty();
                        if (thinking_notified || !heard.is_empty())
                            && let Some(id) = draining_sound.take()
                        {
                            runtime.ctx.sounds.stop_audio_for_presentation(id);
                            ui_dirty.mark();
                        }
                        if let Some(id) = draining_sound.take().filter(|id| {
                            runtime.ctx.sounds.active().is_some_and(|sound| {
                                sound.playing && !sound.audio_stopped && sound.presentation_id == *id
                            })
                        }) {
                            let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                            sound_boundary.store(id, Ordering::Release);
                        } else if !thinking_notified
                            && heard.is_empty()
                            && voice_sound_owning_speaker(
                                &runtime,
                                pending_sound,
                                draining_sound,
                                &sound_boundary,
                                voice_sound,
                            )
                        {
                            let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                        } else if close_now && !go_away_received {
                            if silent_ack_fence_bg.try_claim_close() == CloseClaim::SkipForLocalBargeIn {
                                continue;
                            }
                            if let Some(recheck) = youtube_play_recheck_at(youtube_play_hold_deadline) {
                                pending_turn_closure =
                                    Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession);
                                if !turn_used_chime_ack {
                                    silent_ack_fence_bg.arm(turn_started_silent_media_playback);
                                }
                                silent_ack_close_deadline = Some(recheck);
                                continue;
                            }
                            preserve_resume_bg.store(true, Ordering::Release);
                            closed_for_terminal_action = true;
                            log::info!(
                                event = "quack_voice_terminal_close",
                                turn_id = turn_id;
                                "closing live voice turn cleanly after terminal action (resume token preserved)"
                            );
                            break;
                        } else if !go_away_received {
                            silent_ack_fence_bg.clear();
                            match ignored_side_talk {
                                Some((_, at)) => {
                                    // `QuackVoiceSideTalkIgnored` resets `barge_in_vad_epoch`
                                    // inside its `session_turn_id` fence in `Core`, so a stale
                                    // worker can never clear a newer session's epoch.
                                    let _ = core_tx.send(CoreEvent::QuackVoiceSideTalkIgnored {
                                        session_turn_id: initial_turn_id,
                                        turn_id,
                                        dismissals: side_talk_dismissals.max(wake_tail_dismissals),
                                        at: (!had_assistant_playback && !ignored_wake_tail)
                                            .then_some(at),
                                    });
                                }
                                None => {
                                    let _ = core_tx.send(CoreEvent::QuackVoiceBargeInEpoch(0));
                                    let _ = core_tx.send(CoreEvent::QuackVoiceResumeListening);
                                }
                            }
                            if thinking_notified {
                                begin_current_turn_barge_in_window();
                                let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                            }
                        }
                    }
                    LoopAction::Job(event) => match event {
                        // Sounds readiness already has its own passive UI notification. Pushing a
                        // second provider prompt can elicit a second spoken introduction.
                        Ok(JobEvent::Ready(job)) if job.kind == "sounds.create" => {}
                        // A board is an on-screen reference. UI projection emits a silent
                        // ScreenChanged event after success or failure, never a spoken prompt.
                        Ok(JobEvent::Ready(job) | JobEvent::Failed(job)) if matches!(job.kind.as_str(), "canvas.board" | "canvas.image") => {}
                        Ok(JobEvent::Failed(job)) if job.turn_id != 0 && job.turn_id != turn_id => {}
                        // WHY: Sending `JobEvent::Failed(sounds.create)` via `voice_inbox` /
                        // `session.send_text(turnComplete: true)` provokes unsolicited second
                        // spoken turns, self-triggered retry loops, and server_interrupted
                        // collisions when a turn settles. Deliver it as silent context once the
                        // post-tool stray fence clears so the model answers honestly if asked.
                        Ok(JobEvent::Failed(job)) if job.kind == "sounds.create" => {
                            // Consume pre-voice (`turn_id == 0`) and cross-turn failures silently
                            // without re-attributing them to the active voice turn.
                            if job.turn_id == turn_id {
                                pending_silent_job_notes.push(PendingSilentJobNote {
                                    origin_turn_id: job.turn_id,
                                    note: format_silent_sound_create_failure(&job),
                                });
                            }
                        }
                        Ok(event) => runtime.ctx.voice_inbox.push_job_event(event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    LoopAction::ScreenEvent(event) => match event {
                        Ok(env) if matches!(env.event, quack_agent::events::QuackEvent::ScreenChanged { .. }) => {
                            pending_screen_sync = true;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            pending_screen_sync = true;
                        }
                        _ => {}
                    },
                    LoopAction::InboxWake => {
                        if inbox_ready {
                            let canvas = runtime.ctx.canvas.snapshot();
                            let session_id = canvas.session_id.to_string();
                            let active_canvas = canvas.active.then_some((session_id.as_str(), canvas.round_id));
                            if let Some(msg) = runtime.ctx.voice_inbox.drain_when_idle_scoped(
                                runtime.ctx.settings.get().focus_mode, Some(turn_id), active_canvas,
                            ) {
                                if session.send_text(&msg).await.is_ok() {
                                    proactive_prompt_sent_in_turn = true;
                                    post_tool_stray_fence.lift();
                                }
                            }
                        }
                    }
                    LoopAction::ToolStarted(started) => {
                        if started.provider_turn == provider_turn {
                            let home_snapshot = if runtime.ctx.has_home_snapshot() {
                                runtime.ctx.home_entities_cached(Duration::from_secs(86_400))
                            } else {
                                Vec::new()
                            };
                            let label = format_pending_tool_pill(
                                &started.canonical_tool,
                                &started.canonical_args,
                                &home_snapshot,
                            );
                            pill_bridge.set_pending(label);
                        }
                    }
                    LoopAction::ToolDone(mut completed) => {
                        let tracked = in_flight_tools.remove(&completed.call_id).is_some();
                        let late = completed.provider_turn != provider_turn;
                        let presentation_id = completed.res.output["presentation"]["presentation_id"]
                            .as_u64()
                            .filter(|_| {
                                completed.res.ok
                                    && matches!(
                                        completed.res.tool.as_str(),
                                        "sounds.play"
                                            | "sounds.replay"
                                            | "sounds.different"
                                            | "sounds.remix"
                                    )
                                    && completed.res.output["presentation"]["playing"] == true
                                    && completed.res.output["status"] != "no_alternate"
                                    && completed.res.output["status"] != "creating_different"
                                    && completed.res.output["status"] != "needs_create"
                            });
                        if !tracked || local_barge_in_bg.load(Ordering::Acquire)
                            || (late && (next_input_complete || !heard.is_empty()
                                || (!turn_complete_pending && audio_drain_rx.is_none())
                                || completed.provider_turn.checked_add(1) != Some(provider_turn)))
                        {
                            if let Some(id) = presentation_id {
                                runtime.ctx.sounds.stop_presentation(id);
                                // Also tear down any ambient bed owned by this cancelled/late presentation
                                // without touching independent or newer ambient streams.
                                let _ = runtime.ctx.ambient.stop_if_owner(id);
                                ui_dirty.mark();
                            }
                            continue;
                        }
                        if completed.res.tool == "memory"
                            && (!Arc::ptr_eq(&completed.memory_request, &memory_request)
                                || (completed.res.ok && !memory_request.tools_current()))
                        {
                            continue;
                        }
                        if !late {
                            parent_question = completed.res.output["presentation_id"].as_u64().filter(|_| {
                                completed.res.ok && matches!(completed.res.tool.as_str(), "sounds.play" | "sounds.different" | "screen.act")
                                    && completed.res.output["ask_parent"].is_string()
                            });
                            if completed.res.tool == "music.play" {
                                tool_loop_guard.recording_retry.observe(&completed.res.output);
                            }
                            tool_loop_guard.record_launch_outcome(
                                &completed.res.tool,
                                &completed.canonical_args,
                                launch_applied(
                                    &completed.res.tool,
                                    completed.res.ok,
                                    &completed.res.output,
                                ),
                            );
                        }
                        if !late && completed.res.ok && completed.res.output["ok"] != false
                            && !crate::duplex::receipt_needs_confirmation(&completed.res.output)
                        {
                            tool_loop_guard.record_success(&completed.res.tool, &completed.canonical_args, &completed.res.output);
                            if completed.res.tool == "timer.set" {
                                timer.observe_timer_set(
                                    completed.canonical_args["label"].as_str().unwrap_or_default(),
                                    &completed.res.output,
                                );
                            }
                            if completed.res.tool == "media.stop" {
                                media_stop_succeeded_turn = Some(provider_turn);
                                let superseded = if only_asks_to_stop(&heard, finalized_input) {
                                    take_superseded_media_tools(&mut in_flight_tools)
                                } else {
                                    Vec::new()
                                };
                                for (superseded_id, superseded_tool) in superseded {
                                    tool_loop_guard.cancel_pending_launch(
                                        &superseded_tool.canonical_tool,
                                        &superseded_tool.canonical_args,
                                    );
                                    superseded_tool.handle.abort();
                                    send_response!(
                                        &superseded_id,
                                        &superseded_tool.wire_name,
                                        json!({
                                            "ok": false,
                                            "superseded": true,
                                            "silent_ack": true,
                                            "reason": "media.stop"
                                        }),
                                    );
                                }
                            }
                        }
                        if !late {
                            timer.mark_tool_done();
                        }
                        ui_dirty.mark();
                        if let Some(id) = presentation_id
                            && runtime.ctx.sounds.active().is_some_and(|sound| sound.presentation_id == id)
                        {
                            if late {
                                draining_sound = Some(id);
                            } else {
                                // Check whether un-flushed opening audio held rejected tool syntax
                                // before clearing generic filler so tool_speech_blocked is never lost.
                                if opening_guard.tool_speech.blocked()
                                    || opening_guard.tool_speech.partial()
                                {
                                    discard_tool_speech!();
                                    opening_guard.reset();
                                } else {
                                    let substantive_pre_tool_intro = !timer.trace.tool_speech_blocked
                                        && timer.trace.audio_chunks_pre_tool > 0
                                        && voiced_pre_tool_audio
                                        && !answer.trim().is_empty()
                                        && !is_pre_tool_sound_filler(&answer);
                                    if substantive_pre_tool_intro {
                                        sound_announced_audio = true;
                                    } else {
                                        // Discard un-flushed generic pre-tool filler ("Sure!") so
                                        // it cannot flush post-tool and impersonate the real intro.
                                        opening_guard.reset();
                                    }
                                    // Pause mic uplink immediately once a sole Sound Pack is queued.
                                    // Suppress duplicate post-tool lead-in ONLY when pre-tool speech
                                    // already delivered a substantive sound introduction (never for
                                    // generic filler like "Sure!").
                                    if in_flight_tools.is_empty()
                                        && !session.has_pending_batch_siblings(&[completed.call_id.as_str()])
                                        && !turn_had_non_launch_tool
                                        && !turn_had_non_sound_tool
                                    {
                                        if substantive_pre_tool_intro {
                                            suppress_post_tool_sound_audio = true;
                                        }
                                        let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                    }
                                }
                                pending_sound = Some(id);
                            }
                            voice_sound = Some(id);
                            if !late {
                                timer.mark_first_frame();
                            }
                        } else if !late {
                            // A non-sound tool completed (e.g. compound request): allow confirmation/error speech
                            // regardless of whether the sibling sound finishes before or after it.
                            turn_had_non_sound_tool = true;
                            suppress_post_tool_sound_audio = false;
                        }
                        if !late {
                            if launch_tool_family(&completed.res.tool).is_none() {
                                turn_had_non_launch_tool = true;
                                suppress_post_tool_action_audio = false;
                            } else if is_clean_action_launch(
                                &completed.res.tool,
                                completed.res.ok,
                                &completed.res.output,
                            ) {
                                turn_had_clean_action_launch = true;
                                // If the model already spoke a pre-tool lead-in before launching
                                // a clean action tool (and no data-query tool ran in this turn),
                                // silence duplicate post-tool chatter.
                                if in_flight_tools.is_empty()
                                    && !session.has_pending_batch_siblings(&[completed.call_id.as_str()])
                                    && !turn_had_non_launch_tool
                                    && pending_sound.is_none()
                                    && timer.trace.audio_chunks_pre_tool > 0
                                {
                                    suppress_post_tool_action_audio = true;
                                }
                            } else {
                                // A launch lookup miss, creation notice, or failure still needs a
                                // spoken answer and prevents later clean launches in the same turn
                                // from silencing it.
                                turn_had_non_launch_tool = true;
                                suppress_post_tool_action_audio = false;
                            }
                        }
                        let preserve_resume_on_end =
                            conversation_end_preserves_resume(&completed.res.output)
                                || runtime.ctx.conversation_ended_preserves_resume(turn_id);
                        let is_inactive_canvas_misfire = !late
                            && matches!(
                                completed.res.tool.as_str(),
                                "canvas.interact" | "canvas.close" | "screen.act"
                            )
                            && is_canvas_inactive(&runtime)
                            && !has_sanitized_user_speech(&runtime, &heard)
                            && (!completed.res.ok
                                || completed.res.output.get("was_active")
                                    == Some(&Value::Bool(false))
                                || completed.res.output.pointer("/result/closed/was_active")
                                    == Some(&Value::Bool(false)));
                        if !late {
                            tool_completed_in_turn = true;
                            if completed.res.ok
                                && completed.res.tool != "conversation.end"
                                && !is_inactive_canvas_misfire
                            {
                                    admission.confirm_reading(&heard, &completed.wire_name,
                                        &completed.arguments, &completed.res.output);
                                succeeded_domain_tool_in_turn = true;
                                suppress_post_tool_noise_output = false;
                                if !turn_wake_confirmed && !self_echo_suppressed_in_turn && !opening_guard.suppressed {
                                    let langs = runtime.ctx.locale().spoken_languages;
                                    let rejected = !heard.trim().is_empty()
                                        && quack_agent::sanitize_input_transcript(&heard, &langs).is_none();
                                    let cls = if rejected { TranscriptClass::OutOfHousehold } else { classify_transcript_script(&heard) };
                                    if is_turn_confirmable_for_wake(cls, &answer, true, false) {
                                        confirm_turn_wake_once(
                                            &mut turn_wake_confirmed,
                                            &mut completed_confirmed_turns_in_session,
                                            &completed_confirmed_turns_bg,
                                            &wake_outcome_bg,
                                            &mut timer,
                                        );
                                    }
                                }
                            } else if is_inactive_canvas_misfire
                                && !succeeded_domain_tool_in_turn
                                && in_flight_tools.is_empty()
                            {
                                suppress_post_tool_noise_output = true;
                                pill_bridge.clear();
                            }
                            let outcome = crate::duplex::ToolTurnOutcome::from_invocation(
                                &completed.res.tool,
                                &completed.canonical_args,
                                completed.res.ok,
                                &completed.res.output,
                                presentation_id.is_some(),
                            );
                            turn_tool_outcomes.push(outcome);
                            let home_snapshot = if runtime.ctx.has_home_snapshot() {
                                runtime.ctx.home_entities_cached(Duration::from_secs(86_400))
                            } else {
                                Vec::new()
                            };
                            let (raw_pill_text, pill_ok, undo_action) = build_committed_tool_pill(
                                &completed.res,
                                &completed.canonical_args,
                                completed.previous_home.as_ref(),
                                &home_snapshot,
                                &runtime,
                            );
                            let pill_locale = runtime.ctx.locale();
                            if let Some(resolved) = reply_language.resolve(&heard, &pill_locale) {
                                last_session_reply_lang = Some(resolved.to_string());
                            }
                            let pill_lang = reply_language
                                .resolved()
                                .or(completed.reply_lang.as_deref())
                                .or(last_session_reply_lang.as_deref());
                            let pill_text = localize_committed_pill(&raw_pill_text, pill_lang);
                            let media_playing = {
                                let np = runtime.ctx.music.now_playing();
                                (np.playing && !np.paused)
                                    || matches!(
                                        runtime.ctx.youtube.playback_state().status,
                                        quack_agent::youtube::YouTubeStatus::Playing
                                    )
                                    || crate::ui::webview::youtube_active()
                            };
                            let ack_mode = crate::duplex::classify_voice_ack_for_media(
                                &device_room,
                                &turn_tool_outcomes,
                                &home_snapshot,
                                media_playing,
                            );
                            let stage_silent = completed.res.ok
                                && game_stage::is_silent_stage_led_game_move(
                                    &completed.res.tool,
                                    &completed.res.output,
                                );
                            if completed.res.ok {
                                game_stage::record_voice_game_answer_source(
                                    &runtime,
                                    &completed.res.tool,
                                    &completed.res.output,
                                    &heard,
                                );
                            }
                            let chime_ack = in_flight_tools.is_empty()
                                && ack_mode == crate::duplex::VoiceAckMode::ChimeOnly;
                            let silent_ack = in_flight_tools.is_empty()
                                && (ack_mode == crate::duplex::VoiceAckMode::Silent || stage_silent);
                            let pill_ttl = if crate::core::is_home_app(&runtime.ctx.settings.get().active_app) {
                                // Keep the Home receipt alive across long spoken turns; `finish_receipt`
                                // clamps it to the exact 6 s post-turn window once the turn ends.
                                Duration::from_secs(60)
                            } else if silent_ack {
                                crate::duplex::SILENT_ACK_PILL_TTL
                            } else if chime_ack {
                                Duration::from_millis(2200)
                            } else {
                                Duration::from_secs(6)
                            };
                            if !preserve_resume_on_end && !is_inactive_canvas_misfire && !pill_text.is_empty() {
                                last_turn_pill_text = pill_text.clone();
                                pill_bridge.set_committed(pill_text, pill_ok, undo_action, pill_ttl);
                            }
                            if completed.res.ok
                                && completed.res.tool == "youtube.play"
                                && has_native_youtube_player
                                && !youtube_video_ready_for_terminal_close()
                            {
                                youtube_play_hold_deadline = Some(
                                    tokio::time::Instant::now() + YOUTUBE_PLAY_READY_HOLD_MAX,
                                );
                            }
                            if silent_ack {
                                turn_used_chime_ack = false;
                                turn_started_silent_media_playback |=
                                    completed.res.ok && completed.res.tool == "music.play";
                                suppress_post_tool_chime_audio = true;
                                post_tool_output_suppressed = true;
                                pending_turn_closure =
                                    Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession);
                                if close_on_terminal_turn && in_flight_tools.is_empty() {
                                    silent_ack_fence_bg.arm(turn_started_silent_media_playback);
                                }
                                answer.clear();
                                dialogue(DialogueUpdate::Answer(String::new()));
                            } else if chime_ack {
                                turn_used_chime_ack = true;
                                turn_started_silent_media_playback = false;
                                silent_ack_fence_bg.clear();
                                suppress_post_tool_chime_audio = true;
                                post_tool_output_suppressed = true;
                                pending_turn_closure =
                                    Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession);
                                answer.clear();
                                dialogue(DialogueUpdate::Answer(String::new()));
                                let _ = core_tx.send(CoreEvent::QuackVoiceChimeAck);
                            }
                            if presentation_id.is_some() || chime_ack || silent_ack {
                                let spoken_langs = runtime.ctx.locale().spoken_languages;
                                let safe_heard =
                                    quack_agent::sanitize_input_transcript(&heard, &spoken_langs)
                                        .unwrap_or_default();
                                if safe_heard.trim().is_empty() {
                                    dialogue(DialogueUpdate::Heard(String::new()));
                                }
                            }
                        }
                        if completed.res.ok && completed.res.tool == "sounds.close" {
                            sound_job = None;
                        } else if completed.res.ok && completed.res.tool == "sounds.play"
                            && completed.res.output["status"] == "cache_miss"
                        {
                            let lang = completed.arguments["lang"].as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| runtime.ctx.locale().ui_language);
                            sound_job = PendingSoundJob::from_cache_miss(
                                &completed.res.output,
                                lang,
                                runtime.ctx.settings.get().active_app,
                            );
                        } else if completed.res.ok && completed.res.tool == "sounds.create"
                            && let Some(request) = sound_job.as_mut()
                            && request.apply_creation_result(&completed.arguments, &completed.res.output)
                        {
                            sound_job = None;
                        }
                        if !late {
                            timer.trace.tools.push(runtime.voice_tool_trace(&completed.res, completed.started_ms));
                        }
                        if !cancel_bg.load(Ordering::Acquire)
                            && runtime.ctx.sessions.is_turn_current(turn_id)
                        {
                            if completed.res.ok
                                && completed.res.tool == quack_agent::voice_facade::REQUEST_RESTART_TOOL
                                && !restart_confirmation_requested
                            {
                                restart_confirmation_requested = true;
                                let _ = ui_tx.send(UiCommand::QuackRestartRequested);
                            }
                            let locale = runtime.ctx.locale();
                            if !late
                                && let Some(resolved) = reply_language.resolve(&heard, &locale)
                            {
                                last_session_reply_lang = Some(resolved.to_string());
                            }
                            let lang = if late {
                                completed.reply_lang.as_deref()
                            } else {
                                let fallback_session = if !locale.follow_spoken_language
                                    || locale.spoken_languages.len() <= 1
                                {
                                    last_session_reply_lang.as_deref()
                                } else {
                                    None
                                };
                                reply_language
                                    .resolved()
                                    .or(completed.reply_lang.as_deref())
                                    .or(fallback_session)
                            };
                            set_tool_reply_language(&mut completed.res.output, lang);
                            let flush_immediately = completed.res.tool == "media.stop";
                            let response =
                                shape_tool_response_for_voice(&completed.res.tool, completed.res.output);
                            if pending_sound.is_some() && presentation_id == pending_sound {
                                sound_introduction = response["lead_in"].as_str().unwrap_or_default().to_owned();
                            }
                            pending_tool_responses.push((
                                completed.call_id,
                                completed.wire_name,
                                response,
                            ));
                            finalize_tool_batch!(flush_immediately);
                        }
                        settle_pending_not_addressed_if_ready!();
                        if runtime.ctx.is_conversation_ended(turn_id) {
                            let domain_tool_succeeded = succeeded_domain_tool_in_turn
                                || turn_tool_outcomes.iter().any(|outcome| {
                                    outcome.ok && outcome.canonical_tool != "conversation.end"
                                });
                            if preserve_resume_on_end {
                                preserve_resume_bg.store(true, Ordering::Release);
                                if domain_tool_succeeded {
                                    // A trailing quiet exit must let a real tool's reply drain.
                                    pending_turn_closure = Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession);
                                } else {
                                    not_addressed_closed = true;
                                    abort_playback = true;
                                    pill_bridge.clear();
                                    abort_active_voice_playback(
                                        &mut audio_drain_task,
                                        &mut audio_drain_rx,
                                        &mut audio_feeder,
                                        &stream_bg,
                                    );
                                    break;
                                }
                            } else {
                                let locale = runtime.ctx.locale();
                                reply_language.resolve(&heard, &locale);
                                if !suppress_post_tool_noise_output && !opening_guard.suppressed {
                                    complete_exchange(
                                        &heard, &answer, None, timer.trace.first_audio_ms.is_some(),
                                        audio_feeder.is_some() || audio_drain_rx.is_some(),
                                        !memory_socket_used && memory_request.allows_shared_history(),
                                        false, reply_language.caption_languages(&locale),
                                    );
                                }
                                break;
                            }
                        }
                    }
                    LoopAction::PendingSoundReleaseTimeout => {
                        pending_sound_release_deadline = None;
                        pending_sound_release_cap = None;
                        let side_talk_open =
                            side_talk.is_some_and(|(turn, _)| turn == provider_turn);
                        if in_flight_tools.is_empty()
                            && (side_talk_open
                                || (pending_sound.is_some()
                                    && audio_feeder.is_none()
                                    && audio_drain_rx.is_none()
                                    && stream_bg.lock().unwrap().is_none()))
                        {
                            // A silent provider can omit TurnComplete. Use the regular boundary
                            // to finish this request, release the pack and reset for follow-up.
                            if side_talk_open {
                                ignore_next_stale_side_talk_turn_complete = true;
                                stale_side_talk_tail_fence = true;
                            }
                            voice_event = Some(Ok(Some(VoiceEvent::TurnComplete)));
                        }
                    }
                    LoopAction::ScreenSyncReady => {
                        let _ = post_tool_stray_fence.is_active(Instant::now());
                    }
                    LoopAction::LocalDisplayComplete => {
                        voice_event = Some(Ok(Some(VoiceEvent::TurnComplete)));
                    }
                    LoopAction::Voice(event) => voice_event = Some(event),
                }
                if let Some(mut event) = voice_event {
                    // If the provider left a dismissed side-talk turn open (omitted
                    // `TurnComplete`) and a new user utterance arrives before the 3 s
                    // synthetic completion fires, close the dismissed turn first so its
                    // suppression flags never swallow the new request.
                    let has_speech_words = |text: &str| {
                        quack_agent::sanitize_input_transcript(
                            text,
                            &runtime.ctx.locale().spoken_languages,
                        )
                        .is_some_and(|clean| clean.chars().any(char::is_alphanumeric))
                    };
                    let is_fresh_user_input = matches!(
                        &event,
                        Ok(Some(ev)) if match ev {
                            VoiceEvent::InputSpeechStarted
                            | VoiceEvent::InputDelegated
                            | VoiceEvent::InputLocalLookup => true,
                            VoiceEvent::InputTranscript(text) => has_speech_words(text),
                            VoiceEvent::InputTranscriptComplete(Some(text)) => {
                                has_speech_words(text)
                                    && (finalized_input
                                        || heard.trim().is_empty()
                                        || !text.trim().eq_ignore_ascii_case(heard.trim()))
                            }
                            _ => false,
                        }
                    );
                    if is_fresh_user_input {
                        stale_side_talk_tail_fence = false;
                    }
                    let supersedes_open_side_talk = side_talk_open
                        && in_flight_tools.is_empty()
                        && pending_sound.is_none()
                        && is_fresh_user_input;
                    if supersedes_open_side_talk {
                        if let Ok(Some(stashed)) = event {
                            deferred_voice_event = Some(stashed);
                        }
                        side_talk_superseded_by_speech = true;
                        ignore_next_stale_side_talk_turn_complete = true;
                        pending_sound_release_deadline = None;
                        pending_sound_release_cap = None;
                        event = Ok(Some(VoiceEvent::TurnComplete));
                    }
                    if after_display == AfterDisplay::RetiringReply {
                        let onset = match &event {
                            // A single server frame can finalize the words that opened
                            // the display and then signal their endpoint. Do not bind a
                            // new screen, arm a timeout or queue a reply for that tail.
                            Ok(Some(VoiceEvent::InputSpeechEnded)) => continue,
                            Ok(Some(VoiceEvent::InputSpeechStarted)) => true,
                            Ok(Some(VoiceEvent::InputTranscriptSnapshot(s)
                                | VoiceEvent::InputTranscript(s)
                                | VoiceEvent::InputTranscriptComplete(Some(s)))) =>
                                s.chars().any(char::is_alphanumeric),
                            _ => false,
                        };
                        if onset {
                            // A new onset owns a bounded queue. It does not authorize
                            // output or a tool until this utterance has words.
                            after_display = AfterDisplay::WaitingForWords;
                        }
                    }
                    if matches!(&event, Ok(Some(
                        VoiceEvent::InputSpeechStarted | VoiceEvent::InputTranscript(_)
                        | VoiceEvent::InputTranscriptSnapshot(_) | VoiceEvent::InputTranscriptComplete(_)
                        | VoiceEvent::InputDelegated | VoiceEvent::InputLocalLookup | VoiceEvent::InputSpeechEnded
                    ))) {
                        activity_input.bind(&runtime);
                    }
                    match event {
                        Ok(Some(VoiceEvent::SessionReady)) => {
                            timer.mark_ws_ready();
                            mark_setup_ready();
                        }
                        Ok(Some(VoiceEvent::ResumeToken(tok))) => {
                            mark_setup_ready();
                            if tok.trim().is_empty() {
                                continue;
                            }
                            resume_temporarily_unavailable = false;
                            wedged_signal_bg
                                .store(spurious_pre_output_interrupt, Ordering::Release);
                            if !recognition_transport
                                && !memory_socket_used
                                && !memory_request.used_memory()
                            {
                                runtime
                                    .ctx
                                    .sessions
                                    .set_resume_token_with_language(tok, Some(&turn_lang_key));
                            }
                        }
                        Ok(Some(VoiceEvent::ResumeUnavailable)) => {
                            mark_setup_ready();
                            resume_temporarily_unavailable = true;
                            wedged_signal_bg.store(true, Ordering::Release);
                        }
                        Ok(Some(VoiceEvent::InputTranscriptSnapshot(text))) => {
                            // A complete replacement of the live caption, not an
                            // ASR delta. Keep it out of turn ownership and memory.
                            let langs = runtime.ctx.locale().spoken_languages;
                            let clean = quack_agent::sanitize_input_transcript(&text, &langs)
                                .unwrap_or_default();
                            if !clean.trim().is_empty() {
                                saw_live_snapshot_words = true;
                                if post_eos_response_deadline.is_some() {
                                    arm_or_slide_post_eos_deadline(
                                        &mut post_eos_response_deadline,
                                        &mut post_eos_deadline_cap,
                                        tokio::time::Instant::now(),
                                        session.post_eos_response_timeout(),
                                        true,
                                    );
                                }
                            }
                            prefetcher.on_partial_transcript(&clean, Instant::now());
                            prefetch_deadline = Some(tokio::time::Instant::now()
                                + super::prefetch::PREFETCH_DEBOUNCE);
                            dialogue(DialogueUpdate::Heard(clean));
                        }
                        Ok(Some(VoiceEvent::InputTranscript(delta))) => {
                            admission.observe_words(&delta);
                            if matches!(admission, Admission::Noise | Admission::Aside)
                                && delta.chars().any(char::is_alphanumeric)
                            {
                                pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                                admission = Admission::Pending;
                                native_revision_until = None;
                                native_revision_cap = None;
                                last_input_transcript_at = None;
                            }
                            let spoken_langs = runtime.ctx.locale().spoken_languages;
                            let delta_safe =
                                quack_agent::sanitize_input_transcript(&delta, &spoken_langs)
                                    .unwrap_or_default();
                            if post_eos_response_deadline.is_some()
                                && (saw_user_input_transcript
                                    || saw_live_snapshot_words
                                    || !delta_safe.trim().is_empty())
                            {
                                arm_or_slide_post_eos_deadline(
                                    &mut post_eos_response_deadline,
                                    &mut post_eos_deadline_cap,
                                    tokio::time::Instant::now(),
                                    session.post_eos_response_timeout(),
                                    true,
                                );
                            }
                            let trailing_same_utterance = !silent_ack_uttr_finalized
                                && (media_stop_succeeded_turn == Some(provider_turn)
                                    || silent_ack_request_end.is_some());
                            if !trailing_same_utterance
                                && silent_ack_fence_bg.should_ignore_uncorroborated_transcript()
                            {
                                continue;
                            }
                            if memory_socket_used && finalized_input {
                                abort_playback = true;
                                break;
                            }
                            if (finalized_input || audio_drain_rx.is_some() || turn_complete_pending)
                                && memory_request.enabled()
                            {
                                capture_bg.lock().unwrap().cancel();
                            }
                            if (!thinking_notified && !speaking_notified)
                                || audio_drain_rx.is_some() || turn_complete_pending
                            {
                                sound_job = None;
                            }
                            mark_setup_ready();
                            append_live_caption(&mut heard, &delta);
                            if trailing_same_utterance {
                                silent_ack_request_end = Some(heard.len());
                            }
                            let echo_window_active = speaking_notified
                                || audio_drain_rx.is_some()
                                || audio_feeder.is_some()
                                || last_assistant_playback_ended_at
                                    .is_some_and(|ended| ended.elapsed() <= SELF_ECHO_TAIL_WINDOW);
                            if echo_window_active && !last_assistant_output.is_empty() {
                                let ratio =
                                    compute_self_echo_ratio(&last_assistant_output, &heard);
                                if ratio > turn_self_echo_ratio {
                                    turn_self_echo_ratio = ratio;
                                }
                                if ratio >= SELF_ECHO_SUPPRESS_THRESHOLD {
                                    if !self_echo_suppressed_in_turn {
                                        log::warn!(
                                            event = "quack_voice_self_echo_suppressed",
                                            turn_id = turn_id,
                                            provider_turn = provider_turn,
                                            self_echo_ratio = ratio as f64;
                                            "Suppressed verbatim self-echo input transcript (ratio={ratio:.2})"
                                        );
                                    }
                                    self_echo_suppressed_in_turn = true;
                                    post_eos_response_deadline = None;
                                    post_eos_deadline_cap = None;
                                    native_revision_until = None;
                                    native_revision_cap = None;
                                    last_input_transcript_at = None;
                                    saw_user_input_transcript = false;
                                    saw_live_snapshot_words = false;
                                    saw_input_transcript_bg.store(false, Ordering::Release);
                                    opening_guard.suppress_as_meta_asr();
                                    answer.clear();
                                    dialogue(DialogueUpdate::Heard(String::new()));
                                    dialogue(DialogueUpdate::Answer(String::new()));
                                    continue;
                                }
                            }
                            if !delta.trim().is_empty() && !self_echo_suppressed_in_turn {
                                let now = tokio::time::Instant::now();
                                last_input_transcript_at = Some(now);
                                if !finalized_input
                                    && let (Some(until), Some(cap)) =
                                        (native_revision_until, native_revision_cap)
                                {
                                    native_revision_until =
                                        Some(slide_native_revision_deadline(until, cap, now));
                                }
                            }
                            prefetcher.on_partial_transcript(&heard, Instant::now());
                            prefetch_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(160));

                            let safe_heard =
                                quack_agent::sanitize_input_transcript(&heard, &spoken_langs)
                                    .unwrap_or_default();
                            if (!delta_safe.trim().is_empty() || !safe_heard.trim().is_empty())
                                && !self_echo_suppressed_in_turn
                            {
                                if !finalized_input && pending_recognition.started.is_some() {
                                    pending_recognition.note_partial_words();
                                }
                                let first_user_speech = !saw_user_input_transcript;
                                if !delta_safe.trim().is_empty() || first_user_speech {
                                    saw_user_input_transcript = true;
                                    saw_input_transcript_bg.store(true, Ordering::Release);
                                    barge_in_fence_until_input = false;
                                    if !trailing_same_utterance {
                                        user_utterance_gen = user_utterance_gen.wrapping_add(1);
                                        canvas_show_gen = None;
                                        tool_loop_guard.clear_media_stop_dedupe();
                                        media_stop_succeeded_turn = None;
                                        youtube_play_hold_deadline = None;
                                        silent_ack_fence_bg.clear();
                                        silent_ack_close_deadline = None;
                                        silent_ack_request_end = None;
                                    } else {
                                        silent_ack_request_end = Some(heard.len());
                                    }
                                    post_tool_stray_fence.lift();
                                    if !voice_sound_owning_speaker(
                                        &runtime,
                                        pending_sound,
                                        draining_sound,
                                        &sound_boundary,
                                        voice_sound,
                                    ) {
                                        sound_post_turn_fence = false;
                                    }
                                    let _ = core_tx.send(CoreEvent::QuackVoiceUserActivity);
                                }
                            }
                            dialogue(DialogueUpdate::Heard(safe_heard));
                        }
                        Ok(Some(VoiceEvent::InputSpeechStarted)) => {
                            if canvas_show_gen.is_some()
                                || media_stop_succeeded_turn == Some(provider_turn)
                            {
                                user_utterance_gen = user_utterance_gen.wrapping_add(1);
                                silent_ack_uttr_finalized = true;
                                canvas_show_gen = None;
                                tool_loop_guard.clear_media_stop_dedupe();
                            }
                            if runtime.ctx.sessions.is_turn_current(turn_id)
                                && !turn_complete_pending
                            {
                                if thinking_from_provisional_eos
                                    && thinking_notified
                                    && !speaking_notified
                                    && !provider_responded_in_turn
                                    && in_flight_tools.is_empty()
                                    && !tool_completed_in_turn
                                    && audio_drain_rx.is_none()
                                    && pending_sound.is_none()
                                    && draining_sound.is_none()
                                    && silent_ack_close_deadline.is_none()
                                    && !post_tool_output_suppressed
                                {
                                    thinking_notified = false;
                                    thinking_from_provisional_eos = false;
                                    post_eos_response_deadline = None;
                                    post_eos_deadline_cap = None;
                                    {
                                        let _fence = outbound_fence_bg.lock().unwrap();
                                        local_eos_armed_gen_bg.store(0, Ordering::Release);
                                        server_input_ended.store(false, Ordering::Release);
                                    }
                                    timer.retract_provisional_eos();
                                    let _ = core_tx.send(CoreEvent::QuackVoiceSpeechResumed);
                                } else if !thinking_notified
                                    && !speaking_notified
                                    && !voice_sound_owning_speaker(
                                        &runtime,
                                        pending_sound,
                                        draining_sound,
                                        &sound_boundary,
                                        voice_sound,
                                    )
                                {
                                    let _ = core_tx.send(CoreEvent::QuackVoiceUserActivity);
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::InputSpeechEnded)) => {
                            // Always revoke any armed local-EOS generation on server speech end
                            // (including Noise/Aside early returns) so a deferred cold-connect
                            // commit can never later fire onto a resumed speech segment.
                            {
                                let _fence = outbound_fence_bg.lock().unwrap();
                                local_eos_armed_gen_bg.store(0, Ordering::Release);
                            }
                            if matches!(admission, Admission::Noise | Admission::Aside) {
                                // Grok can finalize ASR before it signals the endpoint.
                                continue;
                            }
                            local_barge_in_suppress_output = false;
                            if runtime.ctx.sessions.is_turn_current(turn_id)
                                && !turn_complete_pending
                            {
                                note_server_input_ended();
                                post_tool_stray_fence.lift();
                                if !voice_sound_owning_speaker(
                                    &runtime,
                                    pending_sound,
                                    draining_sound,
                                    &sound_boundary,
                                    voice_sound,
                                ) {
                                    sound_post_turn_fence = false;
                                }
                                stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                                timer.mark_server_vad_eos();
                                if audio_drain_rx.is_some() {
                                    next_input_complete = true;
                                } else if !thinking_notified
                                    && !speaking_notified
                                    && silent_ack_close_deadline.is_none()
                                    && !post_tool_output_suppressed
                                {
                                    thinking_notified = true;
                                    thinking_from_provisional_eos = true;
                                    begin_current_turn_barge_in_window();
                                    let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                                }
                                if !provider_responded_in_turn
                                    && !succeeded_domain_tool_in_turn
                                    && in_flight_tools.is_empty()
                                {
                                    arm_or_slide_post_eos_deadline(
                                        &mut post_eos_response_deadline,
                                        &mut post_eos_deadline_cap,
                                        tokio::time::Instant::now(),
                                        session.post_eos_response_timeout(),
                                        saw_user_input_transcript
                                            || saw_live_snapshot_words
                                            || session.transcribes_after_speech_end(),
                                    );
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::InputLocalLookup)) => {
                            if admission == Admission::Pending && saw_user_input_transcript
                                && !self_echo_suppressed_in_turn && !finalized_input
                                && pending_recognition.events.is_empty()
                                && !activity_input.waits_for_answer() && !word_game.awaiting_cue()
                            {
                                admission = Admission::local_lookup(&heard, &runtime.ctx.locale().spoken_languages,
                                    provider_turn > 0, asked_a_question);
                                if admission == Admission::LocalLookup {
                                    timer.trace.local_lookup_ms = Some(timer.elapsed_ms());
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::InputDelegated)) => {
                            if !self_echo_suppressed_in_turn && !finalized_input
                                && !matches!(admission, Admission::Noise | Admission::Aside)
                            {
                                admission = Admission::delegated_prefix(&heard, &runtime.ctx.locale().spoken_languages,
                                    provider_turn > 0, asked_a_question);
                                // A native handoff can land mid-correction. Keep proposed
                                // effects behind the final ASR for one bounded revision
                                // window. Explicit handoffs without ASR stay immediate.
                                if admission == Admission::NativeRequest
                                    && quack_agent::voice::spoken::may_be_revised(&heard)
                                    && native_revision_until.is_none()
                                {
                                    let now = tokio::time::Instant::now();
                                    native_revision_until = compute_native_revision_deadline(
                                        now,
                                        last_input_transcript_at,
                                    );
                                    native_revision_cap = native_revision_until.map(|_| {
                                        now + Duration::from_millis(
                                            quack_agent::voice::spoken::REVISION_WAIT_MS * 2,
                                        )
                                    });
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::InputTranscriptRevised(transcript))) => {
                            // Same-`item_id` in-place ASR revision (extension or morphological
                            // correction of the already-delivered utterance): update ONLY the
                            // heard transcript, live caption, and trace without cancelling
                            // personal voice memory capture or aborting active playback.
                            if !self_echo_suppressed_in_turn && !transcript.trim().is_empty() {
                                heard.clear();
                                append_live_caption(&mut heard, &transcript);
                                let spoken_langs = runtime.ctx.locale().spoken_languages;
                                let safe_heard =
                                    quack_agent::sanitize_input_transcript(&heard, &spoken_langs)
                                        .unwrap_or_default();
                                if !safe_heard.trim().is_empty() {
                                    saw_user_input_transcript = true;
                                    saw_input_transcript_bg.store(true, Ordering::Release);
                                    dialogue(DialogueUpdate::Heard(safe_heard));
                                }
                            }
                        }
                        Ok(Some(VoiceEvent::InputTranscriptComplete(transcript))) => {
                            if session.requires_transcribed_input()
                                && (sound_handoff || (admission.allows_reply() && finalized_input
                                    && (pending_sound.is_some() || provider_responded_in_turn
                                        || !in_flight_tools.is_empty() || tool_completed_in_turn)))
                                && !admit(transcript.as_deref().unwrap_or_default(),
                                    &runtime.ctx.locale().spoken_languages, true, false, false).allows_reply()
                            {
                                // A non-lexical tail cannot replace an already
                                // executing request or abort a confirmed clip.
                                // Never transfer a speaker identity across it.
                                if memory_request.enabled() {
                                    capture_bg.lock().unwrap().cancel();
                                }
                                log::debug!(event = "quack_voice_unaddressed_tail",
                                    sound_handoff = sound_handoff;
                                    "Ignored non-directed speech during an active response");
                                continue;
                            }
                            if matches!(admission, Admission::Noise | Admission::Aside) {
                                if !transcript.as_deref().is_some_and(|s| s.chars().any(char::is_alphanumeric)) {
                                    continue;
                                }
                                pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                                admission = Admission::Pending;
                                native_revision_until = None;
                                native_revision_cap = None;
                                last_input_transcript_at = None;
                            }
                            local_barge_in_suppress_output = false;
                            if memory_socket_used && finalized_input {
                                abort_playback = true;
                                break;
                            }
                            if finalized_input && memory_request.enabled() {
                                // A second finalized transcript on the same turn cannot inherit
                                // the earlier speaker's sealed biometric embedding.
                                capture_bg.lock().unwrap().cancel();
                            } else {
                                capture_bg.lock().unwrap().seal_at_input_final(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                );
                            }
                            if (!thinking_notified && !speaking_notified)
                                || audio_drain_rx.is_some() || turn_complete_pending
                            {
                                sound_job = None;
                            }
                            mark_setup_ready();
                            let trailing_complete = !silent_ack_uttr_finalized
                                && (media_stop_succeeded_turn == Some(provider_turn)
                                    || silent_ack_request_end.is_some());
                            if !trailing_complete
                                && silent_ack_fence_bg.should_ignore_uncorroborated_transcript()
                            {
                                continue;
                            }
                            // A blank final may follow a valid streaming transcript. Keep only
                            // this turn's words, which are cleared on turn rotation or interrupt.
                            if let Some(transcript) = transcript.filter(|s| !s.trim().is_empty()) {
                                heard.clear();
                                append_live_caption(&mut heard, &transcript);
                            } else if trailing_complete {
                                silent_ack_uttr_finalized = true;
                            }
                            let echo_window_active = speaking_notified
                                || audio_drain_rx.is_some()
                                || audio_feeder.is_some()
                                || last_assistant_playback_ended_at
                                    .is_some_and(|ended| ended.elapsed() <= SELF_ECHO_TAIL_WINDOW);
                            if echo_window_active
                                && !last_assistant_output.is_empty()
                                && !heard.trim().is_empty()
                            {
                                let ratio =
                                    compute_self_echo_ratio(&last_assistant_output, &heard);
                                if ratio > turn_self_echo_ratio {
                                    turn_self_echo_ratio = ratio;
                                }
                                if ratio >= SELF_ECHO_SUPPRESS_THRESHOLD {
                                    if !self_echo_suppressed_in_turn {
                                        log::warn!(
                                            event = "quack_voice_self_echo_suppressed",
                                            turn_id = turn_id,
                                            provider_turn = provider_turn,
                                            self_echo_ratio = ratio as f64;
                                            "Suppressed verbatim self-echo finalized transcript (ratio={ratio:.2})"
                                        );
                                    }
                                    self_echo_suppressed_in_turn = true;
                                    post_eos_response_deadline = None;
                                    post_eos_deadline_cap = None;
                                    native_revision_until = None;
                                    native_revision_cap = None;
                                    last_input_transcript_at = None;
                                    saw_user_input_transcript = false;
                                    saw_live_snapshot_words = false;
                                    saw_input_transcript_bg.store(false, Ordering::Release);
                                    opening_guard.suppress_as_meta_asr();
                                    answer.clear();
                                    dialogue(DialogueUpdate::Heard(String::new()));
                                    dialogue(DialogueUpdate::Answer(String::new()));
                                } else if self_echo_suppressed_in_turn {
                                    self_echo_suppressed_in_turn = false;
                                }
                            } else if self_echo_suppressed_in_turn && !heard.trim().is_empty() {
                                self_echo_suppressed_in_turn = false;
                            }
                            if !self_echo_suppressed_in_turn && !heard.is_empty() {
                                let spoken_langs = runtime.ctx.locale().spoken_languages;
                                let safe_heard =
                                    quack_agent::sanitize_input_transcript(&heard, &spoken_langs)
                                        .unwrap_or_default();
                                if safe_heard.trim().is_empty() {
                                    saw_user_input_transcript = false;
                                    saw_input_transcript_bg.store(false, Ordering::Release);
                                } else {
                                    saw_user_input_transcript = true;
                                    saw_input_transcript_bg.store(true, Ordering::Release);
                                    barge_in_fence_until_input = false;
                                    if trailing_complete {
                                        silent_ack_uttr_finalized = true;
                                        silent_ack_request_end = Some(heard.len());
                                        if succeeded_domain_tool_in_turn && !turn_wake_confirmed && !opening_guard.suppressed
                                            && is_turn_confirmable_for_wake(classify_transcript_script(&safe_heard), &answer, true, false)
                                        {
                                            confirm_turn_wake_once(
                                                &mut turn_wake_confirmed,
                                                &mut completed_confirmed_turns_in_session,
                                                &completed_confirmed_turns_bg,
                                                &wake_outcome_bg,
                                                &mut timer,
                                            );
                                        }
                                    } else {
                                        user_utterance_gen = user_utterance_gen.wrapping_add(1);
                                        canvas_show_gen = None;
                                        tool_loop_guard.clear_media_stop_dedupe();
                                        media_stop_succeeded_turn = None;
                                        youtube_play_hold_deadline = None;
                                        silent_ack_fence_bg.clear();
                                        silent_ack_close_deadline = None;
                                        silent_ack_request_end = None;
                                    }
                                    post_tool_stray_fence.lift();
                                    if !voice_sound_owning_speaker(
                                        &runtime,
                                        pending_sound,
                                        draining_sound,
                                        &sound_boundary,
                                        voice_sound,
                                    ) {
                                        sound_post_turn_fence = false;
                                    }
                                }
                                dialogue(DialogueUpdate::Heard(safe_heard));
                            }
                            finalized_input = true;
                            prefetch_deadline = None;
                            activity_input.bind(&runtime);
                            if session.requires_transcribed_input() || activity_input.waits_for_answer()
                                || after_display == AfterDisplay::WaitingForWords
                                || word_game.awaiting_cue() || quack_agent::voice::spoken::WordGame::setup_prefix(&heard)
                            {
                                admission = if activity_input.presented()
                                    && game_stage::is_parent_game_coaching(&heard)
                                {
                                    Admission::Aside
                                } else {
                                    admit(&heard, &runtime.ctx.locale().spoken_languages,
                                        provider_turn > 0, asked_a_question,
                                        admission == Admission::NativeRequest && !self_echo_suppressed_in_turn)
                                };
                                if !admission.allows_reply() {
                                    pending_recognition.partial_words = false;
                                    memory_request.cancel();
                                    if admission != Admission::Pending || post_eos_response_deadline.is_some() {
                                        // Silent compliance is valid. Retire the whole
                                        // rejected utterance, including any held tools,
                                        // before accepting new words on this socket.
                                        if admission == Admission::Pending {
                                            admission = Admission::Noise;
                                        }
                                        pending_recognition.started.get_or_insert_with(tokio::time::Instant::now);
                                        post_eos_response_deadline = None;
                                        post_eos_deadline_cap = None;
                                        if thinking_from_provisional_eos && thinking_notified && !speaking_notified {
                                            thinking_notified = false;
                                            thinking_from_provisional_eos = false;
                                            {
                                                let _fence = outbound_fence_bg.lock().unwrap();
                                                server_input_ended.store(false, Ordering::Release);
                                            }
                                            timer.retract_provisional_eos();
                                            let _ = core_tx.send(CoreEvent::QuackVoiceSpeechResumed);
                                        }
                                        // An aside has no claim on a subsequent answer,
                                        // even if touch advances the game in between.
                                        activity_input = Default::default();
                                        finalized_input = false;
                                        native_revision_until = None;
                                        native_revision_cap = None;
                                        last_input_transcript_at = None;
                                        heard.clear();
                                        saw_user_input_transcript = false;
                                        saw_live_snapshot_words = false;
                                        saw_input_transcript_bg.store(false, Ordering::Release);
                                        dialogue(DialogueUpdate::Heard(String::new()));
                                    }
                                    continue;
                                }
                            }
                            if self_echo_suppressed_in_turn {
                                memory_request.cancel();
                                continue;
                            }
                            if post_eos_response_deadline.is_some()
                                && (saw_user_input_transcript || saw_live_snapshot_words)
                            {
                                arm_or_slide_post_eos_deadline(
                                    &mut post_eos_response_deadline,
                                    &mut post_eos_deadline_cap,
                                    tokio::time::Instant::now(),
                                    session.post_eos_response_timeout(),
                                    true,
                                );
                            }
                            if saw_user_input_transcript {
                                word_game_before_turn.get_or_insert_with(|| word_game.clone());
                                word_game.observe(&heard);
                            }
                            memory_request.set_final_input(&heard);
                            let draining_previous =
                                audio_drain_rx.is_some() || turn_complete_pending;
                            if saw_user_input_transcript && !word_game.protects(&heard)
                                && !tool_completed_in_turn && in_flight_tools.is_empty()
                                && (!speaking_notified || draining_previous) && audio_feeder.is_none()
                                && !cancel_bg.load(Ordering::Acquire)
                                && runtime.ctx.sessions.is_turn_current(turn_id)
                                && let Some(proposal) = activity_input.resolve(&runtime, &heard)
                            {
                                let started = timer.elapsed_ms();
                                timer.mark_tool_call();
                                let res = runtime.invoke_for_voice(
                                    &memory_request, proposal.tool, proposal.args.clone(),
                                ).await;
                                timer.mark_tool_done();
                                timer.trace.tools.push(runtime.voice_tool_trace(&res, started));
                                log::info!(event = "quack_voice_activity", tool = proposal.tool,
                                    ok = res.ok, elapsed_ms = res.duration_ms;
                                    "Resolved a spoken display action");
                                if res.ok && res.output["status"] != "stale_round" {
                                    ui_dirty.mark();
                                    if draining_previous {
                                        abort_active_voice_playback(
                                            &mut audio_drain_task,
                                            &mut audio_drain_rx,
                                            &mut audio_feeder,
                                            &stream_bg,
                                        );
                                        turn_complete_pending = false;
                                        next_input_complete = false;
                                        dialogue(DialogueUpdate::PlaybackSettled);
                                        if let Some(id) = draining_sound.take() {
                                            runtime.ctx.sounds.stop_audio_for_presentation(id);
                                        }
                                    }
                                    // The display owns the result, including any later failure.
                                    // Retire speculative model speech and duplicate calls.
                                    pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                                    if !matches!(tokio::time::timeout(
                                        Duration::from_millis(500), session.interrupt()
                                    ).await, Ok(Ok(()))) {
                                        log::warn!(event = "quack_voice_activity_interrupt_failed";
                                            "Closing the voice stream after a confirmed display action");
                                        break;
                                    }
                                    game_stage::record_voice_game_answer_source(
                                        &runtime,
                                        &res.tool,
                                        &res.output,
                                        &heard,
                                    );
                                    turn_tool_outcomes.push(crate::duplex::ToolTurnOutcome::from_invocation(
                                        &res.tool, &proposal.args, true, &res.output, false,
                                    ));
                                    provider_responded_in_turn = true;
                                    succeeded_domain_tool_in_turn = true;
                                    // The screen and its cue complete the action. This
                                    // is never an unanswered query authorizing speech
                                    // without a transcript on the next question.
                                    turn_had_clean_action_launch = true;
                                    tool_completed_in_turn = true;
                                    silent_tool_turn_complete_skipped = true;
                                    post_eos_response_deadline = None;
                                    post_eos_deadline_cap = None;
                                    activity_completed_locally = true;
                                    pending_interrupted_turn_complete = false;
                                    prefetcher.reset();
                                    continue;
                                }
                            }
                            prefetcher.on_transcript_complete(&heard);
                        }
                        Ok(Some(event)) if event.spoken_caption_delta().is_some() => {
                            ignore_next_stale_side_talk_turn_complete = false;
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            if !finalized_input {
                                capture_bg.lock().unwrap().seal_before_input_final(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                );
                            }
                            mark_setup_ready();
                            if !runtime.ctx.sessions.is_turn_current(turn_id)
                                || local_barge_in_suppress_output
                            {
                                continue;
                            }
                            let local_speech_or_eos_seen =
                                has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                            let evidence = FollowupTurnPromptEvidence {
                                is_followup_turn:
                                    timer.trace.trigger.as_deref() == Some("followup"),
                                saw_user_input_transcript,
                                local_speech_or_eos_seen,
                                server_vad_eos_seen: timer.trace.server_vad_eos_ms.is_some(),
                                proactive_prompt_sent: proactive_prompt_sent_in_turn,
                                awaiting_unvoiced_tool_rotation_reply,
                                tool_activity_in_turn: !in_flight_tools.is_empty()
                                    || tool_completed_in_turn
                                    || succeeded_domain_tool_in_turn,
                                next_input_complete,
                            };
                            let sound_fenced = sound_post_turn_fence && !saw_user_input_transcript;
                            let stray_fenced = !evidence.has_prompt_or_speech_evidence()
                                && post_tool_stray_fence.is_active(Instant::now());
                            let unprompted_followup =
                                should_suppress_unprompted_followup_output(evidence);
                            if finishing_reply {
                                mute_repeated_reply!();
                                // Words after a finished sentence are a second telling, however soon.
                                if answer.trim_end().ends_with(['.', '!', '?', '…']) {
                                    finishing_reply = false;
                                    suppress_post_tool_sound_audio = true;
                                }
                            }
                            let hard_suppressed = suppress_post_tool_sound_audio
                                || suppress_post_tool_action_audio
                                || suppress_post_tool_chime_audio
                                || suppress_post_tool_noise_output
                                || self_echo_suppressed_in_turn
                                || sound_fenced;
                            let deferred_unprompted = stray_fenced || unprompted_followup;
                            if hard_suppressed || deferred_unprompted {
                                if unprompted_followup && !unprompted_followup_logged_in_turn {
                                    unprompted_followup_logged_in_turn = true;
                                    log::info!(
                                        event = "unprompted_followup_suppressed",
                                        turn_id = turn_id,
                                        provider_turn = provider_turn,
                                        elapsed_ms = timer.elapsed_ms(),
                                        sound_fenced = sound_fenced,
                                        stray_fenced = stray_fenced;
                                        "Suppressed unprompted phantom audio on silent followup turn"
                                    );
                                }
                                // Never latch permanent meta-ASR suppression on deferred
                                // unprompted/stray checks: same-frame or in-window InputTranscript
                                // / InputSpeechEnded may still arrive and unlock buffered audio.
                                if hard_suppressed {
                                    opening_guard.suppress_as_meta_asr();
                                }
                                post_tool_output_suppressed = true;
                                if suppress_post_tool_sound_audio
                                    || suppress_post_tool_action_audio
                                    || sound_fenced
                                    || stray_fenced
                                    || unprompted_followup
                                {
                                    timer.trace.duplicate_leadin_suppressed = true;
                                }
                                if suppress_post_tool_chime_audio
                                    || suppress_post_tool_noise_output
                                    || self_echo_suppressed_in_turn
                                    || unprompted_followup
                                {
                                    answer.clear();
                                    dialogue(DialogueUpdate::Answer(String::new()));
                                }
                                continue;
                            }
                            if !pending_not_addressed_calls.is_empty()
                                && !succeeded_domain_tool_in_turn
                            {
                                if pending_not_addressed_captions.len() < 32 {
                                    pending_not_addressed_captions.push(
                                        event.spoken_caption_delta().unwrap().to_string(),
                                    );
                                }
                                continue;
                            }
                            pending_interrupted_turn_complete = false;
                            if saw_user_input_transcript
                                || local_barge_in_generation != Some(provider_turn)
                            {
                                local_barge_in_generation = None;
                            }
                            let delta = event.spoken_caption_delta().unwrap();
                            let locale = runtime.ctx.locale();
                            if let Some(resolved) = reply_language.resolve(&heard, &locale) {
                                last_session_reply_lang = Some(resolved.to_string());
                            }
                            let caption_languages = reply_language.caption_languages(&locale);
                            let flushed_opening_pcm = opening_guard.on_output_transcript(
                                delta,
                                session.take_suppressed_meta_asr_output(),
                                caption_languages,
                            );
                            if opening_guard.tool_speech.blocked() {
                                discard_tool_speech!();
                                continue;
                            }
                            if opening_guard.suppressed {
                                if quack_agent::voice::sanitize_transcript_text(&answer).is_empty() {
                                    answer.clear();
                                    dialogue(DialogueUpdate::Answer(String::new()));
                                }
                                continue;
                            }
                            append_live_caption(&mut answer, delta);
                            if opening_guard.tool_speech.partial() {
                                continue;
                            }
                            let safe_live = quack_agent::asr_filter::sanitize_output_caption_for_locale(
                                &answer,
                                caption_languages,
                            )
                            .unwrap_or_default();
                            if safe_live.trim().is_empty()
                                || (!opening_guard.released
                                    && quack_agent::voice::is_meta_asr_partial_prefix(&safe_live))
                            {
                                continue;
                            }
                            provider_responded_in_turn = true;
                            thinking_from_provisional_eos = false;
                            if tool_completed_in_turn {
                                saw_post_tool_caption = true;
                            }
                            if pending_sound.is_some()
                                && let Some(existing) = pending_sound_release_deadline
                            {
                                let now = tokio::time::Instant::now();
                                let cap = pending_sound_release_cap
                                    .unwrap_or_else(|| now + Duration::from_millis(5_000));
                                pending_sound_release_deadline =
                                    Some(existing.max(now + Duration::from_millis(2_500)).min(cap));
                            }
                            if audio_drain_rx.is_some() || turn_complete_pending {
                                next_input_complete = true;
                                stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                                if timer.trace.local_vad_eos_ms.is_none() {
                                    stamp_end_of_speech_once(&mut timer);
                                }
                            } else if !thinking_notified && !speaking_notified {
                                thinking_notified = true;
                                note_server_input_ended();
                                stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                                if timer.trace.local_vad_eos_ms.is_none() {
                                    stamp_end_of_speech_once(&mut timer);
                                }
                                begin_current_turn_barge_in_window();
                                let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                            }
                            dialogue(DialogueUpdate::Answer(safe_live));
                            if let Some(flushed) = flushed_opening_pcm {
                                pending_sound_release_deadline = None;
                                pending_sound_release_cap = None;
                                play_reply_pcm!(flushed);
                            }
                        }
                        Ok(Some(VoiceEvent::AudioPcm24k(bytes))) => {
                            ignore_next_stale_side_talk_turn_complete = false;
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            if !finalized_input {
                                capture_bg.lock().unwrap().seal_before_input_final(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                );
                            }
                            mark_setup_ready();
                            if cancel_bg.load(Ordering::Acquire)
                                || !runtime.ctx.sessions.is_turn_current(turn_id)
                                || local_barge_in_suppress_output
                            {
                                runtime.ctx.traces.record_dropped_stale_audio(1);
                                continue;
                            }
                            let local_speech_or_eos_seen =
                                has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                            let evidence = FollowupTurnPromptEvidence {
                                is_followup_turn:
                                    timer.trace.trigger.as_deref() == Some("followup"),
                                saw_user_input_transcript,
                                local_speech_or_eos_seen,
                                server_vad_eos_seen: timer.trace.server_vad_eos_ms.is_some(),
                                proactive_prompt_sent: proactive_prompt_sent_in_turn,
                                awaiting_unvoiced_tool_rotation_reply,
                                tool_activity_in_turn: !in_flight_tools.is_empty()
                                    || tool_completed_in_turn
                                    || succeeded_domain_tool_in_turn,
                                next_input_complete,
                            };
                            let sound_fenced = sound_post_turn_fence && !saw_user_input_transcript;
                            let stray_fenced = !evidence.has_prompt_or_speech_evidence()
                                && post_tool_stray_fence.is_active(Instant::now());
                            let unprompted_followup =
                                should_suppress_unprompted_followup_output(evidence);
                            if finishing_reply {
                                mute_repeated_reply!();
                            }
                            let hard_suppressed = suppress_post_tool_sound_audio
                                || suppress_post_tool_action_audio
                                || suppress_post_tool_chime_audio
                                || suppress_post_tool_noise_output
                                || self_echo_suppressed_in_turn
                                || sound_fenced;
                            let deferred_unprompted = stray_fenced || unprompted_followup;
                            if hard_suppressed {
                                let dropped = opening_guard.buffered_chunks.saturating_add(1);
                                opening_guard.suppress_as_meta_asr();
                                post_tool_output_suppressed = true;
                                timer.trace.suppressed_audio_chunks = timer
                                    .trace
                                    .suppressed_audio_chunks
                                    .saturating_add(dropped);
                                if suppress_post_tool_sound_audio
                                    || suppress_post_tool_action_audio
                                    || sound_fenced
                                {
                                    timer.trace.duplicate_leadin_suppressed = true;
                                }
                                continue;
                            }
                            if !pending_not_addressed_calls.is_empty()
                                && !succeeded_domain_tool_in_turn
                            {
                                if pending_not_addressed_audio.len() < 32 {
                                    pending_not_addressed_audio.push(bytes);
                                }
                                continue;
                            }
                            pending_interrupted_turn_complete = false;
                            if saw_user_input_transcript
                                || local_barge_in_generation != Some(provider_turn)
                            {
                                local_barge_in_generation = None;
                            }
                            if opening_guard.tool_speech.blocked() {
                                timer.trace.suppressed_audio_chunks =
                                    timer.trace.suppressed_audio_chunks.saturating_add(1);
                                continue;
                            }
                            if !bytes.is_empty()
                                && count_consecutive_zero_pcm_bytes(
                                    &mut consecutive_zero_pcm_bytes,
                                    &bytes,
                                ) > PCM24K_ZERO_DROPOUT_BYTES
                            {
                                log::warn!(
                                    event = "quack_voice_pcm24k_zero_dropout",
                                    turn_id = turn_id,
                                    consecutive_zero_bytes = consecutive_zero_pcm_bytes;
                                    "Detected >1.5 s mid-turn digital-zero PCM24k dropout; aborting and recovering"
                                );
                                pcm24k_zero_dropout_triggered = true;
                                pcm24k_zero_dropout_bg.store(true, Ordering::Release);
                                timer.trace.error_kind = Some("pcm24k_zero_dropout".to_string());
                                outcome_ok = false;
                                abort_playback = true;
                                opening_guard.reset();
                                abort_active_voice_playback(
                                    &mut audio_drain_task,
                                    &mut audio_drain_rx,
                                    &mut audio_feeder,
                                    &stream_bg,
                                );
                                break;
                            }
                            let Some(ready_bytes) = opening_guard
                                .on_pcm(bytes, session.take_suppressed_meta_asr_output())
                            else {
                                if opening_guard.tool_speech.blocked() {
                                    discard_tool_speech!();
                                }
                                continue;
                            };
                            if deferred_unprompted {
                                // Only drop once opening_guard releases (buffer full / already
                                // released) and STILL never latch permanent suppression: a late
                                // InputTranscript or InputSpeechEnded can still unlock the turn.
                                let dropped = opening_guard.last_released_chunks.max(1);
                                if unprompted_followup && !unprompted_followup_logged_in_turn {
                                    unprompted_followup_logged_in_turn = true;
                                    log::info!(
                                        event = "unprompted_followup_suppressed",
                                        turn_id = turn_id,
                                        provider_turn = provider_turn,
                                        elapsed_ms = timer.elapsed_ms(),
                                        sound_fenced = sound_fenced,
                                        stray_fenced = stray_fenced;
                                        "Suppressed unprompted phantom audio on silent followup turn"
                                    );
                                }
                                post_tool_output_suppressed = true;
                                timer.trace.suppressed_audio_chunks = timer
                                    .trace
                                    .suppressed_audio_chunks
                                    .saturating_add(dropped);
                                timer.trace.duplicate_leadin_suppressed = true;
                                continue;
                            }
                            provider_responded_in_turn = true;
                            thinking_from_provisional_eos = false;
                            pending_sound_release_deadline = None;
                            pending_sound_release_cap = None;
                            play_reply_pcm!(ready_bytes);
                        }
                        Ok(Some(VoiceEvent::ToolCall {
                            call_id,
                            name,
                            mut arguments,
                        })) => {
                            ignore_next_stale_side_talk_turn_complete = false;
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            mark_setup_ready();
                            if cancel_bg.load(Ordering::Acquire)
                                || !runtime.ctx.sessions.is_turn_current(turn_id)
                            {
                                continue;
                            }
                            // A repeated provider call ID cannot reopen the same effect,
                            // change listening state, or provoke another response generation.
                            // Transport batch admission already excludes duplicates, so simply
                            // ignore duplicate deliveries without mutating any original pending batch.
                            match seen_tool_calls.accept(&call_id) {
                                Ok(true) => {}
                                Ok(false) => continue,
                                Err(_) => {
                                    outcome_ok = false;
                                    break;
                                }
                            }
                            let fenced_barge_in = (local_barge_in_generation == Some(provider_turn)
                                || barge_in_fence_until_input)
                                && !saw_user_input_transcript;
                            if fenced_barge_in {
                                log::info!(
                                    event = "quack_voice_tool_call_fenced_by_local_barge_in",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = name.as_str(),
                                    call_id = call_id.as_str();
                                    "Fenced queued ToolCall {name} after local barge-in before new speech"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    json!({
                                        "ok": false,
                                        "superseded": true,
                                        "silent_ack": true,
                                        "reason": "barge_in"
                                    }),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if self_echo_suppressed_in_turn
                                && name != "conversation_end"
                                && name != "conversation.end"
                            {
                                log::info!(
                                    event = "quack_voice_tool_call_fenced_by_self_echo",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = name.as_str(),
                                    call_id = call_id.as_str(),
                                    self_echo_ratio = turn_self_echo_ratio as f64;
                                    "Suppressed ToolCall {name} on verbatim self-echo turn"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    json!({
                                        "ok": false,
                                        "superseded": true,
                                        "silent_ack": true,
                                        "reason": "self_echo"
                                    }),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            local_barge_in_suppress_output = false;
                            pending_interrupted_turn_complete = false;
                            local_barge_in_generation = None;
                            barge_in_fence_until_input = false;
                            if admission.conflicts_with_lookup(&heard, &name, &arguments) {
                                log::info!(event = "quack_voice_local_lookup_mismatch";
                                    "Rejected a call outside the current local reading");
                                send_response!(&call_id, &name, json!({"ok":false,"error":"lookup_mismatch"}));
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if game_stage::blocks_sound_hijack_during_game(
                                runtime.ctx.canvas.is_sound_game_active(),
                                &name,
                                &arguments,
                                &heard,
                            ) {
                                log::info!(event = "quack_voice_game_sound_hijack_blocked";
                                    "Blocked sound-quiz coaching question from hijacking with sounds.play");
                                send_response!(&call_id, &name, json!({"ok":false,"superseded":true,"silent_ack":true,"reason":"game_coaching"}));
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            let game_screen_act =
                                matches!(name.as_str(), "screen_act" | "screen.act")
                                    && (activity_input.presented()
                                        || runtime.ctx.canvas.is_template_game_active());
                            if (activity_input.speculative_game_move(&name) || game_screen_act)
                                && !game_stage::allow_addressed_game_screen_act(
                                    activity_input,
                                    &runtime,
                                    &name,
                                    &mut arguments,
                                    finalized_input,
                                    saw_user_input_transcript,
                                    provider_turn,
                                    timer.trace.trigger.as_deref(),
                                    &heard,
                                )
                            {
                                log::info!(event = "quack_voice_game_unclear";
                                    "Ignored an inferred move without a matching spoken choice");
                                send_response!(&call_id, &name, json!({"ok":false,"error":"choice_unclear",
                                    "instruction":"Ask for a choice number. Do not guess or select for the player."}));
                                continue;
                            }
                            if word_game.protects(&heard) {
                                log::info!(event = "quack_voice_game_action_blocked";
                                    "Kept a quoted cue inside the spoken game");
                                let receipt = tool_loop_guard.redirect.game();
                                send_response!(&call_id, &name, receipt);
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if quack_agent::voice::spoken::story_effect(&name, &arguments, &heard) {
                                log::info!(event="quack_voice_spoken_story_action_blocked";
                                    "Kept a spoken story on the voice channel");
                                let receipt = tool_loop_guard.redirect.story();
                                send_response!(&call_id, &name, receipt);
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if name == "memory"
                                && (memory_request.enabled() || runtime.ctx.voice_memory.enabled())
                            {
                                // Personal/biometric receipt is already request-sensitive, including
                                // rejected calls and work waiting for the owning phone's approval.
                                memory_socket_used = true;
                                runtime.ctx.clear_resume_token();
                                capture_bg.lock().unwrap().seal_and_block_input(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                    finalized_input,
                                );
                            }
                            if !arguments.is_object() {
                                log::warn!(
                                    event = "quack_voice_invalid_tool_arguments",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    wire_name = name.as_str(),
                                    call_id = call_id.as_str();
                                    "Rejected non-object tool arguments for {name}"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    json!({
                                        "ok": false,
                                        "error": "invalid_arguments",
                                        "message": "Tool arguments must be a JSON object."
                                    }),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            // Some native handoffs never send turn.done(user). The
                            // revision hold above has elapsed. An explicit transport
                            // command cannot be replaced by a new recording search.
                            if !finalized_input && saw_user_input_transcript
                                && admission == Admission::NativeRequest
                                && quack_agent::voice::spoken::constrain_transport(&name, &mut arguments, &heard)
                            {
                                log::info!(event="quack_voice_transport_corrected";
                                    "Kept the spoken playback operation");
                            }
                            if finalized_input && saw_user_input_transcript {
                                use quack_agent::voice::spoken::{reconcile, Decision};
                                let active_sound = if name == "sounds" {
                                    runtime.ctx.sounds.active().filter(|s| s.playing && s.audio_started_after_frame)
                                } else {
                                    None
                                };
                                let subject = active_sound.as_ref().map(|s| {
                                    if s.subject.is_empty() { s.pack_id.as_str() } else { s.subject.as_str() }
                                });
                                match reconcile(&name, &mut arguments, &heard, subject) {
                                    Decision::TimerConflict => {
                                        log::info!(event = "quack_voice_timer_intent_conflict";
                                            "Rejected a timer action inconsistent with the final request");
                                        let receipt = tool_loop_guard.redirect.timer();
                                        send_response!(&call_id, &name, receipt);
                                        settle_pending_not_addressed_if_ready!();
                                        continue;
                                    }
                                    Decision::Withdrawn => {
                                        log::info!(event = "quack_voice_withdrawn_request";
                                            "Rejected a proposed action negated in the final request");
                                        send_response!(&call_id, &name, json!({
                                            "ok":false, "superseded":true, "silent_ack":true,
                                            "reason":"withdrawn"
                                        }));
                                        settle_pending_not_addressed_if_ready!();
                                        continue;
                                    }
                                    Decision::Corrected => {
                                        timer.trace.sound_followup_corrected |= name == "sounds"
                                            && matches!(arguments["action"].as_str(), Some("replay" | "different"));
                                        log::info!(event = "quack_voice_final_correction",
                                            sound_followup = timer.trace.sound_followup_corrected;
                                            "Applied a complete spoken correction before tool dispatch");
                                    }
                                    Decision::Unchanged => {}
                                }
                                let is_active_music_offer_pick =
                                    matches!(name.as_str(), "music" | "music.play")
                                        && arguments["query"].as_str().is_some_and(|q| {
                                            runtime.ctx.music.has_offered_track_id(q)
                                        });
                                if !is_active_music_offer_pick {
                                    super::prefetch::ground_song_query(&name, &mut arguments, &heard);
                                }
                                if let Some(mut receipt) = heard_sound::ground(
                                    &name, &mut arguments, &heard, &runtime.ctx.pack_index,
                                    &mut tool_loop_guard.heard_sound_slip_blocked_in_turn,
                                ) {
                                    let locale = runtime.ctx.locale();
                                    let lang = reply_language.tool_language(
                                        &arguments, &heard, &locale, last_session_reply_lang.as_deref(),
                                    );
                                    receipt["reply_lang"] = json!(lang.unwrap_or(locale.ui_language));
                                    send_response!(&call_id, &name, receipt);
                                    settle_pending_not_addressed_if_ready!();
                                    continue;
                                }
                            }
                            let started_ms = timer.elapsed_ms();
                            let (canonical_tool, mut canonical_args) =
                                quack_agent::voice_facade::resolve_voice_facade_call(
                                    &name,
                                    arguments.clone(),
                                )
                                .unwrap_or_else(|_| (name.clone(), arguments.clone()));
                            let canonical_tool = runtime.resolve_tool(&canonical_tool)
                                .map(|tool| tool.name().to_owned()).unwrap_or(canonical_tool);
                            if let Some(id) = quack_agent::voice::TimerEffects::bind_extension(
                                &runtime.ctx.timers, &canonical_tool, &mut canonical_args,
                            ) {
                                arguments["id"] = json!(id);
                            }
                            let is_not_addressed = canonical_tool == "conversation.end"
                                && canonical_args["reason"]
                                    .as_str()
                                    .is_some_and(|s| s.eq_ignore_ascii_case("not_addressed"));
                            if canonical_tool == "conversation.end" && succeeded_domain_tool_in_turn {
                                // A succeeded domain tool in this turn owns its spoken reply and
                                // sound playback; defer `conversation_end` until it completes so
                                // trailing greetings never clip TTS. If the reply already spoke,
                                // tell the model to stay silent and suppress any duplicate replay.
                                timer.mark_tool_call();
                                defer_end_until_reply = true;
                                let already_replied = domain_reply_already_spoken(
                                    in_flight_tools.is_empty(),
                                    timer.trace.audio_chunks_post_tool,
                                    timer.trace.audio_chunks_pre_tool,
                                    speaking_notified,
                                    pending_sound.is_some() || draining_sound.is_some(),
                                );
                                if already_replied {
                                    mute_repeated_reply!();
                                }
                                send_response!(
                                    &call_id,
                                    &name,
                                    deferred_not_addressed_response(already_replied),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if is_not_addressed {
                                timer.mark_tool_call();
                                let mut check_ids: Vec<&str> = pending_not_addressed_calls
                                    .iter()
                                    .map(|c| c.call_id.as_str())
                                    .collect();
                                check_ids.push(call_id.as_str());
                                if !bypassed_aside_side_talk
                                    && (!in_flight_tools.is_empty()
                                        || session.has_pending_batch_siblings(&check_ids))
                                {
                                    // Wait for in-flight or queued sibling batch calls to finish
                                    // before deciding whether to defer or exit silently.
                                    pending_not_addressed_calls.push(PendingNotAddressedCall {
                                        call_id,
                                        wire_name: name,
                                        arguments,
                                        started_ms,
                                    });
                                    continue;
                                }
                                // No domain tool succeeded and no in-flight/batch siblings remain
                                // (or this was an un-admittable Aside/Noise dismissal): settle now.
                                let mut settled = std::mem::take(&mut pending_not_addressed_calls);
                                settled.push(PendingNotAddressedCall {
                                    call_id,
                                    wire_name: name,
                                    arguments,
                                    started_ms,
                                });
                                finish_not_addressed!(settled);
                                continue;
                            }
                            if side_talk_open {
                                // A non-`not_addressed` tool arriving after this turn was already
                                // dismissed as side talk (without fresh user speech rotating the
                                // turn) must never clear `side_talk` or execute a domain action.
                                send_response!(&call_id, &name, ignored_side_talk_response());
                                continue;
                            }
                            if media_stop_succeeded_turn == Some(provider_turn)
                                && is_superseded_by_media_stop(&canonical_tool, &canonical_args)
                                && only_asks_to_stop(&heard, finalized_input)
                            {
                                log::info!(
                                    event = "quack_voice_playback_superseded_by_media_stop",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = canonical_tool.as_str(),
                                    call_id = call_id.as_str();
                                    "Superseded queued playback tool {canonical_tool} after media.stop in turn {provider_turn}"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    json!({
                                        "ok": false,
                                        "superseded": true,
                                        "silent_ack": true,
                                        "reason": "media.stop"
                                    }),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if sound_post_turn_fence
                                && !saw_user_input_transcript
                                && matches!(
                                    canonical_tool.as_str(),
                                    "sounds.play" | "sounds.replay" | "sounds.different"
                                )
                                && voice_sound_owning_speaker(
                                    &runtime,
                                    pending_sound,
                                    draining_sound,
                                    &sound_boundary,
                                    voice_sound,
                                )
                            {
                                log::warn!(
                                    event = "quack_voice_duplicate_sound_fenced",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = canonical_tool.as_str(),
                                    call_id = call_id.as_str();
                                    "Blocked post-turn duplicate sound call while Sound Pack still owns speaker"
                                );
                                send_response!(
                                        &call_id,
                                        &name,
                                        json!({
                                            "ok": true,
                                            "deduplicated": true,
                                            "status": "already_playing",
                                            "instruction": "Sound is already playing for this request. Stay silent."
                                        }),
                                    );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            let local_speech_or_eos_seen =
                                has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                            let launch_evidence = FollowupTurnPromptEvidence {
                                is_followup_turn:
                                    timer.trace.trigger.as_deref() == Some("followup"),
                                saw_user_input_transcript,
                                local_speech_or_eos_seen,
                                server_vad_eos_seen: timer.trace.server_vad_eos_ms.is_some(),
                                proactive_prompt_sent: proactive_prompt_sent_in_turn,
                                awaiting_unvoiced_tool_rotation_reply,
                                tool_activity_in_turn: !in_flight_tools.is_empty()
                                    || tool_completed_in_turn
                                    || succeeded_domain_tool_in_turn,
                                next_input_complete,
                            };
                            if !launch_evidence.has_prompt_or_speech_evidence()
                                && post_tool_stray_fence.is_active(Instant::now())
                                && launch_tool_family(&canonical_tool).is_some()
                            {
                                log::warn!(
                                    event = "quack_voice_stray_launch_fenced",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = canonical_tool.as_str(),
                                    call_id = call_id.as_str();
                                    "Blocked unprompted post-tool launch {canonical_tool} inside stray-turn fence"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    already_applied_launch_receipt(),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            // Guard against a model pairing `[canvas.show, media.stop]` in the
                            // same utterance (e.g. launching a game while Music is playing):
                            // `canvas.show` already stops competing Music/YouTube/Sounds/Ambient,
                            // whereas running `media.stop` right after `canvas.show` would call
                            // `c.canvas.close()` and immediately kill the game that just opened.
                            // Scoped strictly to `user_utterance_gen` so trailing ASR extensions
                            // of the same launch utterance still preserve Canvas while any new
                            // user utterance (`"stop"`, even before `TurnComplete` or while
                            // `canvas.show` is in flight) invalidates preservation cleanly.
                            let same_batch_canvas = tool_loop_guard.has_canvas_launch()
                                && canvas_show_gen == Some(user_utterance_gen);
                            if canonical_tool == "media.stop" && same_batch_canvas {
                                let (stopped_sound, stopped_ambient, stopped_youtube, stopped_music) =
                                    runtime.ctx.stop_competing_media_preserving_canvas();
                                log::info!(
                                    event = "quack_voice_media_stop_preserved_same_turn_canvas",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    call_id = call_id.as_str();
                                    "Preserved same-turn canvas.show while fulfilling parallel media.stop for competing media"
                                );
                                send_response!(
                                    &call_id,
                                    &name,
                                    json!({
                                        "ok": true,
                                        "stopped": true,
                                        "stopped_sound": stopped_sound,
                                        "stopped_ambient": stopped_ambient,
                                        "stopped_youtube": stopped_youtube,
                                        "stopped_music": stopped_music,
                                        "stopped_canvas": false,
                                        "silent_ack": true,
                                    }),
                                );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            // RecordingRetry must see only admitted audio requests. Otherwise
                            // it would reject the corrected youtube.play in this same turn.
                            if finalized_input && saw_user_input_transcript
                                && let Some(receipt) = tool_loop_guard.redirect_video(
                                    &canonical_tool, &canonical_args, &heard,
                                )
                            {
                                log::info!(event = "quack_voice_video_medium_guard_redirected",
                                    turn_id = turn_id, provider_turn = provider_turn;
                                    "Redirected an explicit video request before music playback");
                                send_response!(&call_id, &name, receipt);
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            if let Some(receipt) = tool_loop_guard.check_and_record(&canonical_tool, &canonical_args) {
                                timer.trace.home_retry_blocked |= matches!(canonical_tool.as_str(), "home.set" | "home.scene");
                                log::warn!(
                                    event = "quack_voice_tool_loop_blocked",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn,
                                    tool = canonical_tool.as_str();
                                    "Blocked repeated/looping tool call {canonical_tool} in turn {provider_turn}"
                                );
                                send_response!(
                                        &call_id,
                                        &name,
                                        receipt,
                                    );
                                settle_pending_not_addressed_if_ready!();
                                continue;
                            }
                            // Only clear armed silent-ack / pending-sound release deadlines once
                            // a non-fenced, non-deduplicated tool is actually admitted; blocked
                            // duplicate calls (e.g., repeated `media_stop` caught by
                            // `tool_loop_guard`) must never cancel the armed close and stall
                            // the appliance in `Thinking`.
                            if silent_ack_request_end.is_none() {
                                youtube_play_hold_deadline = None;
                            }
                            silent_ack_fence_bg.clear();
                            silent_ack_close_deadline = None;
                            silent_ack_request_end = Some(heard.len());
                            silent_ack_uttr_finalized = finalized_input;
                            pending_sound_release_deadline = None;
                            pending_sound_release_cap = None;
                            side_talk = None;
                            let inactive_canvas_misfire = matches!(
                                canonical_tool.as_str(),
                                "canvas.interact" | "canvas.close" | "screen.act"
                            ) && in_flight_tools.is_empty()
                                && !succeeded_domain_tool_in_turn
                                && is_canvas_inactive(&runtime)
                                && !has_sanitized_user_speech(&runtime, &heard);
                            if inactive_canvas_misfire {
                                suppress_post_tool_noise_output = true;
                            } else {
                                provider_responded_in_turn = true;
                                thinking_from_provisional_eos = false;
                                if audio_drain_rx.is_some() || turn_complete_pending {
                                    sound_job = None;
                                    next_input_complete = true;
                                } else if !thinking_notified && !speaking_notified && !admission.is_local() {
                                    // A provisional read keeps listening until the confirmed
                                    // answer. Thinking would retire its microphone endpoint.
                                    sound_job = None;
                                    thinking_notified = true;
                                    note_server_input_ended();
                                    stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                                    stamp_end_of_speech_once(&mut timer);
                                    begin_current_turn_barge_in_window();
                                    let _ = core_tx.send(CoreEvent::QuackVoiceThinking);
                                }
                                // Discard ONLY a complete, sentence-bounded standalone pre-tool
                                // filler ("Let me check.", "רגע, בודק...") still buffered inside
                                // `opening_guard` when a read-only query tool fires; never drop
                                // un-transcribed, partial/mid-sentence, or substantive opening PCM
                                // (e.g. `"One second"` followed by `" ago, it was red."`).
                                let opening_cleaned = quack_agent::voice::sanitize_transcript_text(
                                    &opening_guard.raw_transcript,
                                );
                                let opening_has_boundary = opening_guard
                                    .raw_transcript
                                    .trim_end()
                                    .ends_with(['.', '!', '?', '…', ':']);
                                if !tool_completed_in_turn
                                    && quack_agent::health::is_query_tool(&canonical_tool)
                                    && !opening_guard.released
                                    && opening_has_boundary
                                    && is_pre_tool_query_filler_exact(&opening_cleaned)
                                {
                                    if !opening_guard.buf.is_empty() {
                                        timer.trace.suppressed_audio_chunks =
                                            timer.trace.suppressed_audio_chunks.saturating_add(1);
                                    }
                                    opening_guard.reset();
                                    if !speaking_notified {
                                        answer.clear();
                                        dialogue(DialogueUpdate::Answer(String::new()));
                                    }
                                }
                            }
                            timer.mark_tool_call();
                            // Any subsequent tool call in a compound turn re-enables spoken responses.
                            suppress_post_tool_sound_audio = false;
                            suppress_post_tool_action_audio = false;
                            suppress_post_tool_chime_audio = false;
                            let previous_home = if canonical_tool == "home.set"
                                && runtime.ctx.has_home_snapshot()
                            {
                                let eid = canonical_args
                                    .get("entity_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                capture_previous_home_snapshot(
                                    &runtime.ctx.home_entities_cached(Duration::from_secs(86_400)),
                                    eid,
                                )
                            } else {
                                None
                            };
                            if !inactive_canvas_misfire {
                                let _ = tool_start_tx.send(StartedToolCall {
                                    provider_turn,
                                    canonical_tool: canonical_tool.clone(),
                                    canonical_args: canonical_args.clone(),
                                });
                            }
                            let reply_lang = reply_language.tool_language(
                                &arguments,
                                &heard,
                                &runtime.ctx.locale(),
                                last_session_reply_lang.as_deref(),
                            );
                            if let Some(resolved) = reply_language.resolved() {
                                last_session_reply_lang = Some(resolved.to_string());
                            }
                            if matches!(
                                canonical_tool.as_str(),
                                "sounds.play"
                                    | "sounds.create"
                                    | "sounds.different"
                                    | "web.search"
                                    | "canvas.show"
                            ) && let Some(obj) = arguments.as_object_mut()
                                && let Some(lang) = reply_lang.as_deref()
                            {
                                obj.insert("lang".to_string(), json!(lang));
                            }
                            remove_model_confirmation(&mut arguments);
                            // Only `memory` (handled above with atomic input cutoff) seals on
                            // ToolCall; ordinary tools keep capture armed until InputTranscriptComplete.
                            let request_bg = memory_request.clone();
                            let rt_bg = Arc::clone(&runtime);
                            let tx_bg = tool_res_tx.clone();
                            let call_id_bg = call_id.clone();
                            let wire_name_bg = name.clone();
                            let args_bg = arguments.clone();
                            let canonical_args_for_track = canonical_args.clone();
                            // Strict-DAG serialization for opposing `[media.stop, canvas.show]`
                            // and subsequent `[canvas.show, media.stop]` races:
                            // - `canvas.show`, or a recording asked for in the same breath, waits on
                            //   any earlier in-flight `media.stop` so an earlier sibling stop never
                            //   finishes late and closes what the person asked for next.
                            // - A later legitimate (non-`same_batch_canvas`) `media.stop` waits on
                            //   any earlier in-flight `canvas.show` so a pending game launch never
                            //   commits after the stop and reopens Canvas.
                            let wait_for_media_stop = if canonical_tool == "canvas.show"
                                || is_superseded_by_media_stop(&canonical_tool, &canonical_args)
                            {
                                media_stop_done_rx.clone()
                            } else {
                                None
                            };
                            let wait_for_canvas_show = if canonical_tool == "media.stop" {
                                canvas_show_done_rx.clone()
                            } else {
                                None
                            };
                            let canvas_show_done_tx = if canonical_tool == "canvas.show" {
                                canvas_show_gen = Some(user_utterance_gen);
                                let (tx, rx) = tokio::sync::watch::channel(false);
                                canvas_show_done_rx = Some(rx);
                                Some(tx)
                            } else {
                                None
                            };
                            let media_stop_done_tx = if canonical_tool == "media.stop" {
                                let (tx, rx) = tokio::sync::watch::channel(false);
                                media_stop_done_rx = Some(rx);
                                Some(tx)
                            } else {
                                None
                            };
                            let handle = tokio::spawn(async move {
                                if let Some(mut stop_rx) = wait_for_media_stop {
                                    while !*stop_rx.borrow_and_update() {
                                        if stop_rx.changed().await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                if let Some(mut show_rx) = wait_for_canvas_show {
                                    while !*show_rx.borrow_and_update() {
                                        if show_rx.changed().await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                let res = rt_bg
                                    .invoke_for_voice(&request_bg, &wire_name_bg, args_bg.clone())
                                    .await;
                                if let Some(show_tx) = canvas_show_done_tx {
                                    let _ = show_tx.send(true);
                                }
                                if let Some(stop_tx) = media_stop_done_tx {
                                    let _ = stop_tx.send(true);
                                }
                                let _ = tx_bg.send(CompletedToolCall {
                                    provider_turn,
                                    call_id: call_id_bg,
                                    wire_name: wire_name_bg,
                                    canonical_args,
                                    previous_home,
                                    started_ms,
                                    arguments: args_bg,
                                    reply_lang,
                                    res,
                                    memory_request: request_bg,
                                });
                            });
                            if let Some(prev) = in_flight_tools.insert(
                                call_id,
                                InFlightTool {
                                    canonical_tool,
                                    canonical_args: canonical_args_for_track,
                                    wire_name: name,
                                    handle,
                                },
                            ) {
                                prev.handle.abort();
                            }
                            in_flight_tool_active_bg.store(true, Ordering::Release);
                            silent_tool_turn_complete_skipped = false;
                            post_tool_output_suppressed = false;
                        }
                        Ok(Some(VoiceEvent::ToolCallCancelled(ids))) => {
                            for id in &ids {
                                pending_not_addressed_calls.retain(|call| call.call_id != *id);
                                pending_tool_responses.retain(|(call_id, _, _)| call_id != id);
                                if let Some(tool) = in_flight_tools.remove(id) {
                                    tool_loop_guard.cancel_pending_launch(
                                        &tool.canonical_tool,
                                        &tool.canonical_args,
                                    );
                                    tool.handle.abort();
                                }
                            }
                            pending_screen_sync = true;
                            if let Err(err) = session.settle_tool_call_batch(&ids).await {
                                post_connect_billing_depleted |= record_voice_error(
                                    &mut timer.trace,
                                    "quack_voice_tool_cancel_settle_error",
                                    &err,
                                );
                                outcome_ok = false;
                                break;
                            }
                            turn_usage.add(&std::mem::take(&mut step_usage));
                            finalize_tool_batch!(false);
                            if in_flight_tools.is_empty()
                                && !speaking_notified
                                && audio_drain_rx.is_none()
                                && answer.is_empty()
                                && !tool_completed_in_turn
                                && pending_not_addressed_calls.is_empty()
                            {
                                provider_responded_in_turn = false;
                                thinking_notified = false;
                            }
                            settle_pending_not_addressed_if_ready!();
                        }
                        Ok(Some(VoiceEvent::GoAway { time_left_ms })) => {
                            go_away_received = true;
                            let delay = time_left_ms.map_or(10_000, |ms| ms.saturating_sub(5_000).max(1_000));
                            let now = tokio::time::Instant::now();
                            let deadline = now.checked_add(Duration::from_millis(delay))
                                .unwrap_or(now + Duration::from_secs(10));
                            go_away_deadline = Some(go_away_deadline.map_or(deadline, |at| at.min(deadline)));
                            timer.trace.go_away = true;
                            log::warn!(
                                event = "quack_voice_go_away",
                                time_left_ms = time_left_ms;
                                "Gemini Live GoAway received (time_left_ms={time_left_ms:?}); will rotate cleanly at next idle boundary"
                            );
                        }
                        Ok(Some(VoiceEvent::ToolSpeechBlocked)) => {
                            ignore_next_stale_side_talk_turn_complete = false;
                            opening_guard.tool_speech.block();
                            opening_guard.suppress_as_meta_asr();
                            discard_tool_speech!();
                        }
                        Ok(Some(VoiceEvent::UsageMetadata(usage))) => {
                            step_usage.absorb_cumulative(&usage);
                        }
                        Ok(Some(VoiceEvent::Interrupted)) => {
                            if !is_local_barge_in && local_barge_in_generation.take() == Some(provider_turn) {
                                // The server caught up with a local interrupt. Anything
                                // still awaiting input predates that boundary. An already
                                // confirmed follow-up keeps its grant and turn number.
                                if !admission.allows_reply() {
                                    pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                                    admission = Admission::Pending;
                                    native_revision_until = None;
                                    native_revision_cap = None;
                                    last_input_transcript_at = None;
                                }
                                local_barge_in_suppress_output = false;
                                continue;
                            }
                            if silent_ack_fence_bg.should_ignore_interrupt(is_local_barge_in) {
                                log::info!(
                                    event = "quack_voice_silent_ack_server_interrupt_ignored",
                                    turn_id = turn_id,
                                    provider_turn = provider_turn;
                                    "Ignoring uncorroborated server_vad Interrupted during CloseMicPreserveSession silent-ack window"
                                );
                                continue;
                            }
                            // A paired server acknowledgment is consumed above. Only an
                            // accepted interrupt owns and retires the previous reply.
                            pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                            admission = Admission::Pending;
                            let preserve_barge_in_fence =
                                barge_in_fence_until_input && !saw_user_input_transcript;
                            let interrupted_playback = audio_drain_rx.is_some();
                            if interrupted_playback {
                                dialogue(DialogueUpdate::PlaybackSettled);
                            }
                            pending_interrupted_turn_complete =
                                !session.drops_aborted_output_internally()
                                    && (!is_local_barge_in || !interrupted_playback);
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            prefetch_deadline = None;
                            prefetcher.reset();
                            silent_ack_request_end = None;
                            silent_ack_uttr_finalized = false;
                            media_stop_succeeded_turn = None;
                            media_stop_done_rx = None;
                            canvas_show_done_rx = None;
                            user_utterance_gen = user_utterance_gen.wrapping_add(1);
                            canvas_show_gen = None;
                            pending_tool_responses.clear();
                            user_pcm_admitted_bg.store(false, Ordering::Release);
                            // Full-duplex server barge-in: abort tools and flush speaker audio in
                            // <1 ms, advance monotonic turn fencing, and keep the live WebSocket
                            // session open so Gemini answers the user's interruption seamlessly.
                            silent_ack_close_deadline = None;
                            pending_sound_release_deadline = None;
                            pending_sound_release_cap = None;
                            sound_post_turn_fence = false;
                            post_tool_stray_fence.lift();
                            proactive_prompt_sent_in_turn = false;
                            awaiting_unvoiced_tool_rotation_reply = false;
                            unprompted_followup_logged_in_turn = false;
                            suppress_post_tool_action_audio = false;
                            saw_post_tool_caption = false;
                            turn_had_clean_action_launch = false;
                            turn_had_non_launch_tool = false;
                            turn_had_non_sound_tool = false;
                            let saw_input_before_interrupt = saw_user_input_transcript;
                            let interrupted_had_output = provider_responded_in_turn
                                || !answer.is_empty()
                                || tool_completed_in_turn
                                || !in_flight_tools.is_empty();
                            if is_local_barge_in {
                                saw_user_input_transcript = false;
                                saw_live_snapshot_words = false;
                                saw_input_transcript_bg.store(false, Ordering::Release);
                            }
                            if !provider_responded_in_turn {
                                spurious_pre_output_interrupt = true;
                                wedged_signal_bg.store(true, Ordering::Release);
                            } else {
                                provider_responded_in_turn = false;
                                saw_user_input_transcript = false;
                                saw_live_snapshot_words = false;
                                saw_input_transcript_bg.store(false, Ordering::Release);
                                spurious_pre_output_interrupt = false;
                                wedged_signal_bg
                                    .store(resume_temporarily_unavailable, Ordering::Release);
                            }
                            timer.mark_barge_in();
                            timer.trace.barge_in_count =
                                timer.trace.barge_in_count.saturating_add(1);
                            let barge_source = if is_local_barge_in {
                                if stop_phrase_barge_in_bg.swap(false, Ordering::AcqRel) {
                                    BargeInSource::StopPhrase
                                } else {
                                    BargeInSource::LocalVad
                                }
                            } else {
                                BargeInSource::ServerVad
                            };
                            timer
                                .trace
                                .barge_in_source
                                .set_trace_barge_in_source(barge_source);
                            timer.trace.dropped_pcm_frames = take_turn_dropped_pcm();
                            timer.trace.go_away = go_away_received;
                            let interrupted_echo_ratio = std::mem::take(&mut turn_self_echo_ratio);
                            previous_reply_audible = false;
                            let interrupted_self_echo =
                                std::mem::take(&mut self_echo_suppressed_in_turn);
                            let (interrupted_input_class, _) = stamp_turn_transcript_telemetry(
                                &mut timer.trace,
                                &heard,
                                &answer,
                                saw_input_before_interrupt,
                                interrupted_echo_ratio,
                                !last_assistant_output.is_empty() && !heard.trim().is_empty(),
                                local_barge_in_retracted_bg.swap(false, Ordering::AcqRel),
                            );
                            if succeeded_domain_tool_in_turn
                                && !interrupted_self_echo
                                && !opening_guard.suppressed
                                && is_turn_confirmable_for_wake(
                                    interrupted_input_class,
                                    &answer,
                                    true,
                                    interrupted_self_echo,
                                )
                            {
                                confirm_turn_wake_once(
                                    &mut turn_wake_confirmed,
                                    &mut completed_confirmed_turns_in_session,
                                    &completed_confirmed_turns_bg,
                                    &wake_outcome_bg,
                                    &mut timer,
                                );
                            }
                            turn_wake_confirmed = false;
                            turn_used_chime_ack = false;
                            turn_started_silent_media_playback = false;
                            stamp_live_acoustics(&mut timer.trace);
                            turn_complete_pending = false;
                            activity_input = Default::default();
                            activity_completed_locally = false;
                            if after_display != AfterDisplay::Ordinary {
                                after_display = AfterDisplay::WaitingForWords;
                            }
                            provider_turn = provider_turn.wrapping_add(1);
                            // Interrupting the tail of a question preserves its invitation
                            // only until a fresh utterance or response consumes it.
                            if interrupted_had_output || finalized_input {
                                asked_a_question = answer.trim_end().ends_with('?');
                            }
                            reply_language = TurnReplyLanguage::default();
                            local_barge_in_generation = is_local_barge_in.then_some(provider_turn);
                            barge_in_fence_until_input =
                                is_local_barge_in || preserve_barge_in_fence;
                            tool_loop_guard.reset();
                            native_revision_until = None;
                            native_revision_cap = None;
                            last_input_transcript_at = None;
                            for (_, tool) in in_flight_tools.drain() {
                                tool.handle.abort();
                            }
                            in_flight_tool_active_bg.store(false, Ordering::Release);
                            abort_active_voice_playback(
                                &mut audio_drain_task,
                                &mut audio_drain_rx,
                                &mut audio_feeder,
                                &stream_bg,
                            );

                            stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                            flush_turn_usage(
                                session.as_ref(),
    &mut turn_usage,
    &mut step_usage,
    &mut timer,
    active_usage_provider,
    &voice_model_id,
    true,
);
                            runtime.ctx.traces.push(timer.finish("interrupted"));
                            let _ = runtime.ctx.traces.reset_spatial_turn_if_epoch(spatial_epoch);
                            parent_question = None;
                            turn_id = runtime.ctx.sessions.barge_in();
                            pending_silent_job_notes.clear();
                            timer = ActiveTurnTimer::start(
                                turn_id,
                                runtime.ctx.sessions.current_presentation_id(),
                            );
                            turn_origin_ms_since_session = reset_local_vad_eos_for_next_turn();
                            timer.trace.spatial_epoch = Some(spatial_epoch);
                            timer.trace.trigger = Some("barge_in".to_string());
                            timer.trace.language_hint = wake_language_hint.clone();
                            timer.trace.resumed = true;
                            stamp_session_trace_metadata(
                                &mut timer.trace,
                                git_sha.as_deref(),
                                wake_pack_sha256.as_deref(),
                                &voice_model_id,
                                &prompt_sha256,
                                &session_id,
                                wake_detection.as_ref(),
                                wake_mode_owned.as_deref(),
                            );
                            timer.mark_ws_ready();
                            let interrupted_heard = std::mem::take(&mut heard);
                            let interrupted_answer = std::mem::take(&mut answer);
                            if !interrupted_self_echo {
                                let clean_interrupted =
                                    quack_agent::voice::sanitize_transcript_text(
                                        &interrupted_answer,
                                    );
                                if !clean_interrupted.trim().is_empty() {
                                    last_assistant_output = clean_interrupted;
                                    last_assistant_playback_ended_at = Some(Instant::now());
                                }
                            }
                            let interrupted_pill = std::mem::take(&mut last_turn_pill_text);
                            youtube_play_hold_deadline = None;
                            if !memory_socket_used && memory_request.allows_shared_history() {
                                let locale = runtime.ctx.locale();
                                let safe_heard = quack_agent::sanitize_input_transcript(
                                    &interrupted_heard,
                                    &locale.spoken_languages,
                                )
                                .unwrap_or_default();
                                let safe_answer =
                                    quack_agent::asr_filter::sanitize_output_caption_for_locale(
                                        &quack_agent::voice::sanitize_transcript_text(
                                            &interrupted_answer,
                                        ),
                                        reply_language.caption_languages(&locale),
                                    )
                                    .unwrap_or_default();
                                let effective_answer = if !safe_answer.is_empty() {
                                    safe_answer
                                } else if succeeded_domain_tool_in_turn {
                                    interrupted_pill
                                } else {
                                    String::new()
                                };
                                if !safe_heard.trim().is_empty()
                                    && (!effective_answer.is_empty()
                                        || succeeded_domain_tool_in_turn)
                                {
                                    finish_dialogue(
                                        safe_heard,
                                        effective_answer,
                                        false,
                                        true,
                                        locale.spoken_languages,
                                    );
                                }
                            }
                            thinking_notified = false;
                            thinking_from_provisional_eos = false;
                            speaking_notified = false;
                            restart_confirmation_requested = false;
                            pending_sound = None;
                            draining_sound = None;
                            sound_job = None;
                            tool_completed_in_turn = false;
                            silent_tool_turn_complete_skipped = false;
                            suppress_post_tool_sound_audio = false;
                            finishing_reply = false;
                            sound_announced_audio = false;
                            voiced_pre_tool_audio = false;
                            suppress_post_tool_chime_audio = false;
                            suppress_post_tool_noise_output = false;
                            post_tool_output_suppressed = false;
                            pending_turn_closure = None;
                            succeeded_domain_tool_in_turn = false;
                            pending_not_addressed_calls.clear();
                            pending_not_addressed_audio.clear();
                            pending_not_addressed_captions.clear();
                            side_talk = None;
                            side_talk_superseded_by_speech = false;
                            ignore_next_stale_side_talk_turn_complete = false;
                            stale_side_talk_tail_fence = false;
                            deferred_voice_event = None;
                            word_game_before_turn = None;
                            defer_end_until_reply = false;
                            turn_tool_outcomes.clear();
                            pill_bridge.clear();
                            local_barge_in_suppress_output =
                                !session.drops_aborted_output_internally()
                                    && is_local_barge_in
                                    && !interrupted_playback;
                            sound_boundary.store(0, Ordering::Release);
                            opening_guard.reset();
                            consecutive_zero_pcm_bytes = 0;
                            if let Some(id) = voice_sound.take() {
                                runtime.ctx.sounds.stop_audio_for_presentation(id);
                                // Stop ONLY an ambient bed owned by this presentation (never an
                                // independent user-started ambient stream or a newer presentation).
                                let _ = runtime.ctx.ambient.stop_if_owner(id);
                            }
                            next_input_complete = false;
                            capture_bg.lock().unwrap().cancel();
                            finalized_input = false;
                            dialogue(DialogueUpdate::Clear);
                            ui_dirty.mark();
                            if memory_socket_used {
                                break;
                            }
                            // A barging utterance has its own caption lifetime. Its
                            // overlap with the prior reply disqualifies speaker attribution.
                            memory_request = runtime.ctx.voice_memory.begin_request();
                            if memory_request.enabled() {
                                memory_request.cancel();
                            }
                            *capture_bg.lock().unwrap() = VoiceCapture::new(
                                memory_request.clone(),
                                memory_input_blocked_bg.clone(),
                                CaptureWindow::Cancelled,
                            );
                            if !is_local_barge_in {
                                let _ = core_tx.send(CoreEvent::QuackVoiceBargeInEpoch(0));
                                let _ = core_tx.send(CoreEvent::QuackVoiceInterrupted);
                            }
                        }
                        Ok(Some(VoiceEvent::TurnComplete)) => {
                            post_eos_response_deadline = None;
                            post_eos_deadline_cap = None;
                            if std::mem::take(&mut pending_interrupted_turn_complete)
                                && !provider_responded_in_turn && in_flight_tools.is_empty()
                                && audio_feeder.is_none() && answer.is_empty()
                            {
                                local_barge_in_suppress_output = false;
                                continue;
                            }
                            pending_sound_release_deadline = None;
                            pending_sound_release_cap = None;
                            mark_setup_ready();
                            local_barge_in_suppress_output = false;
                            memory_socket_used |= memory_request.used_memory();
                            if memory_socket_used {
                                capture_bg.lock().unwrap().seal_and_block_input(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                    finalized_input,
                                );
                            } else {
                                capture_bg.lock().unwrap().seal_at_input_final(
                                    audio_drain_rx.is_some() || turn_complete_pending,
                                );
                            }
                            let awaiting_tool_reply = (!in_flight_tools.is_empty()
                                || !pending_not_addressed_calls.is_empty()
                                || (!session.absorbs_tool_call_subturn_complete()
                                    && tool_completed_in_turn
                                    && !silent_tool_turn_complete_skipped))
                                && (memory_socket_used
                                    || (!speaking_notified
                                        && !post_tool_output_suppressed
                                        && answer.is_empty()
                                        && audio_feeder.is_none()
                                        && opening_guard.buf.is_empty()
                                        && pending_sound.is_none()
                                        && draining_sound.is_none()));
                            if awaiting_tool_reply {
                                // Do not rotate the turn, advance `provider_turn`, or release
                                // pending Sound Packs before in-flight tools finish and deliver
                                // `toolResponse`, OR when a fast local tool (< 1 ms, e.g.
                                // `clock_now`/`timer`) finished just before Gemini 3.x Live's
                                // paired silent sub-turn `turnComplete` arrived (unless the session
                                // transport already absorbed the intermediate sub-turn `turnComplete`).
                                silent_tool_turn_complete_skipped = true;
                                timer.trace.premature_turn_complete_count =
                                    timer.trace.premature_turn_complete_count.saturating_add(1);
                                continue;
                            }
                            silent_ack_close_deadline = None;
                            opening_guard.tool_speech.finish();
                            if opening_guard.tool_speech.blocked() {
                                opening_guard.suppress_as_meta_asr();
                                discard_tool_speech!();
                            }
                            let transport_meta_suppressed = session.take_suppressed_meta_asr_output();
                            if transport_meta_suppressed && !opening_guard.released {
                                opening_guard.suppress_as_meta_asr();
                            }
                            let local_speech_or_eos_seen =
                                has_local_speech_or_eos(&timer, turn_origin_ms_since_session);
                            let evidence = FollowupTurnPromptEvidence {
                                is_followup_turn:
                                    timer.trace.trigger.as_deref() == Some("followup"),
                                saw_user_input_transcript,
                                local_speech_or_eos_seen,
                                server_vad_eos_seen: timer.trace.server_vad_eos_ms.is_some(),
                                proactive_prompt_sent: proactive_prompt_sent_in_turn,
                                awaiting_unvoiced_tool_rotation_reply,
                                tool_activity_in_turn: !in_flight_tools.is_empty()
                                    || tool_completed_in_turn
                                    || succeeded_domain_tool_in_turn,
                                next_input_complete,
                            };
                            let sound_fenced = sound_post_turn_fence && !saw_user_input_transcript;
                            let stray_fenced = !evidence.has_prompt_or_speech_evidence()
                                && post_tool_stray_fence.is_active(Instant::now());
                            let unprompted_followup =
                                should_suppress_unprompted_followup_output(evidence);
                            if let Some(flushed) = opening_guard.flush_if_ready(transport_meta_suppressed) {
                                let flushed_chunks = opening_guard.last_released_chunks.max(1);
                                if suppress_post_tool_sound_audio
                                    || suppress_post_tool_action_audio
                                    || suppress_post_tool_chime_audio
                                    || suppress_post_tool_noise_output
                                    || self_echo_suppressed_in_turn
                                    || sound_fenced
                                    || stray_fenced
                                    || unprompted_followup
                                {
                                    if unprompted_followup && !unprompted_followup_logged_in_turn {
                                        log::info!(
                                            event = "unprompted_followup_suppressed",
                                            turn_id = turn_id,
                                            provider_turn = provider_turn,
                                            elapsed_ms = timer.elapsed_ms(),
                                            sound_fenced = sound_fenced,
                                            stray_fenced = stray_fenced;
                                            "Suppressed unprompted phantom audio on silent followup turn"
                                        );
                                    }
                                    post_tool_output_suppressed = true;
                                    timer.trace.suppressed_audio_chunks = timer
                                        .trace
                                        .suppressed_audio_chunks
                                        .saturating_add(flushed_chunks);
                                    if suppress_post_tool_sound_audio
                                        || suppress_post_tool_action_audio
                                        || sound_fenced
                                        || stray_fenced
                                        || unprompted_followup
                                    {
                                        timer.trace.duplicate_leadin_suppressed = true;
                                    }
                                } else {
                                    provider_responded_in_turn = true;
                                    play_reply_pcm!(flushed);
                                }
                            }
                            let meta_asr_suppressed_turn = opening_guard.suppressed && !speaking_notified;
                            opening_guard.reset();
                            consecutive_zero_pcm_bytes = 0;
                            // INVARIANT: a recording never plays before someone has announced it. Ask
                            // the provider once more in the exact words, then give the recording up.
                            let mut unannounced = false;
                            if let Some(id) = pending_sound
                                && in_flight_tools.is_empty()
                                && !sound_announced_audio
                            {
                                if reintroduced_sound != Some(id)
                                    && !cancel_bg.load(Ordering::Acquire)
                                    && session.announce(&sound_introduction).await.unwrap_or(false)
                                {
                                    reintroduced_sound = Some(id);
                                    suppress_post_tool_sound_audio = false;
                                    suppress_post_tool_action_audio = false;
                                    let until = tokio::time::Instant::now() + SOUND_REINTRODUCTION_WAIT;
                                    pending_sound_release_deadline = Some(until);
                                    pending_sound_release_cap = Some(until + SOUND_REINTRODUCTION_WAIT);
                                    log::warn!(
                                        event = "quack_voice_sound_reintroduced",
                                        turn_id = turn_id;
                                        "The provider left a sound unannounced. Asked for the words once more"
                                    );
                                    continue;
                                }
                                unannounced = true;
                                pending_sound = None;
                                runtime.ctx.withdraw_sound(id);
                                ui_dirty.mark();
                                timer.trace.error_kind = Some("sound_unannounced".to_string());
                                log::warn!(
                                    event = "quack_voice_sound_unannounced",
                                    turn_id = turn_id;
                                    "Dropped a sound that nobody announced"
                                );
                            }
                            let turn_had_noise_misfire =
                                std::mem::take(&mut suppress_post_tool_noise_output);
                            let turn_had_succeeded_domain_tool =
                                std::mem::take(&mut succeeded_domain_tool_in_turn);
                            let turn_self_echo_suppressed =
                                std::mem::take(&mut self_echo_suppressed_in_turn);
                            let turn_echo_ratio = std::mem::take(&mut turn_self_echo_ratio);
                            pending_not_addressed_calls.clear();
                            pending_not_addressed_audio.clear();
                            pending_not_addressed_captions.clear();
                            let turn_side_talk =
                                side_talk.is_some_and(|(turn, _)| turn == provider_turn);
                            let turn_side_talk_superseded =
                                std::mem::take(&mut side_talk_superseded_by_speech);
                            if turn_side_talk {
                                pending_recognition.discard(&mut timer.trace, session.as_ref()).await;
                                if let Some(previous) = word_game_before_turn.take() {
                                    word_game = previous;
                                }
                            } else {
                                stale_side_talk_tail_fence = false;
                                word_game_before_turn = None;
                            }
                            if turn_had_noise_misfire
                                && !turn_had_succeeded_domain_tool
                                && !turn_side_talk
                            {
                                user_pcm_admitted_bg.store(false, Ordering::Release);
                                preserve_resume_bg.store(true, Ordering::Release);
                                not_addressed_closed = true;
                                abort_playback = true;
                                pill_bridge.clear();
                                dialogue(DialogueUpdate::Heard(String::new()));
                                abort_active_voice_playback(
                                    &mut audio_drain_task,
                                    &mut audio_drain_rx,
                                    &mut audio_feeder,
                                    &stream_bg,
                                );
                                break;
                            }
                            if std::mem::take(&mut resume_temporarily_unavailable) {
                                runtime.ctx.clear_resume_token();
                            }
                            let prompted = proactive_prompt_sent_in_turn || awaiting_unvoiced_tool_rotation_reply
                                || admission == Admission::NativeRequest || admission.is_local();
                            activity_input = Default::default();
                            activity_completed_locally = false;
                            after_display = if local_display_complete {
                                AfterDisplay::RetiringReply
                            } else {
                                AfterDisplay::Ordinary
                            };
                            provider_turn = provider_turn.wrapping_add(1);
                            // A local move interrupted the provider just like a local
                            // barge-in. Pair its late acknowledgement with this rotation.
                            local_barge_in_generation = local_display_complete.then_some(provider_turn);
                            admission = Admission::Pending;
                            // Side talk leaves a question open for whoever it was asked.
                            if !turn_side_talk {
                                asked_a_question = !runtime.stage_led_game_visible()
                                    && answer.trim_end().ends_with('?');
                            }
                            tool_loop_guard.reset();
                            native_revision_until = None;
                            native_revision_cap = None;
                            last_input_transcript_at = None;
                            let playback_pending =
                                audio_feeder.is_some() || stream_bg.lock().unwrap().is_some();

                            timer.trace.dropped_pcm_frames = take_turn_dropped_pcm();
                            timer.trace.go_away = go_away_received;
                            timer.trace.turn_complete_seen = true;
                            let has_prev_output =
                                !last_assistant_output.is_empty() && !heard.trim().is_empty();
                            let (input_class, _output_class) = stamp_turn_transcript_telemetry(
                                &mut timer.trace,
                                &heard,
                                &answer,
                                saw_user_input_transcript,
                                turn_echo_ratio,
                                has_prev_output,
                                local_barge_in_retracted_bg.swap(false, Ordering::AcqRel),
                            );
                            timer.trace.repeated_unprompted_reply = !prompted && previous_reply_audible
                                && quack_agent::health::unprompted_repeat(
                                    &last_assistant_output, &answer, &timer.trace,
                                );
                            previous_reply_audible = timer.trace.first_audio_ms.is_some()
                                && !answer.trim().is_empty() && !meta_asr_suppressed_turn
                                && !post_tool_output_suppressed;
                            let this_turn_draining = playback_pending
                                && audio_drain_rx.is_none()
                                && timer.trace.first_audio_ms.is_some();
                            if this_turn_draining {
                                // Buffered TTS audio from THIS turn is still draining on speaker
                                // after TurnComplete: stamp pre-TurnComplete frames onto this
                                // speaking turn and hand playback-tail ownership to its key until
                                // AudioDrained or interruption.
                                flush_draining_barge_in_vad();
                                let drain_key = timer.trace.key();
                                stamp_live_acoustics_with_mode(
                                    &mut timer.trace,
                                    Some(drain_key),
                                    false,
                                );
                            } else if audio_drain_rx.is_some() {
                                // An earlier speaking turn is still draining while this quiet
                                // follow-up completed; preserve that earlier turn's DrainingTurn
                                // ownership so none of its playback-tail frames are stolen.
                                stamp_live_acoustics_with_mode(&mut timer.trace, None, true);
                            } else {
                                stamp_live_acoustics(&mut timer.trace);
                            }
                            if quack_agent::trace::trace_transcripts_opt_in()
                                && !memory_socket_used
                                && !memory_request.used_memory()
                            {
                                let summary = format!(
                                    "heard_len={} answer_len={}",
                                    heard.trim().len(),
                                    answer.trim().len()
                                );
                                timer.trace.scrubbed_summary = Some(summary);
                            }
                            let delivered_audio = timer.trace.first_audio_ms.is_some();
                            let turn_post_tool_audio = timer.trace.audio_chunks_post_tool > 0;
                            let turn_confirmable = !turn_side_talk
                                && !turn_self_echo_suppressed
                                && !meta_asr_suppressed_turn
                                && !turn_had_noise_misfire
                                && (turn_had_succeeded_domain_tool
                                    || !answer.trim().is_empty()
                                    || delivered_audio)
                                && is_turn_confirmable_for_wake(
                                    input_class,
                                    &answer,
                                    turn_had_succeeded_domain_tool,
                                    turn_self_echo_suppressed,
                                );
                            if turn_confirmable {
                                confirm_turn_wake_once(
                                    &mut turn_wake_confirmed,
                                    &mut completed_confirmed_turns_in_session,
                                    &completed_confirmed_turns_bg,
                                    &wake_outcome_bg,
                                    &mut timer,
                                );
                                side_talk = None;
                                side_talk_dismissals = 0;
                            }
                            turn_wake_confirmed = false;
                            turn_used_chime_ack = false;
                            turn_started_silent_media_playback = false;
                            let turn_status = if turn_self_echo_suppressed {
                                "self_echo"
                            } else if unannounced {
                                "error"
                            } else if turn_side_talk {
                                "not_addressed"
                            } else {
                                "ok"
                            };
                            stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
                            flush_turn_usage(
                                session.as_ref(),
    &mut turn_usage,
    &mut step_usage,
    &mut timer,
    active_usage_provider,
    &voice_model_id,
    true,
);
                            game_stage::note_unsolicited_game_tts_before_trace(
                                &runtime,
                                turn_side_talk,
                                saw_user_input_transcript,
                                timer.trace.audio_chunks_pre_tool,
                                timer.trace.audio_chunks_post_tool,
                            );
                            runtime.ctx.traces.push(timer.finish(turn_status));
                            timer = ActiveTurnTimer::start(
                                turn_id,
                                runtime.ctx.sessions.current_presentation_id(),
                            );
                            turn_origin_ms_since_session = reset_local_vad_eos_for_next_turn();
                            timer.trace.spatial_epoch = Some(spatial_epoch);
                            timer.trace.trigger = Some("followup".to_string());
                            timer.trace.language_hint = wake_language_hint.clone();
                            timer.trace.resumed = true;
                            stamp_session_trace_metadata(
                                &mut timer.trace,
                                git_sha.as_deref(),
                                wake_pack_sha256.as_deref(),
                                &voice_model_id,
                                &prompt_sha256,
                                &session_id,
                                wake_detection.as_ref(),
                                wake_mode_owned.as_deref(),
                            );
                            timer.mark_ws_ready();
                            thinking_from_provisional_eos = false;
                            let preserve_barge_in_fence = barge_in_fence_until_input
                                && !saw_user_input_transcript
                                && !provider_responded_in_turn;
                            provider_responded_in_turn = false;
                            proactive_prompt_sent_in_turn = false;
                            unprompted_followup_logged_in_turn = false;
                            saw_user_input_transcript = false;
                            saw_live_snapshot_words = false;
                            saw_input_transcript_bg.store(false, Ordering::Release);
                            barge_in_fence_until_input = preserve_barge_in_fence;
                            silent_ack_request_end = None;
                            silent_ack_uttr_finalized = false;
                            media_stop_succeeded_turn = None;
                            media_stop_done_rx = None;
                            canvas_show_done_rx = None;
                            user_utterance_gen = user_utterance_gen.wrapping_add(1);
                            canvas_show_gen = None;
                            // Siblings can settle after TurnComplete while the spoken lead-in drains.
                            user_pcm_admitted_bg.store(false, Ordering::Release);
                            spurious_pre_output_interrupt = false;
                            wedged_signal_bg
                                .store(resume_temporarily_unavailable, Ordering::Release);
                            tool_completed_in_turn = false;
                            silent_tool_turn_complete_skipped = false;
                            suppress_post_tool_sound_audio = false;
                            finishing_reply = false;
                            sound_announced_audio = false;
                            voiced_pre_tool_audio = false;
                            suppress_post_tool_action_audio = false;
                            let turn_had_action_launch =
                                std::mem::take(&mut turn_had_clean_action_launch);
                            let turn_post_tool_caption =
                                std::mem::take(&mut saw_post_tool_caption);
                            turn_had_non_launch_tool = false;
                            turn_had_non_sound_tool = false;
                            let turn_had_chime_ack =
                                std::mem::take(&mut suppress_post_tool_chime_audio);
                            let turn_output_suppressed =
                                std::mem::take(&mut post_tool_output_suppressed)
                                    || meta_asr_suppressed_turn;
                            let sound_still_active = pending_sound.or(draining_sound).is_some_and(|id| {
                                runtime.ctx.sounds.active().is_some_and(|sound| {
                                    sound.playing
                                        && !sound.audio_stopped
                                        && sound.presentation_id == id
                                })
                            });
                            if sound_still_active {
                                sound_post_turn_fence = true;
                                post_tool_stray_fence.lift();
                                awaiting_unvoiced_tool_rotation_reply = false;
                            } else if should_arm_post_tool_stray_fence(
                                turn_had_succeeded_domain_tool,
                                false,
                                turn_post_tool_audio || turn_post_tool_caption,
                                turn_had_action_launch,
                            ) {
                                post_tool_stray_fence.arm();
                                awaiting_unvoiced_tool_rotation_reply = false;
                            } else {
                                awaiting_unvoiced_tool_rotation_reply =
                                    should_await_unvoiced_tool_rotation_reply(
                                        turn_had_succeeded_domain_tool,
                                        false,
                                        turn_post_tool_audio || turn_post_tool_caption,
                                        turn_had_action_launch,
                                        turn_output_suppressed,
                                    );
                            }
                            if std::mem::take(&mut defer_end_until_reply) {
                                pending_turn_closure = Some(crate::duplex::TurnClosurePolicy::CloseMicPreserveSession);
                            } else if !runtime.ctx.conversation_ended_preserves_resume(turn_id)
                                && let Some(policy) = game_stage::resolve_stage_led_turn_closure(
                                    &runtime,
                                    &turn_tool_outcomes,
                                    turn_output_suppressed,
                                    turn_had_chime_ack,
                                    turn_side_talk,
                                )
                            {
                                pending_turn_closure = Some(policy);
                            }
                            turn_tool_outcomes.clear();
                            pill_bridge.finish_receipt(&runtime.ctx.settings.get().active_app);
                            let (heard, answer) =
                                (std::mem::take(&mut heard), std::mem::take(&mut answer));
                            let save_shared_history = memory_request.allows_shared_history();
                            memory_request.close_tools();
                            if std::mem::take(&mut finalized_input) && !turn_side_talk {
                                memory_request.finish(&heard);
                            } else {
                                memory_request.cancel();
                            }
                            memory_request = runtime.ctx.voice_memory.begin_request();
                            *capture_bg.lock().unwrap() = VoiceCapture::new(
                                memory_request.clone(),
                                memory_input_blocked_bg.clone(),
                                CaptureWindow::WaitingForPlayback,
                            );
                            let locale = runtime.ctx.locale();
                            if !turn_side_talk
                                && let Some(resolved) = reply_language.resolve(&heard, &locale)
                            {
                                last_session_reply_lang = Some(resolved.to_string());
                            }
                            if let Some(presentation) = parent_question.take()
                                && delivered_audio && !turn_side_talk && !turn_self_echo_suppressed
                                && !turn_output_suppressed && !meta_asr_suppressed_turn
                                && runtime.ctx.sound_requests.arm_voice(presentation, turn_id, &answer)
                            {
                                asked_a_question = true;
                            }
                            let committed_pill = std::mem::take(&mut last_turn_pill_text);
                            if youtube_play_recheck_at(youtube_play_hold_deadline).is_none() {
                                youtube_play_hold_deadline = None;
                            }
                            let receipt = ((turn_had_chime_ack
                                || turn_output_suppressed
                                || ((sound_still_active || turn_had_action_launch)
                                    && answer.trim().is_empty()
                                    && !delivered_audio))
                                && !meta_asr_suppressed_turn)
                                .then_some(committed_pill);
                            if !turn_self_echo_suppressed
                                && !meta_asr_suppressed_turn
                                && !turn_output_suppressed
                            {
                                let clean_answer =
                                    quack_agent::voice::sanitize_transcript_text(&answer);
                                if !clean_answer.trim().is_empty() {
                                    last_assistant_output = clean_answer;
                                    if !playback_pending && audio_drain_rx.is_none() {
                                        last_assistant_playback_ended_at = Some(Instant::now());
                                    } else {
                                        last_assistant_playback_ended_at = None;
                                    }
                                }
                            }
                            if turn_self_echo_suppressed || turn_side_talk {
                                dialogue(DialogueUpdate::Heard(String::new()));
                                dialogue(DialogueUpdate::Answer(String::new()));
                            } else {
                                complete_exchange(
                                    &heard, &answer, receipt, delivered_audio,
                                    playback_pending || audio_drain_rx.is_some(),
                                    save_shared_history && !memory_socket_used && !meta_asr_suppressed_turn,
                                    turn_output_suppressed || turn_had_chime_ack,
                                    reply_language.caption_languages(&locale),
                                );
                            }
                            reply_language = TurnReplyLanguage::default();
                            next_input_complete = false;
                            if memory_socket_used {
                                // Teardown drains the existing reply and keeps touch Stop usable.
                                private_reply_complete = true;
                                break;
                            }
                            if audio_drain_rx.is_some() {
                                if turn_side_talk_superseded {
                                    side_talk = None;
                                }
                                draining_sound = pending_sound.take().or(draining_sound);
                                if draining_sound.is_some() {
                                    let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                }
                                continue;
                            }
                            if playback_pending {
                                draining_sound = pending_sound.take();
                                // Pause mic uplink immediately while a sound playback turn's
                                // spoken lead-in drains so speaker echo never re-triggers VAD.
                                if draining_sound.is_some() {
                                    let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                }
                                // Drain buffered playback asynchronously so `select!` stays 100%
                                // responsive to barge-in (`Interrupted`) and `cancel` while the
                                // tail of the spoken reply plays out.
                                if let Some(prev) = audio_drain_task.take() {
                                    prev.abort();
                                }
                                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                                let drain = drain_voice_audio(
                                    stream_bg.clone(), player.clone(), cancel_bg.clone(), audio_feeder.take(),
                                );
                                let handle = tokio::spawn(async move {
                                    drain.await;
                                    let _ = done_tx.send(());
                                });
                                audio_drain_task = Some(handle);
                                audio_drain_rx = Some(done_rx);
                            } else {
                                draining_sound = pending_sound.take();
                                if draining_sound.is_some() {
                                    let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                }
                                post_tool_stray_fence.start_window(Instant::now());
                                turn_complete_pending = true;
                            }
                        }
                        Ok(None) => break,
                        Ok(Some(VoiceEvent::Error(err))) => {
                            post_connect_billing_depleted |= record_voice_error(
                                &mut timer.trace,
                                "quack_voice_stream_error",
                                &err,
                            );
                            outcome_ok = false;
                            break;
                        }
                        Ok(Some(_)) => {}
                        Err(err) => {
                            if !cancel_bg.load(Ordering::Acquire) {
                                if turn_idle && is_idle_next_event_timeout(&err) {
                                    idle_timeout_closed = true;
                                    outcome_ok = true;
                                    log::info!(
                                        event = "quack_voice_idle_timeout",
                                        turn_id = turn_id;
                                        "Project Quack voice session timed out quietly while idle (resume token preserved)"
                                    );
                                } else {
                                    post_connect_billing_depleted |= record_voice_error(
                                        &mut timer.trace,
                                        "quack_voice_stream_error",
                                        &err,
                                    );
                                    outcome_ok = false;
                                }
                            }
                            break;
                        }
                    }
                }
                if !thinking_notified && !speaking_notified
                    && audio_drain_rx.is_none() && in_flight_tools.is_empty()
                    && let Some(request) = sound_job.as_ref()
                    && let Some(pack) = request.ready_pack(&runtime, turn_id)
                    && let Some(id) = runtime.ctx.sessions
                        .begin_presentation_if_current(request.presentation_id)
                {
                    let request = sound_job.take().unwrap();
                    let parent = if request.original_app == "sounds" { "sounds" } else { "clock" };
                    if let Ok(presentation) = runtime.ctx.sounds.play_pack_entry_with_options(
                        id, pack, &request.lang, parent, true,
                    ) {
                        let settings = runtime.ctx.settings.get();
                        if cancel_bg.load(Ordering::Acquire)
                            || !runtime.ctx.sessions.can_surface_async_result(turn_id, id)
                            || settings.focus_mode.is_quiet()
                            || settings.active_app != request.original_app
                        {
                            runtime.ctx.sounds.stop_presentation(id);
                        } else {
                            voice_sound = Some(id);
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let _ = runtime.ctx.pack_index.mark_played(&presentation.pack_id, now);
                            let _ = runtime.ctx.youtube.stop();
                            let _ = runtime.ctx.settings.set_active_app("sounds");
                            if request.announced {
                                // The creation turn already spoke a voiced introduction
                                // (e.g. "I'll make a whale sound."); release directly without
                                // prompting the provider for a duplicate announcement.
                                let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                sound_boundary.store(id, Ordering::Release);
                            } else {
                                let intro = quack_agent::voice::format_sound_lead_in(
                                    &presentation.title,
                                    Some(&request.lang),
                                );
                                if !cancel_bg.load(Ordering::Acquire)
                                    && session.announce(&intro).await.unwrap_or(false)
                                {
                                    pending_sound = Some(id);
                                    sound_introduction = intro;
                                    reintroduced_sound = Some(id);
                                    sound_announced_audio = false;
                                    voiced_pre_tool_audio = false;
                                    // Grant explicit prompt admission so PendingRecognition and
                                    // follow-up guards do not discard the authorized announcement.
                                    proactive_prompt_sent_in_turn = true;
                                    admission = Admission::Heard;
                                    suppress_post_tool_sound_audio = false;
                                    suppress_post_tool_action_audio = false;
                                    sound_post_turn_fence = false;
                                    pending_recognition = PendingRecognition::default();
                                    opening_guard.reset();
                                    let until = tokio::time::Instant::now() + SOUND_REINTRODUCTION_WAIT;
                                    pending_sound_release_deadline = Some(until);
                                    pending_sound_release_cap = Some(until + SOUND_REINTRODUCTION_WAIT);
                                    let _ = core_tx.send(CoreEvent::QuackVoicePauseMic);
                                } else {
                                    runtime.ctx.withdraw_sound(id);
                                    log::warn!(
                                        event = "quack_voice_async_sound_unannounced",
                                        turn_id = turn_id;
                                        "Withdrew async Sound Pack audio because no announcement channel was available"
                                    );
                                }
                            }
                            ui_dirty.mark();
                        }
                    }
                }
            }

            {
                let mut capture = capture_bg.lock().unwrap();
                memory_socket_used |= capture.request.used_memory();
                capture.cancel();
            }
            if memory_socket_used && !private_reply_complete {
                dialogue(DialogueUpdate::ForgetThread);
            }
            uplink_task.abort();
            for (_, tool) in in_flight_tools.drain() {
                tool.handle.abort();
            }
            in_flight_tool_active_bg.store(false, Ordering::Release);
            if let Some(id) = pending_sound.or(draining_sound).or_else(|| {
                cancel_bg.load(Ordering::Acquire).then_some(voice_sound).flatten()
            }) {
                runtime.ctx.sounds.stop_presentation(id);
                let _ = runtime.ctx.ambient.stop_if_owner(id);
                ui_dirty.mark();
            }
            let preserve_idle = preserve_resume_bg.load(Ordering::Acquire) || idle_timeout_closed;
            let idle_after_confirmed_speech =
                speech_seen_before_idle_bg.load(Ordering::Acquire);
            let no_response = !provider_responded_in_turn && !succeeded_domain_tool_in_turn;
            if outcome_ok
                && no_response
                && timer.trace.server_vad_eos_ms.is_some()
                && !cancel_bg.load(Ordering::Acquire)
                && !go_away_rotated
                && !not_addressed_closed
                && !empty_post_eos_closed
                && !closed_for_terminal_action
                && !closed_for_silent_ack
                && !self_echo_suppressed_in_turn
            {
                outcome_ok = false;
                if timer.trace.error_kind.is_none() {
                    timer.trace.error_kind = Some("post_eos_no_response".to_string());
                }
                log::warn!(
                    event = "quack_voice_post_eos_no_response",
                    turn_id = turn_id,
                    server_vad_eos_ms = timer.trace.server_vad_eos_ms;
                    "Voice session exited after server VAD EOS with no provider response"
                );
            }
            if !outcome_ok
                && !cancel_bg.load(Ordering::Acquire)
                && !go_away_rotated
                && !not_addressed_closed
                && !empty_post_eos_closed
                && !closed_for_terminal_action
                && !closed_for_silent_ack
                && !self_echo_suppressed_in_turn
                && let Some(provider_kind) = connected_provider_kind
                && let Some(cooldown) = Self::post_connect_failure_cooldown(
                    timer.trace.error_kind.as_deref(),
                    no_response,
                )
            {
                if let Ok(mut cds) = provider_cooldowns_bg.lock() {
                    cds.insert(provider_kind, Instant::now() + cooldown);
                }
                if post_connect_billing_depleted {
                    runtime.ctx.record_voice_provider_billing_cooldown(
                        active_usage_provider,
                        "billing_depleted",
                        cooldown.as_secs(),
                    );
                } else {
                    runtime.ctx.record_voice_provider_cooldown(
                        active_usage_provider,
                        cooldown.as_secs(),
                    );
                }
                log::warn!(
                    event = "voice_provider_post_connect_cooldown",
                    provider = active_usage_provider,
                    error_kind = timer.trace.error_kind.as_deref(),
                    cooldown_secs = cooldown.as_secs();
                    "Cooled down voice provider after post-connect stream failure with no response"
                );
            }
            // Only declare a resumed session wedged when provider-side evidence exists
            // (`InputTranscript`, `ResumeUnavailable`, or spurious pre-output `Interrupted`).
            // Local VAD ambient chatter without `saw_user_input_transcript` must NOT wipe the
            // `ResumeToken` or trigger replay storms.
            let wedged = !go_away_rotated
                && timer.trace.error_kind.as_deref() != Some("billing_depleted")
                && !not_addressed_closed
                && !empty_post_eos_closed
                && !closed_for_terminal_action
                && !closed_for_silent_ack
                && !pcm24k_zero_dropout_triggered
                && !self_echo_suppressed_in_turn
                && ((resume_temporarily_unavailable && (!outcome_ok || no_response))
                    || (session_resumed_from_token
                        && no_response
                        && (spurious_pre_output_interrupt || saw_user_input_transcript)));
            if wedged {
                outcome_ok = false;
                wedged_resume_bg.store(true, Ordering::Release);
                log::warn!(
                    event = "quack_voice_resumed_session_wedged",
                    turn_id = turn_id,
                    spurious_interrupt = spurious_pre_output_interrupt,
                    saw_transcript = saw_user_input_transcript,
                    idle_after_speech = idle_after_confirmed_speech,
                    resume_unavailable = resume_temporarily_unavailable;
                    "Live session stalled on a non-resumable checkpoint"
                );
            }
            silent_ack_fence_bg.reset_on_exit();
            if runtime.ctx.sessions.is_turn_current(turn_id) {
                if should_clear_resume_token_on_exit(
                    outcome_ok,
                    recognition_transport,
                    memory_socket_used,
                    cancel_bg.load(Ordering::Acquire),
                    preserve_idle,
                    runtime.ctx.is_conversation_ended(turn_id),
                    resume_temporarily_unavailable || wedged || pcm24k_zero_dropout_triggered,
                    go_away_rotated,
                ) {
                    runtime.ctx.clear_resume_token();
                } else if not_addressed_closed && completed_confirmed_turns_in_session == 0 {
                    // A pure false-wake / side-talk session with zero confirmed turns closes right
                    // after `conversation_end(not_addressed)` without waiting for a server
                    // `TurnComplete`. Restore any pre-turn resume token (or clear when none
                    // existed) so a half-aborted `not_addressed`-only session never wedges the
                    // next wake turn or leaks overheard side-talk into a later conversation.
                    match prior_resume_handle.as_deref() {
                        Some(prior) => runtime
                            .ctx
                            .sessions
                            .set_resume_token_with_language(prior.to_string(), Some(&turn_lang_key)),
                        None => runtime.ctx.clear_resume_token(),
                    }
                }
                sound_boundary.store(0, Ordering::Release);
                runtime.ctx.sessions.mark_closed();
            }
            uplink_task.abort();
            let close_fut = session.close();
            tokio::pin!(close_fut);
            let cancel_notified = wake_bg.notified();
            tokio::pin!(cancel_notified);
            cancel_notified.as_mut().enable();
            if cancel_bg.load(Ordering::Acquire) {
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut close_fut).await;
            } else {
                tokio::select! {
                    _ = &mut close_fut => {}
                    _ = &mut cancel_notified => {
                        let _ = tokio::time::timeout(Duration::from_millis(500), &mut close_fut).await;
                    }
                }
            }

            if cancel_bg.load(Ordering::Acquire) || abort_playback {
                abort_active_voice_playback(
                    &mut audio_drain_task,
                    &mut audio_drain_rx,
                    &mut audio_feeder,
                    &stream_bg,
                );
            } else {
                if let Some(handle) = audio_drain_task.take() {
                    let _ = handle.await;
                }
                drain_voice_audio(
                    stream_bg.clone(), player.clone(), cancel_bg.clone(), audio_feeder.take(),
                ).await;
                stream_bg.lock().unwrap().clear_playing();
            }

            if private_reply_complete {
                dialogue(DialogueUpdate::ForgetThread);
            }
            let dropped = dropped_bg.load(Ordering::Relaxed);
            if dropped > 0 {
                log::warn!(
                    event = "quack_voice_pcm_dropped",
                    turn_id = turn_id,
                    dropped_frames = dropped;
                    "Project Quack voice turn {turn_id} dropped {dropped} mic PCM frame(s)"
                );
            }

            // A follow-up that heard local speech but no words or response closed
            // cleanly. Label only its trace, leaving resume and cooldown decisions intact.
            idle_timeout_closed |= outcome_ok
                && idle_after_confirmed_speech
                && timer.trace.trigger.as_deref() == Some("followup")
                && !saw_user_input_transcript
                && !saw_live_snapshot_words
                && no_response
                && !not_addressed_closed
                && !closed_for_terminal_action
                && !closed_for_silent_ack
                && !self_echo_suppressed_in_turn;
            let status = if self_echo_suppressed_in_turn && !cancel_bg.load(Ordering::Acquire) {
                "self_echo"
            } else {
                live_voice_trace_status(
                    cancel_bg.load(Ordering::Acquire),
                    preserve_idle,
                    not_addressed_closed,
                    idle_timeout_closed,
                    outcome_ok,
                )
            };
            let has_prev_output = !last_assistant_output.is_empty() && !heard.trim().is_empty();
            let (input_class, _output_class) = stamp_turn_transcript_telemetry(
                &mut timer.trace,
                &heard,
                &answer,
                saw_user_input_transcript,
                turn_self_echo_ratio,
                has_prev_output,
                local_barge_in_retracted_bg.swap(false, Ordering::AcqRel),
            );
            stamp_live_acoustics(&mut timer.trace);
            if stop_phrase_barge_in_bg.swap(false, Ordering::AcqRel) {
                timer
                    .trace
                    .barge_in_source
                    .set_trace_barge_in_source(BargeInSource::StopPhrase);
            }
            timer.trace.wedged_resume_triggered = wedged;
            let override_kind = wake_feedback_override_bg.load(Ordering::Acquire);
            if override_kind == 1 {
                timer
                    .trace
                    .wake_feedback
                    .set_trace_wake_feedback(WakeFeedbackKind::DeadAir);
                if completed_confirmed_turns_in_session == 0 {
                    wake_outcome_bg.store(2, Ordering::Release);
                }
            } else if override_kind == 2 {
                timer
                    .trace
                    .wake_feedback
                    .set_trace_wake_feedback(WakeFeedbackKind::Stopped);
                if completed_confirmed_turns_in_session == 0 {
                    wake_outcome_bg.store(2, Ordering::Release);
                }
            } else if override_kind == 3 {
                if completed_confirmed_turns_in_session == 0 {
                    timer
                        .trace
                        .wake_feedback
                        .set_trace_wake_feedback(WakeFeedbackKind::RejectedFp);
                    wake_outcome_bg.store(2, Ordering::Release);
                } else {
                    timer
                        .trace
                        .wake_feedback
                        .set_trace_wake_feedback(WakeFeedbackKind::Confirmed);
                    wake_outcome_bg.store(1, Ordering::Release);
                }
            } else if not_addressed_closed {
                if completed_confirmed_turns_in_session > 0 {
                    timer
                        .trace
                        .wake_feedback
                        .set_trace_wake_feedback(WakeFeedbackKind::NotAddressedFollowup);
                    wake_outcome_bg.store(1, Ordering::Release);
                } else {
                    timer
                        .trace
                        .wake_feedback
                        .set_trace_wake_feedback(WakeFeedbackKind::RejectedFp);
                    wake_outcome_bg.store(2, Ordering::Release);
                }
            } else if status == "ok"
                && !self_echo_suppressed_in_turn
                && (succeeded_domain_tool_in_turn
                    || !answer.trim().is_empty()
                    || timer.trace.first_audio_ms.is_some())
                && is_turn_confirmable_for_wake(
                    input_class,
                    &answer,
                    succeeded_domain_tool_in_turn,
                    self_echo_suppressed_in_turn,
                )
            {
                confirm_turn_wake_once(
                    &mut turn_wake_confirmed,
                    &mut completed_confirmed_turns_in_session,
                    &completed_confirmed_turns_bg,
                    &wake_outcome_bg,
                    &mut timer,
                );
            }
            timer.trace.dropped_pcm_frames = take_turn_dropped_pcm();
            timer.trace.go_away = go_away_received;
            stamp_local_vad_eos(&mut timer, turn_origin_ms_since_session);
            flush_turn_usage(
                session.as_ref(),
                &mut turn_usage,
                &mut step_usage,
                &mut timer,
                active_usage_provider,
                &voice_model_id,
                closed_for_silent_ack && !closed_for_terminal_action && outcome_ok,
            );
            if !outcome_ok {
                publish_terminal_error(&timer.trace);
            }
            if !closed_for_terminal_action {
                runtime.ctx.traces.push(timer.finish(status));
            }
            ui_dirty.mark();
            drop(activity);
            if !cancel_bg.load(Ordering::Acquire) {
                let _ = core_tx.send(CoreEvent::QuackVoiceDone {
                    turn_id: initial_turn_id,
                    ok: outcome_ok,
                });
            }
        });

        Ok(LiveVoiceTurnHandle {
            pcm_tx,
            uplink_budget,
            memory_capture,
            memory_input_blocked,
            dialogue_tx,
            cancel,
            outbound_fence,
            preserve_resume,
            speech_seen_before_idle,
            cancel_wake,
            local_barge_in,
            barge_in_pace_bytes,
            barge_in_wake,
            voice_stream,
            dropped_pcm_frames,
            user_pcm_admitted,
            wake_outcome,
            was_resumed,
            terminal_error,
            wedged_resume,
            pcm24k_zero_dropout,
            saw_input_transcript,
            wedged_signal,
            completed_confirmed_turns,
            wake_feedback_override,
            local_barge_in_retracted,
            stop_phrase_barge_in,
            mic_snr_db_bits,
            barge_in_vad,
            session_origin,
            local_vad_eos_ms_since_session,
            local_eos_seq,
            local_eos_armed_gen,
            local_vad_eos_explicit,
            local_speech_confirmed,
            local_vad_eos_fallback,
            silent_ack_fence,
            in_flight_tool_active,
            ws_connected,
            turn_id: initial_turn_id,
        })
    }

    /// Executes one direct voice turn.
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
            let spatial_epoch = self.runtime.ctx.traces.begin_spatial_turn();
            let presentation_id = sessions.current_presentation_id();
            let mut timer = ActiveTurnTimer::start(turn_id, presentation_id);
            timer.trace.spatial_epoch = Some(spatial_epoch);
            timer
                .trace
                .voice_model_id
                .set_trace_str(self.model.clone());
            timer.trace.session_id = Some(turn_id);
            if let Some(sha) = resolve_runtime_git_sha() {
                timer.trace.git_sha.set_trace_str(sha);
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
            let mut seen_tool_calls = VoiceToolCallIds::default();
            let mut stale_events_dropped = 0usize;
            let mut turn_usage = quack_agent::api_usage::TurnTokenUsage::default();
            let mut step_usage = quack_agent::api_usage::TurnTokenUsage::default();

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
                    VoiceEvent::ResumeUnavailable => {
                        sessions.clear_resume_token();
                    }
                    VoiceEvent::InputTranscript(s) => {
                        input_transcript.push_str(&s);
                    }
                    VoiceEvent::InputSpeechStarted | VoiceEvent::InputDelegated | VoiceEvent::InputLocalLookup
                    | VoiceEvent::InputTranscriptSnapshot(_) => {}
                    VoiceEvent::InputSpeechEnded => timer.mark_server_vad_eos(),
                    VoiceEvent::InputTranscriptComplete(transcript) => {
                        if let Some(transcript) = transcript {
                            input_transcript = transcript;

                        }
                    }
                    VoiceEvent::InputTranscriptRevised(transcript) => {
                        if !transcript.trim().is_empty() {
                            input_transcript = transcript;
                        }
                    }
                    VoiceEvent::OutputTranscript(s) => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        output_transcript.push_str(&s);
                    }
                    VoiceEvent::ToolSpeechBlocked => {}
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
                        mut arguments,
                    } => {
                        if !sessions.is_turn_current(turn_id) {
                            stale_events_dropped += 1;
                            continue;
                        }
                        match seen_tool_calls.accept(&call_id) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(error) => {
                                let _ = session.close().await;
                                return Err(error.to_owned());
                            }
                        }
                        timer.mark_tool_call();
                        let started_ms = timer.elapsed_ms();
                        remove_model_confirmation(&mut arguments);
                        let label = arguments["label"].as_str().map(str::to_owned);
                        let res = self
                            .runtime
                            .invoke(CallerPrincipal::FamilyVoice, &name, arguments)
                            .await;
                        timer.mark_tool_done();
                        if res.ok && res.tool == "timer.set" {
                            timer.observe_timer_set(label.as_deref().unwrap_or_default(), &res.output);
                        }
                        if res.tool == "sounds.play" && res.ok {
                            timer.mark_first_frame();
                        }
                        timer.trace.tools.push(self.runtime.voice_tool_trace(&res, started_ms));
                        // Only deliver tool output back if this turn has not been superseded.
                        if sessions.is_turn_current(turn_id) {
                            session
                                .send_tool_response(&call_id, &name, res.output.clone())
                                .await?;
                            turn_usage.add(&std::mem::take(&mut step_usage));
                        } else {
                            stale_events_dropped += 1;
                        }
                        tool_calls.push(res);
                    }
                    VoiceEvent::ToolCallCancelled(_) => {}
                    VoiceEvent::GoAway { time_left_ms } => {
                        log::warn!(
                            event = "quack_direct_voice_go_away",
                            time_left_ms = time_left_ms;
                            "direct voice turn received GoAway (time_left_ms={time_left_ms:?})"
                        );
                    }
                    VoiceEvent::UsageMetadata(usage) => {
                        step_usage.absorb_cumulative(&usage);
                    }
                    VoiceEvent::Interrupted => {
                        sessions.barge_in();
                        timer.mark_barge_in();
                        timer.trace.barge_in_count =
                            timer.trace.barge_in_count.saturating_add(1);
                        timer
                            .trace
                            .barge_in_source
                            .set_trace_barge_in_source(BargeInSource::ServerVad);
                        interrupted = true;
                        break;
                    }
                    VoiceEvent::TurnComplete => {
                        timer.trace.turn_complete_seen = true;
                        break;
                    }
                    VoiceEvent::Error(err_msg) => {
                        let _ = stamp_turn_transcript_telemetry(
                            &mut timer.trace,
                            &input_transcript,
                            &output_transcript,
                            !input_transcript.trim().is_empty(),
                            0.0,
                            false,
                            false,
                        );
                        self.runtime.ctx.traces.push(timer.finish("error"));
                        return Err(err_msg);
                    }
                }
            }

            let status = if interrupted { "interrupted" } else { "ok" };
            let _ = stamp_turn_transcript_telemetry(
                &mut timer.trace,
                &input_transcript,
                &output_transcript,
                !input_transcript.trim().is_empty(),
                0.0,
                false,
                false,
            );
            turn_usage.add(&std::mem::take(&mut step_usage));
            if !turn_usage.is_empty() {
                let cost = self.runtime.ctx.api_usage.record(
                    quack_agent::api_usage::ApiUsageEvent::new(
                        "gemini",
                        &self.model,
                        quack_agent::api_usage::UsageModality::VoiceLive,
                        turn_usage.clone(),
                        1,
                        0,
                    ),
                );
                timer.record_token_usage(&turn_usage, cost);
            }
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
}

fn drain_voice_audio(
    stream: Arc<Mutex<VoiceStreamSlot>>,
    player: Player,
    cancel: Arc<AtomicBool>,
    feeder: Option<VoiceAudioFeeder>,
) -> impl Future<Output = ()> {
    // Bind the stream before spawning. A new answer can own the shared
    // handle by the time the feeder finishes or this task first runs.
    let draining = stream.lock().unwrap().clone_stream();
    async move {
        if let Some(mut feeder) = feeder {
            feeder.tx.take();
            let _ = feeder.task.await;
        }
        let Some(draining) = draining else {
            stream.lock().unwrap().clear_if_none();
            return;
        };
        draining.finish();
        let deadline = Instant::now() + draining.queued() + Duration::from_secs(2);
        while player.is_active(draining.id()) {
            if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                draining.abort();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stream.lock().unwrap().clear_if_same(&draining);
    }
}

/// Recognizes short EN/HE/RU lookup filler openings ("Let me check...", "One moment...",
/// "רגע...", "אני בודק...", "Секунду...") so [`OpeningResponseAudioGuard`] holds their audio
/// inside its existing `280 ms` buffer; if a query tool call arrives within that window, the
/// filler is discarded cleanly so only the actual post-tool answer plays.
const PRE_TOOL_QUERY_FILLERS: &[&str] = &[
    "let me check",
    "i'll check",
    "i will check",
    "one moment",
    "one second",
    "just a second",
    "just a moment",
    "hold on",
    "sure, let me check",
    "sure, one moment",
    "sure, one second",
    "sure",
    "רגע",
    "שנייה",
    "שניה",
    "בודק",
    "בודקת",
    "אני בודק",
    "אני בודקת",
    "בוא נבדוק",
    "בטח",
    "בטח, רגע",
    "בטח, שנייה",
    "בטח, שניה",
    "בטח, בודק",
    "בטח, אני בודק",
    "רגע, בודק",
    "רגע, בודקת",
    "רגע, אני בודק",
    "רגע, אני בודקת",
    "שנייה, בודק",
    "שניה, בודק",
    "секунду",
    "секундочку",
    "минутку",
    "сейчас проверю",
    "проверяю",
    "посмотрю",
];

fn normalize_query_filler_text(text: &str) -> Option<String> {
    let trimmed = text
        .trim()
        .trim_start_matches(|c: char| matches!(c, '"' | '\'' | '“' | '‘' | '!' | '?' | '.' | ',' | '…' | '-'))
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | '…' | ':' | ';'));
    if trimmed.is_empty() || trimmed.chars().count() > 36 {
        return None;
    }
    Some(trimmed.to_lowercase())
}

/// Prefix match used ONLY to decide whether `OpeningResponseAudioGuard` should keep buffering a
/// streaming opening caption briefly while waiting to see if a query tool call arrives.
fn is_pre_tool_query_filler_prefix(text: &str) -> bool {
    let Some(lower) = normalize_query_filler_text(text) else {
        return false;
    };
    if is_pre_tool_query_filler_exact(&lower) {
        return true;
    }
    PRE_TOOL_QUERY_FILLERS
        .iter()
        .any(|f| lower.chars().count() >= 3 && f.starts_with(lower.as_str()))
}

/// Strict complete-caption match required before discarding buffered pre-tool opening PCM on a
/// query tool call. Rejects substantive sentences that merely start with a filler prefix
/// (e.g. `"One second ago, it was red."`).
fn is_pre_tool_query_filler_exact(text: &str) -> bool {
    let Some(lower) = normalize_query_filler_text(text) else {
        return false;
    };
    if PRE_TOOL_QUERY_FILLERS.contains(&lower.as_str()) {
        return true;
    }
    // Allow 2 short standalone fillers chained by comma/ellipsis (e.g. "one second, let me check").
    let parts: Vec<&str> = lower
        .split([',', '…'])
        .map(|p| p.trim().trim_matches(|c: char| matches!(c, '.' | '!' | '?')))
        .filter(|p| !p.is_empty())
        .collect();
    (1..=2).contains(&parts.len())
        && parts.iter().all(|p| PRE_TOOL_QUERY_FILLERS.contains(p))
}

/// Generic pre-tool acknowledgement/filler phrases that do NOT name any sound subject and
/// must never satisfy sound announcement checks or suppress the real post-tool introduction.
fn is_pre_tool_sound_filler(text: &str) -> bool {
    if quack_agent::voice::is_sound_filler_phrase(text) {
        return true;
    }
    let Some(lower) = normalize_query_filler_text(text) else {
        return text.trim().is_empty();
    };
    if is_pre_tool_query_filler_exact(&lower) {
        return true;
    }
    let parts: Vec<&str> = lower
        .split([',', '…', '!'])
        .map(|p| p.trim().trim_matches(|c: char| matches!(c, '.' | '!' | '?')))
        .filter(|p| !p.is_empty())
        .collect();
    !parts.is_empty()
        && parts.len() <= 2
        && parts.iter().all(|p| {
            quack_agent::voice::is_sound_filler_phrase(p) || PRE_TOOL_QUERY_FILLERS.contains(p)
        })
}

const OPENING_AUDIO_GUARD_BYTES: usize = 24_000 * 2 * 280 / 1_000;
const OPENING_AUDIO_GUARD_HOLD: Duration = Duration::from_millis(280);
const PCM24K_ZERO_DROPOUT_BYTES: usize = 24_000 * 2 * 1_500 / 1_000;

#[derive(Debug, Default)]
struct OpeningResponseAudioGuard {
    tool_speech: quack_agent::voice::tool_speech::ToolSpeech,
    buf: Vec<u8>,
    buffered_chunks: u32,
    last_released_chunks: u32,
    started_at: Option<tokio::time::Instant>,
    raw_transcript: String,
    released: bool,
    suppressed: bool,
}

impl OpeningResponseAudioGuard {
    fn reset(&mut self) {
        self.buf.clear();
        self.buffered_chunks = 0;
        self.last_released_chunks = 0;
        self.started_at = None;
        self.raw_transcript.clear();
        self.tool_speech = Default::default();
        self.released = false;
        self.suppressed = false;
    }

    fn suppress_as_meta_asr(&mut self) {
        self.buf.clear();
        self.buffered_chunks = 0;
        self.last_released_chunks = 0;
        self.started_at = None;
        self.suppressed = true;
    }

    fn on_output_transcript(
        &mut self,
        delta: &str,
        transport_meta_asr_only: bool,
        languages: &[String],
    ) -> Option<Vec<u8>> {
        if transport_meta_asr_only && !self.released && self.raw_transcript.trim().is_empty() {
            self.suppress_as_meta_asr();
            return None;
        }
        self.tool_speech.observe(delta);
        if self.tool_speech.blocked() {
            self.suppress_as_meta_asr();
            return None;
        }
        if self.tool_speech.partial() {
            self.released = false;
            append_live_caption(&mut self.raw_transcript, delta);
            return None;
        }
        if delta.is_empty() || self.released {
            return None;
        }
        append_live_caption(&mut self.raw_transcript, delta);
        let cleaned = quack_agent::voice::sanitize_transcript_text(&self.raw_transcript);
        if cleaned.is_empty() || quack_agent::voice::is_standalone_meta_asr_phrase(&cleaned) {
            if !self.raw_transcript.trim().is_empty() {
                self.suppress_as_meta_asr();
            }
            return None;
        }
        if quack_agent::voice::is_meta_asr_partial_prefix(&cleaned)
            || is_pre_tool_query_filler_prefix(&cleaned)
        {
            return None;
        }
        if quack_agent::asr_filter::sanitize_output_caption_for_locale(&cleaned, languages).is_none() {
            self.suppress_as_meta_asr();
            return None;
        }
        // Genuine spoken words confirmed: un-suppress if an earlier empty token preceded text.
        self.suppressed = false;
        self.released = true;
        self.started_at = None;
        self.last_released_chunks = std::mem::take(&mut self.buffered_chunks);
        (!self.buf.is_empty()).then(|| std::mem::take(&mut self.buf))
    }

    fn on_pcm(&mut self, bytes: Vec<u8>, transport_meta_asr_only: bool) -> Option<Vec<u8>> {
        if transport_meta_asr_only && !self.released && self.raw_transcript.trim().is_empty() {
            self.suppress_as_meta_asr();
            return None;
        }
        if self.suppressed {
            return None;
        }
        if self.released {
            self.last_released_chunks = 1;
            return Some(bytes);
        }
        // Suspected tool syntax needs a discriminating word. The normal
        // caption-less 280 ms timeout cannot prove it is safe. Bound the hold
        // at 1.5 seconds of 24 kHz PCM and discard on overflow.
        if self.tool_speech.partial() && self.buf.len().saturating_add(bytes.len()) > 72_000 {
            self.tool_speech.block();
            self.suppress_as_meta_asr();
            return None;
        }
        self.started_at.get_or_insert_with(tokio::time::Instant::now);
        self.buf.extend_from_slice(&bytes);
        self.buffered_chunks = self.buffered_chunks.saturating_add(1);
        if self.buf.len() > OPENING_AUDIO_GUARD_BYTES && !self.tool_speech.partial() {
            self.released = true;
            self.started_at = None;
            self.last_released_chunks = std::mem::take(&mut self.buffered_chunks);
            return Some(std::mem::take(&mut self.buf));
        }
        None
    }

    fn flush_deadline(&self) -> Option<tokio::time::Instant> {
        if !self.released && !self.suppressed && !self.tool_speech.partial() && !self.buf.is_empty()
        {
            self.started_at.map(|t| t + OPENING_AUDIO_GUARD_HOLD)
        } else {
            None
        }
    }

    fn flush_if_ready(&mut self, transport_meta_asr_only: bool) -> Option<Vec<u8>> {
        if transport_meta_asr_only && !self.released && self.raw_transcript.trim().is_empty() {
            self.suppress_as_meta_asr();
            return None;
        }
        if self.suppressed || self.tool_speech.partial() || self.buf.is_empty() {
            return None;
        }
        self.released = true;
        self.started_at = None;
        self.last_released_chunks = std::mem::take(&mut self.buffered_chunks).max(1);
        Some(std::mem::take(&mut self.buf))
    }
}

fn count_consecutive_zero_pcm_bytes(counter: &mut usize, bytes: &[u8]) -> usize {
    for pair in bytes.chunks_exact(2) {
        if pair == [0, 0] {
            *counter = counter.saturating_add(2);
        } else {
            *counter = 0;
        }
    }
    *counter
}

fn effective_turn_language_key(
    runtime: &QuackRuntime,
    wake_language_hint: Option<&str>,
) -> String {
    let locale = runtime.ctx.locale();
    if let Some(hint) = resolve_initial_household_lang(wake_language_hint, &locale) {
        return format!("hint:{hint}");
    }
    let spoken = locale.spoken_languages;
    if spoken.is_empty() {
        "default".to_string()
    } else {
        format!(
            "spoken:{}",
            spoken
                .iter()
                .map(|l| l.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingSilentJobNote {
    origin_turn_id: u64,
    note: String,
}

/// Maps raw provider/pipeline error strings to a fixed allowlisted reason so arbitrary HTTP error
/// bodies, URLs, credentials, or PII never reach Gemini Live `clientContent`.
fn classify_silent_sound_create_failure_reason(raw: Option<&str>) -> &'static str {
    use quack_agent::sounds_pipeline::SoundCreateFailure;
    if let Some(reason) = raw.and_then(SoundCreateFailure::from_job_error) {
        return match reason {
            SoundCreateFailure::VisualCreditsDepleted => "image generation credits depleted",
            SoundCreateFailure::VisualUnconfigured => "image service not configured",
            SoundCreateFailure::VisualBusy => "image service busy",
            SoundCreateFailure::VisualQuotaExceeded => "image generation limit reached",
            SoundCreateFailure::VisualUnavailable => "image unavailable",
            SoundCreateFailure::VisualRejected => "no approved image",
            SoundCreateFailure::PolicyBlocked => "blocked by safety policy",
            SoundCreateFailure::AudioUnavailable => "audio unavailable",
            SoundCreateFailure::AudioNotFound => "no matching audio found",
            SoundCreateFailure::AudioDecodeFailed => "audio decode failed",
            SoundCreateFailure::AudioSpeechDetected => "recording contained speech",
            SoundCreateFailure::AudioReviewUnavailable => "sound review unavailable",
            SoundCreateFailure::AudioAndVisualUnavailable => "audio and image unavailable",
            SoundCreateFailure::TimedOut => "timed out",
            SoundCreateFailure::RateLimited => "rate limited",
            SoundCreateFailure::NetworkError => "network error",
            SoundCreateFailure::ChecksumMismatch => "checksum mismatch",
            SoundCreateFailure::StorageLimit => "not enough storage",
            SoundCreateFailure::InstallFailed => "installation failed",
            SoundCreateFailure::Cancelled => "cancelled",
        };
    }
    let lower = raw.unwrap_or_default().to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        "timed out"
    } else if lower.contains("checksum") || lower.contains("sha-256") || lower.contains("sha256") {
        "checksum mismatch"
    } else if lower.contains("rate limit") || lower.contains("429") || lower.contains("quota") {
        "rate limited"
    } else if lower.contains("not found") || lower.contains("no results") || lower.contains("404") {
        "no matching audio found"
    } else if lower.contains("family") || lower.contains("policy") || lower.contains("blocked") {
        "blocked by safety policy"
    } else if lower.contains("decode")
        || lower.contains("ffmpeg")
        || lower.contains("mp3")
        || lower.contains("ogg")
    {
        "audio decode failed"
    } else if lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("network")
        || lower.contains("http")
    {
        "network error"
    } else {
        "audio creation failed"
    }
}

/// Formats a fixed, zero-PII silent context update for a failed background `sounds.create` job
/// using only an allowlisted reason (never interpolating free-form job labels or raw error text)
/// so Gemini Live knows creation failed without provoking an unsolicited spoken turn or retry loop.
fn format_silent_sound_create_failure(job: &quack_agent::jobs::JobRecord) -> String {
    let reason = classify_silent_sound_create_failure_reason(job.error.as_deref());
    format!(
        "sounds_create_failed ({reason}); do not retry or play a substitute unless asked — if asked to play it, state honestly that creating it failed."
    )
}

fn push_voice_pcm_chunk(
    player: &audio::Player,
    stream_bg: &Arc<std::sync::Mutex<VoiceStreamSlot>>,
    audio_feeder: &mut Option<VoiceAudioFeeder>,
    core_tx: &std::sync::mpsc::Sender<CoreEvent>,
    speaking_notified: &mut bool,
    timer: &mut ActiveTurnTimer,
    bytes: Vec<u8>,
) {
    if stream_bg.lock().unwrap().is_cancelled() {
        return;
    }
    timer.mark_first_audio();
    if audio_feeder.is_none() {
        let st = Arc::new(player.open_voice_stream(StreamFormat {
            rate: 24_000,
            width: 2,
            channels: 1,
        }));
        let installed = stream_bg.lock().unwrap().install(Arc::clone(&st));
        if !installed {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let task = tokio::task::spawn_blocking(move || {
            while let Some(chunk) = rx.blocking_recv() {
                if st.push(&chunk).is_err() {
                    break;
                }
            }
        });
        *audio_feeder = Some(VoiceAudioFeeder { tx: Some(tx), task });
    }
    if !*speaking_notified {
        *speaking_notified = true;
        let _ = core_tx.send(CoreEvent::QuackVoiceSpeaking);
    }
    if let Some(feeder) = audio_feeder.as_ref()
        && let Some(ref tx) = feeder.tx
    {
        let _ = tx.send(bytes);
    }
}

pub(super) fn resolve_live_voice(runtime: &QuackRuntime) -> String {
    let settings = runtime.ctx.settings.get();
    let fallback = resolve_configured_assistant_voice(runtime);
    let lead_id = settings.effective_lead_character_id();
    if !settings.character_visible
        || lead_id.trim().is_empty()
        || settings.disabled_characters.contains(lead_id)
    {
        return fallback;
    }
    runtime.ctx.characters.resolve_voice(
        lead_id,
        quack_agent::voice::GEMINI_LIVE_VOICES,
        &fallback,
    )
}

fn resolve_configured_assistant_voice(runtime: &QuackRuntime) -> String {
    let ai_cfg_voice = quack_agent::load_ai_config_readonly(&runtime.ctx.data_dir)
        .gemini_voice;
    let ai_trimmed = ai_cfg_voice.trim();
    if !ai_trimmed.is_empty()
        && let Some(canonical) = quack_agent::voice::GEMINI_LIVE_VOICES
            .iter()
            .find(|v| v.eq_ignore_ascii_case(ai_trimmed))
    {
        return (*canonical).to_string();
    }
    let saved_voice = crate::settings::Settings::in_dir(&runtime.ctx.data_dir)
        .assistant()
        .voice;
    let trimmed = saved_voice.trim();
    if !trimmed.is_empty()
        && let Some(canonical) = quack_agent::voice::GEMINI_LIVE_VOICES
            .iter()
            .find(|v| v.eq_ignore_ascii_case(trimmed))
    {
        return (*canonical).to_string();
    }
    quack_agent::voice::DEFAULT_GEMINI_LIVE_VOICE.to_string()
}

pub(super) fn speech_pace_label(pace: f32) -> &'static str {
    if pace < 0.9 {
        "calm"
    } else if pace > 1.1 {
        "brisk"
    } else {
        "normal"
    }
}

pub(super) fn remove_model_confirmation(arguments: &mut Value) {
    // A model-generated tool argument cannot attest to the user's confirmation.
    if let Some(params) = arguments.as_object_mut() {
        params.retain(|k, _| {
            !quack_agent::policy::sanitize_text(k, 128).eq_ignore_ascii_case("confirmed")
        });
    }
}

fn extract_ws_close_code(msg: &str) -> Option<u16> {
    for tok in msg.split(|c: char| !c.is_ascii_digit()) {
        if tok.len() == 4
            && let Ok(code) = tok.parse::<u16>()
            && (1000..=4999).contains(&code)
        {
            return Some(code);
        }
    }
    None
}

/// Resolve a provider voice name with explicit Companion override precedence:
/// 1. Explicit Phone Companion / settings override (`explicit == true`)
/// 2. Explicit `quack.toml` `[quack.voice].<provider>_voice` config
/// 3. Provider default via `normalize("")`
fn resolve_provider_voice_selection(
    explicit: bool,
    setting_voice: &str,
    config_voice: &str,
    normalize: fn(&str) -> &'static str,
) -> String {
    if explicit && !setting_voice.trim().is_empty() {
        normalize(setting_voice).to_string()
    } else if !config_voice.trim().is_empty() {
        normalize(config_voice).to_string()
    } else {
        normalize("").to_string()
    }
}

/// True when `session.next_event(...)` returned an inactivity read timeout rather than a
/// transport failure. When observed while `turn_idle == true`, the live session closes quietly
/// instead of surfacing `Phase::Error`.
fn is_idle_next_event_timeout(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("next_event timed out") || lower.contains("next_event timeout")
}

/// Downscale already-validated non-personal image bytes (read through a single `O_NOFOLLOW`
/// descriptor) to <= 384x240 EXIF-free JPEG (<= 64 KB) for silent Screen Eyes.
fn encode_non_personal_screen_jpeg_bytes(raw_bytes: &[u8]) -> Option<Vec<u8>> {
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::FilterType;

    quack_agent::sounds_pipeline::check_image_header_bounds(raw_bytes, "screen eye").ok()?;
    let img = image::load_from_memory(raw_bytes).ok()?;
    let resized = img.resize(384, 240, FilterType::Triangle).to_rgb8();
    let mut buf = Vec::with_capacity(16_384);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 72);
    enc.encode_image(&resized).ok()?;
    (buf.len() >= 4 && buf.len() <= 65_536 && buf[0] == 0xFF && buf[1] == 0xD8).then_some(buf)
}

/// Composite up to 4 validated non-personal Sound Library thumbnails (each opened via
/// `open_validated_non_personal_visual` under `packs_dir`) into a compact `384x240` 2x2
/// EXIF-free JPEG (`<= 64 KB`) for Sounds Library Screen Eyes, returning `(jpeg, included_titles)`
/// so the caption strictly reflects only the thumbnails actually composited into the JPEG.
fn encode_sounds_library_grid_jpeg(raw_images: &[(Vec<u8>, String)]) -> Option<(Vec<u8>, Vec<String>)> {
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::{self, FilterType};

    if raw_images.is_empty() {
        return None;
    }
    let mut canvas = image::RgbImage::from_pixel(384, 240, image::Rgb([16, 18, 24]));
    let cells = [(0u32, 0u32), (192, 0), (0, 120), (192, 120)];
    let mut included_titles: Vec<String> = Vec::new();
    for (raw, title) in raw_images {
        if included_titles.len() >= cells.len() {
            break;
        }
        if quack_agent::sounds_pipeline::check_image_header_bounds(raw, "screen eye grid").is_err()
        {
            continue;
        }
        let Ok(img) = image::load_from_memory(raw) else {
            continue;
        };
        let (ox, oy) = cells[included_titles.len()];
        let tile = img.resize_to_fill(192, 120, FilterType::Triangle).to_rgb8();
        imageops::overlay(&mut canvas, &tile, i64::from(ox), i64::from(oy));
        included_titles.push(title.clone());
    }
    if included_titles.is_empty() {
        return None;
    }
    let mut buf = Vec::with_capacity(16_384);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, 70);
    enc.encode_image(&canvas).ok()?;
    quack_agent::policy::validate_non_personal_screen_eye_jpeg(&buf)
        .ok()
        .map(|_| (buf, included_titles))
}

/// Push a strictly non-personal Screen Eyes frame (`turnComplete: false`, `<= 384x240`, `<= 64 KB`)
/// into an active voice session for:
/// 1. Active Sound Pack full-bleed artwork (via `open_validated_non_personal_visual`), or
/// 2. Sounds Library 2x2 visible pack thumbnail strip (each `img.path` validated 1:1 under `packs_dir`).
///
/// Personal Photo Frame slides, iCloud albums, user uploads, custom character artwork, unattributed
/// images, AirPlay screen mirroring, Sleep Focus Mode, and Camera Wall feeds are structurally
/// blocked fail-closed both before decoding and inside the wire sink lock immediately before send.
async fn maybe_push_non_personal_screen_eye(
    runtime: &QuackRuntime,
    packs_dir: &Path,
    session: &dyn VoiceSession,
    last_pushed_key: &mut Option<(String, usize, String)>,
) {
    let (auth_gen, allowed, active_app) = runtime.ctx.screen_eye_surface_authorization();
    if !allowed {
        log::debug!(
            event = "quack_screen_eye_blocked_surface",
            active_app = active_app.as_str();
            "Screen Eyes fail-closed: personal, mirroring, camera, or sleep surface"
        );
        return;
    }

    // Priority 1: Active full-bleed Sound Pack artwork.
    if let Some(pres) = runtime.ctx.sounds.active() {
        let raw_path = pres.visual_path.trim();
        if raw_path.is_empty() {
            return;
        }
        let candidate_path = {
            let p = PathBuf::from(raw_path);
            if p.is_absolute() {
                p
            } else {
                packs_dir.join(p)
            }
        };
        // Use the exact per-image provenance snapshotted onto `ActiveSoundPresentation` at commit time
        // alongside `pres.visual_path` (never look up provenance by index from a mutable catalog, and
        // never fabricate provenance from `pres.generated`, so unattributed images fail closed).
        let provenance: Option<String> = pres.image_provenance.clone();
        if !quack_agent::policy::is_non_personal_screen_frame_allowed(
            &active_app,
            packs_dir,
            &candidate_path,
            provenance.as_deref(),
        ) {
            log::debug!(
                event = "quack_screen_eye_denied",
                pack_id = pres.pack_id.as_str(),
                provenance = provenance.as_deref().unwrap_or("missing");
                "Screen Eyes blocked Sound Pack frame by provenance/path privacy lock"
            );
            return;
        }
        let key = (
            pres.pack_id.clone(),
            pres.image_index,
            candidate_path.to_string_lossy().to_string(),
        );
        if last_pushed_key.as_ref() == Some(&key) {
            return;
        }
        let packs_root = packs_dir.to_path_buf();
        let path_for_decode = candidate_path.clone();
        let prov_for_decode = provenance.clone();
        let Ok(Some(jpeg)) = tokio::task::spawn_blocking(move || {
            let (_canon, raw_bytes) = quack_agent::policy::open_validated_non_personal_visual(
                &packs_root,
                &path_for_decode,
                prov_for_decode.as_deref(),
                12 * 1024 * 1024,
            )
            .ok()?;
            let encoded = encode_non_personal_screen_jpeg_bytes(&raw_bytes)?;
            quack_agent::policy::validate_non_personal_screen_eye_jpeg(&encoded)
                .ok()
                .map(|_| encoded)
        })
        .await
        else {
            log::debug!(
                event = "quack_screen_eye_decode_skipped",
                pack_id = pres.pack_id.as_str();
                "Screen Eyes failed to open or encode validated Sound Pack frame"
            );
            return;
        };
        // Revalidate authoritative surface token & active pack INSIDE the wire sink lock so a
        // mid-decode or mid-lock transition to Photo Frame, Camera Wall, Mirroring, or Sleep never leaks.
        let expected_pack_id = pres.pack_id.clone();
        let expected_image_index = pres.image_index;
        let authorize_and_enqueue =
            |enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                runtime.ctx.authorize_and_enqueue_screen_eye(
                    &auth_gen,
                    None,
                    Some((expected_pack_id.as_str(), expected_image_index)),
                    None,
                    enqueue,
                )
            };
        let safe_title = quack_agent::policy::redact_live_context_text(&pres.title, 64);
        let mut caption = format!(
            "Sound Pack {safe_title} (photo {}/{})",
            pres.image_index + 1,
            pres.image_count.max(1)
        );
        if let Some(v) = pres
            .variant_label
            .as_deref()
            .map(|raw| quack_agent::policy::redact_live_context_text(raw, 48))
            .filter(|v| !v.is_empty())
        {
            caption.push_str(&format!(" — {v}"));
        }
        match session
            .send_non_personal_screen_frame_guarded(&jpeg, &caption, &authorize_and_enqueue)
            .await
        {
            Ok(true) => {
                log::debug!(
                    event = "quack_screen_eye_sent",
                    surface = "sound_pack",
                    pack_id = pres.pack_id.as_str(),
                    bytes = jpeg.len();
                    "Screen Eyes pushed non-personal Sound Pack frame"
                );
                *last_pushed_key = Some(key);
            }
            Ok(false) => {
                log::debug!(
                    event = "quack_screen_eye_aborted_transition",
                    surface = "sound_pack";
                    "Screen Eyes aborted Sound Pack frame due to concurrent surface transition"
                );
            }
            Err(err) => {
                log::debug!(
                    event = "quack_screen_eye_send_error",
                    surface = "sound_pack";
                    "Screen Eyes send failed: {err}"
                );
            }
        }
        return;
    }

    // Priority 2: Sounds Library grid — 2x2 validated non-personal thumbnail preview.
    if active_app == "sounds" {
        let surface = runtime.ctx.live_surface_state();
        let cur_packs_rev = runtime.ctx.sounds.packs_revision();
        let mut target_ids = if surface.sounds_library_filter.is_some() {
            // Fail closed if the catalog changed (e.g. unpinning the last Pinned pack or deleting
            // a pack) before the UI driver refreshed `sounds_library_visible_ids`.
            if surface.sounds_library_packs_revision != Some(cur_packs_rev) {
                return;
            }
            // Preserve a known-empty filter result ("No sounds in this filter"): never substitute
            // unfiltered packs when the active library filter returned zero matches.
            surface.sounds_library_visible_ids
        } else {
            runtime
                .ctx
                .sounds
                .list_packs()
                .into_iter()
                .take(4)
                .map(|p| p.id)
                .collect()
        };
        target_ids.truncate(4);
        if target_ids.is_empty() {
            return;
        }
        let filter_key = surface
            .sounds_library_filter
            .clone()
            .unwrap_or_else(|| "all".to_string());
        let key = (
            "sounds-library".to_string(),
            target_ids.len(),
            format!("{filter_key}:{}", target_ids.join(",")),
        );
        if last_pushed_key.as_ref() == Some(&key) {
            return;
        }
        let mut candidates: Vec<(PathBuf, Option<String>, String)> = Vec::new();
        for pid in &target_ids {
            if let Some(pack) = runtime.ctx.sounds.get_pack(pid)
                && let Some(img) = pack.images.first()
            {
                // Open strictly `img.path` (never a separate `thumb_path`) so provenance is
                // bound 1:1 to the exact file opened; `encode_sounds_library_grid_jpeg` downscales.
                let p = PathBuf::from(&img.path);
                let full = if p.is_absolute() { p } else { packs_dir.join(p) };
                let safe_title = quack_agent::policy::redact_live_context_text(&pack.title, 32);
                candidates.push((full, img.provenance.clone(), safe_title));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let packs_root = packs_dir.to_path_buf();
        let Ok(Some((jpeg, included_titles))) = tokio::task::spawn_blocking(move || {
            let mut raw_imgs: Vec<(Vec<u8>, String)> = Vec::new();
            for (path, prov, title) in candidates {
                if let Ok((_canon, bytes)) = quack_agent::policy::open_validated_non_personal_visual(
                    &packs_root,
                    &path,
                    prov.as_deref(),
                    4 * 1024 * 1024,
                ) {
                    raw_imgs.push((bytes, title));
                }
            }
            encode_sounds_library_grid_jpeg(&raw_imgs)
        })
        .await
        else {
            return;
        };
        let authorize_and_enqueue =
            |enqueue: &mut (dyn FnMut() -> Result<(), String> + '_)| {
                runtime.ctx.authorize_and_enqueue_screen_eye(
                    &auth_gen,
                    Some("sounds"),
                    None,
                    Some(target_ids.as_slice()),
                    enqueue,
                )
            };
        let caption = format!(
            "Sounds Library grid ({filter_key}): {}",
            included_titles.join(", ")
        );
        match session
            .send_non_personal_screen_frame_guarded(&jpeg, &caption, &authorize_and_enqueue)
            .await
        {
            Ok(true) => {
                log::debug!(
                    event = "quack_screen_eye_sent",
                    surface = "sounds_library",
                    bytes = jpeg.len();
                    "Screen Eyes pushed Sounds Library grid thumbnail frame"
                );
                *last_pushed_key = Some(key);
            }
            Ok(false) => {
                log::debug!(
                    event = "quack_screen_eye_aborted_transition",
                    surface = "sounds_library";
                    "Screen Eyes aborted Sounds Library frame due to concurrent surface transition"
                );
            }
            Err(err) => {
                log::debug!(
                    event = "quack_screen_eye_send_error",
                    surface = "sounds_library";
                    "Screen Eyes Sounds Library send failed: {err}"
                );
            }
        }
    }
}

fn classify_voice_error(msg: &str) -> String {
    if quack_agent::voice::is_billing_or_quota_error(msg) {
        return "billing_depleted".to_string();
    }
    if let Some(code) = extract_ws_close_code(msg) {
        return format!("ws_{code}");
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        "timeout".to_string()
    } else if lower.contains("ssrf")
        || lower.contains("url blocked")
        || lower.contains("blocked url")
    {
        "ssrf_blocked".to_string()
    } else if lower.contains("reset without closing handshake")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("ws_reset")
    {
        "ws_reset".to_string()
    } else if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("rustls")
        || lower.contains("certificate")
        || lower.contains("invalid dnsname")
    {
        "tls_handshake".to_string()
    } else if lower.contains("connect") || lower.contains("dns") {
        "connect_failed".to_string()
    } else if lower.contains("closed") || lower.contains("eof") {
        "ws_closed".to_string()
    } else {
        "provider_error".to_string()
    }
}

fn word_contains_secret_token(word: &str, lower: &str) -> bool {
    if word.contains("AIza") || lower.contains("?key=") || lower.contains("&key=") {
        return true;
    }
    word.split(|c: char| {
        matches!(
            c,
            '=' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '/'
        )
    })
    .any(|seg| {
        (seg.starts_with("sk-") && seg.len() > 3)
            || (seg.starts_with("xai-") && seg.len() > 4)
            || (seg.starts_with("orin_") && seg.len() > 5)
            || (seg.starts_with("eyJ") && seg.len() >= 6)
    })
}

fn redact_voice_error_for_log(msg: &str) -> String {
    // Run the structured privacy/credential scrubber FIRST so multi-token secret labels such as
    // `bearer token: <secret>`, `Authorization: Bearer token: <secret>`, and `Bearer = <secret>`
    // are dropped intact before the short-bearer / raw-API-key fallback pass runs.
    let scrubbed = quack_agent::policy::redact_live_context_text(msg, 480);
    let mut words = scrubbed.split_whitespace().peekable();
    let mut safe = Vec::new();
    while let Some(word) = words.next() {
        let lower = word.to_ascii_lowercase();
        let trimmed_lower = word
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        if trimmed_lower.ends_with("bearer") {
            while let Some(&next) = words.peek() {
                let next_trim = next
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_ascii_lowercase();
                if (!next.is_empty() && next.chars().all(|c| matches!(c, ':' | '=')))
                    || matches!(next_trim.as_str(), "token" | "key")
                {
                    words.next();
                } else {
                    break;
                }
            }
            let word_open_q = word.chars().next().filter(|c| matches!(c, '"' | '\''))
                .filter(|&q| word.len() == 1 || !word.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}')).ends_with(q));
            if let Some(cred) = words.next() {
                // Consume the remainder of a quoted multi-word short bearer value whether the
                // quote opened on `"Bearer` or on `"short` (`"Bearer short secret"` or `Bearer "short secret"`).
                let open_q = word_open_q.or_else(|| {
                    cred.chars().next().filter(|c| matches!(c, '"' | '\''))
                });
                let cred_trim = cred.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}'));
                if let Some(q) = open_q
                    && (word_open_q.is_some() || cred_trim.len() == 1 || !cred_trim.ends_with(q))
                    && !(word_open_q.is_some() && cred_trim.ends_with(q))
                {
                    for part in words.by_ref() {
                        let part_trim = part.trim_end_matches(|c| {
                            matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}')
                        });
                        if part_trim.ends_with(q) {
                            break;
                        }
                    }
                }
            }
            safe.push("[REDACTED]");
        } else if word_contains_secret_token(word, &lower) {
            safe.push("[REDACTED]");
        } else {
            safe.push(word);
        }
    }
    // sanitize_text appends an ellipsis when clipping. Reserve one character for it.
    quack_agent::policy::sanitize_text(&safe.join(" "), 239)
}

fn record_voice_error(trace: &mut TurnTrace, event: &'static str, msg: &str) -> bool {
    trace.error_kind = Some(classify_voice_error(msg));
    trace.ws_close_code = extract_ws_close_code(msg);
    log::warn!(
        event = event,
        turn_id = trace.turn_id,
        error_kind = trace.error_kind.as_deref(),
        ws_close_code = trace.ws_close_code,
        reason = redact_voice_error_for_log(msg).as_str();
        "Direct voice transport failed"
    );
    quack_agent::voice::is_billing_depleted_error(msg)
}

#[derive(Clone)]
struct VoicePillBridge {
    pill: Arc<Mutex<Option<VoiceToolPillState>>>,
    ui_dirty: UiDirtyWake,
    tokio_handle: tokio::runtime::Handle,
}

impl VoicePillBridge {
    fn spawn_expiry(&self, delay: Duration) {
        let pill = Arc::clone(&self.pill);
        let dirty = self.ui_dirty.clone();
        self.tokio_handle.spawn(async move {
            tokio::time::sleep(delay + Duration::from_millis(20)).await;
            let cleared = {
                let mut guard = pill.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|p| Instant::now() >= p.expires_at)
                {
                    *guard = None;
                    true
                } else {
                    false
                }
            };
            if cleared {
                dirty.mark();
            }
        });
    }

    fn set_pending(&self, text: String) {
        if text.is_empty() {
            return;
        }
        let mut guard = self.pill.lock().unwrap();
        *guard = Some(VoiceToolPillState {
            text,
            ok: false,
            pending: true,
            undo_action: None,
            expires_at: Instant::now() + Duration::from_secs(6),
        });
        drop(guard);
        self.ui_dirty.mark();
    }

    fn set_committed(
        &self,
        text: String,
        ok: bool,
        undo_action: Option<VoiceToolUndoAction>,
        ttl: Duration,
    ) {
        let mut guard = self.pill.lock().unwrap();
        *guard = Some(VoiceToolPillState {
            text,
            ok,
            pending: false,
            undo_action,
            expires_at: Instant::now() + ttl,
        });
        drop(guard);
        self.spawn_expiry(ttl);
        self.ui_dirty.mark();
    }

    fn finish_receipt(&self, active_app: &str) {
        let now = Instant::now();
        let delay = {
            let mut guard = self.pill.lock().unwrap();
            let Some(ref mut pill) = *guard else {
                return;
            };
            if pill.pending {
                *guard = None;
                drop(guard);
                self.ui_dirty.mark();
                return;
            }
            pill.expires_at = if crate::core::is_home_app(active_app) {
                now + Duration::from_secs(6)
            } else {
                pill.expires_at.min(now + Duration::from_millis(2200))
            };
            pill.expires_at.saturating_duration_since(now)
        };
        self.spawn_expiry(delay);
    }

    fn clear(&self) {
        if self.pill.lock().unwrap().take().is_some() {
            self.ui_dirty.mark();
        }
    }
}

#[derive(Debug, Clone)]
struct PreviousHomeSnapshot {
    state: String,
    brightness_pct: Option<u64>,
}

fn capture_previous_home_snapshot(
    home_cache: &[quack_agent::state::HomeEntity],
    entity_id: &str,
) -> Option<PreviousHomeSnapshot> {
    let ent = home_cache.iter().find(|e| e.entity_id == entity_id)?;
    let brightness_pct = ent
        .attributes
        .get("brightness")
        .and_then(Value::as_u64)
        .map(|b| ((b * 100) + 127) / 255)
        .filter(|&pct| pct > 0);
    Some(PreviousHomeSnapshot {
        state: ent.state.clone(),
        brightness_pct,
    })
}

fn clamp_pill_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out = String::new();
    for ch in trimmed.chars().take(max_chars.saturating_sub(1)) {
        out.push(ch);
    }
    out.push('…');
    out
}

fn humanize_identifier(raw: &str) -> String {
    let tail = raw.split_once('.').map(|(_, t)| t).unwrap_or(raw);
    let mut out = Vec::new();
    for word in tail.split(['_', '-']).filter(|w| !w.is_empty()) {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.push(format!("{}{}", first.to_uppercase(), chars.as_str()));
        }
    }
    if out.is_empty() {
        "Action".to_string()
    } else {
        out.join(" ")
    }
}

fn capitalize_word(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn format_timer_duration_short(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h}:{m:02}:{s:02}")
    } else {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}:{s:02}")
    }
}

fn resolve_home_friendly_name(
    home_cache: &[quack_agent::state::HomeEntity],
    entity_id: &str,
) -> String {
    home_cache
        .iter()
        .find(|e| e.entity_id == entity_id)
        .map(|e| e.friendly_name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| humanize_identifier(entity_id))
}

fn format_pending_tool_pill(
    canonical_tool: &str,
    canonical_args: &Value,
    home_cache: &[quack_agent::state::HomeEntity],
) -> String {
    let label = match canonical_tool {
        // The turn boundary has no visible action. Keep the last receipt and Undo.
        "conversation.end" | "conversation_end" => return String::new(),
        "home.set" => {
            let eid = canonical_args
                .get("entity_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("{}…", resolve_home_friendly_name(home_cache, eid))
        }
        "home.scene" => {
            let sid = canonical_args
                .get("scene_id")
                .or_else(|| canonical_args.get("entity_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("{}…", resolve_home_friendly_name(home_cache, sid))
        }
        "timer.set" => "Setting timer…".to_string(),
        "timer.cancel" => "Cancelling timer…".to_string(),
        "settings.patch" => {
            if canonical_args.get("volume").is_some() {
                "Volume…".to_string()
            } else if canonical_args.get("brightness").is_some() {
                "Brightness…".to_string()
            } else if canonical_args.get("focus_mode").is_some()
                || canonical_args.get("night_mode").is_some()
            {
                "Focus…".to_string()
            } else {
                "Settings…".to_string()
            }
        }
        "speaker.volume" => "Volume…".to_string(),
        "focus.set" => "Focus…".to_string(),
        "music.play" | "music.control" => "Music…".to_string(),
        "youtube.play" | "youtube.control" => "YouTube…".to_string(),
        "app.open" => {
            let app = canonical_args
                .get("app")
                .and_then(Value::as_str)
                .map(humanize_identifier)
                .unwrap_or_else(|| "App".to_string());
            format!("Opening {app}…")
        }
        "media.stop" => "Stopping…".to_string(),
        "web.search" => "Searching the web…".into(),
        other => format!("{}…", humanize_identifier(other)),
    };
    clamp_pill_text(&label, 42)
}

fn build_committed_tool_pill(
    res: &ToolInvocationResult,
    canonical_args: &Value,
    previous_home: Option<&PreviousHomeSnapshot>,
    home_cache: &[quack_agent::state::HomeEntity],
    runtime: &QuackRuntime,
) -> (String, bool, Option<VoiceToolUndoAction>) {
    let tool = res.tool.as_str();
    if matches!(tool, "conversation.end" | "conversation_end") {
        return (String::new(), false, None);
    }
    let needs_confirmation =
        crate::duplex::receipt_needs_confirmation(&res.output);

    if !res.ok {
        if tool == "music.play"
            && res.output["code"] == "no_confident_match"
            && res.output["candidates"]
                .as_array()
                .is_some_and(|c| !c.is_empty())
        {
            return (String::new(), false, None);
        }
        let base = match tool {
            "home.set" | "home.scene" => {
                let eid = canonical_args
                    .get("entity_id")
                    .or_else(|| canonical_args.get("scene_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                resolve_home_friendly_name(home_cache, eid)
            }
            "timer.set" | "timer.cancel" => "Timer".to_string(),
            "speaker.volume" => "Volume".to_string(),
            "web.search" => "Web search".to_string(),
            "music.play" | "music.control" => "Music".to_string(),
            _ => humanize_identifier(tool),
        };
        return (clamp_pill_text(&format!("{base} · Failed"), 42), false, None);
    }

    if needs_confirmation {
        let eid = canonical_args
            .get("entity_id")
            .or_else(|| canonical_args.get("scene_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = if eid.is_empty() {
            humanize_identifier(tool)
        } else {
            resolve_home_friendly_name(home_cache, eid)
        };
        let status = if quack_agent::duplex::waiting_for_device(&res.output) {
            "Waiting for device"
        } else {
            "Confirm"
        };
        return (clamp_pill_text(&format!("{name} · {status}"), 42), false, None);
    }

    match tool {
        "home.set" => {
            let observed = &res.output["observed"];
            let eid = observed
                .get("entity_id")
                .and_then(Value::as_str)
                .or_else(|| canonical_args.get("entity_id").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let friendly = observed
                .get("friendly_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| resolve_home_friendly_name(home_cache, &eid));
            let state_raw = observed
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("done");
            let state_label = if let Some(pct) = canonical_args.get("brightness_pct").and_then(Value::as_u64)
                && state_raw.eq_ignore_ascii_case("on")
            {
                format!("{pct}%")
            } else {
                capitalize_word(state_raw)
            };
            let domain = eid.split('.').next().unwrap_or("");
            let undo = if matches!(domain, "light" | "switch" | "fan" | "media_player") {
                let (prev_state, prev_brightness) = match previous_home {
                    Some(prev) => (prev.state.clone(), prev.brightness_pct),
                    None => {
                        let fallback = if state_raw.eq_ignore_ascii_case("on") {
                            "off"
                        } else if state_raw.eq_ignore_ascii_case("off") {
                            "on"
                        } else {
                            ""
                        };
                        (fallback.to_string(), None)
                    }
                };
                if prev_state.is_empty() {
                    None
                } else {
                    Some(VoiceToolUndoAction::HomeRevert {
                        entity_id: eid,
                        previous_state: prev_state,
                        previous_brightness_pct: prev_brightness,
                    })
                }
            } else {
                None
            };
            (
                clamp_pill_text(&format!("{friendly} · {state_label}"), 42),
                true,
                undo,
            )
        }
        "home.scene" => {
            let observed = &res.output["observed"];
            let sid = observed
                .get("entity_id")
                .and_then(Value::as_str)
                .or_else(|| canonical_args.get("scene_id").and_then(Value::as_str))
                .unwrap_or("");
            let friendly = observed
                .get("friendly_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| resolve_home_friendly_name(home_cache, sid));
            (clamp_pill_text(&format!("{friendly} · Active"), 42), true, None)
        }
        "timer.set" => {
            let timer = &res.output["timer"];
            let secs = timer.get("duration_secs").and_then(Value::as_u64).unwrap_or(0);
            let formatted = format_timer_duration_short(secs);
            let label = timer
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("timer"))
                .unwrap_or("Timer");
            let undo = timer
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|id| VoiceToolUndoAction::TimerCancel {
                    timer_id: id.to_string(),
                });
            (
                clamp_pill_text(&format!("{label} · {formatted}"), 42),
                true,
                undo,
            )
        }
        "timer.cancel" => ("Timer · Cancelled".to_string(), true, None),
        "settings.patch" => {
            let settings = &res.output["settings"];
            let label = if canonical_args.get("volume").is_some()
                && let Some(vol) = settings.get("volume").and_then(Value::as_u64)
            {
                format!("Volume · {vol}%")
            } else if canonical_args.get("brightness").is_some()
                && let Some(b) = settings.get("brightness").and_then(Value::as_u64)
            {
                format!("Brightness · {b}%")
            } else if let Some(mode) = canonical_args.get("focus_mode").and_then(Value::as_str) {
                format!("Focus · {}", humanize_identifier(mode))
            } else {
                "Settings · Updated".to_string()
            };
            // Scalar level adjustments (brightness/volume/mute) already have immediate sliders and
            // HUD feedback, so omit noisy Undo buttons on the docked voice pill.
            let has_undoable_field = canonical_args.as_object().is_some_and(|obj| {
                obj.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "brightness" | "auto_brightness" | "volume" | "muted" | "alarm_volume"
                    )
                })
            });
            let undo = (has_undoable_field && runtime.ctx.settings.undo_depth() > 0)
                .then_some(VoiceToolUndoAction::SettingsUndo);
            (clamp_pill_text(&label, 42), true, undo)
        }
        "speaker.volume" => {
            let read_only = canonical_args.get("action").and_then(Value::as_str) == Some("status");
            if read_only {
                let pct = res.output.get("percent").and_then(Value::as_u64).unwrap_or(0);
                return (format!("Volume · {pct}%"), true, None);
            }
            let muted = res.output.get("muted").and_then(Value::as_bool) == Some(true);
            let label = if muted {
                "Volume · Muted".to_string()
            } else {
                let pct = res.output.get("percent").and_then(Value::as_u64).unwrap_or(0);
                format!("Volume · {pct}%")
            };
            (label, true, None)
        }
        "focus.set" => {
            let mode = canonical_args
                .get("mode")
                .and_then(Value::as_str)
                .map(humanize_identifier)
                .unwrap_or_else(|| "Updated".to_string());
            let undo = (runtime.ctx.settings.undo_depth() > 0)
                .then_some(VoiceToolUndoAction::SettingsUndo);
            (clamp_pill_text(&format!("Focus · {mode}"), 42), true, undo)
        }
        "app.open" => {
            let app = canonical_args
                .get("app")
                .and_then(Value::as_str)
                .map(humanize_identifier)
                .unwrap_or_else(|| "App".to_string());
            (clamp_pill_text(&format!("Opened · {app}"), 42), true, None)
        }
        "media.stop" => ("Media · Stopped".to_string(), true, None),
        "music.play" if quack_agent::duplex::music_play_started(&res.output) => {
            ("Music · Playing".to_string(), true, None)
        }
        "music.play" if res.output["dispatch"]["mode"] == "airplay_handoff" => {
            ("Music · Use AirPlay".to_string(), false, None)
        }
        "music.play" => ("Music · Not started".to_string(), false, None),
        "music.control" => {
            let act = canonical_args
                .get("action")
                .and_then(Value::as_str)
                .map(capitalize_word)
                .unwrap_or_else(|| "Updated".to_string());
            (clamp_pill_text(&format!("Music · {act}"), 42), true, None)
        }
        "youtube.play" => ("YouTube · Playing".to_string(), true, None),
        "youtube.control" => {
            let action = canonical_args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let label = match action {
                "seek_delta" => match canonical_args.get("position_secs").and_then(Value::as_i64) {
                    Some(delta) if delta >= 0 => format!("YouTube · +{delta}s"),
                    Some(delta) => format!("YouTube · {delta}s"),
                    None => "YouTube · Seek".to_string(),
                },
                "seek" => match canonical_args.get("position_secs").and_then(Value::as_i64) {
                    Some(pos) if pos >= 0 => {
                        format!("YouTube · {}", format_timer_duration_short(pos as u64))
                    }
                    _ => "YouTube · Seek".to_string(),
                },
                "next" => "YouTube · Next".to_string(),
                "previous" => "YouTube · Previous".to_string(),
                "pause" => "YouTube · Paused".to_string(),
                "resume" | "play" => "YouTube · Playing".to_string(),
                "stop" => "YouTube · Stopped".to_string(),
                "audio_only" => "YouTube · Audio".to_string(),
                "captions" => "YouTube · Captions".to_string(),
                "toggle_autoplay" | "autoplay_on" | "autoplay_off" | "cancel_autoplay" => {
                    "YouTube · Autoplay".to_string()
                }
                "browse" => "YouTube · Browse".to_string(),
                "continue" => "YouTube · Continue".to_string(),
                "transfer" => "YouTube · Transfer".to_string(),
                "find_moment" => "YouTube · Seek".to_string(),
                "" => "YouTube · Updated".to_string(),
                other => format!("YouTube · {}", capitalize_word(other)),
            };
            (clamp_pill_text(&label, 42), true, None)
        }
        "web.search" => {
            let n = res
                .output
                .get("sources")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let label = if n > 0 {
                format!("Web · {n} source{}", if n == 1 { "" } else { "s" })
            } else {
                "Web · Found".into()
            };
            (clamp_pill_text(&label, 42), true, None)
        }
        other => (clamp_pill_text(&format!("{} · Done", humanize_identifier(other)), 42), true, None),
    }
}


#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn uplink_capacity_is_bounded_and_only_shrinks_after_setup() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(STARTUP_UPLINK_CAPACITY);
        let budget = UplinkBudget::new();
        let fill = || {
            let mut admitted = 0;
            while let Ok(slot) = budget.reserve(&tx) {
                slot.send(VoiceUplink::Pcm(vec![]));
                admitted += 1;
            }
            admitted
        };
        assert_eq!(fill(), STARTUP_UPLINK_CAPACITY);
        for _ in 0..100 {
            rx.try_recv().unwrap();
        }
        budget.draining(rx.len());
        assert_eq!(fill(), 32, "a stalled drain cannot refill the startup buffer");
        while rx.try_recv().is_ok() {}
        budget.draining(0);
        assert_eq!(fill(), LIVE_VOICE_PCM_CHANNEL_CAPACITY);
        budget.draining(rx.len());
        assert_eq!(fill(), 0);
        drop(rx);
        assert!(matches!(
            budget.reserve(&tx),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(()))
        ));
    }

    #[test]
    fn tool_reply_language_uses_only_unambiguous_current_turn_evidence() {
        let mut locale = quack_agent::state::LocaleConfig {
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            ..Default::default()
        };
        for (heard, hint, expected) in [
            ("Поставь таймер на три минуты", "en", Some("ru")),
            ("הפעל טיימר לשלוש דקות", "en", Some("he")),
            ("Set a timer", "he", Some("en")),
            ("Portuguese water dog", "pt", Some("en")),
            ("", "ru", Some("ru")),
            ("Esos celos se mató a", "fr", None),
        ] {
            let mut output = json!({"reply_lang":"fr"});
            let lang =
                TurnReplyLanguage::default().tool_language(&json!({"lang": hint}), heard, &locale, None);
            set_tool_reply_language(&mut output, lang.as_deref());
            assert_eq!(output["reply_lang"].as_str(), expected, "{heard}");
        }
        // Out-of-household or empty follow-up retains prior session language ("he") instead of
        // drifting to the model's English `lang` guess, while explicit English switches cleanly.
        assert_eq!(
            TurnReplyLanguage::default()
                .tool_language(&json!({"lang": "en"}), "مرحبا", &locale, Some("he"))
                .as_deref(),
            Some("he")
        );
        assert_eq!(
            TurnReplyLanguage::default()
                .tool_language(&json!({"lang": "en"}), "", &locale, Some("he"))
                .as_deref(),
            Some("he")
        );
        assert_eq!(
            TurnReplyLanguage::default()
                .tool_language(&json!({"lang": "he"}), "Play jazz", &locale, Some("he"))
                .as_deref(),
            Some("en")
        );
        locale.follow_spoken_language = false;
        locale.ui_language = "he".into();
        let mut lock = TurnReplyLanguage::default();
        let lang = lock.tool_language(&json!({"lang":"ru"}), "Set a timer", &locale, None);
        let mut result = json!({"reply_lang":"ru"});
        set_tool_reply_language(&mut result, lang.as_deref());
        assert_eq!(result["reply_lang"], "he");
        assert_eq!(lock.resolve("Поставь таймер", &locale), Some("he"));
    }

    #[test]
    fn streaming_wake_prefix_and_multilingual_replies_never_latch_or_mute_household_scripts() {
        let locale = quack_agent::state::LocaleConfig {
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
            ..Default::default()
        };
        let mut turn_lang = TurnReplyLanguage::default();
        // Streaming wake prefix `"Hey Quack"` must not prematurely latch English.
        assert_eq!(turn_lang.resolve("Hey Quack", &locale), None);
        assert_eq!(
            turn_lang
                .tool_language(&json!({"lang": "he"}), "Hey Quack", &locale, None)
                .as_deref(),
            Some("he")
        );
        // Even if an early Latin word latched English, arriving Hebrew supersedes it cleanly.
        assert_eq!(turn_lang.resolve("Play", &locale), Some("en"));
        assert_eq!(turn_lang.resolve("Play ברווז", &locale), Some("he"));
        assert_eq!(turn_lang.resolve("Quack, מה השעה?", &locale), Some("he"));

        // An English question in a trilingual household must never mute a configured Hebrew
        // translation opening caption, while still blocking unconfigured foreign languages.
        let mut en_turn = TurnReplyLanguage::default();
        assert_eq!(en_turn.resolve("How do you say good morning in Hebrew?", &locale), Some("en"));
        let mut guard = OpeningResponseAudioGuard::default();
        assert!(guard.on_pcm(vec![42; 640], false).is_none());
        let flushed = guard.on_output_transcript(
            "בוקר טוב! That means good morning.",
            false,
            en_turn.caption_languages(&locale),
        );
        assert!(flushed.is_some(), "configured Hebrew opening must not be muted");
        assert!(!guard.suppressed);

        let mut foreign_guard = OpeningResponseAudioGuard::default();
        assert!(foreign_guard.on_pcm(vec![42; 640], false).is_none());
        assert!(
            foreign_guard
                .on_output_transcript("Guten Abend.", false, en_turn.caption_languages(&locale))
                .is_none()
        );
        assert!(foreign_guard.suppressed, "unconfigured German must remain muted");

        // Fixed UI language mode (`follow_spoken_language = false`) validates captions strictly
        // against `ui_language`, allowing Hebrew replies even when `spoken_languages = ["en"]`
        // and blocking non-UI scripts when locked to `ui_language = "en"`.
        let fixed_he = quack_agent::state::LocaleConfig {
            ui_language: "he".into(),
            spoken_languages: vec!["en".into()],
            follow_spoken_language: false,
        };
        let fixed_turn = TurnReplyLanguage::default();
        assert_eq!(fixed_turn.caption_languages(&fixed_he), &["he".to_string()]);
        let mut he_guard = OpeningResponseAudioGuard::default();
        assert!(he_guard.on_pcm(vec![42; 640], false).is_none());
        assert!(
            he_guard
                .on_output_transcript("השעה שמונה.", false, fixed_turn.caption_languages(&fixed_he))
                .is_some(),
            "fixed ui_language='he' must allow Hebrew audio even when spoken_languages=['en']"
        );
        assert!(!he_guard.suppressed);

        let fixed_en = quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: false,
        };
        assert_eq!(fixed_turn.caption_languages(&fixed_en), &["en".to_string()]);
        let mut drift_guard = OpeningResponseAudioGuard::default();
        assert!(drift_guard.on_pcm(vec![42; 640], false).is_none());
        assert!(
            drift_guard
                .on_output_transcript("השעה שמונה.", false, fixed_turn.caption_languages(&fixed_en))
                .is_none(),
            "fixed ui_language='en' must block Hebrew drift even when spoken_languages includes he"
        );
        assert!(drift_guard.suppressed);
    }

    #[tokio::test]
    async fn ending_conversation_preserves_the_last_undoable_receipt() {
        let bridge = VoicePillBridge {
            pill: Arc::new(Mutex::new(None)),
            ui_dirty: UiDirtyWake::new(false),
            tokio_handle: tokio::runtime::Handle::current(),
        };
        for tool in ["conversation.end", "conversation_end"] {
            let undo = VoiceToolUndoAction::TimerCancel {
                timer_id: "tea".into(),
            };
            bridge.set_committed(
                "Tea · 5 min".into(),
                true,
                Some(undo.clone()),
                Duration::from_secs(6),
            );
            bridge.set_pending(format_pending_tool_pill(tool, &json!({}), &[]));
            bridge.finish_receipt("clock");
            let receipt = bridge.pill.lock().unwrap().take().expect("timer confirmation");
            assert_eq!(receipt.text, "Tea · 5 min");
            assert_eq!(receipt.undo_action, Some(undo));
            bridge.set_pending(format_pending_tool_pill(tool, &json!({}), &[]));
            assert!(bridge.pill.lock().unwrap().is_none(), "unexpected end status");
        }
    }

    #[tokio::test]
    async fn home_receipt_gets_six_seconds_from_the_turn_boundary() {
        let bridge = VoicePillBridge {
            pill: Arc::new(Mutex::new(None)), ui_dirty: UiDirtyWake::new(false),
            tokio_handle: tokio::runtime::Handle::current(),
        };
        bridge.set_committed("Timer set".into(), true, None, Duration::from_secs(1));
        let before = Instant::now() + Duration::from_secs(6);
        bridge.finish_receipt("clock");
        let after = Instant::now() + Duration::from_secs(6);
        let expires = bridge.pill.lock().unwrap().as_ref().unwrap().expires_at;
        assert!((before..=after).contains(&expires));
        bridge.clear();
        bridge.finish_receipt("clock");
        assert!(bridge.pill.lock().unwrap().is_none());
        // A pending pill (e.g. "Music…" left open when a candidate miss ends in clarification)
        // must clear immediately on turn completion instead of lingering 6 s on Home.
        bridge.set_pending("Music…".into());
        bridge.finish_receipt("clock");
        assert!(bridge.pill.lock().unwrap().is_none());
    }

    #[test]
    fn foreign_opening_caption_discards_buffered_and_subsequent_pcm() {
        for caption in ["Guten Abend.", "Olá, obrigado!"] {
            let mut guard = OpeningResponseAudioGuard::default();
            assert!(guard.on_pcm(vec![42; 640], false).is_none());
            assert!(guard.on_output_transcript(caption, false, &["en".into()]).is_none());
            assert!(!guard.released && guard.suppressed, "{caption}");
            assert!(guard.on_pcm(vec![42; OPENING_AUDIO_GUARD_BYTES + 2], false).is_none());
            assert!(guard.flush_if_ready(false).is_none());
        }
    }

    #[test]
    fn generic_wake_and_talk_share_multilingual_resume_key() {
        let locale = quack_agent::state::LocaleConfig {
            ui_language: "he".into(),
            spoken_languages: vec!["en".into(), "he".into()],
            follow_spoken_language: true,
        };
        assert_eq!(resolve_initial_household_lang(Some("he"), &locale).as_deref(), Some("he"));
        assert_eq!(resolve_initial_household_lang(Some("en"), &locale), resolve_initial_household_lang(None, &locale));
        let mut reply = json!({});
        set_tool_reply_language(&mut reply, TurnReplyLanguage::default().resolve("", &locale));
        assert!(reply.get("reply_lang").is_none());
    }

    fn write_consent_0600(dir: &std::path::Path, bytes: &[u8]) {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path = dir.join("voice-learning-consent");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn make_frame(index: u64, amplitude: i16) -> audio::CaptureFrame {
        let samples = vec![amplitude; 320];
        audio::CaptureFrame {
            level: audio::Level::of(&samples),
            samples: samples.into(),
            index,
        }
    }

    #[test]
    fn speech_during_previous_playback_cannot_attribute_the_quiet_suffix() {
        let dir = tempfile::tempdir().unwrap();
        write_consent_0600(dir.path(), b"enabled");
        let service = quack_agent::voice_memory::VoiceMemory::open(dir.path());
        assert!(service.enabled());
        let request = service.begin_request();
        let blocked = Arc::new(AtomicBool::new(false));
        let mut capture =
            VoiceCapture::new(request.clone(), blocked, CaptureWindow::WaitingForPlayback);
        let frame = make_frame(1, 8_000);
        assert!(capture.push(&frame, false, &[0; 640]));
        capture.arm_after_playback();
        assert!(!request.is_current_consent());
        assert_eq!(capture.window, CaptureWindow::Cancelled);
    }

    #[test]
    fn pre_final_seal_cancels_on_any_later_admitted_pcm() {
        let dir = tempfile::tempdir().unwrap();
        write_consent_0600(dir.path(), b"enabled");
        let service = quack_agent::voice_memory::VoiceMemory::open(dir.path());
        let request = service.begin_request();
        let blocked = Arc::new(AtomicBool::new(false));
        let mut capture = VoiceCapture::new(request.clone(), blocked, CaptureWindow::Armed);
        assert!(capture.push(&make_frame(1, 8_000), true, &[1; 640]));
        capture.seal_before_input_final(false);
        assert_eq!(capture.window, CaptureWindow::SealedBeforeInputFinal);
        assert!(request.is_current_consent());
        // Even a quiet frame admitted while uplink is still open before InputTranscriptComplete
        // cancels private attribution.
        assert!(capture.push(&make_frame(2, 0), true, &[0; 640]));
        assert!(!request.is_current_consent());
        assert_eq!(capture.window, CaptureWindow::Cancelled);
    }

    #[test]
    fn seal_and_block_input_rejects_uplink_without_cancelling_sealed_request() {
        let dir = tempfile::tempdir().unwrap();
        write_consent_0600(dir.path(), b"enabled");
        let service = quack_agent::voice_memory::VoiceMemory::open(dir.path());
        let request = service.begin_request();
        let blocked = Arc::new(AtomicBool::new(false));
        let mut capture = VoiceCapture::new(request.clone(), blocked.clone(), CaptureWindow::Armed);
        assert!(capture.push(&make_frame(1, 8_000), true, &[1; 640]));
        capture.seal_and_block_input(false, false);
        assert!(blocked.load(Ordering::Acquire));
        assert!(!capture.push(&make_frame(2, 8_000), true, &[2; 640]));
        assert!(request.is_current_consent());
    }

    #[test]
    fn unframed_pcm_cancels_biometric_request() {
        let dir = tempfile::tempdir().unwrap();
        write_consent_0600(dir.path(), b"enabled");
        let service = quack_agent::voice_memory::VoiceMemory::open(dir.path());
        let request = service.begin_request();
        let blocked = Arc::new(AtomicBool::new(false));
        let mut capture = VoiceCapture::new(request.clone(), blocked, CaptureWindow::Armed);
        assert!(capture.push_unframed());
        assert!(!request.is_current_consent());
        assert_eq!(capture.window, CaptureWindow::Cancelled);
    }

    #[test]
    fn voice_provider_id_maps_gemini_and_blocks_cross_provider_env_vars() {
        assert_eq!(voice_provider_id_for_env("GEMINI_API_KEY"), Some("gemini"));
        assert_eq!(voice_provider_id_for_env("GOOGLE_API_KEY"), Some("gemini"));
        assert_eq!(voice_provider_id_for_env("CUSTOM_VOICE_KEY"), Some("gemini"));
        assert_eq!(voice_provider_id_for_env("OPENAI_API_KEY"), None);
        assert_eq!(voice_provider_id_for_env("ANTHROPIC_API_KEY"), None);
        assert_eq!(voice_provider_id_for_env("OPENROUTER_API_KEY"), None);
        assert_eq!(voice_provider_id_for_env("FAL_KEY"), None);
        assert_eq!(voice_provider_id_for_env("ELEVENLABS_API_KEY"), None);
    }

    #[test]
    fn non_gemini_env_vars_never_pull_other_provider_keys_into_gemini_live() {
        let dir = tempfile::tempdir().unwrap();
        let openai_key = ["test", "openai", "wrong", "provider"].join("-");
        let anthropic_key = ["test", "anthropic", "wrong", "provider"].join("-");
        let openrouter_key = ["test", "openrouter", "wrong", "provider"].join("-");
        let auth_json = serde_json::json!({
            "providers": {
                "openai": {
                    "credential": openai_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                },
                "anthropic": {
                    "credential": anthropic_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                },
                "openrouter": {
                    "credential": openrouter_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                }
            }
        });
        let auth_path = dir.path().join("ai-auth.json");
        std::fs::write(&auth_path, serde_json::to_vec(&auth_json).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        for env_name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENROUTER_API_KEY"] {
            let mut cfg = crate::config::Config::default();
            cfg.paths.state_dir = dir.path().display().to_string();
            cfg.quack.api_key_env = env_name.into();
            let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
            let controller =
                QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
            assert!(!controller.has_voice_api_key(), "{env_name} must not resolve");
            assert!(controller.resolve_voice_api_key().is_err(), "{env_name} must error");
        }
    }

    #[test]
    fn remove_model_confirmation_strips_invisible_and_case_variants() {
        let mut args = serde_json::json!({
            "entity_id": "light.kitchen",
            "confirmed": true,
            "CONFIRMED": true,
            "conf\u{200B}irmed": true,
        });
        remove_model_confirmation(&mut args);
        let obj = args.as_object().unwrap();
        assert_eq!(obj.len(), 1);
        assert_eq!(obj.get("entity_id").and_then(Value::as_str), Some("light.kitchen"));
    }

    #[test]
    fn voice_api_key_resolves_from_companion_ai_auth_when_env_unset() {
        let dir = tempfile::tempdir().unwrap();
        let saved_key = ["voice", "companion", "gemini", "8080"].join("-");
        let auth_json = serde_json::json!({
            "providers": {
                "gemini": {
                    "credential": saved_key,
                    "source": "saved",
                    "updated_at": 1_700_000_000u64,
                }
            }
        });
        let auth_path = dir.path().join("ai-auth.json");
        std::fs::write(&auth_path, serde_json::to_vec(&auth_json).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.api_key_env = "QUACK_TEST_UNSET_VOICE_ENV_KEY".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        assert!(controller.has_voice_api_key());
        assert_eq!(
            controller.resolve_voice_api_key().unwrap(),
            saved_key
        );
    }

    #[test]
    fn voice_api_key_returns_clear_error_when_missing_in_ai_auth_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.api_key_env = "QUACK_TEST_MISSING_VOICE_ENV_KEY".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        assert!(!controller.has_voice_api_key());
        assert_eq!(
            controller.voice_api_key_setup_notice(),
            "Voice needs a Gemini API key — add it in Phone Companion."
        );
        let err = controller.resolve_voice_api_key().unwrap_err();
        assert!(err.contains("missing voice API key"), "unexpected error: {err}");
        assert!(err.contains("gemini"), "unexpected error: {err}");
        assert!(err.contains("QUACK_TEST_MISSING_VOICE_ENV_KEY"), "unexpected error: {err}");
    }

    #[test]
    fn provider_quota_cooldown_deprioritizes_exhausted_provider_without_dropping_fallback() {
        use quack_agent::VoiceProviderKind::{Gemini, OpenAiCodex, XaiGrok};
        let now = Instant::now();
        let mut cooldowns = HashMap::new();
        let dur = QuackApplianceController::voice_provider_cooldown_duration(
            "quota_exhausted",
            "ChatGPT Live voice quota exhausted (HTTP 429)",
        );
        assert_eq!(dur, Duration::from_secs(15 * 60));
        cooldowns.insert(OpenAiCodex, now + dur);

        let mut candidates = vec![OpenAiCodex, XaiGrok, Gemini];
        QuackApplianceController::prioritize_non_cooled_providers(
            &mut candidates,
            &mut cooldowns,
            now,
        );
        assert_eq!(
            candidates,
            vec![XaiGrok, Gemini, OpenAiCodex],
            "exhausted OpenAiCodex must move behind healthy XaiGrok & Gemini while staying as last-resort fallback"
        );

        // Once the cooldown expires, the caller's original ordering is preserved.
        let mut after_expiry = vec![OpenAiCodex, XaiGrok, Gemini];
        QuackApplianceController::prioritize_non_cooled_providers(
            &mut after_expiry,
            &mut cooldowns,
            now + dur + Duration::from_secs(1),
        );
        assert_eq!(after_expiry, vec![OpenAiCodex, XaiGrok, Gemini]);
        assert!(cooldowns.is_empty());

        // Single pinned provider is never removed even if cooled.
        cooldowns.insert(OpenAiCodex, now + dur);
        let mut pinned = vec![OpenAiCodex];
        QuackApplianceController::prioritize_non_cooled_providers(
            &mut pinned,
            &mut cooldowns,
            now,
        );
        assert_eq!(pinned, vec![OpenAiCodex]);
    }

    #[test]
    fn multi_provider_voice_routing_supports_codex_alongside_gemini_and_respects_preference() {
        let dir = tempfile::tempdir().unwrap();
        let fake_codex_access = ["codex", "voice", "fixture", "1"].join("-");
        let fake_codex_refresh = ["codex", "voice", "rot", "1"].join("-");
        let fake_gemini_fallback = ["gemini", "voice", "fixture", "2"].join("-");
        let fake_xai_access = ["xai", "voice", "fixture", "3"].join("-");
        let fake_xai_refresh = ["xai", "voice", "rot", "3"].join("-");
        let codex_tok = quack_agent::CodexOAuthTokens {
            access_token: fake_codex_access,
            refresh_token: Some(fake_codex_refresh),
            expires_at: Some(u64::MAX / 2),
            account_id: Some("acct_test".into()),
            residency: None,
            owner_unit_id: None,
        };
        quack_agent::save_codex_tokens(dir.path(), &codex_tok).unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.api_key_env = "QUACK_TEST_MISSING_VOICE_ENV_KEY".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        // With ONLY openai_codex linked (no Gemini key), auto mode is ready and selects OpenAiCodex.
        assert!(controller.has_voice_api_key());
        let (gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert!(gemini_key.is_none());
        assert_eq!(candidates, vec![quack_agent::VoiceProviderKind::OpenAiCodex]);

        // Switching Phone Companion setting to "gemini" enforces Gemini-only (no silent ChatGPT use).
        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("gemini".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!controller.has_voice_api_key());

        // Switching to "xai_grok" without xAI linked is also fail-closed and reports xAI setup notice.
        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("xai_grok".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!controller.has_voice_api_key());
        assert!(controller.voice_api_key_setup_notice().contains("Sign in with xAI"));

        // Add Gemini key alongside openai_codex: "gemini" uses Gemini only, "auto" uses Codex -> Gemini.
        let auth_path = dir.path().join("ai-auth.json");
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&auth_path).unwrap()).unwrap();
        raw["providers"]["gemini"] = serde_json::json!({
            "credential": fake_gemini_fallback,
            "source": "saved",
            "updated_at": 1_700_000_000u64,
        });
        std::fs::write(&auth_path, serde_json::to_vec(&raw).unwrap()).unwrap();

        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("gemini".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(controller.has_voice_api_key());
        let (gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(gemini_key.as_deref(), Some(fake_gemini_fallback.as_str()));
        assert_eq!(candidates, vec![quack_agent::VoiceProviderKind::Gemini]);

        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("auto".into()),
                ..Default::default()
            })
            .unwrap();
        let (gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(gemini_key.as_deref(), Some(fake_gemini_fallback.as_str()));
        assert_eq!(
            candidates,
            vec![
                quack_agent::VoiceProviderKind::OpenAiCodex,
                quack_agent::VoiceProviderKind::Gemini,
            ]
        );

        // With all three cloud services available, auto prefers Grok.
        quack_agent::save_xai_tokens(
            dir.path(),
            &quack_agent::XaiOAuthTokens {
                access_token: fake_xai_access,
                refresh_token: Some(fake_xai_refresh),
                expires_at: Some(u64::MAX / 2),
                token_endpoint: Some("https://accounts.x.ai/oauth2/token".into()),
                owner_unit_id: None,
            },
        )
        .unwrap();
        let (gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(gemini_key.as_deref(), Some(fake_gemini_fallback.as_str()));
        assert_eq!(
            candidates,
            vec![
                quack_agent::VoiceProviderKind::XaiGrok,
                quack_agent::VoiceProviderKind::OpenAiCodex,
                quack_agent::VoiceProviderKind::Gemini,
            ]
        );

        // Explicit "xai_grok" pins strictly to XaiGrok.
        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("xai_grok".into()),
                ..Default::default()
            })
            .unwrap();
        let (_gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(candidates, vec![quack_agent::VoiceProviderKind::XaiGrok]);

        // Enabling a Local AI Server + Local Realtime puts LocalRealtime #1 in "auto" mode,
        // while keeping cloud providers behind it for cooldown failover.
        let mut local_cfg = quack_agent::RuntimeAiConfig::default();
        local_cfg.local_server.base_url = "http://192.0.2.50:8080".into();
        local_cfg.local_realtime.enabled = true;
        local_cfg.local_modular.enabled = true;
        quack_agent::save_ai_config(dir.path(), &local_cfg).unwrap();

        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("auto".into()),
                ..Default::default()
            })
            .unwrap();
        let (_gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(
            candidates,
            vec![
                quack_agent::VoiceProviderKind::LocalRealtime,
                quack_agent::VoiceProviderKind::LocalModular,
                quack_agent::VoiceProviderKind::XaiGrok,
                quack_agent::VoiceProviderKind::OpenAiCodex,
                quack_agent::VoiceProviderKind::Gemini,
            ]
        );

        // Explicit "local_realtime" and "local_modular" pin strictly to their respective backends.
        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("local_realtime".into()),
                ..Default::default()
            })
            .unwrap();
        let (_gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(candidates, vec![quack_agent::VoiceProviderKind::LocalRealtime]);

        controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("local_modular".into()),
                ..Default::default()
            })
            .unwrap();
        let (_gemini_key, candidates) = controller.resolve_voice_candidates().unwrap();
        assert_eq!(candidates, vec![quack_agent::VoiceProviderKind::LocalModular]);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn has_voice_api_key_accepts_qa_injected_session_without_consuming_it() {
        struct NoopQaVoiceSession;

        #[async_trait::async_trait]
        impl VoiceSession for NoopQaVoiceSession {
            fn backend_name(&self) -> &'static str {
                "noop-qa"
            }
            async fn send_pcm16_16k(&self, _pcm: &[u8]) -> Result<(), String> {
                Ok(())
            }
            async fn commit_audio(&self) -> Result<(), String> {
                Ok(())
            }
            async fn send_text(&self, _text: &str) -> Result<(), String> {
                Ok(())
            }
            async fn send_tool_response(
                &self,
                _call_id: &str,
                _name: &str,
                _response: Value,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), String> {
                Ok(())
            }
            async fn next_event(&self, _timeout: Duration) -> Result<Option<VoiceEvent>, String> {
                Ok(None)
            }
            async fn close(&self) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.api_key_env = "QUACK_TEST_MISSING_QA_VOICE_ENV_KEY".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        assert!(!controller.has_voice_api_key());
        controller.inject_qa_voice(Arc::new(NoopQaVoiceSession));
        // Must report true twice without consuming the injected transport.
        assert!(controller.has_voice_api_key());
        assert!(controller.has_voice_api_key());
    }

    #[test]
    fn resolve_live_voice_uses_lead_character_preference_and_defaults_to_aoede() {
        let dir = tempfile::tempdir().unwrap();
        let chars_dir = dir.path().join("characters");
        let png = quack_agent::sounds_pipeline::encode_solid_png(32, 32, [3, 5, 13]).unwrap();

        let bramble = chars_dir.join("bramble");
        std::fs::create_dir_all(bramble.join("poses")).unwrap();
        std::fs::write(bramble.join("poses/idle.png"), &png).unwrap();
        std::fs::write(
            bramble.join("character.toml"),
            "format = 1\nid = \"bramble\"\nname = \"Bramble\"\n[colors]\nbackground = \"#03050d\"\n[voice]\nprefer = [\"onyx\", \"charon\", \"orus\"]\n",
        )
        .unwrap();

        let plain = chars_dir.join("plain");
        std::fs::create_dir_all(plain.join("poses")).unwrap();
        std::fs::write(plain.join("poses/idle.png"), &png).unwrap();
        std::fs::write(
            plain.join("character.toml"),
            "format = 1\nid = \"plain\"\nname = \"Plain\"\n[colors]\nbackground = \"#03050d\"\n",
        )
        .unwrap();

        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.characters_dir = Some(chars_dir);
        let rt = QuackRuntime::new(rt_cfg).unwrap();

        // Hidden character (`character_visible == false`) MUST NOT pull hidden `"bramble"`/`Charon`:
        // defaults cleanly to `Kore` (`DEFAULT_GEMINI_LIVE_VOICE`), or configured `[assistant] voice` when valid.
        rt.ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                active_character_id: Some("bramble".into()),
                character_visible: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolve_live_voice(&rt), "Kore");
        assert_ne!(resolve_live_voice(&rt), "Charon");

        let assistant_settings = crate::settings::Settings::in_dir(&rt.ctx.data_dir);
        assistant_settings.save_assistant(&crate::ha::setup::Choice {
            voice: "aoede".into(),
            ..Default::default()
        });
        assert_eq!(resolve_live_voice(&rt), "Aoede");
        assistant_settings.save_assistant(&crate::ha::setup::Choice::default());

        // Visible character without `[voice]` falls back to calm default (`Kore`, never cartoony `Puck`).
        rt.ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                active_character_id: Some("plain".into()),
                character_visible: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolve_live_voice(&rt), "Kore");
        assert_ne!(resolve_live_voice(&rt), "Puck");

        // Visible character with `[voice] prefer` resolves its matching Gemini Live voice (`Charon`).
        rt.ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                active_character_id: Some("bramble".into()),
                character_visible: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolve_live_voice(&rt), "Charon");

        // Explicit `lead_character_id` takes precedence over `active_character_id` when visible.
        rt.ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                active_character_id: Some("plain".into()),
                lead_character_id: Some("bramble".into()),
                character_visible: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolve_live_voice(&rt), "Charon");

        // Disabling/hiding the lead character falls back to user preference / `Kore` rather than `Charon`.
        rt.ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                disabled_characters: Some(["bramble".to_string()].into_iter().collect()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(resolve_live_voice(&rt), "Kore");
    }

    #[test]
    fn classify_voice_error_prioritizes_billing_and_preserves_ws_code() {
        for (msg, kind, code) in [
            (
                "closed (1011:Your prepayment credits are depleted)",
                "billing_depleted",
                Some(1011),
            ),
            ("closed (1011:internal server error)", "ws_1011", Some(1011)),
            ("HTTP 402 Payment Required", "billing_depleted", None),
        ] {
            assert_eq!(classify_voice_error(msg), kind);
            let mut timer = ActiveTurnTimer::start(7, 7);
            record_voice_error(&mut timer.trace, "quack_voice_connect_error", msg);
            assert_eq!(timer.trace.error_kind.as_deref(), Some(kind));
            assert_eq!(timer.trace.ws_close_code, code);
        }
    }

    #[test]
    fn redact_voice_error_for_log_strips_credentials_before_unicode_clipping() {
        let msg = format!(
            "1011 prepayment wss://ha.example/ws?key=one&alt=json path?x=y&key=two \
             (AIzaFixture_12-test) Authorization:Bearer short bEaReR\tother\n{}",
            "ש".repeat(400)
        );
        let safe = redact_voice_error_for_log(&msg);
        assert!(safe.starts_with("1011 prepayment"));
        for secret in [
            "?key=", "&key=", "one", "two", "AIza", "Fixture", "short", "other", "\n", "\t",
        ] {
            assert!(
                !safe.contains(secret),
                "unexpected credential or control character"
            );
        }
        assert_eq!(safe.chars().count(), 240);
        for (raw, secret) in [
            ("HTTP 401 invalid bearer token: MySecret99", "MySecret99"),
            ("Authorization: Bearer token: MySecret99", "MySecret99"),
            ("HTTP 401 Authorization: Bearer token= MySecret99", "MySecret99"),
            ("HTTP 401 Authorization: Bearer= MySecret99", "MySecret99"),
            ("HTTP 401 Bearer: token= MySecret99", "MySecret99"),
            ("HTTP 401 Authorization:Bearer token= MySecret99", "MySecret99"),
            ("HTTP 401 Bearer =token= MySecret99", "MySecret99"),
            ("HTTP 401 Bearer := MySecret99", "MySecret99"),
            ("HTTP 401 Authorization == MySecret99", "MySecret99"),
            ("HTTP 401 x-goog-api-key := MySecret99", "MySecret99"),
            (r#"HTTP 401 {"error":"invalid","x-goog-api-key":"MySecret99"}"#, "MySecret99"),
            (r#"HTTP 401 {"error":"invalid","x-goog-api-key":"abc123=="}"#, "abc123"),
            (r#"HTTP 401 {"error":"invalid","authorization":"Basic dXNlcjpwYXNz=="}"#, "dXNlcjpwYXNz"),
            ("HTTP 401 x-goog-api-key:abc=123", "abc=123"),
            ("HTTP 401 Authorization: Bearer:= MySecret99", "MySecret99"),
            ("HTTP 401 Authorization: Bearer token:= MySecret99", "MySecret99"),
            ("HTTP 401 Bearer :token:= MySecret99", "MySecret99"),
            ("HTTP 401 Authorization:=Bearer MySecret99", "MySecret99"),
            ("HTTP 401 Authorization::Bearer MySecret99", "MySecret99"),
            ("HTTP 401 Authorization==Bearer MySecret99", "MySecret99"),
            ("Bearer = MySecret99", "MySecret99"),
            ("Bearer : MySecret99", "MySecret99"),
            ("HTTP 401 \"Bearer\" short", "short"),
            ("HTTP 401 \"Bearer short\"", "short"),
            ("HTTP 401 \"Bearer short secret\"", "secret"),
            ("HTTP 401 Bearer \"short secret\"", "secret"),
        ] {
            let redacted = redact_voice_error_for_log(raw);
            assert!(
                !redacted.contains(secret),
                "leaked secret `{secret}` in `{redacted}` (raw=`{raw}`)"
            );
        }
        assert!(
            redact_voice_error_for_log("HTTP 401 invalid bearer token: MySecret99 (status 401)")
                .contains("(status 401)")
        );
        let kept_tail = redact_voice_error_for_log("HTTP 401 Bearer \"short secret\", retry failed");
        assert!(!kept_tail.contains("secret") && kept_tail.contains("retry failed"));
        assert_eq!(
            redact_voice_error_for_log("internal error"),
            "internal error"
        );
    }

    #[test]
    fn idle_next_event_timeout_matcher_distinguishes_timeout_from_transport_errors() {
        assert!(is_idle_next_event_timeout("tungstenite next_event timed out"));
        assert!(is_idle_next_event_timeout("adk-realtime next_event timed out"));
        assert!(is_idle_next_event_timeout("next_event timeout"));
        assert!(!is_idle_next_event_timeout("ws close 1006 abnormal"));
        assert!(!is_idle_next_event_timeout("tls handshake failed"));
        assert!(!is_idle_next_event_timeout("connection reset by peer"));
    }

    #[cfg(feature = "qa")]
    struct ScriptedResultVoiceSession {
        tx: tokio::sync::mpsc::UnboundedSender<Result<Option<VoiceEvent>, String>>,
        rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Result<Option<VoiceEvent>, String>>>,
        closed: AtomicBool,
        requires_transcript: bool,
        absorbs_subturn: bool,
        fail_send_pcm_err: std::sync::Mutex<Option<String>>,
        fail_tool_response: bool,
        pending_meta_asr_output: AtomicBool,
        tool_response_count: std::sync::atomic::AtomicUsize,
        tool_responses: std::sync::Mutex<Vec<(String, String, Value)>>,
        sent_texts: std::sync::Mutex<Vec<String>>,
        sent_silent_contexts: std::sync::Mutex<Vec<String>>,
        pending_batch_ids: std::sync::Mutex<Vec<String>>,
        explicit_barge_in_interrupt: bool,
        drops_aborted_internally: bool,
        interrupt_calls: std::sync::atomic::AtomicUsize,
        post_eos_timeout: Option<Duration>,
        transcribes_after_speech_end: bool,
    }

    #[cfg(feature = "qa")]
    impl ScriptedResultVoiceSession {
        fn new() -> Self {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Self {
                tx,
                rx: tokio::sync::Mutex::new(rx),
                closed: AtomicBool::new(false),
                requires_transcript: false,
                absorbs_subturn: false,
                fail_send_pcm_err: std::sync::Mutex::new(None),
                fail_tool_response: false,
                pending_meta_asr_output: AtomicBool::new(false),
                tool_response_count: std::sync::atomic::AtomicUsize::new(0),
                tool_responses: std::sync::Mutex::new(Vec::new()),
                sent_texts: std::sync::Mutex::new(Vec::new()),
                sent_silent_contexts: std::sync::Mutex::new(Vec::new()),
                pending_batch_ids: std::sync::Mutex::new(Vec::new()),
                explicit_barge_in_interrupt: false,
                drops_aborted_internally: false,
                interrupt_calls: std::sync::atomic::AtomicUsize::new(0),
                post_eos_timeout: None,
                transcribes_after_speech_end: false,
            }
        }

        fn with_post_eos_timeout(mut self, timeout: Duration) -> Self {
            self.post_eos_timeout = Some(timeout);
            self
        }

        fn with_transcribes_after_speech_end(mut self) -> Self {
            self.transcribes_after_speech_end = true;
            self
        }

        fn with_explicit_barge_in_interrupt(mut self) -> Self {
            self.explicit_barge_in_interrupt = true;
            self
        }

        fn with_drops_aborted_internally(mut self) -> Self {
            self.drops_aborted_internally = true;
            self
        }

        fn push_eof(&self) {
            let _ = self.tx.send(Ok(None));
        }

        fn register_batch(&self, ids: &[&str]) {
            *self.pending_batch_ids.lock().unwrap() =
                ids.iter().map(|s| (*s).to_string()).collect();
        }

        fn with_absorbs_subturn_complete(mut self) -> Self {
            self.absorbs_subturn = true;
            self
        }

        fn fail_next_pcm_send(&self, err: &str) {
            *self.fail_send_pcm_err.lock().unwrap() = Some(err.to_string());
        }

        fn mark_transport_meta_asr_only(&self) {
            self.pending_meta_asr_output.store(true, Ordering::Release);
        }

        fn push_ok(&self, ev: VoiceEvent) {
            let _ = self.tx.send(Ok(Some(ev)));
        }

        fn push_err(&self, err: &str) {
            let _ = self.tx.send(Err(err.to_string()));
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Acquire)
        }
    }

    #[cfg(feature = "qa")]
    #[async_trait::async_trait]
    impl VoiceSession for ScriptedResultVoiceSession {
        fn backend_name(&self) -> &'static str {
            "scripted-result-qa"
        }
        fn requires_transcribed_input(&self) -> bool {
            self.requires_transcript
        }
        fn absorbs_tool_call_subturn_complete(&self) -> bool {
            self.absorbs_subturn
        }
        fn take_suppressed_meta_asr_output(&self) -> bool {
            self.pending_meta_asr_output.swap(false, Ordering::AcqRel)
        }
        async fn send_pcm16_16k(&self, _pcm: &[u8]) -> Result<(), String> {
            if let Some(err) = self.fail_send_pcm_err.lock().unwrap().take() {
                return Err(err);
            }
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, text: &str) -> Result<(), String> {
            self.sent_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }
        async fn send_silent_context(&self, text: &str) -> Result<(), String> {
            self.sent_silent_contexts
                .lock()
                .unwrap()
                .push(text.to_string());
            Ok(())
        }
        async fn send_tool_response(
            &self,
            call_id: &str,
            name: &str,
            response: Value,
        ) -> Result<(), String> {
            if self.fail_tool_response {
                return Err("WebSocket closed".into());
            }
            self.pending_batch_ids
                .lock()
                .unwrap()
                .retain(|id| id != call_id);
            self.tool_responses
                .lock()
                .unwrap()
                .push((call_id.to_string(), name.to_string(), response));
            self.tool_response_count.fetch_add(1, Ordering::Release);
            Ok(())
        }
        async fn settle_tool_call_batch(&self, ids: &[String]) -> Result<(), String> {
            self.pending_batch_ids.lock().unwrap().retain(|id| !ids.contains(id));
            Ok(())
        }
        fn has_pending_batch_siblings(&self, call_ids: &[&str]) -> bool {
            let batch = self.pending_batch_ids.lock().unwrap();
            let intersects = batch
                .iter()
                .any(|id| call_ids.iter().any(|c| *c == id.as_str()));
            intersects
                && batch
                    .iter()
                    .any(|id| !call_ids.iter().any(|c| *c == id.as_str()))
        }
        fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
            self.explicit_barge_in_interrupt
        }
        fn drops_aborted_output_internally(&self) -> bool {
            self.drops_aborted_internally
        }
        fn post_eos_response_timeout(&self) -> Duration {
            self.post_eos_timeout
                .unwrap_or_else(|| Duration::from_secs(8))
        }
        fn transcribes_after_speech_end(&self) -> bool {
            self.transcribes_after_speech_end
        }
        async fn interrupt(&self) -> Result<(), String> {
            self.interrupt_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
            let mut rx = self.rx.lock().await;
            match tokio::time::timeout(timeout, rx.recv()).await {
                Ok(Some(res)) => res,
                Ok(None) => Ok(None),
                Err(_) => Err("tungstenite next_event timed out".to_string()),
            }
        }
        async fn close(&self) -> Result<(), String> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_stream_failure_publishes_billing_and_close_code_before_done() {
        for provider_event in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::config::Config::default();
            cfg.paths.state_dir = dir.path().display().to_string();
            let controller = QuackApplianceController::from_config(&cfg).unwrap();
            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(VoiceEvent::ResumeUnavailable);
            let msg = "closed (1011:prepayment credits depleted)";
            if provider_event {
                session.push_ok(VoiceEvent::Error(msg.into()));
            } else {
                session.push_err(msg);
            }
            controller.inject_qa_voice(session);
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            loop {
                if let CoreEvent::QuackVoiceDone { turn_id, ok, .. } =
                    core_rx.recv_timeout(Duration::from_secs(3)).unwrap()
                {
                    assert_eq!(turn_id, handle.turn_id());
                    assert!(!ok);
                    break;
                }
            }
            assert!(!handle.wedged_resume_detected());
            assert_eq!(
                handle.terminal_error(),
                (Some("billing_depleted"), Some(1011))
            );
            let traces = controller.runtime().ctx.traces.recent(1);
            assert_eq!(traces[0].error_kind.as_deref(), Some("billing_depleted"));
            assert_eq!(traces[0].ws_close_code, Some(1011));
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn failed_tool_response_closes_transport_and_records_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let controller = QuackApplianceController::from_config(&cfg).unwrap();
        let session = Arc::new(ScriptedResultVoiceSession {
            fail_tool_response: true,
            ..ScriptedResultVoiceSession::new()
        });
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ToolCall {
            name: "clock_now".into(), call_id: "broken-send".into(), arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _) = std::sync::mpsc::channel();
        let _handle = controller.start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
        loop {
            if let CoreEvent::QuackVoiceDone { ok, .. } = core_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                assert!(!ok);
                break;
            }
        }
        assert!(session.is_closed());
        assert!(controller.runtime().ctx.traces.recent(4).iter().any(|trace|
            trace.status == "error" && trace.error_kind.as_deref() == Some("ws_closed")));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn idle_next_event_timeout_closes_quietly_and_preserves_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeToken("keep-on-idle-timeout".into()));
        session.push_err("tungstenite next_event timed out");
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut done = None;
        while Instant::now() < deadline {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) = core_rx.try_recv() {
                done = Some(ok);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            done,
            Some(true),
            "25 s idle timeout while listening must close quietly (ok = true, zero Phase::Error)"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("keep-on-idle-timeout"),
            "idle timeout must preserve ResumeToken for follow-up wakes"
        );
        let traces = controller.runtime().ctx.traces.recent(5);
        assert!(
            traces
                .iter()
                .any(|t| t.status == "idle_timeout" && t.error_kind.is_none()),
            "expected idle_timeout trace with no error_kind; traces={traces:?}"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn mid_thinking_next_event_timeout_still_surfaces_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeToken("drop-on-stall-timeout".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What is the weather?".into(),
        )));
        session.push_err("tungstenite next_event timed out");
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut done = None;
        while Instant::now() < deadline {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) = core_rx.try_recv() {
                done = Some(ok);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            done,
            Some(false),
            "timeout while model is actively thinking must still surface error (ok = false)"
        );
        assert!(
            controller.runtime().ctx.sessions.resume_token().is_none(),
            "error timeout must clear ResumeToken"
        );
        let traces = controller.runtime().ctx.traces.recent(5);
        assert!(
            traces
                .iter()
                .any(|t| t.status == "error" && t.error_kind.as_deref() == Some("timeout")),
            "expected error trace with timeout error_kind; traces={traces:?}"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_barge_in_flushes_audio_suppresses_stale_reply_and_keeps_session_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::OutputTranscript("Counting slowly one two three...".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 24_000 * 2]));
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        // Wait for Speaking to begin.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking, "expected initial QuackVoiceSpeaking");

        // Trigger instant local barge-in flush.
        handle.local_barge_in(&controller);
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !session.is_closed(),
            "local_barge_in must keep the live WebSocket open"
        );

        // Trailing AudioPcm24k from the interrupted old reply must be dropped silently.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![99u8; 9_600]));
        std::thread::sleep(Duration::from_millis(60));
        while let Ok(ev) = core_rx.try_recv() {
            assert!(
                !matches!(ev, CoreEvent::QuackVoiceSpeaking),
                "stale trailing audio after local_barge_in must not re-enter Speaking"
            );
        }

        let replacement_turn = controller.runtime().ctx.sessions.current_turn_id();
        session.push_ok(VoiceEvent::Interrupted);
        session.push_ok(VoiceEvent::OutputTranscript("Okay, timer set!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_new_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_new_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_new_speaking,
            "fresh reply after local_barge_in + Interrupted must speak cleanly"
        );

        assert_eq!(controller.runtime().ctx.sessions.current_turn_id(), replacement_turn);
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn fast_tool_completion_before_silent_subturn_complete_waits_for_spoken_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c_clock_1".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        // Wait until fast local `clock_now` tool finishes and delivers its toolResponse.
        std::thread::sleep(Duration::from_millis(120));

        // Now Gemini 3.x Live emits its paired silent sub-turn `TurnComplete` AFTER `clock_now`
        // already cleared `in_flight_tools`. Must NOT prematurely resume listening or push empty trace!
        session.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(80));
        while let Ok(ev) = core_rx.try_recv() {
            assert!(
                !matches!(ev, CoreEvent::QuackVoiceResumeListening),
                "paired silent sub-turn TurnComplete after fast tool must not prematurely resume listening"
            );
        }

        // Now Gemini delivers the real spoken reply + real TurnComplete.
        session.push_ok(VoiceEvent::OutputTranscript("It is 7:15 PM.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking, "spoken reply after fast tool must enter Speaking cleanly");
        let traces = controller.runtime().ctx.traces.recent(5);
        assert!(
            traces.iter().any(|t| t.audio_chunks_post_tool > 0),
            "completed trace must capture post-tool audio chunks; traces={traces:?}"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_tool_pill_optimistic_pending_committed_and_undo_flows_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let home = Arc::new(quack_agent::state::MockHomeAdapter::sample_household());
        rt_cfg.home_adapter = Some(home.clone());
        rt_cfg.safety.allowed_ha_entities.insert("light.living_room".into());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        // Warm home cache so previous_state ("off") and friendly_name ("Living Room Light") are known.
        let _ = controller.runtime().ctx.home_entities_cached(Duration::ZERO);

        // 1. Home light toggle -> committed pill + HomeRevert undo reverts back to "off".
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "pill-home-1".into(),
            name: "home_control".into(),
            arguments: json!({ "action": "set", "entity_id": "light.living_room", "command": "on" }),
        });
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut committed = None;
        while Instant::now() < deadline {
            let snap = controller.voice_tool_pill_snapshot();
            if snap.1 && snap.2 && snap.0.contains("Living Room Light") {
                committed = Some(snap);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (pill_text, pill_ok, can_undo) =
            committed.expect("expected committed Living Room Light pill with Undo");
        assert!(pill_ok);
        assert!(can_undo);
        assert!(pill_text.contains("On"), "pill={pill_text}");
        assert_eq!(
            home.get_entity("light.living_room").unwrap().state,
            "on"
        );

        // Tap Undo -> reverts light.living_room back to "off" and updates pill to "Undone".
        controller.trigger_voice_tool_undo();
        controller.flush_touch_queue();
        assert_eq!(
            home.get_entity("light.living_room").unwrap().state,
            "off"
        );
        assert_eq!(
            controller.voice_tool_pill_snapshot(),
            ("Undone".to_string(), true, false)
        );
        handle.cancel(&controller);

        // 2. Timer set -> committed pill + TimerCancel undo removes the created timer.
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(ScriptedResultVoiceSession::new());
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::ToolCall {
            call_id: "pill-timer-1".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 300, "label": "Tea" }),
        });
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(player.clone(), core_tx2, ui_tx2, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let snap = controller.voice_tool_pill_snapshot();
            if snap.1 && snap.2 && snap.0.contains("5:00") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.timers.list().len(), 1);
        assert_eq!(
            controller.voice_tool_pill_snapshot(),
            ("Tea · 5:00".to_string(), true, true)
        );
        controller.trigger_voice_tool_undo();
        controller.flush_touch_queue();
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "TimerCancel undo must cancel the created timer"
        );
        assert_eq!(
            controller.voice_tool_pill_snapshot(),
            ("Undone".to_string(), true, false)
        );
        handle2.cancel(&controller);

        // 3. settings.patch (brightness) -> committed pill without noisy Undo button.
        let before_brightness = controller.runtime().ctx.settings.get().brightness;
        let (core_tx3, _core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(ScriptedResultVoiceSession::new());
        session3.push_ok(VoiceEvent::SessionReady);
        session3.push_ok(VoiceEvent::ToolCall {
            call_id: "pill-set-1".into(),
            name: "device_control".into(),
            arguments: json!({ "action": "brightness", "level": 42 }),
        });
        controller.inject_qa_voice(session3);
        let handle3 = controller
            .start_live_voice_turn(player.clone(), core_tx3, ui_tx3, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let snap = controller.voice_tool_pill_snapshot();
            if snap.1 && snap.0.contains("42%") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.settings.get().brightness, 42);
        assert_eq!(
            controller.voice_tool_pill_snapshot(),
            ("Brightness · 42%".to_string(), true, false)
        );
        handle3.cancel(&controller);
        let _ = controller
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                brightness: Some(before_brightness),
                ..Default::default()
            });

        // 4. focus.set -> committed pill + SettingsUndo restores focus mode.
        let before_focus = controller.runtime().ctx.settings.get().focus_mode;
        let (core_tx4, _core_rx4) = std::sync::mpsc::channel();
        let (ui_tx4, _ui_rx4) = std::sync::mpsc::channel();
        let session4 = Arc::new(ScriptedResultVoiceSession::new());
        session4.push_ok(VoiceEvent::SessionReady);
        session4.push_ok(VoiceEvent::ToolCall {
            call_id: "pill-focus-1".into(),
            name: "device_control".into(),
            arguments: json!({ "action": "focus", "mode": "do_not_disturb" }),
        });
        controller.inject_qa_voice(session4);
        let handle4 = controller
            .start_live_voice_turn(player, core_tx4, ui_tx4, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let snap = controller.voice_tool_pill_snapshot();
            if snap.1 && snap.2 && snap.0.contains("Do Not Disturb") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.runtime().ctx.settings.get().focus_mode,
            quack_agent::state::FocusMode::DoNotDisturb
        );
        controller.trigger_voice_tool_undo();
        controller.flush_touch_queue();
        assert_eq!(
            controller.runtime().ctx.settings.get().focus_mode,
            before_focus
        );
        handle4.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn visible_screen_resumed_board_updates_silently_and_closes_mic_after_reply() {
        use quack_agent::screen_context::ScreenObservation;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        let ctx = &controller.runtime().ctx;
        ctx.canvas
            .set_generator(Arc::new(quack_agent::FixtureCanvasGenerator));
        let res = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "canvas.show",
            json!({
                "brief":"Sunday breakfast", "template_kind":"board", "wait":true
            }),
        );
        assert!(res.ok, "{:?}", res.output);
        let observe = || {
            let (sid, rid, ..) = ctx.canvas.presentation_key();
            ctx.canvas.set_render_state(sid, rid, "native");
            ctx.observe_screen(ScreenObservation::new(
                "clock",
                "canvas",
                vec![],
                ctx.canvas.presentation_key(),
            ));
        };
        observe();
        ctx.sessions.set_resume_token("warm-board");
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeToken("warm-board-next".into()));
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let wait_for = |n| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.sent_silent_contexts.lock().unwrap().len() < n
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            session.sent_silent_contexts.lock().unwrap().clone()
        };
        let start = wait_for(1);
        assert!(start.len() == 1 && start[0].contains("120 g"), "{start:?}");
        ctx.jobs.register(
            "board-quiet",
            "canvas.board",
            "Board ready",
            "Preparing",
            0.5,
            0,
        );
        ctx.jobs.mark_ready("board-quiet", "Board ready");
        ctx.canvas
            .interact("scale", json!({"value":2}), None)
            .unwrap();
        observe();
        observe();
        let updates = wait_for(2);
        assert!(
            updates.len() == 2 && updates[1].contains("240 g"),
            "{updates:?}"
        );
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "How much flour?".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript("240 grams.".into()));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut closed = false;
        while Instant::now() < deadline {
            match core_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(CoreEvent::QuackVoiceResumeListening) => panic!("board reopened the mic"),
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    closed = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(closed);
        assert!(session.sent_texts.lock().unwrap().is_empty());
        assert_eq!(session.sent_silent_contexts.lock().unwrap().len(), 2);
        assert_eq!(
            ctx.sessions.resume_token().as_deref(),
            Some("warm-board-next")
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn same_room_chime_ack_suppresses_tts_and_closes_session_preserving_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.room = "Living Room".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let home = quack_agent::state::MockHomeAdapter::sample_household();
        // Annotate light.living_room with area_name = "Living Room".
        let mut lr = home.get_entity("light.living_room").unwrap();
        lr.attributes["area_name"] = json!("Living Room");
        let home = Arc::new(home);
        // Seed entity attributes via a custom wrapper so home_cache sees area_name = "Living Room".
        struct RoomHome(Arc<quack_agent::state::MockHomeAdapter>);
        impl quack_agent::state::HomeAdapter for RoomHome {
            fn list_entities(&self) -> Vec<quack_agent::state::HomeEntity> {
                self.0
                    .list_entities()
                    .into_iter()
                    .map(|mut e| {
                        if e.entity_id == "light.living_room" {
                            e.attributes["area_name"] = json!("Living Room");
                        }
                        e
                    })
                    .collect()
            }
            fn get_entity(&self, id: &str) -> Option<quack_agent::state::HomeEntity> {
                self.0.get_entity(id)
            }
            fn set_entity(
                &self,
                id: &str,
                action: &str,
                params: &Value,
            ) -> Result<quack_agent::state::HomeEntity, String> {
                self.0.set_entity(id, action, params)
            }
            fn activate_scene(
                &self,
                id: &str,
            ) -> Result<quack_agent::state::HomeEntity, String> {
                self.0.activate_scene(id)
            }
        }
        rt_cfg.home_adapter = Some(Arc::new(RoomHome(home.clone())));
        rt_cfg.safety.allowed_ha_entities.insert("light.living_room".into());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let _ = controller.runtime().ctx.home_entities_cached(Duration::ZERO);
        controller.set_qa_close_on_terminal_turn(true);

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeToken("warm-after-chime".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Turn on the living room light".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "chime-1".into(),
            name: "home_control".into(),
            arguments: json!({ "action": "set", "entity_id": "light.living_room", "command": "on" }),
        });
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        // Wait for QuackVoiceChimeAck (emitted immediately on ToolDone), then feed redundant
        // post-tool Gemini TTS audio + TurnComplete.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_chime = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceChimeAck)) {
                saw_chime = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_chime, "same-room light must emit CoreEvent::QuackVoiceChimeAck");

        session.push_ok(VoiceEvent::OutputTranscript("Sure, turned it on.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![99u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_done = false;
        let mut saw_speaking = false;
        let mut saw_resume = false;
        while Instant::now() < deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceSpeaking) => saw_speaking = true,
                Ok(CoreEvent::QuackVoiceResumeListening) => saw_resume = true,
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    saw_done = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_done, "terminal action must close live turn cleanly");
        assert!(
            !saw_speaking,
            "redundant post-tool TTS must be suppressed on chime-only ack"
        );
        assert!(
            !saw_resume,
            "CloseMicPreserveSession must not reopen bounded follow-up listening"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-after-chime"),
            "ResumeToken must remain preserved for the next wake word"
        );
        assert!(
            controller.voice_tool_pill_snapshot().0.contains("Living Room Light"),
            "committed tool pill must remain visible for 2.2s hold"
        );
    }

    #[test]
    fn web_search_tool_pill_formats_pending_and_committed_states() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = quack_agent::tools::QuackRuntime::new(
            quack_agent::tools::QuackRuntimeConfig::new(dir.path().to_path_buf()),
        )
        .unwrap();
        let args = serde_json::json!({ "query": "weather example" });
        assert_eq!(
            format_pending_tool_pill("web.search", &args, &[]),
            "Searching the web…"
        );

        let ok_many = ToolInvocationResult {
            tool: "web.search".to_string(),
            ok: true,
            duration_ms: 12,
            output: serde_json::json!({
                "sources": [
                    { "title": "A", "url": "https://example.com/a" },
                    { "title": "B", "url": "https://example.com/b" }
                ]
            }),
        };
        assert_eq!(
            build_committed_tool_pill(&ok_many, &args, None, &[], &runtime),
            ("Web · 2 sources".to_string(), true, None)
        );

        let ok_one = ToolInvocationResult {
            tool: "web.search".to_string(),
            ok: true,
            duration_ms: 8,
            output: serde_json::json!({
                "sources": [{ "title": "A", "url": "https://example.com/a" }]
            }),
        };
        assert_eq!(
            build_committed_tool_pill(&ok_one, &args, None, &[], &runtime),
            ("Web · 1 source".to_string(), true, None)
        );

        let ok_none = ToolInvocationResult {
            tool: "web.search".to_string(),
            ok: true,
            duration_ms: 8,
            output: serde_json::json!({ "sources": [] }),
        };
        assert_eq!(
            build_committed_tool_pill(&ok_none, &args, None, &[], &runtime),
            ("Web · Found".to_string(), true, None)
        );

        let failed = ToolInvocationResult {
            tool: "web.search".to_string(),
            ok: false,
            duration_ms: 5,
            output: serde_json::json!({ "error": "timeout" }),
        };
        assert_eq!(
            build_committed_tool_pill(&failed, &args, None, &[], &runtime),
            ("Web search · Failed".to_string(), false, None)
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn resumed_turn_pre_output_interrupt_clears_wedged_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("wedged-handle-pre-interrupt");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::Interrupted);
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            controller.runtime().ctx.sessions.resume_token().is_none(),
            "resumed turn receiving pre-output Interrupted must clear wedged ResumeToken"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn resumed_turn_input_transcript_idle_timeout_clears_wedged_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("wedged-handle-transcript");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("hello quack".into()));
        session.push_err("tungstenite next_event timed out");
        controller.inject_qa_voice(session);

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            controller.runtime().ctx.sessions.resume_token().is_none(),
            "resumed turn with user transcript and zero model output must clear wedged ResumeToken"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn resumed_turn_ambient_speech_without_transcript_preserves_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("preserved-handle-ambient");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        handle.finish_idle_with_speech_seen(&controller, true);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !handle.wedged_resume_detected(),
            "local VAD ambient chatter without provider InputTranscript must not mark resumed session wedged"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("preserved-handle-ambient"),
            "ambient chatter without InputTranscript must preserve ResumeToken (zero context amnesia)"
        );
        let traces = controller.runtime().ctx.traces.snapshot(10).recent_turns;
        assert_eq!(traces.len(), 1);
        assert!(!traces[0].wedged_resume_triggered);
        assert!(!traces[0].saw_input_transcript);
        assert_eq!(traces[0].trigger.as_deref(), Some("live"));
        assert_eq!(traces[0].status, "ok");
        assert_eq!(traces[0].error_kind, None);
        assert!(
            controller
                .voice_provider_cooldowns
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn go_away_rotates_on_idle_deadline_and_preserves_valid_checkpoint_on_midturn_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let controller = QuackApplianceController::from_config(&cfg).unwrap();

        for active in [false, true] {
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, ui_rx) = std::sync::mpsc::channel();
            let session = Arc::new(ScriptedResultVoiceSession::new());
            controller.inject_qa_voice(session.clone());
            let _handle = controller.start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(VoiceEvent::ResumeToken("previous-checkpoint".into()));
            if active {
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Current request".into())));
                session.push_ok(VoiceEvent::ResumeUnavailable);
                session.push_ok(VoiceEvent::OutputTranscript("Checking that now".into()));
                loop {
                    if let UiCommand::Dialogue { update: DialogueUpdate::Answer(answer), .. } =
                        ui_rx.recv_timeout(Duration::from_secs(2)).unwrap()
                        && answer.contains("Checking")
                    {
                        break;
                    }
                }
                assert_eq!(controller.runtime().ctx.sessions.resume_token().as_deref(), Some("previous-checkpoint"));
            }
            session.push_ok(VoiceEvent::ResumeToken("fresh-checkpoint".into()));
            let start = Instant::now();
            // The idle case has a long deadline. The active case never receives TurnComplete.
            session.push_ok(VoiceEvent::GoAway { time_left_ms: Some(if active { 1_500 } else { 60_000 }) });
            loop {
                if let CoreEvent::QuackVoiceDone { ok, .. } = core_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                    assert_eq!(
                        ok, !active,
                        "idle GoAway rotation succeeds quietly; active mid-turn GoAway interruption must report ok=false"
                    );
                    break;
                }
            }
            assert!(session.is_closed());
            if active {
                assert!(start.elapsed() >= Duration::from_secs(1));
                let latest = controller.runtime().ctx.traces.recent(1);
                assert_eq!(latest.first().and_then(|t| t.error_kind.as_deref()), Some("go_away_interrupted"));
            }
            assert_eq!(controller.runtime().ctx.sessions.resume_token().as_deref(), Some("fresh-checkpoint"));
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn resume_unavailable_clears_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("stale-non-resumable");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeUnavailable);
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            controller.runtime().ctx.sessions.resume_token().is_none(),
            "ResumeUnavailable must clear ResumeToken so next turn starts fresh"
        );
    }

    #[test]
    fn kitchen_replay_incomplete_tool_speech_never_expires_into_audio() {
        for (first, last) in [
            ("to=func", "tions.sounds"),
            ("One second. <tool_", "call>"),
            ("sounds", " (action=play)"),
            ("קריאה לכלי", ": sounds"),
            ("вызов функции", ": sounds"),
            ("clock_", "now"),
            ("function_", "call: sounds"),
            ("Music.", "play({})"),
        ] {
            let mut guard = OpeningResponseAudioGuard::default();
            let locales = ["en".into(), "he".into(), "ru".into()];
            assert!(guard.on_pcm(vec![16; 4800], false).is_none());
            assert!(
                guard.on_output_transcript(first, false, &locales).is_none(),
                "{first}"
            );
            assert!(guard.flush_deadline().is_none(), "{first}");
            assert!(guard.flush_if_ready(false).is_none(), "{first}");
            assert!(guard.on_pcm(vec![17; 14_400], false).is_none(), "{first}");
            assert!(guard.on_output_transcript(last, false, &locales).is_none());
            assert!(guard.tool_speech.blocked(), "{last}");
            assert!(guard.buf.is_empty());
        }
        let mut guard = OpeningResponseAudioGuard::default();
        let locales = ["en".into()];
        guard.on_output_transcript("Sounds", false, &locales);
        assert!(guard.on_pcm(vec![42; 14_400], false).is_none());
        assert_eq!(
            guard.on_output_transcript(" like fun!", false, &locales),
            Some(vec![42; 14_400])
        );
    }

    #[test]
    fn opening_response_audio_guard_unit_buffers_suppresses_and_flushes() {
        let mut g = OpeningResponseAudioGuard::default();
        let small = vec![12u8; 4_800]; // 100 ms (< 280 ms)
        assert!(g.on_pcm(small.clone(), false).is_none());
        // Split meta-ASR `"No"` + `" speech"` must discard buffered PCM cleanly.
        assert!(g.on_output_transcript("No", false, &["en".into()]).is_none());
        assert!(!g.suppressed);
        assert!(g.on_output_transcript(" speech", false, &["en".into()]).is_none());
        assert!(g.suppressed);
        assert!(g.buf.is_empty());
        assert!(g.flush_if_ready(false).is_none());

        // Also verify transport-level meta-ASR suppression (`transport_meta_asr_only = true`)
        // discards buffered opening audio even when `OutputTranscript` was stripped before reaching
        // the bridge.
        g.reset();
        assert!(g.on_pcm(small.clone(), false).is_none());
        assert!(g.flush_if_ready(true).is_none());
        assert!(g.suppressed);
        assert!(g.buf.is_empty());

        // Real spoken delta flushes < 280 ms buffered opening audio immediately.
        g.reset();
        assert!(g.on_pcm(small.clone(), false).is_none());
        let flushed = g.on_output_transcript("Here is", false, &["en".into()]).unwrap();
        assert_eq!(flushed.len(), small.len());
        assert!(g.released);
        // Subsequent audio chunks stream straight through.
        let tail = vec![7u8; 960];
        assert_eq!(g.on_pcm(tail.clone(), false).unwrap().len(), 960);

        // Exceeding 280 ms without transcript releases buffered + current PCM.
        g.reset();
        assert!(g.on_pcm(small.clone(), false).is_none());
        let more = vec![3u8; OPENING_AUDIO_GUARD_BYTES];
        let released = g.on_pcm(more.clone(), false).unwrap();
        assert_eq!(released.len(), small.len() + more.len());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn opening_audio_guard_suppresses_no_speech_leak_and_keeps_0db_tap_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let player = audio::Player::headless(48_000);
        player.set_silent_tap(true, 48_000);

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        // Model emits <= 280 ms of audio along with unbracketed "No speech." caption.
        let tone_pcm: Vec<u8> = (0..(24_000 * 180 / 1_000))
            .flat_map(|i| ((((i as f32) * 0.1).sin() * 6_000.0) as i16).to_le_bytes())
            .collect();
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::AudioPcm24k(tone_pcm.clone()));
        session.push_ok(VoiceEvent::OutputTranscript("No speech.".into()));
        session.push_ok(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && controller.runtime().ctx.traces.snapshot(10).recent_turns.is_empty()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(50));

        let mut saw_speaking = false;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackVoiceSpeaking) {
                saw_speaking = true;
            }
        }
        assert!(
            !saw_speaking,
            "\"No speech.\" leak with <=280 ms audio must NOT enter QuackVoiceSpeaking"
        );
        let tap = player.tap_samples(48_000);
        assert!(
            tap.iter().all(|&s| s == 0),
            "0 dB AudioTap must contain zero non-zero samples on suppressed \"No speech.\" leak"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn opening_audio_guard_suppresses_transport_stripped_meta_asr_leak() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let player = audio::Player::headless(48_000);
        player.set_silent_tap(true, 48_000);

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        let tone_pcm: Vec<u8> = (0..(24_000 * 180 / 1_000))
            .flat_map(|i| ((((i as f32) * 0.1).sin() * 6_000.0) as i16).to_le_bytes())
            .collect();
        session.push_ok(VoiceEvent::SessionReady);
        session.mark_transport_meta_asr_only();
        session.push_ok(VoiceEvent::AudioPcm24k(tone_pcm));
        session.push_ok(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && controller.runtime().ctx.traces.snapshot(10).recent_turns.is_empty()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(50));

        let mut saw_speaking = false;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackVoiceSpeaking) {
                saw_speaking = true;
            }
        }
        assert!(
            !saw_speaking,
            "transport-stripped meta-ASR leak with <=280 ms audio must NOT enter QuackVoiceSpeaking"
        );
        let tap = player.tap_samples(48_000);
        assert!(
            tap.iter().all(|&s| s == 0),
            "0 dB AudioTap must contain zero non-zero samples on transport-stripped leak"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn noise_only_input_transcript_never_fires_user_activity() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("<noise>".into()));
        session.push_ok(VoiceEvent::InputTranscript(".".into()));
        session.push_ok(VoiceEvent::InputTranscript("   ".into()));
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(60));

        let mut user_activity_events = 0usize;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackVoiceUserActivity) {
                user_activity_events += 1;
            }
        }
        assert_eq!(
            user_activity_events, 0,
            "noise-only InputTranscript deltas (<noise>, ., whitespace) must not unlock ListeningAudioGate"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn transport_absorbing_subturn_complete_does_not_absorb_final_turn_complete() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        // Transport already absorbed Gemini's intermediate sub-turn TurnComplete.
        let session = Arc::new(ScriptedResultVoiceSession::new().with_absorbs_subturn_complete());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "clock-1".into(),
            name: "clock_now".into(),
            arguments: serde_json::json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        // Wait until the local tool finished (`send_tool_response` called -> `in_flight_tools` empty,
        // `tool_completed_in_turn == true`), THEN deliver Gemini's single real final TurnComplete!
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && session.tool_response_count.load(Ordering::Acquire) == 0
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        // Allow bridge `LoopAction::ToolDone` to settle `in_flight_tools` before sending final TurnComplete.
        std::thread::sleep(Duration::from_millis(30));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && controller.runtime().ctx.traces.snapshot(10).recent_turns.is_empty()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.snapshot(10).recent_turns;
        handle.finish_idle(&controller);
        std::thread::sleep(Duration::from_millis(40));

        assert_eq!(
            traces.len(),
            1,
            "final TurnComplete must rotate turn rather than being double-skipped by bridge"
        );
        assert_eq!(traces[0].premature_turn_complete_count, 0);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn uplink_send_failure_propagates_and_closes_live_turn_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.fail_next_pcm_send("tungstenite send: broken pipe");
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(40));
        let frame = audio::CaptureFrame {
            level: audio::Level::of(&[500i16; 320]),
            samples: vec![500i16; 320].into(),
            index: 1,
        };
        handle.push_capture_frame(&frame, true);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = None;
        while Instant::now() < deadline {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) = core_rx.try_recv() {
                done_ok = Some(ok);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            done_ok,
            Some(false),
            "uplink send failure must close dead session cleanly with QuackVoiceDone(ok=false)"
        );
        assert!(session.is_closed());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn midturn_pcm24k_digital_zero_dropout_aborts_with_trace_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("stale-dropout-token");

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::OutputTranscript("Counting...".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        // > 1.5 s (72_000 bytes) of consecutive 0i16 samples triggers dropout recovery.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![
            0u8;
            PCM24K_ZERO_DROPOUT_BYTES + 400
        ]));
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done_ok = None;
        while Instant::now() < deadline {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) = core_rx.try_recv() {
                done_ok = Some(ok);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(done_ok, Some(false));
        assert!(
            handle.pcm24k_zero_dropout_detected(),
            "pcm24k digital-zero dropout must arm recovery signal on LiveVoiceTurnHandle"
        );
        assert!(
            controller.runtime().ctx.sessions.resume_token().is_none(),
            "pcm24k digital-zero dropout must clear stale ResumeToken before recovery"
        );
        let traces = controller.runtime().ctx.traces.snapshot(10).recent_turns;
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].error_kind.as_deref(), Some("pcm24k_zero_dropout"));
        assert!(!traces[0].wedged_resume_triggered);
    }

    #[test]
    fn youtube_control_pill_formats_crisp_transport_and_seek_chips() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = quack_agent::tools::QuackRuntime::new(
            quack_agent::tools::QuackRuntimeConfig::new(dir.path().to_path_buf()),
        )
        .unwrap();
        for (args, expected) in [
            (json!({ "action": "seek_delta", "position_secs": 30 }), "YouTube · +30s"),
            (json!({ "action": "seek_delta", "position_secs": -10 }), "YouTube · -10s"),
            (json!({ "action": "next" }), "YouTube · Next"),
            (json!({ "action": "previous" }), "YouTube · Previous"),
            (json!({ "action": "pause" }), "YouTube · Paused"),
            (json!({ "action": "resume" }), "YouTube · Playing"),
            (json!({ "action": "stop" }), "YouTube · Stopped"),
        ] {
            let res = ToolInvocationResult {
                tool: "youtube.control".into(),
                ok: true,
                duration_ms: 1,
                output: json!({ "action": args["action"] }),
            };
            assert_eq!(
                build_committed_tool_pill(&res, &args, None, &[], &runtime),
                (expected.to_string(), true, None),
                "args={args}"
            );
        }
    }

    #[test]
    fn cancelled_or_failed_call_never_returns_already_applied() {
        let args = json!({"action":"pause"});
        let mut guard = TurnToolLoopGuard::default();
        assert!(guard.check_and_record("youtube.control", &args).is_none());
        let blocked = guard.check_and_record("youtube.control", &args).unwrap();
        assert_eq!(blocked["ok"], false);
        assert_ne!(blocked["status"], "already_applied");

        guard.record_success("youtube.control", &args, &Value::Null);
        let applied = guard.check_and_record("youtube.control", &args).unwrap();
        assert_eq!(applied["ok"], true);
        assert_eq!(applied["status"], "already_applied");

        guard.reset();
        assert!(guard.check_and_record("youtube.control", &args).is_none());
        assert_eq!(guard.check_and_record("youtube.control", &args).unwrap()["ok"], false);
    }

    #[test]
    fn explicit_video_redirect_leaves_the_same_turn_open_for_youtube_or_a_retry() {
        let args = json!({"query": "trains"});
        for heard in [
            "שים לי סרטון של דחפורים",
            "תראה לי ביוטיוב...",
            "show me a video of trains",
            "play it on YouTube",
            "покажи видео про поезда",
        ] {
            let mut guard = TurnToolLoopGuard::default();
            assert!(guard.redirect_video("music.search", &args, heard).is_none());
            let receipt = guard.redirect_video("music.play", &args, heard).unwrap();
            assert_eq!(receipt["ok"], false, "{heard}");
            assert_eq!(receipt["error"], "video_medium_requested");
            assert_eq!(receipt["retryable"], true);
            assert!(guard.redirect_video("youtube.play", &args, heard).is_none());
            assert!(guard.check_and_record("youtube.play", &args).is_none());

            // If the provider ignores the redirect, normal admission still applies.
            guard.reset();
            assert!(guard.redirect_video("music.play", &args, heard).is_some());
            assert!(guard.redirect_video("music.play", &args, heard).is_none());
            assert!(guard.check_and_record("music.play", &args).is_none());
        }
    }

    #[test]
    fn video_markers_require_whole_phrases_and_preserve_recording_requests() {
        let args = json!({"query": "trains"});
        for heard in [
            "in YouTube",
            "from YouTube",
            "YouTube video",
            "a video about trains",
            "watch a video",
            "show me a video",
            "video of trains",
            "video about trains",
            "video of trains by the coast on YouTube",
            "מיוטיוב",
            "ביו טיוב",
            "סרטון על רכבות",
            "סרטונים של רכבות",
            "סרטונים על רכבות",
            "וידאו של רכבות",
            "וידאו על רכבות",
            "на ютубе",
            "в ютубе",
            "на YouTube",
            "видео про поезда",
            "видео о поездах",
            "видео с поездами",
            "покажи видео",
            "No, show me a video of trains",
            "לא, תראה לי סרטון של רכבות",
            "Play Beethoven Symphony No. 5 on YouTube",
            "תראה לי סרטון של אל על",
            "סרטון של אל על ביוטיוב",
            "покажи видео про поезда без слов",
            "Play a video of trains without lyrics",
        ] {
            assert!(should_redirect_music_to_youtube(heard, &args), "{heard}");
        }
        for heard in [
            "Video Games by Lana Del Rey",
            "Play Video Killed the Radio Star by The Buggles",
            "Play A Video of Trains by The Hornets",
            "play X on YouTube Music",
            "show me a video on YT Music",
            "שים שיר ביוטיוב מיוזיק",
            "שים שיר ביוטיוב מוזיקה",
            "סרטון של יוטיוב מיוזיק",
            "וידאו על יוטיוב מוזיקה",
            "покажи видео на ютуб мьюзик",
            "покажи видео на ютуб музыка",
            "video",
            "video office",
            "покажи видеоклип",
            "play a song",
            "Not on YouTube, play Yellow",
            "Play Yellow, not on YouTube",
            "Play music instead of a video of trains",
            "לא ביוטיוב, תשמיע את השיר",
            "אל תשים ביוטיוב, שים שיר",
            "не на ютубе, включи песню",
            "stop the video on YouTube and play some jazz music",
            "I don't want a video of it, just play the song",
        ] {
            assert!(!should_redirect_music_to_youtube(heard, &args), "{heard}");
        }
        // Once an audio request was admitted in this turn, a late final transcript must not
        // redirect a subsequent music.play retry into youtube.play, and calling redirect_video
        // must never mutate RecordingRetry state.
        let mut retry_guard = TurnToolLoopGuard::default();
        assert!(retry_guard.check_and_record("music.play", &args).is_none());
        retry_guard.record_launch_outcome("music.play", &args, false);
        retry_guard
            .recording_retry
            .observe(&json!({"ok": false, "code": "no_confident_match"}));
        assert!(retry_guard
            .redirect_video("music.play", &args, "show me a video of trains")
            .is_none());
        assert!(retry_guard
            .check_and_record("music.play", &json!({"query": "Sky by North Sea"}))
            .is_none());
        assert!(!should_redirect_music_to_youtube(
            "Play A Video of Trains",
            &json!({"artist": "The Hornets"}),
        ));
        assert!(should_redirect_music_to_youtube(
            "Show me a video",
            &json!({"artist": " "}),
        ));
    }

    #[test]
    fn kitchen_replay_one_media_choice_even_for_simultaneous_calls() {
        for (first, second) in [
            ("music.play", "youtube.play"),
            ("youtube.play", "music.play"),
        ] {
            let mut guard = TurnToolLoopGuard::default();
            let request = json!({"query":"Harbor by Coastline"});
            let other = json!({"query":"Harbor"});
            assert!(guard.check_and_record(first, &request).is_none());
            let pending = guard.check_and_record(second, &other).unwrap();
            assert_ne!(pending["status"], "already_applied");
            guard.record_launch_outcome(first, &request, true);
            assert!(guard.check_and_record(second, &other).is_some());
            guard.reset();
            assert!(guard.check_and_record(second, &other).is_none());
        }
        let mut guard = TurnToolLoopGuard::default();
        let args = json!({"query":"Harbor"});
        assert!(guard.check_and_record("music.play", &args).is_none());
        guard.record_launch_outcome("music.play", &args, false);
        guard
            .recording_retry
            .observe(&json!({"ok":false,"code":"backend_error"}));
        assert!(guard.check_and_record("youtube.play", &args).is_some());
        assert!(!launch_applied(
            "youtube.play",
            true,
            &json!({"status":"superseded"})
        ));
        assert!(!launch_applied(
            "music.play",
            true,
            &json!({"dispatch":{"started":false}})
        ));
    }

    #[test]
    fn kitchen_replay_failed_song_search_does_not_start_a_video_or_loop() {
        let mut guard = TurnToolLoopGuard::default();
        let song = json!({"query":"The Beacon on the Bay by Coastline"});
        let video = json!({"query":"The Beacon on the Bay"});
        assert!(guard.check_and_record("music.play", &song).is_none());
        guard.record_launch_outcome("music.play", &song, false);
        guard
            .recording_retry
            .observe(&json!({"ok":false,"code":"no_confident_match"}));
        let response = guard
            .check_and_record("youtube.play", &video)
            .expect("keep the music request on audio");
        assert_eq!(response["ok"], false);
        assert_eq!(response["retryable"], false);
        assert_eq!(
            guard.check_and_record("youtube.play", &video).unwrap()["silent_ack"],
            true
        );
        assert_eq!(
            guard.check_and_record("music.play", &song).unwrap()["silent_ack"],
            true
        );
        guard.reset();
        assert!(guard.check_and_record("youtube.play", &video).is_none());
    }

    #[test]
    fn music_candidate_offer_admits_one_id_pick_skips_transient_failed_pill_and_dedupes_third() {
        let mut guard = TurnToolLoopGuard::default();
        let initial_args = json!({ "query": "Beethoven 5th Symphony" });
        assert!(
            guard
                .check_and_record("music.play", &initial_args)
                .is_none()
        );
        guard.record_launch_outcome("music.play", &initial_args, false);

        let miss_with_candidates = json!({
            "ok": false,
            "code": "no_confident_match",
            "retryable": true,
            "candidates": [{
                "id": "qkOffer0001",
                "title": "Symphony No. 5 in C Minor, Op. 67: I. Allegro con brio",
                "artist": "Ludwig van Beethoven, Philharmonic Orchestra",
            }],
        });
        guard.recording_retry.observe(&miss_with_candidates);

        let pick_args = json!({ "query": "qkOffer0001" });
        assert!(
            guard.check_and_record("music.play", &pick_args).is_none(),
            "offered candidate id must be admitted once after no_confident_match"
        );
        guard.record_launch_outcome("music.play", &pick_args, true);

        let third = guard
            .check_and_record("music.play", &json!({ "query": "qkOffer0001" }))
            .expect("third music.play after started candidate pick must be blocked");
        assert_eq!(third["status"], "already_applied");
        assert_eq!(third["deduplicated"], true);

        let dir = tempfile::tempdir().unwrap();
        let runtime = quack_agent::tools::QuackRuntime::new(
            quack_agent::tools::QuackRuntimeConfig::new(dir.path().to_path_buf()),
        )
        .unwrap();
        let miss_res = ToolInvocationResult {
            tool: "music.play".into(),
            ok: false,
            duration_ms: 12,
            output: miss_with_candidates,
        };
        assert_eq!(
            build_committed_tool_pill(&miss_res, &initial_args, None, &[], &runtime),
            (String::new(), false, None),
            "no_confident_match with offered candidates must skip transient Failed pill"
        );
        for output in [
            json!({ "ok": false, "code": "no_confident_match", "candidates": [] }),
            json!({ "ok": false, "code": "no_confident_match" }),
            json!({
                "ok": false,
                "code": "backend_error",
                "candidates": [{ "id": "qkOffer0001" }]
            }),
        ] {
            let res = ToolInvocationResult {
                tool: "music.play".into(),
                ok: false,
                duration_ms: 12,
                output,
            };
            assert_eq!(
                build_committed_tool_pill(&res, &initial_args, None, &[], &runtime),
                ("Music · Failed".to_string(), false, None)
            );
        }
    }

    #[test]
    fn turn_tool_loop_guard_blocks_repeated_and_excess_media_calls_per_turn() {
        let mut guard = TurnToolLoopGuard::default();
        // First pause runs; identical pause calls 2..15 in the same turn are blocked.
        assert!(guard.check_and_record("youtube.control", &json!({ "action": "pause" })).is_none());
        for _ in 0..14 {
            assert!(guard.check_and_record("youtube.control", &json!({ "action": "pause" })).is_some());
        }
        // Up to 3 distinct media transport calls per turn are allowed; 4th is blocked.
        assert!(guard.check_and_record("youtube.control", &json!({ "action": "resume" })).is_none());
        assert!(guard.check_and_record("youtube.control", &json!({ "action": "next" })).is_none());
        assert!(guard.check_and_record("youtube.control", &json!({ "action": "previous" })).is_some());
        // `media.stop` stays exempt from the 3-call transport budget while still deduplicating.
        assert!(guard.check_and_record("media.stop", &json!({})).is_none());
        assert!(guard.check_and_record("media.stop", &json!({})).is_some());

        // Read-only idempotent queries deduplicate within one provider turn to stop double-speak.
        assert!(guard.check_and_record("clock.now", &json!({})).is_none());
        let dup_clock = guard
            .check_and_record("clock.now", &json!({}))
            .expect("duplicate clock.now in same turn must be deduplicated");
        assert_eq!(dup_clock["deduplicated"], true);
        assert!(dup_clock["instruction"].as_str().is_some());

        // Incomplete proposals with no target do not reserve a home effect.
        assert!(guard.check_and_record("home.set", &json!({})).is_none());
        assert!(guard.check_and_record("home.set", &json!({})).is_none());

        // New provider turn resets counts cleanly.
        guard.reset();
        assert!(guard.check_and_record("youtube.control", &json!({ "action": "pause" })).is_none());
        assert!(guard.check_and_record("clock.now", &json!({})).is_none());
    }

    #[test]
    fn launch_family_loop_guard_dedupes_applied_launches_and_allows_retry_after_miss() {
        let mut guard = TurnToolLoopGuard::default();
        // First sounds.play miss does NOT lock out a corrected sounds.play in the same turn.
        let fox_args = json!({"query": "fox"});
        assert!(guard.check_and_record("sounds.play", &fox_args).is_none());
        let miss_out =
            json!({"ok": true, "status": "ambiguous_miss", "presentation": {"playing": false}});
        assert!(!launch_applied("sounds.play", true, &miss_out));
        guard.record_launch_outcome("sounds.play", &fox_args, launch_applied("sounds.play", true, &miss_out));

        let red_fox_args = json!({"query": "red fox"});
        assert!(guard.check_and_record("sounds.play", &red_fox_args).is_none());
        // Once a sound actually plays, every subsequent sounds.play / sounds.replay is deduped.
        let play_out = json!({"ok": true, "status": "playing", "presentation": {"playing": true}});
        assert!(launch_applied("sounds.play", true, &play_out));
        guard.record_launch_outcome("sounds.play", &red_fox_args, launch_applied("sounds.play", true, &play_out));
        let dup = guard
            .check_and_record("sounds.play", &json!({"query": "duck"}))
            .expect("second applied sounds.play in same turn must be deduped");
        assert_eq!(dup["status"], "already_applied");
        assert_eq!(dup["deduplicated"], true);
        let replay = guard
            .check_and_record("sounds.replay", &json!({}))
            .expect("same-family sounds.replay after playing must be deduped");
        assert_eq!(replay["status"], "already_applied");
        let self_close = guard
            .check_and_record("sounds.close", &json!({}))
            .expect("same-turn sounds.close right after sounds.play must be rejected");
        assert_eq!(self_close["status"], "already_applied");

        // A canvas and a media player can each launch once.
        let canvas_a = json!({"title": "a"});
        assert!(guard.check_and_record("canvas.show", &canvas_a).is_none());
        guard.record_launch_outcome(
            "canvas.show",
            &canvas_a,
            launch_applied("canvas.show", true, &json!({"ok": true})),
        );
        assert_eq!(
            guard.check_and_record("canvas.show", &json!({"title": "b"})).unwrap()["status"],
            "already_applied"
        );
        assert_eq!(
            guard.check_and_record("canvas.close", &json!({})).unwrap()["status"],
            "already_applied"
        );
        let yt_lofi = json!({"query": "lofi"});
        assert!(guard.check_and_record("youtube.play", &yt_lofi).is_none());
        // Cancelling an in-flight launch frees the pending slot so a retry runs cleanly.
        guard.cancel_pending_launch("youtube.play", &yt_lofi);
        assert!(guard.check_and_record("youtube.play", &yt_lofi).is_none());
        guard.record_launch_outcome(
            "youtube.play",
            &yt_lofi,
            launch_applied("youtube.play", true, &json!({"ok": true})),
        );
        assert_eq!(
            guard.check_and_record("youtube.play", &json!({"query": "jazz"})).unwrap()["status"],
            "already_applied"
        );
    }

    #[test]
    fn post_tool_stray_fence_and_clean_action_launch_rules_block_duplicates_not_data() {
        // Action launches trigger pre+post suppression; data queries, misses, sounds.create,
        // superseded calls, and failures never do so disambiguation & creation notices stay audible.
        assert!(is_clean_action_launch("canvas.show", true, &json!({"ok": true})));
        assert!(is_clean_action_launch("youtube.play", true, &json!({"ok": true})));
        assert!(is_clean_action_launch(
            "sounds.play",
            true,
            &json!({"status": "playing", "presentation": {"playing": true}})
        ));
        assert!(!is_clean_action_launch("sounds.create", true, &json!({"ok": true})));
        assert!(!is_clean_action_launch(
            "sounds.play",
            true,
            &json!({"status": "ambiguous_miss", "candidates": ["dump truck", "fire truck"]})
        ));
        assert!(!is_clean_action_launch(
            "sounds.play",
            true,
            &json!({"status": "cache_miss", "create_job": {"id": "j1"}})
        ));
        assert!(!is_clean_action_launch(
            "sounds.different",
            true,
            &json!({"status": "creating_different"})
        ));
        assert!(!is_clean_action_launch(
            "sounds.different",
            true,
            &json!({"status": "needs_create"})
        ));
        assert!(!is_clean_action_launch(
            "canvas.show",
            true,
            &json!({"status": "superseded"})
        ));
        assert!(!is_clean_action_launch("weather.get", true, &json!({"ok": true})));
        assert!(!is_clean_action_launch("canvas.show", false, &json!({"ok": false})));
        assert!(!is_clean_action_launch(
            "canvas.show",
            true,
            &json!({"ok": true, "error": "failed"})
        ));

        // Unvoiced data-query rotation must NOT arm the stray fence; completed action/voiced
        // tool turns DO arm it; sound turns keep sound_post_turn_fence instead.
        assert!(!should_arm_post_tool_stray_fence(true, false, false, false));
        assert!(should_arm_post_tool_stray_fence(true, false, true, false));
        assert!(should_arm_post_tool_stray_fence(true, false, false, true));
        assert!(!should_arm_post_tool_stray_fence(true, true, true, true));

        let mut fence = PostToolStrayTurnFence::default();
        let t0 = Instant::now();
        assert!(!fence.is_active(t0));
        assert_eq!(fence.remaining(t0), None);
        fence.arm();
        assert!(fence.is_active(t0));
        assert_eq!(fence.remaining(t0), None);
        fence.start_window(t0);
        assert_eq!(
            fence.remaining(t0 + Duration::from_millis(500)),
            Some(POST_TOOL_STRAY_TURN_WINDOW - Duration::from_millis(500))
        );
        assert!(fence.is_active(t0 + Duration::from_millis(862)));
        assert_eq!(
            fence.remaining(t0 + POST_TOOL_STRAY_TURN_WINDOW),
            None
        );
        assert_eq!(
            fence.remaining(t0 + POST_TOOL_STRAY_TURN_WINDOW + Duration::from_millis(1)),
            None
        );
        assert!(!fence.is_active(t0 + POST_TOOL_STRAY_TURN_WINDOW + Duration::from_millis(1)));

        fence.arm();
        fence.start_window(t0);
        fence.lift();
        assert!(!fence.is_active(t0));
        assert_eq!(fence.remaining(t0), None);
    }

    #[test]
    fn turn_reply_language_switches_english_to_hebrew_before_input_transcript() {
        let locale = quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        };
        let mut lang = TurnReplyLanguage::default();
        // Prior session was English, but model explicitly sets Hebrew before ASR lands.
        assert_eq!(
            lang.tool_language(&json!({"lang": "he"}), "", &locale, Some("en")).as_deref(),
            Some("he")
        );
        // Prior session was Hebrew; model defaults `lang` to "en" before ASR lands -> keep Hebrew.
        let mut lang_he = TurnReplyLanguage::default();
        assert_eq!(
            lang_he.tool_language(&json!({"lang": "en"}), "", &locale, Some("he")).as_deref(),
            Some("he")
        );
        // Current-turn Hebrew script always wins over everything.
        let mut lang_script = TurnReplyLanguage::default();
        assert_eq!(
            lang_script
                .tool_language(&json!({"lang": "en"}), "מה השעה", &locale, Some("en"))
                .as_deref(),
            Some("he")
        );
    }

    #[test]
    fn localize_committed_pill_translates_hebrew_and_russian_and_preserves_names() {
        assert_eq!(
            localize_committed_pill("Media · Stopped", Some("he")),
            "מדיה · נעצר"
        );
        assert_eq!(
            localize_committed_pill("Volume · 60%", Some("he")),
            "עוצמה · 60%"
        );
        assert_eq!(
            localize_committed_pill("Music · Playing · Kitchen", Some("ru")),
            "Музыка · Играет · Kitchen"
        );
        assert_eq!(
            localize_committed_pill("Media · Stopped", Some("en")),
            "Media · Stopped"
        );
        assert_eq!(
            localize_committed_pill("Media · Stopped", None),
            "Media · Stopped"
        );
        assert_eq!(
            localize_committed_pill("YouTube · Paused", Some("he")),
            "יוטיוב · מושהה"
        );
        assert_eq!(
            localize_committed_pill("YouTube · +30s", Some("he")),
            "יוטיוב · +30s"
        );
        assert_eq!(
            localize_committed_pill("YouTube · Seek", Some("ru")),
            "Ютуб · Перемотка"
        );
        assert_eq!(
            localize_committed_pill("YouTube · Autoplay", Some("he")),
            "יוטיוב · ניגון אוטומטי"
        );
        assert_eq!(
            localize_committed_pill("YouTube · Audio", Some("ru")),
            "Ютуб · Аудио"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn rapid_15x_youtube_control_calls_deduplicate_suppress_chatter_and_close_mic_with_zero_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);

        // Start a YouTube video first so `youtube.control` pause succeeds cleanly.
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("warm-yt".to_string());
        let rt_handle = controller.tokio_rt.handle().clone();
        rt_handle
            .block_on(controller.runtime().ctx.youtube.play(None, Some("lullaby")))
            .unwrap();

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new().with_absorbs_subturn_complete());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::ResumeToken("warm-after-yt-pause".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Pause YouTube".into())));
        for idx in 0..15 {
            session.push_ok(VoiceEvent::ToolCall {
                call_id: format!("yt-pause-{idx}"),
                name: "youtube".into(),
                arguments: json!({ "action": "pause" }),
            });
        }
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 15
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 15);

        // Even if Gemini tries to emit TTS + partial caption, silent_ack suppresses it;
        // and with 0 audio chunks queued, TurnComplete immediately closes mic preserving ResumeToken.
        session.push_ok(VoiceEvent::OutputTranscript("YouTube · Paused".into()));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_done = false;
        let mut saw_speaking = false;
        let mut saw_resume = false;
        while Instant::now() < deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceSpeaking) => saw_speaking = true,
                Ok(CoreEvent::QuackVoiceResumeListening) => saw_resume = true,
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    saw_done = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_done, "silent_ack turn with 0 audio chunks must close cleanly");
        assert!(!saw_speaking, "silent_ack must suppress post-tool TTS");
        assert!(
            !saw_resume,
            "CloseMicPreserveSession must close mic instead of resuming listening"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-after-yt-pause")
        );
        assert_eq!(
            controller.voice_tool_pill_snapshot().0,
            "YouTube · Paused"
        );

        let responses = session.tool_responses.lock().unwrap();
        let dedup_count = responses
            .iter()
            .filter(|(_, _, resp)| resp.get("deduplicated") == Some(&json!(true)))
            .count();
        assert_eq!(dedup_count, 14, "expected 14 deduplicated responses: {responses:?}");
        assert_eq!(
            controller.runtime().ctx.youtube.playback_state().status,
            quack_agent::youtube::YouTubeStatus::Paused
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn silent_ack_youtube_play_without_turn_complete_closes_cleanly_within_1s() {
        exercise_silent_ack_timeout(None);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn silent_ack_timeout_keeps_genuine_followup_open() {
        for followup in [
            VoiceEvent::InputTranscript("What time is it?".into()),
            VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())),
        ] {
            exercise_silent_ack_timeout(Some(followup));
        }
    }

    #[cfg(feature = "qa")]
    fn exercise_silent_ack_timeout(followup: Option<VoiceEvent>) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("warm-yt-silent");

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play ducks on YouTube".into(),
        )));
        let play = || VoiceEvent::ToolCall {
            call_id: "yt-silent-1".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "ducks" }),
        };
        session.push_ok(play());
        // Intentionally do NOT push TurnComplete (reproduces Gemini obeying silent prompt rule).
        controller.inject_qa_voice(session.clone());

        let started = Instant::now();
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        let deadline = started + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        if let Some(followup) = followup {
            session.push_ok(followup);
            std::thread::sleep(Duration::from_millis(800));
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "followup-clock".into(),
                name: "clock_now".into(),
                arguments: json!({}),
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while session.tool_response_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses.len(), 2, "silent ack closed over the follow-up");
            assert_eq!(responses[1].0, "followup-clock");
            drop(responses);
            assert!(!session.is_closed());
            handle.cancel(&controller);
            return;
        }
        // A retransmission of the accepted call cannot cancel the armed close.
        session.push_ok(play());
        let deadline = Instant::now() + Duration::from_millis(1_800);
        let mut saw_done = false;
        let mut saw_speaking = false;
        let mut saw_resume = false;
        while Instant::now() < deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceSpeaking) => saw_speaking = true,
                Ok(CoreEvent::QuackVoiceResumeListening) => saw_resume = true,
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    saw_done = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(
            saw_done,
            "silent_ack youtube.play without TurnComplete must close cleanly via SilentAckCloseTimeout (elapsed={:?})",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_millis(1_500),
            "expected close within <1.5s, got {:?}",
            started.elapsed()
        );
        assert!(!saw_speaking, "silent_ack must not emit spoken output");
        assert!(
            !saw_resume,
            "silent_ack terminal close must not resume follow-up listening"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-yt-silent")
        );
        let traces = controller.runtime().ctx.traces.recent(5);
        assert_eq!(traces.len(), 1, "expected exactly 1 trace pushed; got {traces:?}");
        assert_eq!(traces[0].status, "ok");
    }

    #[cfg(feature = "qa")]
    #[test]
    fn youtube_search_then_play_suppresses_chatter_and_ends_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("warm-yt-search-play");

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play Wheels on the Bus on YouTube in English".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "yt-s-1".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "search", "query": "Wheels on the Bus" }),
        });
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_response_count.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // Model follows youtube.search with youtube.play in the same turn.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "yt-p-1".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "Wheels on the Bus" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_response_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 2);

        // Post-play confirmation chatter ("Want another version?") must be suppressed and the turn closed.
        session.push_ok(VoiceEvent::OutputTranscript(
            "I started Wheels on the Bus. Want another version?".into(),
        ));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_done = false;
        let mut saw_speaking = false;
        let mut saw_resume = false;
        while Instant::now() < deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceSpeaking) => saw_speaking = true,
                Ok(CoreEvent::QuackVoiceResumeListening) => saw_resume = true,
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    saw_done = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_done, "search->play turn must close cleanly");
        assert!(!saw_speaking, "search->play must suppress post-play confirmation chatter");
        assert!(!saw_resume, "search->play must end turn instead of reopening follow-up listening");
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-yt-search-play")
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn standalone_youtube_search_still_allows_reply_and_keeps_followup_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Search YouTube for space documentaries".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "yt-search-only".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "search", "query": "space documentaries" }),
        });
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_response_count.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        session.push_ok(VoiceEvent::OutputTranscript("I found three videos.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_speaking = false;
        let mut saw_resume = false;
        while Instant::now() < deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceSpeaking) => saw_speaking = true,
                Ok(CoreEvent::QuackVoiceResumeListening) => {
                    saw_resume = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_speaking, "standalone youtube.search must still speak results");
        assert!(saw_resume, "standalone youtube.search must keep follow-up listening open");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn announced_sound_allows_pretranscript_replay_after_playback() {
        let (_dir, controller) = duck_sound_controller();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Play a duck".into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        controller.inject_qa_voice(session.clone());
        let player = audio::Player::headless(48_000);
        player.set_silent_tap(true, 48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let ready = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) == 0 && Instant::now() < ready {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_millis(4_500);
        while controller.voice_sound_boundary.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            assert!(player.render_frames(960, 2).iter().all(|&s| s == 0));
            std::thread::sleep(Duration::from_millis(5));
        }
        let id = controller.voice_sound_boundary.swap(0, Ordering::AcqRel);
        assert_ne!(id, 0, "no sound boundary before the Thinking watchdog");
        assert!(player.tap_snapshot().nonzero_frames >= 48 * 60);
        let sounds = &controller.runtime().ctx.sounds;
        assert_eq!(sounds.active().unwrap().presentation_id, id);
        assert!(core_rx.try_iter().any(|ev| matches!(ev, CoreEvent::QuackVoicePauseMic)));
        assert!(sounds.stop_audio_for_presentation(id));
        assert!(sounds.active().unwrap().audio_stopped);

        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-again".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "replay" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses.lock().unwrap();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[1].2["status"], "replaying");
        drop(responses);
        handle.cancel(&controller);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn household_contract_no_unannounced_sound() {
        household_replay::replay_sound_request(household_replay::SoundRequest::SilentComplete);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn household_contract_announcement_timeout() {
        household_replay::replay_sound_request(household_replay::SoundRequest::SilentTimeout);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn household_contract_stop_music_then_cow() {
        household_replay::replay_sound_request(household_replay::SoundRequest::StopThenCow);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn household_contract_cow_replaces_music() {
        household_replay::replay_sound_request(household_replay::SoundRequest::CowReplacesMusic);
    }

    #[test]
    fn only_asks_to_stop_recognizes_bare_stop_and_allows_compound() {
        for stop in [
            "Stop", "Stop!", "Hey Quack, stop please", "stop playing", "quiet",
            "Stop the music", "עצור", "תפסיק", "די", "תעצור את המוזיקה",
            "Стоп", "Хватит", "Останови музыку", "",
        ] {
            assert!(only_asks_to_stop(stop, true), "expected stop-only: {stop:?}");
        }
        assert!(only_asks_to_stop("Stop the music and play a cow", false));
        for compound in [
            "Stop the music and play a cow",
            "תעצור את המוזיקה ותשמיע לי קול של פרה",
            "Останови музыку и включи звук коровы",
            "Play a cow sound",
        ] {
            assert!(!only_asks_to_stop(compound, true), "expected compound/play: {compound:?}");
        }
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn household_contract_stop_only() {
        household_replay::replay_sound_request(household_replay::SoundRequest::StopOnly);
    }

    #[cfg(feature = "qa")]
    fn duck_sound_controller() -> (tempfile::TempDir, Arc<QuackApplianceController>) {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        std::fs::create_dir_all(packs_dir.join("duck")).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([240, 200, 40, 255]))
            .save(packs_dir.join("duck/visual.png"))
            .unwrap();
        audio::wav::write_mono(&packs_dir.join("duck/duck-take-1.wav"), 24_000, &vec![200i16; 36_000])
            .unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.packs_dir = Some(packs_dir);
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        (dir, controller)
    }

    #[cfg(feature = "qa")]
    #[test]
    fn heard_sound_slip_returns_clarification_before_dispatch() {
        let (_dir, controller) = duck_sound_controller();
        let ctx = &controller.runtime().ctx;
        ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into()],
            follow_spoken_language: true,
        });
        ctx.pack_index
            .upsert(&quack_agent::PackRecord {
                canonical_id: "rhinoceros".into(),
                subject: "rhinoceros".into(),
                title: "Rhinoceros".into(),
                aliases_he: "קרנף".into(),
                local_path: Some("packs/rhinoceros".into()),
                ..Default::default()
            })
            .unwrap();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "איזה קול עושה חרנף?".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "sound-slip".into(),
            name: "sounds".into(),
            arguments: json!({"action": "play", "subject": "duck", "lang": "en"}),
        });
        controller.inject_qa_voice(session.clone());
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_response_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let responses = session.tool_responses.lock().unwrap();
        assert_eq!(responses.len(), 1);
        let (id, name, receipt) = &responses[0];
        assert_eq!(id, "sound-slip");
        assert_eq!(name, "sounds");
        assert_eq!(receipt["status"], "ambiguous_miss");
        assert_eq!(receipt["reply_lang"], "he");
        assert_eq!(receipt["candidates"][0]["id"], "rhinoceros");
        drop(responses);
        assert!(ctx.sounds.active().is_none());
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn video_medium_guard_redirects_music_play_in_live_loop_and_honors_negation() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into()],
            follow_spoken_language: true,
        });
        // Positive: explicit Hebrew video phrase redirects music.play in the live loop.
        {
            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "תראה לי סרטון של רכבות".into(),
            )));
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "vid-guard-1".into(),
                name: "music".into(),
                arguments: json!({"action": "play", "query": "רכבות"}),
            });
            controller.inject_qa_voice(session.clone());
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.tool_response_count.load(Ordering::Acquire) == 0
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses.len(), 1);
            assert_eq!(responses[0].0, "vid-guard-1");
            assert_eq!(responses[0].2["ok"], false);
            assert_eq!(responses[0].2["error"], "video_medium_requested");
            assert_eq!(responses[0].2["retryable"], true);
            drop(responses);
            handle.cancel(&controller);
        }
        // Negative: negated YouTube mention must NOT trigger video_medium_requested.
        {
            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "Not on YouTube, play Yellow".into(),
            )));
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "vid-neg-1".into(),
                name: "music".into(),
                arguments: json!({"action": "play", "query": "Yellow"}),
            });
            controller.inject_qa_voice(session.clone());
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.tool_response_count.load(Ordering::Acquire) == 0
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses.len(), 1);
            assert_ne!(
                responses[0].2["error"],
                json!("video_medium_requested"),
                "negated YouTube mention must not be redirected as a video request"
            );
            drop(responses);
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn followup_idle_close_with_live_snapshot_words_is_not_labeled_idle_timeout() {
        let (_dir, controller) = duck_sound_controller();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What does a duck sound like?".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript("Quack!".into()));
        session.push_ok(VoiceEvent::TurnComplete);
        session.push_ok(VoiceEvent::InputTranscriptSnapshot("hello".into()));
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(5).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!controller.runtime().ctx.traces.recent(5).is_empty());
        // Wait briefly so the live snapshot event is processed in Turn 2 before closing idle.
        std::thread::sleep(Duration::from_millis(50));
        handle.finish_idle_with_speech_seen(&controller, true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let followup = loop {
            if let Some(trace) = controller
                .runtime()
                .ctx
                .traces
                .recent(5)
                .into_iter()
                .find(|t| t.trigger.as_deref() == Some("followup"))
            {
                break trace;
            }
            assert!(Instant::now() < deadline, "missing follow-up trace");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            !followup.saw_input_transcript,
            "snapshot-only turn must keep saw_input_transcript=false so !saw_live_snapshot_words is exercised"
        );
        assert_ne!(
            followup.status, "idle_timeout",
            "follow-up with live snapshot words must not be labeled idle_timeout"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn pre_tool_speech_plus_sounds_play_fences_stray_second_turn_and_duplicate_sound() {
        let (_dir, controller) = duck_sound_controller();

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What does a duck sound like?".into(),
        )));
        // Pre-tool filler speech before calling sounds.play.
        session.push_ok(VoiceEvent::OutputTranscript("Let me play a duck! ".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        // Wait for first sounds.play tool response, then complete Turn 1 so pending_sound drains.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        let initial_sound = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("duck sound presentation should be active");
        let initial_pres_id = initial_sound.presentation_id;

        session.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(120));

        // Stray post-tool Turn 2 (delayed speech + duplicate sounds.play while sound owns speaker).
        session.push_ok(VoiceEvent::OutputTranscript("Here is a duck sound!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![77u8; 4_800]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-dup-2".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 2);
        std::thread::sleep(Duration::from_millis(80));

        // Active Sound Pack must NOT have been aborted or replaced, and mic must stay paused.
        let active_after = controller
            .runtime()
            .ctx
            .sounds
            .active()
            .expect("active sound must survive stray second turn");
        assert_eq!(active_after.presentation_id, initial_pres_id);
        assert!(active_after.playing && !active_after.audio_stopped);

        let responses = session.tool_responses.lock().unwrap();
        let dup_resp = &responses[1].2;
        assert_eq!(dup_resp.get("deduplicated"), Some(&json!(true)), "responses={responses:?}");
        assert_eq!(dup_resp.get("status"), Some(&json!("already_playing")));
        drop(responses);

        let mut resumed_during_sound = false;
        while let Ok(ev) = core_rx.try_recv() {
            if matches!(ev, CoreEvent::QuackVoiceResumeListening) {
                resumed_during_sound = true;
            }
        }
        assert!(
            !resumed_during_sound,
            "stray Turn 2 while sound owns speaker must not send QuackVoiceResumeListening"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn post_sound_followup_idle_noise_without_transcript_preserves_resume_token() {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        std::fs::create_dir_all(packs_dir.join("duck")).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([240, 200, 40, 255]))
            .save(packs_dir.join("duck/visual.png"))
            .unwrap();
        audio::wav::write_mono(&packs_dir.join("duck/duck-take-1.wav"), 24_000, &vec![200i16; 4_800])
            .unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.packs_dir = Some(packs_dir);
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("warm-after-duck-sound");

        let player = audio::Player::headless(48_000);
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What does a duck sound like?".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-sound-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, None)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(5).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !controller.runtime().ctx.traces.recent(5).is_empty(),
            "Turn 1 trace must settle before simulated post-sound idle noise timeout"
        );

        // Post-sound ambient noise trips local VAD (`speech_seen_before_idle=true`) with zero
        // user transcript and times out quietly: ResumeToken must stay warm!
        handle.finish_idle_with_speech_seen(&controller, true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let followup = loop {
            if let Some(trace) = controller
                .runtime()
                .ctx
                .traces
                .recent(5)
                .into_iter()
                .find(|t| t.trigger.as_deref() == Some("followup"))
            {
                break trace;
            }
            assert!(Instant::now() < deadline, "missing follow-up trace");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(followup.status, "idle_timeout");
        assert!(!followup.saw_input_transcript);
        assert_eq!(followup.error_kind, None);
        assert!(
            controller
                .voice_provider_cooldowns
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            session.is_closed(),
            "finish_idle_with_speech_seen must close voice session cleanly"
        );
        assert!(
            !core_rx
                .try_iter()
                .any(|ev| matches!(ev, CoreEvent::QuackVoiceDone { ok: false, .. })),
            "unexpected failing QuackVoiceDone event"
        );
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("warm-after-duck-sound"),
            "post-sound ambient VAD false trigger without transcript must NOT wipe ResumeToken"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn non_object_tool_arguments_return_invalid_arguments_receipt_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("איזה קול עושה ברווז?".into()));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "bad-arr".into(),
            name: "sounds".into(),
            arguments: json!(["duck"]),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "bad-str".into(),
            name: "sounds".into(),
            arguments: json!("duck"),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "bad-null".into(),
            name: "web_search".into(),
            arguments: Value::Null,
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 3);
        for (id, _, payload) in &responses {
            assert_eq!(payload["ok"], json!(false), "call {id} must return ok=false");
            assert_eq!(
                payload["error"],
                json!("invalid_arguments"),
                "call {id} must return invalid_arguments"
            );
        }
        session.push_ok(VoiceEvent::TurnComplete);
    }

    #[test]
    fn take_superseded_media_tools_only_aborts_media_and_preserves_unrelated_tools() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut in_flight: HashMap<String, InFlightTool> = HashMap::new();
            let mk = |canonical: &str, args: Value, wire: &str| InFlightTool {
                canonical_tool: canonical.to_string(),
                canonical_args: args,
                wire_name: wire.to_string(),
                handle: tokio::spawn(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }),
            };
            in_flight.insert("c-music".into(), mk("music.play", json!({"query": "jazz"}), "music"));
            in_flight.insert("c-yt".into(), mk("youtube.play", json!({"query": "lofi"}), "youtube"));
            in_flight.insert("c-resume".into(), mk("music.control", json!({"action": "resume"}), "music"));
            in_flight.insert("c-yt-next".into(), mk("youtube.control", json!({"action": "next"}), "youtube"));
            in_flight.insert("c-sound".into(), mk("sounds.play", json!({"subject": "duck"}), "sounds"));
            in_flight.insert("c-ambient".into(), mk("sounds.ambient", json!({"preset": "rain"}), "sounds"));
            in_flight.insert("c-pause".into(), mk("music.control", json!({"action": "pause"}), "music"));
            in_flight.insert("c-timer".into(), mk("timer.set", json!({"duration_secs": 60}), "timer"));
            in_flight.insert("c-home".into(), mk("home.set", json!({"entity_id": "light.kitchen"}), "home_control"));

            let superseded = take_superseded_media_tools(&mut in_flight);
            let mut superseded_ids: Vec<&str> = superseded.iter().map(|(id, _)| id.as_str()).collect();
            superseded_ids.sort_unstable();
            assert_eq!(
                superseded_ids,
                vec!["c-ambient", "c-music", "c-resume", "c-sound", "c-yt", "c-yt-next"]
            );
            assert!(in_flight.contains_key("c-pause"), "pause control is not playback-starting");
            assert!(in_flight.contains_key("c-timer"), "unrelated timer must remain in flight");
            assert!(in_flight.contains_key("c-home"), "unrelated home_control must remain in flight");

            for (_, tool) in superseded {
                tool.handle.abort();
            }
            for (_, tool) in in_flight.drain() {
                tool.handle.abort();
            }
        });
    }

    #[cfg(feature = "qa")]
    #[test]
    fn compound_media_stop_and_timer_settles_both_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Stop the music and set a 1 minute timer.".into()));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-stop".into(),
            name: "media_stop".into(),
            arguments: json!({}),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-timer".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 60, "label": "tea" }),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2, "both media_stop and timer receipts must be sent");
        assert!(
            responses.iter().any(|(id, _, p)| id == "c-timer" && p["ok"] != json!(false)),
            "timer receipt must succeed alongside media_stop: {responses:?}"
        );
        assert!(
            !controller.runtime().ctx.timers.list().is_empty(),
            "timer set alongside media_stop must commit"
        );
        session.push_ok(VoiceEvent::TurnComplete);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn media_stop_first_in_batch_supersedes_later_queued_music_play() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Stop the music.".into()));
        // Stop arrives and settles FIRST before the sibling `music(play)` is dequeued in the same turn.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-stop-first".into(),
            name: "media_stop".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Now the queued sibling `music(play)` arrives in the same `provider_turn`.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-play-second".into(),
            name: "music".into(),
            arguments: json!({ "action": "play", "query": "jazz" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2);
        let play_resp = responses
            .iter()
            .find(|(id, _, _)| id == "c-play-second")
            .expect("queued music.play must receive a settled receipt");
        assert_eq!(play_resp.2["ok"], json!(false));
        assert_eq!(play_resp.2["superseded"], json!(true));
        assert_eq!(play_resp.2["reason"], json!("media.stop"));
        assert!(!controller.runtime().ctx.music.now_playing().playing);
        session.push_ok(VoiceEvent::TurnComplete);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn not_addressed_first_in_batch_waits_for_sibling_and_settles_both_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.register_batch(&["c-na", "c-timer"]);
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Set a 1 minute timer.".into()));
        // `conversation_end(not_addressed)` arrives FIRST in the multi-call batch before `c-timer`.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-na".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !session.is_closed(),
            "quiet dismissal first in a multi-call batch must NOT close the socket before sibling arrives"
        );
        // Now sibling `timer` arrives and commits.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-timer".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 60, "label": "batch" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2, "both sibling timer and deferred not_addressed must settle");
        assert!(responses.iter().any(|(id, _, p)| id == "c-timer" && p["ok"] != json!(false)));
        assert!(responses.iter().any(|(id, _, p)| {
            id == "c-na"
                && p["status"] == json!("deferred_until_reply_spoken")
                && p["conversation_ended"] == json!(false)
        }));
        assert!(!controller.runtime().ctx.timers.list().is_empty());
        session.push_ok(VoiceEvent::TurnComplete);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn not_addressed_sandwich_batch_flushes_all_three_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.register_batch(&["c-na-1", "c-timer", "c-na-2"]);
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Set a 1 minute timer.".into()));
        // `[not_addressed A, timer, not_addressed B]` where `timer` commits before `B` is dequeued:
        // `A` stays deferred until `B` arrives; `B` must recheck and flush `A` too so the batch
        // cannot strand all three receipts.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-na-1".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-timer".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 60, "label": "sandwich" }),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        // Wait for `c-timer` to finish and settle while `c-na-2` has not yet been dequeued.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session.tool_response_count.load(Ordering::Acquire),
            1,
            "c-na-1 must wait while c-na-2 is still an unreceived batch sibling"
        );
        // Now dequeue final `not_addressed` sibling `c-na-2`.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-na-2".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(
            responses.len(),
            3,
            "all three receipts (`c-na-1`, `c-timer`, `c-na-2`) must flush"
        );
        assert!(responses.iter().any(|(id, _, p)| id == "c-timer" && p["ok"] != json!(false)));
        for na_id in ["c-na-1", "c-na-2"] {
            assert!(
                responses.iter().any(|(id, _, p)| {
                    id == na_id
                        && p["status"] == json!("deferred_until_reply_spoken")
                        && p["conversation_ended"] == json!(false)
                }),
                "deferred not_addressed receipt missing for {na_id}"
            );
        }
        assert!(!session.is_closed(), "committed timer must keep session open to speak confirmation");
        session.push_ok(VoiceEvent::TurnComplete);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn duplicate_silent_ack_media_stop_preserves_close_deadline_without_thinking_stall() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Stop the music.".into()));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-stop-1".into(),
            name: "media_stop".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let started = Instant::now();
        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // Provider emits a second duplicate `media_stop` with a NEW call_id ~120 ms later
        // (caught by `tool_loop_guard` as `already_applied`), and sends no `TurnComplete`.
        std::thread::sleep(Duration::from_millis(120));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-stop-2".into(),
            name: "media_stop".into(),
            arguments: json!({}),
        });

        let close_deadline = Instant::now() + Duration::from_millis(1_800);
        let mut saw_done = false;
        while Instant::now() < close_deadline {
            match core_rx.try_recv() {
                Ok(CoreEvent::QuackVoiceDone { ok: true, .. }) => {
                    saw_done = true;
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(
            saw_done,
            "duplicate media_stop caught by tool_loop_guard must NOT cancel SilentAckCloseTimeout or stall Thinking (elapsed={:?})",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_millis(1_500),
            "expected silent-ack close within <1.5s, got {:?}",
            started.elapsed()
        );
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2);
        assert!(
            responses
                .iter()
                .any(|(id, _, p)| id == "call-stop-2" && p["status"] == json!("already_applied"))
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn not_addressed_first_in_batch_flushes_when_final_sibling_has_invalid_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.register_batch(&["c-na", "c-bad"]);
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("background chatter".into()));
        // Quiet dismissal arrives first, followed by a malformed final sibling (`arguments` array).
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-na".into(),
            name: "conversation_end".into(),
            arguments: json!({ "reason": "not_addressed" }),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c-bad".into(),
            name: "sounds".into(),
            arguments: json!(["not-an-object"]),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !session.is_closed() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.is_closed(), "quiet dismissal must close after malformed final sibling settles");
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2, "both invalid sibling and deferred not_addressed must flush");
        assert!(
            responses
                .iter()
                .any(|(id, _, p)| id == "c-bad" && p["error"] == json!("invalid_arguments"))
        );
        assert!(
            responses
                .iter()
                .any(|(id, _, p)| id == "c-na" && p["conversation_ended"] == json!(true))
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn queued_stale_tool_call_across_local_barge_in_is_fenced_and_server_interrupted_does_not_double_rotate() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_dir = dir.path().join("runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();
        let consent_path = rt_dir.join("voice-learning-consent");
        std::fs::write(&consent_path, b"enabled").unwrap();
        std::fs::set_permissions(&consent_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(rt_dir);
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        assert!(
            controller.runtime().ctx.voice_memory.enabled(),
            "test must enable personal voice memory so stale-memory-pre-ack exercises the real guard"
        );

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::OutputTranscript("Counting one two three...".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 24_000 * 2]));
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_speaking = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceSpeaking)) {
                saw_speaking = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_speaking);

        // Local barge-in rotates generation ahead of the server Interrupted ack.
        handle.local_barge_in(&controller);
        std::thread::sleep(Duration::from_millis(40));
        let replacement_turn = controller.runtime().ctx.sessions.current_turn_id();

        // Stale wire ToolCall from the interrupted reply arrives BEFORE server Interrupted.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale-timer-1".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 90, "label": "stale" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].0, "stale-timer-1");
        assert_eq!(responses[0].2["ok"], json!(false));
        assert_eq!(responses[0].2["superseded"], json!(true));
        assert_eq!(responses[0].2["reason"], json!("barge_in"));
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "fenced stale ToolCall must NOT execute side effects"
        );

        // Stale wire memory ToolCall before server Interrupted must also be fenced BEFORE clearing
        // resume_token or sealing mic input.
        controller.runtime().ctx.sessions.set_resume_token("res-before-fenced-memory");
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale-memory-pre-ack".into(),
            name: "memory".into(),
            arguments: json!({ "action": "list" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 2);
        let responses = session.tool_responses.lock().unwrap().clone();
        assert!(responses.iter().any(|(id, _, p)| {
            id == "stale-memory-pre-ack"
                && p["ok"] == json!(false)
                && p["superseded"] == json!(true)
                && p["reason"] == json!("barge_in")
        }));
        assert_eq!(
            controller.runtime().ctx.sessions.resume_token().as_deref(),
            Some("res-before-fenced-memory"),
            "fenced stale memory call must not clear resume token or poison capture"
        );

        // Trailing server Interrupted for the same interrupted turn must absorb cleanly without
        // double-rotating replacement_turn, AND still fence stale ToolCalls arriving BEFORE
        // replacement InputTranscript.
        session.push_ok(VoiceEvent::Interrupted);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            controller.runtime().ctx.sessions.current_turn_id(),
            replacement_turn,
            "trailing server Interrupted after fenced stale ToolCall must not double-rotate"
        );

        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale-timer-post-ack".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 45, "label": "post-ack-stale" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 3);
        let responses = session.tool_responses.lock().unwrap().clone();
        assert!(responses.iter().any(|(id, _, p)| {
            id == "stale-timer-post-ack"
                && p["ok"] == json!(false)
                && p["superseded"] == json!(true)
                && p["reason"] == json!("barge_in")
        }));
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "queued stale ToolCall arriving after server Interrupted ack before replacement speech must stay fenced"
        );

        // A repeated server Interrupted or empty trailing TurnComplete before user input must NOT
        // clear `barge_in_fence_until_input`.
        session.push_ok(VoiceEvent::Interrupted);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale-timer-second-interrupted".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 30, "label": "second-int-stale" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 4 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 4);
        let responses = session.tool_responses.lock().unwrap().clone();
        assert!(responses.iter().any(|(id, _, p)| {
            id == "stale-timer-second-interrupted"
                && p["ok"] == json!(false)
                && p["superseded"] == json!(true)
                && p["reason"] == json!("barge_in")
        }));
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "repeated server Interrupted before replacement speech must preserve barge-in fence"
        );

        // First TurnComplete drains `pending_interrupted_turn_complete`; second reaches the normal
        // TurnComplete turn-rotation path without user input and must preserve the fence too.
        session.push_ok(VoiceEvent::TurnComplete);
        session.push_ok(VoiceEvent::TurnComplete);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale-timer-after-empty-tc".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 25, "label": "empty-tc-stale" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 5 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 5);
        let responses = session.tool_responses.lock().unwrap().clone();
        assert!(responses.iter().any(|(id, _, p)| {
            id == "stale-timer-after-empty-tc"
                && p["ok"] == json!(false)
                && p["superseded"] == json!(true)
                && p["reason"] == json!("barge_in")
        }));
        assert!(
            controller.runtime().ctx.timers.list().is_empty(),
            "empty trailing TurnComplete before replacement speech must preserve barge-in fence"
        );

        // Once replacement InputTranscript arrives, a real timer ToolCall executes cleanly.
        session.push_ok(VoiceEvent::InputTranscript("Set a two minute timer".into()));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "real-timer-after-speech".into(),
            name: "timer".into(),
            arguments: json!({ "action": "set", "duration_secs": 120, "label": "real" }),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 6 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 6);
        let timers = controller.runtime().ctx.timers.list();
        assert_eq!(
            timers.len(),
            1,
            "real replacement ToolCall after InputTranscript must execute cleanly"
        );
        assert_eq!(timers[0].label, "real");
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn trailing_input_transcript_after_media_stop_preserves_fence_and_close_deadline_until_next_utterance() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        // Provider fires `media_stop` mid-utterance before the final ASR chunk ("music.").
        session.push_ok(VoiceEvent::InputTranscript("Stop the ".into()));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stop-trailing-1".into(),
            name: "media_stop".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Trailing delta + first finalization of the SAME utterance must keep fence + close deadline!
        session.push_ok(VoiceEvent::InputTranscript("music.".into()));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Stop the music.".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "late-yt-after-stop".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "ducks" }),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_done = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                saw_done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_done,
            "trailing same-utterance ASR + InputTranscriptComplete after media_stop must keep silent-ack close deadline"
        );
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[1].0, "late-yt-after-stop");
        assert_eq!(responses[1].2["superseded"], json!(true));
        assert_eq!(responses[1].2["reason"], json!("media.stop"));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn tool_call_cancelled_and_user_pcm_admitted_keep_turn_idle_honest() {
        struct BlockingYtCatalogProvider {
            entered: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl quack_agent::youtube::YouTubeCatalogProvider for BlockingYtCatalogProvider {
            async fn search(
                &self,
                _query: &str,
                _limit: usize,
            ) -> Result<Vec<quack_agent::youtube::YouTubeVideo>, String> {
                self.entered.notify_one();
                std::future::pending::<()>().await;
                unreachable!()
            }

            async fn get_video(
                &self,
                _video_id: &str,
            ) -> Result<Option<quack_agent::youtube::YouTubeVideo>, String> {
                Ok(None)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let entered = Arc::new(tokio::sync::Notify::new());
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(
            quack_agent::youtube::YouTubeService::with_backend(
                Arc::new(BlockingYtCatalogProvider {
                    entered: Arc::clone(&entered),
                }),
                quack_agent::youtube::YouTubeViewerBackend::MpvYtDlp,
                None,
            )
            .unwrap(),
        ));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        // Part A: Admitted non-zero user PCM prevents turn_idle from draining VoiceInbox until TurnComplete.
        handle.push_pcm(&[600i16; 320]);
        let job1 = quack_agent::jobs::JobRecord {
            job_id: "job-pcm-fence".into(),
            kind: "sounds.create".into(),
            label: "Owl".into(),
            status: quack_agent::jobs::JobStatus::Ready,
            stage: "ready".into(),
            progress: 1.0,
            result_ref: Some("sounds/owl".into()),
            error: None,
            turn_id: 1,
            created_at_ms: 1,
            updated_at_ms: 2,
        };
        controller
            .runtime()
            .ctx
            .voice_inbox
            .push_job_event(quack_agent::jobs::JobEvent::Ready(job1));
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            session.sent_texts.lock().unwrap().is_empty(),
            "user_pcm_admitted must keep turn_idle=false so VoiceInbox waits for TurnComplete"
        );
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_texts.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.sent_texts.lock().unwrap().len(), 1);

        // Part B: ToolCallCancelled on the only in-flight tool resets provider_responded_in_turn +
        // thinking_notified so VoiceInbox drains instead of staying wedged in Thinking.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "yt-slow-cancel".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "search", "query": "ducks" }),
        });
        controller.tokio_rt.block_on(entered.notified());
        let job2 = quack_agent::jobs::JobRecord {
            job_id: "job-after-cancel".into(),
            kind: "sounds.create".into(),
            label: "Frog".into(),
            status: quack_agent::jobs::JobStatus::Ready,
            stage: "ready".into(),
            progress: 1.0,
            result_ref: Some("sounds/frog".into()),
            error: None,
            turn_id: 1,
            created_at_ms: 3,
            updated_at_ms: 4,
        };
        controller
            .runtime()
            .ctx
            .voice_inbox
            .push_job_event(quack_agent::jobs::JobEvent::Ready(job2));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(session.sent_texts.lock().unwrap().len(), 1);

        session.push_ok(VoiceEvent::ToolCallCancelled(vec!["yt-slow-cancel".into()]));
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_texts.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            session.sent_texts.lock().unwrap().len(),
            2,
            "ToolCallCancelled leaving turn empty must reset turn_idle so VoiceInbox drains cleanly"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn sounds_create_job_failure_uses_silent_context_and_inbox_waits_for_stray_fence() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let turn_id = controller.runtime().ctx.sessions.current_turn_id();

        // Wait until initial silent context has flushed so the loop is actively subscribed to jobs.
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_silent_contexts.lock().unwrap().is_empty()
            && Instant::now() < ready_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Complete a tool turn so `post_tool_stray_fence` arms and starts its 2.5 s window.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-clock".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        let tool_deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) == 0
            && Instant::now() < tool_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            session.tool_responses.lock().unwrap()[0].2["ok"] != false,
            "clock_now tool call must succeed so post_tool_stray_fence arms"
        );
        session.push_ok(VoiceEvent::OutputTranscript("It is 8 AM.".into()));
        session.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(80));

        // Emit BOTH a failed `sounds.create` job (must use silent context, NEVER send_text) and
        // a `canvas.generate` ready job (must wait until `post_tool_stray_fence` clears).
        let _c1 = controller.runtime().ctx.jobs.register(
            "job-sound-fail",
            "sounds.create",
            "Rainstorm",
            "generating",
            0.5,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-sound-fail", "mp3 decode error");
        let _c2 = controller.runtime().ctx.jobs.register(
            "job-canvas-ok",
            "canvas.generate",
            "Quiz",
            "building",
            0.5,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-canvas-ok", "Quiz");

        // During the 2.5 s post-tool stray fence, NEITHER `send_text` nor the silent failure note
        // should fire prematurely right on top of `PlaybackComplete`.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            session.sent_texts.lock().unwrap().is_empty(),
            "InboxWake must wait for post_tool_stray_fence instead of colliding at t+0ms: {:?}",
            session.sent_texts.lock().unwrap()
        );
        assert!(
            !session
                .sent_silent_contexts
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("sounds_create_failed")),
            "silent failure context must wait for post_tool_stray_fence to clear"
        );

        // Once the 2.5 s fence expires, `sounds.create` failure arrives via `send_silent_context`
        // (never `send_text`) while `canvas.generate` arrives cleanly via `send_text`.
        let flush_deadline = Instant::now() + Duration::from_secs(5);
        while (session.sent_texts.lock().unwrap().is_empty()
            || !session
                .sent_silent_contexts
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("sounds_create_failed (audio decode failed)")))
            && Instant::now() < flush_deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }

        let texts = session.sent_texts.lock().unwrap().clone();
        assert_eq!(texts.len(), 1, "expected only canvas.generate via send_text: {texts:?}");
        assert!(texts[0].contains("Quiz"), "expected canvas.generate payload: {texts:?}");
        assert!(
            !texts[0].contains("Rainstorm"),
            "sounds.create failure must NOT use send_text (causes unsolicited turn / self-barge-in): {texts:?}"
        );
        let silents = session.sent_silent_contexts.lock().unwrap().clone();
        assert!(
            silents
                .iter()
                .any(|c| c.contains("sounds_create_failed (audio decode failed)")),
            "sounds.create failure must be delivered via send_silent_context with allowlisted reason: {silents:?}"
        );
        assert!(
            !silents
                .iter()
                .any(|c| c.contains("mp3 decode error") || c.contains("Rainstorm")),
            "raw provider error text and free-form job label must never be forwarded verbatim: {silents:?}"
        );
        handle.cancel(&controller);
    }

    #[test]
    fn format_silent_sound_create_failure_omits_free_form_label_and_raw_error_pii() {
        for (code, expected) in [
            ("visual_credits_depleted", "image generation credits depleted"),
            ("rate_limited", "rate limited"),
            ("audio_not_found", "no matching audio found"),
            ("checksum_mismatch", "checksum mismatch"),
        ] {
            assert_eq!(classify_silent_sound_create_failure_reason(Some(code)), expected);
        }
        let job = quack_agent::jobs::JobRecord {
            job_id: "job-pii".into(),
            kind: "sounds.create".into(),
            label: "Creating \"Dog at 123 Main Street\" qa@example.invalid https://secret.example/x?tok=1".into(),
            status: quack_agent::jobs::JobStatus::Failed,
            stage: "failed".into(),
            progress: 1.0,
            turn_id: 7,
            created_at_ms: 0,
            updated_at_ms: 0,
            result_ref: None,
            error: Some("HTTP 502: contact qa@example.invalid token=abc123 at 192.0.2.9".into()),
        };
        let note = format_silent_sound_create_failure(&job);
        assert!(note.starts_with("sounds_create_failed (network error);"));
        for forbidden in [
            "123 Main Street",
            "Dog",
            "qa@example.invalid",
            "secret.example",
            "tok=1",
            "abc123",
            "192.0.2.9",
            "502",
        ] {
            assert!(
                !note.contains(forbidden),
                "formatted silent note leaked free-form label or raw error token `{forbidden}`: {note}"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn queued_silent_sound_failure_drops_across_barge_in_and_respects_sleep_mid_batch() {
        use std::sync::atomic::AtomicBool;

        // Part 1: queued failure note from turn A must NOT cross barge-in into turn B.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let turn_a = controller.runtime().ctx.sessions.current_turn_id();

        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while session.sent_silent_contexts.lock().unwrap().is_empty()
            && Instant::now() < ready_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Arm `post_tool_stray_fence` in turn A via a quick tool turn.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-clock-barge".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        let tool_deadline = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) == 0
            && Instant::now() < tool_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        session.push_ok(VoiceEvent::OutputTranscript("It is 9 AM.".into()));
        session.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(80));

        // Also emit a pre-voice (`turn_id == 0`) sounds.create failure right before turn A fails:
        // zero-origin failures must be consumed silently and NEVER attributed to turn A.
        let _c0 = controller.runtime().ctx.jobs.register(
            "job-pre-voice-fail",
            "sounds.create",
            "PreVoiceSound",
            "generating",
            0.5,
            0,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-pre-voice-fail", "not found");

        // Queue a turn-A `sounds.create` failure while the stray fence holds it back.
        let _c1 = controller.runtime().ctx.jobs.register(
            "job-barge-fail",
            "sounds.create",
            "Waterfall",
            "generating",
            0.5,
            turn_a,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-barge-fail", "timeout");
        std::thread::sleep(Duration::from_millis(80));

        // Barge-in advances from turn A to turn B and lifts the fence: turn A's queued note must
        // be discarded instead of delivered inside turn B.
        session.push_ok(VoiceEvent::Interrupted);
        let barge_deadline = Instant::now() + Duration::from_secs(2);
        while controller.runtime().ctx.sessions.current_turn_id() == turn_a
            && Instant::now() < barge_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(
            controller.runtime().ctx.sessions.current_turn_id(),
            turn_a,
            "barge-in must advance turn_id"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !session
                .sent_silent_contexts
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("sounds_create_failed")),
            "turn-A and pre-voice (turn_id=0) queued sound failure notes must never leak across barge-in into turn B: {:?}",
            session.sent_silent_contexts.lock().unwrap()
        );
        handle.cancel(&controller);

        // Part 2: switching to Sleep while awaiting the first silent note stops later notes in
        // the same batch from being sent.
        struct SleepMidBatchSession {
            inner: ScriptedResultVoiceSession,
            runtime: Arc<quack_agent::tools::QuackRuntime>,
            flipped_sleep: AtomicBool,
        }

        #[async_trait::async_trait]
        impl VoiceSession for SleepMidBatchSession {
            fn backend_name(&self) -> &'static str {
                "sleep-mid-batch"
            }
            async fn send_pcm16_16k(&self, pcm: &[u8]) -> Result<(), String> {
                self.inner.send_pcm16_16k(pcm).await
            }
            async fn commit_audio(&self) -> Result<(), String> {
                self.inner.commit_audio().await
            }
            async fn send_text(&self, text: &str) -> Result<(), String> {
                self.inner.send_text(text).await
            }
            async fn send_silent_context(&self, text: &str) -> Result<(), String> {
                self.inner.send_silent_context(text).await?;
                if text.contains("sounds_create_failed")
                    && !self.flipped_sleep.swap(true, Ordering::AcqRel)
                {
                    let _ = self.runtime.ctx.settings.patch(
                        quack_agent::state::SettingsPatch {
                            focus_mode: Some(quack_agent::state::FocusMode::Sleep),
                            ..Default::default()
                        },
                    );
                }
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), String> {
                self.inner.interrupt().await
            }
            async fn send_tool_response(
                &self,
                call_id: &str,
                name: &str,
                output: Value,
            ) -> Result<(), String> {
                self.inner.send_tool_response(call_id, name, output).await
            }
            async fn send_tool_response_batch(
                &self,
                responses: Vec<(String, String, Value)>,
            ) -> Result<(), String> {
                self.inner.send_tool_response_batch(responses).await
            }
            async fn next_event(
                &self,
                timeout: Duration,
            ) -> Result<Option<VoiceEvent>, String> {
                self.inner.next_event(timeout).await
            }
            async fn close(&self) -> Result<(), String> {
                self.inner.close().await
            }
        }

        let dir2 = tempfile::tempdir().unwrap();
        let mut cfg2 = crate::config::Config::default();
        cfg2.paths.state_dir = dir2.path().display().to_string();
        let rt_cfg2 = quack_agent::tools::QuackRuntimeConfig::new(dir2.path().join("runtime"));
        let controller2 =
            QuackApplianceController::from_config_with_override(&cfg2, Some(rt_cfg2)).unwrap();
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let sleep_session = Arc::new(SleepMidBatchSession {
            inner: ScriptedResultVoiceSession::new(),
            runtime: Arc::clone(controller2.runtime()),
            flipped_sleep: AtomicBool::new(false),
        });
        sleep_session.inner.push_ok(VoiceEvent::SessionReady);
        controller2.inject_qa_voice(sleep_session.clone());

        let handle2 = controller2
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();
        let turn2 = controller2.runtime().ctx.sessions.current_turn_id();

        let ready2 = Instant::now() + Duration::from_secs(2);
        while sleep_session.inner.sent_silent_contexts.lock().unwrap().is_empty()
            && Instant::now() < ready2
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Arm stray fence so BOTH failure notes accumulate into one pending batch.
        sleep_session.inner.push_ok(VoiceEvent::ToolCall {
            call_id: "call-clock-sleep".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        let tool2 = Instant::now() + Duration::from_secs(2);
        while sleep_session.inner.tool_response_count.load(Ordering::Acquire) == 0
            && Instant::now() < tool2
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        sleep_session
            .inner
            .push_ok(VoiceEvent::OutputTranscript("It is 10 AM.".into()));
        sleep_session.inner.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(80));

        let _j1 = controller2.runtime().ctx.jobs.register(
            "job-sleep-1",
            "sounds.create",
            "Cricket",
            "generating",
            0.5,
            turn2,
        );
        let _j2 = controller2.runtime().ctx.jobs.register(
            "job-sleep-2",
            "sounds.create",
            "Frog",
            "generating",
            0.5,
            turn2,
        );
        controller2
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-sleep-1", "timeout");
        controller2
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-sleep-2", "timeout");

        // Wait until fence clears and the first note flips Sleep mode mid-batch.
        let flush2 = Instant::now() + Duration::from_secs(5);
        while !sleep_session.flipped_sleep.load(Ordering::Acquire) && Instant::now() < flush2 {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            sleep_session.flipped_sleep.load(Ordering::Acquire),
            "first note in batch should have been delivered and flipped Sleep mode"
        );
        std::thread::sleep(Duration::from_millis(200));
        let sent_fail_notes: Vec<String> = sleep_session
            .inner
            .sent_silent_contexts
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("sounds_create_failed"))
            .cloned()
            .collect();
        assert_eq!(
            sent_fail_notes.len(),
            1,
            "switching to Sleep mid-batch must block remaining silent job notes: {sent_fail_notes:?}"
        );
        handle2.cancel(&controller2);

        // Part 3: pre-voice (`turn_id == 0`) sounds.create failure must be consumed silently on
        // turn 1 without queueing a silent note OR forwarding to voice_inbox.
        let dir3 = tempfile::tempdir().unwrap();
        let mut cfg3 = crate::config::Config::default();
        cfg3.paths.state_dir = dir3.path().display().to_string();
        let rt_cfg3 = quack_agent::tools::QuackRuntimeConfig::new(dir3.path().join("runtime"));
        let controller3 =
            QuackApplianceController::from_config_with_override(&cfg3, Some(rt_cfg3)).unwrap();
        let (core_tx3, _core_rx3) = std::sync::mpsc::channel();
        let (ui_tx3, _ui_rx3) = std::sync::mpsc::channel();
        let session3 = Arc::new(ScriptedResultVoiceSession::new());
        session3.push_ok(VoiceEvent::SessionReady);
        controller3.inject_qa_voice(session3.clone());
        let handle3 = controller3
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx3, ui_tx3, None)
            .unwrap();
        let ready3 = Instant::now() + Duration::from_secs(2);
        while session3.sent_silent_contexts.lock().unwrap().is_empty() && Instant::now() < ready3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _j0 = controller3.runtime().ctx.jobs.register(
            "job-zero-origin",
            "sounds.create",
            "TouchCreatedSound",
            "generating",
            0.5,
            0,
        );
        controller3
            .runtime()
            .ctx
            .jobs
            .mark_failed("job-zero-origin", "timeout");
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            !session3
                .sent_silent_contexts
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("sounds_create_failed")),
            "pre-voice turn_id=0 sounds.create failure must not be attributed to active voice turn"
        );
        assert!(
            session3.sent_texts.lock().unwrap().is_empty(),
            "pre-voice turn_id=0 sounds.create failure must not spill into voice_inbox"
        );
        handle3.cancel(&controller3);
    }

    #[test]
    fn screen_eyes_sends_non_personal_pack_frame_and_blocks_photo_frame_and_outside_paths() {
        struct RecordingEyeSession {
            frames: Mutex<Vec<(usize, String)>>,
        }

        #[async_trait::async_trait]
        impl VoiceSession for RecordingEyeSession {
            fn backend_name(&self) -> &'static str {
                "recording-eye"
            }
            async fn send_pcm16_16k(&self, _pcm: &[u8]) -> Result<(), String> {
                Ok(())
            }
            async fn commit_audio(&self) -> Result<(), String> {
                Ok(())
            }
            async fn send_text(&self, _text: &str) -> Result<(), String> {
                Ok(())
            }
            async fn send_non_personal_screen_frame(
                &self,
                jpeg_bytes: &[u8],
                caption: &str,
            ) -> Result<(), String> {
                assert!(jpeg_bytes.len() <= 65_536 && jpeg_bytes.starts_with(&[0xFF, 0xD8]));
                self.frames
                    .lock()
                    .unwrap()
                    .push((jpeg_bytes.len(), caption.to_string()));
                Ok(())
            }
            async fn send_tool_response(&self, _: &str, _: &str, _: Value) -> Result<(), String> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), String> {
                Ok(())
            }
            async fn next_event(&self, _: Duration) -> Result<Option<VoiceEvent>, String> {
                Ok(None)
            }
            async fn close(&self) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        let duck_dir = packs_dir.join("duck");
        let personal_dir = dir.path().join("photos-cache");
        std::fs::create_dir_all(&duck_dir).unwrap();
        std::fs::create_dir_all(&personal_dir).unwrap();

        let pack_img = duck_dir.join("photo_1.jpg");
        image::RgbImage::from_pixel(640, 400, image::Rgb([30, 120, 210]))
            .save(&pack_img)
            .unwrap();
        let pack_wav = duck_dir.join("t1.wav");
        std::fs::write(&pack_wav, b"RIFF0000WAVE").unwrap();
        let personal_img = personal_dir.join("family.jpg");
        image::RgbImage::from_pixel(640, 400, image::Rgb([200, 100, 50]))
            .save(&personal_img)
            .unwrap();

        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().join("state"));
        rt_cfg.packs_dir = Some(packs_dir.clone());
        let rt = QuackRuntime::new(rt_cfg).unwrap();
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session = RecordingEyeSession {
            frames: Mutex::new(Vec::new()),
        };

        // 1. Positive control: non-personal Sound Pack artwork inside packs_dir is sent & deduped.
        let duck_pack = quack_agent::state::SoundPackEntry {
            id: "duck".into(),
            subject: "duck".into(),
            title: "Duck".into(),
            category: Some("animals".into()),
            visual_path: pack_img.display().to_string(),
            images: vec![quack_agent::state::SoundImage {
                variant_label: Some("Mallard Duck".into()),
                provenance: Some("wikimedia".into()),
                ..quack_agent::state::SoundImage::new("duck-1", pack_img.display().to_string())
            }],
            takes: vec![quack_agent::state::SoundTake::new(
                "duck-t1",
                pack_wav.display().to_string(),
            )],
            ..Default::default()
        };
        rt.ctx.sounds.register_pack(duck_pack.clone());
        let _ = rt.ctx.sounds.play_pack_entry(1, duck_pack);
        let mut last_key = None;
        tokio_rt.block_on(async {
            maybe_push_non_personal_screen_eye(&rt, &packs_dir, &session, &mut last_key).await;
            // Calling twice with same image must dedup (still 1 frame).
            maybe_push_non_personal_screen_eye(&rt, &packs_dir, &session, &mut last_key).await;
        });
        assert_eq!(session.frames.lock().unwrap().len(), 1);
        assert!(session.frames.lock().unwrap()[0].1.contains("Mallard Duck"));

        // 2. Negative control A: when Photo Frame (`active_app == "photos"`) is active, 0 frames sent.
        rt.ctx.settings.sync_observed_active_app("photos");
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            1,
            "Photo Frame must emit 0 screen-eye frames"
        );

        // 3. Negative control B: path outside packs_dir (personal photo cache) emits 0 frames.
        rt.ctx.settings.sync_observed_active_app("sounds");
        let escape_pack = quack_agent::state::SoundPackEntry {
            id: "escape-test".into(),
            subject: "escape".into(),
            title: "Escape".into(),
            visual_path: personal_img.display().to_string(),
            images: vec![quack_agent::state::SoundImage::new(
                "esc-1",
                personal_img.display().to_string(),
            )],
            takes: vec![quack_agent::state::SoundTake::new(
                "esc-t1",
                pack_wav.display().to_string(),
            )],
            ..Default::default()
        };
        rt.ctx.sounds.register_pack(escape_pack.clone());
        let _ = rt.ctx.sounds.play_pack_entry(2, escape_pack);
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            1,
            "personal photo outside packs_dir must emit 0 screen-eye frames"
        );

        // 4. Negative control C: photo INSIDE packs_dir with missing provenance (`None`) fails closed.
        let unattr_pack = quack_agent::state::SoundPackEntry {
            id: "unattributed".into(),
            subject: "unattributed".into(),
            title: "Unattributed".into(),
            visual_path: pack_img.display().to_string(),
            images: vec![quack_agent::state::SoundImage::new(
                "unattr-1",
                pack_img.display().to_string(),
            )],
            takes: vec![quack_agent::state::SoundTake::new(
                "unattr-t1",
                pack_wav.display().to_string(),
            )],
            ..Default::default()
        };
        rt.ctx.sounds.register_pack(unattr_pack.clone());
        let _ = rt.ctx.sounds.play_pack_entry(3, unattr_pack);
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            1,
            "unattributed photo inside packs_dir must fail closed with 0 screen-eye frames"
        );

        // 5. Scope B: Sounds Library grid (populated vs known-empty filter) + real active WPE Canvas
        // positive push + strict fail-closed negative controls (stale round, mirror overlay,
        // Camera Wall, Sleep Focus Mode).
        let _ = rt.ctx.sounds.close();
        rt.ctx.settings.sync_observed_active_app("sounds");
        rt.ctx
            .set_sounds_library_surface("category=animals, source=all, sort=latest", vec!["duck".into()]);
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "Sounds Library grid must emit a validated non-personal 2x2 thumbnail frame"
        );
        assert!(session.frames.lock().unwrap()[1].1.contains("Sounds Library grid"));

        // Known-empty filter MUST emit 0 frames (never substitute unfiltered packs).
        rt.ctx
            .set_sounds_library_surface("category=fantasy, source=custom, sort=latest", vec![]);
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "empty Sounds Library filter must not fall back to unfiltered packs"
        );

        // Mirror overlay MUST fail closed EVEN WHILE active_app still says "sounds"!
        rt.ctx
            .set_sounds_library_surface("category=animals, source=all, sort=latest", vec!["duck".into()]);
        rt.ctx.set_mirror_surface(true, Some("Living Room iPad"));
        assert!(!rt.ctx.screen_eye_surface_authorization().1);
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "active AirPlay Mirroring overlay must fail closed even when active_app is sounds"
        );
        // `set_mirror_source` updates label without clearing `mirror_active`.
        rt.ctx.set_mirror_source(Some("Office Mac"));
        assert!(!rt.ctx.screen_eye_surface_authorization().1);
        rt.ctx.set_mirror_surface(false, None);

        // Stale Sounds Library visible IDs after catalog revision change (e.g. unpinning the last
        // Pinned pack before the next UI tick) must fail closed with 0 frames.
        rt.ctx.set_sounds_library_surface("category=all, source=pinned, sort=recent", vec!["dog".into()]);
        rt.ctx.sounds.remove_pack("dog");
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "stale Sounds Library visible IDs after catalog revision change must fail closed"
        );

        // Camera Wall active_app and Sleep Focus Mode MUST fail closed with 0 frames.
        rt.ctx.settings.sync_observed_active_app("cameras");
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "Camera Wall must be fail-closed with 0 screen-eye frames"
        );
        rt.ctx.settings.sync_observed_active_app("sounds");
        let _ = rt.ctx.settings.patch(quack_agent::state::SettingsPatch {
            focus_mode: Some(quack_agent::state::FocusMode::Sleep),
            ..Default::default()
        });
        last_key = None;
        tokio_rt.block_on(maybe_push_non_personal_screen_eye(
            &rt,
            &packs_dir,
            &session,
            &mut last_key,
        ));
        assert_eq!(
            session.frames.lock().unwrap().len(),
            2,
            "Sleep Focus Mode must fail closed with 0 screen-eye frames"
        );
    }

    #[test]
    fn ui_sync_maps_cameras_photos_mirror_and_quack_aliases_bidirectionally() {
        assert_eq!(quack_app_to_slint_page("cameras"), Some("cameras"));
        // Photo Frame is an overlay over the current Slint page (never a page switch).
        assert_eq!(quack_app_to_slint_page("photos"), None);
        assert_eq!(quack_app_to_slint_page("mirror"), Some("mirror"));
        assert_eq!(quack_app_to_slint_page("chat"), Some("chat"));
        assert_eq!(slint_page_to_quack_app("quack-sounds"), "sounds");
        assert_eq!(slint_page_to_quack_app("quack-home"), "home");
        assert_eq!(slint_page_to_quack_app("ha"), "home");
        assert_eq!(slint_page_to_quack_app("mirror"), "mirror");
        assert_eq!(slint_page_to_quack_app("cameras"), "cameras");
        // Verify sticky-cameras reset predicate (`driver.rs` compares `Some(visible_page) != quack_app_to_slint_page(&last_active_app)`).
        assert_ne!(Some("home"), quack_app_to_slint_page("cameras"));
        assert_eq!(slint_page_to_quack_app("home"), "clock");
    }

    #[test]
    fn youtube_play_terminal_close_defers_until_player_visible_or_cap_expires() {
        let now = tokio::time::Instant::now();
        let cap = Some(now + YOUTUBE_PLAY_READY_HOLD_MAX);
        // Native YouTube launching (`Playing`, not yet visible): hold voice bar open!
        assert!(should_defer_youtube_play_terminal_close(
            cap,
            true,
            quack_agent::youtube::YouTubeStatus::Playing,
            false,
            now + Duration::from_millis(600),
        ));
        // Once `yt_player_ready` / first visible frame connects, release immediately.
        assert!(!should_defer_youtube_play_terminal_close(
            cap,
            true,
            quack_agent::youtube::YouTubeStatus::Playing,
            true,
            now + Duration::from_millis(600),
        ));
        // Bounded cap expiry always releases so a broken player never hangs the voice bar.
        assert!(!should_defer_youtube_play_terminal_close(
            cap,
            true,
            quack_agent::youtube::YouTubeStatus::Playing,
            false,
            now + YOUTUBE_PLAY_READY_HOLD_MAX,
        ));
        // Without a native player attached (e.g. fixture tests), do not defer.
        assert!(!should_defer_youtube_play_terminal_close(
            cap,
            false,
            quack_agent::youtube::YouTubeStatus::Playing,
            false,
            now + Duration::from_millis(600),
        ));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn youtube_terminal_close_waits_for_native_visibility_with_or_without_turn_complete() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let youtube = Arc::new(quack_agent::youtube::YouTubeService::with_fixture());
        runtime.youtube_service = Some(Arc::clone(&youtube));
        let controller =
            QuackApplianceController::from_config_with_override(&config, Some(runtime)).unwrap();
        let _native_lock = controller.tokio_rt.block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let native = controller.ensure_youtube_player(None);
        controller.set_qa_close_on_terminal_turn(true);

        for turn_complete in [false, true] {
            controller.runtime().ctx.sessions.set_resume_token("fixture-checkpoint");
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, ui_rx) = std::sync::mpsc::channel();
            let session = Arc::new(ScriptedResultVoiceSession::new().with_absorbs_subturn_complete());
            controller.inject_qa_voice(session.clone());
            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();

            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Play ducks on YouTube".into())));
            session.push_ok(VoiceEvent::ResumeUnavailable);
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "yt-readiness".into(),
                name: "youtube".into(),
                arguments: json!({ "action": "play", "query": "ducks" }),
            });
            let tool_deadline = Instant::now() + Duration::from_secs(2);
            while session.tool_response_count.load(Ordering::Acquire) == 0
                && Instant::now() < tool_deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
            let video = youtube.playback_state().video_id.unwrap();
            assert!(native.activate_for_test(&video, youtube.launch_revision(), youtube.stop_revision()));
            assert!(crate::youtube_player::is_active());
            assert!(!crate::youtube_player::is_visible());
            crate::ui::webview::qa_set_youtube_active(true);
            assert!(!youtube_video_ready_for_terminal_close());
            crate::ui::webview::qa_set_youtube_active(false);
            let mut completions = 0;
            if turn_complete {
                session.push_ok(VoiceEvent::TurnComplete);
                let finalized = Instant::now() + Duration::from_secs(1);
                loop {
                    let event = ui_rx
                        .recv_timeout(finalized.saturating_duration_since(Instant::now()))
                        .expect("TurnComplete must finalize the exchange before native video is visible");
                    if matches!(
                        event,
                        UiCommand::Dialogue {
                            update: DialogueUpdate::Complete { exchange_id: Some(_), .. },
                            ..
                        }
                    ) {
                        completions += 1;
                        break;
                    }
                }
            }

            let early = Instant::now() + Duration::from_millis(if turn_complete { 300 } else { 850 });
            while let Ok(event) = core_rx.recv_timeout(early.saturating_duration_since(Instant::now())) {
                assert!(!matches!(
                    event,
                    CoreEvent::QuackVoiceDone { .. } | CoreEvent::QuackVoiceResumeListening
                ), "terminal turn closed or resumed listening before native video was visible");
            }
            assert!(!session.is_closed());

            // A test helper never produces a frame. Publish the ready state while native is active.
            let _helper_commands = native.install_mock_child_for_test();
            native.inject_helper_state_for_test("playing");
            assert!(crate::youtube_player::is_visible());
            loop {
                if let CoreEvent::QuackVoiceDone { ok, .. } = core_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
                    assert!(ok);
                    break;
                }
            }
            assert!(!handle.wedged_resume_detected());
            assert!(controller.runtime().ctx.sessions.resume_token().is_none());
            assert_eq!(
                completions + ui_rx.try_iter().filter(|command| matches!(
                    command,
                    UiCommand::Dialogue {
                        update: DialogueUpdate::Complete { exchange_id: Some(_), .. },
                        ..
                    }
                )).count(),
                1
            );
            native.stop();
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn youtube_play_chime_ack_and_barge_in_turns_record_into_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.room = "Kitchen".into();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller.set_qa_close_on_terminal_turn(true);

        // 1. `youtube.play` silent-ack terminal close emits `DialogueUpdate::Complete` with `save_shared_history: true`.
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let yt_session = Arc::new(ScriptedResultVoiceSession::new());
        yt_session.push_ok(VoiceEvent::SessionReady);
        yt_session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Play ducks on YouTube".into(),
        )));
        yt_session.push_ok(VoiceEvent::ToolCall {
            call_id: "yt-hist-1".into(),
            name: "youtube".into(),
            arguments: json!({ "action": "play", "query": "ducks" }),
        });
        controller.inject_qa_voice(yt_session);
        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_done = false;
        while Instant::now() < deadline {
            if matches!(core_rx.try_recv(), Ok(CoreEvent::QuackVoiceDone { ok: true, .. })) {
                saw_done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_done, "youtube.play silent-ack turn must finish cleanly");
        let yt_recorded = ui_rx.try_iter().any(|cmd| {
            matches!(
                cmd,
                UiCommand::Dialogue {
                    update: DialogueUpdate::Complete {
                        ref heard,
                        ref answer,
                        save_shared_history: true,
                        ..
                    },
                    ..
                } if heard.contains("Play ducks on YouTube") && !answer.is_empty()
            )
        });
        assert!(
            yt_recorded,
            "youtube.play terminal-close turn must emit DialogueUpdate::Complete with save_shared_history=true"
        );

        // 2. Chime-ack turn with valid spoken request + barge-in finalized turn both record cleanly.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(ScriptedResultVoiceSession::new());
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Set brightness to 60".into(),
        )));
        session2.push_ok(VoiceEvent::ToolCall {
            call_id: "bright-hist-1".into(),
            name: "device_control".into(),
            arguments: json!({ "action": "brightness", "level": 60 }),
        });
        controller.set_qa_close_on_terminal_turn(false);
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_chime_ack = false;
        while Instant::now() < deadline {
            while let Ok(ev) = core_rx2.try_recv() {
                if matches!(ev, CoreEvent::QuackVoiceChimeAck) {
                    saw_chime_ack = true;
                }
            }
            if saw_chime_ack && session2.tool_response_count.load(Ordering::Acquire) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_chime_ack && session2.tool_response_count.load(Ordering::Acquire) >= 1,
            "device_control brightness must complete as a ChimeOnly ack before TurnComplete"
        );

        session2.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_chime_hist = false;
        while Instant::now() < deadline && !saw_chime_hist {
            for cmd in ui_rx2.try_iter() {
                if let UiCommand::Dialogue {
                    update:
                        DialogueUpdate::Complete {
                            heard,
                            answer,
                            save_shared_history: true,
                            ..
                        },
                    ..
                } = cmd
                    && heard.contains("Set brightness to 60")
                    && answer.contains("60%")
                {
                    saw_chime_hist = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_chime_hist,
            "chime-ack turn with valid user speech must record into History"
        );

        session2.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Tell me about whales".into(),
        )));
        session2.push_ok(VoiceEvent::OutputTranscript(
            "Blue whales are the largest animals on Earth.".into(),
        ));
        session2.push_ok(VoiceEvent::Interrupted);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_barge_hist = false;
        while Instant::now() < deadline && !saw_barge_hist {
            for cmd in ui_rx2.try_iter() {
                if let UiCommand::Dialogue {
                    update:
                        DialogueUpdate::Complete {
                            heard,
                            answer,
                            save_shared_history: true,
                            ..
                        },
                    ..
                } = cmd
                    && heard.contains("Tell me about whales")
                    && answer.contains("Blue whales")
                {
                    saw_barge_hist = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        handle2.cancel(&controller);
        assert!(
            saw_chime_hist,
            "chime-ack turn with valid user speech must record into History"
        );
        assert!(
            saw_barge_hist,
            "barge-in interrupted turn with user speech and reply must record into History"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wedged_resumed_session_flags_handle_for_auto_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime()
            .ctx
            .sessions
            .set_resume_token("wedged-handle-recover");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("follow up speech".into()));
        session.push_err("tungstenite next_event timed out");
        controller.inject_qa_voice(session);

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !handle.wedged_resume_detected() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.was_resumed());
        assert!(
            handle.wedged_resume_detected(),
            "wedged resumed session must flag handle for Core transparent recovery"
        );
        assert!(controller.runtime().ctx.sessions.resume_token().is_none());
    }

    #[test]
    fn shape_tool_response_for_voice_strips_sound_take_subtitle_and_unrequested_variant_label() {
        let raw = json!({
            "status": "playing",
            "reply_lang": "en",
            "presentation": {
                "presentation_id": 7,
                "pack_id": "tractor",
                "subject": "tractor",
                "title": "Tractor",
                "subtitle": "chugging tractor engine idling",
                "variant_label": "John Deere",
                "visual_path": "/var/lib/quack/packs/tractor/photos/photo_1.webp",
                "audio_path": "/var/lib/quack/packs/tractor/takes/take_1.ogg",
                "image_provenance": "wikimedia",
                "take_id": "tractor-take-1",
                "playing": true,
            }
        });
        let shaped = shape_tool_response_for_voice("sounds.play", raw.clone());
        let pres = shaped["presentation"].as_object().unwrap();
        assert_eq!(pres.get("title").and_then(Value::as_str), Some("Tractor"));
        assert_eq!(pres.get("subject").and_then(Value::as_str), Some("tractor"));
        assert_eq!(pres.get("playing").and_then(Value::as_bool), Some(true));
        for stripped in [
            "subtitle",
            "variant_label",
            "visual_path",
            "audio_path",
            "image_provenance",
            "take_id",
        ] {
            assert!(
                !pres.contains_key(stripped),
                "unexpected `{stripped}` left in voice toolResponse: {shaped}"
            );
        }

        // Explicitly matched breed/variant keeps `variant_label` while preserving localized
        // `presentation.title` for Grok receipts and setting a script-safe `lead_in`.
        let mut explicit = raw;
        explicit["variant_matched"] = json!(true);
        explicit["reply_lang"] = json!("he");
        explicit["presentation"]["titles"] = json!({"en": "Tractor", "he": "טרקטור"});
        let shaped_explicit = shape_tool_response_for_voice("sounds.play", explicit);
        let pres_explicit = shaped_explicit["presentation"].as_object().unwrap();
        assert_eq!(
            pres_explicit.get("variant_label").and_then(Value::as_str),
            Some("John Deere")
        );
        assert_eq!(
            pres_explicit.get("title").and_then(Value::as_str),
            Some("טרקטור")
        );
        assert_eq!(
            shaped_explicit.get("lead_in").and_then(Value::as_str),
            Some("הנה טרקטור.")
        );
        assert!(!pres_explicit.contains_key("subtitle"));

        // Non-Latin variant label on an English turn must never produce Hebrew inside an English lead-in.
        let mut en_he_variant = json!({
            "status": "playing",
            "reply_lang": "en",
            "variant_matched": true,
            "presentation": {
                "playing": true,
                "presentation_id": 8,
                "pack_id": "dog",
                "title": "Dog",
                "titles": {"en": "Dog", "he": "כלב"},
                "variant_label": "גולדן רטריבר",
            }
        });
        let shaped_en_he = shape_tool_response_for_voice("sounds.play", en_he_variant.take());
        assert_eq!(
            shaped_en_he.get("lead_in").and_then(Value::as_str),
            Some("Here's a dog.")
        );
        assert_eq!(
            shaped_en_he["presentation"].get("title").and_then(Value::as_str),
            Some("Dog")
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn query_tool_discards_buffered_pre_tool_filler_without_suppressing_post_tool_answer() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        });
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("מה השעה?".into())));
        // Pre-tool Hebrew lookup filler arrives before `clock_now`, buffered inside OpeningGuard.
        session.push_ok(VoiceEvent::OutputTranscript("רגע, בודק...".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 2_400]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "clock-1".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("he".into()))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // The transport owns initial history. The bridge must not duplicate it with an
        // unsolicited client turn before the user receives a response.
        assert!(
            session.sent_silent_contexts.lock().unwrap().is_empty(),
            "fresh session must not inject unsolicited clientContent turn"
        );

        // Now deliver the real post-tool spoken time answer; it must play unsuppressed!
        session.push_ok(VoiceEvent::OutputTranscript("השעה עשר וחצי.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![33u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(!traces.is_empty(), "expected completed TurnTrace");
        let trace = &traces[0];
        assert_eq!(
            trace.audio_chunks_pre_tool, 0,
            "buffered pre-tool query filler must be discarded: {trace:?}"
        );
        assert!(
            trace.suppressed_audio_chunks >= 1,
            "discarded pre-tool filler chunk must be counted in suppressed_audio_chunks: {trace:?}"
        );
        assert!(
            trace.audio_chunks_post_tool > 0,
            "post-tool clock answer must remain audible: {trace:?}"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn query_tool_preserves_untranscribed_or_substantive_opening_audio() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into()],
            follow_spoken_language: true,
        });
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "Say hi and tell me the time".into(),
        )));
        // Audio arrives ahead of transcript before `clock_now`: must NOT be blindly discarded.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![29u8; 2_400]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "clock-substantive".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // Substantive opening transcript arrives after PCM + tool call, releasing buffered opening.
        session.push_ok(VoiceEvent::OutputTranscript("Hi there! It is ten thirty.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![31u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(!traces.is_empty(), "expected TurnTrace");
        let trace = &traces[0];
        assert_eq!(
            trace.suppressed_audio_chunks, 0,
            "untranscribed substantive opening audio must NOT be discarded by query filler guard: {trace:?}"
        );
        assert!(
            trace.audio_chunks_post_tool > 0,
            "post-tool audio must remain audible: {trace:?}"
        );
        handle.cancel(&controller);

        // Substantive captions that happen to start with a filler phrase must never match exact discard.
        assert!(is_pre_tool_query_filler_exact("רגע, בודק..."));
        assert!(is_pre_tool_query_filler_exact("One second, let me check."));
        assert!(!is_pre_tool_query_filler_exact("One second ago, it was red."));
        assert!(!is_pre_tool_query_filler_prefix("One second ago, it was red."));

        // Split-caption probe: `"One second"` (no sentence boundary) -> `ToolCall(clock_now)` ->
        // `" ago, it was red."` must NOT discard buffered opening PCM before the rest of the
        // caption arrives.
        let (_dir2, controller2) = duck_sound_controller();
        controller2.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into()],
            follow_spoken_language: true,
        });
        let player2 = audio::Player::headless(48_000);
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(ScriptedResultVoiceSession::new());
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What color was it and what time is it?".into(),
        )));
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![41u8; 2_400]));
        session2.push_ok(VoiceEvent::OutputTranscript("One second".into()));
        session2.push_ok(VoiceEvent::ToolCall {
            call_id: "clock-split".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        controller2.inject_qa_voice(session2.clone());
        let handle2 = controller2
            .start_live_voice_turn(player2, core_tx2, ui_tx2, Some("en".into()))
            .unwrap();
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 && session2.tool_response_count.load(Ordering::Acquire) < 1
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session2.tool_response_count.load(Ordering::Acquire), 1);
        session2.push_ok(VoiceEvent::OutputTranscript(" ago, it was red. It is ten thirty.".into()));
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![43u8; 4_800]));
        session2.push_ok(VoiceEvent::TurnComplete);
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 && controller2.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces2 = controller2.runtime().ctx.traces.recent(4);
        assert!(!traces2.is_empty(), "expected TurnTrace for split caption");
        assert_eq!(
            traces2[0].suppressed_audio_chunks, 0,
            "partial 'One second' without boundary before ToolCall must NOT be discarded: {:?}",
            traces2[0]
        );
        handle2.cancel(&controller2);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn aec_erle_db_is_consumed_per_turn_and_never_leaks_to_quiet_followup() {
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: active playback records finite ERLE before an idle frame.
        player.qa_observe_echo(true, Some(17.5));
        player.qa_observe_echo(false, None);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("hello".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Hi!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![19u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Turn 2: quiet follow-up with NO new ERLE reading must record `None`, not stale 17.5 dB.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("thanks".into())));
        session.push_ok(VoiceEvent::OutputTranscript("You're welcome!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![23u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 2, "expected 2 TurnTrace records");
        // `recent()` returns newest-first: traces[0] is quiet follow-up, traces[1] is turn 1.
        assert_eq!(
            traces[1].aec_erle_db,
            Some(17.5),
            "turn 1 should retain its finite ERLE reading"
        );
        assert_eq!(
            traces[0].aec_erle_db, None,
            "quiet follow-up turn 2 must NOT inherit stale ERLE from turn 1"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn barge_in_vad_telemetry_is_consumed_per_turn_and_never_leaks_to_quiet_followup() {
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: grace-blocked frames followed by armed sub-threshold speech (not triggered).
        handle.record_barge_in_vad_grace_blocked(20);
        handle.record_barge_in_vad_grace_blocked(20);
        handle.record_barge_in_vad_frame(
            20,
            audio::VadFrameUpdate {
                peak_prob: 0.78,
                voice_active: true,
                sustained_speech_ms: 64,
                barge_in_triggered: false,
                followup_speech_triggered: false,
                peak_rms_dbfs: Some(-31.5),
                barge_in_threshold_dbfs: Some(-30.0),
                barge_in_streak_ms: 0,
            },
            false,
        );
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("tell me a story".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Once upon a time.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![19u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Turn 2: quiet follow-up with no playback barge-in frames must record `barge_in_vad: None`.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("thanks".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Sure thing!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![23u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 2, "expected 2 TurnTrace records");
        let turn1 = &traces[1];
        let turn2 = &traces[0];
        let vad1 = turn1
            .barge_in_vad
            .as_ref()
            .expect("turn 1 must retain its barge_in_vad telemetry");
        assert_eq!(vad1.grace_blocked_ms, 40);
        assert_eq!(vad1.armed_ms, 20);
        assert!((vad1.peak_rms_dbfs.unwrap() - (-31.5)).abs() < 1e-4);
        assert!((vad1.min_threshold_dbfs.unwrap() - (-30.0)).abs() < 1e-4);
        assert!((vad1.max_threshold_dbfs.unwrap() - (-30.0)).abs() < 1e-4);
        assert!((vad1.peak_prob.unwrap() - 0.78).abs() < 1e-4);
        assert_eq!(vad1.max_streak_ms, 0);
        assert!(!vad1.triggered);
        assert_eq!(
            turn2.barge_in_vad, None,
            "quiet follow-up turn 2 must NOT inherit stale barge_in_vad from turn 1"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn playback_tail_barge_in_vad_attaches_to_speaking_turn_and_never_leaks_to_followup() {
        // Reproduces TurnComplete arriving while buffered TTS playback is still draining on speaker:
        // (1) 5x20ms grace frames arriving during drain must land on Turn 1 (speaking turn) and
        //     NEVER leak into quiet follow-up Turn 2.
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: 1,250 ms of 24 kHz mono PCM16 (60,000 bytes) + immediate TurnComplete.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("tell me a story".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Once upon a time in a pond.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 60_000]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.traces.recent(4).len(), 1);

        // Five 20 ms grace-blocked frames arrive while Turn 1's audio is still draining on speaker.
        // Also send a quiet follow-up TurnComplete BEFORE Turn 1 finishes draining to prove the
        // quiet follow-up cannot steal Turn 1's playback-tail ownership!
        // The first finite echo measurement can lag TurnComplete on a short spoken lead-in.
        player.qa_observe_echo(true, Some(11.97));
        player.qa_observe_echo(false, None);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("okay".into())));
        session.push_ok(VoiceEvent::TurnComplete);
        let q_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < q_deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.traces.recent(4).len(), 2);

        for _ in 0..5 {
            handle.record_barge_in_vad_grace_blocked(20);
        }

        // Advance the real headless mixer via `render_frames` so the stream actually retires
        // and `AudioDrained` fires, flushing DrainingTurn(T1) -> Turn 1!
        let drain_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < drain_deadline {
            let _ = player.render_frames(2_400, 2);
            if controller
                .runtime()
                .ctx
                .traces
                .recent(4)
                .iter()
                .find(|t| t.first_audio_ms.is_some())
                .and_then(|t| t.barge_in_vad.as_ref())
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 2, "expected speaking turn + quiet followup");
        let turn1 = &traces[1];
        let turn2 = &traces[0];
        assert_eq!(turn1.aec_active, Some(true));
        assert_eq!(turn2.aec_active, Some(false));
        let card = quack_agent::health::evaluate_health_window(&traces, &[], None, 1.0);
        assert_eq!(card.aec_active_turns, 1);
        assert_eq!(card.aec_active_missing_erle_turns, 0);
        assert_eq!(
            turn1.aec_erle_db,
            Some(11.97),
            "late echo sample belongs to the draining reply"
        );
        assert_eq!(
            turn2.aec_erle_db, None,
            "quiet follow-up cannot claim the echo sample"
        );
        assert!(turn1.first_audio_ms.is_some());
        assert!(turn2.first_audio_ms.is_none());
        let vad1 = turn1
            .barge_in_vad
            .as_ref()
            .expect("speaking turn 1 must receive its 100 ms playback-tail grace window");
        assert_eq!(vad1.grace_blocked_ms, 100);
        assert_eq!(vad1.armed_ms, 0);
        assert!(!vad1.triggered);
        assert_eq!(
            turn2.barge_in_vad, None,
            "quiet follow-up turn 2 completing during Turn 1 drain must NOT steal Turn 1's playback-tail VAD telemetry"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn server_interrupt_drops_queued_capture_frame_and_playback_tail_local_barge_in_attributes_to_speaking_turn() {
        // (a) Queued capture frame arriving after server Interrupted must NOT leak 20 ms into Turn 2.
        {
            let (_dir, controller) = duck_sound_controller();
            let player = audio::Player::headless(48_000);
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            controller.inject_qa_voice(session.clone());

            let handle = controller
                .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
                .unwrap();

            session.push_ok(VoiceEvent::OutputTranscript("Counting one two three.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 48_000]));
            session.push_ok(VoiceEvent::Interrupted);

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Stale queued capture frame from Core arriving right after server Interrupted.
            handle.record_barge_in_vad_grace_blocked(20);

            // Gemini emits a trailing TurnComplete for the interrupted turn (absorbed by
            // `pending_interrupted_turn_complete`), then Turn 2 completes quietly.
            session.push_ok(VoiceEvent::TurnComplete);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("never mind".into())));
            session.push_ok(VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 2);
            assert_eq!(
                traces[0].barge_in_vad, None,
                "queued frame after server Interrupted must NOT leak into turn 2"
            );
            handle.cancel(&controller);
        }

        // (b) Local interruption during Turn 1's post-TurnComplete playback tail must attach
        //     `triggered = true` to speaking Turn 1 (with first_audio_ms), NOT to the empty
        //     follow-up trace created after TurnComplete.
        {
            let (_dir, controller) = duck_sound_controller();
            let player = audio::Player::headless(48_000);
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            controller.inject_qa_voice(session.clone());

            let handle = controller
                .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
                .unwrap();

            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("read a poem".into())));
            session.push_ok(VoiceEvent::OutputTranscript("Roses are red and ponds are blue.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 60_000]));
            session.push_ok(VoiceEvent::TurnComplete);

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(controller.runtime().ctx.traces.recent(4).len(), 1);

            // During playback tail: grace frames + triggering local barge-in frame.
            handle.record_barge_in_vad_grace_blocked(60);
            handle.record_barge_in_vad_frame(
                20,
                audio::VadFrameUpdate {
                    peak_prob: 0.95,
                    voice_active: true,
                    sustained_speech_ms: 240,
                    barge_in_triggered: true,
                    followup_speech_triggered: false,
                    peak_rms_dbfs: Some(-20.0),
                    barge_in_threshold_dbfs: Some(-30.0),
                    barge_in_streak_ms: 240,
                },
                true,
            );
            handle.local_barge_in(&controller);

            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 2, "expected speaking turn + interrupted empty followup");
            let speaking_turn = &traces[1];
            let followup_turn = &traces[0];
            assert!(speaking_turn.first_audio_ms.is_some());
            assert!(followup_turn.first_audio_ms.is_none());
            let vad = speaking_turn
                .barge_in_vad
                .as_ref()
                .expect("speaking turn must receive playback-tail triggered barge_in_vad");
            assert_eq!(vad.grace_blocked_ms, 60);
            assert_eq!(vad.armed_ms, 20);
            assert!(vad.triggered);
            assert_eq!(vad.max_streak_ms, 240);
            assert_eq!(
                followup_turn.barge_in_vad, None,
                "empty followup trace with no first audio must NOT receive speaking turn's triggered VAD"
            );
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_vad_eos_and_eos_drag_are_stamped_on_turn_trace() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        });
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();

        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("he".into()))
            .unwrap();

        // Explicit local VAD EOS signal from Core, followed 60 ms later by server EOS.
        std::thread::sleep(Duration::from_millis(25));
        handle.mark_local_vad_eos();
        std::thread::sleep(Duration::from_millis(60));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("מה השעה?".into())));
        session.push_ok(VoiceEvent::OutputTranscript("השעה עשר.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![21u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(!traces.is_empty(), "expected TurnTrace");
        let t = &traces[0];
        let local_eos = t.local_vad_eos_ms.expect("local_vad_eos_ms must be stamped");
        assert!(t.server_vad_eos_ms.is_some(), "server_vad_eos_ms must be stamped");
        let server_eos = t.end_of_speech_ms.expect("end_of_speech_ms must be stamped");
        let drag = t.eos_drag_ms.expect("eos_drag_ms must be computed");
        assert_eq!(drag, server_eos.saturating_sub(local_eos));
        assert!(
            drag >= 40,
            "expected >=40ms eos_drag_ms between local VAD EOS ({local_eos}) and server EOS ({server_eos})"
        );
        handle.cancel(&controller);
    }

    #[test]
    fn local_vad_eos_fallback_detects_speech_to_gated_silence_edge() {
        let mut detector = LocalVadEosFallback::default();
        // 5 frames of speech is below confirmation threshold (120 ms = 6 frames).
        for _ in 0..5 {
            assert_eq!(detector.observe(-20.0), None);
        }
        assert_eq!(detector.observe(-75.0), None);
        // 6+ frames of speech followed by 5 frames of gated comfort noise (-75 dBFS) triggers once.
        detector.reset();
        for _ in 0..6 {
            assert_eq!(detector.observe(-22.0), None);
        }
        for _ in 0..4 {
            assert_eq!(detector.observe(-75.0), None);
        }
        assert_eq!(detector.observe(-75.0), Some(100));
        // Continued gated silence does not re-trigger.
        assert_eq!(detector.observe(-75.0), None);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn post_sound_delayed_phantom_followup_audio_tid8_is_suppressed_and_real_speech_recovers() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        });
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What does a duck sound like?".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "tid8-duck-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // Turn 1 completes silently while duck clip plays (`output_transcript_class: empty`).
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(controller.runtime().ctx.traces.recent(4).len(), 1);

        // Sound clip finishes playing and releases speaker ownership (lifting `sound_post_turn_fence`).
        if let Some(active) = controller.runtime().ctx.sounds.active() {
            controller
                .runtime()
                .ctx
                .sounds
                .stop_audio_for_presentation(active.presentation_id);
        }
        controller.voice_sound_boundary.store(0, Ordering::Release);
        let _ = controller
            .runtime()
            .ctx
            .events
            .record_screen_moment("sounds", "Sound clip ended");
        std::thread::sleep(Duration::from_millis(60));

        // Live Kitchen tid 8 reproduction: after sound clip ends, Gemini spontaneously emits
        // 8 chunks of Russian audio with ZERO user speech / transcript / local VAD.
        for _ in 0..8 {
            session.push_ok(VoiceEvent::AudioPcm24k(vec![55u8; 2_400]));
        }
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 2, "expected Turn 1 + suppressed phantom Turn 2");
        let phantom = &traces[0];
        assert_eq!(phantom.trigger.as_deref(), Some("followup"));
        assert!(
            phantom.first_audio_ms.is_none(),
            "post-sound phantom followup must emit ZERO audible audio: {phantom:?}"
        );
        assert_eq!(phantom.audio_chunks_pre_tool, 0);
        assert_eq!(phantom.audio_chunks_post_tool, 0);
        assert!(
            phantom.suppressed_audio_chunks >= 8,
            "all 8 phantom chunks must be counted in suppressed_audio_chunks: {phantom:?}"
        );
        assert!(
            phantom.duplicate_leadin_suppressed,
            "post-sound phantom turn must stamp duplicate_leadin_suppressed=true: {phantom:?}"
        );

        // Positive control right after: genuine user speech lifts the stray fence immediately.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        session.push_ok(VoiceEvent::OutputTranscript("It is ten o'clock.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![33u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 3);
        let legit = &traces[0];
        assert!(
            legit.first_audio_ms.is_some(),
            "legitimate spoken followup must lift post-sound stray fence immediately: {legit:?}"
        );
        assert_eq!(legit.suppressed_audio_chunks, 0);
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    fn transcribed_session() -> Arc<ScriptedResultVoiceSession> {
        let mut session = ScriptedResultVoiceSession::new();
        session.requires_transcript = true;
        session.absorbs_subturn = true;
        session.push_ok(VoiceEvent::SessionReady);
        Arc::new(session)
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_rejects_vad_only_loops_and_unrequested_tools() {
        for (case, input) in [
        ("local", None), ("server", Some("")), ("babble", Some("ba ba ba ba")),
        ("unconfirmed revision", None),
        ("aside-en", Some("I put the towels in the other room.")),
        ("aside-he", Some("לקחתי את הכביסה לחדר.")),
        ("aside-ru", Some("Я убрала бельё в шкаф.")),
    ] {
            let (_dir, controller) = duck_sound_controller();
            let player = audio::Player::headless(48_000);
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = transcribed_session();
            controller.inject_qa_voice(session.clone());
            let handle = controller.start_live_voice_turn(player, core_tx, ui_tx, Some("en".into())).unwrap();
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Hello".into())));
            session.push_ok(VoiceEvent::OutputTranscript("Hello there!".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![12; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while controller.runtime().ctx.traces.recent(4).is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(controller.runtime().ctx.traces.recent(4)[0].first_audio_ms.is_some());
            std::thread::sleep(Duration::from_millis(60));
            handle.mark_local_vad_eos();
            if case == "unconfirmed revision" {
                session.push_ok(VoiceEvent::InputSpeechStarted);
                session.push_ok(VoiceEvent::InputTranscriptSnapshot("Play a duck".into()));
                session.push_ok(VoiceEvent::InputTranscriptSnapshot("Never mind".into()));
                session.push_ok(VoiceEvent::InputSpeechEnded);
            }
            if let Some(s) = input {
                session.push_ok(VoiceEvent::InputSpeechStarted);
                session.push_ok(VoiceEvent::InputSpeechEnded);
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some(s.into())));
            }
            for i in 0..4 {
                session.push_ok(VoiceEvent::OutputTranscript("Hello there!".into()));
                session.push_ok(VoiceEvent::AudioPcm24k(vec![26; 4_800]));
                if i == 0 && case != "local" {
                    session.push_ok(VoiceEvent::ToolCall {
                        call_id: "unrequested".into(),
                        name: "sounds".into(),
                        arguments: json!({"action":"play","subject":"duck"}),
                    });
                }
                session.push_ok(VoiceEvent::TurnComplete);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while !session.is_closed() && Instant::now() < deadline {
                if controller.runtime().ctx.traces.recent(8).len() > 2 { break; }
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(8);
            assert_eq!(traces.iter().filter(|t| t.first_audio_ms.is_some()).count(), 1, "{case}: VAD alone replayed a reply");
            assert_eq!(traces.len(), 2, "{case}: empty responses must never start new follow-ups");
            assert!(traces[0].tools.is_empty(), "{case}: unrequested tool ran");
            assert_eq!(traces[0].status, "not_addressed");
            assert!(traces[0].suppressed_audio_chunks > 0);
            assert!(session.is_closed(), "{case}: empty output left an active listener");
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_does_not_revoke_valid_words_on_noise_or_paired_interrupt() {
        for local in [false, true] {
            let (_dir, controller) = duck_sound_controller();
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let mut mock = ScriptedResultVoiceSession::new()
                .with_explicit_barge_in_interrupt()
                .with_drops_aborted_internally();
            mock.requires_transcript = true;
            mock.absorbs_subturn = true;
            let session = Arc::new(mock);
            session.push_ok(VoiceEvent::SessionReady);
            controller.inject_qa_voice(session.clone());
            let handle = controller.start_live_voice_turn(
                audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
            if local {
                session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Tell a story".into())));
                session.push_ok(VoiceEvent::OutputTranscript("Once".into()));
                session.push_ok(VoiceEvent::AudioPcm24k(vec![11; 4800]));
                std::thread::sleep(Duration::from_millis(90));
                handle.local_barge_in(&controller);
                let deadline = Instant::now() + Duration::from_secs(2);
                while session.interrupt_calls.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(session.interrupt_calls.load(Ordering::Acquire), 1);
            }
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Tell me the time".into())));
            session.push_ok(if local { VoiceEvent::Interrupted } else { VoiceEvent::InputSpeechStarted });
            session.push_ok(VoiceEvent::OutputTranscript("Noon.".into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![13; 4800]));
            session.push_ok(VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while controller.runtime().ctx.traces.recent(4).len() <= usize::from(local)
                && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 1 + usize::from(local));
            assert!(traces[0].first_audio_ms.is_some(), "lost the confirmed request, local={local}");
            assert!(!traces[0].unrecognized_reply_blocked);
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_rejected_input_closes_quietly_or_yields_to_fresh_request() {
        for next_request in [false, true] {
            let (_dir, controller) = duck_sound_controller();
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = transcribed_session();
            controller.inject_qa_voice(session.clone());
            let handle = controller.start_live_voice_turn(
                audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some("ba ba ba".into())));
            if next_request {
                session.push_ok(VoiceEvent::ToolCall { call_id:"stale".into(), name:"sounds".into(),
                    arguments:json!({"action":"play","subject":"duck"}) });
                session.push_ok(VoiceEvent::InputTranscript("Again".into()));
                session.push_ok(VoiceEvent::InputSpeechEnded);
                session.push_ok(VoiceEvent::InputDelegated);
                session.push_ok(VoiceEvent::InputTranscriptComplete(None));
                session.push_ok(VoiceEvent::OutputTranscript("Noon.".into()));
                session.push_ok(VoiceEvent::AudioPcm24k(vec![12;4800]));
                session.push_ok(VoiceEvent::TurnComplete);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while controller.runtime().ctx.traces.recent(1).is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(3);
            assert_eq!(traces.len(), 1, "a silent provider must not wait for post-EOS timeout");
            assert!(traces[0].tools.is_empty(), "rejected tool escaped on fresh request");
            assert_eq!(traces[0].first_audio_ms.is_some(), next_request);
            assert!(traces[0].error_kind.is_none());
            if !next_request {
                assert_eq!(traces[0].status, "not_addressed");
                assert!(session.is_closed());
            }
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_blank_final_keeps_this_turns_valid_streamed_words() {
        let (_dir, controller) = duck_sound_controller();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = transcribed_session();
        controller.inject_qa_voice(session.clone());
        let handle = controller.start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
        session.push_ok(VoiceEvent::InputTranscript("What time is it?".into()));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("  ".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Noon.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![12; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while controller.runtime().ctx.traces.recent(1).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(2);
        assert_eq!(traces[0].input_transcript_class, Some(TranscriptClass::En));
        assert!(traces[0].first_audio_ms.is_some());
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_cancelled_early_tool_is_never_replayed_when_asr_arrives() {
        let (_dir, controller) = duck_sound_controller();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = transcribed_session();
        controller.inject_qa_voice(session.clone());
        let handle = controller.start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None).unwrap();
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "withdrawn".into(),
            name: "sounds".into(),
            arguments: json!({"action":"play","subject":"duck"}),
        });
        session.push_ok(VoiceEvent::ToolCallCancelled(vec!["withdrawn".into()]));
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Never mind".into())));
        session.push_ok(VoiceEvent::OutputTranscript("OK".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![13; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while controller.runtime().ctx.traces.recent(4).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(controller.runtime().ctx.sounds.active().is_none());
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 0);
        let traces = controller.runtime().ctx.traces.recent(4);
        assert!(traces[0].first_audio_ms.is_some() && traces[0].tools.is_empty());
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn kitchen_replay_holds_early_audio_for_a_late_short_command_in_each_language() {
        for (lang, request, reply) in [("en","Stop","Stopped."),("he","די","עצרתי."),("ru","Стоп","Хорошо.")] {
            let (_dir, controller) = duck_sound_controller();
            controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
                ui_language: "en".into(), spoken_languages: vec!["en".into(),"he".into(),"ru".into()],
                follow_spoken_language: true,
            });
            let player = audio::Player::headless(48_000);
            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = transcribed_session();
            controller.inject_qa_voice(session.clone());
            let handle = controller.start_live_voice_turn(player, core_tx, ui_tx, Some(lang.into())).unwrap();
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            session.push_ok(VoiceEvent::OutputTranscript(reply.into()));
            session.push_ok(VoiceEvent::AudioPcm24k(vec![12; 4_800]));
            session.push_ok(VoiceEvent::TurnComplete);
            std::thread::sleep(Duration::from_millis(180));
            assert!(controller.runtime().ctx.traces.recent(4).is_empty(), "premature reply before {lang} recognition");
            session.push_ok(VoiceEvent::InputTranscriptComplete(Some(request.into())));
            let deadline = Instant::now() + Duration::from_secs(3);
            while controller.runtime().ctx.traces.recent(4).is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let traces = controller.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(),1);
            assert!(traces[0].saw_input_transcript && traces[0].first_audio_ms.is_some(), "lost {lang} input");
            assert_eq!(traces[0].suppressed_audio_chunks,0);
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn silent_followup_unprompted_phantom_audio_tid21_is_suppressed_while_legit_controls_play() {
        let (_dir, controller) = duck_sound_controller();
        controller.runtime().ctx.set_locale(quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        });
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("ru".into()))
            .unwrap();

        // Turn 1: regular spoken turn (no tools, output=ru).
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Привет!".into())));
        session.push_ok(VoiceEvent::OutputTranscript("Привет! Чем помочь?".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![19u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(80));

        // Turn 2 (tid 21 reproduction): silent followup with ZERO user speech, ZERO local VAD,
        // ZERO inbox prompt, ZERO tool rotation; Gemini spontaneously emits 8 Russian PCM chunks.
        for _ in 0..8 {
            session.push_ok(VoiceEvent::AudioPcm24k(vec![61u8; 2_400]));
        }
        session.push_ok(VoiceEvent::OutputTranscript("Чем ещё могу помочь?".into()));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(traces.len(), 2);
        let phantom = &traces[0];
        assert_eq!(phantom.trigger.as_deref(), Some("followup"));
        assert!(
            phantom.first_audio_ms.is_none(),
            "silent zero-speech followup phantom audio must be suppressed: {phantom:?}"
        );
        assert_eq!(phantom.audio_chunks_pre_tool, 0);
        assert!(
            phantom.suppressed_audio_chunks >= 8,
            "all 8 unprompted followup chunks must be counted: {phantom:?}"
        );
        assert!(
            phantom.duplicate_leadin_suppressed,
            "unprompted followup must stamp duplicate_leadin_suppressed=true: {phantom:?}"
        );
        std::thread::sleep(Duration::from_millis(80));

        // Turn 3 (positive control: quiet/accented speech confirmed ONLY via local VAD EOS,
        // zero InputTranscript from Gemini ASR): MUST NOT be suppressed!
        handle.mark_local_vad_eos();
        session.push_ok(VoiceEvent::OutputTranscript("Конечно!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![27u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(traces.len(), 3);
        let quiet_vad = &traces[0];
        assert!(
            quiet_vad.first_audio_ms.is_some(),
            "quiet speech with local_vad_eos must NOT be silenced: {quiet_vad:?}"
        );
        assert_eq!(quiet_vad.suppressed_audio_chunks, 0);
        std::thread::sleep(Duration::from_millis(80));

        // Turn 4 (positive control: proactive VoiceInbox prompt via send_text with ZERO user speech):
        // MUST NOT be suppressed!
        let turn_id = controller.runtime().ctx.sessions.current_turn_id();
        let _c = controller.runtime().ctx.jobs.register(
            "job-proactive-canvas",
            "canvas.generate",
            "Space Quiz",
            "building",
            0.5,
            turn_id,
        );
        controller
            .runtime()
            .ctx
            .jobs
            .mark_ready("job-proactive-canvas", "Space Quiz");
        let inbox_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < inbox_deadline && session.sent_texts.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            session.sent_texts.lock().unwrap().len(),
            1,
            "VoiceInbox must send proactive canvas.generate prompt"
        );
        session.push_ok(VoiceEvent::OutputTranscript("Your Space Quiz is ready!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![35u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 4 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert_eq!(traces.len(), 4);
        let proactive = &traces[0];
        assert!(
            proactive.first_audio_ms.is_some(),
            "proactive VoiceInbox prompt reply must NOT be silenced: {proactive:?}"
        );
        assert_eq!(proactive.suppressed_audio_chunks, 0);
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn unvoiced_data_query_tool_rotation_speaks_unsuppressed_in_followup_turn() {
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(
            ScriptedResultVoiceSession::new().with_absorbs_subturn_complete(),
        );
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "rot-clock-1".into(),
            name: "clock_now".into(),
            arguments: json!({}),
        });
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);

        // Provider rotates Turn 1 BEFORE voicing the clock_now data answer.
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Turn 2 (rotated followup) voices the data answer with ZERO new user speech.
        session.push_ok(VoiceEvent::OutputTranscript("It is 10:30 AM.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![45u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(4).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(4);
        assert_eq!(traces.len(), 2);
        let rotated = &traces[0];
        assert_eq!(rotated.trigger.as_deref(), Some("followup"));
        assert!(
            rotated.first_audio_ms.is_some(),
            "unvoiced data-query tool rotation reply must NOT be silenced: {rotated:?}"
        );
        assert_eq!(rotated.suppressed_audio_chunks, 0);
        handle.cancel(&controller);
    }

    #[test]
    fn unprompted_followup_guard_and_post_sound_stray_window_truth_table() {
        assert_eq!(POST_TOOL_STRAY_TURN_WINDOW, Duration::from_millis(2_500));
        let t0 = Instant::now();
        let mut fence = PostToolStrayTurnFence::default();
        fence.arm();
        fence.start_window(t0);
        // Live Kitchen tid 8 arrived at 1,619 ms after sound end: must still be fenced.
        assert!(fence.is_active(t0 + Duration::from_millis(1_619)));
        assert!(fence.is_active(t0 + Duration::from_millis(2_499)));
        assert!(!fence.is_active(t0 + Duration::from_millis(2_500)));

        // Unvoiced data-query tool rotation truth table.
        assert!(should_await_unvoiced_tool_rotation_reply(
            true, false, false, false, false
        ));
        assert!(!should_await_unvoiced_tool_rotation_reply(
            false, false, false, false, false
        ));
        assert!(!should_await_unvoiced_tool_rotation_reply(
            true, true, false, false, false
        ));
        assert!(!should_await_unvoiced_tool_rotation_reply(
            true, false, true, false, false
        ));
        assert!(!should_await_unvoiced_tool_rotation_reply(
            true, false, false, true, false
        ));
        assert!(!should_await_unvoiced_tool_rotation_reply(
            true, false, false, false, true
        ));

        // Silent followup with zero evidence must suppress.
        let silent_followup = FollowupTurnPromptEvidence {
            is_followup_turn: true,
            ..Default::default()
        };
        assert!(should_suppress_unprompted_followup_output(silent_followup));
        // Non-followup (live wake or barge-in) must never suppress.
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                is_followup_turn: false,
                ..silent_followup
            }
        ));
        // Every legitimate prompt signal must disable suppression.
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                saw_user_input_transcript: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                local_speech_or_eos_seen: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                server_vad_eos_seen: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                proactive_prompt_sent: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                awaiting_unvoiced_tool_rotation_reply: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                tool_activity_in_turn: true,
                ..silent_followup
            }
        ));
        assert!(!should_suppress_unprompted_followup_output(
            FollowupTurnPromptEvidence {
                next_input_complete: true,
                ..silent_followup
            }
        ));

        // stamp_end_of_speech_once keeps the first EOS timestamp without overwriting.
        let mut timer = ActiveTurnTimer::start(1, 1);
        stamp_end_of_speech_once(&mut timer);
        let first = timer.trace.end_of_speech_ms.expect("first EOS stamped");
        std::thread::sleep(Duration::from_millis(15));
        stamp_end_of_speech_once(&mut timer);
        assert_eq!(timer.trace.end_of_speech_ms, Some(first));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn followup_pcm_before_same_frame_input_transcript_or_server_eos_delivers_all_audio() {
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: baseline wake turn.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Hello".into())));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![11u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(60));

        // Turn 2: first PCM chunk arrives BEFORE same-frame InputTranscript, no output caption.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![21u8; 2_400]));
        session.push_ok(VoiceEvent::InputTranscript("What time is it?".into()));
        for _ in 0..7 {
            session.push_ok(VoiceEvent::AudioPcm24k(vec![21u8; 2_400]));
        }
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert!(
            traces[0].first_audio_ms.is_some() && traces[0].suppressed_audio_chunks == 0,
            "InputTranscript after first PCM must deliver all audio: {:?}",
            traces[0]
        );
        std::thread::sleep(Duration::from_millis(60));

        // Turn 3: first PCM chunk arrives BEFORE same-frame InputSpeechEnded, no transcript/caption.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![31u8; 2_400]));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        for _ in 0..7 {
            session.push_ok(VoiceEvent::AudioPcm24k(vec![31u8; 2_400]));
        }
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert!(
            traces[0].first_audio_ms.is_some() && traces[0].suppressed_audio_chunks == 0,
            "InputSpeechEnded after first PCM must deliver all audio: {:?}",
            traces[0]
        );
        std::thread::sleep(Duration::from_millis(60));

        // Turn 4: 8 PCM chunks with NO speech evidence at all must emit 0 audio and count all 8.
        for _ in 0..8 {
            session.push_ok(VoiceEvent::AudioPcm24k(vec![41u8; 2_400]));
        }
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(8).len() < 4 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(8);
        assert!(
            traces[0].first_audio_ms.is_none(),
            "no-speech phantom followup must emit zero audio: {:?}",
            traces[0]
        );
        assert_eq!(
            traces[0].suppressed_audio_chunks, 8,
            "all 8 dropped chunks must be counted accurately: {:?}",
            traces[0]
        );
        assert!(traces[0].duplicate_leadin_suppressed);
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn post_sound_stray_fence_allows_speech_evidenced_launches_and_prompted_audio() {
        let (_dir, controller) = duck_sound_controller();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player, core_tx, ui_tx, Some("en".into()))
            .unwrap();

        // Turn 1: completed spoken clock_now turn arms the 2,500 ms post-tool stray-turn fence.
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What time is it?".into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-clock-1".into(),
            name: "clock_now".into(),
            arguments: serde_json::json!({}),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        session.push_ok(VoiceEvent::OutputTranscript("It is ten o'clock.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![41u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(6).is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(120));

        // Turn 2a: INSIDE the 2,500 ms stray window with ZERO speech evidence, unprompted
        // sounds.replay and sounds.different MUST be blocked (`already_applied`), never exempt.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-stray-replay".into(),
            name: "sounds".into(),
            arguments: serde_json::json!({ "action": "replay" }),
        });
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-stray-diff".into(),
            name: "sounds".into(),
            arguments: serde_json::json!({ "action": "different" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses.len(), 3);
            assert_eq!(
                responses[1].2["status"], "already_applied",
                "unprompted sounds.replay inside stray window must be fenced: {:?}",
                responses[1]
            );
            assert_eq!(
                responses[2].2["status"], "already_applied",
                "unprompted sounds.different inside stray window must be fenced: {:?}",
                responses[2]
            );
        }

        // Turn 2b: Still inside the 2,500 ms stray window, server EOS arrives (transcript pending!)
        // followed by a genuine sounds.play launch and spoken reply — must NOT be fenced.
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "call-duck-2".into(),
            name: "sounds".into(),
            arguments: serde_json::json!({ "action": "play", "subject": "duck" }),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session.tool_response_count.load(Ordering::Acquire) < 4 {
            std::thread::sleep(Duration::from_millis(10));
        }
        session.push_ok(VoiceEvent::AudioPcm24k(vec![51u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && controller.runtime().ctx.traces.recent(6).len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let traces = controller.runtime().ctx.traces.recent(6);
        assert!(
            traces[0]
                .tools
                .iter()
                .any(|t| t.tool == "sounds.play" && t.ok),
            "speech-evidenced sounds.play inside post-sound window must execute: {:?}",
            traces[0]
        );
        assert!(
            traces[0].first_audio_ms.is_some() && traces[0].suppressed_audio_chunks == 0,
            "server-EOS prompted reply inside post-sound window must play: {:?}",
            traces[0]
        );
        handle.cancel(&controller);
    }

    #[test]
    fn resolve_provider_voice_selection_honors_toml_until_companion_explicit_override() {
        // Default runtime settings (explicit=false, "sol"/"ara") must NOT shadow explicit TOML voice.
        assert_eq!(
            resolve_provider_voice_selection(
                false,
                "sol",
                "breeze",
                quack_agent::resolve_chatgpt_live_voice,
            ),
            "breeze"
        );
        assert_eq!(
            resolve_provider_voice_selection(
                false,
                "ara",
                "rex",
                quack_agent::resolve_xai_live_voice,
            ),
            "rex"
        );
        // Once the user explicitly picks a voice via Phone Companion (even the default "sol"),
        // explicit=true overrides quack.toml.
        assert_eq!(
            resolve_provider_voice_selection(
                true,
                "sol",
                "breeze",
                quack_agent::resolve_chatgpt_live_voice,
            ),
            "sol"
        );
        // Empty TOML + unset Companion falls back to provider default.
        assert_eq!(
            resolve_provider_voice_selection(
                false,
                "sol",
                "",
                quack_agent::resolve_chatgpt_live_voice,
            ),
            "sol"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_barge_in_invokes_transport_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(
            ScriptedResultVoiceSession::new().with_explicit_barge_in_interrupt(),
        );
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Tell me a story".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.local_barge_in(&controller);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.interrupt_calls.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            session.interrupt_calls.load(Ordering::Acquire) >= 1,
            "local barge-in must invoke session.interrupt() to cancel Codex/Grok generations"
        );
        handle.cancel(&controller);
    }

    #[test]
    fn classify_voice_error_distinguishes_ws_reset_tls_and_ssrf_blocked() {
        assert_eq!(
            classify_voice_error("Connection reset without closing handshake"),
            "ws_reset"
        );
        assert_eq!(
            classify_voice_error("IO error: connection reset by peer"),
            "ws_reset"
        );
        assert_eq!(classify_voice_error("broken pipe while writing"), "ws_reset");
        assert_eq!(classify_voice_error("unexpected eof on socket"), "ws_reset");
        assert_eq!(classify_voice_error("ws_reset during turn"), "ws_reset");
        assert_eq!(
            classify_voice_error("local realtime URL blocked: SSRF private host"),
            "ssrf_blocked"
        );
        assert_eq!(classify_voice_error("blocked url scheme"), "ssrf_blocked");
        assert_eq!(
            classify_voice_error("rustls invalid dnsname error"),
            "tls_handshake"
        );
        assert_eq!(
            classify_voice_error("TLS certificate verify failed"),
            "tls_handshake"
        );
        assert_eq!(
            classify_voice_error("websocket handshake failed"),
            "provider_error",
            "bare 'handshake' must not misclassify as tls_handshake"
        );
        assert_eq!(
            classify_voice_error("HTTP 429 rate_limit_exceeded"),
            "billing_depleted"
        );
    }

    #[test]
    fn redact_voice_error_for_log_scrubs_sk_xai_orin_and_jwt_without_false_positives() {
        let msg = "auth failed sk-proj-abc123 xai-secret-999 orin_tok_12345 \
                   token=eyJhbGciOiJIUzI1NiJ9.payload.sig disk-full task-cancelled";
        let safe = redact_voice_error_for_log(msg);
        for leaked in [
            "sk-proj",
            "abc123",
            "xai-secret",
            "orin_tok",
            "eyJhbGci",
            "payload",
        ] {
            assert!(!safe.contains(leaked), "secret leaked in {safe:?}");
        }
        assert!(safe.contains("disk-full"), "false positive redaction in {safe:?}");
        assert!(safe.contains("task-cancelled"), "false positive redaction in {safe:?}");
    }

    #[test]
    fn voice_provider_cooldown_and_post_connect_cooldown_durations() {
        assert_eq!(
            QuackApplianceController::voice_provider_cooldown_duration(
                "codex_transport_error",
                "HTTP 503 service unavailable"
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            QuackApplianceController::voice_provider_cooldown_duration(
                "gemini_transport_error",
                "ws 1011 connection reset"
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            QuackApplianceController::voice_provider_cooldown_duration(
                "quota_exhausted",
                "HTTP 429 rate_limit_exceeded"
            ),
            Duration::from_secs(15 * 60)
        );
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(Some("ws_reset"), true),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(Some("post_eos_timeout"), true),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(
                Some("post_eos_no_response"),
                true
            ),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(Some("billing_depleted"), true),
            Some(Duration::from_secs(15 * 60))
        );
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(Some("ws_reset"), false),
            None
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn input_speech_ended_emits_thinking_and_exits_error_on_post_eos_no_response() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_eof();
        controller.inject_qa_voice(session);

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let mut saw_thinking = false;
        let mut done_ok = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && done_ok.is_none() {
            if let Ok(ev) = core_rx.recv_timeout(Duration::from_millis(50)) {
                match ev {
                    CoreEvent::QuackVoiceThinking => saw_thinking = true,
                    CoreEvent::QuackVoiceDone { ok, .. } => done_ok = Some(ok),
                    _ => {}
                }
            }
        }
        assert!(saw_thinking, "InputSpeechEnded must emit QuackVoiceThinking");
        assert_eq!(
            done_ok,
            Some(false),
            "post-EOS exit with no response must fail, never ok"
        );
        let traces = controller.runtime.ctx.traces.recent(4);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].status, "error");
        assert_eq!(
            traces[0].error_kind.as_deref(),
            Some("post_eos_no_response")
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn drops_aborted_output_internally_skips_local_barge_in_suppression_and_eos_clears_latch() {
        // 1. Transport with drops_aborted_output_internally=true: local barge-in does not arm
        //    local_barge_in_suppress_output or pending_interrupted_turn_complete.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(
            ScriptedResultVoiceSession::new()
                .with_explicit_barge_in_interrupt()
                .with_drops_aborted_internally(),
        );
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Hello".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.local_barge_in(&controller);
        std::thread::sleep(Duration::from_millis(80));

        // Immediately send new reply audio + TurnComplete WITHOUT InputTranscriptComplete first.
        session.push_ok(VoiceEvent::OutputTranscript("New answer after barge-in.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![23u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_turn2_audio = false;
        while Instant::now() < deadline {
            let traces = controller.runtime.ctx.traces.recent(5);
            if traces.len() >= 2 && traces[0].first_audio_ms.is_some() {
                saw_turn2_audio = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_turn2_audio,
            "drops_aborted_output_internally session must deliver Turn 2 audio + TurnComplete without suppression: {:?}",
            controller.runtime.ctx.traces.recent(5)
        );
        handle.cancel(&controller);
        while core_rx.try_recv().is_ok() {}

        // 2. Transport with drops_aborted_output_internally=false: InputSpeechEnded clears
        //    local_barge_in_suppress_output so Turn 2 audio plays cleanly.
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(ScriptedResultVoiceSession::new());
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::InputTranscript("First".into()));
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        controller.inject_qa_voice(session2.clone());

        let handle2 = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle2.local_barge_in(&controller);
        std::thread::sleep(Duration::from_millis(80));

        // InputSpeechEnded clears local_barge_in_suppress_output before OutputTranscript/Audio.
        session2.push_ok(VoiceEvent::InputSpeechEnded);
        session2.push_ok(VoiceEvent::OutputTranscript("Second answer.".into()));
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![29u8; 4_800]));
        session2.push_ok(VoiceEvent::TurnComplete);

        let deadline2 = Instant::now() + Duration::from_secs(3);
        let mut saw_cleared = false;
        while Instant::now() < deadline2 {
            let traces = controller.runtime.ctx.traces.recent(10);
            if traces.iter().filter(|t| t.trigger.as_deref() == Some("barge_in") && t.first_audio_ms.is_some()).count() >= 2 {
                saw_cleared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_cleared,
            "InputSpeechEnded must clear local_barge_in_suppress_output: {:?}",
            controller.runtime.ctx.traces.recent(10)
        );
        handle2.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn stale_turn_exit_does_not_clobber_newer_turn_session_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        controller.inject_qa_voice(session.clone());

        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));

        // Advance to a newer turn and mark it connected BEFORE turn 1 exits.
        let newer_turn_id = controller.runtime.ctx.sessions.begin_turn();
        controller.runtime.ctx.sessions.mark_connected();
        session.push_eof();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !session.is_closed() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.is_closed());
        assert!(
            controller.runtime.ctx.sessions.is_turn_current(newer_turn_id),
            "stale turn exit must not clobber newer turn"
        );
        assert!(
            controller.runtime.ctx.sessions.status().connected,
            "stale turn exit must not call mark_closed() on a newer connected session"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn superseded_barge_in_tool_response_includes_silent_ack_true() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("Play a duck".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        handle.local_barge_in(&controller);
        std::thread::sleep(Duration::from_millis(60));

        // Stale ToolCall arriving after local barge-in before new user speech gets superseded.
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "stale_call_1".into(),
            name: "clock.now".into(),
            arguments: json!({}),
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && session.tool_responses.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let responses = session.tool_responses.lock().unwrap().clone();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].2["superseded"], json!(true));
        assert_eq!(responses[0].2["silent_ack"], json!(true));
        handle.cancel(&controller);
    }

    #[test]
    fn voice_provider_explicit_auto_overrides_toml_xai_grok_and_local_key_isolated_by_origin() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.quack.voice.provider = "xai_grok".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        // Before any runtime patch, static TOML voice.provider still applies.
        assert_eq!(
            controller.effective_voice_provider_preference(),
            quack_agent::VoiceProviderPreference::XaiGrok
        );

        // Explicitly choosing "auto" in Phone Companion marks voice_provider_explicit=true
        // and overrides static TOML xai_grok so LocalRealtime / Auto candidates are used.
        controller
            .runtime
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                voice_provider: Some("auto".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(controller.runtime.ctx.settings.get().voice_provider_explicit);
        assert_eq!(
            controller.effective_voice_provider_preference(),
            quack_agent::VoiceProviderPreference::Auto
        );

        // Origin isolation: saved local_server key attaches only to matching origin.
        quack_agent::ai_auth_store::save_provider_credential(
            dir.path(),
            "local_server",
            quack_agent::ai_auth_store::StoredAuthCredential {
                credential: "orin_test_origin_key_1234".into(),
                refresh_token: None,
                source: "saved".into(),
                updated_at: 1_797_000_000,
                expires_at: None,
                account_id: None,
                residency: None,
                token_endpoint: None,
                owner_unit_id: Some("unit-test".into()),
            },
            Some("unit-test"),
        )
        .unwrap();
        assert_eq!(
            QuackApplianceController::resolve_local_voice_api_key(
                dir.path(),
                "http://192.0.2.10:8080",
                true,
                &["http://192.0.2.10:8080"],
                "",
            )
            .as_deref(),
            Some("orin_test_origin_key_1234")
        );
        assert_eq!(
            QuackApplianceController::resolve_local_voice_api_key(
                dir.path(),
                "http://192.0.2.10:8080",
                false,
                &["http://192.0.2.10:8080/v1"],
                "",
            )
            .as_deref(),
            Some("orin_test_origin_key_1234")
        );
        assert_eq!(
            QuackApplianceController::resolve_local_voice_api_key(
                dir.path(),
                "http://192.0.2.10:8080",
                false,
                &["ws://192.0.2.10:8080/v1/realtime"],
                "",
            )
            .as_deref(),
            Some("orin_test_origin_key_1234"),
            "ws:// on matching host/port must match http:// shared local server origin"
        );
        assert_eq!(
            QuackApplianceController::resolve_local_voice_api_key(
                dir.path(),
                "http://192.0.2.10:8080",
                false,
                &["https://other.example:8443"],
                "",
            ),
            None,
            "saved local_server key must never leak to a different third-party origin"
        );
    }

    #[test]
    fn shape_tool_response_stamps_localized_sound_lead_in_before_stripping_titles() {
        for (lang, expected) in [
            ("en", "Here's a cat."),
            ("he", "הנה חתול."),
            ("ru", "Вот кот."),
        ] {
            let raw = json!({
                "status": "playing",
                "reply_lang": lang,
                "presentation": {
                    "presentation_id": 12,
                    "pack_id": "cat",
                    "subject": "cat",
                    "title": "Cat",
                    "titles": { "en": "Cat", "he": "חתול", "ru": "Кот" },
                    "playing": true
                }
            });
            let shaped = shape_tool_response_for_voice("sounds.play", raw);
            assert_eq!(shaped["lead_in"], expected, "lang={lang}");
            assert!(
                shaped["presentation"].get("titles").is_none(),
                "titles map must still be stripped after lead_in is stamped"
            );
        }

        // `sounds.ambient` (no presentation_id) must NOT get a Sound Pack lead_in.
        let ambient = json!({
            "ok": true,
            "status": "playing",
            "reply_lang": "en",
            "presentation": { "playing": true }
        });
        let shaped_ambient = shape_tool_response_for_voice("sounds.ambient", ambient);
        assert!(shaped_ambient.get("lead_in").is_none());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn early_input_transcript_complete_stays_listening_and_speech_resumed_reverts_provisional_thinking() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        // Simulate Grok emitting InputTranscriptComplete 1.5s BEFORE speech_stopped:
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("What sound does".into())));
        controller.inject_qa_voice(session.clone());
        let player = audio::Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        std::thread::sleep(Duration::from_millis(120));
        let early_events: Vec<CoreEvent> = core_rx.try_iter().collect();
        assert!(
            !early_events.iter().any(|ev| matches!(ev, CoreEvent::QuackVoiceThinking)),
            "InputTranscriptComplete alone must NEVER flip Listening (Blue) to Thinking (Yellow)"
        );

        // Provisional InputSpeechEnded enters Thinking; InputSpeechStarted before any tool/output reverts it!
        session.push_ok(VoiceEvent::InputSpeechEnded);
        let wait_thinking = Instant::now() + Duration::from_secs(2);
        let mut saw_thinking = false;
        while Instant::now() < wait_thinking && !saw_thinking {
            while let Ok(ev) = core_rx.try_recv() {
                if matches!(ev, CoreEvent::QuackVoiceThinking) {
                    saw_thinking = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_thinking, "InputSpeechEnded must emit QuackVoiceThinking");

        session.push_ok(VoiceEvent::InputSpeechStarted);
        let wait_resumed = Instant::now() + Duration::from_secs(2);
        let mut saw_resumed = false;
        while Instant::now() < wait_resumed && !saw_resumed {
            while let Ok(ev) = core_rx.try_recv() {
                if matches!(ev, CoreEvent::QuackVoiceSpeechResumed) {
                    saw_resumed = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_resumed,
            "InputSpeechStarted during provisional Thinking must emit QuackVoiceSpeechResumed"
        );

        // Complete Turn 1 and rotate into follow-up Turn 2: a fresh (non-ResumeToken) session
        // must STILL report `was_resumed() == false` after follow-up rotation!
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::OutputTranscript("Okay.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        let wait_followup = Instant::now() + Duration::from_secs(3);
        let mut saw_resume_listening = false;
        while Instant::now() < wait_followup && !saw_resume_listening {
            let _ = player.render_frames(960, 2);
            while let Ok(ev) = core_rx.try_recv() {
                if matches!(ev, CoreEvent::QuackVoiceResumeListening) {
                    saw_resume_listening = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_resume_listening, "Turn 1 must drain and rotate into follow-up listening");
        assert!(
            !handle.was_resumed(),
            "fresh session without ResumeToken must not report was_resumed() after follow-up rotation"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn sound_lead_in_caption_extends_release_window_so_late_tts_plays_before_sound_pack() {
        let (_dir, controller) = duck_sound_controller();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputSpeechEnded);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Play a duck".into())));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "duck-leadin-1".into(),
            name: "sounds".into(),
            arguments: json!({ "action": "play", "subject": "duck", "lang": "en" }),
        });
        controller.inject_qa_voice(session.clone());
        let player = audio::Player::headless(48_000);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();

        let wait_tool = Instant::now() + Duration::from_secs(2);
        while session.tool_response_count.load(Ordering::Acquire) < 1 && Instant::now() < wait_tool {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        {
            let responses = session.tool_responses.lock().unwrap();
            assert_eq!(responses[0].2["lead_in"], "Here's a duck.");
        }

        // Wait 1.3s (past the old 1.2s cliff!): Sound Pack must STILL be held waiting for TTS!
        std::thread::sleep(Duration::from_millis(1_300));
        assert_eq!(
            controller.voice_sound_boundary.load(Ordering::Acquire),
            0,
            "pending_sound must NOT release prematurely at 1.3s before lead-in TTS arrives"
        );

        // Emit lead-in caption + PCM + TurnComplete -> drive headless mixer silently so TTS drains
        // and Sound Pack releases ONLY after TTS finishes!
        session.push_ok(VoiceEvent::OutputTranscript("Here's a duck.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);

        let wait_boundary = Instant::now() + Duration::from_secs(3);
        while controller.voice_sound_boundary.load(Ordering::Acquire) == 0
            && Instant::now() < wait_boundary
        {
            let _ = player.render_frames(960, 2);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(
            controller.voice_sound_boundary.load(Ordering::Acquire),
            0,
            "Sound Pack must release cleanly after lead-in TTS finishes"
        );
        handle.cancel(&controller);
    }

    #[test]
    fn runtime_git_sha_filters_unknown_and_falls_back_to_build_git_sha() {
        assert_eq!(normalize_git_sha(None), None);
        assert_eq!(normalize_git_sha(Some("")), None);
        assert_eq!(normalize_git_sha(Some("   ")), None);
        assert_eq!(normalize_git_sha(Some("unknown")), None);
        assert_eq!(normalize_git_sha(Some("UNKNOWN")), None);
        assert_eq!(
            normalize_git_sha(Some(" abc1234 ")),
            Some("abc1234".to_string())
        );
        // When `quack_agent::build_git_sha()` is a valid commit SHA, `resolve_runtime_git_sha()`
        // returns a non-empty, non-"unknown" SHA.
        if let Some(expected) = normalize_git_sha(Some(quack_agent::build_git_sha())) {
            let resolved = resolve_runtime_git_sha();
            assert!(
                resolved.as_deref().is_some_and(|s| !s.eq_ignore_ascii_case("unknown")),
                "resolve_runtime_git_sha must never return unknown when build_git_sha={expected}"
            );
        }
    }

    #[test]
    fn local_realtime_auto_failover_handles_url_blocked_invalid_config_and_300s_cooldown_reset() {
        assert_eq!(LOCAL_REALTIME_UNREACHABLE_COOLDOWN, Duration::from_secs(300));
        let url_blocked = quack_agent::LocalRealtimeError::UrlBlocked("private lan blocked".into());
        let invalid_cfg = quack_agent::LocalRealtimeError::InvalidConfig("missing url".into());
        let transport = quack_agent::LocalRealtimeError::Transport("connection refused".into());

        // Auto with fallback candidates fails over cleanly on UrlBlocked and InvalidConfig too.
        assert!(local_realtime_error_allows_fallback(
            &url_blocked,
            quack_agent::VoiceProviderPreference::Auto,
            true
        ));
        assert!(local_realtime_error_allows_fallback(
            &invalid_cfg,
            quack_agent::VoiceProviderPreference::Auto,
            true
        ));
        // Explicit LocalRealtime preference surfaces config/URL errors without silent fallback.
        assert!(!local_realtime_error_allows_fallback(
            &url_blocked,
            quack_agent::VoiceProviderPreference::LocalRealtime,
            true
        ));
        assert!(!local_realtime_error_allows_fallback(
            &invalid_cfg,
            quack_agent::VoiceProviderPreference::LocalRealtime,
            true
        ));
        // No remaining fallback candidates -> never eligible.
        assert!(!local_realtime_error_allows_fallback(
            &transport,
            quack_agent::VoiceProviderPreference::Auto,
            false
        ));

        // Changing ai-config.json LocalRealtime URL changes fingerprint and immediately clears
        // any active 300 s LocalRealtime cooldown during `resolve_voice_candidates`.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller = QuackApplianceController::from_config_with_override(&cfg, Some(runtime))
            .unwrap();
        let mut rt_ai = quack_agent::RuntimeAiConfig::default();
        rt_ai.local_realtime.enabled = true;
        rt_ai.local_realtime.use_shared_server = false;
        rt_ai.local_realtime.base_url = "http://192.0.2.10:8000".into();
        quack_agent::save_ai_config(dir.path(), &rt_ai).unwrap();
        let _ = controller.resolve_voice_candidates();
        {
            let mut cds = controller.voice_provider_cooldowns.lock().unwrap();
            cds.insert(
                quack_agent::VoiceProviderKind::LocalRealtime,
                Instant::now() + LOCAL_REALTIME_UNREACHABLE_COOLDOWN,
            );
        }
        // Same config keeps cooldown active.
        let _ = controller.resolve_voice_candidates();
        assert!(
            controller
                .voice_provider_cooldowns
                .lock()
                .unwrap()
                .contains_key(&quack_agent::VoiceProviderKind::LocalRealtime)
        );
        // Updating ai-config.json URL clears LocalRealtime cooldown immediately.
        rt_ai.local_realtime.base_url = "http://192.0.2.20:8000".into();
        quack_agent::save_ai_config(dir.path(), &rt_ai).unwrap();
        let _ = controller.resolve_voice_candidates();
        assert!(
            !controller
                .voice_provider_cooldowns
                .lock()
                .unwrap()
                .contains_key(&quack_agent::VoiceProviderKind::LocalRealtime)
        );

        // Updating saved local_server API key or api_key_env changes fingerprint and immediately
        // clears an active cooldown (e.g., recovering from a 401/403 LocalRealtime refusal).
        rt_ai.local_server.base_url = "http://192.0.2.20:8000".into();
        rt_ai.local_realtime.use_shared_server = true;
        quack_agent::save_ai_config(dir.path(), &rt_ai).unwrap();
        let _ = controller.resolve_voice_candidates();
        {
            let mut cds = controller.voice_provider_cooldowns.lock().unwrap();
            cds.insert(
                quack_agent::VoiceProviderKind::LocalRealtime,
                Instant::now() + LOCAL_REALTIME_UNREACHABLE_COOLDOWN,
            );
        }
        quack_agent::ai_auth_store::save_provider_credential(
            dir.path(),
            "local_server",
            quack_agent::ai_auth_store::StoredAuthCredential {
                credential: "local_fixed_key_test_1234".into(),
                refresh_token: None,
                source: "saved".into(),
                updated_at: 1_797_000_000,
                expires_at: None,
                account_id: None,
                residency: None,
                token_endpoint: None,
                owner_unit_id: Some("unit-test".into()),
            },
            Some("unit-test"),
        )
        .unwrap();
        let _ = controller.resolve_voice_candidates();
        assert!(
            !controller
                .voice_provider_cooldowns
                .lock()
                .unwrap()
                .contains_key(&quack_agent::VoiceProviderKind::LocalRealtime),
            "fixing local_server API key must clear LocalRealtime cooldown immediately"
        );
    }

    #[test]
    fn native_revision_deadline_anchors_to_last_input_transcript_timestamp() {
        let wait = Duration::from_millis(quack_agent::voice::spoken::REVISION_WAIT_MS);
        let t0 = tokio::time::Instant::now();

        // No prior InputTranscript timestamp -> full REVISION_WAIT_MS from now.
        assert_eq!(compute_native_revision_deadline(t0, None), Some(t0 + wait));

        // 150 ms elapsed since last word -> sleeps only the remaining 250 ms.
        let t_delegated = t0 + Duration::from_millis(150);
        let initial = compute_native_revision_deadline(t_delegated, Some(t0)).unwrap();
        assert_eq!(initial, t0 + wait);

        // Fresh InputTranscript delta arriving during the window slides the deadline forward,
        // bounded by 2 * REVISION_WAIT_MS from initial delegation.
        let cap = t_delegated + wait * 2;
        let t_correction = t_delegated + Duration::from_millis(200);
        let slid = slide_native_revision_deadline(initial, cap, t_correction);
        assert_eq!(slid, t_correction + wait);
        let t_late_delta = t_delegated + Duration::from_millis(700);
        assert_eq!(slide_native_revision_deadline(slid, cap, t_late_delta), cap);

        // >= REVISION_WAIT_MS already elapsed since last word -> zero extra wait (None).
        let t_late = t0 + wait + Duration::from_millis(25);
        assert_eq!(compute_native_revision_deadline(t_late, Some(t0)), None);

        // Non-NativeRequest delegated prefix (e.g. follow-up aside containing a revisable keyword)
        // resolves to Pending so `InputDelegated` must NOT arm revision state.
        let aside = "She put the timer on the table";
        assert!(quack_agent::voice::spoken::may_be_revised(aside));
        let aside_adm = quack_agent::voice::room::Admission::delegated_prefix(
            aside,
            &["en".to_string()],
            true,
            false,
        );
        assert_eq!(
            aside_adm,
            quack_agent::voice::room::Admission::Pending,
            "third-person follow-up aside must resolve to Pending, not NativeRequest"
        );
    }

    #[test]
    fn turn_reply_language_switches_between_hebrew_and_russian_and_relocalizes_sound_title() {
        let locale = quack_agent::state::LocaleConfig {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
            follow_spoken_language: true,
        };

        // Hebrew -> Russian (including BCP-47 region tags like `"ru-RU"` / `"he-IL"`) before
        // `InputTranscript` arrives (`heard == ""`) MUST switch immediately.
        let mut trl = TurnReplyLanguage::default();
        assert_eq!(
            trl.tool_language(&json!({"lang": "ru-RU"}), "", &locale, Some("he")).as_deref(),
            Some("ru")
        );

        // Russian -> Hebrew before `InputTranscript` arrives MUST switch immediately.
        let mut trl = TurnReplyLanguage::default();
        assert_eq!(
            trl.tool_language(&json!({"lang": "he-IL"}), "", &locale, Some("ru")).as_deref(),
            Some("he")
        );

        // Absent `args["lang"]` (e.g. `clock_now`/`timer`) in a multilingual household with
        // `heard == ""` must NOT force a stale prior-turn `session_lang` cue.
        let mut trl = TurnReplyLanguage::default();
        assert_eq!(
            trl.tool_language(&json!({}), "", &locale, Some("he")),
            None
        );

        // Model's default `"en"` guess before `heard` arrives still preserves prior Hebrew session.
        let mut trl = TurnReplyLanguage::default();
        assert_eq!(
            trl.tool_language(&json!({"lang": "en"}), "", &locale, Some("he")).as_deref(),
            Some("he")
        );

        // Once English `heard` arrives, script evidence switches cleanly back to `"en"`.
        assert_eq!(
            trl.tool_language(&json!({"lang": "en"}), "what time is it", &locale, Some("he"))
                .as_deref(),
            Some("en")
        );

        // `shape_tool_response_for_voice` must re-localize `presentation.title` from `titles`
        // when `reply_lang` switched late (e.g. Hebrew -> Russian).
        let raw = json!({
            "status": "playing",
            "reply_lang": "ru",
            "presentation": {
                "playing": true,
                "presentation_id": 7,
                "title": "כבשה",
                "titles": { "en": "Sheep", "he": "כבשה", "ru": "Овца" },
            }
        });
        let shaped = shape_tool_response_for_voice("sounds.play", raw);
        assert_eq!(shaped["presentation"]["title"], "Овца");
        assert!(shaped["presentation"].get("titles").is_none());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn parallel_canvas_show_and_media_stop_in_either_order_preserves_game_and_stops_music() {
        for canvas_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::config::Config::default();
            cfg.paths.state_dir = dir.path().display().to_string();
            let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
            let controller =
                QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

            // Simulate active Music receiver playback right before asking for Guess the Sound
            // (do NOT start ambient afterward, since ambient itself stops Music).
            controller.runtime().ctx.music.ingest_receiver_state(
                "spotify",
                quack_agent::music::MusicProviderKind::Spotify,
                "Spotify",
                "Yellow",
                "Coldplay",
                Some("Parachutes".to_string()),
                None,
                true,
                15_000,
                Some(269_000),
                15_000,
                quack_agent::music::ClockConfidence::Exact,
                None,
            );
            assert!(
                controller.runtime().ctx.music.now_playing().playing,
                "Music must still be actively playing right before voice dispatch"
            );

            let (core_tx, _core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = Arc::new(ScriptedResultVoiceSession::new());
            session.push_ok(VoiceEvent::SessionReady);
            // Exercise trailing same-utterance ASR extension (`"play guess"` -> `" the sound"`):
            // `[canvas.show, media.stop]` must still preserve Canvas even when ASR extends `heard`.
            session.push_ok(VoiceEvent::InputTranscript("play guess".into()));
            let show_ev = VoiceEvent::ToolCall {
                call_id: "c-show".into(),
                name: "canvas_show".into(),
                arguments: json!({ "pack_id": "builtin-guess-sound", "lang": "en" }),
            };
            let stop_ev = VoiceEvent::ToolCall {
                call_id: "c-stop".into(),
                name: "media_stop".into(),
                arguments: json!({}),
            };
            if canvas_first {
                session.push_ok(show_ev);
                session.push_ok(VoiceEvent::InputTranscript(" the sound".into()));
                session.push_ok(stop_ev);
            } else {
                session.push_ok(stop_ev);
                session.push_ok(VoiceEvent::InputTranscript(" the sound".into()));
                session.push_ok(show_ev);
            }
            controller.inject_qa_voice(session.clone());

            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.tool_response_count.load(Ordering::Acquire) < 2
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                session.tool_response_count.load(Ordering::Acquire),
                2,
                "canvas_first={canvas_first}: both tool calls must settle"
            );
            let snap = controller.runtime().ctx.canvas.snapshot();
            assert!(
                snap.active,
                "canvas_first={canvas_first}: Guess the Sound must stay open despite parallel media.stop and trailing ASR"
            );
            assert!(
                !controller.runtime().ctx.music.now_playing().playing,
                "canvas_first={canvas_first}: active Music playback must stop when Guess the Sound opens"
            );

            // A subsequent legitimate `"stop"` utterance BEFORE `TurnComplete` (even when the
            // provider omits a preceding `InputTranscriptComplete`) must still close Canvas cleanly
            // in BOTH launch orders.
            session.push_ok(VoiceEvent::InputSpeechStarted);
            session.push_ok(VoiceEvent::InputTranscript("stop".into()));
            session.push_ok(VoiceEvent::ToolCall {
                call_id: "c-stop-later".into(),
                name: "media_stop".into(),
                arguments: json!({}),
            });
            let close_deadline = Instant::now() + Duration::from_secs(3);
            while session.tool_response_count.load(Ordering::Acquire) < 3
                && Instant::now() < close_deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                session.tool_response_count.load(Ordering::Acquire),
                3,
                "canvas_first={canvas_first}: subsequent stop call must settle"
            );
            assert!(
                !controller.runtime().ctx.canvas.snapshot().active,
                "canvas_first={canvas_first}: subsequent user 'stop' without InputTranscriptComplete must close Canvas"
            );
            handle.cancel(&controller);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_audio_playing_clears_on_audio_drain_while_voice_speaking_stays_true_for_followup() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::OutputTranscript("Let's play!".into()));
        // 100 ms of 24 kHz mono PCM16.
        session.push_ok(VoiceEvent::AudioPcm24k(vec![12u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session.clone());

        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_audio_playing = false;
        while Instant::now() < deadline {
            if controller.is_voice_audio_playing() {
                saw_audio_playing = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_audio_playing,
            "voice_audio_playing must be true while TTS audio is live"
        );
        assert!(controller.is_voice_speaking());

        // Drain mixer frames so the short voice clip completes while the follow-up session stays open.
        let drain_deadline = Instant::now() + Duration::from_secs(3);
        while controller.is_voice_audio_playing() && Instant::now() < drain_deadline {
            let _ = player.render_frames(480, 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !controller.is_voice_audio_playing(),
            "voice_audio_playing must clear once TTS audio drains"
        );
        assert!(
            controller.is_voice_speaking(),
            "voice_speaking stays true while the follow-up voice session remains open"
        );

        // Server-initiated barge-in (`VoiceEvent::Interrupted`) during active TTS must also
        // clear `is_voice_audio_playing()` immediately without stalling follow-up game cues.
        session.push_ok(VoiceEvent::InputTranscript("tell me more".into()));
        session.push_ok(VoiceEvent::OutputTranscript("Second reply...".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![12u8; 48_000]));
        let speak2_deadline = Instant::now() + Duration::from_secs(3);
        while !controller.is_voice_audio_playing() && Instant::now() < speak2_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(controller.is_voice_audio_playing());
        session.push_ok(VoiceEvent::Interrupted);
        let int_deadline = Instant::now() + Duration::from_secs(3);
        while controller.is_voice_audio_playing() && Instant::now() < int_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !controller.is_voice_audio_playing(),
            "server-initiated Interrupted must clear voice_audio_playing immediately"
        );
        handle.cancel(&controller);
    }

    #[cfg(all(feature = "qa", feature = "fbdev"))]
    #[test]
    fn pre_tool_filler_speech_neither_suppresses_announcement_nor_authorizes_unannounced_sound() {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        std::fs::create_dir_all(packs_dir.join("cow")).unwrap();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([240, 200, 40, 255]))
            .save(packs_dir.join("cow/visual.png"))
            .unwrap();
        audio::wav::write_mono(&packs_dir.join("cow/cow-take-1.wav"), 24_000, &vec![1_200i16; 12_000])
            .unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let mut rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        rt_cfg.allow_media_fixtures = true;
        rt_cfg.packs_dir = Some(packs_dir);
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        // Part A: pre-tool filler ("Sure!") + sounds.play(cow) + real post-tool announcement ("Here's a cow.").
        // Real post-tool announcement MUST NOT be muted as a duplicate lead-in.
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("What sound does a cow make?".into()));
        session.push_ok(VoiceEvent::OutputTranscript("Sure!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![40u8; 9_600]));
        session.push_ok(VoiceEvent::ToolCall {
            call_id: "c_cow_1".into(),
            name: "sounds".into(),
            arguments: json!({"action": "play", "subject": "cow", "lang": "en"}),
        });
        controller.inject_qa_voice(session.clone());
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while session.tool_response_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            let _ = player.render_frames(480, 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session.tool_response_count.load(Ordering::Acquire), 1);
        session.push_ok(VoiceEvent::OutputTranscript("Here's a cow.".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![60u8; 9_600]));
        session.push_ok(VoiceEvent::TurnComplete);
        let wait_boundary = Instant::now() + Duration::from_secs(3);
        while controller.voice_sound_boundary.load(Ordering::Acquire) == 0
            && Instant::now() < wait_boundary
        {
            let _ = player.render_frames(480, 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        let trace_a = controller
            .runtime()
            .ctx
            .traces
            .snapshot(10)
            .recent_turns
            .into_iter()
            .find(|t| t.tools.iter().any(|x| x.tool == "sounds.play"))
            .expect("expected sounds.play trace");
        assert!(
            !trace_a.duplicate_leadin_suppressed,
            "pre-tool filler must NOT suppress the real post-tool announcement"
        );
        assert!(
            trace_a.audio_chunks_post_tool > 0,
            "real post-tool announcement audio must be played"
        );
        handle.cancel(&controller);
        controller.voice_sound_boundary.store(0, Ordering::Release);

        // Part B: pre-tool filler ("Sure!") + sounds.play(cow) + NO post-tool audio -> TurnComplete.
        // Pre-tool filler must NOT authorize releasing an unannounced recording!
        let player2 = audio::Player::headless(48_000);
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(ScriptedResultVoiceSession::new());
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::InputTranscript("What sound does a cow make?".into()));
        session2.push_ok(VoiceEvent::OutputTranscript("Sure!".into()));
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![40u8; 9_600]));
        session2.push_ok(VoiceEvent::ToolCall {
            call_id: "c_cow_2".into(),
            name: "sounds".into(),
            arguments: json!({"action": "play", "subject": "cow", "lang": "en"}),
        });
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(player2.clone(), core_tx2, ui_tx2, None)
            .unwrap();
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while session2.tool_response_count.load(Ordering::Acquire) == 0 && Instant::now() < deadline2 {
            let _ = player2.render_frames(480, 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(session2.tool_response_count.load(Ordering::Acquire), 1);
        session2.push_ok(VoiceEvent::TurnComplete);
        let settle = Instant::now() + Duration::from_secs(2);
        while Instant::now() < settle {
            let _ = player2.render_frames(480, 1);
            if controller
                .runtime()
                .ctx
                .traces
                .snapshot(10)
                .recent_turns
                .iter()
                .any(|t| t.error_kind.as_deref() == Some("sound_unannounced"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            controller.voice_sound_boundary.load(Ordering::Acquire),
            0,
            "pre-tool filler speech must never release an unannounced sound"
        );
        assert!(
            controller
                .runtime()
                .ctx
                .traces
                .snapshot(10)
                .recent_turns
                .iter()
                .any(|t| t.error_kind.as_deref() == Some("sound_unannounced")),
            "unannounced sound after pre-tool filler must withdraw with sound_unannounced"
        );
        handle2.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn input_transcript_revised_updates_caption_without_aborting_memory_playback() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            crate::quack_bridge::QuackApplianceController::from_config_with_override(
                &cfg,
                Some(rt_cfg),
            )
            .unwrap();
        let player = audio::Player::headless(48_000);
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(ScriptedResultVoiceSession::new());
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscriptComplete(Some("Play the dock".into())));
        // Same-item in-place revision arrives AFTER the first final and DURING assistant output.
        session.push_ok(VoiceEvent::OutputTranscript("Here is the duck!".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![40u8; 4_800]));
        session.push_ok(VoiceEvent::InputTranscriptRevised("Play the duck".into()));
        session.push_ok(VoiceEvent::AudioPcm24k(vec![40u8; 4_800]));
        session.push_ok(VoiceEvent::TurnComplete);
        controller.inject_qa_voice(session);
        let handle = controller
            .start_live_voice_turn(player.clone(), core_tx, ui_tx, None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut heard_updates = Vec::new();
        while Instant::now() < deadline {
            let _ = player.render_frames(480, 1);
            while let Ok(cmd) = ui_rx.try_recv() {
                if let crate::core::UiCommand::Dialogue {
                    update: crate::core::DialogueUpdate::Heard(text),
                    ..
                } = cmd
                {
                    heard_updates.push(text);
                }
            }
            if !controller.runtime().ctx.traces.recent(4).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            heard_updates.iter().any(|t| t == "Play the duck"),
            "InputTranscriptRevised must update live caption to revised text, got {heard_updates:?}"
        );
        let trace = controller
            .runtime()
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .next()
            .expect("expected completed TurnTrace");
        assert!(
            trace.first_audio_ms.is_some(),
            "InputTranscriptRevised must not abort active assistant playback"
        );
        handle.cancel(&controller);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn post_eos_deadline_cap_holds_under_repeated_resets_preserves_provider_budgets_and_suppressed_output_clears_it() {
        // 1. Pure cap & provider-budget invariants:
        //    Grok (8 s -> cap 11 s < 15 s), Codex (10 s -> cap 13 s), Modular (15..30 s -> cap 18..33 s).
        let base = tokio::time::Instant::now();
        {
            let (mut dl, mut cap) = (None, None);
            arm_or_slide_post_eos_deadline(&mut dl, &mut cap, base, Duration::from_secs(8), true);
            assert_eq!(dl, Some(base + Duration::from_secs(8)));
            assert_eq!(cap, Some(base + Duration::from_secs(11)));
            // Repeated finals / EOS resets clamp at base + 11 s.
            for secs in [5u64, 9, 10, 12] {
                arm_or_slide_post_eos_deadline(
                    &mut dl,
                    &mut cap,
                    base + Duration::from_secs(secs),
                    Duration::from_secs(8),
                    true,
                );
                assert_eq!(dl, Some(base + Duration::from_secs(11)));
            }
        }
        for (provider_timeout, expected_cap) in [
            (Duration::from_secs(10), Duration::from_secs(13)), // Codex
            (Duration::from_secs(15), Duration::from_secs(18)), // Modular min
            (Duration::from_secs(30), Duration::from_secs(33)), // Modular max
        ] {
            let (mut dl, mut cap) = (None, None);
            arm_or_slide_post_eos_deadline(&mut dl, &mut cap, base, provider_timeout, true);
            assert_eq!(dl, Some(base + provider_timeout));
            assert_eq!(cap, Some(base + expected_cap));
        }
        // Empty turn arms at 5 s (capped by provider_timeout) and extends to cap if words arrive.
        {
            let (mut dl, mut cap) = (None, None);
            arm_or_slide_post_eos_deadline(&mut dl, &mut cap, base, Duration::from_secs(8), false);
            assert_eq!(dl, Some(base + Duration::from_secs(5)));
            assert_eq!(cap, Some(base + Duration::from_secs(11)));
            arm_or_slide_post_eos_deadline(
                &mut dl,
                &mut cap,
                base + Duration::from_secs(2),
                Duration::from_secs(8),
                true,
            );
            assert_eq!(dl, Some(base + Duration::from_secs(10)));
            arm_or_slide_post_eos_deadline(
                &mut dl,
                &mut cap,
                base + Duration::from_secs(7),
                Duration::from_secs(8),
                true,
            );
            assert_eq!(dl, Some(base + Duration::from_secs(11)));
        }
        {
            let (mut dl, mut cap) = (None, None);
            arm_or_slide_post_eos_deadline(
                &mut dl,
                &mut cap,
                base,
                Duration::from_millis(200),
                false,
            );
            assert_eq!(
                dl,
                Some(base + Duration::from_millis(200)),
                "empty timeout must never lengthen shorter provider timeouts"
            );
        }

        // 2. Live loop: repeated InputTranscript/InputTranscriptComplete/InputSpeechEnded resets
        //    cannot push post_eos_response_deadline past `timeout + 3 s`.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let session = Arc::new(
            ScriptedResultVoiceSession::new().with_post_eos_timeout(Duration::from_millis(150)),
        );
        session.push_ok(VoiceEvent::SessionReady);
        session.push_ok(VoiceEvent::InputTranscript("hello".into()));
        session.push_ok(VoiceEvent::InputSpeechEnded);
        controller.inject_qa_voice(session.clone());
        let _handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let stop_spam = Arc::new(AtomicBool::new(false));
        let stop_spam_bg = Arc::clone(&stop_spam);
        let spam_session = Arc::clone(&session);
        let spammer = std::thread::spawn(move || {
            let mut n = 0usize;
            while !stop_spam_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(75));
                n += 1;
                if n % 2 == 0 {
                    spam_session.push_ok(VoiceEvent::InputTranscriptComplete(Some(format!(
                        "hello {n}"
                    ))));
                } else {
                    spam_session.push_ok(VoiceEvent::InputSpeechEnded);
                }
            }
        });

        let started = Instant::now();
        let mut done_ok = None;
        let wait_deadline = started + Duration::from_secs(6);
        while Instant::now() < wait_deadline && done_ok.is_none() {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx.recv_timeout(Duration::from_millis(50))
            {
                done_ok = Some(ok);
            }
        }
        stop_spam.store(true, Ordering::Release);
        let _ = spammer.join();

        assert_eq!(done_ok, Some(false), "capped post-EOS timeout must fire despite repeated resets");
        assert!(
            started.elapsed() >= Duration::from_millis(2_900),
            "cap should allow timeout + 3 s headroom before firing (elapsed={:?})",
            started.elapsed()
        );
        let trace = controller
            .runtime
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .next()
            .expect("expected post_eos_timeout trace");
        assert_eq!(trace.error_kind.as_deref(), Some("post_eos_timeout"));

        // 3. Muted/suppressed output (meta-ASR suppressed audio & blank output caption) clears
        //    post_eos_response_deadline immediately and NEVER triggers post_eos_timeout.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let session2 = Arc::new(
            ScriptedResultVoiceSession::new().with_post_eos_timeout(Duration::from_millis(120)),
        );
        session2.mark_transport_meta_asr_only();
        session2.push_ok(VoiceEvent::SessionReady);
        session2.push_ok(VoiceEvent::InputTranscript("hello".into()));
        session2.push_ok(VoiceEvent::InputSpeechEnded);
        // Suppressed AudioPcm24k (opening_guard drops it due to meta-ASR flag) + blank caption.
        session2.push_ok(VoiceEvent::AudioPcm24k(vec![12u8; 4_800]));
        session2.push_ok(VoiceEvent::OutputTranscript("   ".into()));
        controller.inject_qa_voice(session2.clone());
        let handle2 = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();

        // Wait well past 120 ms timeout; turn must remain open with zero post_eos_timeout.
        let wait_quiet = Instant::now() + Duration::from_millis(350);
        while Instant::now() < wait_quiet {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx2.recv_timeout(Duration::from_millis(25))
            {
                panic!("suppressed output must clear post_eos_response_deadline (done ok={ok})");
            }
        }
        session2.push_ok(VoiceEvent::TurnComplete);
        std::thread::sleep(Duration::from_millis(60));
        handle2.cancel(&controller);
        let suppressed_trace = controller
            .runtime
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .find(|t| t.turn_id == handle2.turn_id())
            .expect("expected trace for suppressed turn");
        assert_ne!(
            suppressed_trace.error_kind.as_deref(),
            Some("post_eos_timeout"),
            "deliberately suppressed output must never fire post_eos_timeout"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn empty_post_eos_timeout_closes_quietly_at_5s_and_snapshot_only_turn_still_errors() {
        // 1. Empty-input post-EOS timeout closes quietly at 5 s (not 8 s) with zero chime
        //    (`QuackVoiceDone { ok: true }`), zero error_kind, zero cooldown, zero RejectedFp.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        controller
            .runtime
            .ctx
            .sessions
            .set_resume_token("keep-on-empty-post-eos");

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let empty_session = Arc::new(ScriptedResultVoiceSession::new()); // default 8 s timeout
        empty_session.push_ok(VoiceEvent::SessionReady);
        empty_session.push_ok(VoiceEvent::InputSpeechEnded);
        controller.inject_qa_voice(empty_session);
        let started = Instant::now();
        let empty_handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let mut done_ok = None;
        let deadline = started + Duration::from_secs(7);
        while Instant::now() < deadline && done_ok.is_none() {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx.recv_timeout(Duration::from_millis(50))
            {
                done_ok = Some(ok);
            }
        }
        let elapsed = started.elapsed();
        assert_eq!(
            done_ok,
            Some(true),
            "empty post-EOS timeout must close quietly (ok=true, zero error chime)"
        );
        assert!(
            elapsed >= Duration::from_millis(4_800) && elapsed < Duration::from_secs(7),
            "empty post-EOS timeout must close around 5 s, not 8 s (elapsed={elapsed:?})"
        );
        let empty_trace = controller
            .runtime
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .find(|t| t.turn_id == empty_handle.turn_id())
            .expect("expected trace for empty post-EOS close");
        assert_eq!(empty_trace.status, "idle_timeout");
        assert_eq!(empty_trace.error_kind, None);
        assert_eq!(
            empty_trace.wake_feedback, None,
            "empty post-EOS close must NOT falsely record RejectedFp"
        );
        assert_eq!(empty_handle.wake_outcome(), 0);
        assert!(
            controller.voice_provider_cooldowns.lock().unwrap().is_empty(),
            "empty post-EOS close must NOT trigger provider cooldown"
        );
        assert_eq!(
            controller.runtime.ctx.sessions.resume_token().as_deref(),
            Some("keep-on-empty-post-eos"),
            "empty post-EOS close must preserve ResumeToken"
        );

        // 2. Snapshot-only turn (visible words via InputTranscriptSnapshot, no delta/final)
        //    is NEVER treated as empty and STILL errors normally with post_eos_timeout + cooldown.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let snap_session = Arc::new(
            ScriptedResultVoiceSession::new().with_post_eos_timeout(Duration::from_millis(200)),
        );
        snap_session.push_ok(VoiceEvent::SessionReady);
        snap_session.push_ok(VoiceEvent::InputTranscriptSnapshot(
            "What is the weather?".into(),
        ));
        snap_session.push_ok(VoiceEvent::InputSpeechEnded);
        controller.inject_qa_voice(snap_session);
        let snap_handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();

        let mut snap_done_ok = None;
        let snap_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < snap_deadline && snap_done_ok.is_none() {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx2.recv_timeout(Duration::from_millis(25))
            {
                snap_done_ok = Some(ok);
            }
        }
        assert_eq!(
            snap_done_ok,
            Some(false),
            "snapshot-only turn with visible words must still fail on post_eos_timeout"
        );
        let snap_trace = controller
            .runtime
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .find(|t| t.turn_id == snap_handle.turn_id())
            .expect("expected trace for snapshot-only post-EOS timeout");
        assert_eq!(snap_trace.status, "error");
        assert_eq!(snap_trace.error_kind.as_deref(), Some("post_eos_timeout"));
        assert_eq!(
            QuackApplianceController::post_connect_failure_cooldown(
                snap_trace.error_kind.as_deref(),
                true,
            ),
            Some(Duration::from_secs(60)),
            "snapshot-only post_eos_timeout must keep normal 60 s cooldown"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn modular_transcribes_after_speech_end_keeps_full_budget_and_errors_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();

        // 1. A post-EOS-transcribing provider (Modular) with a 7 s budget must stay open past
        //    the 5 s empty-EOS threshold while STT is still running, then succeed when words land.
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let slow_stt = Arc::new(
            ScriptedResultVoiceSession::new()
                .with_post_eos_timeout(Duration::from_secs(7))
                .with_transcribes_after_speech_end(),
        );
        slow_stt.push_ok(VoiceEvent::SessionReady);
        slow_stt.push_ok(VoiceEvent::InputSpeechEnded);
        controller.inject_qa_voice(slow_stt.clone());
        let handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
            .unwrap();

        let started = Instant::now();
        let slow_stt_bg = slow_stt.clone();
        let stt_reply = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5_300));
            slow_stt_bg.push_ok(VoiceEvent::InputTranscriptComplete(Some(
                "What time is it?".into(),
            )));
            slow_stt_bg.push_ok(VoiceEvent::OutputTranscript("It is noon.".into()));
            slow_stt_bg.push_ok(VoiceEvent::TurnComplete);
        });

        let wait_deadline = started + Duration::from_secs(7);
        while Instant::now() < wait_deadline && handle.completed_confirmed_turns() == 0 {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx.recv_timeout(Duration::from_millis(50))
            {
                panic!(
                    "transcribes_after_speech_end session closed prematurely at {:?} (ok={ok})",
                    started.elapsed()
                );
            }
        }
        stt_reply.join().unwrap();
        assert_eq!(
            handle.completed_confirmed_turns(),
            1,
            "slow STT reply at 5.3 s must complete normally without 5 s empty-EOS close"
        );
        handle.cancel(&controller);

        // 2. When a post-EOS-transcribing provider actually exceeds its full timeout with zero
        //    transcript, it must surface post_eos_timeout (error + failover cooldown), never ok=true.
        let (core_tx2, core_rx2) = std::sync::mpsc::channel();
        let (ui_tx2, _ui_rx2) = std::sync::mpsc::channel();
        let hung_stt = Arc::new(
            ScriptedResultVoiceSession::new()
                .with_post_eos_timeout(Duration::from_millis(200))
                .with_transcribes_after_speech_end(),
        );
        hung_stt.push_ok(VoiceEvent::SessionReady);
        hung_stt.push_ok(VoiceEvent::InputSpeechEnded);
        controller.inject_qa_voice(hung_stt);
        let hung_handle = controller
            .start_live_voice_turn(audio::Player::headless(48_000), core_tx2, ui_tx2, None)
            .unwrap();

        let mut hung_ok = None;
        let hung_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < hung_deadline && hung_ok.is_none() {
            if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                core_rx2.recv_timeout(Duration::from_millis(25))
            {
                hung_ok = Some(ok);
            }
        }
        assert_eq!(
            hung_ok,
            Some(false),
            "hung transcribes_after_speech_end session must fail with error"
        );
        let hung_trace = controller
            .runtime
            .ctx
            .traces
            .recent(4)
            .into_iter()
            .find(|t| t.turn_id == hung_handle.turn_id())
            .expect("expected trace for hung Modular post-EOS timeout");
        assert_eq!(hung_trace.status, "error");
        assert_eq!(hung_trace.error_kind.as_deref(), Some("post_eos_timeout"));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wedged_resumed_session_recovers_after_empty_post_eos_timeout_for_interrupt_and_resume_unavailable() {
        for (label, evidence) in [
            ("spurious_interrupt", VoiceEvent::Interrupted),
            ("resume_unavailable", VoiceEvent::ResumeUnavailable),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::config::Config::default();
            cfg.paths.state_dir = dir.path().display().to_string();
            let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
            let controller =
                QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
            controller
                .runtime()
                .ctx
                .sessions
                .set_resume_token("wedged-empty-eos-token");

            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
            let session = Arc::new(
                ScriptedResultVoiceSession::new()
                    .with_post_eos_timeout(Duration::from_millis(200)),
            );
            session.push_ok(VoiceEvent::SessionReady);
            session.push_ok(evidence);
            session.push_ok(VoiceEvent::InputSpeechEnded);
            controller.inject_qa_voice(session);

            let handle = controller
                .start_live_voice_turn(audio::Player::headless(48_000), core_tx, ui_tx, None)
                .unwrap();
            let mut done_ok = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && done_ok.is_none() {
                if let Ok(CoreEvent::QuackVoiceDone { ok, .. }) =
                    core_rx.recv_timeout(Duration::from_millis(25))
                {
                    done_ok = Some(ok);
                }
            }
            assert_eq!(
                done_ok,
                Some(false),
                "{label}: wedged resumed session must fail rather than quietly closing"
            );
            assert!(
                handle.wedged_resume_detected(),
                "{label}: wedged resumed session must trigger auto-recovery"
            );
            assert!(
                controller.runtime().ctx.sessions.resume_token().is_none(),
                "{label}: wedged resumed session must clear the bad resume token"
            );
        }
    }

    #[cfg(feature = "qa")]
    mod household_replay {
        include!("voice/household_replay.rs");
    }

    #[cfg(feature = "qa")]
    mod game_stage_tests {
        include!("voice/game_stage_tests.rs");
    }
}
