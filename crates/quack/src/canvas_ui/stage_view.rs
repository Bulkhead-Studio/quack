// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure UI projection helpers for Interactive Canvas Stage (`QuackCanvasStage`).

use quack_agent::board::RowKind;
use quack_agent::canvas::CanvasSessionSnapshot;
use quack_agent::canvas_templates::{FastPackPayload, TemplateKind};
use serde_json::{Value, json};
use slint::Image;

use crate::ui::{BoardView, CanvasOptionItemView, CanvasStageView};

pub(super) fn build_interact_args(command: &str, arg: &str) -> Value {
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

pub(super) fn empty_canvas_stage() -> CanvasStageView {
    CanvasStageView::default()
}

pub(super) fn build_stage_view(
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
    let mut options = Vec::new();
    let mut feedback = snap.feedback.clone();

    match snap.payload.as_ref() {
        Some(FastPackPayload::ChoiceQuiz(quiz)) => {
            if let Some(round) = quiz.rounds.get(snap.round_index as usize) {
                prompt = round.prompt.clone();
                hint_text = if snap.hint_shown && !snap.feedback.trim().is_empty() {
                    snap.feedback.clone()
                } else {
                    round.hint.clone()
                };

                let revealing_choice_id = snap.revealing.as_ref().map(|r| r.choice_id.as_str());
                // Use only the revealed choice. Never copy a hidden answer to the UI.
                if let Some(winner) = round.choices.iter().find(|ch| Some(ch.id.as_str()) == revealing_choice_id) {
                    feedback = format!("{} {}", feedback, winner.label).trim().to_string();
                }
                let is_revealing = snap.revealing.is_some();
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
                        let is_missed = snap.missed_choices.iter().any(|id| id == &ch.id)
                            || (is_last && last_correct == Some(false));
                        let state = if revealing_choice_id == Some(ch.id.as_str())
                            || (is_last && snap.completed && last_correct == Some(true))
                        {
                            "correct"
                        } else if is_revealing {
                            "dimmed"
                        } else if is_missed {
                            "wrong"
                        } else {
                            "idle"
                        };
                        CanvasOptionItemView {
                            id: ch.id.clone(),
                            label: ch.label.clone(),
                            sublabel: ch.sublabel.clone(),
                            art_key: ch.id.clone(),
                            scaled: false,
                            selected: matches!(state, "correct" | "wrong"),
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
                    if revealed && !matched && snap.memory_revealed.len() == 1 && feedback.is_empty() {
                        feedback = match snap.lang.as_str() {
                            "he" => format!("מצאו עוד {label}"),
                            "ru" => format!("Найди пару для «{label}»"),
                            _ => format!("Find the other {label}."),
                        };
                    }
                    CanvasOptionItemView {
                        id: idx.to_string(),
                        label: if matched || revealed { label.clone() } else { String::new() },
                        sublabel: String::new(),
                        art_key: if matched || revealed { pair_id.clone() } else { String::new() },
                        scaled: false,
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
                options = scene
                    .choices
                    .iter()
                    .map(|ch| CanvasOptionItemView {
                        id: ch.id.clone(),
                        label: ch.label.clone(),
                        sublabel: String::new(),
                        art_key: String::new(),
                        scaled: false,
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
                board.units = doc
                    .unit_labels
                    .as_ref()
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
                    scaled: row.scalable && snap.progress.scale.is_some_and(|scale| scale > 1),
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
            if doc.steps.is_empty() {
                let mut checks = board.rows.iter().filter(|row| row.state == "check").peekable();
                if checks.peek().is_some() {
                    let (done, total) = checks.fold((0, 0), |(done, total), row| {
                        (done + usize::from(row.selected), total + 1)
                    });
                    board.checklist = match snap.lang.as_str() {
                        "he" => format!("{done} מתוך {total} סומנו"),
                        "ru" => format!("Отмечено {done} из {total}"),
                        _ => format!("{done} of {total} checked"),
                    };
                }
            }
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
                    art_key: String::new(),
                    scaled: false,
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
        feedback,
        hint_text,
        hint_shown: snap.hint_shown,
        has_audio: snap.can_replay(),
        audio_quiz: matches!(&snap.payload, Some(FastPackPayload::ChoiceQuiz(q))
            if !q.rounds.is_empty() && q.rounds.iter().all(|round| round.audio_cue.is_some())),
        clue_playing: false,
        revealing: snap.revealing.is_some(),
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

pub(super) fn board_wire_state(snap: &CanvasSessionSnapshot, view: &CanvasStageView) -> Value {
    let board = &view.board;
    let rows: Vec<_> = board
        .rows
        .iter()
        .map(|r| {
            json!({"id":r.id,"kind":r.state,"label":r.label,"value":r.sublabel,"checked":r.selected,"scaled":r.scaled})
        })
        .collect();
    json!({"session":snap.session_id,"round":snap.round_id,"title":view.title,"subtitle":view.subtitle,
        "stay":board.stay_on,"rows":rows,"section":board.section,"checklist":board.checklist,
        "scale":board.scale,"units":board.units,
        "index":view.round_index,"total":view.total_rounds,"heading":view.prompt,"body":view.story_body,
        "detail":board.detail,"next":board.next,"timer":board.timer,"timer_command":board.timer_command})
}
