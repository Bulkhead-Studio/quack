// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unified Rust Tool Registry built on `adk-core::Tool`, `adk-tool`, and `adk-plugin`.
//!
//! Single source of truth exposed identically to:
//! - Quack Voice Agent (Gemini Live / OpenAI Realtime)
//! - Slint Touchscreen UI
//! - `quackctl` CLI
//! - Inbound JSON-RPC 2.0 MCP Server
//!
//! Every tool schema is guaranteed Gemini-safe (no empty enums, no empty nested objects).
//! Optional `home.*` tools are registered ONLY when a Home Integration adapter is enabled.

mod agent_turn;
mod ai;
mod character;
mod context;
mod device;
mod dispatch;
mod family;
mod home;
mod info;
mod media;
mod photos;
mod prompt_context;
mod runtime;
mod schema;
mod screen;
mod settings;
mod sounds;
mod timers;
mod wake;

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;

pub use context::{
    LiveScreenSurfaceState, RuntimeContext, ScreenEyeSurfaceToken, SpeakerVolumeAction,
    SpeakerVolumeReply, SpeakerVolumeState, VoiceRuntimeStatus,
};
pub use dispatch::ToolInvocationResult;
pub use home::{
    HOME_PROMPT_CACHE_TTL, HOME_REFRESH_FAILURE_BACKOFF, MAX_PROMPT_HOME_ENTITIES, SceneSelection,
};
pub use runtime::{QuackRuntime, QuackRuntimeConfig};
pub use timers::alarm_set_key;
pub(crate) use timers::extract_timer_or_alarm_target;

fn register_core_tools(
    tools: &mut BTreeMap<String, Arc<dyn Tool>>,
    ctx: &Arc<RuntimeContext>,
) {
    device::register(tools, ctx);
    settings::register(tools, ctx);
    timers::register(tools, ctx);
    sounds::register(tools, ctx);
    character::register(tools, ctx);
    media::register(tools, ctx);
    wake::register(tools, ctx);
    photos::register(tools, ctx);
    family::register(tools, ctx);
    info::register(tools, ctx);
    ai::register(tools, ctx);
    screen::register(tools, ctx);
}

#[cfg(test)]
mod tests;
