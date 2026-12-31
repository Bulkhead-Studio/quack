// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust OpenAI-Standard Modular Voice Pipeline (`VoiceSession`).
//!
//! Connects three explicit OpenAI-standard HTTP endpoints (defaulting to one shared local server
//! URL such as Jetson AGX Orin, or independently overridden per stage):
//! 1. **ASR:** `POST /v1/audio/transcriptions` (`multipart/form-data`, 16 kHz mono WAV, language
//!    auto-detected across EN / HE / RU).
//! 2. **Voice Brain:** `POST /v1/chat/completions` (`stream: true`, OpenAI function `tools`,
//!    bounded multi-turn history, silent-ack fast path, clause-pipelined streaming).
//! 3. **Expressive TTS:** `POST /v1/audio/speech` (`response_format: "pcm"`, chunked 24 kHz mono
//!    PCM16 with 2-byte boundary alignment, forwarding brain-driven `[tone:...]` directives while
//!    stripping tags before `VoiceEvent::OutputTranscript`).

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::AbortHandle;

use crate::system2::{normalize_openai_endpoint, validate_provider_url_with_policy};
use crate::voice::{
    ToolReplyPlan, VoiceEvent, VoiceFrameAuthorizer, VoiceSession, VoiceSessionConfig,
    classify_tool_response_batch, ensure_rustls_crypto_provider, extract_leading_tone_tag,
    is_standalone_meta_asr_phrase, sanitize_output_transcript_delta,
};
use crate::voice_openai_realtime::{DEFAULT_LOCAL_VOICE, resolve_local_voice};

pub const DEFAULT_LOCAL_ASR_MODEL: &str = "whisper-large-v3-turbo-trilingual";
pub const DEFAULT_LOCAL_BRAIN_MODEL: &str = "qwen4-35b-a3b";
pub const DEFAULT_LOCAL_TTS_MODEL: &str = "qwen3-tts-trilingual";
const MAX_PCM_BUFFER_BYTES: usize = 30 * 16_000 * 2; // 30 s @ 16 kHz mono PCM16
const MIN_SPEECH_TRIGGER_BYTES: usize = 16_000 * 2 / 5; // 200 ms active speech
const PREROLL_RING_BYTES: usize = 16_000 * 2 * 320 / 1000; // 320 ms pre-roll
const MAX_BRAIN_TOOL_ROUNDS: usize = 4;
const MAX_HISTORY_MESSAGES: usize = 32;
const SPEECH_RMS_THRESHOLD: f32 = 0.004; // ~ -48 dBFS
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Typed errors returned by [`ModularVoiceSession`].
#[derive(Debug, Clone, thiserror::Error)]
pub enum ModularVoiceError {
    #[error("modular voice invalid config: {0}")]
    InvalidConfig(String),
    #[error("modular voice URL blocked: {0}")]
    UrlBlocked(String),
    #[error("modular voice transport error: {0}")]
    Transport(String),
}

impl ModularVoiceError {
    pub fn is_fallback_eligible(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "modular_invalid_config",
            Self::UrlBlocked(_) => "modular_url_blocked",
            Self::Transport(_) => "modular_unreachable",
        }
    }
}

/// Endpoint & model configuration for [`ModularVoiceSession`].
#[derive(Clone)]
pub struct ModularVoiceConnectOptions {
    pub asr_base_url: String,
    pub asr_model: String,
    pub llm_base_url: String,
    pub llm_model: String,
    pub tts_base_url: String,
    pub tts_model: String,
    pub tts_voice: String,
    /// `"auto"` | `"instructions"` | `"off"`.
    pub tts_style_mode: String,
    pub api_key: Option<String>,
    pub allow_lan_http: bool,
    pub allow_loopback: bool,
    pub allow_tailscale: bool,
    pub silence_duration_ms: u32,
    pub request_timeout: Duration,
}

impl fmt::Debug for ModularVoiceConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModularVoiceConnectOptions")
            .field("asr_base_url", &self.asr_base_url)
            .field("asr_model", &self.asr_model)
            .field("llm_base_url", &self.llm_base_url)
            .field("llm_model", &self.llm_model)
            .field("tts_base_url", &self.tts_base_url)
            .field("tts_model", &self.tts_model)
            .field("tts_voice", &self.tts_voice)
            .field("tts_style_mode", &self.tts_style_mode)
            .field("has_api_key", &self.api_key.as_deref().is_some_and(|k| !k.is_empty()))
            .field("allow_lan_http", &self.allow_lan_http)
            .field("allow_loopback", &self.allow_loopback)
            .field("allow_tailscale", &self.allow_tailscale)
            .field("silence_duration_ms", &self.silence_duration_ms)
            .finish()
    }
}

impl Default for ModularVoiceConnectOptions {
    fn default() -> Self {
        Self {
            asr_base_url: String::new(),
            asr_model: DEFAULT_LOCAL_ASR_MODEL.into(),
            llm_base_url: String::new(),
            llm_model: DEFAULT_LOCAL_BRAIN_MODEL.into(),
            tts_base_url: String::new(),
            tts_model: DEFAULT_LOCAL_TTS_MODEL.into(),
            tts_voice: DEFAULT_LOCAL_VOICE.into(),
            tts_style_mode: "auto".into(),
            api_key: None,
            allow_lan_http: true,
            allow_loopback: false,
            allow_tailscale: true,
            silence_duration_ms: 500,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

#[derive(Default)]
struct AudioCaptureBuffer {
    preroll: VecDeque<u8>,
    utterance: Vec<u8>,
    speech_started: bool,
    active_speech_bytes: usize,
    trailing_silence_bytes: usize,
}

impl AudioCaptureBuffer {
    fn clear(&mut self) {
        self.preroll.clear();
        self.utterance.clear();
        self.speech_started = false;
        self.active_speech_bytes = 0;
        self.trailing_silence_bytes = 0;
    }

    fn push(
        &mut self,
        pcm: &[u8],
        silence_trigger_bytes: usize,
        auto_commit_on_silence: bool,
    ) -> Option<Vec<u8>> {
        if pcm.len() < 2 {
            return None;
        }
        let rms = pcm16_rms(pcm);
        let is_voiced = rms >= SPEECH_RMS_THRESHOLD;
        if !self.speech_started {
            if is_voiced {
                self.speech_started = true;
                self.utterance.extend(self.preroll.drain(..));
                self.utterance.extend_from_slice(pcm);
                self.active_speech_bytes = pcm.len();
                self.trailing_silence_bytes = 0;
            } else {
                self.preroll.extend(pcm.iter().copied());
                while self.preroll.len() > PREROLL_RING_BYTES {
                    self.preroll.pop_front();
                }
            }
            return None;
        }

        let remaining_cap = MAX_PCM_BUFFER_BYTES.saturating_sub(self.utterance.len());
        let take = pcm.len().min(remaining_cap);
        self.utterance.extend_from_slice(&pcm[..take]);
        if is_voiced {
            self.active_speech_bytes = self.active_speech_bytes.saturating_add(take);
            self.trailing_silence_bytes = 0;
        } else {
            self.trailing_silence_bytes = self.trailing_silence_bytes.saturating_add(take);
        }

        if self.utterance.len() >= MAX_PCM_BUFFER_BYTES
            || (auto_commit_on_silence
                && self.active_speech_bytes >= MIN_SPEECH_TRIGGER_BYTES
                && self.trailing_silence_bytes >= silence_trigger_bytes)
        {
            return self.take_utterance();
        }
        None
    }

    fn take_utterance(&mut self) -> Option<Vec<u8>> {
        if self.utterance.len() < MIN_SPEECH_TRIGGER_BYTES {
            self.clear();
            return None;
        }
        let out = std::mem::take(&mut self.utterance);
        self.clear();
        Some(out)
    }
}

fn pcm16_rms(pcm: &[u8]) -> f32 {
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for chunk in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
        sum_sq += s * s;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f64).sqrt() as f32
    }
}

/// Wrap 16 kHz mono signed-16-bit LE PCM in a canonical 44-byte RIFF/WAVE header.
fn encode_pcm16_16k_wav(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let riff_len = 36u32.saturating_add(data_len);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&16_000u32.to_le_bytes()); // sample rate
    wav.extend_from_slice(&(16_000u32 * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// Build an RFC 7578 `multipart/form-data` payload for `/v1/audio/transcriptions` (zero extra deps).
fn build_asr_multipart(model: &str, wav_bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "----QuackAudioBoundary7f9c3e2a";
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn to_chat_completions_tools(cfg: &VoiceSessionConfig) -> Vec<Value> {
    cfg.tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": crate::voice_openai_codex::enrich_realtime_tool_description(
                        &t.name,
                        t.description.as_deref(),
                    ),
                    "parameters": t.parameters.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                }
            })
        })
        .collect()
}

fn build_modular_system_prompt(base: &str, tts_style_mode: &str) -> String {
    let trimmed = base.trim();
    if tts_style_mode.eq_ignore_ascii_case("off") {
        return trimmed.to_string();
    }
    let prosody_rule = "EXPRESSIVE TONE CONTROL:\n- Optionally start a spoken reply with one short tag `[tone:warm]`, `[tone:calm]`, `[tone:cheerful]`, `[tone:playful]`, `[tone:soft]`, `[tone:whisper]`, `[tone:excited]`, or `[tone:empathetic]` matching the moment. Never explain the tag.";
    if trimmed.is_empty() {
        prosody_rule.to_string()
    } else {
        format!("{trimmed}\n\n{prosody_rule}")
    }
}

fn tone_to_instructions(tone: &str) -> &'static str {
    match tone.trim().to_ascii_lowercase().as_str() {
        "warm" => "Speak warmly and naturally.",
        "calm" => "Speak calmly and steadily.",
        "cheerful" => "Speak cheerfully with light upbeat energy.",
        "playful" => "Speak playfully and warmly.",
        "soft" => "Speak softly and gently.",
        "whisper" | "whispering" => "Speak in a very quiet, gentle whisper.",
        "excited" => "Speak with bright, concise enthusiasm.",
        "empathetic" => "Speak with warm empathy and care.",
        _ => "Speak clearly and naturally.",
    }
}

fn keep_trailing_bytes_on_boundary(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut keep_start = s.len() - max_bytes;
    while keep_start < s.len() && !s.is_char_boundary(keep_start) {
        keep_start += 1;
    }
    s.drain(..keep_start);
}

fn trailing_partial_tag_prefix_len(text: &str, tag: &str) -> usize {
    let max_k = tag.len().saturating_sub(1).min(text.len());
    for k in (1..=max_k).rev() {
        let start = text.len() - k;
        if text.is_char_boundary(start) && text[start..].eq_ignore_ascii_case(&tag[..k]) {
            return k;
        }
    }
    0
}

fn strip_think_blocks(text: &str) -> String {
    let mut out = text.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(open) = lower.find("<think>") else {
            break;
        };
        let after = open + 7;
        if let Some(close_rel) = lower[after..].find("</think>") {
            out.drain(open..after + close_rel + 8);
        } else {
            out.truncate(open);
            break;
        }
    }
    out
}

/// Incremental sentence/clause splitter for streaming LLM tokens into expressive TTS chunks.
struct StreamingClauseSplitter {
    buf: String,
    think_tail: String,
    in_think: bool,
    active_tone: Option<String>,
}

impl StreamingClauseSplitter {
    fn new() -> Self {
        Self {
            buf: String::new(),
            think_tail: String::new(),
            in_think: false,
            active_tone: None,
        }
    }

    fn push_delta(&mut self, delta: &str) -> Vec<(String, Option<String>)> {
        if self.in_think {
            self.think_tail.push_str(delta);
        } else {
            self.buf.push_str(delta);
        }
        self.strip_inline_think();
        let mut ready = Vec::new();
        // Hold back while an unclosed leading `[tone:...` prefix is still streaming.
        let trimmed_start = self.buf.trim_start();
        if trimmed_start.starts_with('[')
            && !trimmed_start.contains(']')
            && trimmed_start.len() <= 32
        {
            return ready;
        }
        loop {
            let hold_back = if self.in_think {
                0
            } else {
                trailing_partial_tag_prefix_len(&self.buf, "<think>")
            };
            let max_split = self.buf.len().saturating_sub(hold_back);
            if let Some(split_pos) = find_clause_boundary(&self.buf)
                && split_pos <= max_split
            {
                let raw_clause = self.buf[..split_pos].to_string();
                self.buf.drain(..split_pos);
                if let Some(item) = self.finalize_clause(&raw_clause) {
                    ready.push(item);
                }
            } else {
                break;
            }
        }
        ready
    }

    fn flush_remaining(&mut self) -> Option<(String, Option<String>)> {
        self.strip_inline_think();
        self.think_tail.clear();
        let rem = std::mem::take(&mut self.buf);
        self.finalize_clause(&rem)
    }

    fn strip_inline_think(&mut self) {
        loop {
            if self.in_think {
                let lower = self.think_tail.to_ascii_lowercase();
                if let Some(close) = lower.find("</think>") {
                    let after = self.think_tail[close + 8..].to_string();
                    self.think_tail.clear();
                    self.in_think = false;
                    self.buf.push_str(&after);
                } else {
                    keep_trailing_bytes_on_boundary(&mut self.think_tail, 7);
                    break;
                }
            } else {
                let lower = self.buf.to_ascii_lowercase();
                if let Some(open) = lower.find("<think>") {
                    let after = open + 7;
                    if let Some(close_rel) = lower[after..].find("</think>") {
                        self.buf.drain(open..after + close_rel + 8);
                    } else {
                        let tail = self.buf[after..].to_string();
                        self.buf.truncate(open);
                        self.think_tail = tail;
                        keep_trailing_bytes_on_boundary(&mut self.think_tail, 7);
                        self.in_think = true;
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }

    fn finalize_clause(&mut self, raw: &str) -> Option<(String, Option<String>)> {
        let (maybe_tone, after_tone) = extract_leading_tone_tag(raw);
        if let Some(tone) = maybe_tone {
            self.active_tone = Some(tone);
        }
        let clean = sanitize_output_transcript_delta(after_tone)
            .trim()
            .to_string();
        if clean.is_empty() {
            None
        } else {
            Some((clean, self.active_tone.clone()))
        }
    }
}

fn find_clause_boundary(buf: &str) -> Option<usize> {
    let mut char_count = 0usize;
    let mut iter = buf.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        char_count += 1;
        let next_idx = idx + ch.len_utf8();
        let next_is_boundary = iter
            .peek()
            .is_none_or(|&(_, next_ch)| next_ch.is_whitespace());
        if matches!(ch, '.' | '!' | '?' | '\u{05C3}' | '\n') && next_is_boundary && char_count >= 4 {
            return Some(next_idx);
        }
        if matches!(ch, ',' | ';' | ':') && next_is_boundary && char_count >= 48 {
            return Some(next_idx);
        }
    }
    None
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct PendingToolBatch {
    generation: u64,
    expected_ids: Vec<String>,
    received: Vec<(String, String, Value)>,
    cancelled_ids: Vec<String>,
    round: usize,
}

struct ModularShared {
    client: reqwest::Client,
    request_timeout: Duration,
    asr_url: String,
    asr_model: String,
    llm_url: String,
    llm_model: String,
    tts_url: String,
    tts_model: String,
    tts_voice: String,
    tts_style_mode: String,
    api_key: Option<String>,
    tools_json: Vec<Value>,
    history: Mutex<Vec<Value>>,
    events: Mutex<VecDeque<VoiceEvent>>,
    events_notify: Notify,
    pending_tools: std::sync::Mutex<PendingToolBatch>,
    prefetcher: std::sync::RwLock<Option<Arc<crate::voice::prefetch::PausePartialPrefetcher>>>,
    active_task: Mutex<Option<AbortHandle>>,
    turn_gen: AtomicU64,
    closed: AtomicBool,
}

impl ModularShared {
    async fn push_event(&self, ev: VoiceEvent) {
        self.events.lock().await.push_back(ev);
        self.events_notify.notify_one();
    }

    fn auth_headers(&self) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        if let Some(key) = self.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            let mut hv = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|e| format!("invalid Authorization header: {e}"))?;
            hv.set_sensitive(true);
            headers.insert(AUTHORIZATION, hv);
        }
        Ok(headers)
    }

    async fn abort_active_task(&self) {
        self.turn_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(handle) = self.active_task.lock().await.take() {
            handle.abort();
        }
        let mut batch = self.pending_tools.lock().unwrap();
        *batch = PendingToolBatch::default();
    }

    async fn spawn_pipeline(self: &Arc<Self>, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(fut).abort_handle();
        let prev = self.active_task.lock().await.replace(handle);
        if let Some(old) = prev {
            old.abort();
        }
    }

    async fn run_asr_and_brain(self: Arc<Self>, turn_generation: u64, pcm: Vec<u8>) {
        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        // User audio has been finalized and handed to ASR: enter Thinking uniformly
        // without waiting for ASR HTTP completion.
        self.push_event(VoiceEvent::InputSpeechEnded).await;
        let wav = encode_pcm16_16k_wav(&pcm);
        let (ct, body) = build_asr_multipart(&self.asr_model, &wav);
        let headers = match self.auth_headers() {
            Ok(h) => h,
            Err(e) => {
                self.push_event(VoiceEvent::Error(e)).await;
                return;
            }
        };
        let resp = match tokio::time::timeout(
            self.request_timeout,
            self.client
                .post(&self.asr_url)
                .headers(headers)
                .header(CONTENT_TYPE, ct)
                .body(body)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!("modular ASR request failed: {e}")))
                        .await;
                }
                return;
            }
            Err(_) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!(
                        "modular ASR request timed out after {}s",
                        self.request_timeout.as_secs()
                    )))
                    .await;
                }
                return;
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_text = tokio::time::timeout(self.request_timeout, resp.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                self.push_event(VoiceEvent::Error(format!(
                    "modular ASR HTTP {status}: {}",
                    err_text.trim()
                )))
                .await;
            }
            return;
        }
        let parsed: Value = match tokio::time::timeout(self.request_timeout, resp.json()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!("modular ASR invalid JSON: {e}")))
                        .await;
                }
                return;
            }
            Err(_) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!(
                        "modular ASR response timed out after {}s",
                        self.request_timeout.as_secs()
                    )))
                    .await;
                }
                return;
            }
        };
        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        let text = parsed
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if let Some(pre) = self.prefetcher.read().ok().and_then(|g| g.clone()) {
            pre.reconcile_final(text);
        }
        if text.is_empty() || is_standalone_meta_asr_phrase(text) {
            log::debug!(
                event = "modular_asr_empty_suppressed";
                "modular ASR returned empty or meta non-speech transcript; suppressing reply"
            );
            self.push_event(VoiceEvent::TurnComplete).await;
            return;
        }
        self.push_event(VoiceEvent::InputTranscript(text.to_string()))
            .await;
        self.push_event(VoiceEvent::InputTranscriptComplete(Some(text.to_string())))
            .await;

        {
            let mut hist = self.history.lock().await;
            hist.push(json!({ "role": "user", "content": text }));
            trim_history(&mut hist);
        }
        self.run_brain_round(turn_generation, 0).await;
    }

    async fn run_brain_round(self: Arc<Self>, turn_generation: u64, round: usize) {
        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        if round >= MAX_BRAIN_TOOL_ROUNDS {
            self.push_event(VoiceEvent::TurnComplete).await;
            return;
        }

        let messages = self.history.lock().await.clone();
        let mut body = json!({
            "model": self.llm_model,
            "messages": messages,
            "stream": true,
        });
        if !self.tools_json.is_empty() {
            body["tools"] = Value::Array(self.tools_json.clone());
            body["tool_choice"] = Value::String("auto".into());
        }
        let headers = match self.auth_headers() {
            Ok(h) => h,
            Err(e) => {
                self.push_event(VoiceEvent::Error(e)).await;
                return;
            }
        };
        let mut resp = match tokio::time::timeout(
            self.request_timeout,
            self.client
                .post(&self.llm_url)
                .headers(headers)
                .header(CONTENT_TYPE, "application/json")
                .json(&body)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!("modular LLM request failed: {e}")))
                        .await;
                }
                return;
            }
            Err(_) => {
                if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                    self.push_event(VoiceEvent::Error(format!(
                        "modular LLM request timed out after {}s",
                        self.request_timeout.as_secs()
                    )))
                    .await;
                }
                return;
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_text = tokio::time::timeout(self.request_timeout, resp.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                self.push_event(VoiceEvent::Error(format!(
                    "modular LLM HTTP {status}: {}",
                    err_text.trim()
                )))
                .await;
            }
            return;
        }

        let (tts_tx, mut tts_rx) = mpsc::unbounded_channel::<(String, Option<String>)>();
        let tts_shared = Arc::clone(&self);
        let tts_worker = tokio::spawn(async move {
            while let Some((clause, tone)) = tts_rx.recv().await {
                if tts_shared.turn_gen.load(Ordering::Acquire) != turn_generation {
                    break;
                }
                if let Err(err) = tts_shared
                    .stream_tts_clause(turn_generation, &clause, tone.as_deref())
                    .await
                {
                    if tts_shared.turn_gen.load(Ordering::Acquire) == turn_generation {
                        tts_shared.push_event(VoiceEvent::Error(err)).await;
                    }
                    break;
                }
            }
        });
        let _tts_abort = AbortOnDrop(tts_worker.abort_handle());

        let mut sse_bytes: Vec<u8> = Vec::new();
        let mut splitter = StreamingClauseSplitter::new();
        let mut full_assistant_text = String::new();
        let mut tool_calls_by_idx: std::collections::BTreeMap<usize, (String, String, String)> =
            std::collections::BTreeMap::new();
        let mut saw_tool_call = false;

        macro_rules! process_sse_line {
            ($raw_line:expr) => {{
                let line_str = String::from_utf8_lossy($raw_line);
                let line = line_str.trim();
                if !line.is_empty() && !line.starts_with(':') {
                    if let Some(data) = line.strip_prefix("data:") {
                        let data = data.trim();
                        if data != "[DONE]" {
                            if let Ok(val) = serde_json::from_str::<Value>(data)
                                && let Some(delta) = val.pointer("/choices/0/delta")
                            {
                                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array)
                                {
                                    saw_tool_call = true;
                                    for tc in tcs {
                                        let idx = tc
                                            .get("index")
                                            .and_then(Value::as_u64)
                                            .unwrap_or(0)
                                            as usize;
                                        let entry = tool_calls_by_idx.entry(idx).or_default();
                                        if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                            entry.0.push_str(id);
                                        }
                                        if let Some(name) =
                                            tc.pointer("/function/name").and_then(Value::as_str)
                                        {
                                            entry.1.push_str(name);
                                        }
                                        if let Some(args) = tc
                                            .pointer("/function/arguments")
                                            .and_then(Value::as_str)
                                        {
                                            entry.2.push_str(args);
                                        }
                                    }
                                }
                                if let Some(content) = delta.get("content").and_then(Value::as_str)
                                    && !content.is_empty()
                                {
                                    full_assistant_text.push_str(content);
                                    if !saw_tool_call {
                                        for (clause, tone) in splitter.push_delta(content) {
                                            self.push_event(VoiceEvent::OutputTranscript(format!(
                                                "{clause} "
                                            )))
                                            .await;
                                            let _ = tts_tx.send((clause, tone));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }};
        }

        loop {
            let chunk = match tokio::time::timeout(self.request_timeout, resp.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    drop(tts_tx);
                    if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                        self.push_event(VoiceEvent::Error(format!(
                            "modular LLM SSE stream error: {e}"
                        )))
                        .await;
                    }
                    return;
                }
                Err(_) => {
                    drop(tts_tx);
                    if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                        self.push_event(VoiceEvent::Error(format!(
                            "modular LLM SSE stream timed out after {}s",
                            self.request_timeout.as_secs()
                        )))
                        .await;
                    }
                    return;
                }
            };
            if self.turn_gen.load(Ordering::Acquire) != turn_generation {
                drop(tts_tx);
                return;
            }
            sse_bytes.extend_from_slice(&chunk);
            while let Some(nl) = sse_bytes.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = sse_bytes.drain(..=nl).collect();
                process_sse_line!(&raw_line);
            }
        }
        if !sse_bytes.is_empty() {
            let trailing = std::mem::take(&mut sse_bytes);
            process_sse_line!(&trailing);
        }

        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            drop(tts_tx);
            tts_worker.abort();
            return;
        }

        if !tool_calls_by_idx.is_empty() {
            drop(tts_tx);
            tts_worker.abort();
            let mut assistant_calls_json = Vec::new();
            let mut emitted_calls = Vec::new();
            let mut expected_ids = Vec::new();
            for (idx, (id, name, args_str)) in tool_calls_by_idx {
                let call_id = if id.trim().is_empty() {
                    format!("mod_call_{round}_{idx}")
                } else {
                    id
                };
                let args_val = serde_json::from_str::<Value>(&args_str).unwrap_or_else(|_| json!({}));
                assistant_calls_json.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": if args_str.is_empty() { "{}".to_string() } else { args_str },
                    }
                }));
                expected_ids.push(call_id.clone());
                emitted_calls.push(VoiceEvent::ToolCall {
                    call_id,
                    name,
                    arguments: args_val,
                });
            }
            {
                let mut hist = self.history.lock().await;
                hist.push(json!({
                    "role": "assistant",
                    "content": Value::Null,
                    "tool_calls": assistant_calls_json,
                }));
                trim_history(&mut hist);
            }
            {
                let mut batch = self.pending_tools.lock().unwrap();
                *batch = PendingToolBatch {
                    generation: turn_generation,
                    expected_ids,
                    received: Vec::new(),
                    cancelled_ids: Vec::new(),
                    round,
                };
            }
            for ev in emitted_calls {
                self.push_event(ev).await;
            }
            return;
        }

        if let Some((clause, tone)) = splitter.flush_remaining() {
            self.push_event(VoiceEvent::OutputTranscript(clause.clone()))
                .await;
            let _ = tts_tx.send((clause, tone));
        }
        drop(tts_tx);
        let _ = tts_worker.await;

        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        let stripped_think = strip_think_blocks(&full_assistant_text);
        let clean_hist = sanitize_output_transcript_delta(&stripped_think)
            .trim()
            .to_string();
        if !clean_hist.is_empty() {
            let mut hist = self.history.lock().await;
            hist.push(json!({ "role": "assistant", "content": clean_hist }));
            trim_history(&mut hist);
        }
        self.push_event(VoiceEvent::TurnComplete).await;
    }

    async fn speak_direct_reply(self: Arc<Self>, turn_generation: u64, text: String) {
        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        self.push_event(VoiceEvent::OutputTranscript(text.clone()))
            .await;
        if let Err(e) = self
            .stream_tts_clause(turn_generation, &text, Some("playful"))
            .await
        {
            if self.turn_gen.load(Ordering::Acquire) == turn_generation {
                self.push_event(VoiceEvent::Error(e)).await;
            }
            return;
        }
        if self.turn_gen.load(Ordering::Acquire) != turn_generation {
            return;
        }
        {
            let mut hist = self.history.lock().await;
            hist.push(json!({ "role": "assistant", "content": text }));
            trim_history(&mut hist);
        }
        self.push_event(VoiceEvent::TurnComplete).await;
    }

    async fn finish_tool_batch(
        self: &Arc<Self>,
        batch_generation: u64,
        rec: Vec<(String, String, Value)>,
        cancelled: Vec<String>,
        round: usize,
    ) {
        if self.turn_gen.load(Ordering::Acquire) != batch_generation {
            return;
        }
        let plan = classify_tool_response_batch(&rec);
        {
            let mut hist = self.history.lock().await;
            if self.turn_gen.load(Ordering::Acquire) != batch_generation {
                return;
            }
            for (call_id, _name, val) in rec {
                let content = match val {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                hist.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content,
                }));
            }
            for call_id in cancelled {
                hist.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": "{\"ok\":false,\"cancelled\":true}",
                }));
            }
            trim_history(&mut hist);
        }
        if self.turn_gen.load(Ordering::Acquire) != batch_generation {
            return;
        }
        match plan {
            ToolReplyPlan::Silent => {
                self.push_event(VoiceEvent::TurnComplete).await;
            }
            ToolReplyPlan::SoundLeadIn { text } => {
                let shared = Arc::clone(self);
                self.spawn_pipeline(shared.speak_direct_reply(batch_generation, text))
                    .await;
            }
            ToolReplyPlan::Continue => {
                let shared = Arc::clone(self);
                self.spawn_pipeline(shared.run_brain_round(batch_generation, round + 1))
                    .await;
            }
        }
    }

    async fn stream_tts_clause(
        &self,
        turn_generation: u64,
        clause: &str,
        tone: Option<&str>,
    ) -> Result<(), String> {
        let mut payload = json!({
            "model": self.tts_model,
            "input": clause,
            "voice": self.tts_voice,
            "response_format": "pcm",
        });
        if !self.tts_style_mode.eq_ignore_ascii_case("off")
            && let Some(t) = tone.map(str::trim).filter(|s| !s.is_empty())
        {
            payload["tone"] = Value::String(t.to_string());
            payload["instructions"] = Value::String(tone_to_instructions(t).to_string());
        }
        let headers = self.auth_headers()?;
        let mut resp = tokio::time::timeout(
            self.request_timeout,
            self.client
                .post(&self.tts_url)
                .headers(headers)
                .header(CONTENT_TYPE, "application/json")
                .json(&payload)
                .send(),
        )
        .await
        .map_err(|_| {
            format!(
                "modular TTS request timed out after {}s",
                self.request_timeout.as_secs()
            )
        })?
        .map_err(|e| format!("modular TTS request failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err_text = tokio::time::timeout(self.request_timeout, resp.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            return Err(format!("modular TTS HTTP {status}: {}", err_text.trim()));
        }

        let mut header_probe = Vec::new();
        let mut header_checked = false;
        let mut carry_byte: Option<u8> = None;

        while let Some(chunk) = tokio::time::timeout(self.request_timeout, resp.chunk())
            .await
            .map_err(|_| {
                format!(
                    "modular TTS stream timed out after {}s",
                    self.request_timeout.as_secs()
                )
            })?
            .map_err(|e| format!("modular TTS stream error: {e}"))?
        {
            if self.turn_gen.load(Ordering::Acquire) != turn_generation {
                return Ok(());
            }
            if chunk.is_empty() {
                continue;
            }
            let raw_slice: Vec<u8> = if !header_checked {
                header_probe.extend_from_slice(&chunk);
                if header_probe.len() < 4 {
                    continue;
                }
                if &header_probe[..4] == b"RIFF" {
                    if header_probe.len() < 44 {
                        continue;
                    }
                    header_checked = true;
                    header_probe.split_off(44)
                } else {
                    header_checked = true;
                    std::mem::take(&mut header_probe)
                }
            } else {
                chunk.to_vec()
            };

            let mut aligned = Vec::with_capacity(raw_slice.len() + 1);
            if let Some(b) = carry_byte.take() {
                aligned.push(b);
            }
            aligned.extend_from_slice(&raw_slice);
            if aligned.len() % 2 == 1 {
                carry_byte = aligned.pop();
            }
            if !aligned.is_empty() {
                self.push_event(VoiceEvent::AudioPcm24k(aligned)).await;
            }
        }
        Ok(())
    }
}

fn trim_history(hist: &mut Vec<Value>) {
    if hist.len() > MAX_HISTORY_MESSAGES {
        // Always keep index 0 (system prompt), and advance past any orphaned leading
        // `role == "tool"` messages whose matching assistant `tool_calls` entry was trimmed.
        let mut drain_end = 1 + (hist.len() - MAX_HISTORY_MESSAGES);
        while drain_end < hist.len()
            && hist[drain_end].get("role").and_then(Value::as_str) == Some("tool")
        {
            drain_end += 1;
        }
        hist.drain(1..drain_end);
    }
}

/// Pure-Rust OpenAI-standard Modular Voice Pipeline implementing [`VoiceSession`].
pub struct ModularVoiceSession {
    shared: Arc<ModularShared>,
    capture: Mutex<AudioCaptureBuffer>,
    silence_trigger_bytes: usize,
    manual_vad: bool,
}

impl ModularVoiceSession {
    /// Validate all 3 OpenAI-standard HTTP URLs and initialize a ready modular voice session.
    pub async fn connect(
        cfg: VoiceSessionConfig,
        opts: ModularVoiceConnectOptions,
    ) -> Result<Self, ModularVoiceError> {
        ensure_rustls_crypto_provider();
        let ssrf_policy = crate::security::SsrfPolicy {
            scheme: if opts.allow_lan_http {
                crate::security::HttpSchemePolicy::HttpsOrLocalLanHttp
            } else if opts.allow_loopback {
                crate::security::HttpSchemePolicy::HttpsOrLoopbackHttp
            } else {
                crate::security::HttpSchemePolicy::HttpsOnly
            },
            allow_loopback: opts.allow_loopback,
            allow_private_lan: true,
            allow_cgnat: opts.allow_tailscale,
            allow_query_or_fragment: false,
            block_local_tld: false,
            block_internal_tld: true,
            block_env_placeholders: true,
        };
        let connect_timeout = opts.request_timeout.min(Duration::from_secs(10));
        let resolve_url = |label: &'static str, raw: String| async move {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ModularVoiceError::InvalidConfig(format!(
                    "modular {label} base_url is empty"
                )));
            }
            let _ = validate_provider_url_with_policy(
                trimmed,
                opts.allow_loopback,
                opts.allow_lan_http,
                opts.allow_tailscale,
            )
            .map_err(|e| match e {
                crate::system2::System2Error::SsrfBlocked(m) => ModularVoiceError::UrlBlocked(m),
                other => ModularVoiceError::InvalidConfig(other.to_string()),
            })?;
            tokio::time::timeout(
                connect_timeout,
                crate::security::resolve_and_validate_ssrf_url(trimmed, ssrf_policy),
            )
            .await
            .map_err(|_| {
                ModularVoiceError::InvalidConfig(format!(
                    "modular {label} DNS resolution timed out after {}s",
                    connect_timeout.as_secs()
                ))
            })?
            .map_err(|e| match e {
                crate::security::SsrfError::Blocked(m) => ModularVoiceError::UrlBlocked(m),
                crate::security::SsrfError::InvalidUrl(m) => ModularVoiceError::InvalidConfig(m),
            })
        };

        let (asr_base, asr_addrs) = resolve_url("asr", opts.asr_base_url.clone()).await?;
        let (llm_base, llm_addrs) = resolve_url("llm", opts.llm_base_url.clone()).await?;
        let (tts_base, tts_addrs) = resolve_url("tts", opts.tts_base_url.clone()).await?;

        let mut client_builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect_timeout);
        for (url, addrs) in [
            (&asr_base, &asr_addrs),
            (&llm_base, &llm_addrs),
            (&tts_base, &tts_addrs),
        ] {
            if let Some(host) = url.host_str()
                && crate::security::parse_url_host_ip(host).is_none()
                && !addrs.is_empty()
            {
                // Preserve exact unstripped `host` (including any trailing dot) so reqwest's
                // override map always hits, and zero the pinned port so multi-port same-host
                // pipelines keep each stage's own scheme/explicit port.
                let zero_port_addrs: Vec<std::net::SocketAddr> = addrs
                    .iter()
                    .map(|a| std::net::SocketAddr::new(a.ip(), 0))
                    .collect();
                client_builder = client_builder.resolve_to_addrs(host, &zero_port_addrs);
            }
        }
        let client = client_builder
            .build()
            .map_err(|e| ModularVoiceError::InvalidConfig(format!("http client init failed: {e}")))?;

        let sys_prompt = build_modular_system_prompt(&cfg.system_instruction, &opts.tts_style_mode);
        let voice = resolve_local_voice(if !opts.tts_voice.trim().is_empty() {
            &opts.tts_voice
        } else {
            &cfg.voice
        });

        let mut initial_events = VecDeque::new();
        initial_events.push_back(VoiceEvent::SessionReady);

        let silence_ms = opts.silence_duration_ms.clamp(200, 1500) as usize;
        let silence_trigger_bytes = 16_000 * 2 * silence_ms / 1000;

        let shared = Arc::new(ModularShared {
            client,
            request_timeout: opts.request_timeout,
            asr_url: normalize_openai_endpoint(&asr_base, "audio/transcriptions"),
            asr_model: if opts.asr_model.trim().is_empty() {
                DEFAULT_LOCAL_ASR_MODEL.into()
            } else {
                opts.asr_model.trim().to_string()
            },
            llm_url: normalize_openai_endpoint(&llm_base, "chat/completions"),
            llm_model: if opts.llm_model.trim().is_empty() {
                DEFAULT_LOCAL_BRAIN_MODEL.into()
            } else {
                opts.llm_model.trim().to_string()
            },
            tts_url: normalize_openai_endpoint(&tts_base, "audio/speech"),
            tts_model: if opts.tts_model.trim().is_empty() {
                DEFAULT_LOCAL_TTS_MODEL.into()
            } else {
                opts.tts_model.trim().to_string()
            },
            tts_voice: voice,
            tts_style_mode: opts.tts_style_mode,
            api_key: opts.api_key,
            tools_json: to_chat_completions_tools(&cfg),
            history: Mutex::new(vec![json!({ "role": "system", "content": sys_prompt })]),
            events: Mutex::new(initial_events),
            events_notify: Notify::new(),
            pending_tools: std::sync::Mutex::new(PendingToolBatch::default()),
            prefetcher: std::sync::RwLock::new(None),
            active_task: Mutex::new(None),
            turn_gen: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });

        Ok(Self {
            shared,
            capture: Mutex::new(AudioCaptureBuffer::default()),
            silence_trigger_bytes,
            manual_vad: cfg.manual_vad,
        })
    }

    /// Attach a strictly read-only pause-partial candidate prefetcher (`pack_index` + `music` cache).
    pub fn attach_prefetcher(
        &self,
        prefetcher: Arc<crate::voice::prefetch::PausePartialPrefetcher>,
    ) {
        if let Ok(mut slot) = self.shared.prefetcher.write() {
            *slot = Some(prefetcher);
        }
    }

    /// Feed an interim partial transcript into the read-only pause-partial prefetcher.
    pub fn on_pause_partial(&self, partial: &str) {
        if let Some(pre) = self.shared.prefetcher.read().ok().and_then(|g| g.clone()) {
            pre.on_partial(partial, Instant::now());
        }
    }

    /// Poll the read-only pause-partial prefetcher once `PAUSE_PARTIAL_STABLE_MS` has elapsed.
    pub fn poll_pause_partial(&self) -> bool {
        self.shared
            .prefetcher
            .read()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|pre| pre.poll_stable(Instant::now()))
    }

    async fn trigger_asr(&self, pcm: Vec<u8>) {
        self.shared.abort_active_task().await;
        let turn_generation = self.shared.turn_gen.load(Ordering::Acquire);
        let shared = Arc::clone(&self.shared);
        self.shared
            .spawn_pipeline(shared.run_asr_and_brain(turn_generation, pcm))
            .await;
    }
}

#[async_trait]
impl VoiceSession for ModularVoiceSession {
    fn backend_name(&self) -> &'static str {
        "local-modular-http"
    }

    fn absorbs_tool_call_subturn_complete(&self) -> bool {
        true
    }

    async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("modular voice session is closed".into());
        }
        let maybe_utt = {
            let mut cap = self.capture.lock().await;
            cap.push(pcm_bytes, self.silence_trigger_bytes, !self.manual_vad)
        };
        if let Some(utt) = maybe_utt {
            self.trigger_asr(utt).await;
        }
        Ok(())
    }

    async fn commit_audio(&self) -> Result<(), String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("modular voice session is closed".into());
        }
        let maybe_utt = {
            let mut cap = self.capture.lock().await;
            cap.take_utterance()
        };
        if let Some(utt) = maybe_utt {
            self.trigger_asr(utt).await;
        }
        Ok(())
    }

    async fn commit_audio_guarded(
        &self,
        authorize_and_enqueue: Arc<VoiceFrameAuthorizer<'static>>,
    ) -> Result<bool, String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("modular voice session is closed".into());
        }
        let mut cap = self.capture.lock().await;
        if cap.utterance.len() < MIN_SPEECH_TRIGGER_BYTES {
            return Ok(false);
        }
        let mut allowed = false;
        let ok = {
            let mut enqueue = || {
                allowed = true;
                Ok(())
            };
            authorize_and_enqueue(&mut enqueue)?
        };
        if !ok || !allowed {
            return Ok(false);
        }
        let Some(utt) = cap.take_utterance() else {
            return Ok(false);
        };
        drop(cap);
        self.trigger_asr(utt).await;
        Ok(true)
    }

    async fn send_text(&self, text: &str) -> Result<(), String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("modular voice session is closed".into());
        }
        self.shared.abort_active_task().await;
        {
            let mut hist = self.shared.history.lock().await;
            hist.push(json!({ "role": "user", "content": text }));
            trim_history(&mut hist);
        }
        let turn_generation = self.shared.turn_gen.load(Ordering::Acquire);
        let shared = Arc::clone(&self.shared);
        self.shared
            .spawn_pipeline(shared.run_brain_round(turn_generation, 0))
            .await;
        Ok(())
    }

    async fn send_silent_context(&self, text: &str) -> Result<(), String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let mut hist = self.shared.history.lock().await;
        hist.push(json!({ "role": "system", "content": trimmed }));
        trim_history(&mut hist);
        Ok(())
    }

    async fn send_tool_response(
        &self,
        call_id: &str,
        name: &str,
        response: Value,
    ) -> Result<(), String> {
        self.send_tool_response_batch(vec![(call_id.to_string(), name.to_string(), response)])
            .await
    }

    async fn send_tool_response_batch(
        &self,
        responses: Vec<(String, String, Value)>,
    ) -> Result<(), String> {
        if responses.is_empty() {
            return Ok(());
        }
        let ready: Option<(u64, Vec<(String, String, Value)>, Vec<String>, usize)> = {
            let cur_gen = self.shared.turn_gen.load(Ordering::Acquire);
            let mut batch = self.shared.pending_tools.lock().unwrap();
            if batch.generation != cur_gen || batch.expected_ids.is_empty() {
                None
            } else {
                for (call_id, name, val) in responses {
                    let before = batch.expected_ids.len();
                    batch.expected_ids.retain(|id| id != &call_id);
                    if batch.expected_ids.len() < before {
                        batch.received.push((call_id, name, val));
                    }
                }
                if batch.expected_ids.is_empty() && !batch.received.is_empty() {
                    let batch_gen = batch.generation;
                    let rec = std::mem::take(&mut batch.received);
                    let cancelled = std::mem::take(&mut batch.cancelled_ids);
                    let round = batch.round;
                    batch.generation = 0;
                    Some((batch_gen, rec, cancelled, round))
                } else {
                    None
                }
            }
        };

        if let Some((batch_gen, rec, cancelled, round)) = ready {
            self.shared
                .finish_tool_batch(batch_gen, rec, cancelled, round)
                .await;
        }
        Ok(())
    }

    async fn settle_tool_call_batch(&self, call_ids: &[String]) -> Result<(), String> {
        if call_ids.is_empty() {
            return Ok(());
        }
        enum SettleAction {
            Continue {
                generation: u64,
                rec: Vec<(String, String, Value)>,
                cancelled: Vec<String>,
                round: usize,
            },
            DropDanglingToolTurn(Vec<String>),
            Wait,
        }
        let action = {
            let cur_gen = self.shared.turn_gen.load(Ordering::Acquire);
            let mut batch = self.shared.pending_tools.lock().unwrap();
            if batch.generation != cur_gen || batch.expected_ids.is_empty() {
                SettleAction::Wait
            } else {
                for id in call_ids {
                    let before = batch.expected_ids.len();
                    batch.expected_ids.retain(|exp| exp != id);
                    if batch.expected_ids.len() < before
                        && !batch.cancelled_ids.iter().any(|c| c == id)
                    {
                        batch.cancelled_ids.push(id.clone());
                    }
                }
                if batch.expected_ids.is_empty() && !batch.received.is_empty() {
                    let generation = batch.generation;
                    let rec = std::mem::take(&mut batch.received);
                    let cancelled = std::mem::take(&mut batch.cancelled_ids);
                    let round = batch.round;
                    batch.generation = 0;
                    SettleAction::Continue {
                        generation,
                        rec,
                        cancelled,
                        round,
                    }
                } else if batch.expected_ids.is_empty() && !batch.cancelled_ids.is_empty() {
                    let cancelled = std::mem::take(&mut batch.cancelled_ids);
                    batch.generation = 0;
                    SettleAction::DropDanglingToolTurn(cancelled)
                } else {
                    SettleAction::Wait
                }
            }
        };
        match action {
            SettleAction::Continue {
                generation,
                rec,
                cancelled,
                round,
            } => {
                self.shared
                    .finish_tool_batch(generation, rec, cancelled, round)
                    .await;
            }
            SettleAction::DropDanglingToolTurn(cancelled) => {
                let mut hist = self.shared.history.lock().await;
                let popped = hist.last().is_some_and(|m| {
                    m.get("role").and_then(Value::as_str) == Some("assistant")
                        && m.get("tool_calls").is_some()
                });
                if popped {
                    hist.pop();
                } else {
                    for call_id in cancelled {
                        hist.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": "{\"ok\":false,\"cancelled\":true}",
                        }));
                    }
                    trim_history(&mut hist);
                }
            }
            SettleAction::Wait => {}
        }
        Ok(())
    }

    fn has_pending_batch_siblings(&self, call_ids: &[&str]) -> bool {
        let batch = self.shared.pending_tools.lock().unwrap();
        let intersects = call_ids
            .iter()
            .any(|id| batch.expected_ids.iter().any(|p| p == id));
        intersects
            && batch
                .expected_ids
                .iter()
                .any(|p| !call_ids.contains(&p.as_str()))
    }

    fn requires_explicit_local_barge_in_interrupt(&self) -> bool {
        true
    }

    fn drops_aborted_output_internally(&self) -> bool {
        true
    }

    fn post_eos_response_timeout(&self) -> Duration {
        self.shared.request_timeout.clamp(Duration::from_secs(15), Duration::from_secs(30))
    }

    fn transcribes_after_speech_end(&self) -> bool {
        true
    }

    async fn interrupt(&self) -> Result<(), String> {
        if let Some(pre) = self.shared.prefetcher.read().ok().and_then(|g| g.clone()) {
            pre.reset();
        }
        self.shared.abort_active_task().await;
        self.capture.lock().await.clear();
        self.shared.events.lock().await.clear();
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.shared.events_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(ev) = self.shared.events.lock().await.pop_front() {
                return Ok(Some(ev));
            }
            if self.shared.closed.load(Ordering::Acquire) {
                return Ok(None);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("local-modular next_event timed out".to_string());
            }
            if tokio::time::timeout(rem, notified).await.is_err() {
                return Err("local-modular next_event timed out".to_string());
            }
        }
    }

    async fn close(&self) -> Result<(), String> {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.abort_active_task().await;
        self.shared.events_notify.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice_facade::ToolDefinition;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, String, Vec<u8>) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let first_line = head.lines().next().unwrap_or("");
        let path = first_line.split_whitespace().nth(1).unwrap_or("").to_string();
        let body = buf[header_end..header_end + content_len].to_vec();
        (path, head, body)
    }

    #[test]
    fn clause_splitter_extracts_tone_without_leaking_tags() {
        let mut splitter = StreamingClauseSplitter::new();
        assert!(splitter.push_delta("[tone:wa").is_empty());
        let out = splitter.push_delta("rm] Good morning! ");
        assert_eq!(
            out,
            vec![("Good morning!".to_string(), Some("warm".to_string()))]
        );
        let out2 = splitter.push_delta("How are you?");
        assert_eq!(
            out2,
            vec![("How are you?".to_string(), Some("warm".to_string()))]
        );
    }

    #[tokio::test]
    async fn loopback_modular_pipeline_asr_tool_brain_tone_and_tts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut chat_round = 0usize;
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (path, head, body) = read_http_request(&mut sock).await;
                assert!(head.contains("authorization: Bearer mod-key") || head.contains("Authorization: Bearer mod-key"));
                match path.as_str() {
                    "/v1/audio/transcriptions" => {
                        assert!(body.windows(4).any(|w| w == b"RIFF"));
                        let resp_body = json!({"text": "What time is it?", "language": "en"}).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "/v1/chat/completions" => {
                        chat_round += 1;
                        let sse = if chat_round == 1 {
                            concat!(
                                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"type\":\"function\",\"function\":{\"name\":\"clock_now\",\"arguments\":\"{}\"}}]}}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                            .to_string()
                        } else {
                            concat!(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"[tone:warm] It is ten \"}}]}\n\n",
                                "data: {\"choices\":[{\"delta\":{\"content\":\"o'clock.\"}}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                            .to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "/v1/audio/speech" => {
                        let req_json: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(req_json["voice"], "serena");
                        assert_eq!(req_json["tone"], "warm");
                        assert_eq!(req_json["input"], "It is ten o'clock.");
                        assert_eq!(req_json["response_format"], "pcm");
                        let pcm = [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x60];
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nX-Sample-Rate: 24000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            pcm.len()
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                        sock.write_all(&pcm).await.unwrap();
                    }
                    other => panic!("unexpected modular path: {other}"),
                }
            }
        });

        let base = format!("http://{addr}");
        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_BRAIN_MODEL.into(),
            system_instruction: "Be concise.".into(),
            voice: "serena".into(),
            tools: vec![ToolDefinition::new("clock_now").with_description("Return time")],
            manual_vad: false,
        };
        let opts = ModularVoiceConnectOptions {
            asr_base_url: base.clone(),
            llm_base_url: base.clone(),
            tts_base_url: base,
            api_key: Some("mod-key".into()),
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            ..Default::default()
        };

        let sess = ModularVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // Send 250 ms of voiced PCM16 (4000 samples = 8000 bytes) + commit
        let mut speech_pcm = Vec::with_capacity(8000);
        for i in 0..4000i16 {
            let s: i16 = if i % 2 == 0 { 4000 } else { -4000 };
            speech_pcm.extend_from_slice(&s.to_le_bytes());
        }
        sess.send_pcm16_16k(&speech_pcm).await.unwrap();
        sess.commit_audio().await.unwrap();

        let mut got_input = false;
        let mut got_tool = false;
        for _ in 0..8 {
            match sess.next_event(Duration::from_secs(3)).await.unwrap() {
                Some(VoiceEvent::InputTranscriptComplete(Some(t))) => {
                    assert_eq!(t, "What time is it?");
                    got_input = true;
                }
                Some(VoiceEvent::ToolCall { call_id, name, .. }) => {
                    assert_eq!(call_id, "tc_1");
                    assert_eq!(name, "clock_now");
                    got_tool = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(got_input && got_tool);

        sess.send_tool_response("tc_1", "clock_now", json!({"time": "10:00"}))
            .await
            .unwrap();

        let mut caption = String::new();
        let mut pcm_out = Vec::new();
        let mut got_done = false;
        for _ in 0..8 {
            match sess.next_event(Duration::from_secs(3)).await.unwrap() {
                Some(VoiceEvent::OutputTranscript(s)) => caption.push_str(&s),
                Some(VoiceEvent::AudioPcm24k(b)) => pcm_out.extend_from_slice(&b),
                Some(VoiceEvent::TurnComplete) => {
                    got_done = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(got_done);
        assert_eq!(caption.trim(), "It is ten o'clock.");
        assert!(!caption.contains("tone:"));
        assert_eq!(pcm_out, vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);

        server.await.unwrap();
    }

    #[test]
    fn clause_splitter_handles_split_think_tags_and_strips_think_from_history() {
        // Split closing `</think>` across deltas must NOT eat the reply!
        let mut splitter = StreamingClauseSplitter::new();
        assert!(splitter.push_delta("<think>internal reasoning</thi").is_empty());
        let out = splitter.push_delta("nk>Hello world! ");
        assert_eq!(out, vec![("Hello world!".to_string(), None)]);

        // Split opening `<think>` across deltas must NOT leak `<thi`!
        let mut splitter2 = StreamingClauseSplitter::new();
        assert!(splitter2.push_delta("Hi <thi").is_empty());
        assert!(splitter2.push_delta("nk>secret חשיבה</t").is_empty());
        let out2 = splitter2.push_delta("hink>there.");
        assert_eq!(out2, vec![("Hi there.".to_string(), None)]);
        assert!(splitter2.flush_remaining().is_none());

        // Unclosed `<think>` at end of stream must NOT leak think tail!
        let mut splitter3 = StreamingClauseSplitter::new();
        assert!(splitter3.push_delta("<think>unclosed tail").is_empty());
        assert!(splitter3.flush_remaining().is_none());

        // History helper strips inline think blocks completely.
        assert_eq!(
            strip_think_blocks("<think>hidden thoughts</think>Visible answer."),
            "Visible answer."
        );
        assert_eq!(strip_think_blocks("Prefix <think>unclosed"), "Prefix ");
    }

    #[test]
    fn trim_history_never_leaves_orphaned_leading_tool_messages() {
        let mut hist = vec![json!({"role": "system", "content": "sys"})];
        // Put assistant tool_calls + two tool messages right at the trim boundary.
        hist.push(json!({"role": "assistant", "content": Value::Null, "tool_calls": [{"id": "c1"}, {"id": "c2"}]}));
        hist.push(json!({"role": "tool", "tool_call_id": "c1", "content": "{}"}));
        hist.push(json!({"role": "tool", "tool_call_id": "c2", "content": "{}"}));
        for i in 0..MAX_HISTORY_MESSAGES {
            hist.push(json!({"role": "user", "content": format!("msg {i}")}));
        }
        trim_history(&mut hist);
        assert_eq!(hist[0]["role"], "system");
        assert_ne!(
            hist[1]["role"], "tool",
            "trim_history must skip orphaned leading role==tool messages: {:?}",
            hist[1]
        );
    }

    #[tokio::test]
    async fn modular_sse_utf8_split_empty_asr_manual_vad_and_settle_cancel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_llm_histories: Arc<std::sync::Mutex<Vec<Vec<Value>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_srv = Arc::clone(&captured_llm_histories);

        let server = tokio::spawn(async move {
            let mut chat_round = 0usize;
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (path, _head, body) = read_http_request(&mut sock).await;
                match path.as_str() {
                    "/v1/audio/transcriptions" => {
                        let resp_body = json!({"text": ""}).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                    }
                    "/v1/chat/completions" => {
                        chat_round += 1;
                        let req_json: Value = serde_json::from_slice(&body).unwrap();
                        if let Some(msgs) = req_json["messages"].as_array() {
                            cap_srv.lock().unwrap().push(msgs.clone());
                        }
                        if chat_round == 1 {
                            // Split a multi-byte Hebrew character (`ש` = 0xD7 0xA9) across two TCP writes!
                            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"שלום עולם.\"}}]}\n\ndata: [DONE]\n\n";
                            let sse_bytes = sse.as_bytes();
                            let split_at = sse.find("שלום").unwrap() + 1; // right inside first 2-byte char
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                sse_bytes.len()
                            );
                            sock.write_all(head.as_bytes()).await.unwrap();
                            sock.write_all(&sse_bytes[..split_at]).await.unwrap();
                            sock.flush().await.unwrap();
                            tokio::time::sleep(Duration::from_millis(15)).await;
                            sock.write_all(&sse_bytes[split_at..]).await.unwrap();
                        } else if chat_round == 2 {
                            // Emit 2 parallel tool calls (t1 answered, t2 cancelled).
                            let sse = concat!(
                                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[",
                                "{\"index\":0,\"id\":\"t1\",\"type\":\"function\",\"function\":{\"name\":\"clock_now\",\"arguments\":\"{}\"}},",
                                "{\"index\":1,\"id\":\"t2\",\"type\":\"function\",\"function\":{\"name\":\"weather\",\"arguments\":\"{}\"}}",
                                "]}}]}\n\n",
                                "data: [DONE]\n\n"
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                sse.len(),
                                sse
                            );
                            sock.write_all(resp.as_bytes()).await.unwrap();
                        } else {
                            // Truncated chunked body -> forces reqwest resp.chunk() Err!
                            let bad_resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n10\r\ndata: {}";
                            sock.write_all(bad_resp.as_bytes()).await.unwrap();
                        }
                    }
                    "/v1/audio/speech" => {
                        let pcm = [0x01u8, 0x02, 0x03, 0x04];
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            pcm.len()
                        );
                        sock.write_all(resp.as_bytes()).await.unwrap();
                        sock.write_all(&pcm).await.unwrap();
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
        });

        let base = format!("http://{addr}");
        let cfg = VoiceSessionConfig {
            model: DEFAULT_LOCAL_BRAIN_MODEL.into(),
            system_instruction: "Be concise.".into(),
            voice: "serena".into(),
            tools: vec![
                ToolDefinition::new("clock_now"),
                ToolDefinition::new("weather"),
            ],
            manual_vad: true,
        };
        let opts = ModularVoiceConnectOptions {
            asr_base_url: base.clone(),
            llm_base_url: base.clone(),
            tts_base_url: base,
            allow_lan_http: true,
            allow_loopback: true,
            allow_tailscale: true,
            silence_duration_ms: 200,
            ..Default::default()
        };
        let sess = ModularVoiceSession::connect(cfg, opts).await.unwrap();
        assert!(sess.drops_aborted_output_internally());
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::SessionReady)
        ));

        // 1. manual_vad=true must NOT auto-commit on trailing silence.
        let speech_pcm: Vec<u8> = (0..4000i16)
            .flat_map(|i| (if i % 2 == 0 { 4000i16 } else { -4000i16 }).to_le_bytes())
            .collect();
        let silence_pcm = vec![0u8; 16_000]; // 500 ms silence > 200 ms threshold
        sess.send_pcm16_16k(&speech_pcm).await.unwrap();
        sess.send_pcm16_16k(&silence_pcm).await.unwrap();
        assert!(
            sess.next_event(Duration::from_millis(80)).await.is_err(),
            "manual_vad=true must not auto-commit on trailing silence"
        );

        // Explicit commit emits InputSpeechEnded immediately before ASR HTTP, then empty ASR emits TurnComplete.
        sess.commit_audio().await.unwrap();
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::InputSpeechEnded)
        ));
        assert!(matches!(
            sess.next_event(Duration::from_secs(2)).await.unwrap(),
            Some(VoiceEvent::TurnComplete)
        ));

        // 2. Hebrew SSE split mid-UTF-8-char must decode intact without U+FFFD!
        sess.send_text("hello").await.unwrap();
        let mut caption = String::new();
        loop {
            match sess.next_event(Duration::from_secs(2)).await.unwrap() {
                Some(VoiceEvent::OutputTranscript(s)) => caption.push_str(&s),
                Some(VoiceEvent::TurnComplete) => break,
                Some(_) => {}
                None => panic!("unexpected EOF"),
            }
        }
        assert_eq!(caption.trim(), "שלום עולם.");
        assert!(!caption.contains('\u{FFFD}'));

        // 3. Partial cancel via settle_tool_call_batch pushes role=="tool" for BOTH t1 and t2!
        sess.send_text("run tools").await.unwrap();
        let mut saw_calls = 0;
        while saw_calls < 2 {
            if matches!(
                sess.next_event(Duration::from_secs(2)).await.unwrap(),
                Some(VoiceEvent::ToolCall { .. })
            ) {
                saw_calls += 1;
            }
        }
        sess.send_tool_response("t1", "clock_now", json!({"time": "10:00"}))
            .await
            .unwrap();
        sess.settle_tool_call_batch(&["t2".to_string()])
            .await
            .unwrap();
        // Round 3 sends truncated chunked SSE -> MUST emit VoiceEvent::Error, NOT TurnComplete!
        let err_ev = sess.next_event(Duration::from_secs(2)).await.unwrap();
        assert!(
            matches!(err_ev, Some(VoiceEvent::Error(_))),
            "broken SSE stream must emit VoiceEvent::Error, got {err_ev:?}"
        );

        sess.close().await.unwrap();
        server.await.unwrap();

        let histories = captured_llm_histories.lock().unwrap();
        let round3_msgs = histories.last().expect("round 3 history");
        let tool_msgs: Vec<&Value> = round3_msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 2, "must include both answered and cancelled tool outputs: {tool_msgs:?}");
        assert!(tool_msgs.iter().any(|m| m["tool_call_id"] == "t1"));
        assert!(tool_msgs.iter().any(|m| {
            m["tool_call_id"] == "t2" && m["content"].as_str().is_some_and(|s| s.contains("cancelled"))
        }));
    }

    #[tokio::test]
    async fn modular_pause_partial_prefetch_warms_read_only_and_discards_on_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let rt = crate::tools::QuackRuntime::new(crate::tools::QuackRuntimeConfig::new(
            dir.path().join("rt"),
        ))
        .unwrap();
        let opts = ModularVoiceConnectOptions {
            asr_base_url: "http://127.0.0.1:9".into(),
            llm_base_url: "http://127.0.0.1:9".into(),
            tts_base_url: "http://127.0.0.1:9".into(),
            allow_loopback: true,
            ..Default::default()
        };
        let cfg = VoiceSessionConfig {
            model: "local".into(),
            system_instruction: "Test".into(),
            voice: "alloy".into(),
            tools: vec![],
            manual_vad: true,
        };
        let sess = ModularVoiceSession::connect(cfg, opts).await.unwrap();
        sess.attach_prefetcher(Arc::clone(&rt.ctx.voice_prefetch));
        sess.on_pause_partial("duck");
        assert!(!sess.poll_pause_partial(), "must wait >= 200 ms before warming");
        tokio::time::sleep(Duration::from_millis(215)).await;
        assert!(sess.poll_pause_partial());
        assert!(rt.ctx.sounds.active().is_none(), "must never initiate playback");
        // Calling sounds.search consumes the warm entry as a hit.
        let search = rt
            .invoke(
                crate::policy::CallerPrincipal::FamilyVoice,
                "sounds.search",
                json!({ "query": "duck" }),
            )
            .await;
        assert!(search.ok, "{:?}", search.output);
        assert_eq!(rt.ctx.voice_prefetch.stats().hits, 1);
        // Local interrupt clears any newly warmed speculative state.
        sess.on_pause_partial("cow");
        tokio::time::sleep(Duration::from_millis(215)).await;
        assert!(sess.poll_pause_partial());
        sess.interrupt().await.unwrap();
        assert!(
            rt.ctx
                .voice_prefetch
                .take_pack_hit("cow", 20, Instant::now())
                .is_none()
        );
        sess.close().await.unwrap();
    }
}
