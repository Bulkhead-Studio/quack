// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A single foreground-first view for cold starts, reconnects and silent screen changes.
//! The UI owns occlusion and visible controls. Services supply values, never visibility.
//! Without a UI (CLI previews) use the runtime's known routes and mark unpainted boards pending.

use crate::canvas::CanvasSessionSnapshot;
use crate::policy::{redact_live_context_text as clean, sanitize_text};
use crate::state::{DeviceSettings, FocusMode};
use crate::tools::{QuackRuntime, RuntimeContext};
use chrono::{Local, Utc};
use serde_json::Value;

/// A projection stamp, independent of the renderer. An unchanged frame publishes no event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenObservation {
    app: String,
    foreground: String,
    options: Vec<String>,
    canvas: (u64, u64, bool, String),
}

impl ScreenObservation {
    pub fn new(
        app: &str,
        overlay: &str,
        options: Vec<String>,
        canvas: (u64, u64, bool, String),
    ) -> Self {
        // The appliance's "clock" route is Home. Its "home" route is a private HA dashboard.
        let foreground = match overlay {
            "" => match app {
                "clock" => "home",
                "home" => "home_control",
                "apps" | "sounds" | "play" | "music" | "youtube" | "timers" | "weather"
                | "settings" | "photos" | "mirror" | "cameras" | "wake-words" => app,
                _ => "private",
            },
            "home_app" => "home_control",
            "notice" | "startup" | "night" | "clock_fullscreen" | "timer_ringing"
            | "confirmation" | "settings" | "controls" | "canvas" | "sounds_overlay" | "photos"
            | "mirror" | "cameras" | "jobs" | "companion" | "clock_editor" | "enrollment"
            | "volume" | "brightness" => overlay,
            _ => "private",
        };
        let options = if matches!(foreground, "apps" | "play" | "youtube" | "home") {
            // This runs at UI cadence. Bound here, redact once when producing context.
            options
                .into_iter()
                .take(8)
                .map(|value| sanitize_text(&value, 160))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            app: app.into(),
            foreground: foreground.into(),
            options,
            canvas,
        }
    }

    pub(crate) fn allows_sound_art(&self, active_sound: bool) -> bool {
        if active_sound {
            self.foreground == "sounds_overlay"
        } else {
            self.foreground == "sounds"
        }
    }
}

#[derive(Default)]
pub struct VisibleScreenSnapshot {
    pub(crate) app: String,
    pub(crate) foreground: String,
    pub(crate) private: bool,
    pub(crate) options: Vec<String>,
    pub(crate) canvas: Option<String>,
    pub(crate) board_visible: bool,
    pub(crate) resume: Option<String>,
    pub(crate) sound: Option<String>,
    pub(crate) library: Option<String>,
    pub(crate) music: Option<String>,
    pub(crate) youtube: Option<String>,
    pub(crate) ambient: Option<String>,
    pub(crate) timers: Vec<String>,
    pub(crate) weather: Option<String>,
    pub(crate) calendar: Option<String>,
    jobs: usize,
}

impl VisibleScreenSnapshot {
    pub(crate) fn capture(ctx: &RuntimeContext, settings: &DeviceSettings) -> Self {
        let surface = ctx.live_surface_state();
        let cs = ctx.canvas.snapshot();
        let sound = ctx.sounds.active();
        let observed = surface.observed.unwrap_or_else(|| {
            let overlay = if cs.active {
                "canvas"
            } else if sound.is_some() {
                "sounds_overlay"
            } else {
                ""
            };
            ScreenObservation::new(
                &settings.active_app,
                overlay,
                vec![],
                (
                    cs.session_id,
                    cs.round_id,
                    cs.parked,
                    cs.render_state.clone(),
                ),
            )
        });
        // Fail closed during the gap between a personal overlay opening and the next UI tick.
        let foreground = if settings.focus_mode == FocusMode::Sleep {
            "night"
        } else if surface.mirror_active {
            "mirror"
        } else if ctx.screensaver.with_playback_active_locked(|active| active) {
            "photos"
        } else if ctx.cameras.lock().unwrap().is_open() {
            "cameras"
        } else {
            observed.foreground.as_str()
        };
        let private = matches!(
            foreground,
            "mirror"
                | "photos"
                | "cameras"
                | "home_control"
                | "private"
                | "companion"
                | "enrollment"
                | "night"
        );
        let mut view = Self {
            app: observed.app,
            foreground: foreground.into(),
            private,
            ..Default::default()
        };
        if private {
            return view;
        }
        view.options = observed
            .options
            .into_iter()
            .map(|value| clean(&value, 56))
            .filter(|value| !value.is_empty())
            .collect();
        if observed.canvas
            == (
                cs.session_id,
                cs.round_id,
                cs.parked,
                cs.render_state.clone(),
            )
        {
            if foreground == "canvas" && cs.active {
                view.board_visible = cs.template_kind
                    == Some(crate::canvas_templates::TemplateKind::Board)
                    && matches!(cs.render_state.as_str(), "native" | "wpe_live");
                view.canvas = Some(canvas_description(ctx, &cs));
            } else if foreground == "home" && cs.parked {
                view.resume = Some(clean(&cs.title, 64));
            }
        }
        if foreground == "sounds"
            && let Some(filter) = surface.sounds_library_filter
        {
            let fresh = surface.sounds_library_packs_revision == Some(ctx.sounds.packs_revision());
            let ids = if fresh && !surface.sounds_library_visible_ids.is_empty() {
                format!(
                    ", visible=[{}]",
                    surface.sounds_library_visible_ids.join(", ")
                )
            } else {
                String::new()
            };
            view.library = Some(format!("{filter}{ids}"));
        }
        if let Some(p) = sound
            && (foreground == "sounds_overlay" || p.playing || foreground == "canvas")
        {
            let mut desc = format!(
                "{} (id={}, cat={}, photo={}/{}, take={}, playing={})",
                clean(&p.title, 64),
                clean(&p.pack_id, 48),
                clean(p.category.as_deref().unwrap_or("everyday"), 32),
                p.image_index + 1,
                p.image_count.max(1),
                clean(&p.take_id, 48),
                p.playing
            );
            if let Some(v) = p.variant_label.as_deref().filter(|v| !v.trim().is_empty()) {
                desc.push_str(&format!(" [variant={}]", clean(v, 48)));
            }
            if let Some(bed) = p.ambient_bed.as_deref().filter(|b| !b.trim().is_empty()) {
                desc.push_str(&format!(", ambient_bed={}", clean(bed, 48)));
            }
            view.sound = Some(desc);
        }
        let np = ctx.music.now_playing();
        if !np.title.trim().is_empty() && (np.playing || np.paused) {
            let mut desc = clean(&np.title, 80);
            if !np.artist.trim().is_empty() {
                desc.push_str(&format!(" — {}", clean(&np.artist, 64)));
            }
            let state = if np.paused { "paused" } else { "playing" };
            let src = if np.source_label.trim().is_empty() {
                String::new()
            } else {
                format!(", source={}", clean(&np.source_label, 48))
            };
            let lyrics = if np.lyrics_visible {
                ", lyrics=open"
            } else {
                ""
            };
            view.music = Some(format!("{desc} ({state}{src}{lyrics})"));
        }
        let yt = ctx.youtube.playback_state();
        use crate::youtube::YouTubeStatus;
        if matches!(yt.status, YouTubeStatus::Playing | YouTubeStatus::Paused)
            && let Some(title) = yt.title.as_deref().filter(|s| !s.trim().is_empty())
        {
            let state = if yt.status == YouTubeStatus::Paused {
                "paused"
            } else {
                "playing"
            };
            let channel = yt
                .channel
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|c| format!(" — {}", clean(c, 48)))
                .unwrap_or_default();
            view.youtube = Some(format!(
                "{}{channel} ({state}, {}s/{}s)",
                clean(title, 80),
                yt.position_secs,
                yt.duration_secs
            ));
        }
        let amb = ctx.ambient.state();
        if amb.active {
            let label = amb
                .label
                .or(amb.preset_id)
                .unwrap_or_else(|| "Ambient".into());
            let state = if amb.continuous {
                "continuous"
            } else {
                "sleep timer"
            };
            view.ambient = Some(format!("{} ({state})", clean(&label, 48)));
        }
        view.timers = ctx
            .timers
            .list()
            .into_iter()
            .map(|t| {
                let pause = if t.is_paused() { ", paused" } else { "" };
                let label = if t.label.trim().is_empty() {
                    "Timer"
                } else {
                    &t.label
                };
                format!("{} ({}s left{pause})", clean(label, 32), t.remaining_secs())
            })
            .collect();
        view.jobs = ctx.jobs.list_visible(None, None, false).active_count;
        view.weather = ctx.weather.snapshot().map(|w| {
            let mut s = format!(
                "{}: {:.0}°{}, {}",
                clean(&w.location, 48),
                w.temperature,
                w.unit,
                clean(&w.condition, 40)
            );
            if let Some(today) = w.daily.first() {
                s.push_str(&format!(" (hi {:.0}° / lo {:.0}°)", today.high, today.low));
            }
            if w.rain_expected_soon() {
                s.push_str(", rain soon");
            }
            s
        });
        view.calendar = ctx
            .calendar
            .cached_next(Utc::now())
            .map(|e| format!("{} ({})", clean(&e.title, 96), clean(&e.when_label, 48)));
        view
    }

    pub(crate) fn header(&self) -> String {
        let mut parts = vec![format!("foreground={}", self.foreground)];
        if self.private {
            parts.push("privacy=personal_redacted".into());
        } else {
            if self.foreground == "home" || self.foreground == "clock_fullscreen" {
                parts.push(format!("clock={}", Local::now().format("%H:%M")));
            }
            if let Some(title) = &self.resume {
                parts.push(format!("resume_board={title}"));
            }
            if !self.options.is_empty() {
                parts.push(format!("options=[{}]", self.options.join(", ")));
            }
            if self.foreground == "canvas" && self.canvas.is_none() {
                parts.push("render=loading".into());
            }
        }
        parts.join(" | ")
    }

    pub fn delta(&self) -> String {
        let header = self.header();
        if self.private {
            return header;
        }
        let mut parts = vec![header];
        parts.push(format!("active_app={}", self.app));
        if let Some(canvas) = &self.canvas {
            parts.push(format!("active_canvas={canvas}"));
        }
        if let Some(library) = &self.library {
            parts.push(format!("sounds_library=({library})"));
        }
        if matches!(self.foreground.as_str(), "home" | "weather")
            && let Some(weather) = &self.weather
        {
            parts.push(format!("weather={weather}"));
        }
        if self.foreground == "home"
            && let Some(event) = &self.calendar
        {
            parts.push(format!("calendar_next={event}"));
        }
        let mut background = Vec::new();
        if !self.timers.is_empty() {
            let timers = self
                .timers
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let line = format!("timers=[{timers}]");
            if matches!(self.foreground.as_str(), "timers" | "timer_ringing") {
                parts.push(line);
            } else {
                background.push(line);
            }
        }
        for (page, name, item) in [
            ("sounds_overlay", "sound", &self.sound),
            ("music", "music", &self.music),
            ("youtube", "youtube", &self.youtube),
            ("ambient", "ambient", &self.ambient),
        ] {
            if let Some(item) = item {
                let line = format!("{name}={item}");
                if self.foreground == page {
                    parts.push(line);
                } else {
                    background.push(line);
                }
            }
        }
        if self.jobs > 0 {
            background.push(format!("jobs={}", self.jobs));
        }
        if !background.is_empty() {
            parts.push(format!("background={}", background.join(" | ")));
        }
        // Match the transport cap before diffing. No redraw is sent for invisible tail changes.
        sanitize_text(&parts.join(" | "), 1023)
    }
}

fn canvas_description(ctx: &RuntimeContext, cs: &CanvasSessionSnapshot) -> String {
    let board = cs.template_kind == Some(crate::canvas_templates::TemplateKind::Board);
    let title = clean(&cs.title, 64);
    let render = cs.render_state.as_str();
    if !matches!(render, "native" | "wpe_live") {
        return format!("{title} (render={render}, content unavailable)");
    }
    let commands = cs
        .commands
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let mut desc = format!(
        "{title} (render={render}, stay_on={}, round_id={}, commands=[{commands}]",
        cs.stay_on, cs.round_id
    );
    if !board && cs.payload.is_some() {
        desc.push_str(&format!(
            ", round={}/{}, score={}",
            cs.round_index + 1,
            cs.total_rounds.max(1),
            cs.score
        ));
    }
    let visible = QuackRuntime::format_canvas_visible_content(cs);
    if !visible.is_empty() {
        desc.push_str(&format!(", visible={{{visible}}}"));
    }
    if !board
        && let Some(inbox) = ctx.voice_inbox.latest_canvas_state()
        && inbox.session_id == cs.session_id.to_string()
        && inbox.round_id == cs.round_id
        && inbox.payload != cs.latest_ui_state
    {
        let (summary, _) = QuackRuntime::format_redacted_canvas_ui_state(&inbox.payload);
        if !summary.is_empty() {
            desc.push_str(&format!(", live_ui={{{summary}}}"));
        }
    }
    desc.push(')');
    desc
}

/// Never truncate the JSON blob up front. Prioritize progress and current step over long lists.
pub fn board_content(state: &Value) -> String {
    let mut parts = Vec::new();
    let text = |v: &Value, cap| clean(v.as_str().unwrap_or(""), cap);
    if let Some(n) = state["step"].as_u64() {
        parts.push(format!(
            "step={n}/{} {} {}",
            state["total"],
            text(&state["current"]["id"], 48),
            text(&state["current"]["heading"], 64)
        ));
    }
    parts.push(format!(
        "scale={}, units={}",
        state["scale"],
        text(&state["units"], 20)
    ));
    if let Some(checked) = state["checked"].as_array() {
        let ids = checked.iter().map(|v| text(v, 48)).collect::<Vec<_>>();
        parts.push(format!("checked=[{}]", sanitize_text(&ids.join(","), 96)));
    }
    if let Some(seconds) = state["current"]["timer_secs"].as_u64() {
        parts.push(format!("timer={seconds}s"));
    }
    if let Some(timers) = state["timers"].as_object()
        && !timers.is_empty()
    {
        parts.push(format!(
            "timer_steps={}",
            sanitize_text(&timers.keys().cloned().collect::<Vec<_>>().join(","), 72)
        ));
    }
    if !state["current"]["body"].is_null() {
        parts.push(text(&state["current"]["body"], 160));
    }
    if state["current"]["detail"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        parts.push(text(&state["current"]["detail"], 90));
    }
    if !state["next"].is_null() {
        parts.push(format!("next={}", text(&state["next"], 48)));
    }
    if let Some(rows) = state["rows"].as_array() {
        let mut used = parts.iter().map(|s| s.chars().count() + 2).sum::<usize>();
        for row in rows {
            if used > 510 {
                parts.push("…".into());
                break;
            }
            let label = format!(
                "{}:{} {}",
                text(&row[0], 48),
                text(&row[1], 40),
                text(&row[2], 32)
            );
            used += label.chars().count() + 2;
            parts.push(label);
        }
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::CallerPrincipal;
    use crate::tools::QuackRuntimeConfig;
    use serde_json::json;

    #[tokio::test]
    async fn visible_screen_tracks_only_installed_rounds_and_resumes_after_occlusion() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let ctx = &rt.ctx;
        let observe = |overlay| {
            ctx.observe_screen(ScreenObservation::new(
                "clock",
                overlay,
                vec![],
                ctx.canvas.presentation_key(),
            ))
        };
        observe("");
        let mut events = ctx.events.subscribe();
        observe("");
        assert!(
            events.try_recv().is_err(),
            "an unchanged display must not emit an event"
        );
        ctx.canvas
            .set_generator(std::sync::Arc::new(crate::canvas::FixtureCanvasGenerator));
        let shown = rt
            .invoke(
                CallerPrincipal::TouchUi,
                "canvas.show",
                json!({
                    "brief":"Sunday breakfast", "template_kind":"board", "wait":true
                }),
            )
            .await;
        assert!(shown.ok, "{:?}", shown.output);
        // Both service activation and even an acknowledged render are insufficient behind a modal.
        assert!(!rt.live_screen_context_delta().contains("flour"));
        observe("canvas");
        let delta = rt.live_screen_context_delta();
        assert!(
            delta.contains("render=loading") && !delta.contains("flour"),
            "{delta}"
        );
        let render = |mode| {
            let (sid, rid, ..) = ctx.canvas.presentation_key();
            ctx.canvas.set_render_state(sid, rid, mode);
            observe("canvas");
        };
        render("failed");
        assert!(!rt.prompt_preview_cached(None).contains("Plain flour"));
        render("native");
        let delta = rt.live_screen_context_delta();
        assert!(
            delta.contains("foreground=canvas")
                && delta.contains("120 g")
                && !delta.contains("score="),
            "{delta}"
        );
        assert!(!ctx.screen_eye_surface_authorization().1);
        ctx.canvas
            .interact("scale", json!({"value":2}), None)
            .unwrap();
        ctx.canvas
            .interact("check", json!({"id":"flour"}), None)
            .unwrap();
        ctx.canvas.interact("next_step", json!({}), None).unwrap();
        ctx.canvas.interact("start_timer", json!({}), None).unwrap();
        assert!(!rt.live_screen_context_delta().contains("240 g"));
        render("wpe_live");
        let delta = rt.live_screen_context_delta();
        assert!(delta.chars().count() <= 1024);
        let setup = rt.prompt_preview_cached(None);
        for field in [
            "step=2/3",
            "render=wpe_live",
            "checked=[flour]",
            "240 g",
            "First side",
        ] {
            assert!(
                delta.contains(field) && setup.contains(field),
                "{field}: {delta}"
            );
        }
        observe("timer_ringing");
        let alert = rt.live_screen_context_delta();
        assert!(
            alert.contains("foreground=timer_ringing") && !alert.contains("flour"),
            "{alert}"
        );
        observe("canvas");
        assert!(rt.live_screen_context_delta().contains("240 g"));
        ctx.canvas
            .interact("cancel_timer", json!({}), None)
            .unwrap();
        let session = ctx.canvas.presentation_key().0;
        assert!(ctx.canvas.park_if_idle(
            session,
            std::time::Instant::now() + std::time::Duration::from_secs(2702)
        ));
        observe("");
        let home = rt.live_screen_context_delta();
        assert!(
            home.contains("foreground=home")
                && home.contains("resume_board=")
                && !home.contains("flour"),
            "{home}"
        );
    }

    #[test]
    fn stale_observation_cannot_enqueue_after_foreground_changes() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let ctx = &rt.ctx;
        let key = ctx.canvas.presentation_key();
        ctx.observe_screen(ScreenObservation::new("clock", "", vec![], key.clone()));
        let previous = ctx.screen_generation();
        ctx.observe_screen(ScreenObservation::new("clock", "mirror", vec![], key));
        assert_eq!(
            ctx.with_screen_generation(previous, || panic!("stale screen sent")),
            None::<()>
        );
        assert_eq!(
            ctx.with_screen_generation(ctx.screen_generation(), || true),
            Some(true)
        );
    }

    #[tokio::test]
    async fn visible_screen_projects_redacted_creative_labels_only_after_a_real_frame() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let ctx = &rt.ctx;
        ctx.canvas
            .set_generator(std::sync::Arc::new(crate::canvas::FixtureCanvasGenerator));
        let shown = rt
            .invoke(
                CallerPrincipal::TouchUi,
                "canvas.show",
                json!({
                    "brief":"Drawing palette", "creative":true, "wait":true
                }),
            )
            .await;
        assert!(shown.ok, "{:?}", shown.output);
        let (sid, rid, ..) = ctx.canvas.presentation_key();
        ctx.canvas
            .handle_bridge_event(
                "state",
                Some(rid),
                None,
                json!({
                    "visible":"Purple selected · private@example.com", "password":"hidden-field"
                }),
            )
            .unwrap();
        assert!(!rt.live_screen_context_delta().contains("Purple"));
        ctx.canvas.set_render_state(sid, rid, "wpe_live");
        ctx.observe_screen(ScreenObservation::new(
            "clock",
            "canvas",
            vec![],
            ctx.canvas.presentation_key(),
        ));
        let delta = rt.live_screen_context_delta();
        assert!(delta.contains("Purple selected"), "{delta}");
        assert!(!delta.contains("private@example.com") && !delta.contains("hidden-field"));
    }

    #[test]
    fn private_and_unknown_surfaces_refuse_options_and_art() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        for (app, overlay) in [
            ("home", ""),
            ("clock", "photos"),
            ("play", "companion"),
            ("clock", "cameras"),
            ("clock", "mirror"),
            ("clock", "home_app"),
            ("clock", "unknown"),
        ] {
            rt.ctx.observe_screen(ScreenObservation::new(
                app,
                overlay,
                vec!["Hidden".into()],
                Default::default(),
            ));
            let delta = rt.live_screen_context_delta();
            assert!(
                !delta.contains("Hidden") && delta.contains("personal_redacted"),
                "{delta}"
            );
            assert!(!rt.ctx.screen_eye_surface_authorization().1);
        }
        rt.ctx.observe_screen(ScreenObservation::new(
            "youtube",
            "",
            vec!["Sunrise".into(), "private@example.com".into()],
            Default::default(),
        ));
        let delta = rt.live_screen_context_delta();
        assert!(
            delta.contains("Sunrise") && !delta.contains("private@example.com"),
            "{delta}"
        );
    }
}
