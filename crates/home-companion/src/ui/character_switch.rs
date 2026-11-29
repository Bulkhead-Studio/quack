// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dynamic off-UI-thread Character Pack switcher with 60 fps animated crossfade and strict 2 GB RAM hygiene.
//!
//! Discovers installed character Packs (`characters/<id>/character.toml` + `poses/` + optional
//! `animations/`). During a live switch, the outgoing character stays calmly visible on stage while
//! the incoming Pack decodes off the UI thread (zero blank flash). Once decoded, the outgoing pose
//! crossfades/slides smoothly out over 300 ms while the incoming character and its declared
//! `colors.background` (`#03050d` for Alfred, `#000000` for pure-black family Packs) glide in at
//! 60 fps, after which `finish_transition` / `tick_transition` evicts the outgoing Pack's bitmaps
//! so RAM stays flat at 1 Pack.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use character::{Character, Crop, Rgb, State};
use slint::{Color, Image};

use super::Screen;
use super::screen::{PLATE_TOLERANCE, set_character, set_mouth};
use super::sounds_bench::DecodedRgba;

/// Duration of the 60 fps character crossfade/slide transition in `companion.slint`.
pub const SWAP_TRANSITION_DURATION: Duration = Duration::from_millis(300);

/// Maximum rendered stage pose height in `companion.slint` (`character-height: 724px`).
/// Downscaling decoded poses to this height cuts steady-state & warm-cache RAM by ~50% while
/// keeping 1:1 native sharpness on the 1280×800 panel.
pub const STAGE_POSE_HEIGHT: u32 = 724;

/// Brightness factor for synthesized `State::Sleeping` poses when a Pack does not ship its own
/// `poses/sleeping.png` (matches stock Alfred's night dimming).
const SLEEPING_DIM_ALPHA: f32 = 0.42;

/// Lightweight metadata for a discovered character Pack (no bitmaps retained in RAM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterPackMeta {
    pub id: String,
    pub name: String,
    pub dir: PathBuf,
    pub background: Rgb,
    pub has_animations: bool,
    pub has_rig: bool,
}

/// Scans a single `characters_root` directory for valid installed character Packs
/// (`<root>/<id>/character.toml` + `poses/`).
pub fn discover_character_packs(characters_root: &Path) -> Vec<CharacterPackMeta> {
    discover_packs(&[characters_root.to_path_buf()])
}

/// Scans `roots` for valid installed character Packs (`<root>/<id>/character.toml` + `poses/`).
/// Invalid directories are ignored so a broken third-party Pack never breaks discovery.
pub fn discover_packs(roots: &[PathBuf]) -> Vec<CharacterPackMeta> {
    let mut by_id: BTreeMap<String, CharacterPackMeta> = BTreeMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.join("character.toml").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            match character::load(&dir) {
                Ok(c) => {
                    let has_rig = character::has_rig(&dir);
                    by_id
                        .entry(c.id.clone())
                        .or_insert_with(|| CharacterPackMeta {
                            id: c.id.clone(),
                            name: c.name.clone(),
                            dir: c.dir.clone(),
                            background: c.background,
                            has_animations: has_rig || c.animations().next().is_some(),
                            has_rig,
                        });
                }
                Err(errs) => {
                    log::warn!(
                        event = "character_pack_skipped",
                        dir = dir.to_string_lossy().as_ref();
                        "Skipping invalid character pack {}: {}",
                        dir.display(),
                        errs.join("; ")
                    );
                }
            }
        }
    }
    by_id.into_values().collect()
}

/// Phase 1 decoded Idle pose + character metadata (`Send`, ~60 ms cold decode).
struct DecodedIdlePhase {
    character: Character,
    lang: String,
    idle_pose: DecodedRgba,
    bitmap_bytes: usize,
}

/// Phase 2 decoded secondary poses + floor props (`Send`, hydrated asynchronously).
struct DecodedSecondaryPhase {
    character_id: String,
    poses: BTreeMap<State, DecodedRgba>,
    dnd_prop: Option<DecodedRgba>,
    music_prop: Option<DecodedRgba>,
    bitmap_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadMode {
    /// Cold load: decode Phase 1 (Idle) immediately, then Phase 2 (secondary poses + props).
    FullTwoPhase,
    /// Warm cache hit: Idle is already visible on stage; hydrate only Phase 2 off-UI-thread.
    SecondaryOnly,
}

struct LoadRequest {
    generation: u64,
    dir: PathBuf,
    lang: String,
    mode: LoadMode,
    /// Artificial decode latency (always zero in production; set by the slow-decode starvation
    /// regression test to emulate a cold-cache 1024×1024 decode on Unit 01).
    #[cfg(test)]
    simulated_delay: Duration,
}

/// After a failed decode, the same Pack is not retried for this long so a broken Pack can never
/// pin the loader thread (and Unit 01's CPU) at one decode every 250 ms projection.
const FAILED_RETRY_BACKOFF: Duration = Duration::from_secs(5);

enum LoadResult {
    IdleReady {
        generation: u64,
        outcome: Result<DecodedIdlePhase, String>,
    },
    SecondaryReady {
        generation: u64,
        outcome: Result<DecodedSecondaryPhase, String>,
    },
}

#[allow(dead_code)]
struct LoadedCharacter {
    character: Character,
    lang: String,
    poses: HashMap<State, Image>,
    error_pose: Image,
    dnd_prop: Image,
    music_prop: Image,
    idle_bitmap_bytes: usize,
    bitmap_bytes: usize,
    fully_hydrated: bool,
}

/// 1-slot warm cache holding ONLY the downscaled `Idle` pose (~1.2 MB) across hide → show toggles
/// so re-showing the character takes <16 ms with zero disk I/O while freeing >85–90% of RAM.
struct WarmIdleEntry {
    character: Character,
    lang: String,
    idle_pose: Image,
    bitmap_bytes: usize,
}

#[allow(dead_code)]
struct OutgoingTransition {
    character_id: String,
    bitmap_bytes: usize,
    started_at: Instant,
    held: LoadedCharacter,
}

/// Live runtime Character Pack switcher: decode-first (zero blank flash), 300 ms 60 fps spring
/// crossfade, 2-phase cold decode, 1-slot warm Idle cache, and immediate post-transition eviction
/// so steady-state RAM stays flat at 1 Pack.
pub struct CharacterSwitcher {
    roots: Vec<PathBuf>,
    packs: Vec<CharacterPackMeta>,
    active: Option<LoadedCharacter>,
    warm_idle: Option<WarmIdleEntry>,
    #[cfg(feature = "qa")]
    qa_pose_state: std::cell::Cell<Option<State>>,
    outgoing: Option<OutgoingTransition>,
    generation: u64,
    /// Generation whose Phase 2 (secondary poses + props) is still hydrating asynchronously.
    hydrating_gen: Option<u64>,
    /// The Clock needs only the warm Idle image. Hydrate on demand when
    /// Voice or a legacy screen needs the rest of this active kit.
    warm_hydration_deferred: bool,
    /// Pack id whose Phase 1 Idle decode is still wanted.
    /// Re-requesting the same id while it is in flight is a no-op, which is what keeps the 250 ms
    /// `QuackUiDriver::project` re-sync from starving decodes slower than 250 ms.
    in_flight_id: Option<String>,
    /// Last Pack whose decode failed, and when (see [`FAILED_RETRY_BACKOFF`]).
    last_failed: Option<(String, Instant)>,
    last_evicted_id: Option<String>,
    evicted_count: usize,
    #[cfg(test)]
    simulated_decode_delay: Duration,
    load_tx: Sender<LoadRequest>,
    load_rx: Receiver<LoadResult>,
    rig_player: Option<CharacterRigPlayer>,
}

/// Off-UI-thread Option 1B Cutout Rig animator for single-character Voice states
/// (`Listening` / `Thinking` / `Speaking` / `Error`). Never modifies `active.poses`.
pub struct CharacterRigPlayer {
    tx: Sender<RigVoiceCommand>,
    rx: Receiver<RigVoiceReply>,
    generation: u64,
    busy: bool,
    playing: bool,
    started_at: Instant,
    last_dispatch: Instant,
    active_pack: Option<PathBuf>,
}

enum RigVoiceCommand {
    Render {
        generation: u64,
        pack_dir: PathBuf,
        clip_name: String,
        width: u32,
        height: u32,
        bg: Rgb,
        audio_rms: f32,
        now_secs: f32,
    },
    Stop,
}

struct RigVoiceReply {
    generation: u64,
    rgba: Option<DecodedRgba>,
}

impl CharacterRigPlayer {
    pub fn new() -> Result<Self, String> {
        let (tx, worker_rx) = mpsc::channel::<RigVoiceCommand>();
        let (worker_tx, rx) = mpsc::channel::<RigVoiceReply>();
        std::thread::Builder::new()
            .name("character-rig-voice".into())
            .spawn(move || rig_voice_worker(worker_rx, worker_tx))
            .map_err(|e| format!("character-rig-voice thread: {e}"))?;
        let now = Instant::now();
        Ok(Self {
            tx,
            rx,
            generation: 0,
            busy: false,
            playing: false,
            started_at: now,
            last_dispatch: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            active_pack: None,
        })
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn stop(&mut self) {
        if self.playing || self.busy || self.active_pack.is_some() {
            self.generation = self.generation.wrapping_add(1);
            let _ = self.tx.send(RigVoiceCommand::Stop);
            self.busy = false;
            self.playing = false;
            self.active_pack = None;
        }
    }

    pub fn poll(&mut self, screen: &impl Screen) -> bool {
        let mut applied = false;
        while let Ok(reply) = self.rx.try_recv() {
            self.busy = false;
            if reply.generation != self.generation || !self.playing {
                continue;
            }
            if let Some(rgba) = reply.rgba {
                screen.set_pose(rgba.into_image());
                applied = true;
            }
        }
        applied
    }

    pub fn request_frame(
        &mut self,
        pack_dir: &Path,
        clip_name: &str,
        width: u32,
        height: u32,
        bg: Rgb,
        audio_rms: f32,
    ) {
        let now = Instant::now();
        if self.active_pack.as_deref() != Some(pack_dir) {
            self.generation = self.generation.wrapping_add(1);
            self.started_at = now;
            self.active_pack = Some(pack_dir.to_path_buf());
            self.last_dispatch = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
            self.busy = false;
        }
        self.playing = true;
        if self.busy || now.saturating_duration_since(self.last_dispatch) < Duration::from_millis(33)
        {
            return;
        }
        let now_secs = now.saturating_duration_since(self.started_at).as_secs_f32();
        if self
            .tx
            .send(RigVoiceCommand::Render {
                generation: self.generation,
                pack_dir: pack_dir.to_path_buf(),
                clip_name: clip_name.to_string(),
                width,
                height,
                bg,
                audio_rms: audio_rms.clamp(0.0, 1.0),
                now_secs,
            })
            .is_ok()
        {
            self.busy = true;
            self.last_dispatch = now;
        }
    }
}

fn rig_voice_worker(rx: Receiver<RigVoiceCommand>, tx: Sender<RigVoiceReply>) {
    let mut cached: Option<(PathBuf, character::rig::RigPlayer)> = None;
    let mut failed_pack: Option<PathBuf> = None;
    let mut last_gen: Option<u64> = None;
    let mut last_rendered: Option<(PathBuf, String, u32, u32, Option<(u64, u32)>)> = None;
    while let Ok(cmd) = rx.recv() {
        let mut latest = cmd;
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        match latest {
            RigVoiceCommand::Stop => {
                cached = None;
                failed_pack = None;
                last_gen = None;
                last_rendered = None;
            }
            RigVoiceCommand::Render {
                generation,
                pack_dir,
                clip_name,
                width,
                height,
                bg,
                audio_rms,
                now_secs,
            } => {
                if last_gen != Some(generation) {
                    last_rendered = None;
                }
                let needs_load = cached
                    .as_ref()
                    .is_none_or(|(dir, _)| dir != &pack_dir)
                    && failed_pack.as_deref() != Some(pack_dir.as_path());
                if needs_load {
                    last_rendered = None;
                    match character::rig::LoadedRig::load(&pack_dir) {
                        Ok(rig) => {
                            cached = Some((pack_dir.clone(), character::rig::RigPlayer::new(rig)));
                            failed_pack = None;
                        }
                        Err(err) => {
                            log::warn!(
                                event = "voice_rig_load_failed",
                                dir = pack_dir.to_string_lossy().as_ref();
                                "Skipping invalid voice rig: {err}"
                            );
                            cached = None;
                            failed_pack = Some(pack_dir.clone());
                        }
                    }
                }
                let rgba = cached.as_mut().and_then(|(_, player)| {
                    player.set_clip(&clip_name, now_secs);
                    let stream_tok = player.peek_stream_frame_key(now_secs);
                    if stream_tok.is_none() && player.rig().is_clip_still(&clip_name) {
                        return None;
                    }
                    if let Some(tok) = stream_tok {
                        let key = (pack_dir.clone(), clip_name.clone(), width, height, Some(tok));
                        if last_gen == Some(generation) && last_rendered.as_ref() == Some(&key) {
                            return None;
                        }
                        let rendered = player
                            .render_rgba(now_secs, width, height, Some(bg), audio_rms)
                            .ok()
                            .map(|pixels| DecodedRgba {
                                width,
                                height,
                                pixels,
                            });
                        if rendered.is_some() {
                            last_rendered = Some(key);
                            last_gen = Some(generation);
                        } else {
                            last_rendered = None;
                        }
                        rendered
                    } else {
                        last_rendered = None;
                        last_gen = Some(generation);
                        player
                            .render_rgba(now_secs, width, height, Some(bg), audio_rms)
                            .ok()
                            .map(|pixels| DecodedRgba {
                                width,
                                height,
                                pixels,
                            })
                    }
                });
                if tx.send(RigVoiceReply { generation, rgba }).is_err() {
                    break;
                }
            }
        }
    }
}

impl CharacterSwitcher {
    /// Creates a switcher scanning `roots` and spawns its background decode worker thread.
    /// Starts with zero bitmaps loaded in RAM (characters off by default).
    pub fn new(roots: Vec<PathBuf>) -> Result<Self, String> {
        let packs = discover_packs(&roots);
        Self::new_with_discovered(roots, packs)
    }

    /// Creates a switcher from pre-discovered pack metadata (avoiding a duplicate directory
    /// walk on startup) and spawns its background decode worker thread.
    pub fn new_with_discovered(
        roots: Vec<PathBuf>,
        packs: Vec<CharacterPackMeta>,
    ) -> Result<Self, String> {
        let (load_tx, worker_rx) = mpsc::channel::<LoadRequest>();
        let (worker_tx, load_rx) = mpsc::channel::<LoadResult>();
        std::thread::Builder::new()
            .name("character-loader".into())
            .spawn(move || loader_loop(worker_rx, worker_tx))
            .map_err(|e| format!("character-loader thread: {e}"))?;
        Ok(Self {
            roots,
            packs,
            active: None,
            warm_idle: None,
            #[cfg(feature = "qa")]
            qa_pose_state: std::cell::Cell::new(None),
            outgoing: None,
            generation: 0,
            hydrating_gen: None,
            warm_hydration_deferred: false,
            in_flight_id: None,
            last_failed: None,
            last_evicted_id: None,
            evicted_count: 0,
            #[cfg(test)]
            simulated_decode_delay: Duration::ZERO,
            load_tx,
            load_rx,
            rig_player: None,
        })
    }

    /// Test hook: every subsequent decode sleeps `delay` on the loader thread first.
    #[cfg(test)]
    fn set_simulated_decode_delay(&mut self, delay: Duration) {
        self.simulated_decode_delay = delay;
    }

    /// True only when a decoded character frame (at least the Idle pose) is actually loaded and
    /// shown on stage. `QuackUiDriver` must gate the Flip Clock's stage shift on this so the clock
    /// never slides right in front of an empty stage while the first Pack is still decoding.
    pub fn is_ready(&self) -> bool {
        self.active.as_ref().is_some_and(|a| {
            a.poses
                .get(&State::Idle)
                .is_some_and(|p| p.size().width > 0)
        })
    }

    /// Whether the decoded Idle pose belongs to `id`.
    pub fn is_ready_for(&self, id: &str) -> bool {
        self.is_ready() && self.active_id() == Some(id)
    }

    /// Forgets any in-flight decode so its result is dropped as stale when it lands (the loader
    /// cannot be interrupted mid-decode, but its output is never applied).
    fn cancel_in_flight(&mut self) {
        if let Some(id) = self.in_flight_id.take() {
            log::debug!(
                event = "character_switch_cancelled",
                id = id.as_str();
                "Cancelled in-flight character decode {id}"
            );
        }
    }

    /// Re-scans configured Pack roots so newly added family Packs appear without a restart.
    pub fn refresh_packs(&mut self) -> &[CharacterPackMeta] {
        self.packs = discover_packs(&self.roots);
        &self.packs
    }

    pub(crate) fn replace_packs(&mut self, packs: Vec<CharacterPackMeta>) {
        self.packs = packs;
        self.last_failed = None;
    }

    pub fn has_stage(&self) -> bool {
        self.active.is_some() || self.in_flight_id.is_some()
    }

    pub fn packs(&self) -> &[CharacterPackMeta] {
        &self.packs
    }

    pub fn active_id(&self) -> Option<&str> {
        self.active.as_ref().map(|a| a.character.id.as_str())
    }

    pub fn active_background(&self) -> Option<Rgb> {
        self.active.as_ref().map(|a| a.character.background)
    }

    /// Idle accent colour declared by the active character's `character.toml`.
    pub fn active_accent(&self) -> Option<Rgb> {
        self.active.as_ref().map(|a| a.character.color(State::Idle))
    }

    pub fn active_has_dnd_prop(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.dnd_prop.size().width > 0)
    }

    pub fn active_has_music_prop(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.music_prop.size().width > 0)
    }

    /// Decoded RGBA bitmap bytes currently retained in RAM for the active character.
    pub fn active_decoded_bytes(&self) -> usize {
        self.active.as_ref().map_or(0, |a| a.bitmap_bytes)
    }

    #[cfg(feature = "qa")]
    pub(crate) fn qa_has_idle_work(&self, id: &str) -> bool {
        self.active_id() == Some(id)
            || self.in_flight_id.as_deref() == Some(id)
            || self.warm_idle.as_ref().is_some_and(|entry| entry.character.id == id)
    }

    /// Decoded RGBA bitmap bytes retained in the 1-slot warm Idle cache (0 when active or empty).
    pub fn warm_cache_bytes(&self) -> usize {
        self.warm_idle.as_ref().map_or(0, |w| w.bitmap_bytes)
    }

    /// True once Phase 2 (secondary poses + props) has finished hydrating for the active Pack.
    pub fn is_fully_hydrated(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.fully_hydrated)
    }

    /// True when the active character currently has a decoded pose for `state`.
    pub fn has_pose(&self, state: State) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.poses.contains_key(&state))
    }

    /// Decoded RGBA bitmap bytes temporarily held for an outgoing character during its 300 ms
    /// crossfade (returns `0` once `finish_transition` / `tick_transition` evicts it).
    pub fn outgoing_decoded_bytes(&self) -> usize {
        self.outgoing.as_ref().map_or(0, |o| o.bitmap_bytes)
    }

    /// True while a 300 ms crossfade transition is holding an outgoing character pose.
    pub fn is_transitioning(&self) -> bool {
        self.outgoing.is_some()
    }

    /// The ID of the most recently evicted character Pack.
    pub fn last_evicted_id(&self) -> Option<&str> {
        self.last_evicted_id.as_deref()
    }

    pub fn evicted_count(&self) -> usize {
        self.evicted_count
    }

    /// Completes any active crossfade transition immediately, clearing `outgoing-pose` on `screen`
    /// and dropping the outgoing character's bitmaps from RAM so steady-state RAM stays at 1 Pack.
    pub fn finish_transition(&mut self, screen: &impl Screen) {
        screen.set_outgoing_pose(Image::default());
        screen.set_character_swap_t(1.0);
        if let Some(out) = self.outgoing.take() {
            log::info!(
                event = "character_evicted",
                id = out.character_id.as_str(),
                freed_bytes = out.bitmap_bytes as u64;
                "Evicted outgoing character {} ({} bytes) after transition",
                out.character_id,
                out.bitmap_bytes
            );
            let evicted_id = out.character_id;
            drop(out.held);
            self.last_evicted_id = Some(evicted_id);
            self.evicted_count += 1;
        }
    }

    /// Checks whether an in-flight 300 ms crossfade has elapsed and, if so, evicts the outgoing
    /// character's bitmaps from RAM. Returns `true` when an outgoing character was evicted.
    pub fn tick_transition(&mut self, screen: &impl Screen) -> bool {
        if let Some(out) = &self.outgoing {
            if out.started_at.elapsed() >= SWAP_TRANSITION_DURATION {
                self.finish_transition(screen);
                return true;
            }
        }
        false
    }

    /// Evicts both any outgoing transition and the currently active character's heavy secondary
    /// poses/props (>85–90% RAM freed) while retaining a 1-slot warm `Idle` pose (~1.2 MB
    /// downscaled to 724 px) so toggling Characters OFF → ON returns in <16 ms with zero disk I/O.
    pub fn evict_active(&mut self, screen: &impl Screen) {
        if let Some(rp) = self.rig_player.as_mut() {
            rp.stop();
        }
        // A decode still in flight must not pop a character back onto a stage just switched off.
        self.cancel_in_flight();
        self.hydrating_gen = None;
        self.finish_transition(screen);
        screen.set_pose(Image::default());
        #[cfg(feature = "qa")]
        self.qa_pose_state.set(None);
        screen.set_frame(Image::default());
        screen.set_dnd_prop(Image::default());
        screen.set_music_prop(Image::default());
        screen.set_error_pose(Image::default());
        if let Some(mut prev) = self.active.take() {
            let evicted_id = prev.character.id.clone();
            let warm_bytes = if let Some(idle_pose) = prev.poses.remove(&State::Idle) {
                let bytes = prev.idle_bitmap_bytes;
                self.warm_idle = Some(WarmIdleEntry {
                    character: prev.character.clone(),
                    lang: prev.lang.clone(),
                    idle_pose,
                    bitmap_bytes: bytes,
                });
                bytes
            } else {
                0
            };
            let freed = prev.bitmap_bytes.saturating_sub(warm_bytes);
            log::info!(
                event = "character_evicted",
                id = evicted_id.as_str(),
                freed_bytes = freed as u64,
                warm_idle_bytes = warm_bytes as u64;
                "Evicted character {} ({} bytes freed, {} bytes warm Idle retained)",
                evicted_id,
                freed,
                warm_bytes
            );
            drop(prev);
            self.last_evicted_id = Some(evicted_id);
            self.evicted_count += 1;
        }
    }

    /// Decode-first live switch: keeps the currently visible character calmly on stage while the
    /// background worker decodes Pack `id` off the UI thread (zero blank flash, zero UI stall).
    ///
    /// - Warm-cache hit (hide → show same character): applies the warm `Idle` pose synchronously
    ///   in <1 ms (zero disk I/O) and hydrates secondary poses/props asynchronously in Phase 2.
    /// - Cold switch: runs 2-phase background decode (Phase 1 `Idle` unlocks `is_ready()` right
    ///   away; Phase 2 hydrates secondary poses & props asynchronously).
    ///
    /// Idempotent: while Pack `id` is already decoding (`in_flight_id == id`) or already active
    /// with nothing else in flight, this is an `Ok` no-op that neither bumps the generation nor
    /// queues another decode.
    pub fn request_switch(
        &mut self,
        screen: &impl Screen,
        id: &str,
        lang: &str,
    ) -> Result<(), String> {
        self.request_switch_with_warm_hydration(screen, id, lang, true)
    }

    pub(crate) fn request_switch_with_warm_hydration(
        &mut self,
        screen: &impl Screen,
        id: &str,
        lang: &str,
        hydrate_warm_now: bool,
    ) -> Result<(), String> {
        if self.in_flight_id.as_deref() == Some(id) {
            return Ok(());
        }
        if self.active_id() == Some(id) {
            if self.in_flight_id.is_some() {
                self.cancel_in_flight();
            }
            if hydrate_warm_now && self.warm_hydration_deferred {
                self.queue_warm_hydration()?;
            }
            return Ok(());
        }
        if let Some((failed_id, at)) = &self.last_failed {
            if failed_id == id && at.elapsed() < FAILED_RETRY_BACKOFF {
                return Err(format!("character pack '{id}' failed to decode recently"));
            }
        }

        // Fast <1 ms warm Idle cache hit when re-showing the last evicted character.
        if self.active.is_none()
            && self
                .warm_idle
                .as_ref()
                .is_some_and(|w| w.character.id == id && w.lang == lang)
        {
            if let Some(rp) = self.rig_player.as_mut() {
                rp.stop();
            }
            let warm = self.warm_idle.take().expect("checked above");
            let idle_bytes = warm.bitmap_bytes;
            let mut poses = HashMap::new();
            poses.insert(State::Idle, warm.idle_pose.clone());

            self.finish_transition(screen);
            set_character(screen, &warm.character, &warm.lang);
            screen.set_character_id(&warm.character.id);
            screen.set_character_background(Color::from_rgb_u8(
                warm.character.background.0,
                warm.character.background.1,
                warm.character.background.2,
            ));
            set_mouth(screen, &warm.character);
            screen.set_frame(Image::default());
            screen.set_outgoing_pose(Image::default());
            screen.set_character_swap_t(1.0);
            screen.set_error_pose(warm.idle_pose.clone());
            screen.set_dnd_prop(Image::default());
            screen.set_music_prop(Image::default());
            screen.set_pose(warm.idle_pose.clone());
            #[cfg(feature = "qa")]
            self.qa_pose_state.set(Some(State::Idle));

            self.active = Some(LoadedCharacter {
                character: warm.character,
                lang: warm.lang,
                poses,
                error_pose: warm.idle_pose,
                dnd_prop: Image::default(),
                music_prop: Image::default(),
                idle_bitmap_bytes: idle_bytes,
                bitmap_bytes: idle_bytes,
                fully_hydrated: false,
            });
            self.last_failed = None;

            self.warm_hydration_deferred = !hydrate_warm_now;
            if hydrate_warm_now {
                self.queue_warm_hydration()?;
            }
            log::info!(
                event = "character_warm_hit",
                id = id,
                idle_bytes = idle_bytes as u64;
                "Restored warm Idle character {id} ({idle_bytes} bytes, hydrate_now={hydrate_warm_now})"
            );
            return Ok(());
        }

        let dir = self
            .packs
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.dir.clone())
            .or_else(|| {
                self.refresh_packs();
                self.packs
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.dir.clone())
            });
        let Some(dir) = dir else {
            self.last_failed = Some((id.to_owned(), Instant::now()));
            return Err(format!("character pack '{id}' not found"));
        };

        // Drop any stale outgoing transition before starting a fresh decode so at most 1 active
        // Pack stays in RAM while the incoming Pack decodes off the UI thread.
        self.finish_transition(screen);
        // Switching to a different Pack drops the stale warm slot to keep RAM bounded.
        if self.warm_idle.as_ref().is_some_and(|w| w.character.id != id) {
            self.warm_idle = None;
        }

        self.generation = self.generation.wrapping_add(1);
        self.in_flight_id = Some(id.to_string());
        self.hydrating_gen = None;
        if self
            .load_tx
            .send(LoadRequest {
                generation: self.generation,
                dir,
                lang: lang.to_string(),
                mode: LoadMode::FullTwoPhase,
                #[cfg(test)]
                simulated_delay: self.simulated_decode_delay,
            })
            .is_err()
        {
            self.cancel_in_flight();
            return Err("character-loader thread stopped".to_string());
        }
        Ok(())
    }

    fn queue_warm_hydration(&mut self) -> Result<(), String> {
        let active = self.active.as_ref().ok_or("no character to hydrate")?;
        self.generation = self.generation.wrapping_add(1);
        self.load_tx.send(LoadRequest {
            generation: self.generation,
            dir: active.character.dir.clone(),
            lang: active.lang.clone(),
            mode: LoadMode::SecondaryOnly,
            #[cfg(test)]
            simulated_delay: Duration::ZERO,
        }).map_err(|_| "character-loader thread stopped".to_string())?;
        self.warm_hydration_deferred = false;
        self.hydrating_gen = Some(self.generation);
        Ok(())
    }

    /// Non-blocking UI-thread poll: completes elapsed transitions, applies Phase 1 Idle poses
    /// immediately, and merges Phase 2 secondary poses/props as they finish hydrating.
    pub fn poll(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
    ) -> Option<Result<String, String>> {
        self.tick_transition(screen);
        let mut applied = None;
        while let Ok(res) = self.load_rx.try_recv() {
            match res {
                LoadResult::IdleReady {
                    generation,
                    outcome,
                } => {
                    if self.in_flight_id.is_none() || generation != self.generation {
                        continue;
                    }
                    applied = Some(self.land_idle(screen, visible_state, generation, outcome));
                }
                LoadResult::SecondaryReady {
                    generation,
                    outcome,
                } => {
                    if self.hydrating_gen != Some(generation) {
                        continue;
                    }
                    self.hydrating_gen = None;
                    self.land_secondary(screen, visible_state, outcome);
                }
            }
        }
        applied
    }

    /// Blocks up to `timeout` for the currently pending switch generation to finish decoding off
    /// the UI thread (both Phase 1 Idle and Phase 2 secondary poses/props so sync callers & QA
    /// renders immediately have `Sleeping`, `dnd_prop`, and `music_prop`), then applies it.
    pub fn wait_and_apply(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        timeout: Duration,
    ) -> Result<String, String> {
        if self.in_flight_id.is_none() && self.hydrating_gen.is_none() {
            return Err("no pending character switch".into());
        }
        let target = self.generation;
        let deadline = Instant::now() + timeout;
        let mut landed_id: Option<String> = self
            .in_flight_id
            .is_none()
            .then(|| self.active_id().map(str::to_string))
            .flatten();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                if let Some(id) = landed_id {
                    return Ok(id);
                }
                return Err("timed out waiting for character pack decode".into());
            }
            match self.load_rx.recv_timeout(rem) {
                Ok(LoadResult::IdleReady {
                    generation,
                    outcome,
                }) if generation == target => {
                    let id = self.land_idle(screen, visible_state, generation, outcome)?;
                    landed_id = Some(id);
                    if self.hydrating_gen.is_none() {
                        return Ok(landed_id.unwrap());
                    }
                }
                Ok(LoadResult::SecondaryReady {
                    generation,
                    outcome,
                }) if generation == target => {
                    if self.hydrating_gen == Some(generation) {
                        self.hydrating_gen = None;
                        self.land_secondary(screen, visible_state, outcome);
                    }
                    if let Some(id) = landed_id {
                        return Ok(id);
                    }
                }
                Ok(_) => continue, // stale generation
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(id) = landed_id {
                        return Ok(id);
                    }
                    return Err("timed out waiting for character pack decode".into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.cancel_in_flight();
                    self.hydrating_gen = None;
                    return Err("character-loader thread disconnected".into());
                }
            }
        }
    }

    #[cfg(feature = "qa")]
    pub(crate) fn qa_pose_state(&self) -> Option<State> {
        self.qa_pose_state.get()
    }

    /// Drives optional off-UI-thread Option 1B Cutout Rig animation for single-character Voice
    /// states (`Listening` / `Thinking` / `Speaking` / `Error`). Stops at 0 fps on `Sleeping` or `still`.
    pub fn tick_voice_rig(
        &mut self,
        screen: &impl Screen,
        state: State,
        still: bool,
        audio_rms: f32,
    ) -> bool {
        let valid_state = matches!(
            state,
            State::Listening | State::Thinking | State::Speaking | State::Error
        );
        let target = (!still && valid_state && !self.is_transitioning())
            .then(|| {
                let active = self.active.as_ref()?;
                if !character::has_rig(&active.character.dir) {
                    return None;
                }
                let idle = active.poses.get(&State::Idle)?;
                let sz = idle.size();
                (sz.width > 0 && sz.height > 0).then(|| {
                    (
                        active.character.dir.clone(),
                        sz.width,
                        sz.height,
                        active.character.background,
                    )
                })
            })
            .flatten();

        let Some((pack_dir, width, height, bg)) = target else {
            if let Some(rp) = self.rig_player.as_mut()
                && rp.is_playing()
            {
                rp.stop();
                self.set_active_state_pose(screen, state);
            }
            return false;
        };

        if self.rig_player.is_none() {
            match CharacterRigPlayer::new() {
                Ok(rp) => self.rig_player = Some(rp),
                Err(err) => {
                    log::warn!("character rig player init: {err}");
                    return false;
                }
            }
        }
        let rp = self.rig_player.as_mut().expect("initialized above");
        let applied = rp.poll(screen);
        rp.request_frame(&pack_dir, state.name(), width, height, bg, audio_rms);
        applied
    }

    /// Switches the active character cleanly between `State::Sleeping` (Night mode) and
    /// `State::Idle` (day).
    pub fn set_sleeping(&self, screen: &impl Screen, sleeping: bool) {
        self.set_active_state_pose(screen, if sleeping { State::Sleeping } else { State::Idle });
    }

    /// Updates `screen`'s displayed pose for `state` from the currently active character Pack.
    pub fn set_active_state_pose(&self, screen: &impl Screen, state: State) {
        if let Some(active) = &self.active {
            if let Some(img) = active
                .poses
                .get(&state)
                .or_else(|| active.poses.get(&State::Idle))
            {
                screen.set_frame(Image::default());
                screen.set_pose(img.clone());
                #[cfg(feature = "qa")]
                self.qa_pose_state.set(Some(if active.poses.contains_key(&state) {
                    state
                } else {
                    State::Idle
                }));
            }
        }
    }

    /// Lands Phase 1 (`Idle` pose): clears in-flight bookkeeping, shows the character immediately
    /// (zero blank flash, `is_ready() == true`), and registers Phase 2 hydration for `generation`.
    fn land_idle(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        generation: u64,
        outcome: Result<DecodedIdlePhase, String>,
    ) -> Result<String, String> {
        let requested = self.in_flight_id.take();
        let result = self.apply_idle_outcome(screen, visible_state, outcome);
        match &result {
            Ok(_) => {
                self.last_failed = None;
                self.hydrating_gen = Some(generation);
            }
            Err(e) => {
                self.hydrating_gen = None;
                log::warn!(
                    event = "character_switch_failed",
                    id = requested.as_deref().unwrap_or("");
                    "Character pack decode failed: {e}"
                );
                if let Some(id) = requested {
                    self.last_failed = Some((id, Instant::now()));
                }
            }
        }
        result
    }

    fn apply_idle_outcome(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        outcome: Result<DecodedIdlePhase, String>,
    ) -> Result<String, String> {
        let decoded = outcome?;
        self.warm_hydration_deferred = false;
        let id = decoded.character.id.clone();

        // Ensure no previous transition is lingering before starting the new crossfade.
        if let Some(rp) = self.rig_player.as_mut() {
            rp.stop();
        }
        self.finish_transition(screen);

        let idle_img = decoded.idle_pose.into_image();
        let mut poses = HashMap::new();
        poses.insert(State::Idle, idle_img.clone());

        // Hand the previous character's displayed pose to `outgoing-pose` for a smooth 300 ms
        // 60 fps spring crossfade/slide instead of blanking the stage.
        if let Some(prev) = self.active.take() {
            let outgoing_img = prev
                .poses
                .get(&visible_state)
                .or_else(|| prev.poses.get(&State::Idle))
                .cloned()
                .unwrap_or_default();
            screen.set_outgoing_pose(outgoing_img);
            screen.set_character_swap_t(0.0);
            self.outgoing = Some(OutgoingTransition {
                character_id: prev.character.id.clone(),
                bitmap_bytes: prev.bitmap_bytes,
                started_at: Instant::now(),
                held: prev,
            });
        } else {
            screen.set_outgoing_pose(Image::default());
            screen.set_character_swap_t(1.0);
        }

        // Apply character metadata, smoothly-animated declared background, Idle pose, and mouth rect.
        set_character(screen, &decoded.character, &decoded.lang);
        screen.set_character_id(&id);
        screen.set_character_background(Color::from_rgb_u8(
            decoded.character.background.0,
            decoded.character.background.1,
            decoded.character.background.2,
        ));
        set_mouth(screen, &decoded.character);
        screen.set_frame(Image::default());
        screen.set_error_pose(idle_img.clone());
        screen.set_dnd_prop(Image::default());
        screen.set_music_prop(Image::default());
        screen.set_pose(idle_img.clone());
        #[cfg(feature = "qa")]
        self.qa_pose_state.set(Some(State::Idle));

        // Kick off the 300 ms spring crossfade (0 -> 1; instantaneous in Night/still mode).
        if self.outgoing.is_some() {
            screen.set_character_swap_t(1.0);
        }

        let idle_bytes = decoded.bitmap_bytes;
        self.active = Some(LoadedCharacter {
            character: decoded.character,
            lang: decoded.lang,
            poses,
            error_pose: idle_img,
            dnd_prop: Image::default(),
            music_prop: Image::default(),
            idle_bitmap_bytes: idle_bytes,
            bitmap_bytes: idle_bytes,
            fully_hydrated: false,
        });
        log::info!(
            event = "character_switched",
            id = id.as_str(),
            bitmap_bytes = idle_bytes as u64;
            "Switched active character to {id} Phase 1 Idle ({idle_bytes} bytes)"
        );
        Ok(id)
    }

    /// Lands Phase 2 (secondary poses + `dnd.png` / `music.png` props) onto the active character.
    fn land_secondary(
        &mut self,
        screen: &impl Screen,
        visible_state: State,
        outcome: Result<DecodedSecondaryPhase, String>,
    ) {
        let secondary = match outcome {
            Ok(s) => s,
            Err(e) => {
                log::warn!(
                    event = "character_hydrate_failed";
                    "Character secondary hydration failed: {e}"
                );
                return;
            }
        };
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.character.id != secondary.character_id {
            return;
        }
        for (state, rgba) in secondary.poses {
            active.poses.insert(state, rgba.into_image());
        }
        if let Some(err_img) = active.poses.get(&State::Error).cloned() {
            active.error_pose = err_img.clone();
            screen.set_error_pose(err_img);
        }
        if let Some(dnd) = secondary.dnd_prop {
            let img = dnd.into_image();
            active.dnd_prop = img.clone();
            screen.set_dnd_prop(img);
        }
        if let Some(music) = secondary.music_prop {
            let img = music.into_image();
            active.music_prop = img.clone();
            screen.set_music_prop(img);
        }
        active.bitmap_bytes = active.idle_bitmap_bytes + secondary.bitmap_bytes;
        active.fully_hydrated = true;

        // If the stage wants a secondary pose (e.g. Sleeping, Listening, Speaking), apply it now.
        if visible_state != State::Idle {
            if let Some(img) = active.poses.get(&visible_state) {
                screen.set_frame(Image::default());
                screen.set_pose(img.clone());
                #[cfg(feature = "qa")]
                self.qa_pose_state.set(Some(visible_state));
            }
        }
        log::debug!(
            event = "character_hydrated",
            id = active.character.id.as_str(),
            bitmap_bytes = active.bitmap_bytes as u64;
            "Hydrated secondary poses & props for {} ({} total bytes)",
            active.character.id,
            active.bitmap_bytes
        );
    }
}

fn loader_loop(rx: Receiver<LoadRequest>, tx: Sender<LoadResult>) {
    let mut pending: Option<LoadRequest> = None;
    loop {
        let first = match pending.take() {
            Some(req) => req,
            None => match rx.recv() {
                Ok(req) => req,
                Err(_) => break,
            },
        };
        // Coalesce burst switches: only decode the most recent request.
        let mut latest = first;
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        #[cfg(test)]
        if !latest.simulated_delay.is_zero() {
            std::thread::sleep(latest.simulated_delay);
        }

        // Once a newer character is wanted, finish at most the current asset.
        // Do not queue its first frame behind every pose of the previous pack.
        let mut superseded = || {
            pending = rx.try_recv().ok();
            pending.is_some()
        };
        let phase2 = match latest.mode {
            LoadMode::FullTwoPhase => {
                let phase1 = decode_character_idle(&latest.dir, &latest.lang);
                let secondary_source = phase1.as_ref().ok().map(|phase| {
                    let idle = (!phase.character.has_pose(State::Sleeping)).then(|| phase.idle_pose.clone());
                    (phase.character.clone(), idle)
                });
                if tx
                    .send(LoadResult::IdleReady {
                        generation: latest.generation,
                        outcome: phase1,
                    })
                    .is_err()
                {
                    break;
                }
                let Some((character, idle)) = secondary_source else {
                    continue;
                };
                decode_character_secondary(&character, &latest.dir, idle.as_ref(), &mut superseded)
            }
            LoadMode::SecondaryOnly => character::load(&latest.dir)
                .map_err(|errs| errs.join("; "))
                .and_then(|character| {
                    if superseded() {
                        return Ok(None);
                    }
                    let idle_fallback = if !character.has_pose(State::Sleeping) {
                        let (rel, crop) = character.pose(State::Idle);
                        decode_stage_pose(&latest.dir.join(rel), crop, character.background).ok()
                    } else {
                        None
                    };
                    decode_character_secondary(&character, &latest.dir, idle_fallback.as_ref(), &mut superseded)
                }),
        };
        let outcome = match phase2 {
            Ok(Some(decoded)) => Ok(decoded),
            Ok(None) => continue,
            Err(err) => Err(err),
        };
        if tx
            .send(LoadResult::SecondaryReady {
                generation: latest.generation,
                outcome,
            })
            .is_err()
        {
            break;
        }
    }
}

/// Decodes a cropped pose and downscales to [`STAGE_POSE_HEIGHT`] (724 px) if taller.
fn decode_stage_pose(path: &Path, crop: Crop, bg: Rgb) -> Result<DecodedRgba, String> {
    let rgba = decode_cropped_flattened(path, crop, bg)?;
    if rgba.height > STAGE_POSE_HEIGHT {
        Ok(downscale_box(&rgba, u32::MAX, STAGE_POSE_HEIGHT))
    } else {
        Ok(rgba)
    }
}

/// Blends an opaque RGBA pose toward `bg` by `alpha` (0..1) to synthesize a calm `State::Sleeping`
/// pose when a Pack does not ship `poses/sleeping.png`.
fn dim_pose_rgba(src: &DecodedRgba, bg: Rgb, alpha: f32) -> DecodedRgba {
    let mut pixels = Vec::with_capacity(src.pixels.len());
    let blend = |c: u8, b: u8| -> u8 { (b as f32 + (c as f32 - b as f32) * alpha).round() as u8 };
    for px in src.pixels.chunks_exact(4) {
        pixels.push(blend(px[0], bg.0));
        pixels.push(blend(px[1], bg.1));
        pixels.push(blend(px[2], bg.2));
        pixels.push(px[3]);
    }
    DecodedRgba {
        width: src.width,
        height: src.height,
        pixels,
    }
}

/// Phase 1: decodes ONLY `State::Idle` (~60 ms cold) so the stage unlocks `is_ready()` right away.
fn decode_character_idle(dir: &Path, lang: &str) -> Result<DecodedIdlePhase, String> {
    let character = character::load(dir).map_err(|errs| errs.join("; "))?;
    let (rel, crop) = character.pose(State::Idle);
    let idle_pose = decode_stage_pose(&dir.join(rel), crop, character.background)?;
    let bitmap_bytes = idle_pose.pixels.len();
    Ok(DecodedIdlePhase {
        character,
        lang: lang.to_string(),
        idle_pose,
        bitmap_bytes,
    })
}

/// Phase 2: decodes secondary own poses (`Listening`, `Thinking`, `Speaking`, `Sleeping`, `Error`,
/// etc.) and floor props (`dnd.png`, `music.png`) asynchronously.
fn decode_character_secondary(
    character: &Character,
    dir: &Path,
    idle_for_sleeping_fallback: Option<&DecodedRgba>,
    mut superseded: impl FnMut() -> bool,
) -> Result<Option<DecodedSecondaryPhase>, String> {
    let mut poses = BTreeMap::new();
    let mut bitmap_bytes = 0usize;

    for state in State::ALL {
        if state == State::Idle {
            continue;
        }
        let is_required = state.fallback().is_none();
        if !is_required && !character.has_pose(state) {
            continue;
        }
        if superseded() {
            return Ok(None);
        }
        let (rel, crop) = character.pose(state);
        let rgba = decode_stage_pose(&dir.join(rel), crop, character.background)?;
        bitmap_bytes += rgba.pixels.len();
        poses.insert(state, rgba);
    }

    if superseded() {
        return Ok(None);
    }
    // Always provide a genuine `State::Sleeping` pose so Night mode works uniformly across Packs.
    if !poses.contains_key(&State::Sleeping) {
        if let Some(idle) = idle_for_sleeping_fallback {
            let dimmed = dim_pose_rgba(idle, character.background, SLEEPING_DIM_ALPHA);
            bitmap_bytes += dimmed.pixels.len();
            poses.insert(State::Sleeping, dimmed);
        }
    }

    if superseded() {
        return Ok(None);
    }
    let dnd_prop = decode_optional_prop(&dir.join("poses/dnd.png"), character.background);
    if let Some(ref p) = dnd_prop {
        bitmap_bytes += p.pixels.len();
    }
    if superseded() {
        return Ok(None);
    }
    let music_prop = decode_optional_prop(&dir.join("poses/music.png"), character.background);
    if let Some(ref p) = music_prop {
        bitmap_bytes += p.pixels.len();
    }

    Ok(Some(DecodedSecondaryPhase {
        character_id: character.id.clone(),
        poses,
        dnd_prop,
        music_prop,
        bitmap_bytes,
    }))
}

fn decode_optional_prop(path: &Path, bg: Rgb) -> Option<DecodedRgba> {
    if !path.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .ok()?;
    let crop = Crop {
        x0: 0,
        y0: 0,
        x1: reader.info().width,
        y1: reader.info().height,
    };
    decode_cropped_rgba(path, crop, bg, true).ok()
}

/// Decodes a compact downscaled portrait thumbnail (fitting within `max_w × max_h`) from a
/// character Pack's idle pose crop so the Character Library never retains full 1024×1024 bitmaps.
pub fn load_portrait_thumbnail(
    pack: &CharacterPackMeta,
    max_w: u32,
    max_h: u32,
) -> Result<Image, String> {
    decode_portrait_thumbnail(pack, max_w, max_h).map(DecodedRgba::into_image)
}

pub(crate) fn decode_portrait_thumbnail(
    pack: &CharacterPackMeta,
    max_w: u32,
    max_h: u32,
) -> Result<DecodedRgba, String> {
    decode_portrait_thumbnail_scaled(pack, max_w, max_h, 1.0)
}

/// Decodes a character's `Idle` pose thumbnail scaled by `height_scale` (clamped `0.35..=1.0`)
/// and bottom-centered inside a `max_w × max_h` transparent RGBA plate when scaled down, so
/// child/pet portraits stay proportional to adults in the Character Library grid.
pub(crate) fn decode_portrait_thumbnail_scaled(
    pack: &CharacterPackMeta,
    max_w: u32,
    max_h: u32,
    height_scale: f32,
) -> Result<DecodedRgba, String> {
    let character = character::load(&pack.dir).map_err(|errs| errs.join("; "))?;
    let (rel, crop) = character.pose(State::Idle);
    let full = decode_cropped_rgba(&pack.dir.join(rel), crop, character.background, false)?;
    let scale = height_scale.clamp(0.35, 1.0);
    if scale >= 0.99 {
        return Ok(downscale_box(&full, max_w, max_h));
    }
    let fig_h = ((max_h as f32 * scale).round() as u32).max(1);
    let fig = downscale_box(&full, max_w, fig_h);
    let mut canvas = vec![0u8; (max_w * max_h * 4) as usize];
    let x_off = (max_w.saturating_sub(fig.width)) / 2;
    let y_off = max_h.saturating_sub(fig.height);
    for y in 0..fig.height {
        let src_start = (y * fig.width * 4) as usize;
        let dst_start = (((y_off + y) * max_w + x_off) * 4) as usize;
        let row_bytes = (fig.width * 4) as usize;
        canvas[dst_start..dst_start + row_bytes]
            .copy_from_slice(&fig.pixels[src_start..src_start + row_bytes]);
    }
    Ok(DecodedRgba {
        width: max_w,
        height: max_h,
        pixels: canvas,
    })
}

/// Clean box-averaged downscale of `full` to fit within `max_w × max_h` (never upscales), without
/// external resize dependencies. Shared by the Character Library thumbnails and the Family
/// Gathering idle sprites (`crate::presence`).
pub(crate) fn downscale_box(full: &DecodedRgba, max_w: u32, max_h: u32) -> DecodedRgba {
    let scale = (max_w as f32 / full.width as f32)
        .min(max_h as f32 / full.height as f32)
        .min(1.0);
    let dst_w = ((full.width as f32 * scale).round() as u32).max(1);
    let dst_h = ((full.height as f32 * scale).round() as u32).max(1);

    let full_w_f = full.width as f32;
    let full_h_f = full.height as f32;
    let dst_w_f = dst_w as f32;
    let dst_h_f = dst_h as f32;

    let x_spans: Vec<(usize, usize)> = (0..dst_w)
        .map(|dx| {
            let sx0 = (dx as f32 * full_w_f / dst_w_f).floor() as u32;
            let sx1 = (((dx + 1) as f32 * full_w_f / dst_w_f).ceil() as u32)
                .min(full.width)
                .max(sx0 + 1);
            (sx0 as usize, sx1 as usize)
        })
        .collect();

    let row_bytes = full.width as usize * 4;
    let dst_row_bytes = dst_w as usize * 4;
    let mut pixels = vec![0u8; dst_row_bytes * dst_h as usize];

    for dy in 0..dst_h {
        let sy0 = (dy as f32 * full_h_f / dst_h_f).floor() as u32;
        let sy1 = (((dy + 1) as f32 * full_h_f / dst_h_f).ceil() as u32)
            .min(full.height)
            .max(sy0 + 1);
        let sy_span = (sy1 - sy0) as usize;
        let out_row = &mut pixels[dy as usize * dst_row_bytes..(dy as usize + 1) * dst_row_bytes];

        for (&(sx0, sx1), out_px) in x_spans.iter().zip(out_row.chunks_exact_mut(4)) {
            let sx_span = sx1 - sx0;
            let count = sy_span * sx_span;
            let x_byte_off = sx0 * 4;
            let span_bytes = sx_span * 4;

            if count <= 65_536 {
                let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
                for sy in sy0 as usize..sy1 as usize {
                    let start = sy * row_bytes + x_byte_off;
                    for px in full.pixels[start..start + span_bytes].chunks_exact(4) {
                        r += px[0] as u32;
                        g += px[1] as u32;
                        b += px[2] as u32;
                        a += px[3] as u32;
                    }
                }
                let n = count as u32;
                out_px[0] = (r / n) as u8;
                out_px[1] = (g / n) as u8;
                out_px[2] = (b / n) as u8;
                out_px[3] = (a / n) as u8;
            } else {
                let (mut r, mut g, mut b, mut a) = (0u64, 0u64, 0u64, 0u64);
                for sy in sy0 as usize..sy1 as usize {
                    let start = sy * row_bytes + x_byte_off;
                    for px in full.pixels[start..start + span_bytes].chunks_exact(4) {
                        r += px[0] as u64;
                        g += px[1] as u64;
                        b += px[2] as u64;
                        a += px[3] as u64;
                    }
                }
                let n = count as u64;
                out_px[0] = (r / n) as u8;
                out_px[1] = (g / n) as u8;
                out_px[2] = (b / n) as u8;
                out_px[3] = (a / n) as u8;
            }
        }
    }
    DecodedRgba {
        width: dst_w,
        height: dst_h,
        pixels,
    }
}

fn decode_cropped_flattened(path: &Path, crop: Crop, bg: Rgb) -> Result<DecodedRgba, String> {
    decode_cropped_rgba(path, crop, bg, false)
}

/// Decodes `crop` from `path`. When `preserve_rgba_alpha` is true (transparent RGBA floor props
/// `dnd.png` / `music.png`), alpha pixels are preserved verbatim without flattening transparent
/// edges onto opaque `bg`.
pub(crate) fn decode_cropped_rgba(
    path: &Path,
    crop: Crop,
    bg: Rgb,
    preserve_rgba_alpha: bool,
) -> Result<DecodedRgba, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut data = vec![0u8; reader.output_buffer_size().ok_or("png too large")?];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if crop.x1 > info.width || crop.y1 > info.height {
        return Err(format!("{}: crop exceeds image bounds", path.display()));
    }
    let channels = info.color_type.samples();
    let has_alpha = channels == 4 || channels == 2;
    let w = crop.width();
    let h = crop.height();
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let row = &data[(crop.y0 + y) as usize * info.line_size..];
        for x in 0..w {
            let p = &row[(crop.x0 + x) as usize * channels..];
            let a = match channels {
                4 => p[3],
                2 => p[1],
                _ => 255,
            };
            let mut px = [
                p[0],
                if channels >= 3 { p[1] } else { p[0] },
                if channels >= 3 { p[2] } else { p[0] },
                a,
            ];
            if !(preserve_rgba_alpha && has_alpha) && a == 255 {
                character::flatten(&mut px, bg, PLATE_TOLERANCE);
            }
            let dst = ((y * w + x) * 4) as usize;
            pixels[dst..dst + 4].copy_from_slice(&px);
        }
    }
    Ok(DecodedRgba {
        width: w,
        height: h,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_solid_png(path: &Path, width: u32, height: u32, bg: [u8; 3], accent: [u8; 3]) {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let in_figure =
                    x >= width / 4 && x < width * 3 / 4 && y >= height / 8 && y < height * 7 / 8;
                let c = if in_figure { accent } else { bg };
                let off = ((y * width + x) * 4) as usize;
                pixels[off] = c[0];
                pixels[off + 1] = c[1];
                pixels[off + 2] = c[2];
                pixels[off + 3] = 255;
            }
        }
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&pixels).unwrap();
    }

    pub(crate) fn create_temp_family_pack(root: &Path, id: &str, bg_hex: &str, bg_rgb: [u8; 3]) {
        let dir = root.join(id);
        let poses = dir.join("poses");
        std::fs::create_dir_all(&poses).unwrap();
        let toml = format!(
            r##"format = 1
id = "{id}"
name = "Family Member"
license = "CC0-1.0"
authors = ["Quack Test"]
languages = ["en"]
wake_word = "Hey Quack"
crop = [64, 0, 448, 512]
mouth = [200, 120, 300, 180]

[colors]
background = "{bg_hex}"
idle = "#d4ab63"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Say Hey Quack"
listening = "Listening…"
thinking = "Thinking…"
error = "Didn't catch that"
offline = "Offline"
"##
        );
        std::fs::write(dir.join("character.toml"), toml).unwrap();
        for name in ["idle", "listening", "thinking", "speaking", "error"] {
            write_solid_png(
                &poses.join(format!("{name}.png")),
                512,
                512,
                bg_rgb,
                [212, 171, 99],
            );
        }
    }

    #[test]
    fn quiet_clock_defers_warm_hydration_until_needed() {
        let root = std::env::temp_dir().join(format!("quack-char-clock-idle-{}", std::process::id()));
        create_temp_family_pack(&root, "family-member", "#000000", [0, 0, 0]);
        let prepared = headless_screen();
        let screen = &prepared.screen;
        let mut switcher = CharacterSwitcher::new(vec![root.clone()]).unwrap();
        let id = "family-member";
        switcher.request_switch(screen, id, "en").unwrap();
        switcher.wait_and_apply(screen, State::Idle, Duration::from_secs(3)).unwrap();
        switcher.evict_active(screen);

        switcher.request_switch_with_warm_hydration(screen, id, "en", false).unwrap();
        assert!(switcher.is_ready_for(id));
        assert!(!switcher.is_fully_hydrated());
        assert!(switcher.hydrating_gen.is_none());

        switcher.request_switch(screen, id, "en").unwrap();
        switcher.wait_and_apply(screen, State::Listening, Duration::from_secs(3)).unwrap();
        assert!(switcher.is_fully_hydrated());
        assert!(switcher.has_pose(State::Listening));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn superseded_hydration_yields_before_the_next_pose() {
        let root = std::env::temp_dir().join(format!("quack-char-yield-{}", std::process::id()));
        create_temp_family_pack(&root, "family-member", "#000000", [0, 0, 0]);
        let dir = root.join("family-member");
        let character = character::load(&dir).unwrap();
        std::fs::remove_file(dir.join("poses/thinking.png")).unwrap();

        // Let the first secondary pose decode, then enqueue the next switch.
        // Hydration must yield before touching the now-missing second pose.
        let mut assets_started = 0;
        let result = decode_character_secondary(&character, &dir, None, || {
            assets_started += 1;
            assets_started > 1
        });
        assert!(matches!(result, Ok(None)));
        assert_eq!(assets_started, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovers_alfred_and_family_pack_and_ignores_broken_dirs() {
        let workspace_chars = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../characters");
        let tmp = std::env::temp_dir().join(format!("quack-char-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("broken-pack")).unwrap();
        std::fs::write(tmp.join("broken-pack/character.toml"), "invalid = true").unwrap();
        create_temp_family_pack(&tmp, "family-member", "#000000", [0, 0, 0]);

        let packs = discover_packs(&[workspace_chars.clone(), tmp.clone()]);
        assert!(
            packs
                .iter()
                .any(|p| p.id == "alfred" && p.background == Rgb(0x03, 0x05, 0x0d))
        );
        assert!(
            packs
                .iter()
                .any(|p| p.id == "family-member" && p.background == Rgb(0, 0, 0))
        );
        assert!(!packs.iter().any(|p| p.id == "broken-pack"));

        let single = discover_character_packs(&tmp);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, "family-member");
        assert_eq!(single[0].background, Rgb(0, 0, 0));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn headless_screen() -> crate::ui::renderer::Prepared<crate::ui::sw::CompanionWindow> {
        crate::ui::renderer::prepare_fb(crate::ui::renderer::Kind::Headless, Path::new(""), 0)
            .expect("headless fb prepares")
    }

    /// Regression: `QuackUiDriver::project` re-requests the target every 250 ms while the stage
    /// shows something else. With a decode slower than 250 ms (cold cache on Unit 01), every
    /// re-request used to bump the generation, so each finished decode was discarded as stale and
    /// the character never landed (live-lock). Now re-requests of the in-flight id are no-ops.
    #[test]
    fn slow_decode_starvation_generation_bumps_once_and_frame_lands() {
        let prepared = headless_screen();
        let screen = &prepared.screen;
        let tmp = std::env::temp_dir().join(format!("quack-char-starve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        create_temp_family_pack(&tmp, "slow-pack", "#000000", [0, 0, 0]);

        let mut sw = CharacterSwitcher::new(vec![tmp.clone()]).unwrap();
        sw.set_simulated_decode_delay(Duration::from_millis(400));
        assert!(!sw.is_ready());

        let target = "slow-pack";
        sw.request_switch(screen, target, "en").unwrap();
        assert!(!sw.is_ready());

        // Model the 250 ms projection interval. Re-request before polling, so scheduler
        // delays cannot make the test skip the repeated request while the result is pending.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut landed = None;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            assert!(!sw.is_ready(), "clock must wait for the decoded frame");
            sw.request_switch(screen, target, "en").unwrap();
            assert_eq!(sw.in_flight_id.as_deref(), Some(target));
            assert_eq!(
                sw.generation, 1,
                "repeated requests cannot queue another decode"
            );
            if let Some(result) = sw.poll(screen, State::Idle) {
                landed = Some(result);
                break;
            }
        }
        assert_eq!(landed, Some(Ok(target.to_string())));
        assert_eq!(sw.generation, 1);
        assert_eq!(sw.in_flight_id.as_deref(), None);
        assert!(sw.is_ready());
        assert!(sw.is_ready_for(target));
        assert!(sw.active_decoded_bytes() > 0);

        // Steady state: further projections are pure no-ops.
        for _ in 0..3 {
            assert_eq!(sw.request_switch(screen, target, "en"), Ok(()));
        }
        assert_eq!(sw.generation, 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Switching back to the active Pack, or switching characters off, while another Pack is still
    /// decoding cancels that decode: its late result never pops onto the stage.
    #[test]
    fn switch_back_and_evict_cancel_in_flight_decode() {
        let prepared = headless_screen();
        let screen = &prepared.screen;
        let tmp = std::env::temp_dir().join(format!("quack-char-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        create_temp_family_pack(&tmp, "first", "#000000", [0, 0, 0]);
        create_temp_family_pack(&tmp, "second", "#03050d", [3, 5, 13]);

        let mut sw = CharacterSwitcher::new(vec![tmp.clone()]).unwrap();
        sw.request_switch(screen, "first", "en").unwrap();
        assert_eq!(
            sw.wait_and_apply(screen, State::Idle, Duration::from_secs(5)),
            Ok("first".to_string())
        );
        sw.finish_transition(screen);
        assert!(sw.is_ready_for("first"));

        // Start a slow decode of "second", then switch straight back to "first".
        sw.set_simulated_decode_delay(Duration::from_millis(300));
        assert_eq!(sw.request_switch(screen, "second", "en"), Ok(()));
        assert_eq!(sw.in_flight_id.as_deref(), Some("second"));
        assert!(sw.is_ready_for("first"));
        assert_eq!(sw.request_switch(screen, "first", "en"), Ok(()));
        assert_eq!(sw.in_flight_id.as_deref(), None);
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            assert_eq!(
                sw.poll(screen, State::Idle),
                None,
                "cancelled decode must not land"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sw.active_id(), Some("first"));
        assert!(sw.is_ready_for("first"));

        // Characters toggled off mid-decode: nothing comes back.
        assert_eq!(sw.request_switch(screen, "second", "en"), Ok(()));
        sw.evict_active(screen);
        assert!(!sw.is_ready());
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            assert_eq!(sw.poll(screen, State::Idle), None);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sw.active_id(), None);
        assert_eq!(sw.active_decoded_bytes(), 0);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn warm_idle_cache_restores_under_16ms_and_hydrates_sleeping() {
        let prepared = headless_screen();
        let screen = &prepared.screen;
        let tmp = std::env::temp_dir().join(format!("quack-char-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        create_temp_family_pack(&tmp, "warm-pack", "#000000", [0, 0, 0]);

        let mut sw = CharacterSwitcher::new(vec![tmp.clone()]).unwrap();
        sw.request_switch(screen, "warm-pack", "en").unwrap();
        assert_eq!(
            sw.wait_and_apply(screen, State::Idle, Duration::from_secs(5)),
            Ok("warm-pack".to_string())
        );
        assert!(sw.is_ready_for("warm-pack"));
        assert!(sw.is_fully_hydrated());
        assert!(sw.has_pose(State::Sleeping));
        let full_bytes = sw.active_decoded_bytes();

        // Hide character: drops secondary poses/props (>70% RAM freed) while retaining warm Idle.
        sw.evict_active(screen);
        assert!(!sw.is_ready());
        assert_eq!(sw.active_decoded_bytes(), 0);
        assert!(sw.warm_cache_bytes() > 0 && sw.warm_cache_bytes() < full_bytes / 2);

        // Re-show character: instant <16 ms warm hit with zero disk I/O.
        let t0 = Instant::now();
        sw.request_switch(screen, "warm-pack", "en").unwrap();
        let elapsed = t0.elapsed();
        assert!(sw.is_ready_for("warm-pack"));
        assert!(
            elapsed < Duration::from_millis(16),
            "warm restore took {elapsed:?}"
        );

        // Phase 2 hydrates Sleeping asynchronously.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sw.is_fully_hydrated() && Instant::now() < deadline {
            sw.poll(screen, State::Idle);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sw.is_fully_hydrated());
        assert!(sw.has_pose(State::Sleeping));
        sw.set_sleeping(screen, true);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn voice_rig_player_animates_speaking_and_stops_on_sleep_or_still() {
        let prepared = headless_screen();
        let screen = &prepared.screen;
        let tmp = std::env::temp_dir().join(format!("quack-char-rig-voice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        create_temp_family_pack(&tmp, "rigged-hero", "#000000", [0, 0, 0]);
        let pack_dir = tmp.join("rigged-hero");
        std::fs::create_dir_all(pack_dir.join("rig")).unwrap();
        write_solid_png(&pack_dir.join("rig/body.png"), 64, 96, [0, 0, 0], [212, 171, 99]);
        let rig_json = serde_json::json!({
            "version": 1,
            "id": "rigged-hero",
            "archetype": "adult",
            "canvas": [128, 192],
            "content_box": [16.0, 16.0, 112.0, 184.0],
            "parts": {
                "body": { "file": "rig/body.png", "rect": [32.0, 48.0, 64.0, 96.0] }
            },
            "bones": [
                { "id": "torso", "parent": null, "pivot": [64.0, 144.0], "z": 10, "part": "body" }
            ],
            "clips": {
                "idle": { "fps_cap": 30, "duration": 4.0, "tracks": {} },
                "speaking": {
                    "fps_cap": 30,
                    "duration": 2.0,
                    "tracks": {
                        "torso": { "dy_amp": 8.0, "dy_hz": 1.0, "audio_dy": -4.0 }
                    }
                },
                "sleep": { "fps_cap": 0, "duration": 4.0, "tracks": {} }
            }
        });
        std::fs::write(
            pack_dir.join("rig.json"),
            serde_json::to_vec(&rig_json).unwrap(),
        )
        .unwrap();

        let mut sw = CharacterSwitcher::new(vec![tmp.clone()]).unwrap();
        let meta = sw.packs().iter().find(|p| p.id == "rigged-hero").unwrap();
        assert!(meta.has_rig && meta.has_animations);

        sw.request_switch(screen, "rigged-hero", "en").unwrap();
        sw.wait_and_apply(screen, State::Idle, Duration::from_secs(5)).unwrap();
        sw.finish_transition(screen);
        let original_idle_size = sw.active.as_ref().unwrap().poses[&State::Idle].size();

        // Drive Voice Speaking off-UI-thread until at least one rig frame lands.
        let mut landed = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if sw.tick_voice_rig(screen, State::Speaking, false, 0.5) {
                landed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(landed, "rig voice worker should render and apply a Speaking frame");
        assert_eq!(
            sw.active.as_ref().unwrap().poses[&State::Idle].size(),
            original_idle_size
        );

        // Returning to Sleeping or still=true stops immediately (0 fps).
        assert!(!sw.tick_voice_rig(screen, State::Sleeping, false, 0.0));
        assert!(!sw.rig_player.as_ref().unwrap().is_playing());
        assert!(!sw.tick_voice_rig(screen, State::Speaking, true, 0.5));
        assert!(!sw.rig_player.as_ref().unwrap().is_playing());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn downscale_box_reference(full: &DecodedRgba, max_w: u32, max_h: u32) -> DecodedRgba {
        let scale = (max_w as f32 / full.width as f32)
            .min(max_h as f32 / full.height as f32)
            .min(1.0);
        let dst_w = ((full.width as f32 * scale).round() as u32).max(1);
        let dst_h = ((full.height as f32 * scale).round() as u32).max(1);

        let mut pixels = vec![0u8; (dst_w * dst_h * 4) as usize];
        for dy in 0..dst_h {
            let sy0 = (dy as f32 * full.height as f32 / dst_h as f32).floor() as u32;
            let sy1 = (((dy + 1) as f32 * full.height as f32 / dst_h as f32).ceil() as u32)
                .min(full.height)
                .max(sy0 + 1);
            for dx in 0..dst_w {
                let sx0 = (dx as f32 * full.width as f32 / dst_w as f32).floor() as u32;
                let sx1 = (((dx + 1) as f32 * full.width as f32 / dst_w as f32).ceil() as u32)
                    .min(full.width)
                    .max(sx0 + 1);
                let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
                for sy in sy0..sy1 {
                    let row = (sy * full.width) as usize;
                    for sx in sx0..sx1 {
                        let off = (row + sx as usize) * 4;
                        r += full.pixels[off] as u64;
                        g += full.pixels[off + 1] as u64;
                        b += full.pixels[off + 2] as u64;
                        a += full.pixels[off + 3] as u64;
                        n += 1;
                    }
                }
                let out = ((dy * dst_w + dx) * 4) as usize;
                pixels[out] = (r / n) as u8;
                pixels[out + 1] = (g / n) as u8;
                pixels[out + 2] = (b / n) as u8;
                pixels[out + 3] = (a / n) as u8;
            }
        }
        DecodedRgba {
            width: dst_w,
            height: dst_h,
            pixels,
        }
    }

    #[test]
    fn downscale_box_matches_reference_byte_for_byte() {
        for (src_w, src_h, max_w, max_h) in [(1024, 1024, 356, 356), (1000, 777, 240, 186)] {
            let mut pixels = vec![0u8; (src_w * src_h * 4) as usize];
            for (i, byte) in pixels.iter_mut().enumerate() {
                *byte = ((i.wrapping_mul(73) ^ (i >> 5)) & 0xFF) as u8;
            }
            let src = DecodedRgba {
                width: src_w,
                height: src_h,
                pixels,
            };
            let fast = downscale_box(&src, max_w, max_h);
            let expected = downscale_box_reference(&src, max_w, max_h);
            assert_eq!(fast.width, expected.width);
            assert_eq!(fast.height, expected.height);
            assert_eq!(fast.pixels, expected.pixels);
        }
    }
}
