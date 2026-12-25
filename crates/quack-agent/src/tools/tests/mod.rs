// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adk_core::ErrorCategory;
use chrono::{Datelike, Local, Utc};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::agent_turn::{route_utterance_to_tool, summarize_tool_reply};
use super::info::normalize_weather_query_location;
use super::runtime::parse_fast_pack_json;
use super::*;
use crate::canvas::FixtureCanvasGenerator;
use crate::canvas_templates::{TemplateKind, validate_fast_pack};
use crate::jobs::JobStatus;
use crate::pack_index::PackRecord;
use crate::policy::{CallerPrincipal, Gate, McpClientScope};
use crate::state::{
    FocusMode, HomeAdapter, HomeEntity, LocaleConfig, MockHomeAdapter, OrientationMode,
    SettingsPatch, SettingsStore, SoundPackEntry,
};
use crate::trace::ActiveTurnTimer;

include!("core.rs");
include!("home.rs");
include!("sounds.rs");
include!("family_photos.rs");
include!("screen_canvas.rs");
include!("media_playback.rs");
include!("media_fencing.rs");
