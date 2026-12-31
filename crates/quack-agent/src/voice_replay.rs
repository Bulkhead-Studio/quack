// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Silent voice transport tests with synthetic 16 kHz input, production tool schemas,
//! and simulated effects. The same PCM clock and event collector run on Grok and GPT.
//! Tool arguments and transcripts stay private in fixture mode.

mod catalog;
mod choice;

use crate::voice::room::{
    Admission, LOCAL_COMMIT_SILENCE_MS, MAX_RECOGNITION_WAIT_MS, admit, recognition_budget_ms,
};
use crate::voice::{
    ToolDefinition, VoiceEvent, VoiceSession, VoiceSessionConfig, WavStats,
    write_and_analyze_pcm16_wav,
};
use crate::voice_openai_codex::{
    CodexVoiceConnectOptions, DEFAULT_CODEX_LIVE_MODEL, DEFAULT_CODEX_LIVE_VOICE,
    OpenAiCodexLiveSession,
};
use crate::voice_xai_grok::{
    DEFAULT_XAI_LIVE_MODEL, GrokRealtimeVoiceSession, XaiLiveError, XaiVoiceConnectOptions,
    resolve_xai_live_voice,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

/// Keep the same collector on both sides of a paired trial. Older transports
/// cannot emit revisions. Newer VoiceEvent types supply the inherent method,
/// which Rust resolves before this fallback.
pub(crate) fn input_revision(event: VoiceEvent) -> Option<String> {
    #[allow(dead_code)]
    trait LegacyEvent {
        fn into_input_revision(self) -> Option<String>;
    }
    impl LegacyEvent for VoiceEvent {
        fn into_input_revision(self) -> Option<String> {
            None
        }
    }
    event.into_input_revision().filter(|text| !text.trim().is_empty())
}

/// Summary of the `0 dB` silent Grok Voice verification spike.
/// All event times and `connect_ms` use the same monotonic origin just before connecting.
/// Missing events are null. `input_audio_ms` is the fixture duration without padding.
#[derive(Debug, Clone, serde::Serialize)]
pub struct XaiVoiceSpikeReport {
    pub model: String,
    pub voice: String,
    pub connected: bool,
    pub connect_ms: u64,
    pub input_audio_ms: Option<u64>,
    pub saw_input_speech: bool,
    pub input_speech_started_ms: Option<u64>,
    pub end_of_speech_ms: Option<u64>,
    pub saw_input_transcript: bool,
    pub input_transcript_class: crate::TranscriptClass,
    pub output_transcript_class: crate::TranscriptClass,
    pub first_audio_ms: Option<u64>,
    pub first_tool_ms: Option<u64>,
    pub turn_complete: bool,
    /// Only true after a clean, bounded WAV observation with no speech or response activity.
    pub silent_observation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_match: Option<bool>,
    pub output_transcript: String,
    pub tool_calls: Vec<Value>,
    pub premature_turn_completes: u32,
    pub audio_wav_path: String,
    pub audio_stats: WavStats,
    pub errors: Vec<String>,
}

/// Run a `0 dB` silent verification spike against Grok Voice (`wss://api.x.ai/v1/realtime`):
/// mints a client secret from `xai_oauth`, sends one short text prompt, saves decoded 24 kHz
/// PCM16 audio to WAV on disk, and closes cleanly with zero speaker output.
pub async fn run_xai_voice_spike(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    model: Option<&str>,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    run_xai_voice_spike_with_prompt(state_dir, out_dir, voice, model, None, false).await
}

/// Options for [`run_xai_voice_spike_with_options`].
#[derive(Debug, Clone, Default)]
pub struct XaiVoiceSpikeOptions<'a> {
    pub model: Option<&'a str>,
    pub prompt: Option<&'a str>,
    /// Synthetic audio only. The fixture is streamed to xAI instead of sending text.
    pub input_wav: Option<&'a Path>,
    /// Match locally against one query or subject. Never sent to the model.
    pub expected_query: Option<&'a str>,
    pub with_sounds_tool: bool,
    pub prod_facade: bool,
}

const SPIKE_FRAME_MS: u32 = 20;
const SPIKE_FRAME_BYTES: usize = SPIKE_FRAME_MS as usize * crate::voice::PCM16_16K_BYTES_PER_MS;
const MAX_SPIKE_PCM: usize = 30_000 * crate::voice::PCM16_16K_BYTES_PER_MS;
const MAX_SPIKE_WAV: usize = MAX_SPIKE_PCM + 64 * 1024;

impl XaiVoiceSpikeOptions<'_> {
    fn load_fixture(&self) -> Result<Option<Vec<u8>>, XaiLiveError> {
        use std::io::Read;

        if self.expected_query.is_some_and(|q| {
            self.input_wav.is_none() || q.len() > 512 || !q.chars().any(char::is_alphanumeric)
        }) {
            return Err(XaiLiveError::Protocol(
                "--expected-query requires --input-wav and words up to 512 bytes".into(),
            ));
        }
        let Some(path) = self.input_wav else {
            return Ok(None);
        };
        if self.prompt.is_some() {
            return Err(XaiLiveError::Protocol(
                "--prompt and --input-wav are mutually exclusive".into(),
            ));
        }
        let read_error = |_| XaiLiveError::Transport("cannot read --input-wav".into());
        let meta = std::fs::metadata(path).map_err(read_error)?;
        if !meta.is_file() || meta.len() > MAX_SPIKE_WAV as u64 {
            return Err(XaiLiveError::Protocol(
                "expected a regular WAV file up to 30 s".into(),
            ));
        }
        let mut wav = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(path)
            .map_err(read_error)?
            .take(MAX_SPIKE_WAV as u64 + 1)
            .read_to_end(&mut wav)
            .map_err(read_error)?;
        let pcm = decode_spike_wav(&wav).ok_or_else(|| {
            XaiLiveError::Protocol("expected a nonempty 16 kHz mono PCM16 WAV up to 30 s".into())
        })?;
        Ok(Some(pcm.to_vec()))
    }
}

// Sound Pack validation caps effects at 4.8 s. Match the shared encoder's PCM format
// exactly, but allow longer speech and padded metadata chunks on either side of data.
fn decode_spike_wav(wav: &[u8]) -> Option<&[u8]> {
    let (header, mut rest) = wav.split_at_checked(12)?;
    if wav.len() > MAX_SPIKE_WAV
        || &header[..4] != b"RIFF"
        || &header[8..] != b"WAVE"
        || u32::from_le_bytes(header[4..8].try_into().ok()?) as usize != wav.len() - 8
    {
        return None;
    }
    let canonical = crate::sounds_pipeline::encode_pcm16_wav(&[], 16_000, 1);
    let mut fmt = false;
    let mut pcm = None;
    while !rest.is_empty() {
        let (head, payload) = rest.split_at_checked(8)?;
        let len = u32::from_le_bytes(head[4..].try_into().ok()?) as usize;
        let (chunk, tail) = payload.split_at_checked(len)?;
        rest = tail.get(len % 2..)?;
        match &head[..4] {
            b"fmt " if !fmt && chunk.get(..16)? == &canonical[20..36] => fmt = true,
            b"data"
                if fmt && pcm.is_none() && (2..=MAX_SPIKE_PCM).contains(&len) && len % 2 == 0 =>
            {
                pcm = Some(chunk);
            }
            b"fmt " | b"data" => return None,
            _ => {}
        }
    }
    pcm
}

fn spike_frames(pcm: &[u8]) -> impl Iterator<Item = [u8; SPIKE_FRAME_BYTES]> + '_ {
    let silence = [0; SPIKE_FRAME_BYTES];
    let frames = pcm.chunks(SPIKE_FRAME_BYTES).map(move |chunk| {
        let mut frame = silence;
        frame[..chunk.len()].copy_from_slice(chunk);
        frame
    });
    let tail = LOCAL_COMMIT_SILENCE_MS.div_ceil(SPIKE_FRAME_MS);
    std::iter::repeat_n(silence, (200 / SPIKE_FRAME_MS) as usize)
        .chain(frames)
        .chain(std::iter::repeat_n(silence, tail as usize))
}

fn spike_query_matches(expected: &str, actual: &str) -> bool {
    let words = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<HashSet<_>>()
    };
    let expected = words(expected);
    !expected.is_empty() && expected.is_subset(&words(actual))
}

fn exact_game_reply(expected: &str, actual: &str) -> bool {
    use crate::voice::spoken::key;
    let expected = key(expected);
    !expected.is_empty() && expected == key(actual)
}

#[test]
fn a_negated_or_echoed_game_reply_is_not_the_agreed_answer() {
    for (answer, negation) in [
        ("rainbow", "not rainbow"),
        ("קשת", "לא קשת"),
        ("радуга", "не радуга"),
    ] {
        assert!(exact_game_reply(
            answer,
            &format!("{}!", answer.to_uppercase())
        ));
        assert!(!exact_game_reply(answer, negation));
        assert!(!exact_game_reply(answer, &format!("{answer} {answer}")));
    }
}

fn fixture_tool_call(
    tools: &[ToolDefinition],
    name: &str,
    arguments: &Value,
    expected: Option<&str>,
) -> Result<Value, &'static str> {
    let tool = tools
        .iter()
        .find(|t| t.name == name)
        .ok_or("undeclared_tool")?;
    // Tool strings, IDs and even captions can echo the utterance. Only retain schema enums.
    let mut args = json!({});
    if let Some(schema) = &tool.parameters {
        for field in ["action", "lang", "command", "reason", "app"] {
            if let Some(allowed) = schema["properties"][field]["enum"].as_array()
                && allowed.contains(&arguments[field])
            {
                args[field] = arguments[field].clone();
            }
        }
    }
    if name == "timer"
        && let Some(n @ 1..=86400) = arguments["duration_secs"].as_u64()
    {
        args["duration_secs"] = json!(n);
    }
    let mut record = json!({"name": tool.name, "arguments": args});
    if let Some(expected) = expected {
        let matched = match name {
            "music" => arguments["query"]
                .as_str()
                .is_some_and(|s| crate::music::matches_requested_song(expected, s)),
            "sounds" => arguments["subject"]
                .as_str()
                .is_some_and(|s| spike_query_matches(expected, s)),
            _ => arguments["query"]
                .as_str()
                .is_some_and(|s| spike_query_matches(expected, s)),
        };
        record["query_match"] = json!(matched);
    }
    Ok(record)
}

// Use the same per-turn script inference as the bridge. The fixture rubric and
// the language code in the file name are never visible to this function.
fn localize_fixture_receipt(
    mock: &mut Value,
    name: &str,
    arguments: &Value,
    heard: &str,
    subject: &str,
) {
    let langs = ["en".to_owned(), "he".to_owned(), "ru".to_owned()];
    let Some(lang) = crate::asr_filter::transcript_reply_language(heard, &langs).or_else(|| {
        arguments["lang"]
            .as_str()
            .filter(|tag| langs.iter().any(|s| s == tag))
    }) else {
        return;
    };
    if !mock.is_object() {
        return;
    }
    mock["reply_lang"] = json!(lang);
    if name == "sounds" && mock["presentation"]["playing"] == true {
        let title = match (subject.to_lowercase().as_str(), lang) {
            ("cat", "he") => "חתול",
            ("cat", "ru") => "кошка",
            ("duck", "he") => "ברווז",
            ("duck", "ru") => "утка",
            ("dog", "he") => "כלב",
            ("dog", "ru") => "собака",
            ("cow", "he") => "פרה",
            ("cow", "ru") => "корова",
            _ => subject,
        };
        mock["lead_in"] = json!(crate::voice::format_sound_lead_in(title, Some(lang)));
    }
}

#[derive(Clone, Copy)]
enum SpikeInput<'a> {
    Text(&'a str),
    Wav {
        pcm: &'a [u8],
        tools: &'a [ToolDefinition],
        expected_query: Option<&'a str>,
    },
}

impl SpikeInput<'_> {
    async fn send(self, session: &dyn VoiceSession) -> Result<(), String> {
        match self {
            Self::Text(prompt) => session.send_text(prompt).await,
            Self::Wav { pcm, .. } => {
                let mut ticks = tokio::time::interval(Duration::from_millis(SPIKE_FRAME_MS.into()));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                for frame in spike_frames(pcm) {
                    ticks.tick().await;
                    session
                        .send_pcm16_16k(&frame)
                        .await
                        .map_err(|_| "pcm_send_failed")?;
                }
                Ok(())
            }
        }
    }
}

fn spike_connect_options(wav: bool) -> XaiVoiceConnectOptions {
    let mut options = XaiVoiceConnectOptions::default();
    if wav {
        // One append per tick, including a zero-padded partial frame. No pending half-batch.
        options.uplink_batch_ms = SPIKE_FRAME_MS;
    }
    options
}

fn fixture_connection_error(mut error: XaiLiveError) -> XaiLiveError {
    match &mut error {
        XaiLiveError::QuotaExhausted { detail, .. }
        | XaiLiveError::AuthRefused { detail, .. }
        | XaiLiveError::MissingCredentials(detail)
        | XaiLiveError::Transport(detail)
        | XaiLiveError::Protocol(detail) => *detail = "fixture connection failed".into(),
    }
    error
}

#[derive(Default)]
struct SpikeCapture {
    tool_speech: crate::voice::tool_speech::ToolSpeech,
    sounds: Option<std::sync::Arc<catalog::Sounds>>,
    word_game: crate::voice::spoken::WordGame,
    redirect: crate::voice::spoken::Redirect,
    recording_retry: crate::music::RecordingRetry,
    timers: Option<std::sync::Arc<crate::state::TimerStore>>,
    timer_failed: bool,
    projected_music: bool,
    interrupt_after_ms: Option<u64>,
    interrupt_ms: Option<u64>,
    track: Option<catalog::Target>,
    dialogue: bool,
    choice_only: bool,
    native_ms: Option<u64>,
    local_lookup_ms: Option<u64>,
    playout_until: Option<Instant>,
    playout_samples: u64,
    followup: bool,
    awaiting_answer: bool,
    admission: Admission,
    granted_ms: Option<u64>,
    response_started_ms: Option<u64>,
    response_released: bool,
    input_speech_started_ms: Option<u64>,
    first_input_text_ms: Option<u64>,
    partial_word_ms: Option<u64>,
    final_input_text_ms: Option<u64>,
    last_input_text_ms: Option<u64>,
    last_word_ms: Option<u64>,
    input_finals: u32,
    completions: u32,
    end_of_speech_ms: Option<u64>,
    first_audio_ms: Option<u64>,
    first_voiced_ms: Option<u64>,
    voiced_ms: u64,
    clipped_samples: u64,
    last_audio_ms: Option<u64>,
    first_tool_ms: Option<u64>,
    turn_complete_at: Option<Instant>,
    silent_observation: bool,
    premature_turn_completes: u32,
    input_transcript: String,
    output_transcript: String,
    tool_calls: Vec<Value>,
    pcm24k: Vec<u8>,
}

impl SpikeCapture {
    // Mirrors commit_sound_over_youtube_opt for the isolated replay catalog.
    // This is an effect projection, never evidence of audible appliance playback.
    fn observe_music(&mut self, name: &str, args: &Value, reply: &Value, record: &Value) {
        match name {
            "music" if reply["ok"] == true && reply["status"] == "applied" => {
                match args["action"].as_str() {
                    Some("play" | "resume") => self.projected_music = true,
                    Some("stop" | "pause") => self.projected_music = false,
                    _ => {}
                }
            }
            "media_stop" if reply["ok"] == true && reply["status"] == "stopped" => {
                self.projected_music = false;
            }
            "sounds" if reply["presentation"]["playing"] == true
                && matches!(record["take"].as_str(), Some("initial" | "same" | "changed")) =>
            {
                self.projected_music = false;
            }
            _ => {}
        }
    }

    fn observe_onset(&mut self, interrupted: bool, ms: u64) {
        self.input_speech_started_ms.get_or_insert(ms);
        // A repeated VAD event doesn't retract an admitted transcription.
        // A true interruption retires its words, never past visible effects.
        if !interrupted && self.admission.allows_reply() {
            return;
        }
        if interrupted {
            self.partial_word_ms = None;
            self.last_word_ms = None;
            self.input_transcript.clear();
        }
        self.turn_complete_at = None;
        self.admission = Admission::Pending;
        self.granted_ms = None;
        self.response_started_ms = None;
    }

    /// Match the bridge. Replacement captions can measure ASR latency,
    /// but only a sanitized incremental transcript can extend recognition.
    fn observe_transcription(&mut self, text: &str, snapshot: bool, ms: u64) {
        if text.chars().any(char::is_alphanumeric) {
            self.first_input_text_ms.get_or_insert(ms);
            self.last_input_text_ms = Some(ms);
        }
        if snapshot {
            return;
        }
        if text.chars().any(char::is_alphanumeric) {
            self.last_word_ms = Some(ms);
        }
        self.admission.observe_words(text);
        self.input_transcript.push_str(text);
        if self.partial_word_ms.is_none()
            && self.final_input_text_ms.is_none()
            && self.input_transcript.len() <= 64 * 1024
        {
            let spoken = ["en".to_owned(), "he".to_owned(), "ru".to_owned()];
            let recognized = |s: &str| {
                crate::sanitize_input_transcript(s, &spoken)
                    .is_some_and(|words| !words.trim().is_empty())
            };
            if recognized(text) || recognized(&self.input_transcript) {
                self.partial_word_ms = Some(ms);
            }
        }
    }

    fn recognition_budget(&self, start: u64) -> u64 {
        recognition_budget_ms(
            self.partial_word_ms
                .is_some_and(|at| at.saturating_sub(start) < MAX_RECOGNITION_WAIT_MS),
        )
    }

    /// Observe admission without changing the provider's event stream or fake tool
    /// settlement. A late transcript cannot retroactively suppress an exposed action.
    fn observe_admission(&mut self, native: bool, ms: u64) {
        if native
            && self.final_input_text_ms.is_none()
            && (self.word_game.awaiting_cue()
                || crate::voice::spoken::WordGame::setup_prefix(&self.input_transcript))
        {
            return;
        }
        let spoken = ["en".to_owned(), "he".to_owned(), "ru".to_owned()];
        self.admission = if native && self.final_input_text_ms.is_none() {
            Admission::delegated_prefix(
                &self.input_transcript,
                &spoken,
                self.followup,
                self.awaiting_answer,
            )
        } else {
            admit(
                &self.input_transcript,
                &spoken,
                self.followup,
                self.awaiting_answer,
                native || self.admission == Admission::NativeRequest,
            )
        };
        if self.admission.allows_reply() {
            if self.dialogue && !native && self.final_input_text_ms.is_some() {
                self.word_game.observe(&self.input_transcript);
            }
            let wait = native
                && self.final_input_text_ms.is_none()
                && crate::voice::spoken::may_be_revised(&self.input_transcript);
            let remaining_wait = if wait {
                let elapsed = self
                    .last_word_ms
                    .map_or(0, |last| ms.saturating_sub(last));
                crate::voice::spoken::REVISION_WAIT_MS.saturating_sub(elapsed)
            } else {
                0
            };
            let grant = ms + remaining_wait;
            let earliest = self.granted_ms.map_or(grant, |old| old.min(grant));
            self.granted_ms = Some(earliest);
            self.response_released |= self
                .response_started_ms
                .is_some_and(|t| earliest.saturating_sub(t) < self.recognition_budget(t));
        } else if self.granted_ms.is_some_and(|at| at > ms) {
            self.granted_ms = None;
            self.response_released = false;
        }
    }

    fn observe_response(&mut self, ms: u64) {
        let first = *self.response_started_ms.get_or_insert(ms);
        self.response_released |= self.admission.allows_reply()
            && ms.max(self.granted_ms.unwrap_or(ms)).saturating_sub(first)
                < self.recognition_budget(first);
    }

    /// Count complete 10 ms windows above -48 dBFS. Keep packet timing and
    /// peaks separately so a click or a silent RTP packet cannot earn a fast answer.
    fn record_audio(&mut self, chunk: &[u8], ms: u64) -> Result<(), &'static str> {
        if chunk.len() % 2 != 0 || self.pcm24k.len() + chunk.len() > 30 * 48_000 {
            return Err("invalid_output_audio");
        }
        const FRAME: usize = 480;
        let carry = self.pcm24k.len() % FRAME;
        let offset = self.pcm24k.len() - carry;
        // Count from the same replay origin as packet arrival. A burst can
        // enqueue seconds of silence before the first audible 10 ms window.
        const SAMPLES_PER_MS: u64 = 24;
        let start = self.playout_samples.max(ms * SAMPLES_PER_MS);
        self.playout_samples = start + chunk.len() as u64 / 2;
        let now = Instant::now();
        let queued = self.playout_until.unwrap_or(now).max(now);
        self.playout_until = Some(queued + Duration::from_secs_f64(chunk.len() as f64 / 48_000.0));
        self.first_audio_ms.get_or_insert(ms);
        self.last_audio_ms = Some(ms);
        self.pcm24k.extend_from_slice(chunk);
        self.clipped_samples += chunk
            .chunks_exact(2)
            .filter(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() >= 32_760)
            .count() as u64;
        for (i, frame) in self.pcm24k[offset..].chunks_exact(FRAME).enumerate() {
            let mut above_floor = 0;
            let mut energy = 0i64;
            for s in frame.chunks_exact(2) {
                let sample = i64::from(i16::from_le_bytes([s[0], s[1]]));
                energy += sample * sample;
                above_floor += u32::from(sample.abs() >= 65);
            }
            if above_floor >= 24 && energy >= 130 * 130 * 240 {
                let intra = (i * FRAME).saturating_sub(carry) as u64 / 2;
                self.first_voiced_ms
                    .get_or_insert((start + intra) / SAMPLES_PER_MS);
                self.voiced_ms += 10;
            }
        }
        Ok(())
    }

    fn saw_input_speech(&self) -> bool {
        self.input_speech_started_ms.is_some()
            || self.end_of_speech_ms.is_some()
            || self.first_input_text_ms.is_some()
    }

    fn interrupt_due(&self, now_ms: u64) -> bool {
        self.dialogue
            && self.interrupt_ms.is_none()
            && self.response_released
            && self.voiced_ms >= 60
            && now_ms * 24 < self.playout_samples
            && self
                .interrupt_after_ms
                .zip(self.first_voiced_ms)
                .is_some_and(|(after, start)| now_ms >= start + after)
    }

    fn finished(&mut self, wav: bool, since_sent: Duration) -> Result<bool, &'static str> {
        if let Some(done) = self.turn_complete_at {
            if self.dialogue {
                // Tools can complete locally and audio can arrive far faster than it
                // plays. Observe the tail and leave a natural gap after simulated drain.
                let settle = if self.first_audio_ms.is_none() || self.final_input_text_ms.is_none()
                {
                    Duration::from_millis(1_200)
                } else {
                    Duration::from_millis(350)
                };
                return Ok(done.elapsed() >= settle
                    && self
                        .playout_until
                        .is_none_or(|t| Instant::now() >= t + Duration::from_millis(250)));
            }
            // The final input transcript can arrive after response.done.
            return Ok(!wav
                || (!self.input_transcript.is_empty() && self.end_of_speech_ms.is_some())
                || done.elapsed() >= Duration::from_millis(750));
        }
        if wav
            && since_sent >= Duration::from_secs(3)
            && !self.saw_input_speech()
            && self.input_transcript.is_empty()
            && self.output_transcript.is_empty()
            && self.first_audio_ms.is_none()
            && self.first_tool_ms.is_none()
        {
            self.silent_observation = true;
            return Ok(true);
        }
        if since_sent >= Duration::from_secs(15) {
            // A connected model may intentionally ignore an overheard remark. This
            // is only an observation. The scenario decides if silence was correct.
            if self.dialogue
                && self.saw_input_speech()
                && self.first_tool_ms.is_none()
                && self.first_audio_ms.is_none()
                && self.output_transcript.is_empty()
                && self.completions == 0
            {
                self.silent_observation = true;
                return Ok(true);
            }
            return Err("response_timeout");
        }
        Ok(false)
    }

    async fn run(
        &mut self,
        session: &dyn VoiceSession,
        input: SpikeInput<'_>,
        started: Instant,
        last_played_subject: &mut String,
    ) -> Result<(), String> {
        let wav = matches!(input, SpikeInput::Wav { .. });
        let sent = std::sync::OnceLock::new();
        let dialogue = self.dialogue;
        let offer_endpoint =
            dialogue && wav && !self.choice_only && session.backend_name() == "openai-codex-webrtc";
        // Poll upload and receive independently. Cancelling next_event on every PCM
        // tick could lose a partially processed tool batch, and serial replay biases latency.
        let upload = async {
            input.send(session).await?;
            // The fixture already sent a full second of paced silence. No
            // reference words, expected action or language enter this signal.
            if offer_endpoint {
                session
                    .commit_audio_guarded(std::sync::Arc::new(|enqueue| {
                        enqueue()?;
                        Ok(true)
                    }))
                    .await
                    .map_err(|_| "pcm_send_failed")?;
            }
            let _ = sent.set(Instant::now());
            Ok::<(), String>(())
        };
        let drain = async {
            let mut timer_effects = crate::voice::TimerEffects::default();
            let mut only_silent = true;
            let mut unmatched_song = false;
            loop {
                if let Some(at) = sent.get() {
                    let ms = started.elapsed().as_millis() as u64;
                    if self.interrupt_due(ms) {
                        // Exercise the same interrupt entry point as local barge-in.
                        // Only break the virtual playback when speech is still queued.
                        tokio::time::timeout(Duration::from_secs(2), session.interrupt())
                            .await
                            .map_err(|_| "interrupt_failed")?
                            .map_err(|_| "interrupt_failed")?;
                        self.interrupt_ms = Some(ms);
                        return Ok::<(), String>(());
                    }
                    if self.finished(wav, at.elapsed())? {
                        return Ok(());
                    }
                }
                let event = match session.next_event(Duration::from_millis(100)).await {
                    Ok(Some(event)) => event,
                    Ok(None) => return Err("connection_closed".into()),
                    Err(e) if e.ends_with(" next_event timed out") => continue,
                    Err(e) => return Err(if wav { "receive_failed".into() } else { e }),
                };
                let ms = started.elapsed().as_millis() as u64;
                if let VoiceEvent::OutputTranscript(t) = &event {
                    self.tool_speech.observe(t);
                }
                if matches!(
                    event,
                    VoiceEvent::AudioPcm24k(_)
                        | VoiceEvent::OutputTranscript(_)
                        | VoiceEvent::ToolCall { .. }
                        | VoiceEvent::TurnComplete
                ) {
                    self.observe_response(ms);
                    if self.choice_only {
                        // The displayed game owns the move. A provider proposal is
                        // never a transcript and never changes the fixture state.
                        if let VoiceEvent::ToolCall { call_id, .. } = event {
                            session
                                .settle_tool_call_batch(&[call_id])
                                .await
                                .map_err(|_| "tool_reply_failed")?;
                        }
                        continue;
                    }
                }
                match event {
                    VoiceEvent::ToolSpeechBlocked => self.tool_speech.block(),
                    VoiceEvent::InputSpeechStarted => self.observe_onset(false, ms),
                    VoiceEvent::Interrupted => self.observe_onset(true, ms),
                    VoiceEvent::InputSpeechEnded => {
                        self.end_of_speech_ms.get_or_insert(ms);
                    }
                    VoiceEvent::InputTranscriptSnapshot(text) => {
                        self.observe_transcription(&text, true, ms);
                    }
                    VoiceEvent::InputTranscript(t) => self.observe_transcription(&t, false, ms),
                    VoiceEvent::InputTranscriptComplete(t) => {
                        self.input_finals += 1;
                        if let Some(t) = t.filter(|s| !s.trim().is_empty()) {
                            self.input_transcript = t;
                        }
                        if self.input_transcript.chars().any(char::is_alphanumeric) {
                            self.first_input_text_ms.get_or_insert(ms);
                            self.final_input_text_ms.get_or_insert(ms);
                            self.last_input_text_ms = Some(ms);
                        }
                        self.observe_admission(false, ms);
                        if self.choice_only && self.final_input_text_ms.is_some() {
                            return Ok(());
                        }
                    }
                    VoiceEvent::InputDelegated => {
                        self.native_ms.get_or_insert(ms);
                        if !self.choice_only {
                            self.observe_admission(true, ms);
                        }
                    }
                    VoiceEvent::InputLocalLookup => {
                        if self.admission == Admission::Pending
                            && !self.word_game.awaiting_cue()
                            && !self.choice_only
                            && self.response_started_ms.is_none()
                        {
                            let spoken = ["en".to_owned(), "he".to_owned(), "ru".to_owned()];
                            self.admission = Admission::local_lookup(
                                &self.input_transcript,
                                &spoken,
                                self.followup,
                                self.awaiting_answer,
                            );
                            if self.admission == Admission::LocalLookup {
                                self.local_lookup_ms = Some(ms);
                                self.granted_ms = Some(ms);
                            }
                        }
                    }
                    VoiceEvent::AudioPcm24k(chunk) if !chunk.is_empty() => {
                        self.record_audio(&chunk, ms)?;
                        if !self.dialogue {
                            self.turn_complete_at = None;
                        }
                    }
                    VoiceEvent::OutputTranscript(t) => self.output_transcript.push_str(&t),
                    VoiceEvent::ToolCall {
                        call_id,
                        name,
                        arguments,
                    } => {
                        self.first_tool_ms.get_or_insert(ms);
                        self.turn_complete_at = None;
                        if self.tool_calls.len() >= 16
                            || call_id.len() > 512
                            || name.len() > 128
                            || arguments.to_string().len() > 16 * 1024
                        {
                            return Err("tool_limit".into());
                        }
                        let record = match input {
                            SpikeInput::Text(_) => json!({
                                "call_id": call_id, "name": name, "arguments": arguments,
                            }),
                            SpikeInput::Wav {
                                tools,
                                expected_query,
                                ..
                            } => {
                                let mut rec =
                                    fixture_tool_call(tools, &name, &arguments, expected_query)?;
                                if let Some(expected) = expected_query {
                                    if name == "sounds"
                                        && matches!(
                                            arguments["action"].as_str(),
                                            Some("replay" | "different")
                                        )
                                    {
                                        let matched =
                                            spike_query_matches(expected, last_played_subject);
                                        rec["effective_query_match"] = json!(matched);
                                        if arguments["subject"]
                                            .as_str()
                                            .is_none_or(|s| s.trim().is_empty())
                                        {
                                            rec["query_match"] = json!(matched);
                                        }
                                    }
                                    if name == "music" {
                                        let mut applied = arguments.clone();
                                        // Match the production bridge: a streamed prefix or
                                        // request-only delegation cannot override the tool.
                                        if self.final_input_text_ms.is_some()
                                            && self.admission.allows_reply()
                                        {
                                            crate::music::ground_song_query(
                                                &name,
                                                &mut applied,
                                                &self.input_transcript,
                                            );
                                        }
                                        rec["effective_query_match"] =
                                            json!(applied["query"].as_str().is_some_and(|s| {
                                                crate::music::matches_requested_song(expected, s)
                                            }));
                                        if let Some(target) = &self.track {
                                            rec["raw_selection"] = json!(target.outcome(
                                                arguments["query"].as_str().unwrap_or_default(),
                                            ));
                                            rec["query_shape"] = target.shape(
                                                arguments["query"].as_str().unwrap_or_default(),
                                            );
                                            rec["input_shape"] =
                                                target.shape(&self.input_transcript);
                                            if let Some(receipt) =
                                                self.recording_retry.block(&applied)
                                            {
                                                rec["blocked_retry"] = json!(true);
                                                rec["selection"] = json!("no_match");
                                                only_silent &=
                                                    crate::voice::is_silent_tool_response_payload(
                                                        &receipt,
                                                    );
                                                self.tool_calls.push(rec);
                                                session
                                                    .send_tool_response(&call_id, &name, receipt)
                                                    .await
                                                    .map_err(|_| "tool_reply_failed")?;
                                                continue;
                                            } else {
                                                rec["selection"] = json!(target.outcome(
                                                    applied["query"].as_str().unwrap_or_default()
                                                ));
                                            }
                                        }
                                    }
                                }
                                rec
                            }
                        };
                        let mut record = record;
                        let mut arguments = arguments;
                        if self.admission.conflicts_with_lookup(
                            &self.input_transcript,
                            &name,
                            &arguments,
                        ) {
                            self.tool_calls.push(record);
                            session
                                .send_tool_response(
                                    &call_id,
                                    &name,
                                    json!({"ok":false,"error":"lookup_mismatch"}),
                                )
                                .await
                                .map_err(|_| "tool_reply_failed")?;
                            continue;
                        }
                        if self.dialogue
                            && name == "youtube"
                            && arguments["action"] == "play"
                            && let Some(receipt) = self.recording_retry.block_video()
                        {
                            record["blocked_retry"] = json!(true);
                            only_silent &= crate::voice::is_silent_tool_response_payload(&receipt);
                            self.tool_calls.push(record);
                            session
                                .send_tool_response(&call_id, &name, receipt)
                                .await
                                .map_err(|_| "tool_reply_failed")?;
                            continue;
                        }
                        if dialogue
                            && self.admission.allows_reply()
                            && (self.word_game.protects(&self.input_transcript)
                                || crate::voice::spoken::story_effect(
                                    &name,
                                    &arguments,
                                    &self.input_transcript,
                                ))
                        {
                            let reply = if self.word_game.protects(&self.input_transcript) {
                                record["blocked_game"] = json!(true);
                                self.redirect.game()
                            } else {
                                record["blocked_story"] = json!(true);
                                self.redirect.story()
                            };
                            only_silent &= crate::voice::is_silent_tool_response_payload(&reply);
                            self.tool_calls.push(record);
                            session
                                .send_tool_response(&call_id, &name, reply)
                                .await
                                .map_err(|_| "tool_reply_failed")?;
                            continue;
                        }
                        let mut decision = crate::voice::spoken::Decision::Unchanged;
                        let mut applied = arguments.clone();
                        if dialogue
                            && self.final_input_text_ms.is_some()
                            && self.admission.allows_reply()
                        {
                            decision = crate::voice::spoken::reconcile(
                                &name,
                                &mut applied,
                                &self.input_transcript,
                                Some(last_played_subject),
                            );
                        }
                        if dialogue
                            && self.final_input_text_ms.is_none()
                            && self.admission == Admission::NativeRequest
                            && crate::voice::spoken::constrain_transport(
                                &name,
                                &mut applied,
                                &self.input_transcript,
                            )
                        {
                            decision = crate::voice::spoken::Decision::Corrected;
                        }
                        if let Some(sounds) = &self.sounds
                            && name == "sounds"
                            && let SpikeInput::Wav { expected_query, .. } = input
                        {
                            sounds
                                .apply(&mut arguments, expected_query, &mut record)
                                .map_err(|_| "fixture_setup_failed")?;
                            if decision == crate::voice::spoken::Decision::Corrected {
                                if applied["action"] == "play" {
                                    let mut resolved = json!({});
                                    sounds
                                        .apply(&mut applied, expected_query, &mut resolved)
                                        .map_err(|_| "fixture_setup_failed")?;
                                    record["effective_query_match"] = resolved["sound_match"].clone();
                                } else if let Some(expected) = expected_query {
                                    record["effective_query_match"] =
                                        json!(spike_query_matches(expected, last_played_subject));
                                }
                            }
                        }
                        if decision == crate::voice::spoken::Decision::Corrected {
                            arguments = applied;
                            if matches!(name.as_str(), "music" | "sounds") {
                                record["applied_action"] = arguments["action"].clone();
                            }
                            if name == "timer" {
                                record["applied_duration_secs"] =
                                    arguments["duration_secs"].clone();
                            }
                        }
                        let mut mock = if decision == crate::voice::spoken::Decision::TimerConflict
                        {
                            record["timer_conflict"] = json!(true);
                            self.redirect.timer()
                        } else if decision == crate::voice::spoken::Decision::Withdrawn {
                            record["withdrawn"] = json!(true);
                            json!({"ok":false,"superseded":true,"silent_ack":true,"reason":"withdrawn"})
                        } else if let Some(timers) = &self.timers
                            && name == "timer"
                        {
                            catalog::timer_reply(
                                timers,
                                &mut timer_effects,
                                &arguments,
                                &mut record,
                            )
                            .unwrap_or_else(|| {
                                self.timer_failed = true;
                                json!({"ok":false,"error":"invalid_timer_or_target"})
                            })
                        } else {
                            crate::voice_openai_codex::mock_prod_facade_tool_response(
                                &name,
                                &arguments,
                                last_played_subject,
                            )
                        };
                        if wav {
                            localize_fixture_receipt(
                                &mut mock,
                                &name,
                                &arguments,
                                &self.input_transcript,
                                last_played_subject,
                            );
                        }
                        if self.dialogue {
                            self.admission.confirm_reading(
                                &self.input_transcript,
                                &name,
                                &arguments,
                                &mock,
                            );
                            if name == "sounds" {
                                record["applied_lang"] = mock["reply_lang"].clone();
                                if let Some(sounds) = &self.sounds
                                    && mock["presentation"]["playing"] == true
                                {
                                    record["take"] = json!(sounds.select_take(
                                        arguments["action"].as_str().unwrap_or_default(),
                                        last_played_subject,
                                    ));
                                }
                            }
                            if record["selection"] == "no_match" {
                                let refusal =
                                    crate::music::MusicError::NoConfidentMatch.to_refusal(None);
                                mock = json!(refusal);
                                mock["error"] = json!(refusal.remediation);
                                mock["category"] = json!("invalid_input");
                                self.recording_retry.observe(&mock);
                            }
                            self.observe_music(&name, &arguments, &mock, &record);
                        }
                        // A failed lookup requires clarification until a later play
                        // succeeds. Keep *both* calls for the strict sequence grade.
                        // Earlier non-music replies still require speech.
                        if record["selection"] == "no_match" {
                            unmatched_song = true;
                        } else {
                            if name == "music"
                                && arguments["action"] == "play"
                                && mock["ok"] == true
                            {
                                unmatched_song = false;
                            }
                            only_silent &= crate::voice::is_silent_tool_response_payload(&mock);
                        }
                        self.tool_calls.push(record);
                        session
                            .send_tool_response(&call_id, &name, mock)
                            .await
                            .map_err(|_| "tool_reply_failed")?;
                    }
                    VoiceEvent::TurnComplete => {
                        self.completions += 1;
                        if self.pcm24k.is_empty()
                            && self.output_transcript.is_empty()
                            && (unmatched_song || !only_silent || self.tool_calls.is_empty())
                        {
                            if !self.tool_calls.is_empty() {
                                self.premature_turn_completes += 1;
                            } else if self.dialogue && self.saw_input_speech() {
                                self.turn_complete_at = Some(Instant::now());
                            } else if wav {
                                return Err("empty_response".into());
                            }
                            continue;
                        }
                        self.turn_complete_at = Some(Instant::now());
                    }
                    VoiceEvent::Error(e) => {
                        return Err(if wav { safe_failure(&e).into() } else { e });
                    }
                    VoiceEvent::GoAway { .. } => return Err("provider_go_away".into()),
                    other => {
                        if let Some(text) = input_revision(other) {
                            self.input_transcript = text;
                            self.last_input_text_ms = Some(ms);
                        }
                    }
                }
                if self.input_transcript.len() + self.output_transcript.len() > 64 * 1024 {
                    return Err("transcript_limit".into());
                }
            }
        };
        let idle_uplink = async {
            let mut ticks = tokio::time::interval(Duration::from_millis(SPIKE_FRAME_MS.into()));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if sent.get().is_some() {
                    session
                        .send_pcm16_16k(&[0; SPIKE_FRAME_BYTES])
                        .await
                        .map_err(|_| "pcm_send_failed".to_string())?;
                }
            }
        };
        tokio::select! {
            result = async { tokio::try_join!(upload, drain) } => result.map(|_| ()),
            result = idle_uplink, if dialogue => result,
        }
    }
}

/// Extended `0 dB` silent Grok Voice verification spike supporting custom prompt & mock `sounds`
/// tool verification (checks zero premature `TurnComplete` and clean post-sound lead-in).
pub async fn run_xai_voice_spike_with_prompt(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    model: Option<&str>,
    prompt: Option<&str>,
    with_sounds_tool: bool,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    run_xai_voice_spike_with_options(
        state_dir,
        out_dir,
        voice,
        XaiVoiceSpikeOptions {
            model,
            prompt,
            with_sounds_tool,
            ..Default::default()
        },
    )
    .await
}

/// Extended `0 dB` silent Grok Voice verification spike supporting full ~21-tool production facade
/// (`prod_facade = true`) with real assembled system prompt and safe dry-run tool responders.
pub async fn run_xai_voice_spike_with_options(
    state_dir: &Path,
    out_dir: &Path,
    voice: &str,
    spike_opts: XaiVoiceSpikeOptions<'_>,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    // Reject bad fixtures before initializing the facade, reading credentials or connecting.
    let pcm = spike_opts.load_fixture()?;
    std::fs::create_dir_all(out_dir)
        .map_err(|e| XaiLiveError::Transport(format!("create out_dir: {e}")))?;

    let resolved_voice = resolve_xai_live_voice(voice).to_string();
    let resolved_model = spike_opts
        .model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_XAI_LIVE_MODEL)
        .to_string();

    let (system_instruction, tools) = if spike_opts.prod_facade {
        crate::voice_openai_codex::build_prod_facade_spike_config(out_dir)
            .map_err(XaiLiveError::Transport)?
    } else if spike_opts.with_sounds_tool {
        let tools = vec![
            ToolDefinition {
                name: "sounds".to_string(),
                description: Some("Sounds.".to_string()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["play", "search", "ambient", "remix", "replay", "different", "close", "create"] },
                        "subject": { "type": "string" },
                        "lang": { "type": "string", "enum": ["en", "he", "ru"] }
                    },
                    "required": ["action"]
                })),
            },
            ToolDefinition {
                name: "weather".to_string(),
                description: Some("Weather.".to_string()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "location": { "type": "string" }
                    }
                })),
            },
            ToolDefinition {
                name: "clock_now".to_string(),
                description: Some("Current time.".to_string()),
                parameters: Some(json!({ "type": "object", "properties": {} })),
            },
        ];
        let prompt = format!(
            "You are Quack, a calm smart-display voice assistant.\n\n\
# Language & Locale\n\
- spoken_languages: English, Hebrew, Russian (en, he, ru)\n\
- follow_spoken_language: true\n\n\
# Voice Rules\n{}",
            crate::prompt::DEFAULT_VOICE_RULES_MD
        );
        (prompt, tools)
    } else {
        (
            "You are Quack, a calm smart-display voice assistant. Respond briefly.".to_string(),
            Vec::new(),
        )
    };

    let input = match pcm.as_deref() {
        Some(pcm) => SpikeInput::Wav {
            pcm,
            tools: &tools,
            expected_query: spike_opts.expected_query,
        },
        None => SpikeInput::Text(spike_opts.prompt.unwrap_or(
            if spike_opts.with_sounds_tool || spike_opts.prod_facade {
                "What sound does a cat make?"
            } else {
                "Say exactly: Quack Grok voice check complete."
            },
        )),
    };
    let cfg = VoiceSessionConfig {
        model: resolved_model.clone(),
        system_instruction,
        voice: resolved_voice.clone(),
        tools: tools.clone(),
        manual_vad: false,
    };
    let started = Instant::now();
    let connect = GrokRealtimeVoiceSession::connect_from_state_dir(
        state_dir,
        cfg,
        spike_connect_options(pcm.is_some()),
    );
    let session = if pcm.is_some() {
        tokio::time::timeout(Duration::from_secs(35), connect)
            .await
            .map_err(|_| XaiLiveError::Transport("fixture connection timed out".into()))?
            .map_err(fixture_connection_error)?
    } else {
        connect.await?
    };
    collect_spike(
        &session,
        input,
        started,
        resolved_model,
        resolved_voice,
        out_dir,
    )
    .await
}

async fn collect_spike(
    session: &dyn VoiceSession,
    input: SpikeInput<'_>,
    started: Instant,
    model: String,
    voice: String,
    out_dir: &Path,
) -> Result<XaiVoiceSpikeReport, XaiLiveError> {
    let connect_ms = started.elapsed().as_millis() as u64;
    let (input_audio_ms, expected) = match input {
        SpikeInput::Wav {
            pcm,
            expected_query,
            ..
        } => (
            Some(pcm.len().div_ceil(crate::voice::PCM16_16K_BYTES_PER_MS) as u64),
            expected_query,
        ),
        SpikeInput::Text(_) => (None, None),
    };
    let mut capture = SpikeCapture::default();
    let mut errors = Vec::new();
    // Also bound blocked socket writes and the close handshake, independently of event polling.
    let deadline = Duration::from_secs(20) + Duration::from_millis(input_audio_ms.unwrap_or(0));
    let mut subject = String::from("cat");
    match tokio::time::timeout(deadline, capture.run(session, input, started, &mut subject)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => errors.push(e),
        Err(_) => errors.push("spike_timeout".into()),
    }
    if !matches!(
        tokio::time::timeout(Duration::from_secs(3), session.close()).await,
        Ok(Ok(()))
    ) {
        errors.push("close_failed".into());
    }
    capture.tool_speech.finish();
    if capture.tool_speech.blocked() {
        errors.push("tool_speech".into());
    }
    let wav_path = out_dir.join("xai-voice-spike.wav");
    let stats = write_and_analyze_pcm16_wav(&wav_path, &capture.pcm24k, 24_000)
        .map_err(XaiLiveError::Transport)?;
    let query_match = expected.map(|_| {
        capture
            .tool_calls
            .iter()
            .any(|call| call["query_match"] == true)
    });

    Ok(XaiVoiceSpikeReport {
        model,
        voice,
        connected: true,
        connect_ms,
        input_audio_ms,
        saw_input_speech: capture.saw_input_speech(),
        input_speech_started_ms: capture.input_speech_started_ms,
        end_of_speech_ms: capture.end_of_speech_ms,
        saw_input_transcript: !capture.input_transcript.trim().is_empty(),
        input_transcript_class: crate::classify_transcript_script(&capture.input_transcript),
        output_transcript_class: crate::classify_transcript_script(&capture.output_transcript),
        first_audio_ms: capture.first_audio_ms,
        first_tool_ms: capture.first_tool_ms,
        turn_complete: capture.turn_complete_at.is_some(),
        silent_observation: capture.silent_observation && errors.is_empty(),
        query_match,
        output_transcript: if input_audio_ms.is_some() || capture.tool_speech.blocked() {
            String::new()
        } else {
            capture.output_transcript.trim().to_string()
        },
        tool_calls: capture.tool_calls,
        premature_turn_completes: capture.premature_turn_completes,
        audio_wav_path: wav_path.display().to_string(),
        audio_stats: stats,
        errors,
    })
}

/// Local synthetic fixtures only. The expectation is held outside the provider's prompt.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Recording {
    wav: String,
    #[serde(default)]
    screen: Option<choice::Screen>,
    #[serde(default)]
    interrupt_after_ms: Option<u64>,
    #[serde(default)]
    expected_query: Option<String>,
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    track: Option<catalog::Target>,
    #[serde(default)]
    must_say: Option<String>,
}

fn safe_failure(error: &str) -> &'static str {
    let lower = error.to_lowercase().replace(['_', '-'], " ");
    if [
        "http 403",
        "http 401",
        "unauthorized",
        "unauthenticated",
        "forbidden",
        "invalid api key",
        "api key not valid",
        "permission denied",
        "refused sign in",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return "provider_error";
    }
    if [
        "credits are depleted",
        "credits depleted",
        "credit balance is too low",
        "credit balance exhausted",
        "credit balance is exhausted",
        "insufficient credits",
        "insufficient quota",
        "exceeded your current quota",
        "usage limit reached",
        "out of credits",
        "http 402",
        "payment required",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        "skipped_depleted"
    } else if lower.contains("http 429") || lower.contains("rate limit") {
        "rate_limited"
    } else if lower.contains("quota exhausted") {
        "skipped_depleted"
    } else {
        "provider_error"
    }
}

fn connection_failure(kind: &'static str, detail: &str) -> &'static str {
    if kind.ends_with("missing_credentials") || kind.ends_with("auth_refused") {
        return kind;
    }
    match safe_failure(detail) {
        "provider_error" => kind,
        reason => {
            // Too many conversations at once and a spent allowance need different answers. Only the
            // operator's terminal gets the provider's words. The report keeps the code.
            eprintln!("provider limit: {}", detail.replace(['\n', '\r'], " "));
            reason
        }
    }
}

// Compare the provider transcript *after* the turn. These words never
// enter provider instructions, the resolver, the mock tools or the report.
fn speech_evidence(reference: Option<&str>, words: &str) -> Value {
    let key = crate::voice::spoken::key(words);
    let observed = key.split_whitespace().take(128).collect::<Vec<_>>();
    let intent = crate::voice::spoken::transport(words).map(|c| c.action());
    let mut sorted = observed.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let distance = reference
        .filter(|r| !r.is_empty() && !observed.is_empty())
        .map(|r| {
            let expected = crate::voice::spoken::key(r);
            let mut row: Vec<_> = (0..=observed.len()).collect();
            for (i, token) in expected.split_whitespace().take(128).enumerate() {
                let mut prior = row[0];
                row[0] = i + 1;
                for (j, word) in observed.iter().enumerate() {
                    let old = row[j + 1];
                    row[j + 1] = (old + 1)
                        .min(row[j] + 1)
                        .min(prior + usize::from(token != *word));
                    prior = old;
                }
            }
            row[observed.len()]
        });
    // Retain only the contrast and order of the synthetic minimal pair.
    let last = |terms: &[&str]| observed.iter().rposition(|word| terms.contains(word));
    let cow = last(&["cow", "פרה", "הפרה", "לפרה", "корова", "коровы", "корову"]);
    let digit = last(&["digit", "ספרה", "הספרה", "סיפרה", "הסיפרה", "цифра", "цифру"]);
    let contrast = match (cow, digit) {
        (Some(i), Some(j)) if i > j => "digit_then_cow",
        (Some(_), Some(_)) => "cow_then_digit",
        (Some(_), _) => "cow",
        (_, Some(_)) => "digit",
        _ => "neither",
    };
    let stop = last(&["stop", "עצור", "תעצור", "תפסיק", "הפסק", "останови", "выключи"]);
    json!({"edits":distance,"control":intent,"unique":sorted.len(),"contrast":contrast,
           "heard_stop":stop.is_some(), "stop_before_cow":stop.zip(cow).is_some_and(|(s, c)| s < c),
           "longest":observed.iter().map(|w| w.chars().count()).max().unwrap_or(0).min(64)})
}

#[test]
fn speech_scoring_measures_recognition_without_echoing_text_or_executing_commands() {
    let r = speech_evidence(Some("Resume the music"), "Pause the music");
    assert_eq!(r["edits"], 1);
    assert_eq!(r["control"], "pause");
    assert_eq!(speech_evidence(Some("מה השעה"), "מה השעה?")["edits"], 0);
    assert_eq!(speech_evidence(Some("Привет"), "")["edits"], Value::Null);
    for (heard, contrast) in [
        ("איך עושה פרה?", "cow"),
        ("איך עושה ספרה?", "digit"),
        ("הספרה שבע", "digit"),
        ("לא ספרה, פרה!", "digit_then_cow"),
        ("a cow, no, a digit", "cow_then_digit"),
    ] {
        assert_eq!(speech_evidence(None, heard)["contrast"], contrast);
    }
    assert_eq!(speech_evidence(None, "Останови музыку и включи звук коровы")["stop_before_cow"], true);
    assert_eq!(speech_evidence(None, "Найди звук коровы")["stop_before_cow"], false);
    for phrase in ["Stop the music.", "תפסיק את המוזיקה.", "Останови музыку."] {
        let evidence = speech_evidence(None, phrase);
        assert_eq!(evidence["heard_stop"], true);
        assert_eq!(evidence["contrast"], "neither");
    }
    assert!(
        !speech_evidence(Some("private"), "private")
            .to_string()
            .contains("private")
    );
}

fn read_recordings(path: &Path) -> Result<Vec<(Vec<u8>, Recording)>, &'static str> {
    let dir = path.parent().ok_or("invalid_manifest")?;
    let metadata = path.metadata().map_err(|_| "missing_manifest")?;
    if !metadata.is_file() || metadata.len() > 16 * 1024 {
        return Err("invalid_manifest");
    }
    let cases: Vec<Recording> =
        serde_json::from_slice(&std::fs::read(path).map_err(|_| "manifest_read_failed")?)
            .map_err(|_| "invalid_manifest")?;
    if !(1..=8).contains(&cases.len()) {
        return Err("invalid_case_count");
    }
    if cases.iter().any(|c| {
        c.screen.is_some()
            && (cases.len() != 1
                || c.interrupt_after_ms.is_some()
                || c.expected_query.is_some()
                || c.must_say.is_some()
                || c.reference.is_some()
                || c.track.is_some())
    }) {
        return Err("invalid_manifest");
    }
    if cases.last().is_some_and(|c| c.interrupt_after_ms.is_some())
        || cases.iter().any(|c| {
            c.interrupt_after_ms
                .is_some_and(|d| !(150..=5_000).contains(&d))
        })
    {
        return Err("invalid_interrupt");
    }
    cases
        .into_iter()
        .map(|case| {
            if !case.wav.ends_with(".wav")
                || !case
                    .wav
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err("invalid_fixture_name");
            }
            if case.reference.as_ref().is_some_and(|s| s.len() > 1024) {
                return Err("invalid_fixture_text");
            }
            if case
                .track
                .as_ref()
                .is_some_and(|target| !target.valid() || case.expected_query.is_none())
            {
                return Err("invalid_fixture_track");
            }
            if case
                .must_say
                .as_ref()
                .is_some_and(|s| s.len() > 128 || !s.chars().any(char::is_alphanumeric))
            {
                return Err("invalid_fixture_reply");
            }
            let wav = dir.join(&case.wav);
            if wav.is_symlink() {
                return Err("invalid_fixture_name");
            }
            let options = XaiVoiceSpikeOptions {
                input_wav: Some(&wav),
                expected_query: case.expected_query.as_deref(),
                ..Default::default()
            };
            let pcm = options
                .load_fixture()
                .map_err(|_| "invalid_wav")?
                .ok_or("missing_wav")?;
            Ok((pcm, case))
        })
        .collect()
}

/// Store only explicitly requested synthetic replies in the caller's new private
/// directory. The dialogue evaluator removes it after independent local grading.
fn render_fixture(out: &Path, index: usize, pcm: &[u8]) -> Result<(), &'static str> {
    if pcm.is_empty() {
        return Ok(());
    }
    if pcm.len() % 2 != 0 || pcm.len() > 30 * 48_000 {
        return Err("invalid_output_audio");
    }
    let path = out.join(format!("reply-{index}.wav"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|_| "fixture_output_unavailable")?;
    let samples: Vec<_> = pcm
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    std::io::Write::write_all(
        &mut file,
        &crate::sounds_pipeline::encode_pcm16_wav(&samples, 24_000, 1),
    )
    .map_err(|_| "fixture_output_unavailable")
}

/// Feed a bounded conversation to one session. The output describes the raw provider:
/// separately tested application gates may suppress unaddressed audio before playback.
pub async fn replay(
    state_dir: &Path,
    out_dir: &Path,
    model: &str,
    manifest: &Path,
    write_replies: bool,
) -> Result<Value, &'static str> {
    let recordings = read_recordings(manifest)?;
    let game = recordings[0]
        .1
        .screen
        .as_ref()
        .map(choice::Screen::frame)
        .transpose()?;
    let sounds = std::sync::Arc::new(catalog::Sounds::new().map_err(|_| "fixture_setup_failed")?);
    let timers = std::sync::Arc::new(crate::state::TimerStore::default());
    let voice = match model {
        DEFAULT_XAI_LIVE_MODEL => crate::DEFAULT_XAI_LIVE_VOICE,
        DEFAULT_CODEX_LIVE_MODEL => DEFAULT_CODEX_LIVE_VOICE,
        _ => return Err("unsupported_model"),
    };
    // build_prod_facade_spike_config owns only a fresh directory, never user state.
    std::fs::create_dir(out_dir).map_err(|_| "need_new_output_directory")?;
    let (mut system_instruction, tools) =
        crate::voice_openai_codex::build_prod_facade_spike_config(out_dir)
            .map_err(|_| "fixture_setup_failed")?;
    if model == DEFAULT_CODEX_LIVE_MODEL
        && let Some(frame) = &game
    {
        system_instruction.push_str("\n\n# Screen Context\n");
        system_instruction.push_str(&choice::context(frame));
    }
    let cfg = VoiceSessionConfig {
        model: model.into(),
        voice: voice.into(),
        tools: tools.clone(),
        system_instruction,
        manual_vad: false,
    };
    let start = Instant::now();
    let connect = async {
        let session: Box<dyn VoiceSession> = match model {
            DEFAULT_XAI_LIVE_MODEL => Box::new(
                GrokRealtimeVoiceSession::connect_from_state_dir(
                    state_dir,
                    cfg,
                    spike_connect_options(true),
                )
                .await
                .map_err(|e| connection_failure(e.kind_tag(), &e.to_string()))?,
            ),
            DEFAULT_CODEX_LIVE_MODEL => Box::new(
                OpenAiCodexLiveSession::connect_from_state_dir(
                    state_dir,
                    cfg,
                    CodexVoiceConnectOptions::default(),
                )
                .await
                .map_err(|e| connection_failure(e.kind_tag(), &e.to_string()))?,
            ),
            _ => return Err("unsupported_model"),
        };
        Ok(session)
    };
    let session = tokio::time::timeout(Duration::from_secs(35), connect)
        .await
        .map_err(|_| "connect_timeout")??;
    let connect_ms = start.elapsed().as_millis() as u64;
    if model != DEFAULT_CODEX_LIVE_MODEL
        && let Some(frame) = &game
    {
        let sent = tokio::time::timeout(
            Duration::from_secs(3),
            session.send_silent_context(&choice::context(frame)),
        )
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            let _ = tokio::time::timeout(Duration::from_secs(3), session.close()).await;
            return Err("fixture_setup_failed");
        }
    }
    let mut turns = Vec::new();
    let mut subject = String::new();
    let mut awaiting_answer = false;
    let mut projected_music = false;
    let mut word_game = crate::voice::spoken::WordGame::default();
    for (pcm, case) in recordings {
        let input = SpikeInput::Wav {
            pcm: &pcm,
            tools: &tools,
            expected_query: case.expected_query.as_deref(),
        };
        let audio_ms = pcm.len().div_ceil(crate::voice::PCM16_16K_BYTES_PER_MS) as u64;
        let mut capture = SpikeCapture {
            sounds: Some(sounds.clone()),
            projected_music,
            word_game: std::mem::take(&mut word_game),
            timers: Some(timers.clone()),
            interrupt_after_ms: case.interrupt_after_ms,
            track: case.track,
            dialogue: true,
            choice_only: game.is_some(),
            followup: !turns.is_empty(),
            awaiting_answer,
            ..Default::default()
        };
        let deadline = Duration::from_millis(audio_ms + 20_000);
        let timers_before = timers.list();
        let turn_started = Instant::now();
        let result = tokio::time::timeout(
            deadline,
            capture.run(session.as_ref(), input, turn_started, &mut subject),
        )
        .await
        .unwrap_or_else(|_| Err("turn_timeout".into()));
        let error = result.err();
        word_game = std::mem::take(&mut capture.word_game);
        awaiting_answer =
            capture.interrupt_ms.is_none() && capture.output_transcript.trim_end().ends_with('?');
        let peak = capture
            .pcm24k
            .chunks_exact(2)
            .map(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        if write_replies {
            render_fixture(out_dir, turns.len(), &capture.pcm24k)?;
        }
        let mut report = json!({
            "native_ms":capture.native_ms,
            "streamed_replay":game.as_ref().is_some_and(|frame|
                frame.resolve_spoken_choice(&capture.input_transcript)
                    .is_some_and(|(command, _)| command == "replay_sound")),
            "choice":game.as_ref().filter(|_| capture.admission.allows_reply()
                && capture.final_input_text_ms.is_some()).map(|f|choice::resolve(f,&capture.input_transcript)),
            "device_prompt":false,
            "reasoning":session.take_reasoning_activity(),
            "recognition":speech_evidence(case.reference.as_deref(),&capture.input_transcript),
            "input_ms": audio_ms, "preroll_ms": 200,
            "interrupt_ms":capture.interrupt_ms,
            "timer_state":catalog::timer_state(&timers), "timer_ok":!capture.timer_failed,
            "admission":capture.admission.label(), "grant_ms":capture.granted_ms,
            "held_back":capture.response_started_ms.is_some() && !capture.response_released,
            "speech_start_ms": capture.input_speech_started_ms, "eos_ms": capture.end_of_speech_ms,
            "first_input_text_ms":capture.first_input_text_ms, "final_input_text_ms":capture.final_input_text_ms,
            "last_input_text_ms":capture.last_input_text_ms, "input_finals": capture.input_finals,
            "input_words":capture.input_transcript.split_whitespace().count(),
            "first_audio_ms": capture.first_audio_ms, "first_tool_ms": capture.first_tool_ms,
            "first_voiced_ms":capture.first_voiced_ms, "voiced_ms":capture.voiced_ms,
            "playout_until_ms":capture.playout_until.map(|d|d.saturating_duration_since(turn_started).as_millis() as u64),
            "last_audio_ms":capture.last_audio_ms, "clipped_samples":capture.clipped_samples,
            "turn_done_ms":capture.turn_complete_at.map(|t| t.duration_since(turn_started).as_millis() as u64),
            "input_class": crate::classify_transcript_script(&capture.input_transcript),
            "output_class": crate::classify_transcript_script(&capture.output_transcript),
            "output_words": capture.output_transcript.split_whitespace().count(),
            "reply_match":case.must_say.as_deref().map(|s|exact_game_reply(s, &capture.output_transcript)),
            "output_ms": capture.pcm24k.len() / 48, "peak": peak,
            "calls": capture.tool_calls, "completions":capture.completions,
            "premature": capture.premature_turn_completes, "quiet":capture.silent_observation,
            "complete":capture.turn_complete_at.is_some(), "error":error,
        });
        report["local_lookup_ms"] = json!(capture.local_lookup_ms);
        report["projected_music_before"] = json!(projected_music);
        projected_music = capture.projected_music;
        report["projected_music_after"] = json!(projected_music);
        report["timer_changed"] = json!(timers_before != timers.list());
        let sound_intro_reject = session.take_sound_intro_rejection();
        report["sound_intro_rejected"] = Value::Bool(sound_intro_reject.is_some());
        if let Some(reason) = sound_intro_reject {
            report["sound_intro_reject_reason"] = json!(reason);
        }
        report["pre_play_speech_suppressed"] = Value::Bool(session.take_pre_play_speech_suppressed());
        report["stale_input_transcript_dropped"] =
            json!(session.take_stale_input_transcript_dropped());
        capture.tool_speech.finish();
        report["tool_speech"] = Value::Bool(capture.tool_speech.blocked());
        turns.push(report);
        if error.is_some() {
            break;
        }
    }
    let attested_model = session.attested_model();
    let closed = matches!(
        tokio::time::timeout(Duration::from_secs(3), session.close()).await,
        Ok(Ok(()))
    );
    Ok(json!({
        "model": model,
        "attested_model": attested_model,
        "git_sha": crate::trace::build_git_sha(),
        // An unoptimized client is slower. The comparison refuses it.
        "optimized": !cfg!(debug_assertions),
        "connect_ms": connect_ms,
        "closed": closed,
        "turns": turns
    }))
}

#[cfg(test)]
mod spike_tests {
    use super::*;
    use crate::sounds_pipeline::encode_pcm16_wav;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn dialogue_silence_can_release_a_reading_without_a_provider_endpoint() {
        let tools = vec![ToolDefinition::new("clock_now")];
        let (session, wire, mut context, audio) =
            crate::voice_openai_codex::tests::codex_data_channel("offline".into(), tools.clone())
                .await;
        let mut cap = SpikeCapture {
            dialogue: true,
            ..Default::default()
        };
        let pcm = [1, 8].repeat(3200);
        let input = SpikeInput::Wav {
            pcm: &pcm,
            tools: &tools,
            expected_query: None,
        };
        let mut subject = String::new();
        let sender = async {
            // Seed a prior completed session delegation ID (matching Turn 2+ on GA `/live/sessions`,
            // where `session.commentary.append` requires a server-issued `delegation_id`).
            wire.send(vec![
                r#"{"type":"session.delegation.created","delegation":{"id":"prior","type":"delegation","target":"client"}}"#,
            ])
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(420)).await;
            wire.send(vec![
                r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            ])
            .await
            .unwrap();
            let spoken = tokio::time::timeout(Duration::from_secs(4), context.recv())
                .await
                .expect("timed out waiting for speakable reading")
                .expect("context channel closed");
            assert!(
                crate::voice_openai_codex::tests::is_ga_complete(&spoken),
                "expected GA [COMPLETE] commentary, got {spoken}"
            );
            for _ in 0..5 {
                audio.send(()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            wire.send(vec![r#"{"type":"turn.done","turn":{"role":"assistant"}}"#])
                .await
                .unwrap();
        };
        let run = cap.run(&session, input, Instant::now(), &mut subject);
        let (_, measured) = tokio::join!(sender, tokio::time::timeout(Duration::from_secs(5), run));
        measured.expect("no answer after the silent tail").unwrap();
        assert_eq!(cap.tool_calls.len(), 1);
        assert_eq!(cap.tool_calls[0]["name"], "clock_now");
        assert!(cap.first_tool_ms.is_some_and(|ms| ms >= 1380));
        assert!(
            cap.local_lookup_ms
                .is_some_and(|at| Some(at) <= cap.first_tool_ms)
        );
        assert_eq!(cap.admission.label(), "local_lookup");
        assert!(cap.native_ms.is_none() && cap.end_of_speech_ms.is_none());
        assert_eq!(cap.input_finals, 0);
        assert!(cap.response_released && cap.voiced_ms > 60);
        session.close().await.unwrap();
    }

    #[test]
    fn barge_in_must_overlap_admitted_speech_and_have_a_following_turn() {
        let mut cap = SpikeCapture {
            dialogue: true,
            interrupt_after_ms: Some(300),
            ..Default::default()
        };
        cap.record_audio(&vec![0; 4800], 1_000).unwrap();
        cap.record_audio(&[0, 2].repeat(24_000), 1_000).unwrap();
        assert!(!cap.interrupt_due(1_400), "no grant");
        cap.response_released = true;
        assert!(!cap.interrupt_due(1_399), "cannot count leading silence");
        assert!(cap.interrupt_due(1_400));
        assert!(!cap.interrupt_due(2_100), "the speaker has drained");
        cap.interrupt_ms = Some(1_400);
        assert!(
            !cap.interrupt_due(1_401),
            "only one interruption is allowed"
        );
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("feed.json");
        std::fs::write(&manifest, r#"[{"wav":"one.wav","interrupt_after_ms":300}]"#).unwrap();
        assert!(matches!(
            read_recordings(&manifest),
            Err("invalid_interrupt")
        ));
    }

    #[test]
    fn dialogue_waits_for_audio_drain_and_distinguishes_ignored_speech_from_failure() {
        let mut c = SpikeCapture {
            dialogue: true,
            end_of_speech_ms: Some(750),
            ..Default::default()
        };
        assert_eq!(c.finished(true, Duration::from_secs(14)), Ok(false));
        assert_eq!(c.finished(true, Duration::from_secs(15)), Ok(true));
        assert!(c.silent_observation);
        let mut tool = SpikeCapture {
            dialogue: true,
            end_of_speech_ms: Some(750),
            first_tool_ms: Some(800),
            ..Default::default()
        };
        assert_eq!(
            tool.finished(true, Duration::from_secs(15)),
            Err("response_timeout")
        );
        tool.turn_complete_at = Some(Instant::now());
        assert_eq!(tool.finished(true, Duration::from_secs(1)), Ok(false));
        tool.turn_complete_at = Some(Instant::now() - Duration::from_secs(2));
        assert_eq!(tool.finished(true, Duration::from_secs(3)), Ok(true));
        tool.record_audio(&[1; 4800], 3100).unwrap();
        assert_eq!(tool.finished(true, Duration::from_secs(3)), Ok(false));
        tool.playout_until = Some(Instant::now() - Duration::from_millis(500));
        assert_eq!(tool.finished(true, Duration::from_secs(4)), Ok(true));
    }

    #[test]
    fn fixture_render_is_bounded_private_and_never_overwrites_audio() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        render_fixture(out, 0, &[]).unwrap();
        assert!(!out.join("reply-0.wav").exists());
        render_fixture(out, 1, &[10; 480]).unwrap();
        assert!(render_fixture(out, 1, &[0; 480]).is_err());
        assert!(render_fixture(out, 2, &[1]).is_err());
        let path = out.join("reply-1.wav");
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[44..], &[10; 480]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn wrong_target_key_or_rejected_version_cannot_pass_dialogue() {
        let tools = [ToolDefinition::new("sounds"), ToolDefinition::new("music")];
        for (tool, args) in [
            ("sounds", json!({"query":"bird"})),
            ("music", json!({"subject":"bird"})),
            ("music", json!({"query":"bird karaoke"})),
        ] {
            let call = fixture_tool_call(&tools, tool, &args, Some("bird")).unwrap();
            assert_eq!(call["query_match"], false);
        }
    }

    #[test]
    fn projection_keeps_confirmed_words_on_vad_and_discards_them_on_interrupt() {
        let mut trace = SpikeCapture {
            input_transcript: "Sing".into(),
            ..Default::default()
        };
        trace.observe_admission(false, 300);
        trace.observe_onset(false, 350);
        assert_eq!(trace.granted_ms, Some(300));
        trace.observe_response(400);
        trace.observe_onset(true, 550);
        assert!(trace.input_transcript.is_empty());
        assert!(trace.granted_ms.is_none());
        assert!(trace.response_released);
    }

    #[test]
    fn exhausted_billing_is_distinct_from_temporary_rate_limits_or_auth() {
        let kind = "codex_quota_exhausted";
        for limit in [
            "quota exhausted (HTTP 429): too many requests",
            "rate_limit_exceeded",
        ] {
            assert_eq!(connection_failure(kind, limit), "rate_limited");
        }
        for depleted in [
            "HTTP 402",
            "insufficient_quota",
            "credit_balance_exhausted",
            "ChatGPT Live voice quota exhausted (HTTP 429): credit balance is exhausted",
            "HTTP 429: credits depleted",
        ] {
            assert_eq!(connection_failure(kind, depleted), "skipped_depleted");
        }
        assert_eq!(
            connection_failure("xai_auth_refused", "HTTP 403 quota exhausted"),
            "xai_auth_refused"
        );
        assert_eq!(
            safe_failure("forbidden credit_balance_exhausted"),
            "provider_error"
        );
    }

    #[test]
    fn only_live_recognized_words_can_extend_the_replay_budget() {
        for (text, snapshot, accepts_late) in [
            ("What time", true, false),
            ("[baby crying]", false, false),
            ("...", false, false),
            ("Сколько времени", false, true),
            ("מה השעה", false, true),
        ] {
            let mut trace = SpikeCapture::default();
            trace.observe_response(200);
            trace.observe_transcription(text, snapshot, 400);
            if snapshot {
                assert!(trace.input_transcript.is_empty());
                assert_eq!(trace.first_input_text_ms, Some(400));
            }
            trace.input_transcript = "What time is it?".into();
            trace.final_input_text_ms = Some(1100);
            trace.observe_admission(false, 1100);
            assert_eq!(trace.response_released, accepts_late, "{text}");
        }
        assert!(exact_game_reply("ירח", "יָרֵחַ"));
        assert!(exact_game_reply("радуга", "ра́дуга"));
        assert_eq!(speech_evidence(Some("Ещё раз"), "еще раз")["edits"], 0);
    }

    #[test]
    fn late_final_needs_current_partial_words_before_the_original_deadline() {
        for (partial, final_at, expected) in [
            (Some(120), 1320, true),
            (Some(920), 1530, true),
            (None, 1320, false),
            (Some(1190), 1320, false),
            (Some(120), 2150, false),
        ] {
            let mut trace = SpikeCapture::default();
            trace.observe_response(300);
            if let Some(ms) = partial {
                trace.input_transcript = "What time".into();
                trace.first_input_text_ms = Some(ms);
                trace.partial_word_ms = Some(ms);
            }
            assert!(!trace.response_released);
            trace.input_transcript = "What time is it?".into();
            trace.final_input_text_ms = Some(final_at);
            trace.observe_admission(false, final_at);
            assert_eq!(
                trace.response_released, expected,
                "{partial:?} -> {final_at}"
            );
        }
    }

    #[test]
    fn game_handoffs_remain_provisional_until_the_quoted_words_arrive() {
        let mut trace = SpikeCapture {
            dialogue: true,
            ..Default::default()
        };
        trace
            .word_game
            .observe("When I say set a timer for seven minutes, say rainbow");
        trace.observe_admission(true, 400);
        trace.observe_response(500);
        assert!(!trace.response_released);
        trace.input_transcript = "Set a timer for 7 minutes".into();
        trace.final_input_text_ms = Some(660);
        trace.observe_admission(false, 660);
        assert_eq!(trace.granted_ms, Some(660));
        assert!(trace.word_game.protects(&trace.input_transcript));
    }

    #[test]
    fn admission_projection_never_relabels_a_late_or_already_delivered_reply() {
        let mut trace = SpikeCapture {
            followup: true,
            ..Default::default()
        };
        trace.observe_response(260);
        trace.input_transcript = "I put the groceries away.".into();
        trace.observe_admission(false, 310);
        assert!(!trace.response_released);
        assert_eq!(trace.admission, Admission::Aside);
        trace.input_transcript = "Again!".into();
        trace.observe_admission(false, 1200);
        assert!(!trace.response_released);
        let mut fresh = SpikeCapture::default();
        fresh.observe_admission(true, 500);
        fresh.observe_response(510);
        assert!(fresh.response_released);
        fresh.input_transcript = "ba ba ba".into();
        fresh.observe_admission(false, 520);
        assert!(fresh.response_released);
    }

    #[test]
    fn provisional_actions_include_the_revision_window_in_projected_timing() {
        let mut cap = SpikeCapture {
            input_transcript: "Play a duck sound".into(),
            ..Default::default()
        };
        cap.observe_admission(true, 200);
        assert_eq!(cap.granted_ms, Some(600));
        cap.observe_response(230);
        cap.observe_admission(false, 310);
        assert_eq!(cap.granted_ms, Some(310));
        let mut cap = SpikeCapture {
            input_transcript: "Set a timer for two minutes".into(),
            ..Default::default()
        };
        cap.observe_admission(true, 100);
        cap.observe_response(120);
        cap.input_transcript = "ba ba ba".into();
        cap.observe_admission(false, 200);
        assert!(!cap.response_released);
        assert_eq!(cap.granted_ms, None);
    }

    #[test]
    fn cow_receipts_and_projected_music_require_committed_actions() {
        let mut cap = SpikeCapture::default();
        let mut subject = String::new();
        for (name, args, take, expected) in [
            ("music", json!({"action":"play"}), "", true),
            ("sounds", json!({"action":"play"}), "unknown", true),
            ("sounds", json!({"action":"play","subject":"cow"}), "initial", false),
            ("music", json!({"action":"play"}), "", true),
            ("media_stop", json!({}), "", false),
        ] {
            let mut reply = crate::voice_openai_codex::mock_prod_facade_tool_response(
                name, &args, &mut subject,
            );
            cap.observe_music(name, &args, &reply, &json!({"take":take}));
            assert_eq!(cap.projected_music, expected);
            if take == "initial" {
                localize_fixture_receipt(&mut reply, name, &args, "איך עושה פרה?", &subject);
                assert!(reply["lead_in"].as_str().unwrap().contains("פרה"));
                localize_fixture_receipt(&mut reply, name, &args, "Как говорит корова?", &subject);
                assert!(reply["lead_in"].as_str().unwrap().contains("корова"));
            }
        }
    }

    #[test]
    fn fixture_receipts_prefer_the_current_utterance_over_a_tool_default() {
        for (text, lang) in [
            ("Который час?", "ru"),
            ("מה השעה?", "he"),
            ("What time is it?", "en"),
        ] {
            let mut data = json!({"time_24h":"11:30"});
            localize_fixture_receipt(&mut data, "clock_now", &json!({"lang":"en"}), text, "");
            assert_eq!(data["reply_lang"], lang);
            assert_eq!(data["time_24h"], "11:30");
        }
        let mut sound = json!({"presentation":{"playing":true}});
        localize_fixture_receipt(&mut sound, "sounds", &json!({}), "Ещё раз", "cat");
        assert_eq!(sound["lead_in"], "Вот кошка.");
        let mut unknown = json!({});
        localize_fixture_receipt(
            &mut unknown,
            "clock_now",
            &json!({"lang":"unknown"}),
            "",
            "",
        );
        assert_eq!(unknown, json!({}));
    }

    #[test]
    fn latency_includes_silence_queued_and_inside_the_first_speech_packet() {
        for split in [0usize, 133, 1_200, 1_900] {
            let mut audio = SpikeCapture::default();
            let mut bytes = vec![0; 1_900 * 48];
            bytes.extend([0, 2].repeat(2400));
            if split > 0 {
                audio.record_audio(&bytes[..split * 48], 2600).unwrap();
            }
            audio.record_audio(&bytes[split * 48..], 2600).unwrap();
            assert_eq!(audio.first_audio_ms, Some(2600));
            assert_eq!(audio.first_voiced_ms, Some(4500));
        }
        let mut gap = SpikeCapture::default();
        gap.record_audio(&[0; 480], 200).unwrap();
        gap.record_audio(&[0, 2].repeat(240), 500).unwrap();
        assert_eq!(gap.first_voiced_ms, Some(500));
    }

    #[test]
    fn reply_energy_distinguishes_zeroes_clicks_and_speech_across_packets() {
        let mut capture = SpikeCapture::default();
        capture.record_audio(&[0; 480], 100).unwrap();
        capture.record_audio(&i16::MIN.to_le_bytes(), 110).unwrap();
        capture.record_audio(&[0; 478], 120).unwrap();
        assert_eq!(capture.first_audio_ms, Some(100));
        assert_eq!(capture.clipped_samples, 1);
        assert_eq!(capture.voiced_ms, 0);
        let mut speech = SpikeCapture::default();
        speech.record_audio(&[0; 480], 100).unwrap();
        speech.record_audio(&[0, 2].repeat(239), 150).unwrap();
        assert_eq!(speech.first_voiced_ms, None);
        speech.record_audio(&[0, 2].repeat(241), 160).unwrap();
        assert_eq!(speech.first_voiced_ms, Some(160));
        assert_eq!(speech.voiced_ms, 20);
        assert_eq!(speech.clipped_samples, 0);
        assert!(speech.record_audio(&[1], 180).is_err());
    }

    #[test]
    fn replay_grade_observes_wrong_timer_and_silent_music_without_private_labels() {
        let timer = ToolDefinition::new("timer");
        let rec = fixture_tool_call(
            &[timer],
            "timer",
            &json!({
                "duration_secs":180,"label":"PRIVATE"
            }),
            None,
        )
        .unwrap();
        assert_eq!(rec["arguments"]["duration_secs"], 180);
        assert!(!rec.to_string().contains("PRIVATE"));
        let mut subject = String::new();
        let res = crate::voice_openai_codex::mock_prod_facade_tool_response(
            "music",
            &json!({"action":"play","query":"PRIVATE"}),
            &mut subject,
        );
        assert_eq!(res["silent_ack"], true);
        assert!(!res.to_string().contains("PRIVATE"));
    }

    #[test]
    fn spike_wav_extracts_only_pcm_and_preserves_partial_frames() {
        // Longer than a Sound Pack effect, and not a whole number of 20 ms frames.
        let mut wav = encode_pcm16_wav(&[123; 80_001], 16_000, 1);
        let pcm = wav[44..].to_owned();
        wav.splice(36..36, *b"JUNK\x03\0\0\0abc\0");
        wav.extend_from_slice(b"LIST\x02\0\0\0xy");
        let size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        assert_eq!(decode_spike_wav(&wav), Some(pcm.as_slice()));
        let frames: Vec<u8> = spike_frames(&pcm).flatten().collect();
        assert_eq!(frames.len(), (10 + 251 + 50) * 640);
        assert!(frames[..6_400].iter().all(|&b| b == 0));
        assert_eq!(&frames[6_400..6_400 + pcm.len()], pcm);
        assert!(frames[6_400 + pcm.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn spike_wav_rejects_invalid_ambiguous_and_oversize_inputs() {
        let good = encode_pcm16_wav(&[1; 320], 16_000, 1);
        for len in 0..good.len() {
            assert!(decode_spike_wav(&good[..len]).is_none());
        }
        for offset in [0, 4, 8, 12, 16, 20, 22, 24, 28, 32, 34, 36, 40] {
            let mut broken = good.clone();
            broken[offset] ^= 1;
            assert!(decode_spike_wav(&broken).is_none(), "offset {offset}");
        }
        for bad in [
            encode_pcm16_wav(&[], 16_000, 1),
            encode_pcm16_wav(&[1; 320], 24_000, 1),
            encode_pcm16_wav(&[1; 320], 16_000, 2),
            encode_pcm16_wav(&vec![1; 30 * 16_000 + 1], 16_000, 1),
        ] {
            assert!(decode_spike_wav(&bad).is_none());
        }
        for extra in [
            &good[12..36],
            &good[36..],
            b"JUNK\xff\xff\xff\xff",
            b"JUNK\x01\0\0\0x",
        ] {
            let mut broken = good.clone();
            broken.extend_from_slice(extra);
            let size = (broken.len() - 8) as u32;
            broken[4..8].copy_from_slice(&size.to_le_bytes());
            assert!(decode_spike_wav(&broken).is_none());
        }
    }

    #[test]
    fn spike_invalid_options_and_file_errors_are_local_and_redacted() {
        let path = Path::new("PRIVATE-missing-synthetic-fixture.wav");
        for (input_wav, prompt, expected_query) in [
            (Some(path), Some("PRIVATE"), None),
            (None, None, Some("PRIVATE")),
            (Some(path), None, Some("...")),
            (Some(path), None, Some("PRIVATE")),
        ] {
            let options = XaiVoiceSpikeOptions {
                input_wav,
                prompt,
                expected_query,
                ..Default::default()
            };
            let err = options.load_fixture().unwrap_err();
            assert!(!err.to_string().contains("PRIVATE"));
            if prompt.is_some() || input_wav.is_none() || expected_query == Some("...") {
                assert!(matches!(err, XaiLiveError::Protocol(_)));
            }
        }
        assert!(
            XaiVoiceSpikeOptions::default()
                .load_fixture()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn spike_connection_failures_keep_the_category_without_provider_detail() {
        for err in [
            XaiLiveError::QuotaExhausted {
                status: 429,
                detail: "PRIVATE".into(),
            },
            XaiLiveError::AuthRefused {
                status: 403,
                detail: "PRIVATE".into(),
            },
            XaiLiveError::MissingCredentials("PRIVATE".into()),
            XaiLiveError::Transport("PRIVATE".into()),
            XaiLiveError::Protocol("PRIVATE".into()),
        ] {
            let kind = err.kind_tag();
            let safe = fixture_connection_error(err);
            assert_eq!(safe.kind_tag(), kind);
            assert!(!safe.to_string().contains("PRIVATE"));
        }
    }

    #[test]
    fn spike_expected_words_match_one_field_only_in_en_he_ru() {
        assert!(spike_query_matches("Star 2", "the STAR-2 theme"));
        assert!(spike_query_matches("חתול קטן", "קטן, חתול!"));
        assert!(spike_query_matches("Чёрный КОТ", "песня: кот чёрный"));
        assert!(!spike_query_matches("Star", "Starlight"));
        assert!(!spike_query_matches("кот", "коты"));
        assert!(!spike_query_matches("חתול", "החתול"));
        assert!(!spike_query_matches("star 2", "star 20"));
        assert!(!spike_query_matches(" ... ", "cat"));
    }

    #[test]
    fn spike_only_quiet_wav_observations_succeed_without_a_completed_response() {
        let mut quiet = SpikeCapture::default();
        assert_eq!(
            quiet.finished(true, Duration::from_millis(2_999)),
            Ok(false)
        );
        assert_eq!(quiet.finished(true, Duration::from_secs(3)), Ok(true));
        assert!(quiet.silent_observation);
        assert!(quiet.turn_complete_at.is_none());
        for mut active in [
            SpikeCapture {
                input_speech_started_ms: Some(0),
                ..Default::default()
            },
            SpikeCapture {
                end_of_speech_ms: Some(100),
                ..Default::default()
            },
            SpikeCapture {
                input_transcript: "test".into(),
                ..Default::default()
            },
            SpikeCapture {
                output_transcript: "test".into(),
                ..Default::default()
            },
            SpikeCapture {
                first_tool_ms: Some(200),
                ..Default::default()
            },
            SpikeCapture {
                first_audio_ms: Some(300),
                ..Default::default()
            },
        ] {
            assert_eq!(active.finished(true, Duration::from_secs(3)), Ok(false));
            assert_eq!(
                active.finished(true, Duration::from_secs(15)),
                Err("response_timeout")
            );
            assert!(!active.silent_observation);
        }
        let mut text = SpikeCapture::default();
        assert_eq!(
            text.finished(false, Duration::from_secs(15)),
            Err("response_timeout")
        );
        assert!(!text.silent_observation);
    }

    #[test]
    fn spike_tool_report_allows_only_declared_names_enums_and_word_matches() {
        let tools = [ToolDefinition::new("sounds").with_parameters(json!({
            "properties": {"action": {"enum": ["play"]}, "lang": {"enum": ["he"]}}
        }))];
        let args =
            json!({"action":"play","lang":"PRIVATE","query":"blue","subject":"PRIVATE bird"});
        let call = fixture_tool_call(&tools, "sounds", &args, Some("blue bird")).unwrap();
        assert_eq!(
            call,
            json!({"name":"sounds","arguments":{"action":"play"},"query_match":false})
        );
        assert!(fixture_tool_call(&tools, "PRIVATE", &args, None).is_err());
        let matched = fixture_tool_call(&tools, "sounds", &args, Some("bird")).unwrap();
        assert_eq!(matched["query_match"], true);
        let absent = fixture_tool_call(&tools, "sounds", &args, None).unwrap();
        assert!(absent.get("query_match").is_none());
    }

    async fn loopback(
        cfg: VoiceSessionConfig,
        wav: bool,
    ) -> (
        GrokRealtimeVoiceSession,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let accept = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut r: Response| {
                    r.headers_mut().insert(
                        "sec-websocket-protocol",
                        req.headers()["sec-websocket-protocol"].clone(),
                    );
                    Ok(r)
                })
                .await
                .unwrap();
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let setup: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(setup["session"]["turn_detection"]["type"], "server_vad");
            assert_eq!(setup["session"]["audio"]["input"]["format"]["rate"], 16_000);
            ws.send(send(json!({"type":"session.updated"})))
                .await
                .unwrap();
            ws
        };
        let connect = GrokRealtimeVoiceSession::connect_with_client_secret(
            &url,
            "fixture",
            cfg,
            spike_connect_options(wav),
        );
        let (session, ws) = tokio::join!(connect, accept);
        (session.unwrap(), ws)
    }

    fn send(event: Value) -> Message {
        Message::Text(event.to_string().into())
    }

    #[tokio::test]
    async fn spike_wire_errors_are_never_silence_or_raw_provider_text() {
        let out = tempfile::tempdir().unwrap();
        let input = SpikeInput::Wav {
            pcm: &[0; 640],
            tools: &[],
            expected_query: None,
        };
        for event in [
            send(json!({"type":"error", "error":{"message":"PRIVATE"}})),
            Message::Close(None),
            send(json!({"type":"response.audio.delta","delta":"AQ=="})),
        ] {
            let (session, mut ws) = loopback(test_session_config(), true).await;
            ws.send(event).await.unwrap();
            let report = collect_spike(
                &session,
                input,
                Instant::now(),
                "test".into(),
                "ara".into(),
                out.path(),
            )
            .await
            .unwrap();
            assert!(!report.silent_observation && !report.turn_complete);
            assert!(!report.errors.is_empty());
            assert!(!serde_json::to_string(&report).unwrap().contains("PRIVATE"));
        }
    }

    fn test_session_config() -> VoiceSessionConfig {
        VoiceSessionConfig {
            model: DEFAULT_XAI_LIVE_MODEL.into(),
            voice: "ara".into(),
            system_instruction: "Test".into(),
            tools: vec![],
            manual_vad: false,
        }
    }

    #[tokio::test]
    async fn spike_wire_quiet_window_emits_no_fake_response_or_speech() {
        let out = tempfile::tempdir().unwrap();
        let (session, mut ws) = loopback(test_session_config(), true).await;
        let path = out.path().join("PRIVATE-fixture.wav");
        std::fs::write(&path, encode_pcm16_wav(&[0; 320], 16_000, 1)).unwrap();
        let options = XaiVoiceSpikeOptions {
            input_wav: Some(&path),
            ..Default::default()
        };
        let pcm = options.load_fixture().unwrap().unwrap();
        let input = SpikeInput::Wav {
            pcm: &pcm,
            tools: &[],
            expected_query: Some("PRIVATE"),
        };
        let started = Instant::now();
        let run = collect_spike(
            &session,
            input,
            started,
            "test".into(),
            "ara".into(),
            out.path(),
        );
        let peer = async {
            let mut count = 0;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(v["type"], "input_audio_buffer.append");
                count += 1;
            }
            assert_eq!(count, 61);
        };
        let (result, ()) = tokio::join!(run, peer);
        let report = result.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(4));
        assert!(report.errors.is_empty() && report.silent_observation && !report.turn_complete);
        assert!(!report.saw_input_speech && !report.saw_input_transcript);
        assert!(report.end_of_speech_ms.is_none() && report.first_audio_ms.is_none());
        assert!(report.first_tool_ms.is_none() && report.tool_calls.is_empty());
        assert_eq!(report.audio_stats.sample_count, 0);
        assert_eq!(report.input_transcript_class, crate::TranscriptClass::Empty);
        assert_eq!(report.query_match, Some(false));
        assert!(!serde_json::to_string(&report).unwrap().contains("PRIVATE"));
    }

    #[tokio::test]
    async fn rejected_recording_followed_by_success_keeps_both_calls_without_losing_the_session() {
        let tools = [ToolDefinition::new("music").with_parameters(json!({
            "properties":{"action":{"enum":["play"]}}
        }))];
        let (session, mut ws) = loopback(test_session_config(), true).await;
        let peer = tokio::spawn(async move {
            let mut calls = 0;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let event: Value = serde_json::from_str(&text).unwrap();
                match event["type"].as_str() {
                    Some("input_audio_buffer.append") if calls == 0 => {
                        ws.send(send(json!({"type":"input_audio_buffer.speech_stopped"})))
                            .await
                            .unwrap();
                    }
                    Some("response.create") if calls == 1 => {}
                    Some("conversation.item.create") => {
                        let result: Value =
                            serde_json::from_str(event["item"]["output"].as_str().unwrap())
                                .unwrap();
                        if calls == 1 {
                            assert_eq!(result["retryable"], false);
                            assert_eq!(result["code"], "no_confident_match");
                        } else {
                            assert!(crate::voice::is_silent_tool_response_payload(&result));
                        }
                        continue;
                    }
                    _ => continue,
                }
                let query = ["Unknown", "Peak by Twilight"][calls];
                calls += 1;
                for item in [
                    json!({"type":"response.created"}),
                    json!({"type":"response.function_call_arguments.done","call_id":format!("call-{calls}"),
                        "name":"music","arguments":{"action":"play","query":query}}),
                    json!({"type":"response.done","response":{"status":"completed"}}),
                ] {
                    ws.send(send(item)).await.unwrap();
                }
            }
            assert_eq!(calls, 2);
        });
        let mut cap = SpikeCapture {
            dialogue: true,
            track: Some(catalog::Target {
                title: "Peak".into(),
                artist: "Twilight".into(),
            }),
            ..Default::default()
        };
        let input = SpikeInput::Wav {
            pcm: &[0; 640],
            tools: &tools,
            expected_query: Some("Peak Twilight"),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            cap.run(&session, input, Instant::now(), &mut String::new()),
        )
        .await;
        let _ = session.close().await;
        peer.await.unwrap();
        assert_eq!(result.unwrap(), Ok(()));
        assert_eq!((cap.completions, cap.premature_turn_completes), (1, 0));
        assert!(cap.turn_complete_at.is_some());
        assert_eq!(cap.tool_calls.len(), 2);
        assert_eq!(cap.tool_calls[0]["selection"], "no_match");
        assert_eq!(cap.tool_calls[1]["selection"], "requested");
    }

    #[tokio::test]
    async fn spike_wire_text_keeps_existing_prompt_and_caption_behavior() {
        let out = tempfile::tempdir().unwrap();
        let (session, mut ws) = loopback(test_session_config(), false).await;
        let peer = async {
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let item: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(item["item"]["content"][0]["text"], "say hello");
            let msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let create: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(create["type"], "response.create");
            for event in [
                json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                json!({"type":"response.audio_transcript.delta","delta":"hello"}),
                json!({"type":"response.done","response":{"status":"completed"}}),
            ] {
                ws.send(send(event)).await.unwrap();
            }
        };
        let run = collect_spike(
            &session,
            SpikeInput::Text("say hello"),
            Instant::now(),
            "test".into(),
            "ara".into(),
            out.path(),
        );
        let (result, ()) = tokio::join!(run, peer);
        let report = result.unwrap();
        assert!(report.errors.is_empty() && report.turn_complete && !report.silent_observation);
        assert_eq!(report.output_transcript, "hello");
        assert_eq!(report.audio_stats.sample_count, 2);
        assert!(report.input_audio_ms.is_none() && report.query_match.is_none());
    }

    #[tokio::test]
    async fn spike_wire_paces_pcm_drains_during_tail_and_times_server_vad() {
        for action in ["search", "play"] {
            check_paced_sound(action).await;
        }
    }

    async fn check_paced_sound(action: &'static str) {
        let out = tempfile::tempdir().unwrap();
        let (system_instruction, tools) =
            crate::voice_openai_codex::build_prod_facade_spike_config(out.path()).unwrap();
        let cfg = VoiceSessionConfig {
            system_instruction,
            tools: tools.clone(),
            ..test_session_config()
        };
        let started = Instant::now() - Duration::from_millis(50);
        let (session, mut ws) = loopback(cfg, true).await;
        let server = tokio::spawn(async move {
            let start = Instant::now();
            let mut frames = 0;
            let mut answered = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                match v["type"].as_str().unwrap() {
                    "input_audio_buffer.append" => {
                        frames += 1;
                        let bytes = BASE64_STANDARD
                            .decode(v["audio"].as_str().unwrap())
                            .unwrap();
                        assert_eq!(bytes, vec![if frames == 11 { 7 } else { 0 }; 640]);
                        if frames == 11 {
                            assert!(start.elapsed() >= Duration::from_millis(160));
                            ws.send(send(json!({"type":"input_audio_buffer.speech_started"})))
                                .await
                                .unwrap();
                        } else if frames == 37 {
                            // Both paths continue in the live voice. Search may
                            // receive its final ASR after the spoken reply.
                            if action == "play" {
                                ws.send(send(json!({"type":"conversation.item.input_audio_transcription.completed",
                                    "transcript":"חתול שחור"}))).await.unwrap();
                            }
                            for event in [
                                json!({"type":"input_audio_buffer.speech_stopped"}),
                                json!({"type":"response.created"}),
                                json!({"type":"response.function_call_arguments.done", "call_id":"PRIVATE", "name":"sounds",
                                    "arguments":{"subject":"PRIVATE black cat","action":action,"lang":"en"}}),
                                json!({"type":"response.done","response":{"status":"completed"}}),
                            ] {
                                ws.send(send(event)).await.unwrap();
                            }
                        }
                    }
                    "conversation.item.create" => {
                        assert_eq!(v["item"]["type"], "function_call_output");
                        assert_eq!(v["item"]["call_id"], "PRIVATE");
                        assert!(frames < 61, "tool response blocked until end of upload");
                        if action == "play" {
                            let parsed: Value = serde_json::from_str(
                                v["item"]["output"].as_str().unwrap(),
                            )
                            .unwrap();
                            assert_eq!(parsed["status"], "playing");
                            assert_eq!(parsed["reply_lang"], "he");
                        }
                        answered = true;
                    }
                    "response.create" if answered => {
                        let caption = if action == "play" { "הנה חתול!" } else { "PRIVATE cat" };
                        for event in [
                            json!({"type":"response.created"}),
                            json!({"type":"response.audio.delta","delta":"AQACAA=="}),
                            json!({"type":"response.audio_transcript.delta","delta":caption}),
                            json!({"type":"response.done","response":{"status":"completed"}}),
                        ] {
                            ws.send(send(event)).await.unwrap();
                        }
                        if action == "search" {
                            ws.send(send(json!({"type":"conversation.item.input_audio_transcription.completed",
                                "transcript":"חתול שחור"}))).await.unwrap();
                        }
                    }
                    _ => panic!("unexpected text, commit or response frame"),
                }
            }
            assert!(answered);
            assert_eq!(frames, 61);
            assert!(start.elapsed() >= Duration::from_millis(1_100));
        });
        let input = SpikeInput::Wav {
            pcm: &[7; 640],
            tools: &tools,
            expected_query: Some("CAT black"),
        };
        let report = collect_spike(
            &session,
            input,
            started,
            DEFAULT_XAI_LIVE_MODEL.into(),
            "ara".into(),
            out.path(),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert!(report.errors.is_empty());
        assert!(report.turn_complete && !report.silent_observation);
        assert!(report.saw_input_speech && report.saw_input_transcript);
        assert_eq!(report.input_audio_ms, Some(20));
        assert_eq!(report.input_transcript_class, crate::TranscriptClass::He);
        if action == "play" {
            assert_eq!(report.output_transcript_class, crate::TranscriptClass::He);
        } else {
            assert_eq!(report.output_transcript_class, crate::TranscriptClass::En);
        }
        assert_eq!(report.audio_stats.sample_count, 2);
        assert_eq!(report.query_match, Some(true));
        assert_eq!(report.tool_calls[0]["arguments"]["lang"], "en");
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("PRIVATE") && !json.contains("חתול") && !json.contains("black"));
        assert!(report.connect_ms >= 50);
        let speech = report.input_speech_started_ms.unwrap();
        let eos = report.end_of_speech_ms.unwrap();
        assert!(speech >= report.connect_ms + 150);
        assert!(eos >= speech + 400);
        assert!(eos <= report.first_tool_ms.unwrap());
        assert!(report.first_tool_ms.unwrap() <= report.first_audio_ms.unwrap());
    }

    #[test]
    fn native_revision_grant_anchors_to_last_input_word_ms() {
        let rev = crate::voice::spoken::REVISION_WAIT_MS;

        // Late native handoff (>400 ms after last incremental word): 0 ms extra wait.
        let mut late = SpikeCapture::default();
        late.observe_transcription("Поставь таймер на три минуты", false, 774);
        late.observe_admission(true, 1_507);
        assert_eq!(late.granted_ms, Some(1_507));

        // Prompt native handoff (50 ms after last incremental word): waits remaining 350 ms.
        let mut prompt = SpikeCapture::default();
        prompt.observe_transcription("Set a timer for three minutes", false, 900);
        prompt.observe_admission(true, 950);
        assert_eq!(prompt.granted_ms, Some(950 + (rev - 50)));

        // Interruption clears last_word_ms so a fresh turn starts with its own anchor.
        let mut interrupted = SpikeCapture::default();
        interrupted.observe_transcription("Set a timer for three minutes", false, 200);
        interrupted.observe_onset(true, 1_000);
        assert_eq!(interrupted.last_word_ms, None);
        interrupted.observe_transcription("Set a timer for four minutes", false, 1_100);
        interrupted.observe_admission(true, 1_180);
        assert_eq!(interrupted.granted_ms, Some(1_180 + (rev - 80)));
    }
}
