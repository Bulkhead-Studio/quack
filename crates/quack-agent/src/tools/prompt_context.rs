// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use chrono::{Local, Utc};
use serde_json::{Value, json};

use super::home::{HOME_PROMPT_CACHE_TTL, MAX_PROMPT_HOME_ENTITIES};
use super::runtime::QuackRuntime;
use crate::prompt::PromptContextSnapshot;
use crate::state::{HomeEntity, normalize_lang_tag};

impl QuackRuntime {
    /// Extract compact, redacted visible content for the current round/scene/step of an active Canvas
    /// so Gemini Live can see the exact choices, cards, story text, or step instructions on screen.
    /// Prompt/body and selectable choice/branch IDs are budgeted separately so long prompts can never
    /// crowd out selectable IDs.
    /// Deterministically scrub a Canvas `latest_ui_state` JSON value field-by-field using a
    /// fail-closed safe-key allowlist (dropping unknown keys like `Authorization`, `PIN`,
    /// credentials, IPs, phones, emails, URLs, or paths by default), passing every isolated
    /// string leaf through `redact_live_context_text`, hashing the ENTIRE redacted payload into
    /// a deterministic 32-bit FNV-1a digest (no early item/char cutoff before hashing), and
    /// capping the displayed summary to 200 chars + `[#{digest:08x}]` when truncated.
    pub fn format_redacted_canvas_ui_state(val: &Value) -> (String, u32) {
        fn is_allowed_canvas_ui_key(raw: &str) -> bool {
            let norm = raw.trim().to_ascii_lowercase();
            const SAFE_KEYS: &[&str] = &[
                "prompt",
                "question",
                "title",
                "subtitle",
                "heading",
                "body",
                "label",
                "text",
                "message",
                "status",
                "phase",
                "stage",
                "mode",
                "scene",
                "step",
                "round",
                "score",
                "progress",
                "selected",
                "choice",
                "choices",
                "option",
                "options",
                "answer",
                "answers",
                "hint",
                "feedback",
                "result",
                "winner",
                "turn",
                "level",
                "count",
                "total",
                "completed",
                "done",
                "active",
                "matched",
                "revealed",
                "remaining",
                "timer",
                "seconds",
                "item",
                "items",
                "card",
                "cards",
                "animal",
                "sound",
                "pack",
                "category",
                "color",
                "shape",
                "word",
                "letter",
                "number",
                "index",
                "id",
                "name",
            ];
            SAFE_KEYS.contains(&norm.as_str())
        }

        struct HashAndPreview {
            digest: u32,
            has_any: bool,
            preview: String,
            preview_chars: usize,
            needs_digest_tag: bool,
        }

        impl HashAndPreview {
            fn new() -> Self {
                Self {
                    digest: 0x811c_9dc5,
                    has_any: false,
                    preview: String::new(),
                    preview_chars: 0,
                    needs_digest_tag: false,
                }
            }

            fn feed_bytes(&mut self, bytes: &[u8]) {
                for b in bytes {
                    self.digest ^= u32::from(*b);
                    self.digest = self.digest.wrapping_mul(0x0100_0193);
                }
            }

            fn push_field(&mut self, type_tag: u8, prefix: &str, value: &str) {
                if value.is_empty() {
                    return;
                }
                // Structural type-tagged NUL/RS/US framing ensures distinct JSON types (`1` vs
                // `"1"`) and trees (`text="ready, title=done"` vs `{text, title}`) never collide.
                self.feed_bytes(&[0x1e, type_tag]);
                self.feed_bytes(prefix.as_bytes());
                self.feed_bytes(&[0x1f]);
                self.feed_bytes(value.as_bytes());
                self.feed_bytes(&[0x00]);
                if type_tag != b's' || value.contains(',') || value.contains('=') {
                    self.needs_digest_tag = true;
                }
                let entry = if prefix.is_empty() {
                    value.to_string()
                } else {
                    format!("{prefix}={value}")
                };
                let sep = if self.has_any { ", " } else { "" };
                self.has_any = true;
                if self.preview_chars >= 200 {
                    self.needs_digest_tag = true;
                    return;
                }
                let sep_len = sep.chars().count();
                let entry_len = entry.chars().count();
                if self.preview_chars + sep_len + entry_len <= 200 {
                    self.preview.push_str(sep);
                    self.preview.push_str(&entry);
                    self.preview_chars += sep_len + entry_len;
                } else {
                    let avail = 200usize.saturating_sub(self.preview_chars);
                    if avail > sep_len {
                        self.preview.push_str(sep);
                        let take_n = avail - sep_len;
                        self.preview.extend(entry.chars().take(take_n));
                        self.preview_chars = 200;
                    }
                    self.needs_digest_tag = true;
                }
            }
        }

        // Iterative DFS traversal so arbitrarily deep allowlisted JSON trees are never dropped
        // and never risk call-stack overflow.
        let mut acc = HashAndPreview::new();
        let mut stack: Vec<(&Value, String)> = vec![(val, String::new())];
        while let Some((cur, prefix)) = stack.pop() {
            match cur {
                Value::Null => {}
                Value::Bool(b) => acc.push_field(b'b', &prefix, if *b { "true" } else { "false" }),
                Value::Number(n) => acc.push_field(b'n', &prefix, &n.to_string()),
                Value::String(s) => {
                    let clean = crate::policy::redact_live_context_text(s, s.chars().count().max(1));
                    acc.push_field(b's', &prefix, &clean);
                }
                Value::Array(arr) => {
                    for (idx, elem) in arr.iter().enumerate().rev() {
                        let elem_prefix = if prefix.is_empty() {
                            format!("[{idx}]")
                        } else {
                            format!("{prefix}[{idx}]")
                        };
                        stack.push((elem, elem_prefix));
                    }
                }
                Value::Object(map) => {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    for k in keys.into_iter().rev() {
                        if !is_allowed_canvas_ui_key(k) {
                            continue;
                        }
                        let clean_k = k.trim().to_ascii_lowercase();
                        let next_prefix = if prefix.is_empty() {
                            clean_k
                        } else {
                            format!("{prefix}.{clean_k}")
                        };
                        if let Some(v) = map.get(k) {
                            stack.push((v, next_prefix));
                        }
                    }
                }
            }
        }
        if !acc.has_any {
            return (String::new(), 0);
        }
        let summary = if acc.needs_digest_tag {
            let trimmed = acc.preview.trim_end_matches([',', ' ']);
            format!("{trimmed} [#{:08x}]", acc.digest)
        } else {
            acc.preview
        };
        (summary, acc.digest)
    }

    pub(crate) fn format_canvas_visible_content(
        cs: &crate::canvas::CanvasSessionSnapshot,
    ) -> String {
        if cs.payload.is_none()
            && let Some(text) = cs.latest_ui_state["visible"].as_str()
        {
            return crate::policy::redact_live_context_text(text, 480);
        }
        let (ui_state_clean, _) = Self::format_redacted_canvas_ui_state(&cs.latest_ui_state);
        let ui_state_summary = (!ui_state_clean.is_empty()).then_some(ui_state_clean);
        let Some(ref payload) = cs.payload else {
            return ui_state_summary
                .map(|s| format!("ui_state={s}"))
                .unwrap_or_default();
        };
        if cs.completed && !matches!(payload, crate::canvas_templates::FastPackPayload::Board(_)) {
            let [again, done] = cs.finish_choices();
            return format!("completed=true choices=[1:{again}, 2:{done}]");
        }
        let idx = cs.round_index as usize;
        let base = match payload {
            crate::canvas_templates::FastPackPayload::ChoiceQuiz(q) => {
                let Some(round) = q.rounds.get(idx) else {
                    return ui_state_summary
                        .map(|s| format!("ui_state={s}"))
                        .unwrap_or_default();
                };
                let prompt = crate::policy::redact_live_context_text(&round.prompt, 64);
                let choices = round
                    .choices
                    .iter()
                    .take(6)
                    .enumerate()
                    .map(|(i, c)| {
                        let lbl = crate::policy::redact_live_context_text(&c.label, 24);
                        format!("{}:{lbl}", i + 1)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let bounded_choices = crate::policy::redact_live_context_text(&choices, 560);
                if bounded_choices.is_empty() {
                    format!("prompt={prompt}")
                } else {
                    format!("prompt={prompt}; choices=[{bounded_choices}]")
                }
            }
            crate::canvas_templates::FastPackPayload::MemoryGrid(m) => {
                // Face-down card labels and the permutation are private to the game.
                // Only the numbering shown on the board is valid speech evidence.
                let open = cs
                    .memory_revealed
                    .iter()
                    .filter(|i| **i < m.pairs.len() * 2)
                    .map(|i| (i + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "cards=1..{}, face_up=[{open}], matched={}/{}",
                    m.pairs.len() * 2,
                    cs.memory_matched.len() / 2,
                    m.pairs.len()
                )
            }
            crate::canvas_templates::FastPackPayload::SpotlightStory(s) => {
                let Some(scene) = s.scenes.get(idx) else {
                    return ui_state_summary
                        .map(|s| format!("ui_state={s}"))
                        .unwrap_or_default();
                };
                let heading = crate::policy::redact_live_context_text(&scene.heading, 36);
                let body = crate::policy::redact_live_context_text(&scene.body, 64);
                let choices = scene
                    .choices
                    .iter()
                    .take(4)
                    .enumerate()
                    .map(|(i, c)| {
                        let lbl = crate::policy::redact_live_context_text(&c.label, 24);
                        format!("{}:{lbl}", i + 1)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let bounded_choices = crate::policy::redact_live_context_text(&choices, 380);
                if bounded_choices.is_empty() {
                    format!("scene={heading}: {body}")
                } else {
                    format!("scene={heading}: {body}; branches=[{bounded_choices}]")
                }
            }
            crate::canvas_templates::FastPackPayload::Board(_) => {
                return cs
                    .board_summary()
                    .as_ref()
                    .map(crate::screen_context::board_content)
                    .unwrap_or_default();
            }
        };
        if let Some(ui) = ui_state_summary {
            format!("{base}; ui_state={ui}")
        } else {
            base
        }
    }

    /// Compact single-line summary of the live screen & media state for mid-session silent voice updates.
    /// Never contains personal photo filenames, album PII, or camera URLs/credentials.
    pub fn live_screen_context_delta(&self) -> String {
        crate::screen_context::VisibleScreenSnapshot::capture(&self.ctx, &self.ctx.settings.get())
            .delta()
    }

    pub fn board_visible(&self) -> bool {
        self.ctx.canvas.is_active()
            && crate::screen_context::VisibleScreenSnapshot::capture(
                &self.ctx,
                &self.ctx.settings.get(),
            )
            .board_visible
    }

    pub fn stage_led_game_visible(&self) -> bool {
        self.ctx.canvas.is_stage_led_game_active()
            && crate::screen_context::VisibleScreenSnapshot::capture(
                &self.ctx,
                &self.ctx.settings.get(),
            )
            .canvas
            .is_some()
    }

    /// Assemble the system prompt, refreshing the Home listing on a stale or cold cache.
    pub fn prompt_preview(&self, query_hint: Option<&str>) -> String {
        self.prompt_preview_with_wake_hint(query_hint, None)
    }

    /// Assemble the system prompt with an optional opening-language hint from the triggering wake word.
    pub fn prompt_preview_with_wake_hint(
        &self,
        query_hint: Option<&str>,
        wake_language_hint: Option<&str>,
    ) -> String {
        let entities = self.ctx.home_entities_cached(HOME_PROMPT_CACHE_TTL);
        self.assemble_prompt(query_hint, wake_language_hint, entities)
            .0
    }

    /// Assemble a live voice prompt without waiting for Home Assistant. On a cold cache, the
    /// registered `home_control(action="list")` tool can discover entity IDs during the turn.
    pub fn prompt_preview_cached(&self, query_hint: Option<&str>) -> String {
        self.assemble_prompt(query_hint, None, self.ctx.cached_home_entities())
            .0
    }

    /// Assemble a live voice prompt without blocking on Home Assistant, carrying an optional wake hint.
    pub fn prompt_preview_cached_with_wake_hint(
        &self,
        query_hint: Option<&str>,
        wake_language_hint: Option<&str>,
    ) -> String {
        self.assemble_prompt(
            query_hint,
            wake_language_hint,
            self.ctx.cached_home_entities(),
        )
        .0
    }

    /// Return the exact admitted screen state alongside setup, so a change during connect
    /// cannot be mistaken for a frame already delivered to the provider.
    pub fn voice_prompt_and_screen(&self, wake_language_hint: Option<&str>) -> (String, String) {
        self.assemble_prompt(None, wake_language_hint, self.ctx.cached_home_entities())
    }

    fn assemble_prompt(
        &self,
        query_hint: Option<&str>,
        wake_language_hint: Option<&str>,
        entities: Vec<HomeEntity>,
    ) -> (String, String) {
        let settings = self.ctx.settings.get();
        let screen = crate::screen_context::VisibleScreenSnapshot::capture(&self.ctx, &settings);
        let screen_header = screen.header();
        let delta = screen.delta();
        let device_telemetry = Some(format!(
            "vol={}%, bright={}%, {}",
            settings.volume,
            settings.brightness,
            self.ctx.orientation_snapshot().active_stance
        ));
        let active_youtube_chapters = (!screen.private)
            .then(|| self.ctx.youtube.compact_chapters_for_prompt())
            .flatten();
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let recent_timeline = if screen.private {
            Vec::new()
        } else {
            self.ctx.events.recent_screen_moments(6, now_ms)
        };
        let sounds_packs = self
            .ctx
            .sounds
            .list_packs()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let sounds_digest = self.ctx.pack_index.category_digest(6).ok().and_then(
            |(cats, recent)| {
                if cats.is_empty() {
                    return None;
                }
                let cat_str = cats
                    .iter()
                    .map(|(k, n)| format!("{k}:{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let recent_str = if recent.is_empty() {
                    String::new()
                } else {
                    format!(" | recent/custom=[{}]", recent.join(", "))
                };
                let browse_str = screen.library.as_ref().map(|filter| format!(" | browsing=({filter})"))
                    .unwrap_or_default();
                Some(format!("categories=({cat_str}){recent_str}{browse_str}"))
            },
        );
        let home_entities = self
            .ctx
            .voice_visible_home_entities(entities)
            .into_iter()
            .take(MAX_PROMPT_HOME_ENTITIES)
            .map(|e| format!("{} ({}: {})", e.entity_id, e.friendly_name, e.state))
            .collect();

        let photos_summary = self.ctx.screensaver.prompt_summary_line(&settings);
        let now_unix = Utc::now().timestamp().max(0) as u64;
        let family_summary = self
            .ctx
            .family_link
            .prompt_summary_line(Local::now().date_naive(), now_unix);

        let voice_memory_mode = if self.ctx.voice_memory.enabled() {
            Some("personal".to_string())
        } else if self.ctx.voice_memory.room_listening() {
            Some("room".to_string())
        } else {
            None
        };
        let locale = self.ctx.locale().normalized();
        // Suppress generic English ("Hey Quack") wake bias in multilingual households so
        // non-English utterances aren't nudged toward English.
        let effective_wake_hint = wake_language_hint
            .map(normalize_lang_tag)
            .filter(|h| !h.is_empty())
            .filter(|h| !(locale.follow_spoken_language && locale.spoken_languages.len() > 1 && h == "en"));
        let snap = PromptContextSnapshot {
            room: self.ctx.room.clone(),
            local_time: Local::now().to_rfc3339(),
            active_app: screen.app,
            clock_face: settings.clock_face.as_str().to_string(),
            focus_mode: settings.focus_mode,
            muted: settings.muted,
            active_sound: screen.sound,
            active_timers: screen.timers,
            sounds_packs,
            sounds_digest,
            background_jobs: self.ctx.jobs.prompt_summaries(5),
            calendar_next: screen.calendar,
            home_entities,
            photos_summary,
            family_summary,
            active_canvas: screen.canvas,
            device_telemetry,
            active_music: screen.music,
            active_youtube: screen.youtube,
            active_youtube_chapters,
            active_cameras: (screen.foreground == "cameras").then(|| "Camera Wall open".into()),
            weather_summary: screen.weather,
            active_ambient: screen.ambient,
            recent_timeline,
            locale,
            wake_language_hint: effective_wake_hint,
            voice_memory_mode,
            web_search_enabled: self.web_search_configured(),
        };
        let prompt = self.ctx.prompts.assemble_with_screen(
            &snap,
            &self.ctx.memory,
            query_hint,
            Some(&screen_header),
        );
        (prompt, delta)
    }

    /// Build a live device snapshot JSON payload.
    pub fn snapshot_json(&self) -> Value {
        let settings = self.ctx.settings.get();
        let home_configured = self.home_configured();
        let stage_background = self
            .ctx
            .characters
            .effective_stage_background(&settings.active_character_id, settings.character_visible);
        let jobs = self.ctx.jobs.list(None, None);
        let mut out = json!({
            "timestamp": Utc::now().to_rfc3339(),
            "settings": settings,
            "stage_background": stage_background,
            "characters": self.ctx.characters.list_with_lead(
                &settings.active_character_id,
                settings.effective_lead_character_id(),
                settings.character_visible,
                &settings.disabled_characters,
            ),
            "undo_depth": self.ctx.settings.undo_depth(),
            "apps": self.ctx.available_apps(),
            "home_configured": home_configured,
            "timers": self.ctx.timers.list(),
            "active_sound": self.ctx.sounds.active(),
            "active_sound_decoded_bytes": self.ctx.sounds.active_decoded_bytes(),
            "preloaded_packs_count": self.ctx.sounds.preloaded_packs_count(),
            "sounds_packs_count": self.ctx.sounds.list_packs().len(),
            "youtube": self.ctx.youtube.playback_state(),
            "screensaver": self.ctx.screensaver.compact_summary(&settings),
            "canvas": self.ctx.canvas.snapshot().summary_json(),
            "active_jobs_count": jobs.active_count,
            "ready_jobs_count": jobs.ready_count,
            "jobs": jobs.jobs,
            "session": self.ctx.sessions.status(),
        });
        if let Some(ev) = self.ctx.calendar.cached_next(Utc::now()) {
            out["calendar_next"] = serde_json::to_value(ev).unwrap();
        }
        out
    }
}
