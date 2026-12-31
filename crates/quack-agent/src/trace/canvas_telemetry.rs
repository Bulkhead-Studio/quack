// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Zero-PII structural telemetry for Canvas games, stories, boards, and pictures.

use serde::{Deserialize, Serialize};

/// Closed zero-PII input modality tag for game answers (never stores spoken text or labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameAnswerSource {
    Touch,
    Qcmd,
    WakeVoice,
    StageMic,
}

/// Structural state only. Document text, labels and generated identifiers never enter traces.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasTelemetry {
    #[serde(default)]
    pub game: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiz: Option<crate::canvas::QuizStats>,
    #[serde(default)]
    pub picture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_failure: Option<crate::sounds_pipeline::SoundCreateFailure>,
    pub board: bool,
    pub render: String,
    pub stay_on: bool,
    pub parked: bool,
    pub checked: usize,
    pub step: Option<u32>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub clue_preempted_count: u16,
    #[serde(default)]
    pub unsolicited_tts_count: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_source: Option<GameAnswerSource>,
}
