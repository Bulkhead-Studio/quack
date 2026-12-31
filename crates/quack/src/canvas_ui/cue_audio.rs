// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Serialized, fenced Canvas game audio: UI earcons plus real installed Sound Pack clues
//! (`sound:<canonical_id>`). Pure `std` scheduling rules so they run without a mixer or device;
//! `canvas_ui.rs` binds them to `audio::Player`, the pack index and off-thread decoding.
//! INVARIANT: one cue at a time in FIFO order; a clue plays only for the stage on screen, after
//! the host's turn, never for a closed/parked/replaced session; a missing recording is reported
//! as unavailable and is never replaced by a tone.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// UI feedback earcons accepted from the Canvas service (`validate_audio_cue`).
pub(crate) const EARCONS: [&str; 8] = [
    "tap", "correct", "wrong", "flip", "cheer", "win", "tick", "whoosh",
];
pub(crate) const MAX_PENDING: usize = 16;
pub(crate) const MAX_PENDING_CLUES: usize = 4;
pub(crate) const MAX_INFLIGHT_DECODES: usize = 2;
pub(crate) const CACHED_CLIPS: usize = 6;
const MAX_SLOTS: usize = 2 * CACHED_CLIPS;
pub(crate) const DECODE_TIMEOUT: Duration = Duration::from_secs(4);
/// Host silence required before a clue starts, so it lands after the spoken prompt.
pub(crate) const HOST_QUIET_GAP: Duration = Duration::from_millis(300);
/// A clue that cannot start (stage never shown, host never quiet) is reported and dropped.
pub(crate) const CLUE_MAX_WAIT: Duration = Duration::from_secs(30);
/// Host speech that interrupts a clue replays it after the turn, at most this many times.
pub(crate) const CLUE_MAX_RESTARTS: u8 = 2;
/// Same hard cap as Sound Pack presentations.
pub(crate) const CLUE_MAX_DURATION: Duration = Duration::from_millis(6_000);

/// Cache by subject and take. A late decode for an older game may finish
/// after the next game has already requested a different recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clue {
    pub id: String,
    /// Position in the subject's shuffled recordings. Other games use manifest order.
    pub quiz_take: Option<usize>,
}

impl From<&str> for Clue {
    fn from(id: &str) -> Self {
        Self {
            id: id.into(),
            quiz_take: None,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum TakeMode {
    First,
    Next,
    Replay,
}

/// The picture gallery and the recording list advance independently. Seeing
/// an option on a board never advances its recordings.
#[derive(Default)]
pub(super) struct QuizPositions(VecDeque<(String, usize)>);

impl QuizPositions {
    pub(super) fn position(&mut self, id: &str, replay: bool) -> usize {
        let previous = self
            .0
            .iter()
            .position(|(key, _)| key == id)
            .and_then(|i| self.0.remove(i));
        let position = previous.map_or(0, |(_, i)| i.wrapping_add(usize::from(!replay)));
        self.0.push_front((id.to_owned(), position));
        self.0.truncate(500); // The library query limit.
        position
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cue {
    Earcon(&'static str),
    Clue(Clue),
}

impl Cue {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Cue::Earcon(_) => "earcon",
            Cue::Clue(_) => "clue",
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Cue::Earcon(name) => name,
            Cue::Clue(clue) => &clue.id,
        }
    }
}

/// Parses a service cue. `sound:` ids follow `quack_agent::canvas_templates::is_safe_slug(_, 64)`.
pub(crate) fn parse_cue(raw: &str) -> Option<Cue> {
    let trimmed = raw.trim();
    if let Some(earcon) = EARCONS.iter().find(|e| **e == trimmed) {
        return Some(Cue::Earcon(earcon));
    }
    if quack_agent::canvas_templates::musical_clue(trimmed).is_some() {
        return Some(Cue::Clue(trimmed.into()));
    }
    let id = trimmed.strip_prefix("sound:")?;
    let safe = !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    safe.then(|| Cue::Clue(id.into()))
}

/// The question/card/scene a cue belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StageKey {
    pub session: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CueEvent {
    Rejected(String),
    Started {
        cue: Cue,
        stage: StageKey,
        restart: u8,
    },
    Coalesced {
        id: String,
    },
    Superseded {
        id: String,
        reason: &'static str,
    },
    Unavailable {
        id: String,
        stage: StageKey,
        reason: String,
    },
    Expired {
        id: String,
        stage: StageKey,
    },
    Preempted {
        id: String,
        requeued: bool,
    },
    Overflow {
        cue: Cue,
    },
    Cancelled {
        pending: usize,
        stopped: bool,
    },
}

/// Mixer and decoder seam. Every call must return at once.
pub(crate) trait CueSink<C> {
    type Source: Copy + Eq + std::fmt::Debug;
    fn play_earcon(&mut self, earcon: &'static str) -> Self::Source;
    fn play_clip(&mut self, clip: &C) -> Self::Source;
    fn is_active(&self, source: Self::Source) -> bool;
    fn stop(&mut self, source: Self::Source);
    /// Start decoding off-thread; report through [`CueQueue::complete_decode`].
    fn request_decode(&mut self, clue: &Clue);
}

struct Pending {
    cue: Cue,
    stage: StageKey,
    since: Instant,
    restarts: u8,
}

struct Active<S> {
    source: S,
    cue: Cue,
    stage: StageKey,
    restarts: u8,
}

enum Slot<C> {
    Decoding(Instant),
    Ready(C),
    Unavailable(String),
}

pub(crate) struct CueQueue<C, S> {
    pending: VecDeque<Pending>,
    active: Option<Active<S>>,
    /// Decode results by subject and take, least recently used first.
    slots: VecDeque<(Clue, Slot<C>)>,
    pub take_mode: TakeMode,
    quiz_takes: QuizPositions,
    stage: Option<StageKey>,
    quiet_since: Option<Instant>,
}

impl<C, S: Copy + Eq + std::fmt::Debug> CueQueue<C, S> {
    pub(crate) fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            active: None,
            slots: VecDeque::new(),
            take_mode: TakeMode::First,
            quiz_takes: QuizPositions::default(),
            stage: None,
            quiet_since: None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.active.is_some() || !self.pending.is_empty()
    }

    pub(crate) fn is_clue_playing(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| matches!(a.cue, Cue::Clue(_)))
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn inflight_decodes(&self) -> usize {
        self.slots
            .iter()
            .filter(|(_, s)| matches!(s, Slot::Decoding(_)))
            .count()
    }

    pub(crate) fn cached_clips(&self) -> usize {
        self.slots
            .iter()
            .filter(|(_, s)| matches!(s, Slot::Ready(_)))
            .count()
    }

    /// Fence to the live stage (`None` = closed, parked or asleep): a new session cancels
    /// everything; a new question drops the previous question's clues but keeps earcons.
    pub(crate) fn sync_stage<K: CueSink<C, Source = S>>(
        &mut self,
        stage: Option<StageKey>,
        sink: &mut K,
        events: &mut Vec<CueEvent>,
    ) {
        let same_session =
            matches!((self.stage, stage), (Some(a), Some(b)) if a.session == b.session);
        if !same_session {
            let pending = self.pending.len();
            self.pending.clear();
            let stopped = self.active.take().map(|a| sink.stop(a.source)).is_some();
            if pending > 0 || stopped {
                events.push(CueEvent::Cancelled { pending, stopped });
            }
        } else if let Some(now) = stage {
            self.pending.retain(|p| {
                let stale = matches!(p.cue, Cue::Clue(_)) && p.stage != now;
                if stale {
                    events.push(CueEvent::Superseded {
                        id: p.cue.name().to_string(),
                        reason: "stage_changed",
                    });
                }
                !stale
            });
            if let Some(a) = self.active.as_ref()
                && matches!(a.cue, Cue::Clue(_))
                && a.stage != now
            {
                let a = self.active.take().expect("checked above");
                sink.stop(a.source);
                events.push(CueEvent::Superseded {
                    id: a.cue.name().to_string(),
                    reason: "stage_changed",
                });
            }
        }
        self.stage = stage;
    }

    /// Queue a raw service cue for the current stage.
    pub(crate) fn enqueue(&mut self, raw: &str, now: Instant, events: &mut Vec<CueEvent>) {
        let Some(cue) = parse_cue(raw) else {
            events.push(CueEvent::Rejected(raw.trim().chars().take(80).collect()));
            return;
        };
        self.enqueue_cue(cue, now, events);
    }

    fn enqueue_cue(&mut self, mut cue: Cue, now: Instant, events: &mut Vec<CueEvent>) {
        let Some(stage) = self.stage else {
            events.push(CueEvent::Cancelled {
                pending: 1,
                stopped: false,
            });
            return;
        };
        if let Cue::Clue(clue) = &mut cue {
            let same = |c: &Cue, s: StageKey| {
                s == stage && matches!(c, Cue::Clue(other) if other.id == clue.id)
            };
            if self.active.as_ref().is_some_and(|a| same(&a.cue, a.stage))
                || self.pending.iter().any(|p| same(&p.cue, p.stage))
            {
                events.push(CueEvent::Coalesced {
                    id: clue.id.clone(),
                });
                return;
            }
            // Quiz replays have a new stage revision. Advance only on a fresh
            // question, keeping memory pairs and story cues on the first take.
            if self.take_mode != TakeMode::First && !clue.id.starts_with("notes:") {
                clue.quiz_take = Some(
                    self.quiz_takes
                        .position(&clue.id, self.take_mode == TakeMode::Replay),
                );
            }
            let clues = self
                .pending
                .iter()
                .filter(|p| matches!(p.cue, Cue::Clue(_)))
                .count();
            if clues >= MAX_PENDING_CLUES
                && let Some(pos) = self
                    .pending
                    .iter()
                    .position(|p| matches!(p.cue, Cue::Clue(_)))
            {
                let old = self.pending.remove(pos).expect("position is in range");
                events.push(CueEvent::Superseded {
                    id: old.cue.name().to_string(),
                    reason: "clue_backlog",
                });
            }
        }
        if self.pending.len() >= MAX_PENDING {
            match self
                .pending
                .iter()
                .position(|p| matches!(p.cue, Cue::Earcon(_)))
            {
                Some(pos) => {
                    let old = self.pending.remove(pos).expect("position is in range");
                    events.push(CueEvent::Overflow { cue: old.cue });
                }
                None => {
                    events.push(CueEvent::Overflow { cue });
                    return;
                }
            }
        }
        self.pending.push_back(Pending {
            cue,
            stage,
            since: now,
            restarts: 0,
        });
    }

    /// Store an off-thread decode result (late results still serve a later replay).
    pub(crate) fn complete_decode(&mut self, key: impl Into<Clue>, result: Result<C, String>) {
        let key = key.into();
        self.slots.retain(|(slot_key, _)| *slot_key != key);
        let slot = match result {
            Ok(clip) => Slot::Ready(clip),
            Err(reason) => Slot::Unavailable(reason),
        };
        self.slots.push_back((key, slot));
        self.evict();
    }

    /// Forget settled results after the installed library changed.
    pub(crate) fn invalidate_library(&mut self) {
        self.slots.retain(|(_, s)| matches!(s, Slot::Decoding(_)));
    }

    fn evict(&mut self) {
        loop {
            let over_ready = self.cached_clips() > CACHED_CLIPS;
            if !over_ready && self.slots.len() <= MAX_SLOTS {
                return;
            }
            let pending = &self.pending;
            let victim = self.slots.iter().position(|(id, slot)| {
                let wanted = pending
                    .iter()
                    .any(|p| matches!(&p.cue, Cue::Clue(key) if key == id));
                !wanted
                    && match slot {
                        Slot::Decoding(_) => false,
                        Slot::Ready(_) => true,
                        Slot::Unavailable(_) => !over_ready,
                    }
            });
            match victim {
                Some(pos) => {
                    self.slots.remove(pos);
                }
                None => return,
            }
        }
    }

    fn slot_index(&self, id: &Clue) -> Option<usize> {
        self.slots.iter().position(|(slot_id, _)| slot_id == id)
    }

    /// Advance playback. `host_turn` is true while Quack thinks or speaks (or an alarm rings).
    /// `rendered` is the stage currently projected on screen.
    pub(crate) fn tick<K: CueSink<C, Source = S>>(
        &mut self,
        now: Instant,
        host_turn: bool,
        rendered: Option<StageKey>,
        sink: &mut K,
        events: &mut Vec<CueEvent>,
    ) {
        if let Some(active) = self.active.as_ref() {
            if !sink.is_active(active.source) {
                self.active = None;
            } else if host_turn && matches!(active.cue, Cue::Clue(_)) {
                let active = self.active.take().expect("checked above");
                sink.stop(active.source);
                let requeued = active.restarts < CLUE_MAX_RESTARTS;
                events.push(CueEvent::Preempted {
                    id: active.cue.name().to_string(),
                    requeued,
                });
                if requeued {
                    self.pending.push_front(Pending {
                        cue: active.cue,
                        stage: active.stage,
                        since: now,
                        restarts: active.restarts + 1,
                    });
                }
            }
        }
        if host_turn {
            self.quiet_since = None;
        } else {
            self.quiet_since.get_or_insert(now);
        }

        for (_, slot) in self.slots.iter_mut() {
            if let Slot::Decoding(since) = slot
                && now.duration_since(*since) >= DECODE_TIMEOUT
            {
                *slot = Slot::Unavailable("decode_timeout".into());
            }
        }
        let mut inflight = self.inflight_decodes();
        let wanted: Vec<Clue> = self
            .pending
            .iter()
            .filter_map(|p| match &p.cue {
                Cue::Clue(id) => Some(id.clone()),
                Cue::Earcon(_) => None,
            })
            .collect();
        for id in wanted {
            if inflight >= MAX_INFLIGHT_DECODES {
                break;
            }
            if self.slot_index(&id).is_none() {
                sink.request_decode(&id);
                self.slots.push_back((id, Slot::Decoding(now)));
                inflight += 1;
            }
        }

        if self.active.is_some() {
            return;
        }
        let quiet_for = self
            .quiet_since
            .map_or(Duration::ZERO, |q| now.duration_since(q));
        while let Some(head) = self.pending.front() {
            let stage = head.stage;
            let restarts = head.restarts;
            match &head.cue {
                Cue::Earcon(earcon) => {
                    let source = sink.play_earcon(*earcon);
                    let cue = self.pending.pop_front().expect("head exists").cue;
                    events.push(CueEvent::Started {
                        cue: cue.clone(),
                        stage,
                        restart: 0,
                    });
                    self.active = Some(Active {
                        source,
                        cue,
                        stage,
                        restarts,
                    });
                    return;
                }
                Cue::Clue(key) => {
                    let id = key.id.clone();
                    let waited = now.duration_since(head.since);
                    let index = self.slot_index(key);
                    match index.map(|i| &self.slots[i].1) {
                        Some(Slot::Unavailable(reason)) => {
                            let reason = reason.clone();
                            self.pending.pop_front();
                            events.push(CueEvent::Unavailable { id, stage, reason });
                        }
                        Some(Slot::Ready(clip))
                            if !host_turn
                                && quiet_for >= HOST_QUIET_GAP
                                && rendered == Some(stage) =>
                        {
                            let source = sink.play_clip(clip);
                            let entry = self
                                .slots
                                .remove(index.expect("ready slot"))
                                .expect("in range");
                            self.slots.push_back(entry);
                            let cue = self.pending.pop_front().expect("head exists").cue;
                            events.push(CueEvent::Started {
                                cue: cue.clone(),
                                stage,
                                restart: restarts,
                            });
                            self.active = Some(Active {
                                source,
                                cue,
                                stage,
                                restarts,
                            });
                            return;
                        }
                        _ if waited >= CLUE_MAX_WAIT => {
                            self.pending.pop_front();
                            events.push(CueEvent::Expired { id, stage });
                        }
                        _ => return,
                    }
                }
            }
        }
    }
}

/// Installed take files from a pack manifest that exist on disk with a decodable extension.
pub(crate) fn installed_take_paths<'a>(takes: impl IntoIterator<Item = &'a str>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in takes {
        let path = PathBuf::from(raw);
        let decodable = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            ["wav", "ogg", "opus"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        });
        if !raw.is_empty() && decodable && path.is_file() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Keep decoder details local. They can contain file paths.
pub(crate) fn decode_first_take<C>(
    paths: &[PathBuf],
    mut decode: impl FnMut(&Path) -> Result<C, String>,
) -> Result<C, String> {
    if paths.is_empty() {
        return Err("no_installed_take".into());
    }
    for path in paths {
        match decode(path) {
            Ok(clip) => return Ok(clip),
            Err(_) => continue,
        }
    }
    Err("decode_failed".into())
}

/// Canonical pack directory, refused unless it sits inside the installed packs root.
pub(crate) fn contained_pack_dir(packs_root: &Path, local_path: &Path) -> Result<PathBuf, String> {
    let root = std::fs::canonicalize(packs_root).map_err(|_| "packs_root_missing".to_string())?;
    let dir = std::fs::canonicalize(local_path).map_err(|_| "not_installed".to_string())?;
    if dir == root || !dir.starts_with(&root) || !dir.is_dir() {
        return Err("outside_packs_root".into());
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[derive(Default)]
    struct FakeSink {
        next: u32,
        live: HashSet<u32>,
        log: Vec<String>,
        decodes: Vec<String>,
    }

    impl CueSink<&'static str> for FakeSink {
        type Source = u32;
        fn play_earcon(&mut self, earcon: &'static str) -> u32 {
            self.log.push(format!("earcon:{earcon}"));
            self.start()
        }
        fn play_clip(&mut self, clip: &&'static str) -> u32 {
            self.log.push(format!("clip:{clip}"));
            self.start()
        }
        fn is_active(&self, source: u32) -> bool {
            self.live.contains(&source)
        }
        fn stop(&mut self, source: u32) {
            self.log.push(format!("stop:{source}"));
            self.live.remove(&source);
        }
        fn request_decode(&mut self, clue: &Clue) {
            self.decodes.push(clue.id.clone());
        }
    }

    impl FakeSink {
        fn start(&mut self) -> u32 {
            self.next += 1;
            self.live.insert(self.next);
            self.next
        }
        fn finish_all(&mut self) {
            self.live.clear();
        }
    }

    type Q = CueQueue<&'static str, u32>;

    const S1: StageKey = StageKey {
        session: 1,
        revision: 0,
    };

    fn rig(stage: StageKey) -> (Q, FakeSink, Vec<CueEvent>, Instant) {
        let mut q = Q::new();
        let mut sink = FakeSink::default();
        let mut ev = Vec::new();
        q.sync_stage(Some(stage), &mut sink, &mut ev);
        (q, sink, ev, Instant::now())
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn parses_only_known_earcons_and_safe_canonical_ids() {
        assert_eq!(parse_cue(" correct "), Some(Cue::Earcon("correct")));
        assert!(parse_cue("@en/story").is_none());
        assert!(parse_cue("sound:@he/quiz").is_none());
        assert_eq!(
            parse_cue("sound:fire-truck_2"),
            Some(Cue::Clue("fire-truck_2".into()))
        );
        for bad in [
            "",
            "boom",
            "hint",
            "sound:",
            "sound:Duck",
            "sound:../duck",
            "sound:-x",
            "sound:a b",
        ] {
            assert_eq!(parse_cue(bad), None, "{bad:?} must be rejected");
        }
        assert_eq!(parse_cue(&format!("sound:{}", "a".repeat(65))), None);
    }

    #[test]
    fn feedback_then_clue_play_in_order_after_render_and_quiet_without_loss() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("correct", t0, &mut ev);
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log, ["earcon:correct"]);
        assert_eq!(sink.decodes, ["duck"]);
        q.complete_decode("duck", Ok("duck.wav"));
        q.tick(t0 + ms(100), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log.len(), 1, "clue must wait for the earcon to finish");
        sink.finish_all();
        q.tick(t0 + ms(200), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log.len(), 1, "clue waits for the host quiet gap");
        q.tick(t0 + ms(350), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log, ["earcon:correct", "clip:duck.wav"]);
        assert!(q.busy());
        sink.finish_all();
        q.tick(t0 + ms(400), false, Some(S1), &mut sink, &mut ev);
        assert!(!q.busy());
    }

    #[test]
    fn clue_waits_for_its_stage_on_screen_and_expires_visibly() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("sound:duck", t0, &mut ev);
        q.complete_decode("duck", Ok("duck.wav"));
        let old = StageKey {
            session: 1,
            revision: 7,
        };
        q.tick(t0 + ms(500), false, None, &mut sink, &mut ev);
        q.tick(t0 + ms(900), false, Some(old), &mut sink, &mut ev);
        assert!(sink.log.is_empty(), "no clue before its stage is rendered");
        q.tick(t0 + CLUE_MAX_WAIT, false, None, &mut sink, &mut ev);
        assert!(sink.log.is_empty());
        assert!(ev.contains(&CueEvent::Expired {
            id: "duck".into(),
            stage: S1
        }));
        assert!(!q.busy());
    }

    #[test]
    fn missing_recording_is_reported_not_faked_and_later_feedback_still_plays() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("sound:ghost", t0, &mut ev);
        q.enqueue("wrong", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        q.complete_decode("ghost", Err("not_installed".into()));
        q.tick(t0 + ms(10), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log, ["earcon:wrong"], "no tone stands in for the clue");
        assert!(ev.contains(&CueEvent::Unavailable {
            id: "ghost".into(),
            stage: S1,
            reason: "not_installed".into()
        }));
    }

    #[test]
    fn stalled_decode_times_out_as_unavailable() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("sound:slow", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        q.tick(t0 + DECODE_TIMEOUT, false, Some(S1), &mut sink, &mut ev);
        assert!(sink.log.is_empty());
        assert!(
            matches!(ev.last(), Some(CueEvent::Unavailable { reason, .. }) if reason == "decode_timeout")
        );
    }

    #[test]
    fn clue_serializes_after_host_turn_and_replays_when_interrupted() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("sound:duck", t0, &mut ev);
        q.complete_decode("duck", Ok("duck.wav"));
        q.tick(t0 + ms(400), true, Some(S1), &mut sink, &mut ev);
        q.tick(t0 + ms(2_000), true, Some(S1), &mut sink, &mut ev);
        assert!(sink.log.is_empty(), "never over the host prompt");
        q.tick(t0 + ms(2_100), false, Some(S1), &mut sink, &mut ev);
        q.tick(t0 + ms(2_450), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log, ["clip:duck.wav"]);
        for round in 1..=CLUE_MAX_RESTARTS + 1 {
            let at = t0 + ms(3_000 * u64::from(round));
            q.tick(at, true, Some(S1), &mut sink, &mut ev);
            q.tick(at + ms(10), false, Some(S1), &mut sink, &mut ev);
            q.tick(at + ms(400), false, Some(S1), &mut sink, &mut ev);
        }
        let plays = sink.log.iter().filter(|l| l.starts_with("clip:")).count();
        assert_eq!(plays, 1 + usize::from(CLUE_MAX_RESTARTS));
        assert!(ev.contains(&CueEvent::Preempted {
            id: "duck".into(),
            requeued: false
        }));
        assert!(!q.busy());
    }

    #[test]
    fn repeated_clue_requests_coalesce_while_pending_or_playing() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.complete_decode("duck", Ok("duck.wav"));
        for _ in 0..3 {
            q.enqueue("sound:duck", t0, &mut ev);
        }
        assert_eq!(q.pending_len(), 1);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        q.tick(t0 + ms(400), false, Some(S1), &mut sink, &mut ev);
        q.enqueue("sound:duck", t0 + ms(500), &mut ev);
        assert_eq!(q.pending_len(), 0, "replay while playing is one playback");
        sink.finish_all();
        q.tick(t0 + ms(5_000), false, Some(S1), &mut sink, &mut ev);
        q.enqueue("sound:duck", t0 + ms(5_000), &mut ev);
        q.tick(t0 + ms(5_010), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(
            sink.log,
            ["clip:duck.wav", "clip:duck.wav"],
            "Listen after it ended replays"
        );
    }

    #[test]
    fn quiz_rotates_take_on_a_new_question_and_keeps_it_across_replay_revisions() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        let first = Clue {
            id: "duck".into(),
            quiz_take: Some(0),
        };
        let second = Clue {
            quiz_take: Some(1),
            ..first.clone()
        };
        q.take_mode = TakeMode::Next;
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);

        // Play Again stays in the session. A late result for the first game
        // must never overwrite the second game's cached recording.
        let next = StageKey { revision: 1, ..S1 };
        q.sync_stage(Some(next), &mut sink, &mut ev);
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(next), &mut sink, &mut ev);
        assert_eq!(sink.decodes, ["duck", "duck"]);
        q.complete_decode(second, Ok("take2"));
        q.complete_decode(first, Ok("take1"));
        q.complete_decode("duck", Ok("manifest"));
        q.tick(t0 + ms(400), false, Some(next), &mut sink, &mut ev);

        for (revision, mode) in [(2, TakeMode::Replay), (3, TakeMode::First)] {
            let stage = StageKey { revision, ..S1 };
            let now = t0 + ms(revision * 500);
            q.sync_stage(Some(stage), &mut sink, &mut ev);
            q.take_mode = mode;
            q.enqueue("sound:duck", now, &mut ev);
            q.tick(now, false, Some(stage), &mut sink, &mut ev);
        }
        assert_eq!(
            sink.log,
            [
                "clip:take2",
                "stop:1",
                "clip:take2",
                "stop:2",
                "clip:manifest"
            ]
        );
        assert_eq!(sink.decodes.len(), 2);
    }

    #[test]
    fn notes_follow_the_same_revision_and_replay_rules_as_recorded_clues() {
        for old in ["notes:tap", "notes:flip", "notes:correct", "notes:win"] {
            let (mut q, mut sink, mut ev, t0) = rig(S1);
            q.enqueue(old, t0, &mut ev);
            q.tick(t0, false, Some(S1), &mut sink, &mut ev);
            let next = StageKey {
                revision: S1.revision + 1,
                ..S1
            };
            q.sync_stage(Some(next), &mut sink, &mut ev);
            assert!(!q.busy());
            q.enqueue("notes:flip", t0, &mut ev);
            q.enqueue("notes:flip", t0, &mut ev);
            q.tick(t0 + ms(10), false, Some(next), &mut sink, &mut ev);
            q.complete_decode("notes:flip", Ok("two"));
            q.tick(t0 + ms(400), false, Some(next), &mut sink, &mut ev);
            sink.finish_all();
            q.tick(t0 + ms(800), false, Some(next), &mut sink, &mut ev);
            assert_eq!(sink.log, ["clip:two"]);
            assert!(!q.busy());
        }
        assert!(parse_cue("notes:wrong").is_none());
    }

    #[test]
    fn new_question_supersedes_old_clue_but_keeps_feedback() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.complete_decode("duck", Ok("duck.wav"));
        q.complete_decode("cow", Ok("cow.wav"));
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        q.tick(t0 + ms(400), false, Some(S1), &mut sink, &mut ev);
        assert_eq!(sink.log, ["clip:duck.wav"]);
        let s2 = StageKey {
            session: 1,
            revision: 1,
        };
        q.sync_stage(Some(s2), &mut sink, &mut ev);
        q.enqueue("correct", t0 + ms(500), &mut ev);
        q.enqueue("sound:cow", t0 + ms(500), &mut ev);
        q.tick(t0 + ms(500), false, Some(s2), &mut sink, &mut ev);
        sink.finish_all();
        q.tick(t0 + ms(600), false, Some(s2), &mut sink, &mut ev);
        assert_eq!(
            sink.log,
            ["clip:duck.wav", "stop:1", "earcon:correct", "clip:cow.wav"]
        );
    }

    #[test]
    fn close_park_or_new_session_cancels_and_late_decodes_never_leak() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.enqueue("whoosh", t0, &mut ev);
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        q.sync_stage(None, &mut sink, &mut ev);
        assert!(ev.contains(&CueEvent::Cancelled {
            pending: 1,
            stopped: true
        }));
        q.enqueue("sound:duck", t0, &mut ev);
        assert!(!q.busy(), "nothing queues while closed");
        let s2 = StageKey {
            session: 2,
            revision: 0,
        };
        q.sync_stage(Some(s2), &mut sink, &mut ev);
        q.complete_decode("duck", Ok("duck.wav"));
        q.tick(t0 + ms(900), false, Some(s2), &mut sink, &mut ev);
        assert_eq!(sink.log, ["earcon:whoosh", "stop:1"]);
    }

    #[test]
    fn queue_decodes_and_cache_stay_bounded() {
        let (mut q, _, mut ev, t0) = rig(S1);
        for i in 0..40 {
            q.enqueue(if i % 2 == 0 { "tap" } else { "flip" }, t0, &mut ev);
        }
        assert_eq!(q.pending_len(), MAX_PENDING);
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        for id in ["a", "b", "c", "d", "e", "f"] {
            q.enqueue(&format!("sound:{id}"), t0, &mut ev);
        }
        assert_eq!(q.pending_len(), MAX_PENDING_CLUES);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        assert_eq!(q.inflight_decodes(), MAX_INFLIGHT_DECODES);
        assert_eq!(
            sink.decodes,
            ["c", "d"],
            "oldest surviving clues decode first"
        );
        for i in 0..20 {
            let id: &'static str = Box::leak(format!("x{i}").into_boxed_str());
            q.complete_decode(id, Ok(id));
        }
        assert_eq!(q.cached_clips(), CACHED_CLIPS);
    }

    #[test]
    fn library_change_forgets_unavailable_results() {
        let (mut q, mut sink, mut ev, t0) = rig(S1);
        q.complete_decode("duck", Err("not_installed".into()));
        q.invalidate_library();
        q.enqueue("sound:duck", t0, &mut ev);
        q.tick(t0, false, Some(S1), &mut sink, &mut ev);
        assert_eq!(
            sink.decodes,
            ["duck"],
            "a newly installed pack is decoded again"
        );
    }

    #[test]
    fn take_resolution_uses_real_installed_files_only() {
        let root = std::env::temp_dir().join(format!("quack-cue-audio-{}", std::process::id()));
        let pack = root.join("duck");
        std::fs::create_dir_all(&pack).unwrap();
        let wav = pack.join("take1.wav");
        let ogg = pack.join("take2.OGG");
        std::fs::write(&wav, b"RIFF").unwrap();
        std::fs::write(&ogg, b"OggS").unwrap();
        std::fs::write(pack.join("notes.txt"), b"x").unwrap();
        let missing = pack.join("gone.wav");
        let raw: Vec<String> = [&missing, &wav, &pack.join("notes.txt"), &ogg, &wav]
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let paths = installed_take_paths(raw.iter().map(String::as_str));
        assert_eq!(paths, [wav.clone(), ogg.clone()]);

        let picked = decode_first_take(&paths, |p| {
            if p == wav.as_path() {
                Err("corrupt".to_string())
            } else {
                Ok(p.to_path_buf())
            }
        });
        assert_eq!(picked.unwrap(), ogg);
        let err = decode_first_take(&paths, |_| Err::<(), _>("corrupt".to_string())).unwrap_err();
        assert_eq!(err, "decode_failed");
        assert_eq!(
            decode_first_take::<()>(&[], |_| Ok(())).unwrap_err(),
            "no_installed_take"
        );

        assert_eq!(
            contained_pack_dir(&root, &pack).unwrap(),
            std::fs::canonicalize(&pack).unwrap()
        );
        assert_eq!(
            contained_pack_dir(&root, &root).unwrap_err(),
            "outside_packs_root"
        );
        assert_eq!(
            contained_pack_dir(&pack, &root).unwrap_err(),
            "outside_packs_root"
        );
        assert_eq!(
            contained_pack_dir(&root, &root.join("nope")).unwrap_err(),
            "not_installed"
        );
        #[cfg(unix)]
        {
            let outside =
                std::env::temp_dir().join(format!("quack-cue-outside-{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            let link = root.join("escape");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert_eq!(
                contained_pack_dir(&root, &link).unwrap_err(),
                "outside_packs_root"
            );
            std::fs::remove_dir_all(&outside).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
