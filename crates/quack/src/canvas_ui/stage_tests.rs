// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Headless visual parity & interactive hit-target tests for Stage-Led games (`ChoiceQuiz`,
//! `MemoryGrid`, `SpotlightStory`) across Landscape (`1280x800`) and Portrait (`800x1280`) in EN,
//! HE (RTL), and RU. Set `QUACK_GAME_VISUAL_DIR=/path` to export PNG captures for visual inspection.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use quack_agent::canvas::{
    BUILTIN_DUCK_STORY_ID, BUILTIN_GUESS_SOUND_ID, BUILTIN_SOUND_MEMORY_ID, CanvasSessionSnapshot,
    GameRevealState,
};
use quack_agent::canvas_templates::{
    ChoiceOption, ChoiceQuizPack, FastPackPayload, MemoryGridPack, MemoryPair, QuizRound,
    TemplateKind, build_default_story_pack,
};
use slint::Image;
use slint::platform::{PointerEventButton, WindowEvent};

use super::stage_view::build_stage_view;
use crate::ui::renderer;
use crate::ui::{CanvasLibraryCardView, CanvasStageView, Screen};

fn sample_quiz(lang: &str) -> FastPackPayload {
    let (title, prompt, choices) = match lang {
        "he" => (
            "נחשו את הקול",
            "איזו חיה עושה את הקול הזה?",
            vec![
                ("duck", "ברווז"),
                ("cow", "פרה"),
                ("dog", "כלב"),
                ("lion", "אריה"),
            ],
        ),
        "ru" => (
            "Угадай звук",
            "Какое животное издаёт этот звук?",
            vec![
                ("duck", "Утка"),
                ("cow", "Корова"),
                ("dog", "Собака"),
                ("lion", "Лев"),
            ],
        ),
        _ => (
            "Guess the Sound",
            "Which animal makes this sound?",
            vec![
                ("duck", "Duck"),
                ("cow", "Cow"),
                ("dog", "Dog"),
                ("lion", "Lion"),
            ],
        ),
    };
    FastPackPayload::ChoiceQuiz(ChoiceQuizPack {
        title: title.into(),
        subtitle: String::new(),
        lang: lang.into(),
        age_band: "early".into(),
        host_mode: "sfx_only".into(),
        character_id: Some("alfred".into()),
        rounds: vec![QuizRound {
            id: "r1".into(),
            prompt: prompt.into(),
            hint: match lang {
                "he" => "אוהבת לשחות בבריכה.".into(),
                "ru" => "Любит плавать в пруду.".into(),
                _ => "Loves to swim in a pond.".into(),
            },
            audio_cue: Some("sound:duck".into()),
            image_uri: None,
            choices: choices
                .into_iter()
                .map(|(id, label)| ChoiceOption {
                    id: id.into(),
                    label: label.into(),
                    sublabel: String::new(),
                    emoji: String::new(),
                    image_uri: None,
                    audio_cue: None,
                })
                .collect(),
            correct_choice_id: "duck".into(),
        }],
    })
}

/// Count pixels in a horizontal band `[y0..y1)` that differ visibly from the top-left screen bg.
fn count_band_ink(buf: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, y0: u32, y1: u32) -> usize {
    let w = buf.width();
    let pixels = buf.as_slice();
    let bg = pixels[0];
    let mut ink = 0usize;
    for y in y0.min(buf.height())..y1.min(buf.height()) {
        for x in 0..w {
            let p = pixels[(y * w + x) as usize];
            let diff = p.r.abs_diff(bg.r) as u32 + p.g.abs_diff(bg.g) as u32 + p.b.abs_diff(bg.b) as u32;
            if diff > 45 {
                ink += 1;
            }
        }
    }
    ink
}

/// Count Theme.ok-style bright green celebration pixels (green channel strongly dominant).
fn count_green_reveal_pixels(buf: &slint::SharedPixelBuffer<slint::Rgba8Pixel>) -> usize {
    buf.as_slice()
        .iter()
        .filter(|p| p.g > 180 && p.g > p.r.saturating_add(30) && p.g > p.b.saturating_add(15))
        .count()
}

fn tap_at(screen: &impl Screen, x: f32, y: f32) {
    let pos = slint::LogicalPosition::new(x, y);
    let win = Screen::window(screen);
    win.dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    win.dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
}

#[test]
fn game_library_and_finish_use_the_duck_and_numbered_actions() {
    let screen = renderer::prepare_fb(renderer::Kind::Headless, Path::new(""), 0)
        .unwrap()
        .screen;
    Screen::set_still(&screen, true);
    Screen::set_state(&screen, "home");
    Screen::set_page(&screen, "play");
    Screen::set_clock(&screen, "07:24");
    Screen::set_palette(&screen, "citrus");
    Screen::set_quack_voice_configured(&screen, true);
    let games = [
        (BUILTIN_GUESS_SOUND_ID, "Guess the Sound", "choice_quiz"),
        (BUILTIN_SOUND_MEMORY_ID, "Sound Memory", "memory_grid"),
        (
            BUILTIN_DUCK_STORY_ID,
            "Little Duck's Story",
            "spotlight_story",
        ),
    ];
    let cards = games.map(|(id, title, _)| CanvasLibraryCardView {
        id: id.into(),
        title: title.into(),
        builtin: true,
        ..Default::default()
    });
    screen.set_play_cards(&cards);
    let events = Arc::new(Mutex::new(Vec::new()));
    let talk = Arc::clone(&events);
    Screen::on_talk_clicked(&screen, move || {
        talk.lock().unwrap().push("talk".to_string())
    });
    let opened = Arc::clone(&events);
    Screen::on_quack_play_open_pack(&screen, move |id| opened.lock().unwrap().push(id));
    let actions = Arc::clone(&events);
    Screen::on_quack_canvas_interact(&screen, move |cmd, _| actions.lock().unwrap().push(cmd));
    let out = std::env::var_os("QUACK_GAME_VISUAL_DIR").map(PathBuf::from);
    if let Some(dir) = &out {
        std::fs::create_dir_all(dir).unwrap();
    }

    for (w, h) in [(1280usize, 800usize), (800, 1280)] {
        Screen::window(&screen).set_size(slint::LogicalSize::new(w as f32, h as f32));
        let capture = |name: &str| {
            let buf = Screen::window(&screen).take_snapshot().unwrap();
            if let Some(dir) = &out {
                crate::ui::screen::save_png(&screen, &dir.join(format!("{name}-{w}x{h}.png")))
                    .unwrap();
            }
            buf
        };
        // Count gold plumage away from the warm buttons, story card and status row.
        let gold = |p: &&slint::Rgba8Pixel| p.r > 245 && p.g > 185 && p.b < 100;
        screen.set_canvas_stage(&Default::default());
        let library = capture("games");
        let duck = library
            .as_slice()
            .chunks_exact(w)
            .skip(h / 3)
            .take(h / 3)
            .flat_map(|row| if w > h { &row[w / 3..2 * w / 3] } else { row })
            .filter(gold)
            .count();
        assert!(
            duck > 1_000,
            "missing duck on the Sound Memory card at {w}x{h}"
        );
        tap_at(&screen, w as f32 - 56.0, 44.0);
        assert_eq!(std::mem::take(&mut *events.lock().unwrap()), ["talk"]);
        for (i, (id, _, _)) in games.into_iter().enumerate() {
            let fraction = (i as f32 + 0.5) / 3.0;
            let x = if w > h { fraction } else { 0.5 };
            let y = if w > h { 0.5 } else { fraction };
            tap_at(&screen, w as f32 * x, h as f32 * y);
            assert_eq!(std::mem::take(&mut *events.lock().unwrap()), [id]);
        }
        for (_, title, kind) in games {
            screen.set_canvas_stage(&CanvasStageView {
                active: true,
                title: title.into(),
                tier: "builtin_template".into(),
                template_kind: kind.into(),
                total_rounds: 3,
                score: 3,
                completed: true,
                ..Default::default()
            });
            let finish = capture(&format!("finish-{kind}"));
            let duck = finish.as_slice()[..w * h / 2].iter().filter(gold).count();
            assert!(duck > 5_000, "{kind} finish missing the duck at {w}x{h}");
            tap_at(&screen, w as f32 * 0.25, h as f32 - 112.0);
            tap_at(&screen, w as f32 * 0.75, h as f32 - 112.0);
            assert_eq!(
                std::mem::take(&mut *events.lock().unwrap()),
                ["restart", "close"]
            );
        }
    }
}

#[test]
fn stage_led_game_visual_parity_landscape_and_portrait_en_he_ru() {
    let screen = renderer::prepare_fb(renderer::Kind::Headless, Path::new(""), 0)
        .unwrap()
        .screen;
    Screen::set_still(&screen, true);
    Screen::set_page(&screen, "home");
    Screen::set_state(&screen, "home");
    Screen::set_quack_voice_configured(&screen, true);

    let talk_hits = Arc::new(AtomicUsize::new(0));
    let talk_hits_cb = Arc::clone(&talk_hits);
    Screen::on_talk_clicked(&screen, move || {
        talk_hits_cb.fetch_add(1, Ordering::SeqCst);
    });
    let interact_cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let interact_cb = Arc::clone(&interact_cmds);
    Screen::on_quack_canvas_interact(&screen, move |cmd, _| {
        interact_cb.lock().unwrap().push(cmd);
    });

    let out = std::env::var_os("QUACK_GAME_VISUAL_DIR").map(PathBuf::from);
    if let Some(dir) = &out {
        std::fs::create_dir_all(dir).unwrap();
    }

    // 1. ChoiceQuiz across EN / HE (RTL) / RU: active clue (soundwave), green reveal beat, wrong dim,
    //    plus 2nd-level hint visibility.
    for lang in ["en", "he", "ru"] {
        let payload = sample_quiz(lang);
        let mut snap = CanvasSessionSnapshot {
            active: true,
            session_id: 10,
            round_id: 1,
            tier: "builtin_template".into(),
            title: payload.title().into(),
            lang: lang.into(),
            rtl: lang == "he",
            template_kind: Some(TemplateKind::ChoiceQuiz),
            total_rounds: 4,
            round_index: 0,
            score: 1,
            payload: Some(payload),
            ..Default::default()
        };

        // Verify 2nd-level hint (updated in `feedback` when `hint_shown == true`) surfaces in `hint_text`.
        snap.hint_shown = true;
        snap.feedback = "Starts with D".into();
        let second_hint_view = build_stage_view(&snap, &[], &Image::default(), None);
        assert_eq!(second_hint_view.hint_text, "Starts with D");
        snap.hint_shown = false;
        snap.feedback.clear();

        // Active clue playing (soundwave banner + Stage Mic Answer button)
        let mut active_view = build_stage_view(&snap, &[], &Image::default(), None);
        active_view.clue_playing = true;
        assert!(active_view.has_audio);
        assert!(active_view.clue_playing);
        assert!(!active_view.revealing);

        // Green reveal beat (card 0 = "correct", others = "dimmed")
        snap.revealing = Some(GameRevealState {
            choice_id: "duck".into(),
            next_round_index: 1,
        });
        snap.feedback = match lang {
            "he" => "כל הכבוד!",
            "ru" => "Молодец!",
            _ => "Great job!",
        }
        .into();
        let reveal_view = build_stage_view(&snap, &[], &Image::default(), None);
        assert!(reveal_view.revealing);
        assert_eq!(reveal_view.options[0].state, "correct");
        assert_eq!(reveal_view.options[1].state, "dimmed");

        // Wrong answer dim (card 1 = "wrong", zero lecture)
        snap.revealing = None;
        snap.missed_choices = vec!["cow".into()];
        snap.feedback = match lang {
            "he" => "כמעט! נסו עוד אחד.",
            "ru" => "Почти! Попробуй ещё раз.",
            _ => "Nice try! Pick another one.",
        }
        .into();
        let wrong_view = build_stage_view(&snap, &[], &Image::default(), None);
        assert_eq!(wrong_view.options[1].state, "wrong");
        assert_eq!(wrong_view.options[0].state, "idle");

        for (w, h) in [(1280u32, 800u32), (800u32, 1280u32)] {
            Screen::window(&screen).set_size(slint::LogicalSize::new(w as f32, h as f32));
            Screen::set_palette(&screen, "citrus");

            screen.set_canvas_stage(&active_view);
            let active_buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((active_buf.width(), active_buf.height()), (w, h));
            // Non-blank header (top bar), prompt banner, and card grid bands must all render visible ink.
            assert!(count_band_ink(&active_buf, 12, 84) > 3_000, "{lang} {w}x{h} header blank");
            assert!(count_band_ink(&active_buf, 100, 230) > 2_000, "{lang} {w}x{h} banner blank");
            assert!(count_band_ink(&active_buf, 260, h - 40) > 100_000, "{lang} {w}x{h} grid blank");

            if lang == "en" {
                tap_at(&screen, w as f32 / 2.0, 165.0);
                tap_at(&screen, w as f32 - 154.0, 58.0);
                assert_eq!(
                    std::mem::take(&mut *interact_cmds.lock().unwrap()),
                    ["replay_sound", "show_hint"]
                );
                tap_at(&screen, w as f32 - 74.0, 58.0);
                assert_eq!(talk_hits.swap(0, Ordering::SeqCst), 1, "tap duck to answer");
            }

            if let Some(dir) = &out {
                crate::ui::screen::save_png(
                    &screen,
                    &dir.join(format!("quiz-{lang}-active-{w}x{h}.png")),
                )
                .unwrap();
            }

            screen.set_canvas_stage(&reveal_view);
            let reveal_buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((reveal_buf.width(), reveal_buf.height()), (w, h));
            assert!(
                count_green_reveal_pixels(&reveal_buf) > count_green_reveal_pixels(&active_buf) + 1_500,
                "{lang} {w}x{h} reveal frame must visibly highlight the winning card in Theme.ok green"
            );
            if let Some(dir) = &out {
                crate::ui::screen::save_png(
                    &screen,
                    &dir.join(format!("quiz-{lang}-reveal-{w}x{h}.png")),
                )
                .unwrap();
            }

            screen.set_canvas_stage(&wrong_view);
            let wrong_buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((wrong_buf.width(), wrong_buf.height()), (w, h));
            assert_ne!(
                wrong_buf.as_slice(),
                active_buf.as_slice(),
                "{lang} {w}x{h} wrong-dim frame must visibly differ from active frame"
            );
            if let Some(dir) = &out && lang == "en" {
                crate::ui::screen::save_png(
                    &screen,
                    &dir.join(format!("quiz-{lang}-wrong-{w}x{h}.png")),
                )
                .unwrap();
            }
        }
    }

    // 2. MemoryGrid & SpotlightStory with Stage Mic button (Landscape + Portrait).
    let mem_payload = FastPackPayload::MemoryGrid(MemoryGridPack {
        title: "Sound Memory".into(),
        subtitle: "Find matching sounds!".into(),
        lang: "en".into(),
        age_band: "early".into(),
        host_mode: "sfx_only".into(),
        character_id: Some("alfred".into()),
        pairs: vec![
            MemoryPair { id: "duck".into(), label: "Duck".into(), emoji: String::new(), image_uri: None, audio_cue: Some("sound:duck".into()) },
            MemoryPair { id: "cow".into(), label: "Cow".into(), emoji: String::new(), image_uri: None, audio_cue: Some("sound:cow".into()) },
            MemoryPair { id: "dog".into(), label: "Dog".into(), emoji: String::new(), image_uri: None, audio_cue: Some("sound:dog".into()) },
        ],
    });
    let mut mem_snap = CanvasSessionSnapshot {
        active: true,
        session_id: 11,
        round_id: 2,
        tier: "builtin_template".into(),
        title: "Sound Memory".into(),
        lang: "en".into(),
        template_kind: Some(TemplateKind::MemoryGrid),
        total_rounds: 3,
        score: 1,
        memory_matched: vec![0, 3],
        payload: Some(mem_payload),
        ..Default::default()
    };
    let deck = vec![
        (0, "duck".into(), "Duck".into()),
        (1, "cow".into(), "Cow".into()),
        (2, "dog".into(), "Dog".into()),
        (3, "duck".into(), "Duck".into()),
        (4, "cow".into(), "Cow".into()),
        (5, "dog".into(), "Dog".into()),
    ];
    // Recordings elsewhere in the deck must not expose a nonfunctional Replay key.
    let memory =
        |snap: &CanvasSessionSnapshot| build_stage_view(snap, &deck, &Image::default(), None);
    assert!(!memory(&mem_snap).has_audio);
    mem_snap.memory_revealed = vec![1];
    assert!(!memory(&mem_snap).has_audio);
    mem_snap.memory_has_audio = true;
    let mem_view = memory(&mem_snap);
    assert!(mem_view.has_audio);

    let story_payload = build_default_story_pack("he");
    let story_snap = CanvasSessionSnapshot {
        active: true,
        session_id: 12,
        round_id: 1,
        tier: "builtin_template".into(),
        title: story_payload.title().into(),
        lang: "he".into(),
        rtl: true,
        pack_id: Some("builtin-duck-story".into()),
        template_kind: Some(TemplateKind::SpotlightStory),
        total_rounds: 3,
        payload: Some(story_payload),
        ..Default::default()
    };
    let story_view = build_stage_view(&story_snap, &[], &Image::default(), None);

    for (name, view) in [("memory-en", &mem_view), ("story-he", &story_view)] {
        for (w, h) in [(1280u32, 800u32), (800u32, 1280u32)] {
            Screen::window(&screen).set_size(slint::LogicalSize::new(w as f32, h as f32));
            Screen::set_palette(&screen, "citrus");
            screen.set_canvas_stage(view);
            let buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((buf.width(), buf.height()), (w, h));
            assert!(count_band_ink(&buf, 12, 84) > 2_000, "{name} {w}x{h} header blank");
            assert!(count_band_ink(&buf, 120, h - 40) > 80_000, "{name} {w}x{h} content blank");
            if let Some(dir) = &out {
                crate::ui::screen::save_png(&screen, &dir.join(format!("{name}-{w}x{h}.png")))
                    .unwrap();
            }
        }
    }
}
