// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Single-owner full-duplex voice & media turn state machine (`DuplexTurnController`).
//!
//! Replaces scattered per-phase booleans in `Core` with an explicit typed state machine,
//! monotonic `epoch` fencing, calm bounded follow-up windows, and AEC3-gated local neural-VAD
//! barge-in decisions across both `Speaking` (Gemini TTS) and `MediaPlaying` (Sound Packs).

use std::time::{Duration, Instant};

use crate::state::HomeEntity;

/// Portable media source identifier (mirrors `audio::SourceId` on Linux appliances and
/// `AVAudioPlayerNode` stream IDs on iOS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaSourceId(pub u64);

/// Portable per-frame neural-VAD signal fed into [`DuplexTurnController::on_vad_frame`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuplexVadUpdate {
    /// Peak raw neural speech probability (`0.0..=1.0`) across the processed chunk(s).
    pub peak_prob: f32,
    /// Smoothed voice activity indicator (including trailing hangover).
    pub voice_active: bool,
    /// Current sustained voiced speech streak in milliseconds.
    pub sustained_speech_ms: u32,
    /// True when sustained near/mid-field voice meets both barge-in duration and RMS gates.
    pub barge_in_triggered: bool,
    /// True when sustained voice meets the follow-up speech extension duration gate.
    pub followup_speech_triggered: bool,
}
use serde_json::Value;

/// Action-aware turn closure decision evaluated when a voice turn finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnClosurePolicy {
    /// Terminal utility action completed cleanly: close mic uplink / end active turn while
    /// preserving `ResumeToken` so the next wake word resumes warm.
    CloseMicPreserveSession,
    /// Conversational Q&A, read-only query, confirmation prompt, cache miss, active Sound Pack,
    /// or error: keep the bounded follow-up window open.
    KeepBoundedFollowUp,
}

/// Ack behavior evaluated after voice tool execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAckMode {
    /// Spoken Gemini reply (+ normal follow-up window if applicable).
    Spoken,
    /// Soft local earcon (`cues.success`) without spoken TTS.
    ChimeOnly,
    /// 0 ms completely silent execution (media transport/start or stop — audio itself is feedback).
    Silent,
}

/// Deterministic summary of one tool execution inside a voice turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolTurnOutcome {
    pub canonical_tool: String,
    pub ok: bool,
    pub needs_confirmation: bool,
    pub cache_miss: bool,
    pub sound_started: bool,
    pub silent_media_started: bool,
    pub read_only_action: bool,
    /// Successful board or Stage-Led game display action yields the hot mic cleanly.
    pub terminal_display_action: bool,
    pub target_entity_id: Option<String>,
    pub observed_area_name: Option<String>,
    pub settings_keys: Vec<String>,
}

/// Home Assistant accepted the command but has not reported the new state yet.
pub fn waiting_for_device(output: &Value) -> bool {
    output["status"] == "pending_confirmation" || output["pending_confirmation"] == true
}

pub fn receipt_needs_confirmation(output: &Value) -> bool {
    output["status"] == "confirmation_required" || output["ask_parent"].is_string() || waiting_for_device(output)
}

/// A successful lookup can still require an AirPlay handoff. Only the player's
/// dispatch can authorize a silent acknowledgement and close the microphone.
pub fn music_play_started(output: &Value) -> bool {
    output["dispatch"]["started"] == true
        && output["ok"] != false
        && output["superseded"] != true
        && !matches!(
            output["status"].as_str(),
            Some("superseded" | "cancelled" | "not_started" | "cache_miss" | "error")
        )
        && !receipt_needs_confirmation(output)
}

/// Only a YouTube play receipt that actually started playback can silence the turn
/// and supersede earlier search/lookup calls in the same turn.
pub fn youtube_play_started(output: &Value) -> bool {
    output["ok"] != false
        && output["superseded"] != true
        && !matches!(
            output["status"].as_str(),
            Some("superseded" | "cancelled" | "not_started" | "cache_miss" | "error")
        )
        && !receipt_needs_confirmation(output)
}

impl ToolTurnOutcome {
    /// Construct a `ToolTurnOutcome` from canonical tool name, arguments, and invocation output.
    pub fn from_invocation(
        canonical_tool: &str,
        args: &Value,
        ok: bool,
        output: &Value,
        sound_started: bool,
    ) -> Self {
        let needs_confirmation = receipt_needs_confirmation(output);
        let cache_miss = output.get("status").and_then(Value::as_str) == Some("cache_miss");
        let silent_media_started = match canonical_tool {
            "music.play" => ok && music_play_started(output),
            "youtube.play" => ok && youtube_play_started(output),
            _ => false,
        };
        let read_only_action = canonical_tool == "speaker.volume"
            && args.get("action").and_then(Value::as_str) == Some("status");
        let stage_led = |v: &Value| {
            matches!(v["session"]["template_kind"].as_str().or(v["template_kind"].as_str()),
                Some("board" | "choice_quiz" | "memory_grid" | "spotlight_story"))
                || matches!(v["session"]["tier"].as_str().or(v["tier"].as_str()), Some("creative_html"))
        };
        let terminal_display_action = match canonical_tool {
            "sounds.answer_request" => ok,
            "canvas.close" => output["was_active"] == true,
            "canvas.show" | "canvas.interact" => !matches!(output["status"].as_str(), Some("stale_round" | "error"))
                && (stage_led(output) || (canonical_tool == "canvas.show"
                    && (matches!(args["template_kind"].as_str(), Some("board" | "choice_quiz" | "memory_grid" | "spotlight_story"))
                        || args["tier"] == "creative"))),
            "screen.act" => output["status"] == "done" && (output["result"]["closed"]["was_active"] == true || stage_led(&output["result"])),
            _ => false,
        };
        let target_entity_id = match canonical_tool {
            "home.set" => args.get("entity_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            "home.scene" => args.get("scene_id").or_else(|| args.get("entity_id")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            _ => None,
        };
        let observed_area_name = output
            .pointer("/observed/attributes/area_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let settings_keys = if canonical_tool == "settings.patch" {
            args.as_object()
                .map(|m| m.keys().filter(|k| *k != "expected_revision").cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Self {
            canonical_tool: canonical_tool.to_string(),
            ok,
            needs_confirmation,
            cache_miss,
            sound_started,
            silent_media_started,
            read_only_action,
            terminal_display_action,
            target_entity_id,
            observed_area_name,
            settings_keys,
        }
    }
}

fn is_terminal_utility_action(canonical_tool: &str, read_only_action: bool) -> bool {
    if read_only_action {
        return false;
    }
    matches!(
        canonical_tool,
        "home.set"
            | "home.scene"
            | "timer.set"
            | "timer.pause"
            | "timer.resume"
            | "timer.add_secs"
            | "timer.cancel"
            | "alarm.set"
            | "alarm.toggle"
            | "alarm.cancel"
            | "settings.patch"
            | "speaker.volume"
            | "focus.set"
            | "music.control"
            | "media.stop"
            | "app.open"
            | "youtube.control"
    )
}

fn is_started_media_playback(o: &ToolTurnOutcome) -> bool {
    o.ok
        && !o.needs_confirmation
        && !o.cache_miss
        && !o.sound_started
        && !o.read_only_action
        && o.silent_media_started
        && matches!(o.canonical_tool.as_str(), "music.play" | "youtube.play")
}

/// Same-family media discovery calls or earlier unstarted/failed play attempts
/// that are superseded once a later `music.play` or `youtube.play` actually starts
/// playback in the same turn (for example `youtube.search` -> `youtube.play`).
/// Cross-family calls (such as `youtube.search` paired with `music.play`) are
/// never absorbed so independent searches or failures still get a spoken answer.
fn is_preceding_media_lookup_or_retry(o: &ToolTurnOutcome, started_tool: &str) -> bool {
    if o.needs_confirmation || o.sound_started {
        return false;
    }
    match started_tool {
        "youtube.play" => match o.canonical_tool.as_str() {
            "youtube.search" | "youtube.open" => true,
            "youtube.play" => !is_started_media_playback(o),
            _ => false,
        },
        "music.play" => match o.canonical_tool.as_str() {
            "music.search" | "music.providers" | "music.status" => true,
            "music.play" => !is_started_media_playback(o),
            _ => false,
        },
        _ => false,
    }
}

fn effective_turn_outcomes(tool_outcomes: &[ToolTurnOutcome]) -> Vec<&ToolTurnOutcome> {
    let Some(last_media_start) = tool_outcomes.iter().rposition(is_started_media_playback) else {
        return tool_outcomes.iter().collect();
    };
    let started_tool = tool_outcomes[last_media_start].canonical_tool.as_str();
    tool_outcomes
        .iter()
        .enumerate()
        .filter(|(idx, o)| {
            *idx >= last_media_start || !is_preceding_media_lookup_or_retry(o, started_tool)
        })
        .map(|(_, o)| o)
        .collect()
}

/// Classify whether a completed voice turn should close the mic while preserving `ResumeToken`
/// (`CloseMicPreserveSession`) or keep a bounded follow-up window (`KeepBoundedFollowUp`).
pub fn classify_turn_closure(tool_outcomes: &[ToolTurnOutcome]) -> TurnClosurePolicy {
    let effective = effective_turn_outcomes(tool_outcomes);
    if effective.is_empty() {
        return TurnClosurePolicy::KeepBoundedFollowUp;
    }
    let all_terminal_clean = effective.iter().all(|o| {
        o.ok
            && !o.needs_confirmation
            && !o.cache_miss
            && !o.sound_started
            && (o.terminal_display_action
                || o.silent_media_started
                || is_terminal_utility_action(&o.canonical_tool, o.read_only_action))
    });
    if all_terminal_clean {
        TurnClosurePolicy::CloseMicPreserveSession
    } else {
        TurnClosurePolicy::KeepBoundedFollowUp
    }
}

fn is_chime_eligible_home_entity(canonical_tool: &str, entity_id: &str) -> bool {
    let domain = entity_id.split('.').next().unwrap_or("");
    match canonical_tool {
        "home.set" => matches!(domain, "light" | "switch" | "fan" | "media_player"),
        "home.scene" => matches!(
            domain,
            "scene" | "light" | "switch" | "fan" | "media_player"
        ),
        _ => false,
    }
}

fn is_chime_only_outcome(room: &str, o: &ToolTurnOutcome, home_cache: &[HomeEntity]) -> bool {
    if !o.ok || o.needs_confirmation || o.cache_miss || o.sound_started || o.read_only_action {
        return false;
    }
    match o.canonical_tool.as_str() {
        "settings.patch" => {
            !o.settings_keys.is_empty()
                && o.settings_keys.iter().all(|k| {
                    matches!(
                        k.as_str(),
                        "volume" | "brightness" | "focus_mode" | "night_mode"
                    )
                })
        }
        "speaker.volume" | "focus.set" => true,
        "home.set" | "home.scene" => {
            if room.is_empty() {
                return false;
            }
            let Some(eid) = o.target_entity_id.as_deref() else {
                return false;
            };
            if !is_chime_eligible_home_entity(&o.canonical_tool, eid) {
                return false;
            }
            let area = home_cache
                .iter()
                .find(|ent| ent.entity_id == eid)
                .and_then(|ent| ent.attributes.get("area_name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(o.observed_area_name.as_deref());
            area.is_some_and(|a| a.eq_ignore_ascii_case(room))
        }
        _ => false,
    }
}

/// Visual chip hold duration for `VoiceAckMode::Silent` media confirmations (`1.8 s`).
pub const SILENT_ACK_PILL_TTL: Duration = Duration::from_millis(1800);

fn is_silent_media_outcome_for_media(o: &ToolTurnOutcome, media_playing: bool) -> bool {
    if !o.ok || o.needs_confirmation || o.cache_miss || o.sound_started || o.read_only_action {
        return false;
    }
    match o.canonical_tool.as_str() {
        "music.control" | "media.stop" | "youtube.control" => true,
        "music.play" | "youtube.play" => o.silent_media_started,
        "speaker.volume" => media_playing,
        _ => false,
    }
}

/// Returns `true` when every tool in the turn succeeded without confirmation/error/sound and is
/// either:
/// - a local device setting (`settings.patch` for `volume`/`brightness`/`focus_mode`/`night_mode`,
///   `speaker.volume` mutation, or `focus.set`) — eligible even when `device_room` is empty, or
/// - when `device_room` is non-empty, a same-room `home.set` / `home.scene` targeting `light.*`,
///   `switch.*`, `fan.*`, `media_player.*` (or `scene.*` for `home.scene`) whose cached HA
///   `area_name` matches `device_room` case-insensitively.
pub fn should_chime_only_ack(
    device_room: &str,
    tool_outcomes: &[ToolTurnOutcome],
    home_cache: &[HomeEntity],
) -> bool {
    if tool_outcomes.is_empty() {
        return false;
    }
    let room = device_room.trim();
    tool_outcomes
        .iter()
        .all(|o| is_chime_only_outcome(room, o, home_cache))
}

/// Deterministic post-tool voice acknowledgement policy (`Silent` for clean media transport/play
/// start, `ChimeOnly` for same-room HA/settings controls, `Spoken` otherwise).
pub fn classify_voice_ack(
    device_room: &str,
    tool_outcomes: &[ToolTurnOutcome],
    home_cache: &[HomeEntity],
) -> VoiceAckMode {
    classify_voice_ack_for_media(device_room, tool_outcomes, home_cache, false)
}

/// Media-aware post-tool voice acknowledgement policy: when external/active media is playing,
/// clean `speaker.volume` adjustments also classify as `VoiceAckMode::Silent` so a chime never
/// interrupts active playback.
pub fn classify_voice_ack_for_media(
    device_room: &str,
    tool_outcomes: &[ToolTurnOutcome],
    home_cache: &[HomeEntity],
    media_playing: bool,
) -> VoiceAckMode {
    let effective = effective_turn_outcomes(tool_outcomes);
    if effective.is_empty() {
        return VoiceAckMode::Spoken;
    }
    if effective
        .iter()
        .all(|o| is_silent_media_outcome_for_media(o, media_playing))
    {
        return VoiceAckMode::Silent;
    }
    let room = device_room.trim();
    if effective.iter().all(|o| {
        is_silent_media_outcome_for_media(o, media_playing)
            || is_chime_only_outcome(room, o, home_cache)
    }) {
        VoiceAckMode::ChimeOnly
    } else {
        VoiceAckMode::Spoken
    }
}

/// Initial unconfirmed listening ceiling right after wake-word or Talk button activation
/// before any provider `InputTranscript` arrives (prevents noisy rooms from locking the UI in
/// `Listening` for 45 s when server VAD never fires).
pub const INITIAL_LISTEN_TIMEOUT: Duration = Duration::from_secs(12);

/// Sliding extension granted on confirmed provider `InputTranscript` during initial `Listening`
/// (`followup == false`), capped at [`INITIAL_LISTEN_MAX`] from turn start.
pub const INITIAL_LISTEN_EXTEND: Duration = Duration::from_secs(12);

/// Hard upper bound on initial interactive `Listening` (`followup == false`) even with active
/// provider `InputTranscript` activity.
pub const INITIAL_LISTEN_MAX: Duration = Duration::from_secs(30);

/// Quiet dead-air retract window after an initial hands-free `VoiceTrigger::Wake` when zero
/// sustained human speech frames arrive (cancels on `>= 260 ms` speech onset or transcript).
pub const WAKE_NO_SPEECH_TIMEOUT: Duration = Duration::from_millis(4_500);

/// False-interruption dead-air retract window after a `Speaking` or `MediaPlaying` barge-in
/// (`LocalBargeInSpeaking` / `on_interrupted` / `on_media_barge_in`) when zero sustained human
/// speech (`>= 260 ms`) or provider `InputTranscript` arrives (matches LiveKit
/// `false_interruption_timeout` with headroom for multi-turn Sounds sessions so accidental bumps
/// retract calmly instead of hanging 12–45 s).
pub const BARGE_IN_NO_SPEECH_TIMEOUT: Duration = Duration::from_millis(6_000);

/// Sustained neural-VAD speech streak (ms) that clears [`WAKE_NO_SPEECH_TIMEOUT`] during initial
/// wake-triggered `Listening` and [`BARGE_IN_NO_SPEECH_TIMEOUT`] after barge-in, promoting the
/// session to the unconfirmed ceiling (matching [`FOLLOWUP_SPEECH_CONFIRM_MS`] so `< 260 ms`
/// clinks/coughs never promote).
pub const WAKE_SPEECH_CONFIRM_MS: u32 = 260;

/// Sustained neural-VAD speech streak (ms) required to confirm a post-Sound-Pack follow-up
/// (`media_origin = true`): aligned to exact `8 × 32 ms` Silero windows (`256 ms`) so 8-window
/// adult commands confirm without a 9th window while blocking `< 256 ms` baby grunts / clinks.
pub const FOLLOWUP_SPEECH_CONFIRM_MS: u32 = 256;

/// Sustained neural-VAD speech streak (ms) required to confirm a conversational follow-up
/// utterance (`media_origin = false`), letting crisp 1-syllable adult commands (`"Stop."`,
/// `"Стоп."`, `"Yes."`, ~112 ms voiced vowel nucleus) confirm cleanly while rejecting brief
/// `< 96 ms` clicks/taps and keeping `media_origin = true` baby-grunt protection at `260 ms`.
pub const CONVERSATION_FOLLOWUP_SPEECH_CONFIRM_MS: u32 = 96;

/// Single bounded completion grace granted ONCE when genuine `>= 260 ms` human speech is
/// confirmed near the end of a brief post-Sound-Pack follow-up window (`media_origin = true`).
pub const MEDIA_SPEECH_CONFIRM_GRACE: Duration = Duration::from_millis(3_500);

/// Timing and grace-window policy for follow-up listening and local neural-VAD barge-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowupPolicy {
    /// Calm base follow-up window after a conversational spoken reply finishes (`media_origin = false`).
    pub conversation_base: Duration,
    /// Sliding extension granted on confirmed speech during a conversational follow-up window.
    pub conversation_extend: Duration,
    /// Hard upper bound on a conversational follow-up window from its start.
    pub conversation_max: Duration,
    /// Brief non-ambient-extending follow-up window after a Sound Pack completes (`media_origin = true`).
    pub media_base: Duration,
    /// Tight extension allowed ONLY on confirmed `QuackVoiceUserActivity` (live Gemini speech)
    /// when the user is already mid-sentence right after a Sound Pack ends.
    pub media_extend: Duration,
    /// Hard upper bound on a post-Sound-Pack follow-up window.
    pub media_max: Duration,
    /// TTS onset grace window before arming local neural-VAD barge-in during `Speaking`
    /// so WebRTC AEC3 settles on speaker onset transients.
    pub speaking_barge_in_grace: Duration,
    /// Sound Pack onset grace window before arming local neural-VAD barge-in during `MediaPlaying`
    /// so WebRTC AEC3 settles on loud animal/vehicle onset transients.
    pub media_barge_in_grace: Duration,
    /// Post-Sound-Pack acoustic reverb tail mute after `AudioEvent::Finished` before reopening
    /// Gemini mic uplink, preventing decaying hardware-FIFO / room reverb tails from leaking as
    /// spurious 1-syllable follow-up ASR ("Ja.", "Sí.").
    pub media_tail_mute: Duration,
}

impl Default for FollowupPolicy {
    fn default() -> Self {
        Self {
            conversation_base: Duration::from_secs(7),
            conversation_extend: Duration::from_secs(5),
            conversation_max: Duration::from_secs(20),
            media_base: Duration::from_secs(9),
            media_extend: Duration::from_millis(3_500),
            media_max: Duration::from_secs(14),
            // WHY: 5/12 live self-barge-ins fired at fa+474..575 ms, before AEC3 converged on TTS
            // onset; 650 ms clears that band while a deliberate "stop" still lands sub-second.
            speaking_barge_in_grace: Duration::from_millis(650),
            // WHY: Match TTS speaking barge-in grace (650 ms) so WebRTC AEC3 converges on harsh
            // high-THD Sound Pack animal/vehicle onsets before arming local barge-in.
            media_barge_in_grace: Duration::from_millis(650),
            // After 420 ms of FIFO/reverb mute, buffer the onset of a quick "again"
            // (often 450–650 ms after playback). Sustained neural VAD confirms 260 ms
            // of speech before unconfirmed_followup releases those first frames.
            media_tail_mute: Duration::from_millis(420),
        }
    }
}

/// Active state owned exclusively by [`DuplexTurnController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplexState<S = MediaSourceId> {
    Idle,
    Listening {
        epoch: u64,
        followup: bool,
        started_at: Instant,
        deadline: Instant,
        no_speech_deadline: Option<Instant>,
        media_origin: bool,
        followup_speech_confirmed: bool,
    },
    Thinking {
        epoch: u64,
    },
    Speaking {
        epoch: u64,
        started_at: Instant,
    },
    MediaPlaying {
        epoch: u64,
        source_id: S,
        started_at: Instant,
    },
}

/// Action requested by [`DuplexTurnController::on_vad_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplexVadAction<S = MediaSourceId> {
    None,
    /// Conversational follow-up deadline slid forward on sustained neural-VAD speech.
    ExtendedFollowup { epoch: u64, deadline: Instant },
    /// Sustained post-AEC3 human speech interrupted `Speaking`: flush local speaker stream
    /// while keeping the live WebSocket session and `MicMode::Stream` open.
    LocalBargeInSpeaking { epoch: u64 },
    /// Sustained post-AEC3 human speech interrupted `MediaPlaying`: stop active Sound Pack
    /// and transition into `Listening` (`MicMode::Stream`).
    LocalBargeInMedia { epoch: u64, source_id: S },
}

#[derive(Debug, Clone, Copy)]
struct SavedListeningWindow {
    followup: bool,
    started_at: Instant,
    deadline: Instant,
    media_origin: bool,
}

/// Single-owner duplex turn & media state machine with monotonic `epoch` fencing.
#[derive(Debug, Clone)]
pub struct DuplexTurnController<S = MediaSourceId> {
    state: DuplexState<S>,
    speaking_render_started_at: Option<Instant>,
    epoch: u64,
    policy: FollowupPolicy,
    /// True while Gemini mic uplink is paused (either pre-media `QuackVoicePauseMic`,
    /// active `MediaPlaying`, or `Speaking` without WebRTC AEC3).
    mic_uplink_paused: bool,
    /// True after an explicit `on_pause_mic()` (e.g., pending Sound Pack lead-in) so
    /// `on_speaking(_, true)` preserves the pause until playback/follow-up completes.
    explicit_mic_pause: bool,
    /// Optional acoustic tail unmute timestamp after a Sound Pack finishes so decaying hardware
    /// FIFO / room reverb never reaches Gemini Live as phantom follow-up syllables.
    uplink_unmute_at: Option<Instant>,
    /// Epoch of the most recent `DuplexState::Speaking` interrupted directly by a barge-in
    /// transition (never updated by natural follow-up drain or by `on_interrupted` arriving
    /// after `Speaking` already transitioned to `Listening`, `Thinking`, or `Idle`).
    last_interrupted_speaking_epoch: Option<u64>,
    /// Snapshot of the `Listening` window when `on_thinking()` entered provisional Thinking,
    /// allowing `on_speech_resumed()` to restore the same utterance's window & absolute cap.
    saved_listening_for_resume: Option<SavedListeningWindow>,
}

impl<S: Copy + PartialEq + Eq> Default for DuplexTurnController<S> {
    fn default() -> Self {
        Self::new(FollowupPolicy::default())
    }
}

impl<S: Copy + PartialEq + Eq> DuplexTurnController<S> {
    pub fn new(policy: FollowupPolicy) -> Self {
        Self {
            state: DuplexState::Idle,
            speaking_render_started_at: None,
            epoch: 0,
            policy,
            mic_uplink_paused: false,
            explicit_mic_pause: false,
            uplink_unmute_at: None,
            last_interrupted_speaking_epoch: None,
            saved_listening_for_resume: None,
        }
    }

    pub fn state(&self) -> DuplexState<S> {
        self.state
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Epoch of the currently active `DuplexState::Speaking`, or `None` when not speaking.
    pub fn speaking_epoch(&self) -> Option<u64> {
        match self.state {
            DuplexState::Speaking { epoch, .. } => Some(epoch),
            _ => None,
        }
    }

    /// Epoch of the most recent `DuplexState::Speaking` interrupted directly by barge-in.
    pub fn last_interrupted_speaking_epoch(&self) -> Option<u64> {
        self.last_interrupted_speaking_epoch
    }

    pub fn check_epoch(&self, expected: u64) -> bool {
        self.epoch == expected
    }

    pub fn policy(&self) -> FollowupPolicy {
        self.policy
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.state, DuplexState::Idle)
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.state, DuplexState::Listening { .. })
    }

    pub fn is_followup(&self) -> bool {
        matches!(self.state, DuplexState::Listening { followup: true, .. })
    }

    pub fn is_media_origin_followup(&self) -> bool {
        matches!(
            self.state,
            DuplexState::Listening {
                followup: true,
                media_origin: true,
                ..
            }
        )
    }

    pub fn is_media_playing(&self) -> bool {
        matches!(self.state, DuplexState::MediaPlaying { .. })
    }

    pub fn active_sound(&self) -> Option<S> {
        match self.state {
            DuplexState::MediaPlaying { source_id, .. } => Some(source_id),
            _ => None,
        }
    }

    pub fn listen_deadline(&self) -> Option<Instant> {
        match self.state {
            DuplexState::Listening { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    /// Optional pure dead-air retract deadline active on an initial hands-free `VoiceTrigger::Wake`
    /// until the first confirmed human speech burst or transcript arrives.
    pub fn no_speech_deadline(&self) -> Option<Instant> {
        match self.state {
            DuplexState::Listening {
                no_speech_deadline, ..
            } => no_speech_deadline,
            _ => None,
        }
    }

    pub fn has_no_speech_deadline(&self) -> bool {
        self.no_speech_deadline().is_some()
    }

    /// True when the active `Listening` window timed out specifically because zero human speech
    /// arrived after an initial hands-free wake trigger (`WAKE_NO_SPEECH_TIMEOUT`).
    pub fn is_wake_no_speech_expired(&self, now: Instant) -> bool {
        matches!(
            self.state,
            DuplexState::Listening {
                followup: false,
                no_speech_deadline: Some(nsd),
                ..
            } if now >= nsd
        )
    }

    /// True when the active `Listening` window timed out after a `Speaking` / `MediaPlaying`
    /// barge-in because zero sustained speech (`>= 260 ms`) or transcript arrived within
    /// [`BARGE_IN_NO_SPEECH_TIMEOUT`].
    pub fn is_barge_in_no_speech_expired(&self, now: Instant) -> bool {
        matches!(
            self.state,
            DuplexState::Listening {
                followup: true,
                no_speech_deadline: Some(nsd),
                ..
            } if now >= nsd
        )
    }

    /// True once a follow-up `Listening` window has confirmed human speech onset (or when not in
    /// follow-up mode), authorizing direct PCM uplink streaming.
    pub fn is_followup_speech_confirmed(&self) -> bool {
        match self.state {
            DuplexState::Listening {
                followup: true,
                followup_speech_confirmed,
                ..
            } => followup_speech_confirmed,
            _ => true,
        }
    }

    pub fn is_mic_paused(&self) -> bool {
        self.mic_uplink_paused || self.is_media_playing()
    }

    /// Whether `Core::on_mic` may forward capture PCM frames to the active live voice uplink.
    pub fn can_stream_mic(&self, aec_enabled: bool) -> bool {
        if self.mic_uplink_paused {
            return false;
        }
        match self.state {
            DuplexState::Listening { .. } | DuplexState::Thinking { .. } => true,
            DuplexState::Speaking { .. } => aec_enabled,
            DuplexState::MediaPlaying { .. } | DuplexState::Idle => false,
        }
    }

    /// Time-aware uplink gate that also enforces the post-Sound-Pack acoustic reverb tail mute.
    pub fn can_stream_mic_at(&self, now: Instant, aec_enabled: bool) -> bool {
        if !self.can_stream_mic(aec_enabled) {
            return false;
        }
        self.uplink_unmute_at.is_none_or(|until| now >= until)
    }

    /// A spoken question and its clue precede the player's answer window.
    /// Keep the original hard cap, never confirm speech or extend a new wake,
    /// a false interruption, an existing utterance or Sound Pack follow-up.
    pub fn on_game_audio(&mut self, now: Instant) {
        if let DuplexState::Listening {
            followup: true,
            media_origin: false,
            followup_speech_confirmed: false,
            no_speech_deadline: None,
            started_at,
            ref mut deadline,
            ..
        } = self.state
        {
            let end = (now + self.policy.conversation_base)
                .min(started_at + self.policy.conversation_max);
            *deadline = (*deadline).max(end);
        }
    }

    /// True when the active `Listening` deadline (or wake dead-air retract deadline) has elapsed.
    pub fn is_listen_expired(&self, now: Instant) -> bool {
        match self.state {
            DuplexState::Listening {
                deadline,
                no_speech_deadline,
                ..
            } => now >= deadline || no_speech_deadline.is_some_and(|nsd| now >= nsd),
            _ => false,
        }
    }

    /// Anchor the onset guard to the first audible voice mixer period of this reply.
    /// Returns `true` on the first anchor for this speaking turn so callers can clear stale VAD state.
    pub fn on_speaking_render_started(&mut self, now: Instant) -> bool {
        if matches!(self.state, DuplexState::Speaking { .. })
            && self.speaking_render_started_at.is_none()
        {
            self.speaking_render_started_at = Some(now);
            true
        } else {
            false
        }
    }

    /// True when local neural-VAD barge-in is armed for the current state (requires `aec_enabled`
    /// and elapsed speaker-onset grace window so AEC3 has converged).
    pub fn can_local_barge_in(&self, now: Instant, aec_enabled: bool) -> bool {
        if !aec_enabled {
            return false;
        }
        match self.state {
            DuplexState::Speaking { .. } => {
                !self.mic_uplink_paused
                    && self.is_wake_barge_in_past_grace(now)
            }
            DuplexState::MediaPlaying { started_at, .. } => {
                now.saturating_duration_since(started_at) >= self.policy.media_barge_in_grace
            }
            _ => false,
        }
    }

    /// True when the active `Speaking` or `MediaPlaying` state has passed its onset grace window
    /// so a wake-word detection is not a speaker-onset echo transient.
    pub fn is_wake_barge_in_past_grace(&self, now: Instant) -> bool {
        match self.state {
            DuplexState::Speaking { started_at, .. } => {
                now.saturating_duration_since(self.speaking_render_started_at.unwrap_or(started_at))
                    >= self.policy.speaking_barge_in_grace
            }
            DuplexState::MediaPlaying { started_at, .. } => {
                now.saturating_duration_since(started_at) >= self.policy.media_barge_in_grace
            }
            _ => true,
        }
    }

    /// Whether the wake thread should run local post-AEC3 neural-VAD barge-in while `MicMode::Wake`
    /// is active during Sound Pack playback.
    pub fn should_arm_media_local_barge_in(&self, aec_enabled: bool, has_live_voice: bool) -> bool {
        aec_enabled && has_live_voice && self.is_media_playing()
    }

    fn next_epoch(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        self.epoch
    }

    /// Enters initial interactive `Listening` (touch/default: full `INITIAL_LISTEN_TIMEOUT`
    /// without the hands-free wake dead-air retract timer).
    pub fn start_listening(&mut self, now: Instant) -> u64 {
        self.start_listening_for(now, false)
    }

    /// Enters initial interactive `Listening`, arming the `4.5 s` pure dead-air retract deadline
    /// when `trigger_is_wake` is `true` while streaming PCM immediately with zero added latency.
    pub fn start_listening_for(&mut self, now: Instant, trigger_is_wake: bool) -> u64 {
        let epoch = self.next_epoch();
        self.mic_uplink_paused = false;
        self.explicit_mic_pause = false;
        self.uplink_unmute_at = None;
        self.state = DuplexState::Listening {
            epoch,
            followup: false,
            started_at: now,
            deadline: now + INITIAL_LISTEN_TIMEOUT,
            no_speech_deadline: trigger_is_wake.then(|| now + WAKE_NO_SPEECH_TIMEOUT),
            media_origin: false,
            followup_speech_confirmed: true,
        };
        epoch
    }

    /// Opens a bounded follow-up `Listening` window after a reply (`media_origin = false`)
    /// or after a completed Sound Pack (`media_origin = true`), arming the follow-up pre-roll
    /// speech-onset gate (`followup_speech_confirmed = false`).
    pub fn resume_followup(&mut self, now: Instant, media_origin: bool) -> u64 {
        self.enter_followup_listening(now, media_origin, false, None)
    }

    /// Opens a bounded follow-up `Listening` window with explicit initial `speech_confirmed`
    /// (`true` for mid-utterance barge-in transitions where the user is already speaking).
    pub fn resume_followup_with_confirmation(
        &mut self,
        now: Instant,
        media_origin: bool,
        speech_confirmed: bool,
    ) -> u64 {
        self.enter_followup_listening(now, media_origin, speech_confirmed, None)
    }

    fn enter_followup_listening(
        &mut self,
        now: Instant,
        media_origin: bool,
        speech_confirmed: bool,
        no_speech_deadline: Option<Instant>,
    ) -> u64 {
        let epoch = self.next_epoch();
        let base = if media_origin {
            self.policy.media_base
        } else {
            self.policy.conversation_base
        };
        self.mic_uplink_paused = false;
        self.explicit_mic_pause = false;
        self.uplink_unmute_at = media_origin.then(|| now + self.policy.media_tail_mute);
        self.state = DuplexState::Listening {
            epoch,
            followup: true,
            started_at: now,
            deadline: now + base,
            no_speech_deadline,
            media_origin,
            followup_speech_confirmed: speech_confirmed,
        };
        epoch
    }

    fn resume_barge_in(&mut self, now: Instant) -> u64 {
        if let DuplexState::Speaking { epoch, .. } = self.state {
            self.last_interrupted_speaking_epoch = Some(epoch);
        }
        self.enter_followup_listening(
            now,
            false,
            true,
            Some(now + BARGE_IN_NO_SPEECH_TIMEOUT),
        )
    }

    /// Transitions `Listening -> Thinking` when the user finished speaking or a tool call began.
    pub fn on_thinking(&mut self) -> Option<u64> {
        let DuplexState::Listening {
            followup,
            started_at,
            deadline,
            media_origin,
            ..
        } = self.state
        else {
            return None;
        };
        self.saved_listening_for_resume = Some(SavedListeningWindow {
            followup,
            started_at,
            deadline,
            media_origin,
        });
        let epoch = self.next_epoch();
        self.mic_uplink_paused = false;
        self.explicit_mic_pause = false;
        self.uplink_unmute_at = None;
        self.state = DuplexState::Thinking { epoch };
        Some(epoch)
    }

    /// Reverses a provisional `Listening -> Thinking` transition when the user resumes speaking
    /// before assistant output, tools, or an explicit mic pause have claimed the turn.
    /// Restores the original utterance's listening window and absolute cap without starting a
    /// fresh follow-up or replaying pre-roll.
    pub fn on_speech_resumed(&mut self, now: Instant) -> bool {
        if !matches!(self.state, DuplexState::Thinking { .. })
            || self.explicit_mic_pause
            || self.mic_uplink_paused
        {
            return false;
        }
        let Some(saved) = self.saved_listening_for_resume.take() else {
            return false;
        };
        let (cap, slide) = if saved.followup {
            if saved.media_origin {
                (saved.started_at + self.policy.media_max, self.policy.media_extend)
            } else {
                (
                    saved.started_at + self.policy.conversation_max,
                    self.policy.conversation_extend,
                )
            }
        } else {
            (saved.started_at + INITIAL_LISTEN_MAX, INITIAL_LISTEN_EXTEND)
        };
        if now >= cap {
            return false;
        }
        let deadline = saved.deadline.max(now + slide).min(cap);
        let epoch = self.next_epoch();
        self.mic_uplink_paused = false;
        self.explicit_mic_pause = false;
        self.uplink_unmute_at = None;
        self.state = DuplexState::Listening {
            epoch,
            followup: saved.followup,
            started_at: saved.started_at,
            deadline,
            no_speech_deadline: None,
            media_origin: saved.media_origin,
            followup_speech_confirmed: true,
        };
        true
    }

    /// Transitions into `Speaking` unless an active Sound Pack owns the speaker.
    ///
    /// Returns `true` when `Speaking` was entered, or `false` if `MediaPlaying` kept ownership
    /// (preserving zero mic PCM leak during Sound Pack playback).
    pub fn on_speaking(&mut self, now: Instant, aec_enabled: bool) -> bool {
        self.saved_listening_for_resume = None;
        if self.is_media_playing() {
            self.mic_uplink_paused = true;
            return false;
        }
        let epoch = self.next_epoch();
        // Preserve an explicit pre-Sound-Pack `on_pause_mic()` across the brief spoken lead-in
        // so high-gain far-field echo cannot interrupt the lead-in and cancel the pending sound.
        self.mic_uplink_paused = self.explicit_mic_pause || !aec_enabled;
        self.uplink_unmute_at = None;
        self.speaking_render_started_at = None;
        self.state = DuplexState::Speaking {
            epoch,
            started_at: now,
        };
        true
    }

    /// Pauses Gemini mic uplink (e.g., before a Sound Pack starts playing).
    pub fn on_pause_mic(&mut self) {
        self.saved_listening_for_resume = None;
        self.mic_uplink_paused = true;
        self.explicit_mic_pause = true;
        if matches!(self.state, DuplexState::Listening { .. }) {
            let epoch = self.next_epoch();
            self.state = DuplexState::Thinking { epoch };
        }
    }

    /// Enters `MediaPlaying` for `source_id`, pausing Gemini mic uplink while keeping local
    /// wake / stop / AEC3-gated barge-in eligible.
    pub fn on_media_started(&mut self, source_id: S, now: Instant) -> u64 {
        self.saved_listening_for_resume = None;
        let epoch = self.next_epoch();
        self.mic_uplink_paused = true;
        self.explicit_mic_pause = false;
        self.state = DuplexState::MediaPlaying {
            epoch,
            source_id,
            started_at: now,
        };
        epoch
    }

    /// Retires `MediaPlaying` when `AudioEvent::Finished` or `AudioEvent::Stopped` arrives for
    /// the active `source_id`. Returns `false` if `source_id` is stale or no media is active.
    pub fn on_media_finished(
        &mut self,
        source_id: S,
        now: Instant,
        has_live_voice: bool,
    ) -> bool {
        if self.active_sound() != Some(source_id) {
            return false;
        }
        if has_live_voice {
            self.resume_followup(now, true);
        } else {
            self.reset_idle();
        }
        true
    }

    /// Stops active `MediaPlaying` due to local voice `"Stop"`.
    pub fn on_stop_word_during_media(
        &mut self,
        now: Instant,
        has_live_voice: bool,
    ) -> Option<S> {
        let sid = self.active_sound()?;
        if has_live_voice {
            self.resume_followup(now, false);
        } else {
            self.reset_idle();
        }
        Some(sid)
    }

    /// Stops active `MediaPlaying` due to local post-AEC3 neural-VAD speech barge-in and
    /// transitions directly into conversational `Listening` (`MicMode::Stream`, arming the
    /// `4.0 s` [`BARGE_IN_NO_SPEECH_TIMEOUT`] false-interruption guard).
    pub fn on_media_barge_in(&mut self, now: Instant) -> Option<S> {
        let sid = self.active_sound()?;
        self.resume_barge_in(now);
        Some(sid)
    }

    /// Handles provider-side `VoiceEvent::Interrupted`, retiring any active Sound Pack and
    /// resuming conversational `Listening` with the `4.0 s` [`BARGE_IN_NO_SPEECH_TIMEOUT`]
    /// false-interruption guard.
    pub fn on_interrupted(&mut self, now: Instant) -> Option<S> {
        let sid = self.active_sound();
        self.resume_barge_in(now);
        sid
    }

    /// Handles confirmed live provider `InputTranscript` activity:
    /// - Initial `Listening` (`followup = false`): clears `no_speech_deadline` and extends
    ///   `deadline` to `(now + 12 s).min(started_at + 30 s)` so real multi-clause speech gets up
    ///   to `30 s` while unconfirmed noisy turns retract within `4.5 s` or `12 s`.
    /// - Conversational follow-up (`media_origin = false`): clears any barge-in false-interruption
    ///   deadline, marks speech confirmed, and extends `+5 s` (cap `20 s`).
    /// - Post-Sound-Pack follow-up (`media_origin = true`): clears any barge-in deadline, marks
    ///   speech confirmed, and extends `+3.5 s` (cap `8 s`).
    pub fn on_user_activity(&mut self, now: Instant) -> Option<Instant> {
        match self.state {
            DuplexState::Listening {
                followup: false,
                started_at,
                ref mut deadline,
                ref mut no_speech_deadline,
                ..
            } => {
                *no_speech_deadline = None;
                let cap = started_at + INITIAL_LISTEN_MAX;
                let target = (now + INITIAL_LISTEN_EXTEND).min(cap);
                if target > *deadline {
                    *deadline = target;
                    Some(target)
                } else {
                    None
                }
            }
            DuplexState::Listening {
                followup: true,
                started_at,
                ref mut deadline,
                ref mut no_speech_deadline,
                media_origin,
                ref mut followup_speech_confirmed,
                ..
            } => {
                *no_speech_deadline = None;
                *followup_speech_confirmed = true;
                let (extend, max) = if media_origin {
                    (self.policy.media_extend, self.policy.media_max)
                } else {
                    (self.policy.conversation_extend, self.policy.conversation_max)
                };
                let cap = started_at + max;
                let target = (now + extend).min(cap);
                if target > *deadline {
                    *deadline = target;
                    Some(target)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Evaluates one neural-VAD frame update against the current duplex state.
    pub fn on_vad_frame(
        &mut self,
        now: Instant,
        update: DuplexVadUpdate,
        aec_enabled: bool,
    ) -> DuplexVadAction<S> {
        match self.state {
            DuplexState::Listening {
                followup: false,
                ref mut no_speech_deadline,
                ..
            } => {
                if no_speech_deadline.is_some()
                    && update.sustained_speech_ms >= WAKE_SPEECH_CONFIRM_MS
                {
                    *no_speech_deadline = None;
                }
                DuplexVadAction::None
            }
            DuplexState::Listening {
                epoch,
                followup: true,
                started_at,
                ref mut deadline,
                ref mut no_speech_deadline,
                media_origin,
                ref mut followup_speech_confirmed,
                ..
            } => {
                if no_speech_deadline.is_some()
                    && update.sustained_speech_ms >= WAKE_SPEECH_CONFIRM_MS
                {
                    *no_speech_deadline = None;
                }
                let confirm_ms = if media_origin {
                    FOLLOWUP_SPEECH_CONFIRM_MS
                } else {
                    CONVERSATION_FOLLOWUP_SPEECH_CONFIRM_MS
                };
                let newly_confirmed = !*followup_speech_confirmed
                    && update.sustained_speech_ms >= confirm_ms;
                if newly_confirmed {
                    *followup_speech_confirmed = true;
                    if media_origin {
                        let cap = started_at + self.policy.media_max;
                        let target = (now + MEDIA_SPEECH_CONFIRM_GRACE).min(cap);
                        if target > *deadline {
                            *deadline = target;
                            return DuplexVadAction::ExtendedFollowup {
                                epoch,
                                deadline: target,
                            };
                        }
                        return DuplexVadAction::None;
                    }
                }
                // Post-Sound-Pack follow-ups NEVER keep extending once confirmation grace is granted.
                if media_origin || !update.followup_speech_triggered {
                    return DuplexVadAction::None;
                }
                let cap = started_at + self.policy.conversation_max;
                let target = (now + self.policy.conversation_extend).min(cap);
                if target > *deadline {
                    *deadline = target;
                    DuplexVadAction::ExtendedFollowup {
                        epoch,
                        deadline: target,
                    }
                } else {
                    DuplexVadAction::None
                }
            }
            DuplexState::Speaking { epoch, .. } => {
                if !self.can_local_barge_in(now, aec_enabled)
                    || !update.barge_in_triggered
                {
                    return DuplexVadAction::None;
                }
                self.resume_barge_in(now);
                DuplexVadAction::LocalBargeInSpeaking { epoch }
            }
            DuplexState::MediaPlaying {
                epoch,
                source_id,
                started_at,
            } => {
                if !aec_enabled
                    || now.saturating_duration_since(started_at) < self.policy.media_barge_in_grace
                    || !update.barge_in_triggered
                {
                    return DuplexVadAction::None;
                }
                self.resume_barge_in(now);
                DuplexVadAction::LocalBargeInMedia { epoch, source_id }
            }
            _ => DuplexVadAction::None,
        }
    }

    /// Handles `QuackVoiceDone`: preserves an ongoing Sound Pack if one outlived an idle voice
    /// WebSocket, otherwise resets cleanly to `Idle`.
    pub fn on_voice_done(&mut self) {
        if self.is_media_playing() {
            self.mic_uplink_paused = true;
        } else {
            self.reset_idle();
        }
    }

    /// Resets completely to `Idle` and bumps the monotonic epoch.
    pub fn reset_idle(&mut self) {
        self.next_epoch();
        self.mic_uplink_paused = false;
        self.explicit_mic_pause = false;
        self.uplink_unmute_at = None;
        self.state = DuplexState::Idle;
    }

    #[doc(hidden)]
    pub fn set_listen_window_for_test(&mut self, started_at: Instant, deadline: Instant) {
        if let DuplexState::Listening {
            started_at: ref mut s,
            deadline: ref mut d,
            ..
        } = self.state
        {
            *s = started_at;
            *d = deadline;
        }
    }

    #[doc(hidden)]
    pub fn set_no_speech_deadline_for_test(&mut self, no_speech_deadline: Option<Instant>) {
        if let DuplexState::Listening {
            no_speech_deadline: ref mut nsd,
            ..
        } = self.state
        {
            *nsd = no_speech_deadline;
        }
    }

    #[doc(hidden)]
    pub fn set_speaking_started_at_for_test(&mut self, started_at: Instant) {
        if let DuplexState::Speaking {
            started_at: ref mut s,
            ..
        } = self.state
        {
            *s = started_at;
        }
    }

    #[doc(hidden)]
    pub fn set_uplink_unmute_for_test(&mut self, until: Option<Instant>) {
        self.uplink_unmute_at = until;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vad_speech(barge_in: bool, followup: bool) -> DuplexVadUpdate {
        DuplexVadUpdate {
            peak_prob: 0.92,
            voice_active: true,
            sustained_speech_ms: if followup { 336 } else { 240 },
            barge_in_triggered: barge_in,
            followup_speech_triggered: followup,
        }
    }

    #[test]
    fn delayed_render_anchors_speaking_grace_once() {
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        let ipc = Instant::now();
        ctrl.on_speaking(ipc, true);
        let onset = ipc + Duration::from_secs(1);
        assert!(ctrl.on_speaking_render_started(onset));
        let grace = ctrl.policy().speaking_barge_in_grace;
        let early = onset + grace - Duration::from_millis(1);
        assert!(!ctrl.on_speaking_render_started(early));
        assert!(!ctrl.can_local_barge_in(early, true));
        assert_eq!(ctrl.on_vad_frame(early, vad_speech(true, true), true), DuplexVadAction::None);
        assert!(ctrl.can_local_barge_in(onset + grace, true));
        assert!(matches!(ctrl.on_vad_frame(onset + grace, vad_speech(true, true), true),
            DuplexVadAction::LocalBargeInSpeaking { .. }));
    }

    #[test]
    fn unconfirmed_home_write_requires_spoken_followup() {
        use serde_json::json;
        for receipt in [json!({"pending_confirmation":true}), json!({"status":"pending_confirmation"})] {
            let outcome = ToolTurnOutcome::from_invocation("home.set", &json!({"entity_id":"light.lamp"}), true, &receipt, false);
            assert!(outcome.needs_confirmation);
            assert_eq!(classify_voice_ack("Home", std::slice::from_ref(&outcome), &[]), VoiceAckMode::Spoken);
            assert_eq!(classify_turn_closure(&[outcome]), TurnClosurePolicy::KeepBoundedFollowUp);
        }
    }

    #[test]
    fn single_owner_transitions_bump_epoch_monotonically_and_fence_stale_events() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        assert!(ctrl.is_idle());
        assert_eq!(ctrl.epoch(), 0);

        let e1 = ctrl.start_listening(t0);
        assert_eq!(e1, 1);
        assert!(ctrl.check_epoch(e1));
        assert!(ctrl.can_stream_mic(false));

        let e2 = ctrl.on_thinking().expect("Listening -> Thinking");
        assert!(e2 > e1);
        assert!(!ctrl.check_epoch(e1));
        assert!(ctrl.on_thinking().is_none(), "Thinking -> Thinking ignored");

        assert!(ctrl.on_speaking(t0 + Duration::from_secs(1), true));
        let e3 = ctrl.epoch();
        assert!(e3 > e2);
        assert!(ctrl.can_stream_mic(true));
        assert!(!ctrl.can_stream_mic(false));

        let sid = MediaSourceId(77);
        let e4 = ctrl.on_media_started(sid, t0 + Duration::from_secs(2));
        assert!(e4 > e3);
        assert!(ctrl.is_media_playing());
        assert!(!ctrl.can_stream_mic(true));

        // Speaking while MediaPlaying MUST NOT overwrite MediaPlaying or unpause mic.
        assert!(!ctrl.on_speaking(t0 + Duration::from_secs(3), true));
        assert_eq!(ctrl.active_sound(), Some(sid));
        assert!(!ctrl.can_stream_mic(true));

        // Stale SourceId cannot retire active MediaPlaying.
        assert!(!ctrl.on_media_finished(MediaSourceId(999), t0 + Duration::from_secs(4), true));
        assert_eq!(ctrl.active_sound(), Some(sid));

        // Matching SourceId retires MediaPlaying into brief post-media follow-up.
        assert!(ctrl.on_media_finished(sid, t0 + Duration::from_secs(4), true));
        assert!(ctrl.is_media_origin_followup());
        assert!(ctrl.epoch() > e4);
    }

    #[test]
    fn a_long_game_clue_preserves_answer_time_without_claiming_speech_or_renewing_forever() {
        let mut controller = DuplexTurnController::<u64>::default();
        let start = Instant::now();
        let secs = |n| start + Duration::from_secs(n);
        controller.resume_followup(start, false);
        for s in 1..=10 {
            controller.on_game_audio(secs(s));
            assert!(!controller.is_listen_expired(secs(s)));
            assert!(!controller.is_followup_speech_confirmed());
        }
        assert_eq!(controller.listen_deadline(), Some(secs(17)));
        controller.on_game_audio(secs(16));
        assert!(controller.is_listen_expired(secs(20)));
        for media in [false, true] {
            controller.resume_followup_with_confirmation(start, media, !media);
            let before = controller.listen_deadline();
            controller.on_game_audio(secs(5));
            assert_eq!(controller.listen_deadline(), before);
        }
        controller.start_listening_for(start, true);
        let before = controller.listen_deadline();
        controller.on_game_audio(secs(5));
        assert_eq!(controller.listen_deadline(), before);
    }

    #[test]
    fn conversational_followup_uses_7s_base_5s_extend_and_20s_hard_cap() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        ctrl.resume_followup(t0, false);

        assert!(ctrl.is_followup());
        assert!(!ctrl.is_media_origin_followup());
        assert_eq!(ctrl.listen_deadline(), Some(t0 + Duration::from_secs(7)));
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_millis(6_999)));
        assert!(ctrl.is_listen_expired(t0 + Duration::from_secs(7)));

        // Sustained neural-VAD speech at t0 + 5 s extends deadline to t0 + 10 s (+5 s).
        let act = ctrl.on_vad_frame(t0 + Duration::from_secs(5), vad_speech(false, true), true);
        assert_eq!(
            act,
            DuplexVadAction::ExtendedFollowup {
                epoch: ctrl.epoch(),
                deadline: t0 + Duration::from_secs(10),
            }
        );

        // Sustained speech near the 20 s cap clamps strictly at t0 + 20 s (no 45 s runaway!).
        let act2 = ctrl.on_vad_frame(t0 + Duration::from_secs(18), vad_speech(false, true), true);
        assert_eq!(
            act2,
            DuplexVadAction::ExtendedFollowup {
                epoch: ctrl.epoch(),
                deadline: t0 + Duration::from_secs(20),
            }
        );
        assert_eq!(ctrl.listen_deadline(), Some(t0 + Duration::from_secs(20)));
        assert_eq!(ctrl.on_user_activity(t0 + Duration::from_secs(19)), None);
        assert_eq!(ctrl.listen_deadline(), Some(t0 + Duration::from_secs(20)));
    }

    #[test]
    fn post_sound_pack_followup_is_9s_ignores_ambient_vad_and_caps_user_activity_at_14s() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        let sid = MediaSourceId(10);
        ctrl.on_media_started(sid, t0);
        let t_done = t0 + Duration::from_secs(3);
        assert!(ctrl.on_media_finished(sid, t_done, true));

        assert!(ctrl.is_followup());
        assert!(ctrl.is_media_origin_followup());
        assert_eq!(
            ctrl.listen_deadline(),
            Some(t_done + Duration::from_secs(9))
        );
        assert!(!ctrl.is_listen_expired(t_done + Duration::from_millis(8_999)));
        assert!(ctrl.is_listen_expired(t_done + Duration::from_secs(9)));

        // <260 ms ambient grunt MUST NOT confirm or extend a post-Sound-Pack window!
        let grunt = DuplexVadUpdate {
            peak_prob: 0.88,
            voice_active: true,
            sustained_speech_ms: 180,
            barge_in_triggered: false,
            followup_speech_triggered: false,
        };
        assert_eq!(
            ctrl.on_vad_frame(t_done + Duration::from_secs(1), grunt, true),
            DuplexVadAction::None
        );
        assert_eq!(
            ctrl.listen_deadline(),
            Some(t_done + Duration::from_secs(9))
        );

        // First >=260 ms confirmed speech near the end of the 9 s window grants ONE bounded
        // completion grace (`10.5 s`), then subsequent local VAD speech frames NEVER extend again.
        let confirm_at = t_done + Duration::from_secs(7);
        let confirm_deadline = confirm_at + MEDIA_SPEECH_CONFIRM_GRACE;
        assert_eq!(
            ctrl.on_vad_frame(confirm_at, vad_speech(false, true), true),
            DuplexVadAction::ExtendedFollowup {
                epoch: ctrl.epoch(),
                deadline: confirm_deadline,
            }
        );
        let act = ctrl.on_vad_frame(
            t_done + Duration::from_secs(8),
            vad_speech(true, true),
            true,
        );
        assert_eq!(act, DuplexVadAction::None);
        assert_eq!(ctrl.listen_deadline(), Some(confirm_deadline));

        // Confirmed Gemini InputTranscript (`on_user_activity`) extends tightly up to 14 s max.
        let ext1 = ctrl.on_user_activity(t_done + Duration::from_secs(9));
        assert_eq!(ext1, Some(t_done + Duration::from_millis(12_500)));
        let ext2 = ctrl.on_user_activity(t_done + Duration::from_secs(12));
        assert_eq!(ext2, Some(t_done + Duration::from_secs(14)));
        assert_eq!(ctrl.on_user_activity(t_done + Duration::from_secs(13)), None);
        assert_eq!(ctrl.listen_deadline(), Some(t_done + Duration::from_secs(14)));
    }

    #[test]
    fn local_barge_in_during_speaking_and_media_requires_aec_and_grace_window() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();

        // 1. Speaking with AEC disabled: NEVER triggers local barge-in even after grace.
        assert!(ctrl.on_speaking(t0, false));
        assert!(!ctrl.can_local_barge_in(t0 + Duration::from_secs(2), false));
        assert_eq!(
            ctrl.on_vad_frame(t0 + Duration::from_secs(2), vad_speech(true, true), false),
            DuplexVadAction::None
        );

        // 2. Speaking with AEC enabled: blocked through the 650 ms grace (incl. the live
        //    fa+474..575 ms self-barge-in band), fires at 650 ms.
        assert_eq!(ctrl.policy().speaking_barge_in_grace, Duration::from_millis(650));
        assert!(ctrl.on_speaking(t0, true));
        let speak_epoch = ctrl.epoch();
        for self_echo_ms in [474, 575, 649] {
            assert!(!ctrl.can_local_barge_in(t0 + Duration::from_millis(self_echo_ms), true));
            assert_eq!(
                ctrl.on_vad_frame(
                    t0 + Duration::from_millis(self_echo_ms),
                    vad_speech(true, false),
                    true
                ),
                DuplexVadAction::None,
                "self-barge-in at fa+{self_echo_ms} ms must stay inside the grace window"
            );
        }
        assert!(ctrl.can_local_barge_in(t0 + Duration::from_millis(650), true));
        assert_eq!(
            ctrl.on_vad_frame(
                t0 + Duration::from_millis(660),
                vad_speech(true, false),
                true
            ),
            DuplexVadAction::LocalBargeInSpeaking { epoch: speak_epoch }
        );
        assert!(ctrl.is_listening());
        assert!(!ctrl.is_media_origin_followup());

        // 3. MediaPlaying with AEC disabled vs enabled + 650 ms grace window.
        let sid = MediaSourceId(55);
        let t1 = t0 + Duration::from_secs(5);
        let media_epoch = ctrl.on_media_started(sid, t1);
        assert_eq!(ctrl.policy().media_barge_in_grace, Duration::from_millis(650));
        assert!(!ctrl.should_arm_media_local_barge_in(false, true));
        assert!(!ctrl.should_arm_media_local_barge_in(true, false));
        assert!(ctrl.should_arm_media_local_barge_in(true, true));

        for blocked_ms in [449, 649] {
            assert!(!ctrl.can_local_barge_in(t1 + Duration::from_millis(blocked_ms), true));
            assert_eq!(
                ctrl.on_vad_frame(
                    t1 + Duration::from_millis(blocked_ms),
                    vad_speech(true, false),
                    true
                ),
                DuplexVadAction::None
            );
        }
        assert_eq!(
            ctrl.on_vad_frame(
                t1 + Duration::from_millis(700),
                vad_speech(true, false),
                false
            ),
            DuplexVadAction::None
        );
        assert!(ctrl.can_local_barge_in(t1 + Duration::from_millis(650), true));
        assert_eq!(
            ctrl.on_vad_frame(
                t1 + Duration::from_millis(660),
                vad_speech(true, false),
                true
            ),
            DuplexVadAction::LocalBargeInMedia {
                epoch: media_epoch,
                source_id: sid,
            }
        );
        assert!(ctrl.is_listening());
        assert_eq!(ctrl.active_sound(), None);
    }

    #[test]
    fn media_finished_mutes_reverb_tail_while_barge_in_streams_immediately() {
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        let t0 = Instant::now();
        let sid = MediaSourceId(88);
        ctrl.on_media_started(sid, t0);
        assert!(ctrl.on_media_finished(sid, t0 + Duration::from_secs(2), true));
        let done_at = t0 + Duration::from_secs(2);
        // Trailing acoustic/FIFO tail (420 ms) is muted before uplink resumes.
        assert!(!ctrl.can_stream_mic_at(done_at, true));
        assert!(!ctrl.can_stream_mic_at(done_at + Duration::from_millis(419), true));
        assert!(ctrl.can_stream_mic_at(done_at + Duration::from_millis(420), true));

        // Explicit local barge-in unmutes immediately (0 ms delay) so user's words stream.
        let sid2 = MediaSourceId(89);
        let t2 = done_at + Duration::from_secs(1);
        ctrl.on_media_started(sid2, t2);
        assert_eq!(ctrl.on_media_barge_in(t2 + Duration::from_secs(1)), Some(sid2));
        assert!(ctrl.can_stream_mic_at(t2 + Duration::from_secs(1), true));
    }

    #[test]
    fn pause_mic_persists_across_sound_leadin_speaking_until_resume_followup() {
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        let t0 = Instant::now();
        ctrl.start_listening(t0);
        ctrl.on_pause_mic();
        assert!(ctrl.is_mic_paused());
        assert!(ctrl.on_speaking(t0 + Duration::from_millis(20), true));
        assert!(
            ctrl.is_mic_paused(),
            "explicit pre-Sound-Pack pause must stay paused during brief lead-in Speaking"
        );
        assert!(!ctrl.can_stream_mic_at(t0 + Duration::from_millis(40), true));
        ctrl.resume_followup(t0 + Duration::from_secs(1), false);
        assert!(!ctrl.is_mic_paused());
        assert!(ctrl.can_stream_mic_at(t0 + Duration::from_secs(1), true));
    }

    #[test]
    fn music_turn_closes_only_for_a_confirmed_start() {
        use serde_json::json;

        for (ok, receipt, started) in [
            (true, json!({"dispatch":{"started":true}}), true),
            (true, json!({"dispatch":{"started":false}}), false),
            (true, json!({"started":true}), false),
            (true, json!({"dispatch":{"started":"true"}}), false),
            (true, json!({"superseded":true,"dispatch":{"started":true}}), false),
            (true, json!({"ok":false,"dispatch":{"started":true}}), false),
            (true, json!({"status":"confirmation_required","dispatch":{"started":true}}), false),
            (false, json!({"dispatch":{"started":true}}), false),
        ] {
            let outcome = ToolTurnOutcome::from_invocation("music.play", &json!({}), ok, &receipt, false);
            let turn = &[outcome];
            let ack = classify_voice_ack_for_media("", turn, &[], true);
            let close = classify_turn_closure(turn);
            assert_eq!(
                (ack, close),
                if started {
                    (VoiceAckMode::Silent, TurnClosurePolicy::CloseMicPreserveSession)
                } else {
                    (VoiceAckMode::Spoken, TurnClosurePolicy::KeepBoundedFollowUp)
                },
                "{receipt}"
            );
        }
    }

    fn outcome(tool: &str, ok: bool) -> ToolTurnOutcome {
        ToolTurnOutcome {
            canonical_tool: tool.to_string(),
            ok,
            needs_confirmation: false,
            cache_miss: false,
            sound_started: false,
            silent_media_started: tool == "youtube.play" && ok,
            read_only_action: false,
            terminal_display_action: false,
            target_entity_id: None,
            observed_area_name: None,
            settings_keys: Vec::new(),
        }
    }

    #[test]
    fn board_navigation_returns_to_standby_without_ending_a_game_or_confirmation() {
        use serde_json::json;
        for (name, args, receipt, close) in [
            (
                "canvas.show",
                json!({"template_kind":"board"}),
                json!({"status":"started"}),
                true,
            ),
            (
                "canvas.show",
                json!({}),
                json!({"session":{"template_kind":"board"}}),
                true,
            ),
            (
                "canvas.interact",
                json!({"command":"next_step"}),
                json!({"session":{"template_kind":"board"}}),
                true,
            ),
            (
                "canvas.interact",
                json!({"command":"next_round"}),
                json!({"session":{"template_kind":"choice_quiz"}}),
                true,
            ),
            (
                "canvas.interact",
                json!({"command":"next_step"}),
                json!({"status":"stale_round"}),
                false,
            ),
            (
                "canvas.show",
                json!({"template_kind":"board"}),
                json!({"status":"confirmation_required"}),
                false,
            ),
            ("canvas.close", json!({}), json!({"was_active":true}), true),
        ] {
            let result = ToolTurnOutcome::from_invocation(name, &args, true, &receipt, false);
            assert_eq!(
                classify_turn_closure(&[result]) == TurnClosurePolicy::CloseMicPreserveSession,
                close,
                "{name} {receipt}"
            );
        }
    }

    #[test]
    fn turn_closure_policy_closes_only_for_clean_terminal_utility_actions() {
        // Pure conversational Q&A (0 tools) -> KeepBoundedFollowUp
        assert_eq!(
            classify_turn_closure(&[]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );

        // Terminal utility actions -> CloseMicPreserveSession
        for tool in [
            "home.set",
            "home.scene",
            "timer.set",
            "timer.cancel",
            "settings.patch",
            "speaker.volume",
            "focus.set",
            "music.control",
            "media.stop",
            "app.open",
            "youtube.play",
            "youtube.control",
        ] {
            assert_eq!(
                classify_turn_closure(&[outcome(tool, true)]),
                TurnClosurePolicy::CloseMicPreserveSession,
                "expected CloseMicPreserveSession for {tool}"
            );
        }

        // Read-only queries -> KeepBoundedFollowUp
        for tool in [
            "home.get",
            "timer.list",
            "weather.get",
            "weather.show",
            "calendar.next",
            "clock.now",
            "device.status",
        ] {
            assert_eq!(
                classify_turn_closure(&[outcome(tool, true)]),
                TurnClosurePolicy::KeepBoundedFollowUp,
                "expected KeepBoundedFollowUp for {tool}"
            );
        }

        // Read-only speaker.volume status -> KeepBoundedFollowUp
        let mut vol_status = outcome("speaker.volume", true);
        vol_status.read_only_action = true;
        assert_eq!(
            classify_turn_closure(&[vol_status]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );

        // Errors, Gate::Confirm, cache_miss, sound_started -> KeepBoundedFollowUp
        assert_eq!(
            classify_turn_closure(&[outcome("home.set", false)]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );
        let mut confirm = outcome("home.set", true);
        confirm.needs_confirmation = true;
        assert_eq!(
            classify_turn_closure(&[confirm]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );
        let mut miss = outcome("sounds.play", true);
        miss.cache_miss = true;
        assert_eq!(
            classify_turn_closure(&[miss]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );
        let mut sound = outcome("sounds.play", true);
        sound.sound_started = true;
        assert_eq!(
            classify_turn_closure(&[sound]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );

        // Compound turn: terminal + read-only query -> KeepBoundedFollowUp
        assert_eq!(
            classify_turn_closure(&[outcome("home.set", true), outcome("weather.get", true)]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );
        // Compound turn: two terminal utility actions -> CloseMicPreserveSession
        assert_eq!(
            classify_turn_closure(&[outcome("home.set", true), outcome("timer.set", true)]),
            TurnClosurePolicy::CloseMicPreserveSession
        );
    }

    #[test]
    fn chime_only_ack_requires_non_empty_room_and_same_room_safe_actions() {
        let home_cache = vec![
            HomeEntity {
                entity_id: "light.living_room".into(),
                domain: "light".into(),
                friendly_name: "Living Room Lamp".into(),
                device_class: String::new(),
                state: "on".into(),
                attributes: serde_json::json!({ "area_name": "Living Room" }),
            },
            HomeEntity {
                entity_id: "light.kitchen".into(),
                domain: "light".into(),
                friendly_name: "Kitchen Light".into(),
                device_class: String::new(),
                state: "on".into(),
                attributes: serde_json::json!({ "area_name": "Kitchen" }),
            },
            HomeEntity {
                entity_id: "climate.living_room".into(),
                domain: "climate".into(),
                friendly_name: "Thermostat".into(),
                device_class: String::new(),
                state: "heat".into(),
                attributes: serde_json::json!({ "area_name": "Living Room" }),
            },
            HomeEntity {
                entity_id: "cover.living_room_shutter".into(),
                domain: "cover".into(),
                friendly_name: "Shutter".into(),
                device_class: "shutter".into(),
                state: "open".into(),
                attributes: serde_json::json!({ "area_name": "Living Room" }),
            },
            HomeEntity {
                entity_id: "lock.living_room".into(),
                domain: "lock".into(),
                friendly_name: "Side Door".into(),
                device_class: String::new(),
                state: "locked".into(),
                attributes: serde_json::json!({ "area_name": "Living Room" }),
            },
        ];

        let mut same_room_lamp = outcome("home.set", true);
        same_room_lamp.target_entity_id = Some("light.living_room".into());

        let mut vol_patch = outcome("settings.patch", true);
        vol_patch.settings_keys = vec!["volume".into()];
        let mut brightness_patch = outcome("settings.patch", true);
        brightness_patch.settings_keys = vec!["brightness".into()];

        // Empty room STILL refuses `home.set` / `home.scene` (room-dependent HA mutations),
        // while local device mutations (`speaker.volume`, `focus.set`, `settings.patch` for
        // volume/brightness/focus_mode/night_mode) chime-only ack even when `device_room == ""`.
        assert!(!should_chime_only_ack("", &[same_room_lamp.clone()], &home_cache));
        assert!(should_chime_only_ack("", &[vol_patch.clone()], &home_cache));
        assert!(should_chime_only_ack("   ", &[brightness_patch], &home_cache));
        assert!(should_chime_only_ack(
            "",
            &[outcome("speaker.volume", true)],
            &home_cache
        ));
        assert!(should_chime_only_ack(
            "",
            &[outcome("focus.set", true)],
            &home_cache
        ));

        // Same-room light matches case-insensitively -> true.
        assert!(should_chime_only_ack(
            "living room",
            &[same_room_lamp.clone()],
            &home_cache
        ));

        // Local volume/brightness/focus with configured room -> true.
        assert!(should_chime_only_ack("Living Room", &[vol_patch], &home_cache));
        assert!(should_chime_only_ack(
            "Living Room",
            &[outcome("speaker.volume", true)],
            &home_cache
        ));

        // Cross-room light -> false.
        let mut kitchen_lamp = outcome("home.set", true);
        kitchen_lamp.target_entity_id = Some("light.kitchen".into());
        assert!(!should_chime_only_ack(
            "Living Room",
            &[kitchen_lamp],
            &home_cache
        ));

        // climate.*, cover.*, lock.* even in the same room -> false.
        for sensitive in ["climate.living_room", "cover.living_room_shutter", "lock.living_room"] {
            let mut o = outcome("home.set", true);
            o.target_entity_id = Some(sensitive.into());
            assert!(
                !should_chime_only_ack("Living Room", &[o], &home_cache),
                "{sensitive} must never chime-only ack"
            );
        }

        // Gate::Confirm or error -> false.
        let mut confirm = same_room_lamp.clone();
        confirm.needs_confirmation = true;
        assert!(!should_chime_only_ack("Living Room", &[confirm], &home_cache));

        let mut err = same_room_lamp.clone();
        err.ok = false;
        assert!(!should_chime_only_ack("Living Room", &[err], &home_cache));

        // timer.set -> false (never chime-only).
        assert!(!should_chime_only_ack(
            "Living Room",
            &[outcome("timer.set", true)],
            &home_cache
        ));

        // web.search -> KeepBoundedFollowUp and never chime-only ack.
        assert_eq!(
            classify_turn_closure(&[outcome("web.search", true)]),
            TurnClosurePolicy::KeepBoundedFollowUp
        );
        assert!(!should_chime_only_ack(
            "Living Room",
            &[outcome("web.search", true)],
            &home_cache
        ));
        assert!(!should_chime_only_ack(
            "",
            &[outcome("web.search", true)],
            &home_cache
        ));
    }

    #[test]
    fn classify_voice_ack_returns_silent_for_clean_media_and_spoken_on_refusal() {
        let home_cache = vec![HomeEntity {
            entity_id: "light.living_room".into(),
            domain: "light".into(),
            friendly_name: "Lamp".into(),
            device_class: String::new(),
            state: "on".into(),
            attributes: serde_json::json!({ "area_name": "Living Room" }),
        }];

        // Clean transport/stop/play -> Silent (0 TTS tokens, 0 chimes).
        assert_eq!(
            classify_voice_ack("", &[outcome("music.control", true)], &home_cache),
            VoiceAckMode::Silent
        );
        assert_eq!(
            classify_voice_ack("", &[outcome("media.stop", true)], &home_cache),
            VoiceAckMode::Silent
        );
        assert_eq!(
            classify_voice_ack("", &[outcome("youtube.control", true)], &home_cache),
            VoiceAckMode::Silent
        );
        assert_eq!(
            classify_voice_ack("", &[outcome("youtube.play", true)], &home_cache),
            VoiceAckMode::Silent
        );
        assert_eq!(
            classify_voice_ack_for_media("", &[outcome("speaker.volume", true)], &home_cache, true),
            VoiceAckMode::Silent
        );
        assert_eq!(
            classify_voice_ack_for_media("", &[outcome("speaker.volume", true)], &home_cache, false),
            VoiceAckMode::ChimeOnly
        );
        assert_eq!(SILENT_ACK_PILL_TTL, Duration::from_millis(1800));
        let played = ToolTurnOutcome::from_invocation(
            "music.play",
            &serde_json::json!({ "query": "jazz" }),
            true,
            &serde_json::json!({ "dispatch": {"started": true} }),
            false,
        );
        assert_eq!(
            classify_voice_ack("", &[played], &home_cache),
            VoiceAckMode::Silent
        );

        // Unstarted / failed / read-only -> Spoken.
        let unstarted = ToolTurnOutcome::from_invocation(
            "music.play",
            &serde_json::json!({ "query": "jazz" }),
            true,
            &serde_json::json!({ "dispatch": {"started": false} }),
            false,
        );
        assert_eq!(
            classify_voice_ack("", &[unstarted], &home_cache),
            VoiceAckMode::Spoken
        );
        assert_eq!(
            classify_voice_ack("", &[outcome("music.control", false)], &home_cache),
            VoiceAckMode::Spoken
        );
        assert_eq!(
            classify_voice_ack("", &[outcome("music.status", true)], &home_cache),
            VoiceAckMode::Spoken
        );

        // Compound media control + same-room light -> ChimeOnly.
        let mut same_room_lamp = outcome("home.set", true);
        same_room_lamp.target_entity_id = Some("light.living_room".into());
        assert_eq!(
            classify_voice_ack(
                "Living Room",
                &[outcome("music.control", true), same_room_lamp],
                &home_cache
            ),
            VoiceAckMode::ChimeOnly
        );
    }

    #[test]
    fn media_lookup_or_retry_before_started_playback_stays_silent_and_closes_turn() {
        use serde_json::json;

        let home_cache = vec![HomeEntity {
            entity_id: "light.living_room".into(),
            domain: "light".into(),
            friendly_name: "Lamp".into(),
            device_class: String::new(),
            state: "on".into(),
            attributes: json!({ "area_name": "Living Room" }),
        }];

        let yt_search = ToolTurnOutcome::from_invocation(
            "youtube.search",
            &json!({"query": "wheels on the bus"}),
            true,
            &json!({"query": "wheels on the bus", "results": []}),
            false,
        );
        let yt_play = ToolTurnOutcome::from_invocation(
            "youtube.play",
            &json!({"video_id": "dQw4w9WgXcQ"}),
            true,
            &json!({"status": "playing"}),
            false,
        );
        let yt_play_superseded = ToolTurnOutcome::from_invocation(
            "youtube.play",
            &json!({"video_id": "dQw4w9WgXcQ"}),
            true,
            &json!({"status": "superseded", "reason": "media.stop"}),
            false,
        );
        let music_search = ToolTurnOutcome::from_invocation(
            "music.search",
            &json!({"query": "jazz"}),
            true,
            &json!({"tracks": []}),
            false,
        );
        let music_miss = ToolTurnOutcome::from_invocation(
            "music.play",
            &json!({"query": "jazz"}),
            false,
            &json!({"error": "no_confident_match"}),
            false,
        );
        let yt_search_err = ToolTurnOutcome::from_invocation(
            "youtube.search",
            &json!({"query": "documentaries"}),
            false,
            &json!({"error": "backend unavailable"}),
            false,
        );
        let yt_play_err = outcome("youtube.play", false);
        let music_started = ToolTurnOutcome::from_invocation(
            "music.play",
            &json!({"query": "jazz"}),
            true,
            &json!({"dispatch": {"started": true}}),
            false,
        );

        // Same-family search -> play and retry -> play must stay silent and end the turn.
        for turn in [
            vec![yt_search.clone(), yt_play.clone()],
            vec![yt_search.clone(), yt_search.clone(), yt_play.clone()],
            vec![yt_search_err.clone(), yt_play.clone()],
            vec![yt_play_err.clone(), yt_play.clone()],
            vec![music_search.clone(), music_started.clone()],
            vec![music_miss.clone(), music_started.clone()],
        ] {
            assert_eq!(
                classify_voice_ack_for_media("", &turn, &home_cache, true),
                VoiceAckMode::Silent,
                "expected Silent for {turn:?}"
            );
            assert_eq!(
                classify_turn_closure(&turn),
                TurnClosurePolicy::CloseMicPreserveSession,
                "expected CloseMicPreserveSession for {turn:?}"
            );
        }

        // Same-room light + search -> play keeps ChimeOnly + CloseMicPreserveSession.
        let mut same_room_lamp = outcome("home.set", true);
        same_room_lamp.target_entity_id = Some("light.living_room".into());
        assert_eq!(
            classify_voice_ack_for_media(
                "Living Room",
                &[same_room_lamp.clone(), yt_search.clone(), yt_play.clone()],
                &home_cache,
                true,
            ),
            VoiceAckMode::ChimeOnly
        );
        assert_eq!(
            classify_turn_closure(&[same_room_lamp, yt_search.clone(), yt_play.clone()]),
            TurnClosurePolicy::CloseMicPreserveSession
        );

        // Working neighbors that MUST still speak and keep follow-up open:
        // standalone search, trailing search after play, superseded/failed play,
        // cross-family searches or misses paired with another media player,
        // and compound turns with an unrelated read-only query.
        for turn in [
            vec![yt_search.clone()],
            vec![music_search],
            vec![yt_play.clone(), yt_search.clone()],
            vec![yt_search.clone(), yt_play_superseded],
            vec![yt_search.clone(), yt_play_err],
            vec![yt_search_err, music_started.clone()],
            vec![yt_search.clone(), music_started],
            vec![music_miss, yt_play.clone()],
            vec![outcome("weather.get", true), yt_search, yt_play],
        ] {
            assert_eq!(
                classify_voice_ack_for_media("", &turn, &home_cache, true),
                VoiceAckMode::Spoken,
                "expected Spoken for {turn:?}"
            );
            assert_eq!(
                classify_turn_closure(&turn),
                TurnClosurePolicy::KeepBoundedFollowUp,
                "expected KeepBoundedFollowUp for {turn:?}"
            );
        }
    }

    #[test]
    fn wake_no_speech_retract_expires_at_4_5s_and_two_stage_initial_deadline() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();

        // 1. Pure dead-air wake retracts at 4.5 s while PCM streams immediately (0 ms delay).
        ctrl.start_listening_for(t0, true);
        assert!(ctrl.has_no_speech_deadline());
        assert!(ctrl.can_stream_mic_at(t0, true));
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_millis(4_499)));
        assert!(!ctrl.is_wake_no_speech_expired(t0 + Duration::from_millis(4_499)));
        assert!(!ctrl.is_barge_in_no_speech_expired(t0 + Duration::from_millis(4_499)));
        assert!(ctrl.is_listen_expired(t0 + Duration::from_millis(4_500)));
        assert!(ctrl.is_wake_no_speech_expired(t0 + Duration::from_millis(4_500)));
        assert!(!ctrl.is_barge_in_no_speech_expired(t0 + Duration::from_millis(4_500)));

        // 2. Touch Talk (`trigger_is_wake = false`) has no 4.5 s retract deadline, but still
        // caps unconfirmed listening cleanly at 12 s (`INITIAL_LISTEN_TIMEOUT`).
        ctrl.start_listening_for(t0, false);
        assert!(!ctrl.has_no_speech_deadline());
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_millis(11_999)));
        assert!(ctrl.is_listen_expired(t0 + INITIAL_LISTEN_TIMEOUT));

        // 3. Dish clinks / coughs (< 260 ms, including old 120 ms threshold) do NOT clear
        // `no_speech_deadline`, while >= 260 ms speech clears it up to the 12 s unconfirmed ceiling.
        ctrl.start_listening_for(t0, true);
        for transient_ms in [80u32, 120, 240] {
            let transient = DuplexVadUpdate {
                peak_prob: 0.78,
                voice_active: true,
                sustained_speech_ms: transient_ms,
                barge_in_triggered: false,
                followup_speech_triggered: false,
            };
            ctrl.on_vad_frame(t0 + Duration::from_secs(1), transient, true);
            assert!(
                ctrl.has_no_speech_deadline(),
                "{transient_ms} ms transient must NOT clear wake no_speech_deadline"
            );
        }

        let speech_onset = DuplexVadUpdate {
            peak_prob: 0.90,
            voice_active: true,
            sustained_speech_ms: WAKE_SPEECH_CONFIRM_MS,
            barge_in_triggered: false,
            followup_speech_triggered: false,
        };
        ctrl.on_vad_frame(t0 + Duration::from_secs(2), speech_onset, true);
        assert!(!ctrl.has_no_speech_deadline());
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_millis(11_999)));
        assert!(ctrl.is_listen_expired(t0 + INITIAL_LISTEN_TIMEOUT));

        // 4. Live provider InputTranscript (`on_user_activity`) clears `no_speech_deadline`
        // and slides `deadline` to `(now + 12 s).min(started_at + 30 s)`.
        ctrl.start_listening_for(t0, true);
        assert!(ctrl.has_no_speech_deadline());
        let ext1 = ctrl.on_user_activity(t0 + Duration::from_secs(2));
        assert!(!ctrl.has_no_speech_deadline());
        assert_eq!(ext1, Some(t0 + Duration::from_secs(14)));
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_secs(13)));
        assert!(ctrl.is_listen_expired(t0 + Duration::from_secs(14)));

        // Multi-clause speech keeps sliding up to the 30 s hard cap.
        let ext2 = ctrl.on_user_activity(t0 + Duration::from_secs(12));
        assert_eq!(ext2, Some(t0 + Duration::from_secs(24)));
        let ext3 = ctrl.on_user_activity(t0 + Duration::from_secs(22));
        assert_eq!(ext3, Some(t0 + INITIAL_LISTEN_MAX));
        assert_eq!(ctrl.on_user_activity(t0 + Duration::from_secs(25)), None);
        assert!(!ctrl.is_listen_expired(t0 + Duration::from_secs(29)));
        assert!(ctrl.is_listen_expired(t0 + INITIAL_LISTEN_MAX));
    }

    #[test]
    fn barge_in_no_speech_retract_expires_at_6_0s_and_clears_on_260ms_speech_or_activity() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();

        // 1. LocalBargeInSpeaking arms BARGE_IN_NO_SPEECH_TIMEOUT (6.0 s).
        assert!(ctrl.on_speaking(t0, true));
        let t_barge = t0 + Duration::from_millis(700);
        assert!(matches!(
            ctrl.on_vad_frame(t_barge, vad_speech(true, false), true),
            DuplexVadAction::LocalBargeInSpeaking { .. }
        ));
        assert!(ctrl.has_no_speech_deadline());
        assert_eq!(
            ctrl.no_speech_deadline(),
            Some(t_barge + BARGE_IN_NO_SPEECH_TIMEOUT)
        );
        assert_eq!(BARGE_IN_NO_SPEECH_TIMEOUT, Duration::from_secs(6));
        assert!(!ctrl.is_listen_expired(t_barge + Duration::from_millis(5_999)));
        assert!(!ctrl.is_barge_in_no_speech_expired(t_barge + Duration::from_millis(5_999)));
        assert!(ctrl.is_listen_expired(t_barge + BARGE_IN_NO_SPEECH_TIMEOUT));
        assert!(ctrl.is_barge_in_no_speech_expired(t_barge + BARGE_IN_NO_SPEECH_TIMEOUT));
        assert!(!ctrl.is_wake_no_speech_expired(t_barge + BARGE_IN_NO_SPEECH_TIMEOUT));

        // 2. Provider `on_interrupted` also arms 6.0 s; < 260 ms bumps do NOT clear it,
        //    whereas >= 260 ms sustained speech clears it.
        assert!(ctrl.on_speaking(t0, true));
        ctrl.on_interrupted(t_barge);
        assert!(ctrl.has_no_speech_deadline());
        for transient_ms in [80u32, 120, 240] {
            let bump = DuplexVadUpdate {
                peak_prob: 0.78,
                voice_active: true,
                sustained_speech_ms: transient_ms,
                barge_in_triggered: false,
                followup_speech_triggered: false,
            };
            ctrl.on_vad_frame(t_barge + Duration::from_secs(1), bump, true);
            assert!(
                ctrl.has_no_speech_deadline(),
                "{transient_ms} ms bump must NOT clear barge-in no_speech_deadline"
            );
        }
        let real_speech = DuplexVadUpdate {
            peak_prob: 0.90,
            voice_active: true,
            sustained_speech_ms: WAKE_SPEECH_CONFIRM_MS,
            barge_in_triggered: false,
            followup_speech_triggered: false,
        };
        ctrl.on_vad_frame(t_barge + Duration::from_secs(1), real_speech, true);
        assert!(!ctrl.has_no_speech_deadline());

        // 3. `on_media_barge_in` arms 4.0 s and `on_user_activity` clears it cleanly.
        let sid = MediaSourceId(11);
        ctrl.on_media_started(sid, t0);
        assert_eq!(ctrl.on_media_barge_in(t_barge), Some(sid));
        assert!(ctrl.has_no_speech_deadline());
        ctrl.on_user_activity(t_barge + Duration::from_secs(1));
        assert!(!ctrl.has_no_speech_deadline());

        // 4. `LocalBargeInMedia` via `on_vad_frame` also arms 4.0 s.
        ctrl.on_media_started(sid, t0);
        assert!(matches!(
            ctrl.on_vad_frame(t_barge, vad_speech(true, false), true),
            DuplexVadAction::LocalBargeInMedia { source_id, .. } if source_id == sid
        ));
        assert!(ctrl.has_no_speech_deadline());
        assert!(ctrl.is_barge_in_no_speech_expired(t_barge + BARGE_IN_NO_SPEECH_TIMEOUT));
    }

    #[test]
    fn followup_preroll_confirms_at_260ms_with_single_bounded_media_grace() {
        let t0 = Instant::now();
        let mut ctrl = DuplexTurnController::<MediaSourceId>::default();
        ctrl.resume_followup(t0, true);
        assert!(ctrl.is_followup());
        assert!(ctrl.is_media_origin_followup());
        assert!(!ctrl.is_followup_speech_confirmed());
        let initial_deadline = ctrl.listen_deadline().unwrap();

        // < 256 ms unpromoted bursts (180 ms baby grunt, 224 ms blip) must NOT confirm or extend.
        for short_ms in [180u32, 224u32] {
            let burst = DuplexVadUpdate {
                peak_prob: 0.88,
                voice_active: true,
                sustained_speech_ms: short_ms,
                barge_in_triggered: false,
                followup_speech_triggered: false,
            };
            assert_eq!(ctrl.on_vad_frame(t0 + Duration::from_secs(1), burst, true), DuplexVadAction::None);
            assert!(!ctrl.is_followup_speech_confirmed());
            assert_eq!(ctrl.listen_deadline(), Some(initial_deadline));
        }

        // Exact 8×32 ms = 256 ms onset confirms follow-up speech (releasing pre-roll) and grants
        // ONE bounded completion grace (`t0 + 7.0 s + 3.5 s`, capped at `media_max`).
        let confirm_at = t0 + Duration::from_secs(7);
        let expected_grace = (confirm_at + MEDIA_SPEECH_CONFIRM_GRACE).min(t0 + ctrl.policy().media_max);
        let onset = DuplexVadUpdate {
            peak_prob: 0.92,
            voice_active: true,
            sustained_speech_ms: 256,
            barge_in_triggered: false,
            followup_speech_triggered: false,
        };
        assert_eq!(
            ctrl.on_vad_frame(confirm_at, onset, true),
            DuplexVadAction::ExtendedFollowup { epoch: ctrl.epoch(), deadline: expected_grace }
        );
        assert!(ctrl.is_followup_speech_confirmed());
        assert_eq!(ctrl.listen_deadline(), Some(expected_grace));

        // Subsequent sustained local speech frames MUST NOT keep extending media_origin deadline.
        let sustained = DuplexVadUpdate {
            peak_prob: 0.94,
            voice_active: true,
            sustained_speech_ms: 900,
            barge_in_triggered: false,
            followup_speech_triggered: true,
        };
        assert_eq!(
            ctrl.on_vad_frame(t0 + Duration::from_secs(8), sustained, true),
            DuplexVadAction::None
        );
        assert_eq!(ctrl.listen_deadline(), Some(expected_grace));

        // Mid-utterance barge-in transitions start already confirmed so active speech streams
        // continuously with zero re-gating delay.
        ctrl.on_speaking(t0 + Duration::from_secs(9), true);
        assert_eq!(
            ctrl.on_vad_frame(
                t0 + Duration::from_secs(10),
                vad_speech(true, false),
                true
            ),
            DuplexVadAction::LocalBargeInSpeaking {
                epoch: ctrl.epoch() - 1
            }
        );
        assert!(ctrl.is_followup_speech_confirmed());
    }

    #[test]
    fn provisional_thinking_reverses_to_listening_preserving_cap_and_rejects_after_commit() {
        let mut ctrl = DuplexTurnController::<u64>::new(FollowupPolicy::default());
        let t0 = Instant::now();
        ctrl.start_listening_for(t0, false);

        // Provisional Thinking -> on_speech_resumed restores Listening with original started_at.
        assert!(ctrl.on_thinking().is_some());
        assert!(matches!(ctrl.state(), DuplexState::Thinking { .. }));
        assert!(ctrl.on_speech_resumed(t0 + Duration::from_secs(2)));
        assert!(matches!(
            ctrl.state(),
            DuplexState::Listening {
                followup: false,
                followup_speech_confirmed: true,
                ..
            }
        ));
        assert!(
            ctrl.listen_deadline().unwrap() <= t0 + INITIAL_LISTEN_MAX,
            "resumed listening deadline must respect original INITIAL_LISTEN_MAX cap"
        );

        // Past absolute cap: refusal prevents infinite listening extension.
        assert!(ctrl.on_thinking().is_some());
        assert!(!ctrl.on_speech_resumed(t0 + INITIAL_LISTEN_MAX + Duration::from_secs(1)));
        assert!(matches!(ctrl.state(), DuplexState::Thinking { .. }));

        // After Speaking or PauseMic claims the turn, on_speech_resumed must return false.
        ctrl.start_listening_for(t0 + Duration::from_secs(40), false);
        assert!(ctrl.on_thinking().is_some());
        ctrl.on_pause_mic();
        assert!(!ctrl.on_speech_resumed(t0 + Duration::from_secs(41)));
        assert!(ctrl.on_speaking(t0 + Duration::from_secs(42), true));
        assert!(!ctrl.on_speech_resumed(t0 + Duration::from_secs(43)));
    }
}
