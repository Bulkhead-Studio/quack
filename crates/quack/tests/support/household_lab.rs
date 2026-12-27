// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Household lab: recorded speech -> kitchen -> microphone -> appliance -> speaker, screen, timers.
//!
//! A scene starts asleep. The wake phrase and the request arrive in one breath, and the appliance
//! opens its own provider connection. The lab writes down only what a person in the room could hear
//! or see. `tools/quack-lab-eval.py` writes the plan and judges the record.
//!
//! INVARIANT: never call `inject_qa_voice` here. It skips the cold connection that people wait for.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc as wire;

use super::loopback_ws::{accept, base64_decode, base64_encode, ws_read_text, ws_send_text};
use super::*;

const TICK_MS: u64 = FRAME_MS as u64;
/// A gap this short inside a sentence is still the same sentence.
const VOICE_HANGOVER_TICKS: u32 = 10;
const AUDIBLE_DBFS: f32 = -50.0;

#[derive(Deserialize)]
struct Plan {
    /// `stand_in`, or a signed-in provider preference such as `xai_grok`.
    provider: String,
    parallel: usize,
    #[serde(default)]
    board: Option<String>,
    #[serde(default)]
    board_preset: Option<String>,
    #[serde(default)]
    redacted: bool,
    #[serde(default)]
    synthetic_lab: bool,
    scenes: Vec<Scene>,
}

#[derive(Clone, Deserialize)]
struct Scene {
    id: String,
    /// A continuous room recording at its final level.
    room: Option<PathBuf>,
    #[serde(default)]
    music_dbfs: Option<f32>,
    #[serde(default)]
    connect_ms: u64,
    /// Wake preset id (`hey_quack`, `shalom_quack`, `privet_kvak`, or `all`). Defaults to `hey_quack`.
    #[serde(default)]
    wake_preset: Option<String>,
    /// Fixed run length for scenes with no spoken steps (e.g. kitchen noise false-wake controls).
    #[serde(default)]
    duration_ms: Option<u64>,
    steps: Vec<Step>,
}

#[derive(Clone, Deserialize)]
struct Step {
    id: String,
    /// Speech as it reaches the microphone.
    wav: PathBuf,
    /// Where the request begins and ends inside `wav`, after any wake phrase.
    from_ms: u64,
    until_ms: u64,
    after: Cue,
    ms: u64,
    patience_ms: u64,
    /// The person taps the screen first, instead of saying the wake phrase.
    #[serde(default)]
    tap: bool,
    /// Re-addressing Quack after a Stage-Led game intentionally closed the hot mic.
    #[serde(default)]
    after_stage_close: bool,
    #[serde(default)]
    reply: Reply,
}

/// What the person waits for before speaking.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cue {
    /// The scene has begun.
    Start,
    /// The appliance has finished talking.
    Voice,
    /// The requested recording has finished.
    Sound,
    /// A Canvas game is active on screen and the hot mic has closed (works for silent or spoken launch).
    Canvas,
    /// The appliance is in the middle of a sentence.
    WhileTalking,
    /// Nothing in particular.
    Pause,
}

/// How the stand-in provider answers one request.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Reply {
    heard: String,
    /// Optional filler spoken in the same response *before* emitting round-0 tool calls.
    pre_tool_say: Option<Speech>,
    /// Each round waits for the results of the one before.
    calls: Vec<Vec<Call>>,
    say: Option<Speech>,
    /// What it says when the appliance asks for the introduction in so many words.
    announce: Option<Speech>,
    think_ms: u64,
    /// Silence in the middle of the spoken reply.
    stall_ms: u64,
    /// If true, never sends `response.done` after tool outputs (reproduces silent-release timeout).
    hang_after_tools: bool,
    /// If true, ignores the turn without speaking or calling tools.
    ignore: bool,
    /// Milliseconds to wait between 100 ms output audio chunks (default 40; 85 simulates live streaming).
    chunk_delay_ms: Option<u64>,
    /// The request ends this long after it starts. Earlier silence is a pause for thought.
    span_ms: u64,
}

#[derive(Clone, Deserialize)]
struct Call {
    name: String,
    arguments: Value,
}

#[derive(Clone, Deserialize)]
struct Speech {
    /// 24 kHz mono.
    wav: PathBuf,
    text: String,
}

/// The stand-in's ears and script, shared with the scene.
struct Exchange {
    origin: Instant,
    /// Replies to requests that have begun, oldest first.
    due: Mutex<VecDeque<Reply>>,
    heard_pcm: Mutex<Vec<i16>>,
    log: Mutex<Vec<Value>>,
    /// Incremented deterministically by the simulated room loop whenever uplink transitions from
    /// muted (`Off`/`Wake`) back to `Stream` after a prior stream turn (e.g. Sound Pack playback).
    vad_reset_epoch: std::sync::atomic::AtomicU64,
    connect_ms: u64,
    dir: PathBuf,
}

impl Exchange {
    fn note(&self, kind: &str, detail: Value) {
        let ms = self.origin.elapsed().as_millis() as u64;
        self.log.lock().unwrap().push(json!({"ms": ms, "kind": kind, "value": detail}));
    }
}

/// Serves the OpenAI-style realtime protocol on loopback. Free, silent and repeatable.
struct StandIn {
    url: String,
    exchange: Arc<Exchange>,
    _runtime: tokio::runtime::Runtime,
}

impl StandIn {
    fn start(dir: &Path, connect_ms: u64) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let exchange = Arc::new(Exchange {
            origin: Instant::now(),
            due: Mutex::default(),
            heard_pcm: Mutex::default(),
            log: Mutex::default(),
            vad_reset_epoch: std::sync::atomic::AtomicU64::new(0),
            connect_ms,
            dir: dir.to_path_buf(),
        });
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::clone(&exchange);
        runtime.spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(converse(sock, Arc::clone(&shared)));
            }
        });
        Self { url, exchange, _runtime: runtime }
    }
}

/// One provider session, from the handshake to the close.
async fn converse(mut sock: tokio::net::TcpStream, room: Arc<Exchange>) {
    room.note("connecting", json!(null));
    if accept(&mut sock).await.is_none() || ws_read_text(&mut sock).await.is_none() {
        return;
    }
    tokio::time::sleep(Duration::from_millis(room.connect_ms)).await;
    ws_send_text(&mut sock, r#"{"type":"session.updated","session":{}}"#).await;
    room.note("connected", json!(null));

    let (mut reader, mut writer) = sock.into_split();
    let (to_client, mut outbox) = wire::unbounded_channel::<Value>();
    let (from_client, mut inbox) = wire::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            ws_send_text(&mut writer, &message.to_string()).await;
        }
    });
    tokio::spawn(async move {
        while let Some(text) = ws_read_text(&mut reader).await {
            if let Ok(message) = serde_json::from_str(&text)
                && from_client.send(message).is_err()
            {
                break;
            }
        }
    });

    let mut vad = audio::NeuralVad::new(audio::VadConfig::for_wake_gate());
    let (mut voiced_ms, mut quiet_ms, mut clock_ms) = (0u64, 0u64, 0u64);
    let mut onset: Option<u64> = None;
    let mut seen_reset_epoch = room.vad_reset_epoch.load(std::sync::atomic::Ordering::Acquire);
    let mut speaking: Option<tokio::task::JoinHandle<()>> = None;
    let (results, _) = tokio::sync::broadcast::channel::<()>(32);
    let mut introduction: Option<Speech> = None;
    while let Some(message) = inbox.recv().await {
        let mut ended = false;
        match message["type"].as_str().unwrap_or("") {
            "input_audio_buffer.append" => {
                let epoch = room.vad_reset_epoch.load(std::sync::atomic::Ordering::Acquire);
                if epoch != seen_reset_epoch && onset.is_none() {
                    // Deterministic simulated mute->stream boundary reset so stale Step-1 earshot
                    // RNN decay cannot bleed across muted Sound Pack playback into Step-2
                    // follow-ups, without cold-starting mid-stream during continuous kitchen noise.
                    seen_reset_epoch = epoch;
                    vad.reset();
                    voiced_ms = 0;
                    quiet_ms = 0;
                }
                let pcm: Vec<i16> = base64_decode(message["audio"].as_str().unwrap_or(""))
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]))
                    .collect();
                room.heard_pcm.lock().unwrap().extend_from_slice(&pcm);
                for frame in pcm.chunks(FRAME_SAMPLES) {
                    vad.feed(frame);
                    clock_ms += TICK_MS;
                    if vad.last_chunk_voiced() {
                        voiced_ms += TICK_MS;
                        quiet_ms = 0;
                    } else {
                        quiet_ms += TICK_MS;
                        if onset.is_none() && quiet_ms > 200 {
                            voiced_ms = 0;
                        }
                    }
                    if onset.is_none() && voiced_ms >= 100 {
                        onset = Some(clock_ms);
                        room.note("hears_speech", json!(null));
                        let _ = to_client.send(json!({"type": "input_audio_buffer.speech_started"}));
                        if let Some(reply) = speaking.take_if(|r| !r.is_finished()) {
                            reply.abort();
                            room.note("reply_cut", json!(null));
                            let _ = to_client.send(json!({"type": "response.done", "response": {"status": "cancelled"}}));
                        }
                    }
                    let span = room.due.lock().unwrap().front().map_or(0, |r| r.span_ms);
                    // Wait until 7/8 of the fixture span so mid-clip pauses (e.g. cow-he's 840 ms
                    // internal pause + ListeningAudioGate pre-roll flush) never endpoint prematurely
                    // and self-cut on the clip's own final syllable.
                    if quiet_ms >= 450 && onset.is_some_and(|at| clock_ms - at >= span * 7 / 8) {
                        ended = true;
                    }
                }
            }
            "input_audio_buffer.commit" => {
                room.note("committed", json!(clock_ms));
                ended = onset.is_some();
            }
            "conversation.item.create" if message["item"]["type"] == "function_call_output" => {
                room.note("tool_result", message["item"]["output"].clone());
            }
            "response.create" if message["response"]["instructions"].is_string() => {
                room.note("asked_to_say", message["response"]["instructions"].clone());
                if let Some(speech) = introduction.clone() {
                    let (room, to_client) = (Arc::clone(&room), to_client.clone());
                    speaking = Some(tokio::spawn(async move { speak(&speech, 0, 40, &room, &to_client).await }));
                }
            }
            "response.create" => {
                let _ = results.send(());
            }
            "response.cancel" => {
                room.note("cancelled", json!(null));
                if let Some(reply) = speaking.take_if(|r| !r.is_finished()) {
                    reply.abort();
                    let _ = to_client.send(json!({"type": "response.done", "response": {"status": "cancelled"}}));
                }
            }
            _ => {}
        }
        if ended {
            (onset, voiced_ms, quiet_ms) = (None, 0, 0);
            let _ = to_client.send(json!({"type": "input_audio_buffer.speech_stopped"}));
            let reply = room.due.lock().unwrap().pop_front();
            room.note("request_ended", json!(reply.is_some()));
            if let Some(reply) = reply {
                introduction.clone_from(&reply.announce);
                speaking = Some(tokio::spawn(answer(
                    reply,
                    Arc::clone(&room),
                    to_client.clone(),
                    results.subscribe(),
                )));
            }
        }
    }
    room.note("closed", json!(null));
}

async fn answer(
    reply: Reply,
    room: Arc<Exchange>,
    to_client: wire::UnboundedSender<Value>,
    mut continued: tokio::sync::broadcast::Receiver<()>,
) {
    let send = |message: Value| {
        let _ = to_client.send(message);
    };
    if reply.ignore {
        return;
    }
    let heard = json!({"type": "conversation.item.input_audio_transcription.completed", "transcript": reply.heard});
    send(heard);
    tokio::time::sleep(Duration::from_millis(reply.think_ms)).await;
    for (round, calls) in reply.calls.iter().enumerate() {
        send(json!({"type": "response.created"}));
        if round == 0
            && let Some(pre) = &reply.pre_tool_say
        {
            speak_inline(pre, 0, reply.chunk_delay_ms.unwrap_or(40), &room, &to_client).await;
        }
        let mut output = Vec::new();
        for (n, call) in calls.iter().enumerate() {
            let id = format!("call_{}_{round}_{n}", room.origin.elapsed().as_millis());
            send(json!({"type": "response.function_call_arguments.done", "call_id": id,
                "name": call.name, "arguments": call.arguments.to_string()}));
            room.note("calls", json!(call.name));
            output.push(json!({"type": "function_call", "call_id": id, "name": call.name}));
        }
        send(json!({"type": "response.done", "response": {"status": "completed", "output": output}}));
        // A silent result ends the turn: the client never asks for words.
        if continued.recv().await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(reply.think_ms / 2)).await;
    }
    if reply.hang_after_tools {
        send(json!({"type": "response.created"}));
        std::future::pending::<()>().await;
    }
    if let Some(speech) = &reply.say {
        speak(speech, reply.stall_ms, reply.chunk_delay_ms.unwrap_or(40), &room, &to_client).await;
    } else {
        send(json!({"type": "response.created"}));
        send(json!({"type": "response.done", "response": {"status": "completed", "output": []}}));
    }
}

async fn speak_inline(speech: &Speech, stall_ms: u64, pace_ms: u64, room: &Exchange, to_client: &wire::UnboundedSender<Value>) {
    let send = |message: Value| {
        let _ = to_client.send(message);
    };
    send(json!({"type": "response.output_audio_transcript.delta", "delta": speech.text}));
    let pcm = read_wav(&room.dir.join(&speech.wav), 24_000);
    room.note("speaks", json!(speech.text));
    let chunks: Vec<_> = pcm.chunks(2_400).collect();
    for (n, chunk) in chunks.iter().enumerate() {
        if n == chunks.len() / 2 {
            tokio::time::sleep(Duration::from_millis(stall_ms)).await;
        }
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        send(json!({"type": "response.output_audio.delta", "delta": base64_encode(&bytes)}));
        tokio::time::sleep(Duration::from_millis(pace_ms)).await;
    }
}

async fn speak(speech: &Speech, stall_ms: u64, pace_ms: u64, room: &Exchange, to_client: &wire::UnboundedSender<Value>) {
    let _ = to_client.send(json!({"type": "response.created"}));
    speak_inline(speech, stall_ms, pace_ms, room, to_client).await;
    let _ = to_client.send(json!({"type": "response.done", "response": {"status": "completed", "output": []}}));
}

fn read_wav(path: &Path, rate: u32) -> Vec<i16> {
    let mut wav = hound::WavReader::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let spec = wav.spec();
    assert_eq!((spec.channels, spec.sample_rate, spec.bits_per_sample), (1, rate, 16), "{}", path.display());
    wav.samples::<i16>().map(Result::unwrap).collect()
}

/// Writes down each change a person could notice, once.
#[derive(Default)]
struct Witness {
    last: BTreeMap<&'static str, Value>,
    events: Vec<Value>,
    voice_gap: u32,
}

impl Witness {
    fn see(&mut self, ms: u64, kind: &'static str, value: Value) {
        if self.last.get(kind) != Some(&value) {
            self.events.push(json!({"ms": ms, "kind": kind, "value": value}));
            self.last.insert(kind, value);
        }
    }

    fn look(&mut self, app: &ClosedLoopAppliance, ms: u64) {
        let talking = app.player.voice_output_rms_dbfs() > AUDIBLE_DBFS;
        self.voice_gap = if talking { 0 } else { self.voice_gap.saturating_add(1) };
        self.see(ms, "voice", json!(self.voice_gap <= VOICE_HANGOVER_TICKS && ms > 0 && (talking || self.is("voice"))));
        self.see(ms, "voice_now", json!(talking));
        let ctx = &app.controller.runtime().ctx;
        let active_sound = app.active_sound_source.and_then(|_| ctx.sounds.active());
        self.see(ms, "sound", json!(active_sound.as_ref().map(|s| s.pack_id.as_str())));
        self.see(ms, "sound_take", json!(active_sound.as_ref().map(|s| s.take_index)));
        self.see(ms, "music", json!(app.background_music_playing()));
        self.see(ms, "timers", json!(ctx.timers.list().iter().map(|t| t.duration_secs).collect::<Vec<_>>()));
        let canvas = ctx.canvas.snapshot();
        self.see(ms, "canvas_active", json!(canvas.active));
        self.see(ms, "canvas_pack", json!(canvas.pack_id));
        self.see(ms, "canvas_tier", json!(canvas.tier));
        self.see(ms, "canvas_round_index", json!(canvas.round_index));
        self.see(ms, "canvas_score", json!(canvas.score));
        let screen = app.snap();
        for kind in ["state", "page", "voice_heard", "voice_answer", "voice_error", "sounds_title"] {
            self.see(ms, kind, screen[kind].clone());
        }
        self.see(ms, "microphone", json!(format!("{:?}", app.mic.mode())));
        self.see(ms, "wakes", json!(app.wake_detections));
    }

    fn is(&self, kind: &str) -> bool {
        self.last.get(kind).is_some_and(|v| v.as_bool() == Some(true) || v.is_string())
    }
}

fn build_lab_wake_manager(preset: Option<&str>) -> wakeword::WakeManager {
    let presets: &[(&str, &str, Option<&str>)] = match preset.unwrap_or("hey_quack") {
        "hey_quack" => &[("hey_quack", "Hey Quack", None)],
        "shalom_quack" => &[("shalom_quack", "Shalom Quack", Some("he"))],
        "privet_kvak" => &[("privet_kvak", "Privet Kvak", Some("ru"))],
        "all" => &[
            ("hey_quack", "Hey Quack", None),
            ("shalom_quack", "Shalom Quack", Some("he")),
            ("privet_kvak", "Privet Kvak", Some("ru")),
        ],
        other => panic!("unknown lab wake_preset '{other}'"),
    };
    let pack = require_whisper_wake_pack();
    let slots: Vec<wakeword::WakeSlotSpec> = presets
        .iter()
        .map(|&(id, phrase, lang_hint)| {
            let probe_path = pack.presets_dir.join(format!("{id}.qwake"));
            assert!(
                probe_path.is_file(),
                "WhisperWake preset '{}' missing at {}",
                id,
                probe_path.display()
            );
            wakeword::WakeSlotSpec {
                meta: wakeword::WakeModelMeta {
                    id: id.to_string(),
                    phrase: phrase.to_string(),
                    engine: wakeword::WakeEngineKind::WhisperWake,
                    path: pack.encoder_path.clone(),
                    cluster_paths: vec![probe_path],
                    language_hint: lang_hint.map(str::to_owned),
                    user_recorded: false,
                    voice_clusters: 0,
                    read_only: true,
                },
                detector_cfg: wakeword::DetectorConfig::default(),
                sensitivity: wakeword::WakeSensitivityLevel::Normal,
            }
        })
        .collect();
    wakeword::WakeManager::from_slots(&slots, Duration::from_secs(2))
        .expect("build lab WhisperWake WakeManager")
}

fn wake_listener(
    app: &ClosedLoopAppliance,
    preset: Option<&str>,
) -> (mpsc::SyncSender<audio::WakeCaptureFrame>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::sync_channel(16);
    let worker = quack::wake_thread::spawn_manager_wake(
        rx,
        Some(build_lab_wake_manager(preset)),
        None,
        None,
        Duration::from_secs(2),
        Arc::clone(&app.mic),
        app.core_tx.clone(),
        None,
        Arc::new(Mutex::new(None)),
    )
    .expect("spawn wake thread");
    (tx, worker)
}

/// Copies a live provider `ai-auth.json` (`0600`) into the isolated scratch state directory
/// and returns its initial bytes so rotated single-use OAuth refresh tokens can be persisted back.
fn stage_live_auth(auth_state: &Path, scratch_state: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;
    let src = auth_state.join("ai-auth.json");
    if !src.is_file() {
        return None;
    }
    let bytes = std::fs::read(&src).expect("read QUACK_LAB_AUTH_STATE/ai-auth.json");
    let dst = scratch_state.join("ai-auth.json");
    std::fs::write(&dst, &bytes).expect("stage scratch ai-auth.json");
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600)).unwrap();
    Some(bytes)
}

/// Saves a renewed sign-in when the scene ends, even in a panic. The old one no longer works.
struct RotatedAuth<'a> {
    auth_state: &'a Path,
    scratch_state: PathBuf,
    before: Vec<u8>,
}

impl Drop for RotatedAuth<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let Ok(after) = std::fs::read(self.scratch_state.join("ai-auth.json")) else {
            return;
        };
        if after == self.before {
            return;
        }
        let tmp = self.auth_state.join(".ai-auth.json.lab-tmp");
        let saved = std::fs::write(&tmp, &after)
            .and_then(|()| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)))
            .and_then(|()| std::fs::rename(&tmp, self.auth_state.join("ai-auth.json")));
        if let Err(error) = saved {
            eprintln!("the renewed sign-in was not saved, sign in again: {error}");
        }
    }
}

/// The household's own packs, linked one by one so that a scene cannot change them.
fn install_packs(scratch: &Path) {
    let packs = PathBuf::from(std::env::var("QUACK_LAB_PACKS").expect("QUACK_LAB_PACKS"));
    let dir = scratch.join("packs");
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(&packs).unwrap().flatten() {
        if entry.path().join("pack.toml").is_file() {
            std::os::unix::fs::symlink(entry.path(), dir.join(entry.file_name())).unwrap();
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn resolve_lab_board(
    board: Option<&str>,
    board_preset: Option<&str>,
) -> (audio::BoardAcousticProfile, String, Value) {
    let effective_preset = board_preset.map(str::to_string).or_else(|| {
        std::env::var("QUACK_BOARD_PRESET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let profile = match board {
        Some(board_ref) if Path::new(board_ref).is_file() => {
            audio::BoardAcousticProfile::load_from_file(Path::new(board_ref))
        }
        Some(board_ref) => audio::BoardAcousticProfile::load_board(board_ref),
        None => audio::BoardAcousticProfile::from_env_or_default(),
    }
    .expect("load lab board acoustic profile");
    let (resolved_preset, profile_bytes, htf_bytes) = profile
        .resolved_preset_artifacts(effective_preset.as_deref())
        .expect("resolve lab board preset artifacts");
    let profile_sha256 = sha256_hex(profile_bytes);
    let htf_sha256 = htf_bytes.as_deref().map(sha256_hex);
    let board_meta = json!({
        "board": profile.board,
        "board_preset": resolved_preset,
        "profile_sha256": profile_sha256,
        "htf_sha256": htf_sha256,
    });
    (profile, resolved_preset, board_meta)
}

fn run_scene(
    provider: &str,
    board_profile: &audio::BoardAcousticProfile,
    board_preset: &str,
    write_raw_forensics: bool,
    dir: &Path,
    out: &Path,
    auth_state: Option<&Path>,
    scene: &Scene,
) -> Value {
    let stand_in = (provider == "stand_in").then(|| StandIn::start(dir, scene.connect_ms));
    let mut staged_auth: Option<RotatedAuth> = None;
    let mut app = ClosedLoopAppliance::new_with_runtime(true, |rt| {
        rt.allow_media_fixtures = true;
        let scratch = rt.data_dir.parent().expect("scratch directory").to_path_buf();
        install_packs(&scratch);
        let state_dir = scratch.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        if let Some(server) = &stand_in {
            quack_agent::update_ai_config(&state_dir, None, |config| {
                config.local_realtime.enabled = true;
                config.local_realtime.use_shared_server = false;
                config.local_realtime.allow_loopback = true;
                config.local_realtime.base_url = server.url.clone();
                Ok(())
            })
            .unwrap();
        } else if let Some(auth_dir) = auth_state
            && let Some(bytes) = stage_live_auth(auth_dir, &state_dir)
        {
            staged_auth = Some(RotatedAuth { auth_state: auth_dir, scratch_state: state_dir, before: bytes });
        }
    });
    // INVARIANT: declared after `app`, so that it drops while the scratch directory still exists.
    let _renewed = staged_auth.take();
    app.room = VirtualAcousticRoom::from_board_profile(board_profile, Some(board_preset))
        .expect("build lab VirtualAcousticRoom from board profile");
    let forensics_rec = write_raw_forensics.then(|| {
        let rec = Arc::new(Mutex::new(ContinuousSessionRecorder::new()));
        app.attach_session_recorder(Arc::clone(&rec));
        rec
    });
    let preference = if stand_in.is_some() { "local_realtime" } else { provider };
    app.controller
        .runtime()
        .ctx
        .settings
        .patch(quack_agent::state::SettingsPatch {
            voice_provider: Some(preference.into()),
            ..Default::default()
        })
        .unwrap();
    if let Some(level) = scene.music_dbfs {
        let runtime = app.controller.runtime().clone();
        let played = app.controller.block_on(runtime.invoke(
            quack_agent::CallerPrincipal::FamilyVoice,
            "music.play",
            json!({"query": "smooth jazz"}),
        ));
        assert!(played.ok, "{}", played.output);
        app.start_local_background_music(level);
    }
    let (wake_tx, wake_worker) = wake_listener(&app, scene.wake_preset.as_deref());

    let room = scene.room.as_ref().map(|path| read_wav(&dir.join(path), CAPTURE_RATE));
    let mut witness = Witness::default();
    let mut seen_stream = false;
    let mut muted_after_stream = false;
    let mut said: Vec<Value> = Vec::new();
    let mut waiting: VecDeque<(Step, Vec<i16>)> = scene
        .steps
        .iter()
        .map(|step| (step.clone(), read_wav(&dir.join(&step.wav), CAPTURE_RATE)))
        .collect();
    let mut talking: Option<(Vec<i16>, usize)> = None;
    // Since the last request ended: has the awaited thing begun, and when did it end?
    let (mut asked_at, mut begun, mut over_at) = (0u64, false, None::<u64>);
    let mut worst_lag = Duration::ZERO;
    let mut late_ticks = 0u32;
    let started = Instant::now();
    let offset_ms = stand_in.as_ref().map(|s| started.duration_since(s.exchange.origin).as_millis() as u64);
    let mut tick = 0u64;
    let mut end_at = waiting.is_empty().then(|| scene.duration_ms.unwrap_or(8_000));
    loop {
        let ms = tick * TICK_MS;
        // The provider answers in real time, so the room must keep real time too.
        let due = started + Duration::from_millis(ms);
        match due.checked_duration_since(Instant::now()) {
            Some(early) => std::thread::sleep(early),
            None => {
                let lag = Instant::now() - due;
                worst_lag = worst_lag.max(lag);
                late_ticks += u32::from(lag > Duration::from_millis(TICK_MS));
            }
        }
        if talking.is_none()
            && let Some((step, _)) = waiting.front()
        {
            let watched = match step.after {
                Cue::Start | Cue::Pause => Some(asked_at),
                Cue::Voice => (begun && !witness.is("voice")).then(|| *over_at.get_or_insert(ms)),
                Cue::Sound => (begun && !witness.is("sound")).then(|| *over_at.get_or_insert(ms)),
                Cue::Canvas => (witness.is("canvas_active")
                    && !witness.is("voice")
                    && witness.last.get("microphone").and_then(Value::as_str) != Some("Stream"))
                    .then(|| *over_at.get_or_insert(ms)),
                Cue::WhileTalking => begun.then(|| *over_at.get_or_insert(ms)),
            };
            let ready = watched.is_some_and(|at| ms >= at + step.ms);
            if ready || (step.after != Cue::Start && ms >= asked_at + step.patience_ms) {
                let (step, speech) = waiting.pop_front().unwrap();
                said.push(json!({"id": step.id, "from_ms": ms + step.from_ms, "until_ms": ms + step.until_ms,
                    "waited_in_vain": !ready}));
                asked_at = ms + step.until_ms;
                (begun, over_at) = (false, None);
                if step.tap {
                    app.core_tx.send(CoreEvent::Ui(UiEvent::Talk)).unwrap();
                }
                if let Some(server) = &stand_in {
                    let mut reply = step.reply;
                    reply.span_ms = step.until_ms - step.from_ms;
                    let mut due = server.exchange.due.lock().unwrap();
                    if step.after_stage_close {
                        due.clear();
                    }
                    due.push_back(reply);
                }
                talking = Some((speech, 0));
                if waiting.is_empty() {
                    end_at = Some(asked_at + step.patience_ms);
                }
            }
        }
        let mut near = vec![0i16; FRAME_SAMPLES];
        if let Some(noise) = &room {
            for (n, sample) in near.iter_mut().enumerate() {
                *sample = noise[(tick as usize * FRAME_SAMPLES + n) % noise.len()];
            }
        }
        if let Some((speech, at)) = talking.as_mut() {
            for (sample, word) in near.iter_mut().zip(&speech[*at..]) {
                *sample = sample.saturating_add(*word);
            }
            *at += FRAME_SAMPLES;
            if *at >= speech.len() {
                talking = None;
            }
        }
        app.tick_20ms_with_wake(&near, None, Some(&wake_tx));
        if tick % 10 == 0 {
            app.core.tick_timers();
            let canvas_svc = &app.controller.runtime().ctx.canvas;
            canvas_svc.advance_pending_reveal_at(Instant::now());
            let snap = canvas_svc.snapshot();
            if snap.active && snap.payload.is_some() && snap.render_state == "loading" {
                canvas_svc.set_render_state(snap.session_id, snap.round_id, "native");
            }
        }
        witness.look(&app, ms);
        let mic_streaming = witness.last.get("microphone").and_then(Value::as_str) == Some("Stream");
        if mic_streaming {
            if muted_after_stream {
                if let Some(server) = &stand_in {
                    server
                        .exchange
                        .vad_reset_epoch
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                }
                muted_after_stream = false;
            }
            seen_stream = true;
        } else if seen_stream {
            muted_after_stream = true;
        }
        if ms > asked_at {
            begun |= match waiting.front().map(|(step, _)| step.after) {
                Some(Cue::Sound) => witness.is("sound"),
                _ => witness.is("voice"),
            };
        }
        tick += 1;
        if end_at.is_some_and(|end| ms >= end) {
            break;
        }
    }
    app.stop_voice(None);
    drop(wake_tx);
    wake_worker.join().expect("join wake thread");
    assert_eq!(app.hw_nonzero_samples, 0, "the lab must stay silent");

    write_wav_pcm16_mono(&out.join(format!("{}.speaker.wav", scene.id)), &downsample_48k_to_24k_mono(&app.tap_48k), 24_000).unwrap();
    let recorder_events = if let Some(rec) = &forensics_rec {
        let rec_guard = rec.lock().unwrap();
        write_wav_pcm16_mono(&out.join(format!(".raw-{}.room_mix.wav", scene.id)), &rec_guard.left_16k, CAPTURE_RATE).unwrap();
        write_wav_pcm16_mono(&out.join(format!(".raw-{}.aec_resid.wav", scene.id)), &rec_guard.aec_resid_16k, CAPTURE_RATE).unwrap();
        rec_guard.events.clone()
    } else {
        Vec::new()
    };
    let mut wire_log = Vec::new();
    if let Some(server) = &stand_in {
        let heard = server.exchange.heard_pcm.lock().unwrap();
        write_wav_pcm16_mono(&out.join(format!("{}.uplink.wav", scene.id)), &heard, CAPTURE_RATE).unwrap();
        for mut entry in std::mem::take(&mut *server.exchange.log.lock().unwrap()) {
            let ms = entry["ms"].as_u64().unwrap().saturating_sub(offset_ms.unwrap());
            entry["ms"] = json!(ms);
            wire_log.push(entry);
        }
    }
    let history = std::fs::read_to_string(app._scratch.path().join("state/conversations.json")).unwrap_or_default();
    json!({
        "scene": scene.id,
        "said": said,
        "events": witness.events,
        "recorder_events": recorder_events,
        "provider": wire_log,
        "traces": app.controller.runtime().ctx.traces.snapshot(50).recent_turns,
        "history": serde_json::from_str::<Value>(&history).unwrap_or(json!([])),
        "hw_nonzero_samples": app.hw_nonzero_samples,
        "state_overlap_ms": app.state_overlap_ms,
        "mic_open_during_sound_ms": app.mic_open_during_sound_ms,
        "aec_active": app.aec.is_some(),
        "worst_lag_ms": worst_lag.as_millis() as u64,
        "late_ticks": late_ticks,
        "ticks": tick,
    })
}

/// The appliance's own log, for finding the cause of a bad scene.
struct Journal(Mutex<std::fs::File>);

impl log::Log for Journal {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.target().starts_with("quack")
    }

    fn log(&self, record: &log::Record) {
        use std::io::Write;
        if self.enabled(record.metadata()) {
            let thread = std::thread::current();
            let _ = writeln!(self.0.lock().unwrap(), "{:?} {} {} {}", thread.id(), record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

#[test]
#[ignore = "driven by tools/quack-lab-eval.py"]
fn household_lab() {
    let dir = PathBuf::from(std::env::var("QUACK_LAB_PLAN").expect("QUACK_LAB_PLAN"));
    let out = PathBuf::from(std::env::var("QUACK_LAB_OUT").expect("QUACK_LAB_OUT"));
    let auth_state = std::env::var_os("QUACK_LAB_AUTH_STATE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let plan: Plan = serde_json::from_str(&std::fs::read_to_string(dir.join("plan.json")).unwrap()).unwrap();
    assert!(
        plan.provider == "stand_in" || plan.parallel <= 1,
        "live provider lab runs must use parallel=1 to protect single-use OAuth refresh tokens"
    );
    std::fs::create_dir_all(&out).unwrap();
    let journal = Journal(Mutex::new(std::fs::File::create(out.join("journal.log")).unwrap()));
    log::set_boxed_logger(Box::new(journal)).unwrap();
    let max_level = match std::env::var("QUACK_LAB_LOG").unwrap_or_default().to_ascii_lowercase().as_str() {
        "trace" => log::LevelFilter::Trace,
        "debug" => log::LevelFilter::Debug,
        "warn" => log::LevelFilter::Warn,
        "error" => log::LevelFilter::Error,
        _ => log::LevelFilter::Info,
    };
    log::set_max_level(max_level);
    let write_raw_forensics = plan.synthetic_lab && !plan.redacted;
    let (board_profile, resolved_preset, board_meta) =
        resolve_lab_board(plan.board.as_deref(), plan.board_preset.as_deref());
    let stop = AtomicBool::new(false);
    let records = run_bounded_jobs(plan.scenes.clone(), plan.parallel.max(1), &stop, &|scene: Scene| {
        run_scene(
            &plan.provider,
            &board_profile,
            &resolved_preset,
            write_raw_forensics,
            &dir,
            &out,
            auth_state.as_deref(),
            &scene,
        )
    });
    let payload = json!({
        "schema_version": 2,
        "synthetic_lab": plan.synthetic_lab,
        "redacted": plan.redacted,
        "provider": plan.provider,
        "board": board_profile.board,
        "board_preset": resolved_preset,
        "board_meta": board_meta,
        "records": records,
    });
    std::fs::write(out.join("record.json"), serde_json::to_vec(&payload).unwrap()).unwrap();
}
