// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bind a spoken answer to the game revision visible at speech onset. Named
//! games and explicit drawings can also open a new activity, but only from a
//! complete, admitted request. All actions still pass through FamilyVoice.

use crate::canvas::{BUILTIN_GUESS_SOUND_ID, match_builtin_shortcut, quiz_request};
use crate::screen_context::VisibleScreenSnapshot;
use crate::tools::QuackRuntime;
use serde_json::{Value, json};

#[derive(Clone, Copy, Default)]
pub enum ActivityInput {
    #[default]
    Unbound,
    Outside,
    SoundRequest(uuid::Uuid),
    Presented {
        session: u64,
        round: u64,
        screen_gen: u64,
    },
}

pub struct ActivityAction {
    pub tool: &'static str,
    pub args: Value,
}

impl ActivityInput {
    /// The first piece of speech owns this binding, including an empty screen.
    /// A touch or a replacement game during ASR cannot change what 'two' meant.
    pub fn bind(&mut self, runtime: &QuackRuntime) {
        if matches!(self, Self::Unbound) {
            *self = Self::Outside;
            if let Some(id) = runtime.ctx.sound_requests.bind_voice(
                runtime.ctx.sessions.current_presentation_id(),
                runtime.ctx.sessions.current_turn_id(),
            ) {
                *self = Self::SoundRequest(id);
                return;
            }
            if let Some((session, round)) = runtime.ctx.canvas.game_revision() {
                let snap =
                    VisibleScreenSnapshot::capture(&runtime.ctx, &runtime.ctx.settings.get());
                if snap.canvas.is_some() {
                    *self = Self::Presented {
                        session,
                        round,
                        screen_gen: snap.screen_gen,
                    };
                }
            }
        }
    }

    pub fn presented(self) -> bool {
        matches!(self, Self::Presented { .. })
    }

    pub fn waits_for_answer(self) -> bool {
        self.presented() || matches!(self, Self::SoundRequest(_))
    }

    pub fn screen_gen(self) -> Option<u64> {
        match self {
            Self::Presented { screen_gen, .. } => Some(screen_gen),
            _ => None,
        }
    }

    /// True only when this turn bound to a live game at speech onset AND that exact
    /// `(session_id, round_id, screen_gen)` is still the visible foreground game right now.
    pub fn matches_live_game_revision(self, runtime: &QuackRuntime) -> bool {
        matches!(self, Self::Presented { session, round, screen_gen }
            if runtime.ctx.canvas.game_revision() == Some((session, round))
                && VisibleScreenSnapshot::capture(&runtime.ctx, &runtime.ctx.settings.get())
                    .screen_gen
                    == screen_gen)
    }

    pub fn resolve(self, runtime: &QuackRuntime, text: &str) -> Option<ActivityAction> {
        if text.is_empty() || text.len() > 512 {
            return None;
        }
        if let Self::SoundRequest(id) = self
            && let Some(send) = crate::sound_requests::spoken_answer(text)
        {
            return Some(ActivityAction {
                tool: "sounds.answer_request",
                args: json!({"offer":id.to_string(),"send":send}),
            });
        }
        let mut switch = None;
        if let Self::Presented { session, round, .. } = self {
            let snap = runtime.ctx.canvas.snapshot();
            if (session, round) != (snap.session_id, snap.round_id) || !visible(runtime) {
                return None;
            }
            if let Some((command, args)) = snap.resolve_spoken_choice(text) {
                return Some(ActivityAction {
                    tool: "canvas.interact",
                    args: json!({"command": command, "args": args, "session_id": session, "round_id": round}),
                });
            }
            if snap.pack_id.as_deref() == Some(BUILTIN_GUESS_SOUND_ID) {
                switch =
                    quiz_request::switch(text).filter(|_| self.matches_live_game_revision(runtime));
            }
        }
        // Match a named activity, never a topic, story fragment or generic noun.
        let pack = switch
            .map(|_| BUILTIN_GUESS_SOUND_ID)
            .or_else(|| match_builtin_shortcut(text));
        if pack.is_none() && !picture_request(text) {
            return None;
        }
        let locale = runtime.ctx.locale();
        let lang = crate::asr_filter::transcript_reply_language(text, &locale.spoken_languages)
            .unwrap_or(&locale.ui_language);
        Some(ActivityAction {
            tool: "canvas_show",
            args: match pack {
                Some(BUILTIN_GUESS_SOUND_ID) => {
                    let category = switch.or_else(|| quiz_request::named(text))?;
                    json!({"brief": text, "pack_id": BUILTIN_GUESS_SOUND_ID, "lang": lang, "category": category})
                }
                Some(pack) => json!({"brief": text, "pack_id": pack, "lang": lang}),
                None => json!({"brief": text, "tier": "image", "lang": lang}),
            },
        })
    }

    /// Do not let a second, inferred selection override the spoken move, or
    /// turn an ambiguous answer into a guess. Non-game boards keep their API.
    pub fn speculative_game_move(self, name: &str) -> bool {
        self.presented()
            && matches!(
                name,
                "canvas_interact" | "canvas.interact" | "screen_act" | "screen.act"
            )
    }
}

fn visible(rt: &QuackRuntime) -> bool {
    VisibleScreenSnapshot::capture(&rt.ctx, &rt.ctx.settings.get())
        .canvas
        .is_some()
}

/// Recognize an explicit imperative only. A photo lookup, quoted example,
/// explanation, diagram, correction or compound request stays with the model.
fn picture_request(text: &str) -> bool {
    if text.len() > 512 || text.contains(['?', '“', '”', '"', '«', '»', ';', '\n']) {
        return false;
    }
    let key = crate::asr_filter::asr_match_text(text).to_lowercase();
    let words: Vec<_> = key
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let words = match words.as_slice() {
        ["please" | "בבקשה" | "пожалуйста", rest @ ..] => rest,
        other => other,
    };
    let subject = match words {
        ["draw" | "paint", rest @ ..]
        | ["צייר" | "תצייר" | "ציירי" | "תציירי", rest @ ..]
        | ["нарисуй" | "нарисуйте", rest @ ..] => rest,
        [
            "make" | "create" | "generate",
            "a" | "an",
            "picture" | "illustration" | "image",
            rest @ ..,
        ]
        | [
            "צור" | "תיצור" | "תצרי",
            "תמונה" | "איור" | "ציור",
            rest @ ..,
        ]
        | [
            "צור" | "תיצור" | "תצרי",
            "לי",
            "תמונה" | "איור" | "ציור",
            rest @ ..,
        ]
        | [
            "создай" | "сгенерируй",
            "картинку" | "изображение" | "рисунок",
            rest @ ..,
        ] => rest,
        _ => return false,
    };
    !subject.iter().any(|w| {
        matches!(
            *w,
            "my" | "our"
                | "photo"
                | "photos"
                | "album"
                | "camera"
                | "screen"
                | "diagram"
                | "graph"
                | "chart"
                | "board"
                | "card"
                | "cards"
                | "conclusion"
                | "attention"
                | "not"
                | "don"
                | "dont"
                | "never"
                | "cancel"
                | "instead"
                | "then"
                | "stop"
                | "שלי"
                | "שלנו"
                | "האלבום"
                | "אלבום"
                | "מהתמונות"
                | "גרף"
                | "תרשים"
                | "מסך"
                | "אל"
                | "לא"
                | "במקום"
                | "בטל"
                | "ואז"
                | "мой"
                | "мою"
                | "мои"
                | "наш"
                | "нашу"
                | "фото"
                | "фотографию"
                | "альбом"
                | "экран"
                | "схему"
                | "график"
                | "не"
                | "отмени"
                | "потом"
                | "вместо"
        )
    }) && subject.iter().any(|w| {
        !matches!(
            *w,
            "it" | "this"
                | "that"
                | "me"
                | "a"
                | "an"
                | "the"
                | "of"
                | "picture"
                | "image"
                | "please"
                | "לי"
                | "את"
                | "זה"
                | "של"
                | "תמונה"
                | "בבקשה"
                | "пожалуйста"
                | "мне"
                | "это"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_quiz_routes_named_launches_and_only_switches_a_visible_quiz() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::QuackRuntimeConfig::new(dir.path());
        cfg.locale.spoken_languages = vec!["en".into(), "he".into(), "ru".into()];
        let runtime = QuackRuntime::new(cfg).unwrap();
        for (lang, text, category) in [
            ("en", "Guess the Sound animals version", "animals"),
            ("he", "נחש את הקול עם כלי רכב", "vehicles"),
            ("ru", "Угадай звуки музыкальных инструментов", "instruments"),
        ] {
            let action = ActivityInput::Outside.resolve(&runtime, text).unwrap();
            assert_eq!(action.tool, "canvas_show");
            assert_eq!(
                action.args,
                json!({
                    "brief":text, "pack_id":BUILTIN_GUESS_SOUND_ID, "lang":lang, "category":category
                })
            );
        }
        let present = |id| {
            let canvas = &runtime.ctx.canvas;
            let snap = canvas.open_builtin_or_pack(id, "en", None).unwrap();
            canvas.set_render_state(snap.session_id, snap.round_id, "native");
            let mut input = ActivityInput::default();
            input.bind(&runtime);
            assert!(input.presented());
            input
        };
        let quiz = present(BUILTIN_GUESS_SOUND_ID);
        for (text, category) in [
            ("Now instruments", "instruments"),
            ("Let's play with vehicles", "vehicles"),
            ("Now animals, please.", "animals"),
            ("עכשיו חיות", "animals"),
            ("Теперь транспорт", "vehicles"),
        ] {
            assert!(ActivityInput::Outside.resolve(&runtime, text).is_none());
            let action = quiz.resolve(&runtime, text).unwrap();
            assert_eq!(action.tool, "canvas_show");
            assert_eq!(action.args["pack_id"], BUILTIN_GUESS_SOUND_ID);
            assert_eq!(action.args["category"], category);
        }
        for text in [
            "play animal sounds",
            "not now instruments",
            "now instruments or animals",
            "when I say now instruments",
            "“now instruments”",
            "vehicles",
        ] {
            assert!(quiz.resolve(&runtime, text).is_none(), "{text}");
        }
        assert_eq!(
            quiz.resolve(&runtime, "one").unwrap().tool,
            "canvas.interact"
        );
        let memory = present(crate::canvas::BUILTIN_SOUND_MEMORY_ID);
        assert!(memory.resolve(&runtime, "Now instruments").is_none());
        assert!(quiz.resolve(&runtime, "Now instruments").is_none());
    }

    #[test]
    fn explicit_drawing_uses_a_standalone_image_without_triggering_the_album_or_sound_library() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::QuackRuntimeConfig::new(dir.path());
        cfg.locale.spoken_languages = vec!["en".into(), "he".into(), "ru".into()];
        let runtime = QuackRuntime::new(cfg).unwrap();
        for (lang, text) in [
            ("en", "Draw me a fox on a bicycle."),
            ("en", "Please generate an image of a green train."),
            ("he", "צייר לי ארנב על אופניים"),
            ("he", "תיצור לי תמונה של אגם"),
            ("ru", "Нарисуй кота на Луне."),
            ("ru", "Создай картинку с радугой."),
        ] {
            let proposal = ActivityInput::Outside.resolve(&runtime, text).unwrap();
            assert_eq!(proposal.tool, "canvas_show");
            assert_eq!(
                proposal.args,
                json!({"tier":"image","lang":lang,"brief":text})
            );
        }
        for text in [
            "Please show my photos",
            "Don't draw a horse",
            "Draw a card",
            "Draw a diagram of a wheel",
            "Tell me how to draw a cat",
            "Draw this",
            "Draw a fox then play music",
            "When I say draw a fox say moon",
            "Show me the photo album",
            "Draw the curtains?",
            "תראה תמונות שלי",
            "אל תצייר אריה",
            "צייר לי תרשים",
            "צייר לי את זה",
            "Не рисуй кота",
            "Нарисуй мою фотографию",
            "Нарисуй схему",
            "Покажи фото",
        ] {
            assert!(
                ActivityInput::Outside.resolve(&runtime, text).is_none(),
                "{text}"
            );
        }
    }
}
