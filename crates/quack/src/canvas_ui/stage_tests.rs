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

fn button(screen: &impl Screen, label: &str) -> (f32, f32) {
    let (tree, _) = screen.qa_ui_tree();
    let entries: Vec<_> = tree["elements"].as_array().unwrap().iter()
        .filter(|el| el["label"] == label && el["role"] == "Button" && el["enabled"] != false)
        .collect();
    assert_eq!(entries.len(), 1, "expected a single {label} button");
    let center = &entries[0]["center"];
    (center[0].as_f64().unwrap() as f32, center[1].as_f64().unwrap() as f32)
}

fn tap_button(screen: &impl Screen, label: &str) {
    let (x, y) = button(screen, label);
    tap_at(screen, x, y);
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
    let pins = Arc::clone(&events);
    Screen::on_quack_play_toggle_pin(&screen, move |id| pins.lock().unwrap().push(format!("pin-{id}")));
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
        let mut saved = cards.to_vec();
        for (i, name) in ["Bird Calls", "Ocean Pairs", "At the Farm"].iter().enumerate() {
            saved.push(CanvasLibraryCardView {
                id: format!("saved-{i}"),
                title: name.to_string(),
                subtitle: if i == 1 { "Memory" } else { "Sound quiz" }.into(),
                pinned: i == 0,
                ..Default::default()
            });
        }
        screen.set_play_cards(&saved);
        let _ = capture("games-all");
        Screen::window(&screen).dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(175.0, 580.0),
            delta_x: 0.0,
            delta_y: -1500.0,
        });
        let _ = capture("games-saved");
        tap_button(&screen, "Unpin Bird Calls");
        assert_eq!(std::mem::take(&mut *events.lock().unwrap()), ["pin-saved-0"]);
        screen.set_quack_settings(&crate::ui::QuackSettingsView {
            focus_mode: quack_agent::state::FocusMode::Sleep,
            ..Default::default()
        });
        let _ = capture("games-sleep");
        tap_at(&screen, w as f32 - 56.0, 44.0);
        tap_at(&screen, w as f32 / 2.0, h as f32 / 2.0);
        assert!(events.lock().unwrap().is_empty(), "Sleep disables talk and play");
        screen.set_quack_settings(&Default::default());
        screen.set_play_cards(&cards);

        for (_, title, kind) in games {
            screen.set_canvas_stage(&CanvasStageView {
                active: true,
                title: title.into(),
                tier: "builtin_template".into(),
                template_kind: kind.into(),
                total_rounds: 3,
                audio_quiz: kind == "choice_quiz",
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

        // Active clue playing, one Replay control and one Answer button.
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

            let first = active_view.options[0].label.as_str();
            let first_card = button(&screen, &format!("1. {first}"));
            assert_eq!(first_card.0 > w as f32 / 2.0, lang == "he");
            if lang == "en" {
                tap_button(&screen, "Replay");
                tap_button(&screen, "Hint");
                assert_eq!(
                    std::mem::take(&mut *interact_cmds.lock().unwrap()),
                    ["replay_sound", "show_hint"]
                );
                tap_button(&screen, "Answer");
                assert_eq!(talk_hits.swap(0, Ordering::SeqCst), 1, "tap Answer");
            }

            if let Some(dir) = &out {
                crate::ui::screen::save_png(
                    &screen,
                    &dir.join(format!("quiz-{lang}-active-{w}x{h}.png")),
                )
                .unwrap();
            }

            if lang == "en" {
                screen.set_canvas_stage(&second_hint_view);
                Screen::window(&screen).take_snapshot().unwrap();
                assert_eq!(button(&screen, "1. Duck"), first_card, "hint moved the answers");
                if let Some(dir) = &out {
                    crate::ui::screen::save_png(&screen, &dir.join(format!("quiz-hint-{w}x{h}.png"))).unwrap();
                }
                screen.set_canvas_stage(&active_view);
                Screen::set_state(&screen, "listening");
                Screen::window(&screen).take_snapshot().unwrap();
                let (tree, _) = screen.qa_ui_tree();
                let labels = tree["elements"].as_array().unwrap();
                assert!(labels.iter().any(|el| el["label"] == "Listening"));
                assert!(labels.iter().any(|el| el["label"] == "Say a name or number."));
                assert!(!labels.iter().any(|el| el["label"] == "Answer" && el["role"] == "Button"));
                if let Some(dir) = &out {
                    crate::ui::screen::save_png(&screen, &dir.join(format!("quiz-voice-{w}x{h}.png"))).unwrap();
                }
                Screen::set_state(&screen, "home");
            }
            screen.set_canvas_stage(&reveal_view);
            let reveal_buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((reveal_buf.width(), reveal_buf.height()), (w, h));
            assert!(reveal_view.feedback.contains(first));
            tap_at(&screen, first_card.0, first_card.1);
            assert!(interact_cmds.lock().unwrap().is_empty(), "reveal must ignore answer taps");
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
    assert!(mem_view.feedback.contains("Cow"));
    assert!(mem_view.options[2].label.is_empty() && mem_view.options[2].art_key.is_empty());
    assert_eq!(mem_view.options[1].art_key, "cow");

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

    let mut matching = mem_snap.clone();
    matching.memory_matched.extend([1, 4]);
    matching.memory_revealed.clear();
    matching.score = 2;
    matching.feedback = "Great job!".into();
    let mut memory_hint = mem_snap.clone();
    memory_hint.feedback = "Remember card 2 and look for its twin.".into();
    let mut miss = memory(&CanvasSessionSnapshot {
        memory_matched: Vec::new(),
        memory_revealed: vec![0, 1],
        feedback: "Nice try! Pick another one.".into(),
        total_rounds: 2,
        score: 0,
        ..mem_snap
    });
    miss.options.truncate(4);
    miss.options[0].label = "Dump Truck".into();
    miss.options[1].label = "Duck".into();
    let photo = |name: &str| {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../spike-ui/fixtures/sounds/thumbs")
            .join(format!("{name}.png"));
        Image::load_from_path(&file).unwrap()
    };
    miss.option_art = vec![photo("dump-truck"), photo("mallard-duck")];
    let mut patterns = build_stage_view(&CanvasSessionSnapshot {
        active: true, title: "Musical Patterns".into(), lang: "en".into(),
        tier: "builtin_template".into(), template_kind: Some(TemplateKind::ChoiceQuiz),
        total_rounds: 4, payload: Some(sample_quiz("en")), ..Default::default()
    }, &[], &Image::default(), None);
    patterns.prompt = "Which tune did you hear?".into();
    for (i, label) in ["Single beep", "Quick pair", "Rising trio", "Four-note fanfare"].iter().enumerate() {
        let option = &mut patterns.options[i];
        option.id = format!("pattern-{}", i + 1);
        option.art_key = option.id.clone();
        option.label = label.to_string();
    }
    let mut quiz_photo = patterns.clone();
    quiz_photo.title = "Guess the Sound".into();
    quiz_photo.prompt = "What made that sound?".into();
    for (i, (id, label)) in
        [("dump-truck", "Dump Truck"), ("mallard-duck", "Duck"), ("hammer", "Hammer"), ("jet", "Fighter Jet")]
            .iter()
            .enumerate()
    {
        quiz_photo.options[i].id = id.to_string();
        quiz_photo.options[i].label = label.to_string();
        quiz_photo.options[i].art_key = id.to_string();
        quiz_photo.option_art.push(photo(id));
    }
    let mut partial = quiz_photo.clone();
    partial.completed = true;
    partial.score = 3;
    let chapter = |index: u32, score| {
        let pack = build_default_story_pack("en");
        build_stage_view(&CanvasSessionSnapshot {
            rtl: false, lang: "en".into(), title: pack.title().into(), payload: Some(pack),
            score, round_index: index, ..story_snap.clone()
        }, &[], &Image::default(), None)
    };
    for (name, view) in [
        ("memory-en", &mem_view), ("memory-hint", &memory(&memory_hint)), ("memory-miss", &miss),
        ("memory-match", &memory(&matching)), ("quiz-pattern", &patterns), ("quiz-photos", &quiz_photo),
        ("quiz-partial", &partial), ("story-he", &story_view), ("story-en", &chapter(0, 0)),
        ("story-pond", &chapter(1, 1)), ("story-meadow", &chapter(2, 1)), ("story-end", &chapter(3, 2)),
    ] {
        for (w, h) in [(1280u32, 800u32), (800u32, 1280u32)] {
            Screen::window(&screen).set_size(slint::LogicalSize::new(w as f32, h as f32));
            Screen::set_palette(&screen, "citrus");
            screen.set_canvas_stage(view);
            let buf = Screen::window(&screen).take_snapshot().unwrap();
            assert_eq!((buf.width(), buf.height()), (w, h));
            if view.completed {
                button(&screen, "1. Play again");
                button(&screen, "2. Done");
            } else {
                assert!(count_band_ink(&buf, 12, 84) > 2_000, "{name} {w}x{h} header blank");
            }
            assert!(count_band_ink(&buf, 120, h - 40) > 80_000, "{name} {w}x{h} content blank");
            if name == "quiz-photos" || name == "quiz-pattern" {
                let (tree, _) = screen.qa_ui_tree();
                let boxes = |suffix: &str| tree["elements"].as_array().unwrap().iter()
                    .filter(|e| e["id"].as_str().is_some_and(|id| id.ends_with(suffix)))
                    .map(|e| serde_json::from_value::<[f32; 4]>(e["bounds"].clone()).unwrap())
                    .collect::<Vec<_>>();
                let labels = boxes("::answer-label");
                let numbers = boxes("::answer-number");
                let photos = boxes("::quiz-photo");
                assert_eq!(boxes("::opt-touch").len(), 4);
                assert_eq!(labels.len(), 4);
                assert_eq!(numbers.len(), 4);
                assert_eq!(photos.len(), view.option_art.len());
                let mut seen: Vec<[f32; 4]> = Vec::new();
                for [x, y, width, height] in labels.into_iter().chain(numbers).chain(photos) {
                    assert!(width >= 24.0 && height >= 24.0 && x >= 0.0 && y >= 0.0);
                    assert!(x + width <= w as f32 + 0.2 && y + height <= h as f32 + 0.2);
                    for [a, b, c, d] in &seen {
                        assert!(x + width <= a + 0.2 || a + c <= x + 0.2 ||
                            y + height <= b + 0.2 || b + d <= y + 0.2, "{name} answer, number or photo overlap");
                    }
                    seen.push([x, y, width, height]);
                }
            }
            if name == "story-en" || name == "story-he" {
                let (x1, y1) = button(&screen, &format!("1. {}", view.options[0].label));
                let (x2, y2) = button(&screen, &format!("2. {}", view.options[1].label));
                if w > h {
                    assert_eq!(x1 > x2, view.rtl);
                } else {
                    assert!(y2 > y1 + 104.0, "portrait story choices stack in reading order");
                }
            }
            if let Some(dir) = &out {
                crate::ui::screen::save_png(&screen, &dir.join(format!("{name}-{w}x{h}.png")))
                    .unwrap();
            }
        }
    }
}

#[test]
fn canvas_states_show_real_actions_and_keep_embedded_touches_separate() {
    let screen = renderer::prepare_fb(renderer::Kind::Headless, Path::new(""), 0).unwrap().screen;
    Screen::set_still(&screen, true);
    Screen::set_state(&screen, "home");
    Screen::set_page(&screen, "home");
    let out = std::env::var_os("QUACK_GAME_VISUAL_DIR").map(PathBuf::from);
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let cmds = hits.clone();
    Screen::on_quack_canvas_interact(&screen, move |cmd, _| cmds.lock().unwrap().push(cmd));
    let pins = hits.clone();
    Screen::on_quack_canvas_save_pack(&screen, move || pins.lock().unwrap().push("pin".into()));
    let closes = hits.clone();
    Screen::on_quack_canvas_close(&screen, move || closes.lock().unwrap().push("back".into()));
    let web = hits.clone();
    Screen::on_quack_canvas_wpe_touch(&screen, move |kind, _, _| web.lock().unwrap().push(format!("web-{kind}")));
    let base = CanvasStageView {
        active: true, title: "Choose a color".into(), subtitle: "Pick a color for the sun.".into(),
        tier: "creative_html".into(),
        options: ["Gold", "Peach", "Pink"].into_iter().map(|label| crate::ui::CanvasOptionItemView {
            id: label.to_lowercase(), label: label.into(), ..Default::default()
        }).collect(),
        ..Default::default()
    };
    for (width, height) in [(1280u32, 800u32), (800, 1280)] {
        let window = Screen::window(&screen);
        window.set_size(slint::LogicalSize::new(width as f32, height as f32));
        let capture = |name: &str, stage: &CanvasStageView| {
            screen.set_canvas_stage(stage);
            let image = window.take_snapshot().unwrap();
            assert_eq!((image.width(), image.height()), (width, height));
            if let Some(dir) = &out {
                std::fs::create_dir_all(dir).unwrap();
                crate::ui::screen::save_png(&screen, &dir.join(format!("{name}-{width}x{height}.png"))).unwrap();
            }
        };
        capture("canvas-native", &base);
        for label in ["Gold", "Peach", "Pink"] {
            tap_button(&screen, label);
        }
        assert_eq!(std::mem::take(&mut *hits.lock().unwrap()), ["gold", "peach", "pink"]);
        let mut frame = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
        for (i, pixel) in frame.make_mut_slice().iter_mut().enumerate() {
            let x = i as i32 % width as i32 - width as i32 / 2;
            let y = i as i32 / width as i32 - height as i32 / 2;
            *pixel = if x*x + y*y < 140*140 {
                slint::Rgba8Pixel { r: 255, g: 207, b: 77, a: 255 }
            } else {
                slint::Rgba8Pixel { r: 12, g: (68 + y / 22 - x / 30) as u8, b: (132 - y / 13) as u8, a: 255 }
            };
        }
        capture("canvas-web", &CanvasStageView {
            has_wpe_frame: true, wpe_frame: Image::from_rgba8(frame), pinned: true, ..base.clone()
        });
        tap_button(&screen, "Unpin");
        tap_button(&screen, "Stay on");
        tap_at(&screen, width as f32 / 2.0, height as f32 / 2.0);
        assert_eq!(std::mem::take(&mut *hits.lock().unwrap()), ["pin", "stay_on", "web-0", "web-2"]);
        let mut stage = CanvasStageView {
            active: true, title: "Fluffy pancakes".into(), tier: "loading".into(),
            template_kind: "board".into(),
            board: crate::ui::BoardView { loading: true, ..Default::default() },
            ..Default::default()
        };
        capture("board-load", &stage);
        tap_button(&screen, "Back");
        assert_eq!(std::mem::take(&mut *hits.lock().unwrap()), ["back"]);
        stage.board.loading = false;
        stage.title = "Drawing".into();
        stage.template_kind = "picture".into();
        stage.tier = "drawing".into();
        stage.subtitle = "Drawing your picture…".into();
        capture("canvas-draw", &stage);
        stage.tier = "picture".into();
        stage.subtitle.clear();
        stage.story_illustration = Image::load_from_path(&Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../spike-ui/ui/design/play/pond.svg")).unwrap();
        capture("canvas-picture", &stage);
        stage.template_kind.clear();
        stage.tier = "error".into();
        stage.title = "Canvas".into();
        capture("canvas-error", &stage);
        let (tree, _) = screen.qa_ui_tree();
        let back = tree["elements"].as_array().unwrap().iter().find(|el|
            el["label"] == "Back" && el["role"] == "Button" && el["bounds"][2].as_f64().unwrap_or_default() >= 240.0
        ).expect("prominent recovery action");
        tap_at(&screen, back["center"][0].as_f64().unwrap() as f32, back["center"][1].as_f64().unwrap() as f32);
        assert_eq!(std::mem::take(&mut *hits.lock().unwrap()), ["back"]);
    }
}
