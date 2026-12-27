// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deterministic Stage-Led game pacing for `ChoiceQuiz`, `MemoryGrid`, and `SpotlightStory`.
//!
//! INVARIANT: `ChoiceQuiz` and `MemoryGrid` never push mid-round `VoiceInbox` prompts; on a
//! mid-round correct answer `ChoiceQuiz` plays `"correct"` immediately and holds a `1.1 s`
//! green celebration beat (`GameRevealState`) before dealing the next round and queueing its
//! sound clue. `SpotlightStory` stays Narrator-Led on chapter transitions while yielding floor
//! ownership cleanly at branch forks.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BUILTIN_DUCK_STORY_ID, BUILTIN_GUESS_SOUND_ID, CanvasSessionInner, GameTurn, MemoryCardSlot,
};
use crate::canvas_templates::{
    FastPackPayload, MemoryPair, deal_sound_quiz, extra_choice_hint, render_template_html,
    sound_opening,
};

/// Celebratory green reveal duration between a correct `ChoiceQuiz` answer and the next round's
/// deal/sound clue, preventing cause-and-effect collapse and toddler double-tap bleed.
pub const QUIZ_REVEAL_BEAT: Duration = Duration::from_millis(1_100);

/// Active green-highlight reveal state held briefly on `ChoiceQuiz` before dealing the next round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRevealState {
    pub choice_id: String,
    pub next_round_index: u32,
}

impl CanvasSessionInner {
    /// Advance a completed green reveal beat into the next round if `now >= reveal_until`.
    /// Returns `Some((session_id, round_id, ui_state, next_cue))` when a transition occurred.
    pub(super) fn advance_pending_reveal_locked(
        &mut self,
        now: Instant,
    ) -> Option<(u64, u64, Value, Option<String>)> {
        let due = self.reveal_until?;
        if now < due {
            return None;
        }
        self.commit_pending_reveal_locked()
    }

    /// Immediately commit any pending reveal beat (used on reveal timer expiry or explicit `next`).
    pub(super) fn commit_pending_reveal_locked(
        &mut self,
    ) -> Option<(u64, u64, Value, Option<String>)> {
        let reveal = self.snapshot.revealing.take()?;
        self.reveal_until = None;
        let s = &mut self.snapshot;
        s.round_index = reveal.next_round_index;
        s.feedback.clear();
        s.hint_shown = false;
        s.missed_choices.clear();
        s.round_id += 1;
        s.render_state = "loading".into();
        let next_cue = match s.payload.as_ref() {
            Some(FastPackPayload::ChoiceQuiz(q)) => q
                .rounds
                .get(s.round_index as usize)
                .and_then(|r| r.audio_cue.clone()),
            _ => None,
        };
        s.latest_ui_state = json!({
            "action": "round_ready",
            "round_index": s.round_index,
        });
        s.pending_sfx = next_cue.iter().cloned().collect();
        Some((s.session_id, s.round_id, s.latest_ui_state.clone(), next_cue))
    }

    pub(super) fn play_game(
        &mut self,
        mut game: FastPackPayload,
        cmd: &str,
        args: &Value,
        now: Instant,
    ) -> Result<GameTurn, String> {
        let s = &mut self.snapshot;
        let idx = s.round_index as usize;
        let mut cue = None;
        let mut prompt = None;
        let result = match (&mut game, cmd) {
            (_, "restart") => {
                match &mut game {
                    FastPackPayload::ChoiceQuiz(q) => {
                        if s.pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                            deal_sound_quiz(q, self.last_quiz_opening.as_ref());
                            self.last_quiz_opening = sound_opening(q);
                        }
                        cue = q.rounds.first().and_then(|r| r.audio_cue.clone());
                    }
                    FastPackPayload::MemoryGrid(m) => {
                        self.memory_deck =
                            build_memory_deck(&m.pairs, s.session_id.wrapping_add(s.round_id));
                    }
                    FastPackPayload::SpotlightStory(story) => {
                        cue = story
                            .scenes
                            .first()
                            .and_then(|scene| scene.audio_cue.clone());
                    }
                    FastPackPayload::Board(_) => unreachable!(),
                }
                if s.pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                    s.html = render_template_html(&game)?;
                    s.payload = Some(game);
                }
                self.reveal_until = None;
                s.revealing = None;
                s.missed_choices.clear();
                s.round_index = 0;
                s.score = 0;
                s.completed = false;
                s.feedback.clear();
                s.hint_shown = false;
                s.memory_matched.clear();
                s.memory_revealed.clear();
                s.memory_has_audio = false;
                cue.get_or_insert_with(|| "whoosh".into());
                json!({"status":"restarted"})
            }
            (_, "replay_sound") => {
                if s.revealing.is_some() {
                    return Ok(GameTurn {
                        result: json!({"status":"revealing","round_index":s.round_index}),
                        cue: None,
                        prompt: None,
                    });
                }
                cue = match &game {
                    FastPackPayload::ChoiceQuiz(q) => {
                        q.rounds.get(idx).and_then(|r| r.audio_cue.clone())
                    }
                    FastPackPayload::SpotlightStory(story) => story
                        .scenes
                        .get(idx)
                        .and_then(|scene| scene.audio_cue.clone()),
                    FastPackPayload::MemoryGrid(_) => s
                        .memory_revealed
                        .last()
                        .and_then(|&i| self.memory_deck.get(i))
                        .and_then(|card| card.audio_cue.clone()),
                    FastPackPayload::Board(_) => None,
                };
                if cue.is_none() {
                    return Err("no sound to replay".into());
                }
                // The canonical sound ID often *is* the answer. Keep it out of the tool receipt.
                json!({"status":"replayed"})
            }
            (FastPackPayload::ChoiceQuiz(q), "show_hint") => {
                if s.revealing.is_some() {
                    return Ok(GameTurn {
                        result: json!({"status":"revealing","round_index":s.round_index}),
                        cue: None,
                        prompt: None,
                    });
                }
                let round = q.rounds.get(idx).ok_or("quiz round missing")?;
                let hint = round.hint.trim();
                if hint.is_empty() {
                    return Err("no hint for this round".into());
                }
                if !s.hint_shown {
                    s.hint_shown = true;
                    s.feedback = hint.to_owned();
                } else {
                    let correct_label = round
                        .choices
                        .iter()
                        .find(|c| c.id == round.correct_choice_id)
                        .map(|c| c.label.as_str())
                        .unwrap_or("");
                    s.feedback = extra_choice_hint(correct_label, &q.lang);
                }
                json!({"status":"hint_shown"})
            }
            (
                FastPackPayload::ChoiceQuiz(q),
                "select_answer" | "next_round" | "next" | "advance",
            ) => {
                if s.revealing.is_some() {
                    if cmd == "select_answer" {
                        return Ok(GameTurn {
                            result: json!({"status":"revealing","round_index":s.round_index}),
                            cue: None,
                            prompt: None,
                        });
                    }
                    // Explicit "next" during reveal advances to the pending round immediately.
                    let reveal = s.revealing.take().expect("checked above");
                    self.reveal_until = None;
                    s.round_index = reveal.next_round_index;
                    s.feedback.clear();
                    s.hint_shown = false;
                    s.missed_choices.clear();
                    cue = q
                        .rounds
                        .get(s.round_index as usize)
                        .and_then(|r| r.audio_cue.clone());
                    json!({"status":"advanced"})
                } else {
                    let round = q.rounds.get(idx).ok_or("quiz round missing")?;
                    let chosen = if cmd == "select_answer" {
                        let i = choice_index(
                            round
                                .choices
                                .iter()
                                .map(|c| (c.id.as_str(), c.label.as_str())),
                            args,
                        )?;
                        Some(&round.choices[i])
                    } else {
                        None
                    };
                    let correct = chosen.is_some_and(|c| c.id == round.correct_choice_id);
                    if let Some(wrong) = chosen.filter(|_| !correct) {
                        s.feedback = localized_retry_feedback(&q.lang);
                        if !s.missed_choices.iter().any(|id| id == &wrong.id) {
                            s.missed_choices.push(wrong.id.clone());
                        }
                        cue = Some("wrong".into());
                        json!({"status":"try_again","choice_id":wrong.id,"correct":false})
                    } else if let Some(answer) = chosen {
                        s.score += 1;
                        s.hint_shown = false;
                        s.missed_choices.clear();
                        if idx + 1 < q.rounds.len() {
                            // Hold the current round on screen with green celebration highlight
                            // + "correct" earcon for `QUIZ_REVEAL_BEAT` before dealing Round N+1.
                            s.feedback = localized_correct_feedback(&q.lang);
                            s.revealing = Some(GameRevealState {
                                choice_id: answer.id.clone(),
                                next_round_index: (idx + 1) as u32,
                            });
                            self.reveal_until = Some(now + QUIZ_REVEAL_BEAT);
                            cue = Some("correct".into());
                            json!({
                                "status":"correct",
                                "choice_id":answer.id,
                                "correct":true,
                                "score":s.score,
                                "completed":false,
                                "revealing":true,
                                "reveal_ms":QUIZ_REVEAL_BEAT.as_millis() as u64,
                            })
                        } else {
                            s.completed = true;
                            s.revealing = None;
                            self.reveal_until = None;
                            s.feedback = localized_done_feedback(&q.lang);
                            cue = Some("win".into());
                            json!({
                                "status":"correct",
                                "choice_id":answer.id,
                                "correct":true,
                                "score":s.score,
                                "completed":true,
                            })
                        }
                    } else {
                        // Explicit skip / next_round without answering.
                        s.hint_shown = false;
                        s.missed_choices.clear();
                        if let Some(next) = q.rounds.get(idx + 1) {
                            s.round_index += 1;
                            s.feedback.clear();
                            cue = next.audio_cue.clone();
                        } else {
                            s.completed = true;
                            s.feedback = localized_done_feedback(&q.lang);
                        }
                        json!({"status":"advanced"})
                    }
                }
            }
            (FastPackPayload::MemoryGrid(m), "flip_card") => {
                let index = card_index(args)
                    .filter(|i| *i < self.memory_deck.len())
                    .ok_or("expected a zero-based card index")?;
                if !s.can_flip(index) {
                    return Ok(GameTurn {
                        result: json!({"status":"already_open","index":index}),
                        cue: None,
                        prompt: None,
                    });
                }
                if s.memory_revealed.len() == 2 {
                    s.memory_revealed.clear();
                }
                s.hint_shown = false;
                s.feedback.clear();
                s.memory_revealed.push(index);
                cue = self.memory_deck[index].audio_cue.clone();
                s.memory_has_audio = cue.is_some();
                let status = if let [a, b] = s.memory_revealed[..] {
                    if self.memory_deck[a].pair_id == self.memory_deck[b].pair_id {
                        s.memory_matched.extend([a, b]);
                        s.memory_revealed.clear();
                        s.memory_has_audio = false;
                        s.score += 1;
                        s.round_index = s.score;
                        if s.memory_matched.len() == self.memory_deck.len() {
                            s.completed = true;
                            s.feedback = localized_done_feedback(&m.lang);
                            cue.get_or_insert_with(|| "win".into());
                            "completed"
                        } else {
                            s.feedback = localized_correct_feedback(&m.lang);
                            cue.get_or_insert_with(|| "correct".into());
                            "matched"
                        }
                    } else {
                        s.feedback = localized_retry_feedback(&m.lang);
                        cue.get_or_insert_with(|| "wrong".into());
                        "mismatch"
                    }
                } else {
                    cue.get_or_insert_with(|| "flip".into());
                    "flipped"
                };
                json!({"status":status,"index":index,"matched_pairs":s.score})
            }
            (FastPackPayload::MemoryGrid(m), "hint_pair") => {
                let n = 1 + s
                    .memory_revealed
                    .first()
                    .copied()
                    .or_else(|| (0..self.memory_deck.len()).find(|i| !s.memory_matched.contains(i)))
                    .ok_or("no pairs left")?;
                s.feedback = match m.lang.as_str() {
                    "he" => format!("זכרו מה יש בקלף {n} וחפשו קלף זהה."),
                    "ru" => format!("Запомни карточку {n} и найди ей пару."),
                    _ => format!("Remember card {n} and look for its twin."),
                };
                s.hint_shown = true;
                json!({"status":"hint_pair"})
            }
            (FastPackPayload::SpotlightStory(story), "choose_branch" | "advance") => {
                let scene = story.scenes.get(idx).ok_or("story scene missing")?;
                let branch = if cmd == "choose_branch" {
                    let i = choice_index(
                        scene
                            .choices
                            .iter()
                            .map(|c| (c.id.as_str(), c.label.as_str())),
                        args,
                    )?;
                    Some(&scene.choices[i])
                } else {
                    match scene.choices.as_slice() {
                        [] => None,
                        [only] => Some(only),
                        _ => return Err("choose a story branch".into()),
                    }
                };
                let next = if let Some(id) = branch.and_then(|c| c.next_scene_id.as_deref()) {
                    Some(
                        story
                            .scenes
                            .iter()
                            .position(|scene| &scene.id == id)
                            .ok_or("unknown story branch")?,
                    )
                } else {
                    (idx + 1 < story.scenes.len()).then_some(idx + 1)
                };
                if branch.is_some() {
                    s.score += 1;
                }
                let scene_id = if let Some(i) = next {
                    let next = &story.scenes[i];
                    s.round_index = i as u32;
                    s.feedback.clear();
                    cue = Some(next.audio_cue.clone().unwrap_or_else(|| "whoosh".into()));
                    if story.host_mode != "sfx_only"
                        && !(s.pack_id.as_deref() == Some(BUILTIN_DUCK_STORY_ID)
                            && s.cameo.is_none())
                    {
                        prompt = Some(format!("{} {}", next.heading, next.body));
                    }
                    &next.id
                } else {
                    s.completed = true;
                    s.feedback = localized_done_feedback(&story.lang);
                    cue = Some("win".into());
                    &scene.id
                };
                if let Some(c) = branch {
                    json!({"status":"branched","choice_id":c.id,"scene_id":scene_id})
                } else {
                    json!({"status":"advanced","scene_id":scene_id})
                }
            }
            _ => {
                return Err(format!(
                    "unsupported {} command '{cmd}'",
                    game.template_kind().as_str()
                ));
            }
        };
        Ok(GameTurn {
            result,
            cue,
            prompt,
        })
    }
}

pub(super) fn build_memory_deck(pairs: &[MemoryPair], seed: u64) -> Vec<MemoryCardSlot> {
    let mut deck = Vec::with_capacity(pairs.len() * 2);
    for pair in pairs {
        for _ in 0..2 {
            deck.push(MemoryCardSlot {
                pair_id: pair.id.clone(),
                label: pair.label.clone(),
                audio_cue: pair.audio_cue.clone(),
            });
        }
    }
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(17);
    for j in (1..deck.len()).rev() {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let k = ((s >> 33) as usize) % (j + 1);
        deck.swap(j, k);
    }
    deck
}

pub(super) fn card_index(args: &Value) -> Option<usize> {
    if args.get("label").is_some() || args.get("choice_id").is_some() {
        return None;
    }
    let index = args
        .get("index")
        .map(|v| v.as_u64().and_then(|i| usize::try_from(i).ok()));
    let numeric_id = args
        .get("id")
        .map(|v| v.as_str().and_then(|id| id.parse::<usize>().ok()));
    match (index, numeric_id) {
        (Some(i), Some(j)) if i == j => i,
        (Some(i), None) | (None, Some(i)) => i,
        _ => None,
    }
}

pub(super) fn choice_index<'a>(
    options: impl Iterator<Item = (&'a str, &'a str)> + Clone + ExactSizeIterator,
    args: &Value,
) -> Result<usize, String> {
    let mut selected = None;
    if let Some(value) = args.get("index") {
        selected = Some(
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|i| *i < options.len())
                .ok_or("choice index out of bounds")?,
        );
    }
    for field in ["id", "choice_id", "label"] {
        let Some(value) = args.get(field) else {
            continue;
        };
        let text = value.as_str().ok_or("invalid choice")?;
        if field != "label" && selected.is_some_and(|i| text == i.to_string()) {
            continue;
        }
        let id = (field != "label")
            .then(|| {
                options
                    .clone()
                    .position(|(id, _)| id.eq_ignore_ascii_case(text))
            })
            .flatten();
        let i = if let Some(i) = id {
            i
        } else {
            let mut matches = options
                .clone()
                .enumerate()
                .filter(|(_, (_, label))| label.to_lowercase() == text.to_lowercase());
            let (i, _) = matches.next().ok_or("choice not found in current round")?;
            if matches.next().is_some() {
                return Err("ambiguous choice".into());
            }
            i
        };
        if selected.is_some_and(|n| n != i) {
            return Err("conflicting choice selectors".into());
        }
        selected = Some(i);
    }
    selected.ok_or_else(|| "missing choice".into())
}

pub(super) fn localized_correct_feedback(lang: &str) -> String {
    match lang {
        "he" => "כל הכבוד!".into(),
        "ru" => "Молодец!".into(),
        _ => "Great job!".into(),
    }
}

pub(super) fn localized_retry_feedback(lang: &str) -> String {
    match lang {
        "he" => "כמעט! נסו עוד אחד.".into(),
        "ru" => "Почти! Попробуй ещё раз.".into(),
        _ => "Nice try! Pick another one.".into(),
    }
}

pub(super) fn localized_done_feedback(lang: &str) -> String {
    match lang {
        "he" => "כל הכבוד! סיימתם!".into(),
        "ru" => "Ура! Всё готово!".into(),
        _ => "All done! Awesome job!".into(),
    }
}
