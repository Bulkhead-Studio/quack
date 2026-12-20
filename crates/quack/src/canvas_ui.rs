// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! UI-thread projection for Play Library (`QuackPlayLibrary`), Interactive Canvas Stage
//! (`QuackCanvasStage`), on-demand WPE WebKit Canvas lifecycle, and non-blocking game audio:
//! earcons plus real installed Sound Pack clues serialized by [`cue_audio`].

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use audio::{Clip, Player, SourceId};
use quack_agent::board::RowKind;
use quack_agent::canvas::CanvasSessionSnapshot;
use quack_agent::canvas_templates::{FastPackPayload, TemplateKind};
use quack_agent::pack_index::PackIndex;
use quack_agent::policy::CallerPrincipal;
use quack_agent::state::SoundPackEntry;
use serde_json::{Value, json};

#[path = "canvas_ui/cue_audio.rs"]
mod cue_audio;
use cue_audio::{CLUE_MAX_DURATION, CueEvent, CueQueue, CueSink, StageKey};
use slint::Image;
use webview_proto as proto;

use crate::quack_bridge::QuackApplianceController;
use crate::ui::webview::canvas::{
    CanvasAssetRoots, CanvasBackendMode, CanvasBridgeCommand, CanvasBridgeEvent, CanvasViewport,
    CanvasWebConfig, CanvasWebController, DEFAULT_IDLE_TEARDOWN, resolve_quack_asset,
};
use crate::ui::sounds_bench::DecodedRgba;
use crate::ui::{BoardView, CanvasLibraryCardView, CanvasOptionItemView, CanvasStageView, Screen};

pub const CANVAS_STAGE_IDLE_RETURN: Duration = Duration::from_secs(90);

const LIBRARY_SYNC_INTERVAL: Duration = Duration::from_millis(500);
const CANVAS_RECONNECT_MAX_ATTEMPTS: u8 = 5;
const CANVAS_RECONNECT_BASE_BACKOFF: Duration = Duration::from_millis(500);

/// Bounds WPE helper respawn attempts for a failing HTML payload with exponential backoff
/// (`500 ms -> 1 s -> 2 s -> 4 s -> 8 s`) and a hard retry cap so a crashing helper cannot
/// spin a 60 Hz respawn loop.
#[derive(Debug, Default)]
struct CanvasReconnectGuard {
    fingerprint: Option<(u64, usize, u64)>,
    attempts: u8,
    next_retry_at: Option<Instant>,
}

impl CanvasReconnectGuard {
    fn reset(&mut self) {
        self.fingerprint = None;
        self.attempts = 0;
        self.next_retry_at = None;
    }

    fn record_disconnect(&mut self, fp: (u64, usize, u64), now: Instant) -> (u8, Option<Duration>) {
        if self.fingerprint != Some(fp) {
            self.fingerprint = Some(fp);
            self.attempts = 0;
        }
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts > CANVAS_RECONNECT_MAX_ATTEMPTS {
            self.next_retry_at = None;
            return (self.attempts, None);
        }
        let shift = u32::from(self.attempts.saturating_sub(1)).min(4);
        let delay = CANVAS_RECONNECT_BASE_BACKOFF.saturating_mul(1u32 << shift);
        self.next_retry_at = Some(now + delay);
        (self.attempts, Some(delay))
    }

    fn allow_open(&mut self, fp: (u64, usize, u64), now: Instant) -> bool {
        if self.fingerprint != Some(fp) {
            self.reset();
            return true;
        }
        if self.attempts > CANVAS_RECONNECT_MAX_ATTEMPTS {
            return false;
        }
        self.next_retry_at.is_none_or(|deadline| now >= deadline)
    }
}

/// Single shared monotonic counter across all accepted Canvas `State` and `Prompt` bridge
/// events so rapid same-round updates never coalesce in `EventBus::record_screen_moment`.
static CANVAS_BRIDGE_EVENT_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

pub struct CanvasUiState {
    web: CanvasWebController,
    last_session_id: u64,
    stage_idle_since: Option<Instant>,
    stage_activity_seq: u64,
    last_active: bool,
    parked: bool,
    last_palette: Option<&'static str>,
    last_portrait: Option<bool>,
    last_library_sync: Option<Instant>,
    last_page_was_play: bool,
    last_cards: Vec<CanvasLibraryCardView>,
    last_html_fingerprint: Option<(u64, usize, u64)>,
    reconnect_guard: CanvasReconnectGuard,
    last_stage_fingerprint: Option<StageFingerprint>,
    story_illustration_rx: Option<tokio::sync::oneshot::Receiver<Option<DecodedRgba>>>,
    story_illustration: Image,
    cue_audio: CanvasCueAudio,
    game_art: GameArt,
    /// Stage last handed to Slint; game taps are stamped with it, never with a newer service pair.
    rendered: Arc<Mutex<Option<RenderedStage>>>,
    pending_wpe_touches: Arc<Mutex<VecDeque<(i32, f32, f32)>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderedStage {
    session_id: u64,
    round_id: u64,
    game: bool,
}

impl RenderedStage {
    fn of(snap: &CanvasSessionSnapshot) -> Self {
        Self {
            session_id: snap.session_id,
            round_id: snap.round_id,
            game: matches!(
                snap.template_kind,
                Some(
                    TemplateKind::ChoiceQuiz
                        | TemplateKind::MemoryGrid
                        | TemplateKind::SpotlightStory
                )
            ),
        }
    }

    fn stage(self) -> StageKey {
        StageKey {
            session: self.session_id,
            revision: self.round_id,
        }
    }
}

/// Adds the identity of the visible stage to a touch `canvas.interact` request. Boards keep
/// their live `board_session` revision; games send the rendered `session_id` + `round_id` even
/// when stale, so the service can refuse a tap aimed at a stage that has already moved on.
fn stamp_interaction(
    request: &mut Value,
    rendered: Option<RenderedStage>,
    board_revision: impl FnOnce() -> Option<(u64, u64)>,
) {
    if let Some(stage) = rendered.filter(|s| s.game) {
        request["session_id"] = json!(stage.session_id);
        request["round_id"] = json!(stage.round_id);
    } else if let Some((sid, rid)) = board_revision() {
        request["board_session"] = json!(sid);
        request["round_id"] = json!(rid);
    }
}

type ClueDecoder = Arc<dyn Fn(&str) -> Result<Arc<Clip>, String> + Send + Sync>;
type DecodeResult = (String, Result<Arc<Clip>, String>);

/// Resolves `sound:<canonical_id>` through the pack index to the installed pack directory, then
/// decodes the first real take from its manifest. Every failure is a reason code, never audio.
fn installed_pack(
    index: &PackIndex,
    packs_root: &Path,
    id: &str,
) -> Result<(PathBuf, SoundPackEntry), String> {
    if !quack_agent::canvas_templates::is_safe_slug(id, 64) {
        return Err("invalid_pack".into());
    }
    let record = index
        .get(id)
        .map_err(|_| "index_error".to_string())?
        .ok_or_else(|| "not_indexed".to_string())?;
    let local = record
        .local_path
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| "not_installed".to_string())?;
    let dir = cue_audio::contained_pack_dir(&packs_root, Path::new(&local))?;
    let entry = SoundPackEntry::from_pack_dir(&dir).map_err(|_| "manifest_error".to_string())?;
    if entry.id != id {
        return Err("id_mismatch".into());
    }
    Ok((dir, entry))
}

/// Only the built-in activities own these scripts. A user-authored pack
/// or a cameo can have different text and must never speak over it.
fn game_narration(s: &CanvasSessionSnapshot) -> Option<&'static str> {
    use quack_agent::canvas::{
        BUILTIN_DUCK_STORY_ID, BUILTIN_GUESS_SOUND_ID, BUILTIN_SOUND_MEMORY_ID,
    };
    if s.cameo.is_some() {
        return None;
    }
    let action = s.latest_ui_state["action"].as_str()?;
    let opening = matches!(action, "opened" | "restart");
    let name = match (s.pack_id.as_deref()?, s.payload.as_ref()?) {
        (BUILTIN_GUESS_SOUND_ID, FastPackPayload::ChoiceQuiz(_))
        | (BUILTIN_SOUND_MEMORY_ID, FastPackPayload::MemoryGrid(_))
            if s.completed =>
        {
            "victory"
        }
        (BUILTIN_GUESS_SOUND_ID, FastPackPayload::ChoiceQuiz(q)) if opening => {
            if q.rounds
                .first()?
                .audio_cue
                .as_deref()?
                .starts_with("sound:")
            {
                "quiz"
            } else {
                "ear"
            }
        }
        (BUILTIN_SOUND_MEMORY_ID, FastPackPayload::MemoryGrid(_)) if opening => "memory",
        (BUILTIN_DUCK_STORY_ID, FastPackPayload::SpotlightStory(story)) if !s.completed => {
            let scene = story.scenes.get(s.round_index as usize)?;
            let key = match scene.id.as_str() {
                "start" => "story",
                "pond" => "pond",
                "meadow" => "meadow",
                "ending" => "ending",
                _ => return None,
            };
            if quack_agent::voice::prompts::game(&s.lang, key)?.0 != scene.body {
                return None;
            }
            key
        }
        _ => return None,
    };
    Some(name)
}

fn installed_clue_decoder(index: Arc<PackIndex>, packs_root: PathBuf) -> ClueDecoder {
    Arc::new(move |id: &str| {
        if let Some((lang, name)) = id.strip_prefix('@').and_then(|v| v.split_once('/')) {
            let (_, bytes) = quack_agent::voice::prompts::game(lang, name)
                .ok_or_else(|| "no_narration".to_string())?;
            return Clip::from_opus_or_ogg(bytes).map_err(|_| "narration_decode".to_string());
        }
        if let Some(pattern) = quack_agent::canvas_templates::musical_clue(id) {
            return Ok(synthesize_sfx_clip(pattern));
        }
        let (dir, entry) = installed_pack(&index, &packs_root, id)?;
        let mut takes =
            cue_audio::installed_take_paths(entry.takes.iter().map(|t| t.path.as_str()));
        takes.retain(|path| path.canonicalize().is_ok_and(|path| path.starts_with(&dir)));
        cue_audio::decode_first_take(&takes, |path| {
            super::recording::load(path)
                .map(|clip| clip.with_max_duration(CLUE_MAX_DURATION))
                .map_err(|_| "decode_failed".to_owned())
        })
    })
}

/// Preload only the current set of faces. The deal stays in the game service,
/// and only a revealed position gets an image in the screen model.
#[derive(Default)]
struct GameArt {
    ids: Vec<String>,
    images: Vec<(String, Image)>,
    pending: Option<tokio::sync::oneshot::Receiver<Vec<(String, DecodedRgba)>>>,
}

impl GameArt {
    fn poll(&mut self) -> bool {
        let Some(rx) = self.pending.as_mut() else {
            return false;
        };
        match rx.try_recv() {
            Ok(images) => {
                self.images = images
                    .into_iter()
                    .map(|(id, data)| (id, data.into_image()))
                    .collect();
                self.pending = None;
                true
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                false
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
        }
    }

    fn project(
        &mut self,
        snap: &CanvasSessionSnapshot,
        deck: &[(usize, String, String)],
        controller: &QuackApplianceController,
    ) -> Vec<Image> {
        let (mut ids, slots): (Vec<String>, Vec<_>) = match &snap.payload {
            Some(FastPackPayload::ChoiceQuiz(quiz)) => {
                let Some(round) = quiz.rounds.get(snap.round_index as usize) else {
                    return Vec::new();
                };
                let slots: Vec<_> = round.choices.iter().map(|c| c.id.as_str()).collect();
                let ids = round
                    .choices
                    .iter()
                    .filter(|c| {
                        c.image_uri.as_ref().is_some_and(|uri| {
                            uri == &format!("quack-asset://sounds/{}/thumb", c.id)
                        })
                    })
                    .map(|c| c.id.clone())
                    .collect();
                (ids, slots)
            }
            Some(FastPackPayload::MemoryGrid(grid)) => {
                let ids = grid
                    .pairs
                    .iter()
                    .filter(|p| {
                        p.audio_cue
                            .as_deref()
                            .and_then(|s| s.strip_prefix("sound:"))
                            == Some(p.id.as_str())
                    })
                    .map(|p| p.id.clone())
                    .collect();
                (ids, deck.iter().map(|(_, id, _)| id.as_str()).collect())
            }
            _ => return Vec::new(),
        };
        ids.sort_unstable();
        ids.dedup();
        ids.truncate(8);
        if self.ids != ids {
            self.images.clear();
            self.ids.clone_from(&ids);
            let index = Arc::clone(&controller.runtime().ctx.pack_index);
            let root = controller.packs_dir().to_path_buf();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending = Some(rx);
            controller.tokio_handle().spawn_blocking(move || {
                let mut images = Vec::new();
                for id in ids {
                    if tx.is_closed() {
                        return;
                    }
                    let Ok((dir, pack)) = installed_pack(&index, &root, &id) else {
                        continue;
                    };
                    let sources = [
                        PathBuf::from(&pack.visual_path),
                        dir.join("thumb.webp"),
                        dir.join("thumb.png"),
                        dir.join("thumb.jpg"),
                    ];
                    if let Some(image) = sources
                        .iter()
                        .filter_map(|p| p.canonicalize().ok())
                        .filter(|p| p.starts_with(&dir))
                        .find_map(|p| {
                            super::media::decode_focused_image(
                                &p,
                                (432, 432),
                                quack_agent::state::normalize_sound_focal(pack.focal),
                            )
                        })
                    {
                        images.push((id, image));
                    }
                }
                let _ = tx.send(images);
            });
        }
        slots
            .into_iter()
            .map(|id| {
                self.images
                    .iter()
                    .find(|(key, _)| key == id)
                    .map(|(_, image)| image.clone())
                    .unwrap_or_default()
            })
            .collect()
    }
}

/// Binds [`CueQueue`] to the mixer (`AudioRail::Earcon`), blocking-pool decodes and logs.
struct CanvasCueAudio {
    queue: CueQueue<Arc<Clip>, SourceId>,
    decoder: ClueDecoder,
    decoder_bound: bool,
    results_tx: mpsc::Sender<DecodeResult>,
    results_rx: mpsc::Receiver<DecodeResult>,
    library_revision: Option<u64>,
    unavailable: Option<StageKey>,
    seen_frame: Option<(u64, u64)>,
    script: Option<(String, &'static str)>,
    #[cfg(feature = "qa")]
    narration_starts: u64,
    #[cfg(feature = "qa")]
    clue_starts: u64,
}

struct MixerSink<'a> {
    player: &'a Player,
    handle: &'a tokio::runtime::Handle,
    decoder: &'a ClueDecoder,
    results_tx: &'a mpsc::Sender<DecodeResult>,
    ui_dirty: &'a crate::quack_bridge::UiDirtyWake,
}

impl CueSink<Arc<Clip>> for MixerSink<'_> {
    type Source = SourceId;

    fn play_earcon(&mut self, earcon: &'static str) -> SourceId {
        self.player.play(&synthesize_sfx_clip(earcon))
    }

    fn play_clip(&mut self, clip: &Arc<Clip>) -> SourceId {
        self.player.play(clip)
    }

    fn is_active(&self, source: SourceId) -> bool {
        self.player.is_active(source)
    }

    fn stop(&mut self, source: SourceId) {
        self.player.stop(source);
    }

    fn request_decode(&mut self, canonical_id: &str) {
        let decoder = Arc::clone(self.decoder);
        let tx = self.results_tx.clone();
        let ui_dirty = self.ui_dirty.clone();
        let id = canonical_id.to_string();
        self.handle.spawn_blocking(move || {
            let result = decoder(&id);
            let _ = tx.send((id, result));
            ui_dirty.mark();
        });
    }
}

impl CanvasCueAudio {
    fn new(decoder: Option<ClueDecoder>) -> Self {
        let (results_tx, results_rx) = mpsc::channel();
        Self {
            queue: CueQueue::new(),
            decoder_bound: decoder.is_some(),
            decoder: decoder.unwrap_or_else(|| Arc::new(|_: &str| Err("no_pack_index".into()))),
            results_tx,
            results_rx,
            library_revision: None,
            unavailable: None,
            seen_frame: None,
            script: None,
            #[cfg(feature = "qa")]
            narration_starts: 0,
            #[cfg(feature = "qa")]
            clue_starts: 0,
        }
    }

    fn busy(&self) -> bool {
        self.queue.busy()
    }

    /// True once the clue of this stage was reported missing (for an honest Listen control).
    fn clue_unavailable(&self, stage: StageKey) -> bool {
        self.unavailable == Some(stage)
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        player: &Player,
        handle: &tokio::runtime::Handle,
        ui_dirty: &crate::quack_bridge::UiDirtyWake,
        stage: Option<StageKey>,
        cues: Vec<String>,
        host_turn: bool,
        rendered: Option<StageKey>,
        library_revision: u64,
        now: Instant,
    ) -> Vec<CueEvent> {
        let mut events = Vec::new();
        if self.library_revision.replace(library_revision) != Some(library_revision) {
            self.queue.invalidate_library();
        }
        while let Ok((id, result)) = self.results_rx.try_recv() {
            self.queue.complete_decode(&id, result);
        }
        let mut sink = MixerSink {
            player,
            handle,
            decoder: &self.decoder,
            results_tx: &self.results_tx,
            ui_dirty,
        };
        self.queue.sync_stage(stage, &mut sink, &mut events);
        if self.unavailable.is_some() && self.unavailable != stage {
            self.unavailable = None;
        }
        let script = self.script.take();
        if let Some((lang, name)) = &script
            && *name != "victory"
        {
            self.queue.narrate(lang, name, now, &mut events);
        }
        for cue in &cues {
            self.queue.enqueue(cue, now, &mut events);
        }
        // The last memory card must be audible before the celebration.
        if let Some((lang, "victory")) = script {
            self.queue.narrate(&lang, "victory", now, &mut events);
        }
        self.queue
            .tick(now, host_turn, rendered, &mut sink, &mut events);
        for event in &events {
            match event {
                CueEvent::Started {
                    cue: cue_audio::Cue::Clue(id),
                    ..
                } if id.starts_with('@') => {
                    #[cfg(feature = "qa")]
                    {
                        self.narration_starts += 1;
                    }
                }
                CueEvent::Unavailable { id, .. } | CueEvent::Expired { id, .. }
                    if id.starts_with('@') => {}
                CueEvent::Unavailable { stage, .. } | CueEvent::Expired { stage, .. } => {
                    self.unavailable = Some(*stage);
                }
                CueEvent::Started {
                    cue: cue_audio::Cue::Clue(_),
                    stage,
                    ..
                } => {
                    #[cfg(feature = "qa")]
                    {
                        self.clue_starts += 1;
                    }
                    if self.unavailable == Some(*stage) {
                        self.unavailable = None;
                    }
                }
                _ => {}
            }
            log_cue_event(event);
        }
        events
    }
}

fn log_cue_event(event: &CueEvent) {
    match event {
        CueEvent::Started {
            cue,
            stage,
            restart,
        } => log::info!(
            event = "canvas_cue_started", kind = cue.kind(),
            revision = stage.revision, restart = *restart;
            "Game audio started"
        ),
        CueEvent::Unavailable { stage, reason, .. } => log::warn!(
            event = "canvas_cue_unavailable", reason = reason.as_str(),
            revision = stage.revision; "No playable game recording"
        ),
        CueEvent::Expired { stage, .. } => log::warn!(
            event = "canvas_cue_expired", revision = stage.revision;
            "Game audio deadline expired"
        ),
        CueEvent::Preempted { requeued, .. } => log::info!(
            event = "canvas_cue_preempted", requeued = *requeued;
            "Game audio interrupted"
        ),
        CueEvent::Overflow { cue } => log::warn!(
            event = "canvas_cue_overflow", kind = cue.kind(); "Game audio queue full"
        ),
        CueEvent::Rejected(_) => log::warn!(
            event = "canvas_cue_rejected"; "Unsupported game cue"
        ),
        CueEvent::Superseded { reason, .. } => log::debug!(
            event = "canvas_cue_superseded", reason = *reason; "Game audio superseded"
        ),
        CueEvent::Coalesced { .. } => log::debug!(
            event = "canvas_cue_coalesced"; "Game audio already queued"
        ),
        CueEvent::Cancelled { pending, stopped } => log::debug!(
            event = "canvas_cue_cancelled", pending = *pending as u64, stopped = *stopped;
            "Game audio cancelled"
        ),
    }
}

#[derive(PartialEq)]
struct StageFingerprint {
    active: bool,
    session_id: u64,
    round_id: u64,
    round_index: u32,
    score: u32,
    completed: bool,
    pinned: bool,
    hint_shown: bool,
    feedback: String,
    tier: String,
    latest_ui_state: String,
    memory_revealed: Vec<usize>,
    memory_matched: Vec<usize>,
    wpe_frame_seq: Option<u64>,
    step_timer: Option<(bool, u64)>,
    clue_unavailable: bool,
}

impl CanvasUiState {
    pub fn new(roots: CanvasAssetRoots) -> Self {
        let config = resolve_canvas_web_config(roots);
        Self {
            web: CanvasWebController::new(config),
            last_session_id: 0,
            stage_idle_since: None,
            stage_activity_seq: crate::ui::screen::user_activity_seq(),
            last_active: false,
            parked: false,
            last_palette: None,
            last_portrait: None,
            last_library_sync: None,
            last_page_was_play: false,
            last_cards: Vec::new(),
            last_html_fingerprint: None,
            reconnect_guard: CanvasReconnectGuard::default(),
            last_stage_fingerprint: None,
            story_illustration_rx: None,
            story_illustration: Image::default(),
            cue_audio: CanvasCueAudio::new(None),
            game_art: GameArt::default(),
            rendered: Arc::new(Mutex::new(None)),
            pending_wpe_touches: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    #[cfg(feature = "qa")]
    pub fn game_audio_stats(&self) -> (u64, u64, bool, usize) {
        (
            self.cue_audio.clue_starts,
            self.cue_audio.narration_starts,
            self.cue_audio.unavailable.is_some(),
            self.game_art.images.len(),
        )
    }

    pub fn wpe_active(&self) -> bool {
        self.web.wpe_active()
    }

    pub fn wire_callbacks(&self, screen: &impl Screen, controller: Arc<QuackApplianceController>) {
        {
            let c = Arc::clone(&controller);
            screen.on_quack_play_open_pack(move |id| {
                let lang = c.runtime().ctx.locale().ui_language;
                c.invoke_touch("canvas.show", json!({ "pack_id": id, "lang": lang }));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_play_toggle_pin(move |id| {
                let c2 = Arc::clone(&c);
                c.tokio_handle().spawn(async move {
                    let cur_pinned = c2
                        .runtime()
                        .ctx
                        .canvas
                        .pack_index()
                        .get(&id)
                        .ok()
                        .flatten()
                        .is_some_and(|r| r.pinned);
                    let res = c2
                        .runtime()
                        .invoke(
                            CallerPrincipal::TouchUi,
                            "canvas.save",
                            json!({ "pack_id": id, "pinned": !cur_pinned }),
                        )
                        .await;
                    if !res.ok {
                        log::debug!("canvas.save toggle_pin failed: {}", res.output);
                    }
                    c2.mark_ui_dirty();
                });
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_canvas_close(move || {
                c.invoke_touch("canvas.close", json!({}));
            });
        }
        {
            let c = Arc::clone(&controller);
            screen.on_quack_canvas_save_pack(move || {
                let snap = c.runtime().ctx.canvas.snapshot();
                c.invoke_touch("canvas.save", json!({ "pinned": !snap.pinned }));
            });
        }
        {
            let c = Arc::clone(&controller);
            let rendered = Arc::clone(&self.rendered);
            screen.on_quack_canvas_interact(move |cmd, arg| {
                let cmd_trimmed = cmd.trim();
                let args_payload = build_interact_args(cmd_trimmed, &arg);
                let mut request = json!({"command":cmd_trimmed,"args":args_payload});
                let visible = *rendered.lock().unwrap();
                stamp_interaction(&mut request, visible, || {
                    c.runtime().ctx.canvas.board_revision()
                });
                c.invoke_touch("canvas.interact", request);
            });
        }
        {
            let touches = Arc::clone(&self.pending_wpe_touches);
            screen.on_quack_canvas_wpe_touch(move |kind, x, y| {
                let mut q = touches.lock().unwrap();
                if q.len() >= 64 {
                    q.pop_front();
                }
                q.push_back((kind, x, y));
            });
        }
    }

    pub fn poll(
        &mut self,
        controller: &QuackApplianceController,
        screen: &impl Screen,
        player: &Player,
        portrait: bool,
        dirty: bool,
        phase: crate::core::Phase,
        now: Instant,
    ) {
        let canvas_svc = &controller.runtime().ctx.canvas;
        let settings = controller.runtime().ctx.settings.get();
        let focus_mode = settings.focus_mode;
        let palette = if screen.screensaver_night() {
            "night"
        } else {
            settings.accent.palette_id()
        };

        if focus_mode.is_sleep() {
            canvas_svc.suppress_for_sleep();
            let _ = canvas_svc.take_pending_bridge_commands();
            self.pending_wpe_touches.lock().unwrap().clear();
            self.clear_stage(screen);
            self.step_cue_audio(controller, player, None, Vec::new(), true, now);
            self.last_portrait = Some(portrait);
            self.last_page_was_play = screen.get_page() == "play";
            return;
        }

        // Forward any incoming WPE WebKit / simulated bridge events to CanvasService.
        let current_session = canvas_svc.presentation_key().0;
        for evt in self.web.poll_events() {
            if current_session != self.last_session_id || current_session == 0 {
                continue;
            }
            match evt {
                CanvasBridgeEvent::State { round_id, payload } => {
                    if let Some(command) = payload["board_action"].as_str() {
                        if let (Some(session), Some(round)) =
                            (payload["session_id"].as_u64(), round_id)
                            && session == current_session
                        {
                            let value = payload["value"].as_str().unwrap_or("");
                            let args = if value.is_empty() {
                                json!({})
                            } else {
                                json!({"value":value})
                            };
                            controller.invoke_touch(
                                "canvas.interact",
                                json!({"command":command,"args":args,
                                "board_session":session,"round_id":round}),
                            );
                        }
                        continue;
                    }
                    match canvas_svc.handle_bridge_event("state", round_id, None, payload) {
                        Err(err) => log::debug!("canvas bridge state ignored: {err}"),
                        Ok(val)
                            if val.get("status").and_then(Value::as_str)
                                == Some("state_recorded") =>
                        {
                            let snap_now = canvas_svc.snapshot();
                            if snap_now.active {
                                let evt_seq = CANVAS_BRIDGE_EVENT_SEQ
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                controller.runtime().ctx.events.record_screen_moment(
                                    "canvas",
                                    format!(
                                        "Canvas {} (round {}/{}, evt={evt_seq})",
                                        snap_now.title,
                                        snap_now.round_index + 1,
                                        snap_now.total_rounds.max(1)
                                    ),
                                );
                            }
                        }
                        Ok(_) => {}
                    }
                }
                CanvasBridgeEvent::Prompt {
                    round_id,
                    text,
                    payload,
                } => {
                    match canvas_svc.handle_bridge_event(
                        "prompt",
                        round_id,
                        text.as_deref(),
                        payload,
                    ) {
                        Err(err) => log::debug!("canvas bridge prompt ignored: {err}"),
                        Ok(val)
                            if val.get("status").and_then(Value::as_str)
                                == Some("prompt_forwarded") =>
                        {
                            let snap_now = canvas_svc.snapshot();
                            if snap_now.active {
                                let evt_seq = CANVAS_BRIDGE_EVENT_SEQ
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                controller.runtime().ctx.events.record_screen_moment(
                                    "canvas",
                                    format!(
                                        "Canvas {} (round {}/{}, evt={evt_seq})",
                                        snap_now.title,
                                        snap_now.round_index + 1,
                                        snap_now.total_rounds.max(1)
                                    ),
                                );
                            }
                        }
                        Ok(_) => {}
                    }
                }
                CanvasBridgeEvent::Sfx { cue } => {
                    if let Err(err) = canvas_svc.handle_bridge_sfx(&cue) {
                        log::debug!("canvas bridge sfx ignored: {err}");
                    }
                }
                CanvasBridgeEvent::Health { ok, error } => {
                    let svc = Arc::clone(canvas_svc);
                    let dirty_flag = controller.ui_dirty_flag();
                    controller.tokio_handle().spawn(async move {
                        if let Err(err) = svc
                            .report_session_health(current_session, ok, error.as_deref(), false)
                            .await
                        {
                            log::warn!("canvas health report failed: {err}");
                        }
                        dirty_flag.store(true, std::sync::atomic::Ordering::Release);
                    });
                }
            }
        }

        if self.web.is_disconnected() {
            let disconnected_fp = self.last_html_fingerprint;
            // Clear Slint's borrowed texture BEFORE forgetting WPE GL textures on helper EOF!
            self.clear_stage(screen);
            if let Some(fp) = disconnected_fp {
                let (attempts, delay) = self.reconnect_guard.record_disconnect(fp, now);
                if let Some(backoff) = delay {
                    log::warn!(
                        event = "canvas_wpe_reconnect_backoff",
                        attempt = attempts,
                        backoff_ms = backoff.as_millis() as u64;
                        "canvas helper disconnected; delaying respawn attempt {attempts} by {} ms",
                        backoff.as_millis()
                    );
                } else if attempts == CANVAS_RECONNECT_MAX_ATTEMPTS + 1 {
                    log::warn!(
                        event = "canvas_wpe_reconnect_exhausted",
                        max_attempts = CANVAS_RECONNECT_MAX_ATTEMPTS;
                        "canvas helper exceeded {CANVAS_RECONNECT_MAX_ATTEMPTS} reconnect attempts for current payload; halting respawns until next session/HTML"
                    );
                }
            }
        }

        if Some(portrait) != self.last_portrait {
            self.last_portrait = Some(portrait);
            if self.web.is_open() {
                let (w, h) = if portrait { (800, 1280) } else { (1280, 800) };
                if let Err(err) = self.web.resize(w, h) {
                    log::warn!("canvas resize ({w}x{h}) failed: {err}");
                }
            }
        }

        // Drain game cues against the snapshot they belong to, then let the cue queue fence,
        // decode off-thread and serialize them on the mixer (0 dB silent in QA AudioTap).
        let mut snap = canvas_svc.take_display_frame();
        let mut cues = std::mem::take(&mut snap.pending_sfx);
        let revision = (snap.session_id, snap.round_id);
        if snap.active && !snap.parked && self.cue_audio.seen_frame != Some(revision) {
            self.cue_audio.seen_frame = Some(revision);
            if let Some(script) = game_narration(&snap) {
                // Do not read a story over a transition jingle, or mask the
                // opening question. Keep the actual quiz clue in queue.
                if !matches!(script, "quiz" | "ear") {
                    cues.retain(|cue| {
                        matches!(cue_audio::parse_cue(cue), Some(cue_audio::Cue::Clue(_)))
                    });
                }
                self.cue_audio.script = Some((snap.lang.clone(), script));
            }
        }
        let stage = RenderedStage::of(&snap).stage();
        let live_stage = (snap.active && !snap.parked).then_some(stage);
        let host_turn = controller.is_voice_audio_playing()
            || matches!(
                phase,
                crate::core::Phase::Thinking
                    | crate::core::Phase::Speaking
                    | crate::core::Phase::Ringing
            );
        let has_incoming_cues = !cues.is_empty() || self.cue_audio.script.is_some();

        if snap.active {
            if self.last_session_id != snap.session_id {
                // Never reuse the previous document's frame, touch queue or bridge events.
                if self.last_active || self.parked {
                    self.clear_stage(screen);
                }
                self.pending_wpe_touches.lock().unwrap().clear();
                self.story_illustration = Image::default();
                self.story_illustration_rx = snap.cameo.as_ref().map(|cameo| {
                    let roots = self.web.roots().clone();
                    let uri = cameo.image_uri.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    controller.tokio_handle().spawn_blocking(move || {
                        let art = resolve_quack_asset(&roots, &uri)
                            .ok()
                            .and_then(|(path, _)| super::media::decode_pack_image(&path, (480, 480)));
                        let _ = tx.send(art);
                    });
                    rx
                });
            }
            if let Some(rx) = self.story_illustration_rx.as_mut() {
                match rx.try_recv() {
                    Ok(art) => {
                        self.story_illustration = art.map(DecodedRgba::into_image).unwrap_or_default();
                        self.story_illustration_rx = None;
                        self.last_stage_fingerprint = None;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        self.story_illustration_rx = None;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }
            if self.game_art.poll() {
                self.last_stage_fingerprint = None;
            }
            let board = snap.template_kind == Some(TemplateKind::Board);
            // The Rust deck and score are authoritative on both devices
            // and the simulator. Never run another game in an HTML frame.
            let game = RenderedStage::of(&snap).game;
            if (game || (board && snap.repair_attempted)) && self.web.is_open() {
                self.clear_stage(screen);
            }
            let mut opened = false;
            if !game && !snap.html.is_empty() && !(board && snap.repair_attempted) {
                let fp = (snap.session_id, snap.html.len(), hash_str(&snap.html));
                if self.last_html_fingerprint != Some(fp) && self.reconnect_guard.allow_open(fp, now)
                {
                    // Sync target viewport dimensions BEFORE first open so portrait launches
                    // immediately at 800x1280 instead of landscape 1280x800.
                    let (vw, vh) = if portrait { (800, 1280) } else { (1280, 800) };
                    if self.web.viewport() != CanvasViewport::new(vw, vh) {
                        let _ = self.web.resize(vw, vh);
                    }
                    if let Err(err) = self.web.open_html(&snap.html, None) {
                        let (attempts, _) = self.reconnect_guard.record_disconnect(fp, now);
                        log::warn!(
                            event = "canvas_open_html_failed",
                            attempt = attempts;
                            "canvas open_html failed: {err}"
                        );
                    } else {
                        self.last_html_fingerprint = Some(fp);
                        opened = true;
                    }
                }
            }

            if self.web.is_open() && (opened || self.last_palette != Some(palette)) {
                if self
                    .web
                    .send_command(CanvasBridgeCommand {
                        command: "palette".into(),
                        args: json!({"name":palette}),
                        round_id: snap.round_id,
                        viewport: self.web.viewport(),
                    })
                    .is_ok()
                {
                    self.last_palette = Some(palette);
                }
            }

            // Forward voice/touch `canvas.interact` commands fenced to the active `session_id`.
            for (cmd_session_id, round_id, command, args) in canvas_svc.take_pending_bridge_commands() {
                if cmd_session_id == snap.session_id && self.web.is_open() {
                    let cmd = CanvasBridgeCommand {
                        command,
                        args,
                        round_id,
                        viewport: self.web.viewport(),
                    };
                    if let Err(err) = self.web.send_command(cmd) {
                        log::debug!("canvas send_command failed: {err}");
                    }
                }
            }

            // Map and clamp Mode A touch coordinates against the displayed WPE viewport.
            let queued_touches: Vec<(i32, f32, f32)> = {
                let mut q = self.pending_wpe_touches.lock().unwrap();
                q.drain(..).collect()
            };
            let (stage_w, stage_h) = if portrait {
                (800.0f32, 1280.0f32)
            } else {
                (1280.0f32, 800.0f32)
            };
            let vp = self.web.viewport();
            for (kind_code, raw_x, raw_y) in queued_touches {
                if self.web.is_open() && raw_x.is_finite() && raw_y.is_finite() {
                    let max_x = (vp.width.saturating_sub(1)) as f32;
                    let max_y = (vp.height.saturating_sub(1)) as f32;
                    let x = (raw_x * (vp.width as f32 / stage_w)).clamp(0.0, max_x);
                    let y = (raw_y * (vp.height as f32 / stage_h)).clamp(0.0, max_y);
                    let kind = match kind_code {
                        0 => proto::TouchKind::Down,
                        1 => proto::TouchKind::Motion,
                        2 => proto::TouchKind::Up,
                        _ => proto::TouchKind::Cancel,
                    };
                    let touch = proto::Touch {
                        kind,
                        id: 0,
                        x,
                        y,
                        time_ns: proto::monotonic_ns(),
                    };
                    if let Err(err) = self.web.send_touch(touch) {
                        log::debug!("canvas send_touch failed: {err}");
                    }
                }
            }

            let wpe_frame = if game { None } else { self.web.latest_frame() };
            if wpe_frame.is_some() {
                self.reconnect_guard.reset();
            }
            let wpe_frame_seq = wpe_frame.as_ref().map(|(seq, _)| *seq);
            let mut stage_fp = StageFingerprint::from_snapshot(&snap, wpe_frame_seq);
            stage_fp.clue_unavailable = self.cue_audio.clue_unavailable(stage);
            // Session and round IDs are part of the fingerprint, along with live WPE frame sequence.
            let changed = self.last_stage_fingerprint.as_ref() != Some(&stage_fp);
            let previous = self.last_stage_fingerprint.as_ref();
            let content_changed = opened
                || previous.is_none_or(|old| {
                    old.session_id != snap.session_id
                        || old.round_id != snap.round_id
                        || old.step_timer != snap.step_timer
                });
            let busy = phase == crate::core::Phase::Ringing
                || snap.tier == "drawing"
                || self.story_illustration_rx.is_some()
                || self.cue_audio.busy()
                || has_incoming_cues;
            let hold = controller.overlay_has_activity(
                phase,
                &mut self.stage_activity_seq,
                busy,
                "canvas.generate",
            );
            let since = self.stage_idle_since.get_or_insert(now);
            if hold {
                *since = now;
                canvas_svc.note_activity_at(now);
            } else if snap.stay_on {
                if canvas_svc.park_if_idle(snap.session_id, now) {
                    self.clear_stage(screen);
                    self.step_cue_audio(controller, player, None, Vec::new(), host_turn, now);
                    controller.return_from_expired_canvas(screen);
                    return;
                }
            } else if content_changed || (!board && changed && snap.tier != "creative_html") {
                *since = now;
            } else if now.duration_since(*since) >= CANVAS_STAGE_IDLE_RETURN {
                canvas_svc.close();
                self.clear_stage(screen);
                self.step_cue_audio(controller, player, None, Vec::new(), host_turn, now);
                controller.return_from_expired_canvas(screen);
                return;
            }
            if changed || opened {
                let deck_cards = if matches!(snap.template_kind, Some(TemplateKind::MemoryGrid)) {
                    let Some(cards) = canvas_svc.memory_deck_cards(snap.session_id, snap.round_id)
                    else {
                        self.step_cue_audio(controller, player, live_stage, cues, host_turn, now);
                        controller.mark_ui_dirty();
                        return;
                    };
                    cards
                } else {
                    Vec::new()
                };
                let mut view = build_stage_view(
                    &snap,
                    &deck_cards,
                    &self.story_illustration,
                    wpe_frame.as_ref().map(|(_, img)| img),
                );
                if game {
                    view.option_art = self.game_art.project(&snap, &deck_cards, controller);
                    view.has_audio = snap.can_replay() && !stage_fp.clue_unavailable;
                    if stage_fp.clue_unavailable {
                        view.prompt = match snap.lang.as_str() {
                            "he" => "הצליל לא זמין. אפשר לדלג לשאלה הבאה.",
                            "ru" => "Звук недоступен. Можно пропустить вопрос.",
                            _ => "This sound is unavailable. You can skip this question.",
                        }
                        .into();
                    }
                }
                if board && content_changed && self.web.is_open() {
                    let result = self.web.send_command(CanvasBridgeCommand {
                        command: "board_state".into(),
                        args: board_wire_state(&snap, &view),
                        round_id: snap.round_id,
                        viewport: self.web.viewport(),
                    });
                    if result.is_err() {
                        self.clear_stage(screen);
                        self.step_cue_audio(controller, player, None, Vec::new(), host_turn, now);
                        self.reconnect_guard.record_disconnect(
                            (snap.session_id, snap.html.len(), hash_str(&snap.html)),
                            now,
                        );
                        return;
                    }
                }
                screen.set_canvas_stage(&view);
                *self.rendered.lock().unwrap() = Some(RenderedStage::of(&snap));
                let render = match snap.tier.as_str() {
                    "error" => "failed",
                    "loading" | "drawing" => "loading",
                    _ if view.has_wpe_frame => "wpe_live",
                    "creative_html" => "failed",
                    _ => "native",
                };
                canvas_svc.set_render_state(snap.session_id, snap.round_id, render);
                self.last_stage_fingerprint = Some(stage_fp);
            }
            // Acknowledge installed frame & retire previous-swap GL textures/WPE buffers safely.
            self.web.acknowledge_stage_rendered();
            self.last_active = true;
            self.last_session_id = snap.session_id;
        } else {
            let _ = canvas_svc.take_pending_bridge_commands();
            self.pending_wpe_touches.lock().unwrap().clear();
            self.reconnect_guard.reset();
            if self.parked != snap.parked || self.last_active || self.web.is_open() {
                self.clear_stage(screen);
                if snap.parked {
                    let mut view = empty_canvas_stage();
                    view.title = snap.title;
                    view.board.parked = true;
                    view.board.lang = snap.lang;
                    screen.set_canvas_stage(&view);
                    self.parked = true;
                }
            }
        }

        // When Canvas is inactive, tear down any idle resident WPE helper cleanly (clearing Slint
        // first). Active Canvas idle return is handled above by `CANVAS_STAGE_IDLE_RETURN`, which
        // closes `canvas_svc` so WPE is never torn down and immediately re-spawned on the next tick.
        if self.web.is_disconnected() || (!snap.active && self.web.is_idle_teardown_due(Instant::now()))
        {
            self.clear_stage(screen);
        }

        // Advance game audio AFTER `*self.rendered` is updated for this tick so fresh rounds
        // and `replay_sound` revision bumps immediately satisfy `rendered == Some(stage)`.
        let was_unavailable = self.cue_audio.clue_unavailable(stage);
        self.step_cue_audio(controller, player, live_stage, cues, host_turn, now);
        if self.cue_audio.clue_unavailable(stage) != was_unavailable {
            controller.mark_ui_dirty();
        }

        // Project Play Library cards when on "play" page (or when dirty / periodic 500 ms).
        let on_play_page = screen.get_page() == "play";
        let entered_play = on_play_page && !self.last_page_was_play;
        self.last_page_was_play = on_play_page;
        let sync_due = self
            .last_library_sync
            .is_none_or(|t| t.elapsed() >= LIBRARY_SYNC_INTERVAL);
        if on_play_page && (dirty || entered_play || sync_due) {
            self.last_library_sync = Some(Instant::now());
            let ui_lang = controller.runtime().ctx.locale().ui_language;
            match canvas_svc.list_library(None, &ui_lang, 24) {
                Ok(items) => {
                    let cards: Vec<CanvasLibraryCardView> = items
                        .into_iter()
                        .map(|item| CanvasLibraryCardView {
                            id: item.id,
                            title: item.title,
                            subtitle: item.subtitle,
                            tier: item.tier,
                            badge: item.badge,
                            pinned: item.pinned,
                            builtin: item.builtin,
                        })
                        .collect();
                    if self.last_cards != cards {
                        screen.set_play_cards(&cards);
                        self.last_cards = cards;
                    }
                }
                Err(err) => {
                    log::warn!("canvas.list_library failed: {err}");
                }
            }
        }
    }

    fn clear_stage(&mut self, screen: &impl Screen) {
        // Clear Slint's borrowed texture reference BEFORE tearing down WPE GL textures!
        if self.last_active
            || self.parked
            || self.web.is_disconnected()
            || self.web.is_open()
            || self.web.wpe_active()
        {
            screen.set_canvas_stage(&empty_canvas_stage());
            self.web.close();
        }
        self.last_active = false;
        self.parked = false;
        self.last_palette = None;
        self.last_session_id = 0;
        self.stage_idle_since = None;
        self.last_html_fingerprint = None;
        self.last_stage_fingerprint = None;
        self.story_illustration_rx = None;
        self.story_illustration = Image::default();
        self.game_art = GameArt::default();
        *self.rendered.lock().unwrap() = None;
    }

    /// Feed drained cues and the live/visible stage to the game audio queue.
    fn step_cue_audio(
        &mut self,
        controller: &QuackApplianceController,
        player: &Player,
        stage: Option<StageKey>,
        cues: Vec<String>,
        host_turn: bool,
        now: Instant,
    ) {
        if !self.cue_audio.decoder_bound {
            self.cue_audio.decoder = installed_clue_decoder(
                Arc::clone(&controller.runtime().ctx.pack_index),
                controller.packs_dir().to_path_buf(),
            );
            self.cue_audio.decoder_bound = true;
        }
        let rendered = self.rendered.lock().unwrap().map(RenderedStage::stage);
        let revision = controller.runtime().ctx.sounds.packs_revision();
        let handle = controller.tokio_handle();
        let ui_dirty = controller.ui_dirty_wake();
        self.cue_audio.step(
            player, &handle, &ui_dirty, stage, cues, host_turn, rendered, revision, now,
        );
        controller.set_game_audio_active(stage.is_some() && self.cue_audio.busy());
    }
}

impl StageFingerprint {
    fn from_snapshot(snap: &CanvasSessionSnapshot, wpe_frame_seq: Option<u64>) -> Self {
        Self {
            active: snap.active,
            session_id: snap.session_id,
            round_id: snap.round_id,
            round_index: snap.round_index,
            score: snap.score,
            completed: snap.completed,
            pinned: snap.pinned,
            hint_shown: snap.hint_shown,
            feedback: snap.feedback.clone(),
            tier: snap.tier.clone(),
            latest_ui_state: snap.latest_ui_state.to_string(),
            memory_revealed: snap.memory_revealed.clone(),
            memory_matched: snap.memory_matched.clone(),
            wpe_frame_seq,
            step_timer: snap.step_timer,
            clue_unavailable: false,
        }
    }
}

fn resolve_canvas_web_config(roots: CanvasAssetRoots) -> CanvasWebConfig {
    let mut cfg = CanvasWebConfig::headless(roots.clone());
    if cfg!(feature = "gpu") {
        let bin = std::env::var_os("QUACK_WEB_BIN")
            .or_else(|| std::env::var_os("HOME_COMPANION_WEB_BIN"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let primary = PathBuf::from("/opt/quack/quack-web");
                if primary.is_file() {
                    primary
                } else {
                    PathBuf::from("/usr/local/lib/home-companion/home-companion-web")
                }
            });
        let render_node = PathBuf::from("/dev/dri/renderD128");
        if bin.is_file() && render_node.exists() {
            let sock = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| roots.canvas_dir.clone())
                .join(format!("quack-canvas-{}.sock", std::process::id()));
            cfg.mode = CanvasBackendMode::WpeOnDemand {
                binary: bin,
                socket_path: sock,
                render_node,
                memory_limit_mb: 160,
            };
            cfg.viewport = CanvasViewport::landscape();
            cfg.idle_teardown = DEFAULT_IDLE_TEARDOWN;
        }
    }
    cfg
}

fn build_interact_args(command: &str, arg: &str) -> Value {
    let trimmed = arg.trim();
    match command.to_ascii_lowercase().as_str() {
        "select_answer" => {
            if let Ok(idx) = trimmed.parse::<u64>() {
                json!({ "id": trimmed, "index": idx })
            } else {
                json!({ "id": trimmed })
            }
        }
        "flip_card" => {
            if let Ok(idx) = trimmed.parse::<u64>() {
                json!({ "index": idx })
            } else {
                json!({ "id": trimmed })
            }
        }
        "choose_branch" => {
            if let Ok(idx) = trimmed.parse::<u64>() {
                json!({ "choice_id": trimmed, "index": idx })
            } else {
                json!({ "choice_id": trimmed })
            }
        }
        "show_hint" | "hint_pair" | "replay_sound" | "restart" | "advance" | "next_round" => {
            json!({})
        }
        _ => {
            if trimmed.is_empty() {
                json!({})
            } else {
                json!({ "value": trimmed })
            }
        }
    }
}

fn empty_canvas_stage() -> CanvasStageView {
    CanvasStageView::default()
}

fn build_stage_view(
    snap: &CanvasSessionSnapshot,
    memory_deck: &[(usize, String, String)],
    cameo_illustration: &Image,
    wpe_frame: Option<&Image>,
) -> CanvasStageView {
    let template_kind = match snap.template_kind {
        Some(TemplateKind::ChoiceQuiz) => "choice_quiz".to_string(),
        Some(TemplateKind::MemoryGrid) => "memory_grid".to_string(),
        Some(TemplateKind::SpotlightStory) => "spotlight_story".to_string(),
        Some(TemplateKind::Board) => "board".to_string(),
        None if snap.tier == "loading" => "board".to_string(),
        None if matches!(snap.tier.as_str(), "picture" | "drawing") => "picture".into(),
        None => String::new(),
    };

    let mut board = BoardView {
        lang: snap.lang.clone(),
        stay_on: snap.stay_on,
        parked: snap.parked,
        loading: snap.tier == "loading",
        ..Default::default()
    };
    let mut prompt = String::new();
    let mut story_body = String::new();
    let mut story_illustration = Image::default();
    let mut hint_text = String::new();
    let mut has_audio = false;
    let mut options = Vec::new();

    match snap.payload.as_ref() {
        Some(FastPackPayload::ChoiceQuiz(quiz)) => {
            if let Some(round) = quiz.rounds.get(snap.round_index as usize) {
                prompt = round.prompt.clone();
                hint_text = round.hint.clone();
                has_audio = round.audio_cue.is_some();

                let last_choice_id = snap
                    .latest_ui_state
                    .get("choice_id")
                    .and_then(Value::as_str);
                let last_correct = snap.latest_ui_state.get("correct").and_then(Value::as_bool);

                options = round
                    .choices
                    .iter()
                    .map(|ch| {
                        let is_last = last_choice_id == Some(ch.id.as_str());
                        let state = if is_last && last_correct == Some(false) {
                            "wrong"
                        } else if is_last && snap.completed && last_correct == Some(true) {
                            "correct"
                        } else {
                            "idle"
                        };
                        CanvasOptionItemView {
                            id: ch.id.clone(),
                            label: ch.label.clone(),
                            sublabel: ch.sublabel.clone(),
                            // Embedded DM Sans subset lacks color emoji fonts; keep cards crisp & centered
                            // in native Slint Mode B while WPE WebKit HTML keeps full color emoji.
                            emoji: String::new(),
                            selected: state != "idle",
                            state: state.to_string(),
                        }
                    })
                    .collect();
            }
        }
        Some(FastPackPayload::MemoryGrid(mem)) => {
            prompt = if mem.subtitle.trim().is_empty() {
                "Find the matching pairs!".to_string()
            } else {
                mem.subtitle.clone()
            };
            has_audio = mem.pairs.iter().any(|p| p.audio_cue.is_some());
            options = memory_deck
                .iter()
                .map(|(idx, pair_id, label)| {
                    let matched = snap.memory_matched.contains(idx);
                    let revealed = snap.memory_revealed.contains(idx);
                    let state = if matched {
                        "matched"
                    } else if revealed {
                        "revealed"
                    } else {
                        "hidden"
                    };
                    let _ = mem.pairs.iter().find(|p| p.id == *pair_id);
                    CanvasOptionItemView {
                        id: idx.to_string(),
                        label: label.clone(),
                        sublabel: String::new(),
                        emoji: String::new(),
                        selected: matched || revealed,
                        state: state.to_string(),
                    }
                })
                .collect();
        }
        Some(FastPackPayload::SpotlightStory(story)) => {
            if let Some(scene) = story.scenes.get(snap.round_index as usize) {
                prompt = scene.heading.clone();
                story_body = scene.body.clone();
                if snap.cameo.as_ref().is_some_and(|cameo| {
                    scene.image_uri.as_deref() == Some(cameo.image_uri.as_str())
                }) {
                    story_illustration = cameo_illustration.clone();
                }
                has_audio = scene.audio_cue.is_some();
                options = scene
                    .choices
                    .iter()
                    .map(|ch| CanvasOptionItemView {
                        id: ch.id.clone(),
                        label: ch.label.clone(),
                        sublabel: String::new(),
                        emoji: ch.emoji.clone(),
                        selected: false,
                        state: "idle".to_string(),
                    })
                    .collect();
            }
        }
        Some(FastPackPayload::Board(doc)) => {
            let idx = snap.round_index as usize;
            board.section = doc.section.clone();
            if doc.has_scale() {
                board.scale = format!("{}×", snap.progress.scale.unwrap_or(1));
            }
            let local =
                |en: &'static str, he: &'static str, ru: &'static str| match snap.lang.as_str() {
                    "he" => he,
                    "ru" => ru,
                    _ => en,
                };
            if doc.has_units() {
                let target = usize::from(!snap.progress.alternate);
                board.units = doc.unit_labels.as_ref()
                    .map(|labels| labels[target].clone())
                    .unwrap_or_else(|| local("Units", "יחידות", "Ед.").into());
            }
            board.rows = doc
                .rows
                .iter()
                .map(|row| CanvasOptionItemView {
                    id: row.id.clone(),
                    label: row.label.clone(),
                    sublabel: row.display_value(&snap.progress),
                    selected: snap.progress.checked.contains(&row.id),
                    state: match row.kind {
                        RowKind::Check => "check",
                        RowKind::Row => "row",
                        RowKind::Heading => "heading",
                        RowKind::Metric => "metric",
                    }
                    .into(),
                    ..Default::default()
                })
                .collect();
            if let Some(step) = doc.steps.get(idx) {
                prompt = step.heading.clone();
                story_body = step.body.clone();
                board.detail = step.detail.clone();
                board.next = doc
                    .steps
                    .get(idx + 1)
                    .map(|s| s.heading.clone())
                    .unwrap_or_default();
                if let Some(seconds) = step.timer_secs {
                    let (label, command, secs) = match snap.step_timer {
                        Some((true, n)) => {
                            (local("Resume", "המשך", "Продолжить"), "resume_timer", n)
                        }
                        Some((false, n)) => (local("Pause", "השהה", "Пауза"), "pause_timer", n),
                        None => (
                            local("Start", "התחל", "Старт"),
                            "start_timer",
                            u64::from(seconds),
                        ),
                    };
                    board.timer = format!("{label} {}:{:02}", secs / 60, secs % 60);
                    board.timer_command = command.into();
                }
            }
        }
        None if snap.picture.is_some() => {
            if let Some(picture) = &snap.picture {
                let data = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    picture.rgba(),
                    1280,
                    800,
                );
                story_illustration = Image::from_rgba8(data);
            }
        }
        None => {
            prompt = snap.subtitle.clone();
            options = snap
                .commands
                .iter()
                .map(|cmd| CanvasOptionItemView {
                    id: cmd.name.clone(),
                    label: cmd.name.replace('_', " "),
                    sublabel: cmd.description.clone(),
                    emoji: String::new(),
                    selected: false,
                    state: "idle".to_string(),
                })
                .collect();
        }
    }

    CanvasStageView {
        board,
        active: snap.active,
        title: snap.title.clone(),
        subtitle: snap.subtitle.clone(),
        tier: snap.tier.clone(),
        template_kind,
        prompt,
        story_body,
        feedback: snap.feedback.clone(),
        hint_text,
        hint_shown: snap.hint_shown,
        has_audio,
        score: snap.score as i32,
        round_index: snap.round_index as i32,
        total_rounds: snap.total_rounds as i32,
        completed: snap.completed,
        pinned: snap.pinned,
        rtl: snap.rtl,
        has_wpe_frame: wpe_frame.is_some(),
        wpe_frame: wpe_frame.cloned().unwrap_or_default(),
        story_illustration,
        story_scene: match &snap.payload {
            Some(FastPackPayload::SpotlightStory(story))
                if snap.pack_id.as_deref() == Some("builtin-duck-story") =>
            {
                story
                    .scenes
                    .get(snap.round_index as usize)
                    .map(|s| s.id.clone())
                    .unwrap_or_default()
            }
            _ => String::new(),
        },
        option_art: Vec::new(),
        options,
    }
}

fn board_wire_state(snap: &CanvasSessionSnapshot, view: &CanvasStageView) -> Value {
    let board = &view.board;
    let rows:Vec<_>=board.rows.iter().map(|r|json!({"id":r.id,"kind":r.state,"label":r.label,"value":r.sublabel,"checked":r.selected})).collect();
    json!({"session":snap.session_id,"round":snap.round_id,"title":view.title,"subtitle":view.subtitle,
        "stay":board.stay_on,"rows":rows,"section":board.section,"scale":board.scale,"units":board.units,
        "index":view.round_index,"total":view.total_rounds,"heading":view.prompt,"body":view.story_body,
        "detail":board.detail,"next":board.next,"timer":board.timer,"timer_command":board.timer_command})
}

/// Short synthesized UI feedback earcons. Game clues are never synthesized: `sound:<id>` plays
/// the installed recording or is reported unavailable.
fn synthesize_sfx_clip(earcon: &'static str) -> Arc<Clip> {
    match earcon {
        "correct" => Clip::tones(&[(523.25, 70), (659.25, 90), (783.99, 130)], 18, 0.28),
        "wrong" => Clip::tones(&[(311.13, 95), (246.94, 140)], 22, 0.24),
        "flip" => Clip::tones(&[(440.0, 45), (587.33, 55)], 12, 0.20),
        "win" | "cheer" => Clip::tones(
            &[(523.25, 70), (659.25, 70), (783.99, 80), (1046.50, 180)],
            20,
            0.30,
        ),
        "tick" => Clip::tones(&[(880.0, 35)], 0, 0.16),
        "whoosh" => Clip::tones(&[(329.63, 45), (493.88, 65)], 10, 0.18),
        _ => Clip::tones(&[(698.46, 55)], 0, 0.18),
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::{Rgba8Pixel, SharedPixelBuffer};

    #[test]
    fn board_units_come_from_content_in_both_renderers() {
        let payload = serde_json::from_value(json!({
            "template_kind":"board", "title":"Trail distances", "unit_labels":["km","mi"],
            "rows":[{"id":"walk","kind":"metric","label":"Walk","value":"5 km","alternate":"3.1 mi"}]
        })).unwrap();
        let mut snap = CanvasSessionSnapshot {
            payload: Some(payload), template_kind: Some(TemplateKind::Board),
            ..Default::default()
        };
        for (alt, next, amount) in [(false,"mi","5 km"), (true,"km","3.1 mi")] {
            snap.progress.alternate = alt;
            let view = build_stage_view(&snap, &[], &Image::default(), None);
            assert_eq!(view.board.units, next);
            assert_eq!(board_wire_state(&snap, &view)["rows"][0]["value"], amount);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn board_projects_same_rows_and_steps_on_native_and_web() {
        use crate::ui::renderer;
        let screen = renderer::prepare_fb(renderer::Kind::Headless, std::path::Path::new(""), 0)
            .unwrap()
            .screen;
        Screen::set_still(&screen, true);
        Screen::set_page(&screen, "home");
        Screen::set_state(&screen, "home");
        let base: Value =
            serde_json::from_str(include_str!("../../quack-agent/tests/fixtures/board.json"))
                .unwrap();
        let examples = [
            ("pancakes", base),
            (
                "workout",
                json!({"template_kind":"board","title":"Morning stretch","subtitle":"No equipment","steps":[
                {"id":"shoulders","heading":"Roll your shoulders","body":"Stand tall. Move both shoulders in slow circles.","timer_secs":30},
                {"id":"rest","heading":"Rest","body":"Pause between sets."}]}),
            ),
            (
                "compare",
                json!({"template_kind":"board","title":"Getting downtown","section":"Travel time","rows":[
                {"kind":"metric","id":"train","label":"Train","value":"22 min"},
                {"kind":"row","id":"bus","label":"Bus","value":"35 min"}]}),
            ),
            (
                "rtl",
                json!({"template_kind":"board","lang":"he","title":"יוצאים לטיול","section":"ציוד","rows":[
                {"id":"water","label":"מים","value":"2 ליטר"},{"id":"map","label":"מפה"},{"id":"hat","label":"כובע"}],
                "steps":[{"id":"pack","heading":"מכינים את התיק","body":"מניחים את בקבוק המים בכיס הצדדי."},
                {"id":"go","heading":"יוצאים לדרך","body":"לוקחים את התיק."}]}),
            ),
        ];
        for (name, data) in examples {
            let payload: FastPackPayload = serde_json::from_value(data).unwrap();
            let html = quack_agent::render_template_html(&payload).unwrap();
            let mut snap = CanvasSessionSnapshot {
                active: true,
                session_id: 5,
                round_id: 3,
                stay_on: true,
                lang: payload.lang().into(),
                rtl: payload.lang() == "he",
                title: payload.title().into(),
                subtitle: payload.subtitle().into(),
                tier: "fast_pack".into(),
                template_kind: Some(TemplateKind::Board),
                round_index: u32::from(name == "pancakes"),
                total_rounds: payload.total_steps(),
                payload: Some(payload),
                ..Default::default()
            };
            if name == "pancakes" {
                snap.progress.checked.insert("flour".into());
            }
            let view = build_stage_view(&snap, &[], &Image::default(), None);
            let wire = board_wire_state(&snap, &view);
            assert_eq!(
                wire["rows"].as_array().unwrap().len(),
                snap.board_summary().unwrap()["rows"]
                    .as_array()
                    .unwrap()
                    .len()
            );
            if name == "pancakes" {
                assert_eq!(wire["rows"][0]["checked"], true);
                assert_eq!(wire["rows"][0]["value"], "120 g");
                assert_eq!(view.board.timer, "Start 2:00");
                assert_eq!(view.prompt, "Watch for bubbles");
            }
            let out = std::env::var_os("QUACK_UI_QA_DIR").map(PathBuf::from);
            if let Some(dir) = &out {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(dir.join(format!("{name}.html")), html).unwrap();
                std::fs::write(dir.join(format!("{name}.json")), wire.to_string()).unwrap();
            }
            for (w, h) in [(1280, 800), (800, 1280)] {
                Screen::window(&screen).set_size(slint::LogicalSize::new(w as f32, h as f32));
                Screen::set_palette(&screen, if name == "rtl" { "alabaster" } else { "citrus" });
                screen.set_canvas_stage(&view);
                let buf = Screen::window(&screen).take_snapshot().unwrap();
                assert_eq!((buf.width(), buf.height()), (w, h));
                if let Some(dir) = &out {
                    crate::ui::screen::save_png(&screen, &dir.join(format!("{name}-{w}.png")))
                        .unwrap();
                }
            }
        }
    }

    #[test]
    fn game_taps_carry_the_rendered_stage_even_when_stale_and_boards_keep_their_revision() {
        let game = RenderedStage {
            session_id: 4,
            round_id: 9,
            game: true,
        };
        let mut request = json!({"command": "select_answer"});
        stamp_interaction(&mut request, Some(game), || {
            panic!("a visible game must not read a newer service pair")
        });
        assert_eq!(request["session_id"], 4);
        assert_eq!(request["round_id"], 9);
        assert!(request.get("board_session").is_none());

        let mut request = json!({});
        stamp_interaction(
            &mut request,
            Some(RenderedStage {
                game: false,
                ..game
            }),
            || Some((5, 11)),
        );
        assert_eq!(request, json!({"board_session": 5, "round_id": 11}));
        let mut request = json!({});
        stamp_interaction(&mut request, None, || None);
        assert_eq!(request, json!({}));

        let snap = CanvasSessionSnapshot {
            session_id: 3,
            round_id: 8,
            round_index: 1,
            template_kind: Some(TemplateKind::MemoryGrid),
            ..Default::default()
        };
        assert_eq!(
            RenderedStage::of(&snap),
            RenderedStage {
                session_id: 3,
                round_id: 8,
                game: true
            }
        );
        // Two flips or the last question and its victory screen can have
        // identical progress. Only the displayed revision owns the clue.
        let mut changed = snap.clone();
        changed.round_id += 1;
        assert_ne!(
            RenderedStage::of(&snap).stage(),
            RenderedStage::of(&changed).stage()
        );
        let board = CanvasSessionSnapshot {
            template_kind: Some(TemplateKind::Board),
            ..snap
        };
        assert!(!RenderedStage::of(&board).game);
    }

    /// Real installed take through the pack index, decoded off-thread and heard after the
    /// feedback earcon on the headless mixer (no device, 0 dB). Missing packs stay unavailable.
    #[cfg(feature = "qa")]
    #[test]
    fn installed_sound_clue_plays_real_take_after_feedback_on_silent_headless_mixer() {
        use quack_agent::pack_index::PackRecord;
        let dir = tempfile::tempdir().unwrap();
        let packs = dir.path().join("packs");
        let duck = packs.join("duck");
        let stray = dir.path().join("elsewhere").join("stray");
        std::fs::create_dir_all(&duck).unwrap();
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::write(duck.join("pack.toml"), "id = \"duck\"\ntitle = \"Duck\"\n").unwrap();
        std::fs::write(duck.join("visual.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut wav = hound::WavWriter::create(duck.join("take1.wav"), spec).unwrap();
        for i in 0..8_000 {
            let phase = i as f32 * std::f32::consts::TAU * 440.0 / 16_000.0;
            wav.write_sample((phase.sin() * 12_000.0) as i16).unwrap();
        }
        wav.finalize().unwrap();

        let index = Arc::new(PackIndex::open_in_memory().unwrap());
        for (id, local) in [
            ("duck", Some(duck.display().to_string())),
            ("gone", None),
            ("stray", Some(stray.display().to_string())),
        ] {
            index
                .upsert(&PackRecord {
                    canonical_id: id.into(),
                    subject: id.into(),
                    title: id.into(),
                    local_path: local,
                    ..Default::default()
                })
                .unwrap();
        }
        let decoder = installed_clue_decoder(index, packs);
        let clip = decoder("duck").unwrap();
        assert!(clip.duration().abs_diff(Duration::from_millis(500)) <= Duration::from_millis(20));
        assert_eq!(decoder("gone").unwrap_err(), "not_installed");
        assert_eq!(decoder("stray").unwrap_err(), "outside_packs_root");
        assert_eq!(decoder("ghost").unwrap_err(), "not_indexed");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let player = Player::headless(48_000);
        let ui_dirty = crate::quack_bridge::UiDirtyWake::new(false);
        let mut audio = CanvasCueAudio::new(Some(decoder));
        let stage = StageKey {
            session: 7,
            revision: 1,
        };
        let mut cues: Vec<String> = ["correct", "sound:duck", "sound:ghost"]
            .map(String::from)
            .into();
        let (mut started, mut unavailable, mut clue_frames) = (Vec::new(), Vec::new(), 0);
        let mut saw_decode_wake = false;
        let t0 = Instant::now();
        for step in 0..600u64 {
            let now = t0 + Duration::from_millis(10 * step);
            let drained = std::mem::take(&mut cues);
            for event in audio.step(
                &player,
                rt.handle(),
                &ui_dirty,
                Some(stage),
                drained,
                false,
                Some(stage),
                1,
                now,
            ) {
                match event {
                    CueEvent::Started { cue, .. } => started.push(cue.name().to_string()),
                    CueEvent::Unavailable { id, reason, .. } => unavailable.push((id, reason)),
                    _ => {}
                }
            }
            if ui_dirty.take() {
                saw_decode_wake = true;
            }
            let frames = player.render_frames(480, 1);
            if started.last().is_some_and(|c| c == "duck") && frames.iter().any(|s| s.abs() > 2_000)
            {
                clue_frames += 1;
            }
            if !audio.busy() && started.len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            saw_decode_wake,
            "background clue decode completion must wake the UI loop via UiDirtyWake"
        );
        assert_eq!(
            started,
            ["correct", "duck"],
            "feedback first, then the real recording"
        );
        assert!(
            clue_frames >= 30,
            "the 500 ms take must be heard, got {clue_frames} loud blocks"
        );
        assert_eq!(
            unavailable,
            [("ghost".to_string(), "not_indexed".to_string())]
        );
        assert!(
            audio.clue_unavailable(stage),
            "a missing clue is surfaced, not faked"
        );
        assert!(player.render_frames(480, 1).iter().all(|&s| s == 0));

        audio.step(
            &player,
            rt.handle(),
            &ui_dirty,
            None,
            vec!["sound:duck".into()],
            false,
            None,
            1,
            t0,
        );
        assert!(!audio.busy(), "closed or parked sessions queue nothing");
    }

    #[test]
    fn stage_view_and_fingerprint_project_live_wpe_frames() {
        let snap = CanvasSessionSnapshot {
            active: true,
            session_id: 1,
            round_id: 2,
            tier: "creative_html".into(),
            title: "Solar System".into(),
            ..Default::default()
        };

        let no_frame = build_stage_view(&snap, &[], &Image::default(), None);
        assert!(!no_frame.has_wpe_frame);

        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(8, 8);
        buf.make_mut_bytes().fill(200);
        let img = Image::from_rgba8(buf);

        let with_frame = build_stage_view(&snap, &[], &Image::default(), Some(&img));
        assert!(with_frame.has_wpe_frame);
        assert_eq!(with_frame.wpe_frame.size().width, 8);
        assert_eq!(with_frame.wpe_frame.size().height, 8);

        let fp_none = StageFingerprint::from_snapshot(&snap, None);
        let fp_seq1 = StageFingerprint::from_snapshot(&snap, Some(1));
        let fp_seq2 = StageFingerprint::from_snapshot(&snap, Some(2));
        assert!(fp_none != fp_seq1);
        assert!(fp_seq1 != fp_seq2);
    }

    #[test]
    fn canvas_reconnect_guard_backs_off_caps_retries_and_resets_on_new_html_or_frame() {
        let mut guard = CanvasReconnectGuard::default();
        let fp_a = (1, 128, 0xAAAA);
        let fp_b = (2, 128, 0xBBBB);
        let mut t = Instant::now();

        assert!(guard.allow_open(fp_a, t));
        let expected_ms = [500u64, 1_000, 2_000, 4_000, 8_000];
        for (idx, ms) in expected_ms.into_iter().enumerate() {
            let (attempt, delay) = guard.record_disconnect(fp_a, t);
            assert_eq!(attempt, (idx + 1) as u8);
            assert_eq!(delay, Some(Duration::from_millis(ms)));
            assert!(
                !guard.allow_open(fp_a, t + Duration::from_millis(ms - 1)),
                "must not reopen before backoff deadline"
            );
            t += Duration::from_millis(ms);
            assert!(
                guard.allow_open(fp_a, t),
                "must allow reopen once backoff deadline elapses"
            );
        }

        // 6th disconnect trips the circuit breaker for the same payload.
        let (attempt, delay) = guard.record_disconnect(fp_a, t);
        assert_eq!(attempt, CANVAS_RECONNECT_MAX_ATTEMPTS + 1);
        assert_eq!(delay, None);
        assert!(!guard.allow_open(fp_a, t + Duration::from_secs(600)));

        // A new HTML payload immediately resets the breaker.
        assert!(guard.allow_open(fp_b, t));

        // Healthy frame/close reset clears breaker even for the same payload.
        let _ = guard.record_disconnect(fp_b, t);
        assert!(!guard.allow_open(fp_b, t));
        guard.reset();
        assert!(guard.allow_open(fp_b, t));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn guess_the_sound_plays_clue_and_replay_during_live_listening_voice_session() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::pack_index::PackRecord;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        let rt_cfg = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let controller =
            crate::quack_bridge::QuackApplianceController::from_config_with_override(
                &cfg,
                Some(rt_cfg),
            )
            .unwrap();

        // Install 4 real decodable sound packs in the pack_index so Guess the Sound picks real
        // installed audio clues (0 dB headless Player).
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        for id in ["duck", "lion", "cow", "dog"] {
            let pdir = controller.packs_dir().join(id);
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(
                pdir.join("pack.toml"),
                format!("id = \"{id}\"\ntitle = \"{id}\"\n"),
            )
            .unwrap();
            std::fs::write(pdir.join("visual.png"), b"\x89PNG\r\n\x1a\n").unwrap();
            let mut wav = hound::WavWriter::create(pdir.join("take1.wav"), spec).unwrap();
            for i in 0..3_200 {
                let phase = i as f32 * std::f32::consts::TAU * 440.0 / 16_000.0;
                wav.write_sample((phase.sin() * 10_000.0) as i16).unwrap();
            }
            wav.finalize().unwrap();
            controller
                .runtime()
                .ctx
                .pack_index
                .upsert(&PackRecord {
                    canonical_id: id.into(),
                    subject: id.into(),
                    title: id.into(),
                    category: "animals".into(),
                    local_path: Some(pdir.display().to_string()),
                    ..Default::default()
                })
                .unwrap();
        }

        // Launch builtin-guess-sound via the tool runtime.
        let show = controller.invoke_sync(
            quack_agent::policy::CallerPrincipal::FamilyVoice,
            "canvas.show",
            json!({ "pack_id": "builtin-guess-sound", "lang": "en" }),
        );
        assert!(show.ok, "{:?}", show.output);

        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let screen = &prepared.screen;
        let player = Player::headless(48_000);
        let mut ui = CanvasUiState::new(CanvasAssetRoots {
            sounds_dir: controller.packs_dir().to_path_buf(),
            characters_dir: controller.characters_dir().to_path_buf(),
            canvas_dir: dir.path().join("canvas"),
        });

        // 1. Live voice session is open AND host TTS is actively playing -> clue MUST wait.
        controller
            .voice_speaking
            .store(true, std::sync::atomic::Ordering::Release);
        controller
            .voice_audio_streams
            .store(1, std::sync::atomic::Ordering::Release);
        for _ in 0..8 {
            ui.poll(
                &controller,
                screen,
                &player,
                false,
                true,
                crate::core::Phase::Speaking,
                Instant::now(),
            );
            let _ = player.render_frames(480, 1);
            std::thread::sleep(Duration::from_millis(25));
        }
        let (clues_while_host, _, _, _) = ui.game_audio_stats();
        assert_eq!(
            clues_while_host, 0,
            "clue must wait while host TTS audio is actively playing"
        );

        // 2. Host TTS finishes -> Phase::Listening while `voice_speaking` STAYS true (the exact
        //    condition that previously deadlocked Guess the Sound for 30 s!).
        controller
            .voice_audio_streams
            .store(0, std::sync::atomic::Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            ui.poll(
                &controller,
                screen,
                &player,
                false,
                true,
                crate::core::Phase::Listening,
                Instant::now(),
            );
            let _ = player.render_frames(960, 1);
            let (clues, _, busy, _) = ui.game_audio_stats();
            if clues >= 1 && !busy {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (clues_after_launch, narrations, _, _) = ui.game_audio_stats();
        assert!(
            narrations >= 1,
            "Guess the Sound must speak its opening narration during Phase::Listening"
        );
        assert!(
            clues_after_launch >= 1,
            "Guess the Sound MUST play the animal clue during Phase::Listening while voice session is open"
        );

        // 3. Trigger `replay_sound` while still in Phase::Listening -> must play clue again!
        let snap = controller.runtime().ctx.canvas.snapshot();
        let replay = controller.invoke_sync(
            quack_agent::policy::CallerPrincipal::FamilyVoice,
            "canvas.interact",
            json!({
                "command": "replay_sound",
                "session_id": snap.session_id,
                "round_id": snap.round_id,
            }),
        );
        assert!(replay.ok, "{:?}", replay.output);
        let replay_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < replay_deadline {
            ui.poll(
                &controller,
                screen,
                &player,
                false,
                true,
                crate::core::Phase::Listening,
                Instant::now(),
            );
            let _ = player.render_frames(960, 1);
            let (clues, _, _, _) = ui.game_audio_stats();
            if clues > clues_after_launch {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (clues_after_replay, _, _, _) = ui.game_audio_stats();
        assert!(
            clues_after_replay > clues_after_launch,
            "replay_sound must replay the animal clue during Phase::Listening"
        );
    }
}
