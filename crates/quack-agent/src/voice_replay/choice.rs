// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A synthetic visible game frame for a single live ASR probe. The provider
//! sees only what the player sees. Its audio, proposals and guesses cannot
//! score a point. The normal game's resolver decides from final speech alone.

use crate::canvas::CanvasSessionSnapshot;
use crate::canvas_templates::{
    FastPackPayload, build_default_story_pack, build_sounds_memory_pack,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Game {
    Quiz,
    Memory,
    Story,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Screen {
    game: Game,
    lang: String,
}

impl Screen {
    pub fn frame(&self) -> Result<CanvasSessionSnapshot, &'static str> {
        let lang = self.lang.as_str();
        let choices = match lang {
            "en" => ["Tiger", "Duck", "Lion", "Elephant"],
            "he" => ["טיגריס", "ברווז", "אריה", "פיל"],
            "ru" => ["Тигр", "Утка", "Лев", "Слон"],
            _ => return Err("invalid_manifest"),
        };
        let payload = match self.game {
            Game::Memory => build_sounds_memory_pack(&[], lang),
            Game::Story => build_default_story_pack(lang),
            Game::Quiz => {
                let choices = choices
                    .iter()
                    .enumerate()
                    .map(|(n, label)| json!({"id":n.to_string(),"label":label}))
                    .collect::<Vec<_>>();
                FastPackPayload::ChoiceQuiz(
                    serde_json::from_value(json!({
                        "title":"Animal quiz", "lang":lang, "rounds":[{
                            "id":"quiz", "prompt":"", "audio_cue":"sound:duck",
                            "correct_choice_id":"1", "choices":choices
                        }]
                    }))
                    .map_err(|_| "fixture_setup_failed")?,
                )
            }
        };
        Ok(CanvasSessionSnapshot {
            active: true,
            session_id: 1,
            round_id: 1,
            render_state: "native".into(),
            lang: lang.into(),
            template_kind: Some(payload.template_kind()),
            payload: Some(payload),
            ..Default::default()
        })
    }
}

pub(super) fn context(frame: &CanvasSessionSnapshot) -> String {
    let shown = frame.summary_json();
    format!(
        "foreground=canvas game={} lang={} choices={}",
        shown["template_kind"], frame.lang, shown["choices"]
    )
}

pub(super) fn resolve(frame: &CanvasSessionSnapshot, text: &str) -> Value {
    if let Some((command, args)) = frame.resolve_spoken_choice(text) {
        return json!({"command":command,"number":args["index"].as_u64().map(|n|n+1)});
    }
    // The unrelated-intent control needs positive evidence of the requested
    // timer as well as no game move. A blank microphone can never pass.
    if crate::voice::countdown::mentions_timer(&crate::voice::spoken::key(text)) {
        return json!({"command":"timer_intent","number":null});
    }
    Value::Null
}

#[test]
fn choice_corpus_requires_the_right_button_and_keeps_the_solution_private() {
    let cases: Value =
        serde_json::from_str(include_str!("../../../../eval/dialogue-choices.json")).unwrap();
    let mut count = 0;
    for group in ["scenes", "challenges"] {
        for turns in cases[group].as_object().unwrap().values() {
            let case = &turns[0];
            for (i, lang) in ["en", "he", "ru"].iter().enumerate() {
                let screen: Screen =
                    serde_json::from_value(json!({"game":case["screen"],"lang":lang})).unwrap();
                let frame = screen.frame().unwrap();
                let visible = context(&frame);
                assert!(!visible.contains("sound:") && !visible.contains("correct"));
                let answer = case["text"][i].as_str().unwrap();
                assert_eq!(
                    resolve(&frame, answer),
                    json!({"command":case["move"],"number":case["number"]}),
                    "{lang} {}",
                    case["id"]
                );
                assert_eq!(resolve(&frame, ""), Value::Null);
                count += 1;
            }
        }
    }
    assert_eq!(count, 18);
}
