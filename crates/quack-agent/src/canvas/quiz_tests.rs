// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::HashSet;

use super::*;
use crate::policy::{CallerPrincipal, QuackToolContext};
use crate::voice_facade::resolve_voice_facade_call;

const ANIMALS: &[&str] = &[
    "cat", "cow", "dog", "duck", "elephant", "frog", "horse", "lion", "owl", "pig", "rooster",
    "sheep", "bee", "monkey", "dolphin", "donkey",
];
const VEHICLES: &[&str] = &[
    "jet", "bus", "car", "boat", "train", "tractor", "rocket", "truck",
];
const INSTRUMENTS: &[&str] = &[
    "drums", "flute", "guitar", "piano", "harp", "violin", "gong", "tuba",
];

fn service(groups: &[(&str, &[&str])]) -> (tempfile::TempDir, Arc<CanvasService>) {
    let (root, svc, _) = tests::make_service();
    install(root.path(), &svc, groups);
    (root, svc)
}

fn install(root: &Path, svc: &CanvasService, groups: &[(&str, &[&str])]) {
    let packs = root.join("packs");
    let photo = crate::sounds_pipeline::encode_solid_jpeg(16, 16, [12, 34, 56], 80).unwrap();
    let audio = crate::sounds_pipeline::encode_pcm16_wav(&[400; 1600], 16_000, 1);
    for &(category, ids) in groups {
        for id in ids {
            let dir = packs.join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("visual.jpg"), &photo).unwrap();
            fs::write(dir.join("thumb.jpg"), &photo).unwrap();
            fs::write(dir.join("audio.wav"), &audio).unwrap();
            fs::write(dir.join("pack.toml"), format!(r#"category = "{category}""#)).unwrap();
        }
    }
    svc.sounds_index
        .sync_disk_packs(&packs, &crate::state::SoundsCatalog::empty())
        .unwrap();
}

fn quiz(svc: &CanvasService) -> ChoiceQuizPack {
    let Some(FastPackPayload::ChoiceQuiz(quiz)) = svc.snapshot().payload else {
        panic!("expected Guess the Sound");
    };
    quiz
}

fn request(category: Option<&str>) -> CanvasShowRequest {
    CanvasShowRequest {
        pack_id: Some(BUILTIN_GUESS_SOUND_ID.into()),
        category: category.map(str::to_owned),
        ..Default::default()
    }
}

#[tokio::test]
async fn mixed_quiz_rotates_categories_and_deals_fresh_boards() {
    let groups = [
        ("animals", ANIMALS),
        ("vehicles", VEHICLES),
        ("instruments", INSTRUMENTS),
    ];
    let (_root, svc) = service(&groups);
    for category in [None, Some("mixed")] {
        svc.show(request(category)).await.unwrap();
        let game = quiz(&svc);
        assert_eq!(game.rounds.len(), 4);
        let mut themes = Vec::new();
        let mut shown = HashSet::new();
        let mut slots = HashSet::new();
        for round in &game.rounds {
            let &(category, ids) = groups
                .iter()
                .find(|(_, ids)| ids.contains(&round.correct_choice_id.as_str()))
                .unwrap();
            assert_ne!(themes.last(), Some(&category));
            themes.push(category);
            assert_eq!(
                round.audio_cue,
                Some(format!("sound:{}", round.correct_choice_id))
            );
            assert_eq!(round.choices.len(), 4);
            let slot = round
                .choices
                .iter()
                .position(|c| c.id == round.correct_choice_id)
                .unwrap();
            assert!(slots.insert(slot));
            for choice in &round.choices {
                assert!(ids.contains(&choice.id.as_str()));
                assert!(shown.insert(&choice.id), "repeated picture {}", choice.id);
                assert_eq!(
                    choice.image_uri,
                    Some(format!("quack-asset://sounds/{}/thumb", choice.id))
                );
            }
        }
        assert!(themes.into_iter().collect::<HashSet<_>>().len() >= 2);
    }
}

#[tokio::test]
async fn voice_quiz_keeps_theme_and_redeals_on_restart_and_reopen() {
    let (_root, svc) = service(&[("animals", ANIMALS), ("vehicles", VEHICLES)]);
    let show = canvas_tools(Arc::clone(&svc))
        .into_iter()
        .find(|t| t.name() == "canvas.show")
        .unwrap();
    let (tool, args) = resolve_voice_facade_call(
        "canvas_show",
        json!({"brief":"Guess the Sound", "pack_id":BUILTIN_GUESS_SOUND_ID, "category":"animals"}),
    )
    .unwrap();
    assert_eq!(tool, show.name());
    let ctx = Arc::new(QuackToolContext::new(
        CallerPrincipal::FamilyVoice,
        &tool,
        args.clone(),
    ));
    let mut answers = HashSet::new();
    for deal in 0..4 {
        if deal == 2 {
            svc.close();
        }
        if deal % 2 == 0 {
            show.execute(ctx.clone(), args.clone()).await.unwrap();
        } else {
            svc.interact("restart", json!({}), None).unwrap();
        }
        let game = quiz(&svc);
        assert_eq!(game.rounds.len(), 4);
        let mut shown = HashSet::new();
        for round in &game.rounds {
            assert!(
                answers.insert(round.correct_choice_id.clone()),
                "repeated clue {}",
                round.correct_choice_id
            );
            assert_eq!(round.choices.len(), 4);
            for choice in &round.choices {
                assert!(ANIMALS.contains(&choice.id.as_str()));
                assert!(shown.insert(&choice.id), "repeated picture {}", choice.id);
            }
            let cue = format!("sound:{}", round.correct_choice_id);
            assert_eq!(svc.take_display_frame().pending_sfx, [cue.clone()]);
            svc.interact("replay_sound", json!({}), None).unwrap();
            assert_eq!(svc.take_display_frame().pending_sfx, [cue]);
            assert_eq!(quiz(&svc), game);
            svc.interact("select_answer", json!({"id":round.correct_choice_id}), None)
                .unwrap();
            if !svc.snapshot().completed {
                svc.interact("next_round", json!({}), None).unwrap();
            }
        }
        assert!(svc.snapshot().completed);
    }
    assert_eq!(answers.len(), ANIMALS.len());
}

#[tokio::test]
async fn voice_switch_replaces_the_board_and_traces_only_theme_and_size() {
    let root = tempfile::tempdir().unwrap();
    let rt = crate::QuackRuntime::new(crate::QuackRuntimeConfig::new(root.path())).unwrap();
    let svc = &rt.ctx.canvas;
    install(
        root.path(),
        svc,
        &[("animals", ANIMALS), ("vehicles", VEHICLES)],
    );
    for (utterance, ids) in [
        ("Guess the Sound animals version", ANIMALS),
        ("Now vehicles", VEHICLES),
    ] {
        let mut input = crate::voice::activity::ActivityInput::default();
        input.bind(&rt);
        let action = input.resolve(&rt, utterance).unwrap();
        let show = rt
            .invoke(CallerPrincipal::FamilyVoice, action.tool, action.args)
            .await;
        assert!(show.ok, "{:?}", show.output);
        let (sid, rid, ..) = svc.presentation_key();
        svc.set_render_state(sid, rid, "native");
        let game = quiz(svc);
        assert!(
            game.rounds
                .iter()
                .flat_map(|r| &r.choices)
                .all(|c| ids.contains(&c.id.as_str()))
        );
    }
    rt.ctx
        .traces
        .push(crate::trace::ActiveTurnTimer::start(1, 1).finish("ok"));
    let diagnostics = rt
        .invoke(
            CallerPrincipal::MaintainerCli,
            "device.diagnostics",
            json!({}),
        )
        .await;
    let d = &diagnostics.output["diagnostics"];
    let stats = json!({"category":"vehicles", "distinct_pictures": VEHICLES.len()});
    assert_eq!(d["canvas"]["quiz"], stats);
    assert_eq!(d["recent_turns"][0]["canvas"]["quiz"], stats);
}

#[tokio::test]
async fn small_quiz_uses_the_fifth_picture_and_rechecks_installed_packs_on_restart() {
    let (root, svc) = service(&[("vehicles", &VEHICLES[..5])]);
    svc.show(request(Some("vehicles"))).await.unwrap();
    let game = quiz(&svc);
    let boards: Vec<_> = game
        .rounds
        .iter()
        .map(|round| round.choices.iter().map(|c| &c.id).collect::<HashSet<_>>())
        .collect();
    assert!(boards.windows(2).all(|pair| pair[0] != pair[1]));
    let revision = svc.presentation_key();
    fs::remove_dir_all(root.path().join("packs")).unwrap();
    assert!(svc.interact("restart", json!({}), None).is_err());
    assert_eq!(svc.presentation_key(), revision);
    assert_eq!(quiz(&svc), game);
}

#[tokio::test]
async fn quiz_separates_confusable_choices() {
    let instruments = [
        "guitar",
        "acoustic_guitar",
        "electric_guitar",
        "drums",
        "piano",
        "flute",
    ];
    let (_root, svc) = service(&[("instruments", &instruments), ("animals", ANIMALS)]);
    svc.show(CanvasShowRequest {
        brief: Some("Guess the sound instruments version".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let game = quiz(&svc);
    assert_eq!(game.rounds.len(), 4);
    for round in game.rounds {
        assert_eq!(round.choices.len(), 4);
        assert!(
            round
                .choices
                .iter()
                .all(|c| instruments.contains(&c.id.as_str()))
        );
        assert_eq!(
            round
                .choices
                .iter()
                .filter(|c| c.id.ends_with("guitar"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn quiz_respects_sparse_and_unavailable_themes() {
    let (_root, svc) = service(&[
        ("animals", &ANIMALS[..1]),
        ("vehicles", &VEHICLES[..3]),
        ("instruments", &INSTRUMENTS[..2]),
    ]);
    for (category, ids) in [
        ("vehicles", &VEHICLES[..3]),
        ("instruments", &INSTRUMENTS[..2]),
    ] {
        svc.show(request(Some(category))).await.unwrap();
        let game = quiz(&svc);
        assert_eq!(game.rounds.len(), ids.len());
        for round in game.rounds {
            assert_eq!(round.choices.len(), ids.len());
            assert!(round.choices.iter().all(|c| ids.contains(&c.id.as_str())));
        }
    }
    let current = svc.presentation_key();
    for category in ["animals", "unknown"] {
        assert!(svc.show(request(Some(category))).await.is_err());
        assert_eq!(svc.presentation_key(), current);
    }
}
