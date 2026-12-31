// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::{AdkError, ErrorCategory, ErrorComponent, Tool};
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::{LiveScreenSurfaceState, RuntimeContext, ScreenEyeSurfaceToken};
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use crate::music::MusicTransportAction;
use crate::policy::CallerPrincipal;

impl RuntimeContext {
    pub fn live_surface_state(&self) -> LiveScreenSurfaceState {
        self.live_surface_state.lock().unwrap().clone()
    }

    pub fn screen_generation(&self) -> u64 {
        self.screen_surface_gen
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Keep the observation stable until the voice sink admits the context frame.
    pub fn with_screen_generation<T>(&self, expected: u64, send: impl FnOnce() -> T) -> Option<T> {
        let _surface = self.live_surface_state.lock().unwrap();
        (self.screen_generation() == expected).then(send)
    }

    /// Called after the UI projects a frame. Do not put any screen data into the event log.
    pub fn observe_screen(&self, observed: crate::screen_context::ScreenObservation) {
        let mut surface = self.live_surface_state.lock().unwrap();
        if surface.observed.as_ref() == Some(&observed) {
            return;
        }
        surface.observed = Some(observed);
        self.screen_surface_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(surface);
        self.events
            .publish(crate::events::QuackEvent::ScreenChanged {
                surface: "display".into(),
                summary: "Visible screen changed".into(),
            });
    }

    pub fn set_sounds_library_surface(&self, filter: impl Into<String>, visible_ids: Vec<String>) {
        let rev = self.sounds.packs_revision();
        self.set_sounds_library_surface_query(filter, None, visible_ids, rev);
    }

    /// Update the live Sounds Library filter, structured SQLite query, & visible pack IDs ONLY if
    /// the catalog revision has not advanced since `observed_packs_rev` was captured before
    /// querying SQLite. Storing the `PackLibraryQuery` lets `authorize_and_enqueue_screen_eye`
    /// verify the live SQLite rows atomically inside `live_surface_state` even before a committed
    /// unpin finishes bumping `packs_revision`.
    pub fn set_sounds_library_surface_query(
        &self,
        filter: impl Into<String>,
        query: Option<crate::pack_index::PackLibraryQuery>,
        visible_ids: Vec<String>,
        observed_packs_rev: u64,
    ) {
        let clean_filter = crate::policy::redact_live_context_text(filter.into().trim(), 80);
        let clean_ids: Vec<String> = visible_ids
            .into_iter()
            .map(|id| crate::policy::sanitize_text(id.trim(), 48))
            .filter(|id| !id.is_empty())
            .take(6)
            .collect();
        let mut st = self.live_surface_state.lock().unwrap();
        let current_rev = self.sounds.packs_revision();
        st.sounds_library_filter = (!clean_filter.is_empty()).then_some(clean_filter);
        st.sounds_library_query = query;
        if current_rev == observed_packs_rev {
            st.sounds_library_visible_ids = clean_ids;
            st.sounds_library_packs_revision = Some(observed_packs_rev);
        } else {
            st.sounds_library_visible_ids.clear();
            st.sounds_library_packs_revision = None;
        }
        self.screen_surface_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_mirror_surface(&self, active: bool, source: Option<&str>) {
        let clean_src = source
            .map(|s| crate::policy::redact_live_context_text(s.trim(), 64))
            .filter(|s| !s.is_empty());
        let mut st = self.live_surface_state.lock().unwrap();
        let next_src = if active {
            clean_src.or_else(|| st.mirror_source.clone())
        } else {
            None
        };
        if st.mirror_active == active && st.mirror_source == next_src {
            return;
        }
        st.mirror_active = active;
        st.mirror_source = next_src;
        self.screen_surface_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Update ONLY the display source label for an active AirPlay mirror session without mutating
    /// `mirror_active` (used by the Slint driver when Core is the sole authoritative owner of
    /// `mirror_active`, preventing a delayed UI stop from clearing Core's mirror block).
    pub fn set_mirror_source(&self, source: Option<&str>) {
        let clean_src = source
            .map(|s| crate::policy::redact_live_context_text(s.trim(), 64))
            .filter(|s| !s.is_empty());
        let mut st = self.live_surface_state.lock().unwrap();
        if !st.mirror_active || st.mirror_source == clean_src {
            return;
        }
        st.mirror_source = clean_src;
    }

    /// Authoritative fail-closed Screen Eyes surface authorization snapshot: returns
    /// `(token, allowed, active_app)` checking Photo Frame screensaver, AirPlay mirroring,
    /// Camera Wall, Sleep Focus Mode, and active app in one place. Holds `live_surface_state`
    /// across the entire snapshot so `set_mirror_surface` / `set_sounds_library_surface` cannot
    /// mutate `mirror_active` or `screen_surface_gen` concurrently while settings, screensaver,
    /// and cameras are sampled and re-verified (`live_surface_state` is a leaf lock).
    fn evaluate_screen_eye_auth_with_locks(
        &self,
        st: &LiveScreenSurfaceState,
        settings: &crate::state::DeviceSettings,
        cameras_open: bool,
        screensaver_active: bool,
    ) -> (ScreenEyeSurfaceToken, bool, String) {
        let gen_before = self
            .screen_surface_gen
            .load(std::sync::atomic::Ordering::SeqCst);
        let mirror_active = st.mirror_active;
        let packs_rev_before = self.sounds.packs_revision();
        let active_sound_before = self
            .sounds
            .active()
            .map(|a| (a.pack_id, a.image_index));
        let sleep_active = settings.focus_mode == crate::state::FocusMode::Sleep;
        let packs_rev_after = self.sounds.packs_revision();
        let active_sound_after = self
            .sounds
            .active()
            .map(|a| (a.pack_id, a.image_index));
        let gen_after = self
            .screen_surface_gen
            .load(std::sync::atomic::Ordering::SeqCst);
        let stable = gen_before == gen_after
            && packs_rev_before == packs_rev_after
            && active_sound_before == active_sound_after;
        let allowed = stable
            && settings.active_app != "home"
            && st
                .observed
                .as_ref()
                .is_none_or(|ui| ui.allows_sound_art(active_sound_after.is_some()))
            && crate::policy::is_non_personal_screen_surface_allowed_full(
                &settings.active_app,
                screensaver_active,
                mirror_active,
                cameras_open,
                sleep_active,
            );
        let token = ScreenEyeSurfaceToken {
            settings_revision: settings.revision,
            active_app: settings.active_app.clone(),
            focus_mode: settings.focus_mode,
            screensaver_active,
            mirror_active,
            cameras_open,
            surface_gen: gen_after,
            sounds_packs_revision: packs_rev_after,
            active_sound_key: active_sound_after,
        };
        (token, allowed, settings.active_app.clone())
    }

    pub fn screen_eye_surface_authorization(&self) -> (ScreenEyeSurfaceToken, bool, String) {
        let st = self.live_surface_state.lock().unwrap();
        self.settings.with_locked(|settings| {
            let cams = self.cameras.lock().unwrap();
            self.screensaver
                .with_playback_active_locked(|screensaver_active| {
                    self.evaluate_screen_eye_auth_with_locks(
                        &st,
                        settings,
                        cams.is_open(),
                        screensaver_active,
                    )
                })
        })
    }

    /// Atomically verify Screen Eyes authorization (including live SQLite Sounds Library rows
    /// when `expected_library_ids` is provided) while holding `live_surface_state`, `pack_index`
    /// (for library sends), `settings`, `cameras`, and `screensaver.playback` locks together, and
    /// invoke `enqueue` strictly INSIDE all of those locks. No concurrent AirPlay mirror start,
    /// Photo Frame activation, route/focus change (`photos`/Sleep), Camera Wall open, or committed
    /// SQLite unpin can interleave before `enqueue` runs.
    pub fn authorize_and_enqueue_screen_eye<'a>(
        &self,
        expected: &ScreenEyeSurfaceToken,
        expected_app: Option<&str>,
        expected_sound: Option<(&str, usize)>,
        expected_library_ids: Option<&[String]>,
        enqueue: &'a mut (dyn FnMut() -> Result<(), String> + 'a),
    ) -> Result<bool, String> {
        let mut st = self.live_surface_state.lock().unwrap();
        let verify_and_enqueue = |st_ref: &LiveScreenSurfaceState,
                                  enqueue_cb: &mut (dyn FnMut() -> Result<(), String> + '_)|
         -> Result<bool, String> {
            self.settings.with_locked(|settings| {
                let cams = self.cameras.lock().unwrap();
                self.screensaver
                    .with_playback_active_locked(|screensaver_active| {
                        let (tok, allowed, app) = self.evaluate_screen_eye_auth_with_locks(
                            st_ref,
                            settings,
                            cams.is_open(),
                            screensaver_active,
                        );
                        if !allowed || tok != *expected {
                            return Ok(false);
                        }
                        if let Some(req_app) = expected_app
                            && app != req_app
                        {
                            return Ok(false);
                        }
                        if let Some((pack_id, img_idx)) = expected_sound
                            && tok
                                .active_sound_key
                                .as_ref()
                                .is_none_or(|(p, i)| p != pack_id || *i != img_idx)
                        {
                            return Ok(false);
                        }
                        enqueue_cb()?;
                        Ok(true)
                    })
            })
        };

        if let Some(req_ids) = expected_library_ids {
            if let Some(ref q) = st.sounds_library_query {
                let mut sql_q = q.clone();
                sql_q.limit = Some(q.limit.unwrap_or(6).min(6));
                let mut mismatched_ids: Option<Vec<String>> = None;
                let enqueued = self
                    .pack_index
                    .query_library_locked_and_then(&sql_q, |resp| {
                        let live_ids: Vec<String> = resp
                            .matches
                            .into_iter()
                            .take(4)
                            .map(|h| h.canonical_id)
                            .collect();
                        if live_ids.as_slice() != req_ids {
                            mismatched_ids = Some(live_ids);
                            return Ok(false);
                        }
                        verify_and_enqueue(&st, enqueue)
                    })?;
                if let Some(live_ids) = mismatched_ids {
                    st.sounds_library_visible_ids = live_ids;
                    st.sounds_library_packs_revision = None;
                    self.screen_surface_gen
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                return Ok(enqueued);
            } else if st.sounds_library_filter.is_some()
                && (st.sounds_library_packs_revision != Some(expected.sounds_packs_revision)
                    || st
                        .sounds_library_visible_ids
                        .iter()
                        .take(4)
                        .collect::<Vec<_>>()
                        != req_ids.iter().collect::<Vec<_>>())
            {
                return Ok(false);
            }
        }
        verify_and_enqueue(&st, enqueue)
    }
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // screen.look (read-only privacy-redacted ScreenAffordances snapshot)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screen.look",
            "Read privacy-redacted interactive affordances (e1..e16) and monotonic screen_gen for the current non-private foreground screen.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let snapshot = crate::screen_context::VisibleScreenSnapshot::capture(
                        &c,
                        &c.settings.get(),
                    );
                    let view = snapshot.look_view().map_err(|_| {
                        AdkError::new(
                            ErrorComponent::Guardrail,
                            ErrorCategory::Forbidden,
                            "quack.screen.private_surface",
                            "Screen surface is private (personal_redacted)",
                        )
                    })?;
                    serde_json::to_value(view).map_err(|e| tool_err(e.to_string()))
                }
            },
        )
        .with_read_only(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // screen.act (unified thin open verb acting on live non-private ScreenAffordances)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "screen.act",
            "Interact with a visible non-private screen affordance (e1..e16 or exact label/command) with staleness fencing, RiskTier gates, and no-op verification.",
            move |tctx, args| {
                let c = c.clone();
                async move {
                    use crate::screen_context::{AffordanceTarget, RiskTier, VisibleScreenSnapshot};

                    let principal = CallerPrincipal::from_user_id(tctx.user_id());
                    let snapshot = VisibleScreenSnapshot::capture(&c, &c.settings.get());
                    if snapshot.private {
                        log::info!(
                            event = "quack_screen_act",
                            foreground = snapshot.foreground.as_str(),
                            role = "none",
                            outcome = "private_refused",
                            stale = false,
                            noop = false;
                            "Refused screen.act on private surface"
                        );
                        return Err(AdkError::new(
                            ErrorComponent::Guardrail,
                            ErrorCategory::Forbidden,
                            "quack.screen.private_surface",
                            "Refused screen action on private surface (personal_redacted)",
                        ));
                    }

                    if let Some(expected_gen) = args.get("screen_gen").and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                    }) && expected_gen != snapshot.screen_gen
                    {
                        log::info!(
                            event = "quack_screen_act",
                            foreground = snapshot.foreground.as_str(),
                            role = "none",
                            outcome = "stale",
                            stale = true,
                            noop = false;
                            "Rejected stale screen_gen on screen.act"
                        );
                        return Err(AdkError::new(
                            ErrorComponent::Tool,
                            ErrorCategory::InvalidInput,
                            "quack.screen.stale_generation",
                            format!(
                                "Stale screen_gen {expected_gen} (current {}); re-read visible affordances",
                                snapshot.screen_gen
                            ),
                        ));
                    }

                    let target_selector = args
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("screen.act requires non-empty id"))?;
                    let requested_action = args
                        .get("action")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty());
                    let requested_value = args
                        .get("value")
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                                .or_else(|| v.as_bool().map(|b| b.to_string()))
                        })
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    let aff = match snapshot.find_affordance(target_selector) {
                        Ok(found) => found.clone(),
                        Err("ambiguous_target") => {
                            log::info!(
                                event = "quack_screen_act",
                                foreground = snapshot.foreground.as_str(),
                                role = "none",
                                outcome = "ambiguous",
                                stale = false,
                                noop = false;
                                "Ambiguous screen.act target"
                            );
                            return Err(AdkError::new(
                                ErrorComponent::Tool,
                                ErrorCategory::InvalidInput,
                                "quack.screen.ambiguous_target",
                                "Multiple visible affordances match; specify an exact e1..e16 id",
                            ));
                        }
                        Err(_) => {
                            log::info!(
                                event = "quack_screen_act",
                                foreground = snapshot.foreground.as_str(),
                                role = "none",
                                outcome = "not_found",
                                stale = false,
                                noop = false;
                                "Unknown screen.act target"
                            );
                            return Err(AdkError::new(
                                ErrorComponent::Tool,
                                ErrorCategory::InvalidInput,
                                "quack.screen.target_not_found",
                                "Target affordance is not visible on the current screen",
                            ));
                        }
                    };

                    // Enforce `action: "close"` strictly: never activate or toggle a non-close
                    // target when the caller explicitly asked to close/dismiss.
                    if requested_action.as_deref() == Some("close") {
                        let supports_close = matches!(
                            aff.target,
                            AffordanceTarget::CanvasClose { .. }
                                | AffordanceTarget::SoundControl { action: "close" }
                                | AffordanceTarget::MusicControl { action: "stop" }
                                | AffordanceTarget::TimerControl { action: "cancel", .. }
                        );
                        if !supports_close {
                            return Err(AdkError::new(
                                ErrorComponent::Tool,
                                ErrorCategory::InvalidInput,
                                "quack.screen.invalid_action",
                                "Action 'close' is only valid on a close, stop, or cancel affordance",
                            ));
                        }
                    }

                    // Enforce RiskTier strictly in Rust (never from WPE/untrusted labels).
                    let second_opinion_escalated = principal == CallerPrincipal::ExternalMcp
                        && crate::policy::is_current_mcp_second_opinion_escalated();
                    match aff.risk {
                        RiskTier::Never => {
                            log::info!(
                                event = "quack_screen_act",
                                foreground = snapshot.foreground.as_str(),
                                role = aff.role.as_str(),
                                outcome = "risk_never",
                                stale = false,
                                noop = false;
                                "Blocked RiskTier::Never affordance"
                            );
                            return Err(AdkError::new(
                                ErrorComponent::Guardrail,
                                ErrorCategory::Forbidden,
                                "quack.screen.risk_never",
                                "This affordance is forbidden by device safety policy",
                            ));
                        }
                        RiskTier::Confirm if principal == CallerPrincipal::FamilyVoice => {
                            let confirmed = args
                                .get("confirmed")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !confirmed {
                                log::info!(
                                    event = "quack_screen_act",
                                    foreground = snapshot.foreground.as_str(),
                                    role = aff.role.as_str(),
                                    outcome = "confirmation_required",
                                    stale = false,
                                    noop = false;
                                    "Confirmation required for screen.act affordance"
                                );
                                return Ok(json!({
                                    "status": "confirmation_required",
                                    "changed": false,
                                    "id": aff.id,
                                    "role": aff.role,
                                    "risk": "confirm",
                                    "screen_gen": snapshot.screen_gen,
                                    "reason": "Confirmation-tier affordance requires explicit confirmation",
                                }));
                            }
                        }
                        RiskTier::Confirm | RiskTier::Safe
                            if principal == CallerPrincipal::ExternalMcp
                                && (aff.risk == RiskTier::Confirm || second_opinion_escalated) =>
                        {
                            // ExternalMcp confirmation-tier affordances and SecondOpinion
                            // escalations consume a single physical touch / Owner Companion token
                            // once AFTER private-surface, screen_gen, target, and Never checks.
                            let token = args
                                .get("approval_token")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let approved = c.hardware_approvals.consume(token, "screen.act");
                            if !approved {
                                log::info!(
                                    event = "quack_screen_act",
                                    foreground = snapshot.foreground.as_str(),
                                    role = aff.role.as_str(),
                                    outcome = "touch_confirmation_required",
                                    stale = false,
                                    noop = false;
                                    "Hardware touch approval required for ExternalMcp screen.act"
                                );
                                return Ok(json!({
                                    "status": "touch_confirmation_required",
                                    "changed": false,
                                    "id": aff.id,
                                    "role": aff.role,
                                    "risk": if aff.risk == RiskTier::Confirm { "confirm" } else { "safe" },
                                    "escalated_by": if second_opinion_escalated { "second_opinion" } else { "affordance_risk" },
                                    "screen_gen": snapshot.screen_gen,
                                    "approval_channels": ["touch_ui", "owner_companion"],
                                    "reason": "ExternalMcp confirmation-tier affordance requires physical tap or Owner Companion approval",
                                }));
                            }
                        }
                        RiskTier::Confirm | RiskTier::Safe => {}
                    }

                    let pre_fp = VisibleScreenSnapshot::state_fingerprint(&c);

                    let inner_result = if let AffordanceTarget::MusicControl { action } = &aff.target
                    {
                        if c.screen_generation() != snapshot.screen_gen {
                            return Err(AdkError::new(
                                ErrorComponent::Tool,
                                ErrorCategory::InvalidInput,
                                "quack.screen.stale_generation",
                                "Screen changed before screen.act executed; re-read visible affordances",
                            ));
                        }
                        match *action {
                            "lyrics" => {
                                let np = c.music.toggle_lyrics();
                                json!({ "lyrics_visible": np.lyrics_visible })
                            }
                            other => {
                                let act = match other {
                                    "pause" => MusicTransportAction::Pause,
                                    "resume" => MusicTransportAction::Play,
                                    "next" => MusicTransportAction::Next,
                                    "previous" => MusicTransportAction::Previous,
                                    "stop" => MusicTransportAction::Stop,
                                    _ => MusicTransportAction::Toggle,
                                };
                                let np = c
                                    .music
                                    .control(act, None)
                                    .await
                                    .map_err(|e| tool_err(e.to_string()))?;
                                json!({ "action": other, "playing": np.playing, "paused": np.paused })
                            }
                        }
                    } else {
                        c.with_screen_generation(snapshot.screen_gen, || -> Result<Value, AdkError> {
                            match &aff.target {
                                AffordanceTarget::BoardRow { session_id, row_id } => {
                                    match requested_action.as_deref() {
                                        Some("patch") => {
                                            let val = requested_value.as_deref().ok_or_else(|| {
                                                tool_err("board row patch requires value")
                                            })?;
                                            c.canvas
                                                .interact_for_session_id(
                                                    *session_id,
                                                    "board_patch",
                                                    json!({ "id": row_id, "value": val }),
                                                    None,
                                                )
                                                .map_err(tool_err)
                                        }
                                        Some("set") => {
                                            let desired = match requested_value
                                                .as_deref()
                                                .map(|s| s.to_ascii_lowercase())
                                                .as_deref()
                                            {
                                                Some("false" | "off" | "unchecked" | "0") => false,
                                                Some("true" | "on" | "checked" | "1") => true,
                                                _ => {
                                                    return Err(tool_err(
                                                        "board row set requires boolean value",
                                                    ));
                                                }
                                            };
                                            c.canvas
                                                .interact_for_session_id(
                                                    *session_id,
                                                    "check",
                                                    json!({ "id": row_id, "checked": desired }),
                                                    None,
                                                )
                                                .map_err(tool_err)
                                        }
                                        _ => {
                                            let desired = aff.state != "checked";
                                            c.canvas
                                                .interact_for_session_id(
                                                    *session_id,
                                                    "check",
                                                    json!({ "id": row_id, "checked": desired }),
                                                    None,
                                                )
                                                .map_err(tool_err)
                                        }
                                    }
                                }
                                AffordanceTarget::BoardAction {
                                    session_id,
                                    command,
                                } => {
                                    let cmd_args = if command == "scale" {
                                        if let Some(raw) = requested_value.as_deref() {
                                            let factor: u64 = raw
                                                .trim()
                                                .trim_end_matches(['x', 'X'])
                                                .parse()
                                                .map_err(|_| {
                                                    tool_err("board scale requires integer factor 1..=8")
                                                })?;
                                            json!({ "value": factor })
                                        } else {
                                            json!({})
                                        }
                                    } else if command == "units" {
                                        if let Some(raw) = requested_value.as_deref() {
                                            let low = raw.trim().to_ascii_lowercase();
                                            let mapped = match low.as_str() {
                                                "alt" | "alternate" => "alternate",
                                                "default" | "primary" => "primary",
                                                other => other,
                                            };
                                            json!({ "value": mapped })
                                        } else {
                                            json!({})
                                        }
                                    } else {
                                        json!({})
                                    };
                                    c.canvas
                                        .interact_for_session_id(*session_id, command, cmd_args, None)
                                        .map_err(tool_err)
                                }
                                AffordanceTarget::CanvasChoice {
                                    session_id,
                                    round_id,
                                    command,
                                    default_args,
                                } => {
                                    let mut cmd_args = default_args.clone();
                                    if let Some(val) = requested_value.as_deref()
                                        && let Some(obj) = cmd_args.as_object_mut()
                                    {
                                        obj.insert("value".into(), json!(val));
                                    }
                                    c.canvas
                                        .interact_for_session_id(
                                            *session_id,
                                            command,
                                            cmd_args,
                                            Some(*round_id),
                                        )
                                        .map_err(tool_err)
                                }
                                AffordanceTarget::CanvasResume { session_id } => c
                                    .canvas
                                    .interact_for_session_id(*session_id, "resume", json!({}), None)
                                    .map_err(tool_err),
                                AffordanceTarget::CanvasClose { session_id } => {
                                    let closed = c
                                        .canvas
                                        .close_if_session(*session_id)
                                        .map_err(tool_err)?;
                                    Ok(json!({ "closed": closed }))
                                }
                                AffordanceTarget::SoundControl { action } => match *action {
                                    "replay" => {
                                        let pid = c.sessions.begin_presentation();
                                        let pres = c
                                            .commit_sound_over_youtube(false, || c.sounds.replay(pid))
                                            .map_err(tool_err)?;
                                        Ok(json!({ "status": "replaying", "pack_id": pres.pack_id }))
                                    }
                                    "different" => {
                                        let pid = c.sessions.begin_presentation();
                                        let lang = c.locale().ui_language;
                                        let (pres, _) = c
                                            .commit_sound_over_youtube(false, || {
                                                c.sounds.different_with_options(pid, false, &lang)
                                            })
                                            .map_err(tool_err)?;
                                        Ok(json!({ "status": "playing", "pack_id": pres.pack_id }))
                                    }
                                    "close" => {
                                        let (stopped, _) = c.sounds.close();
                                        Ok(json!({ "closed": stopped }))
                                    }
                                    _ => Ok(json!({})),
                                },
                                AffordanceTarget::SoundPack { pack_id } => {
                                    let Some(entry) = c.sounds.get_pack(pack_id) else {
                                        return Err(tool_err(
                                            "visible sound pack is no longer installed",
                                        ));
                                    };
                                    let pid = c.sessions.begin_presentation();
                                    let lang = c.locale().ui_language;
                                    let strict_disk = c.strict_disk_packs();
                                    let played = c
                                        .commit_sound_over_youtube_opt(true, || {
                                            c.sounds.play_pack_entry_with_image_if(
                                                pid,
                                                entry,
                                                &lang,
                                                "sounds",
                                                strict_disk,
                                                None,
                                                || true,
                                            )
                                        })
                                        .map_err(tool_err)?;
                                    Ok(json!({ "playing": played.is_some(), "pack_id": pack_id }))
                                }
                                AffordanceTarget::MusicControl { .. } => unreachable!(),
                                AffordanceTarget::YouTubeControl { action } => {
                                    let pb = c.youtube.control(action, None).map_err(tool_err)?;
                                    Ok(json!({ "action": action, "playback": pb }))
                                }
                                AffordanceTarget::TimerControl { timer_id, action } => match *action
                                {
                                    "pause" => {
                                        let t = c.timers.pause(timer_id).map_err(tool_err)?;
                                        Ok(json!({ "timer": t }))
                                    }
                                    "resume" => {
                                        let t = c.timers.resume(timer_id).map_err(tool_err)?;
                                        Ok(json!({ "timer": t }))
                                    }
                                    "cancel" => {
                                        let cancelled =
                                            c.timers.cancel(timer_id).map_err(tool_err)?;
                                        Ok(json!({ "cancelled": cancelled }))
                                    }
                                    _ => Ok(json!({})),
                                },
                                AffordanceTarget::OpenApp { app } => {
                                    let settings = c.settings.set_active_app(app).map_err(tool_err)?;
                                    Ok(json!({ "active_app": settings.active_app }))
                                }
                                AffordanceTarget::SelectOption { .. } => {
                                    Ok(json!({ "unhandled_option": true }))
                                }
                            }
                        })
                        .ok_or_else(|| {
                            AdkError::new(
                                ErrorComponent::Tool,
                                ErrorCategory::InvalidInput,
                                "quack.screen.stale_generation",
                                "Screen changed before screen.act executed; re-read visible affordances",
                            )
                        })??
                    };

                    let post_fp = VisibleScreenSnapshot::state_fingerprint(&c);
                    let post_gen = c.screen_generation();
                    let changed = post_fp != pre_fp;
                    if !changed {
                        log::info!(
                            event = "quack_screen_act",
                            foreground = snapshot.foreground.as_str(),
                            role = aff.role.as_str(),
                            outcome = "noop",
                            stale = false,
                            noop = true;
                            "screen.act produced no observable state change"
                        );
                        return Ok(json!({
                            "status": "noop",
                            "changed": false,
                            "id": aff.id,
                            "role": aff.role,
                            "screen_gen": post_gen,
                            "reason": "Action produced no observable state change",
                            "result": inner_result,
                        }));
                    }

                    log::info!(
                        event = "quack_screen_act",
                        foreground = snapshot.foreground.as_str(),
                        role = aff.role.as_str(),
                        outcome = "done",
                        stale = false,
                        noop = false;
                        "screen.act completed with verified state change"
                    );
                    Ok(json!({
                        "status": "done",
                        "changed": true,
                        "id": aff.id,
                        "role": aff.role,
                        "screen_gen": post_gen,
                        "result": inner_result,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Visible affordance ID (e1..e16) or unique label/command." },
                "action": { "type": "string", "enum": ["activate", "toggle", "set", "close", "patch"] },
                "value": { "type": "string", "description": "Optional value for slider, toggle, or patch." },
                "screen_gen": { "type": "integer", "description": "Optional screen generation fence from affordances(gen=N)." }
            },
            "required": ["id"]
        })));
    }
}
