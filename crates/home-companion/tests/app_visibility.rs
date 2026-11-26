// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Query the actual item tree, including the elements Slint has made invisible.
#![cfg(feature = "qa")]

use std::{ops::ControlFlow, rc::Rc, time::Duration};

use home_companion::ui::sw::{CompanionWindow, SoundPackTile};
use i_slint_backend_testing::{ElementRoot, init_no_event_loop, mock_elapsed_time};
use i_slint_core::item_tree::ItemRc;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, VecModel};

fn items(screen: &CompanionWindow, name: &str) -> Vec<ItemRc> {
    let mut found = Vec::new();
    ItemRc::new_root(screen.item_tree()).visit_descendants(|item| {
        if (0..item.element_count().unwrap_or_default()).any(|index| {
            item.element_type_names_and_ids(index)
                .is_some_and(|names| names.iter().any(|(candidate, _)| candidate == name))
        }) {
            found.push(item.clone());
        }
        ControlFlow::<()>::Continue(())
    });
    found
}

fn first_card_y(screen: &CompanionWindow) -> f32 {
    let cards = items(screen, "SoundLibraryCard");
    let card = cards.first().expect("Sounds cards are instantiated");
    card.map_to_window(card.geometry().origin).y
}

fn tick(ms: u64) {
    mock_elapsed_time(Duration::from_millis(ms));
}

fn touch(screen: &CompanionWindow, points: &[(f32, f32)]) {
    let window = screen.window();
    let position = |(x, y)| LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let first = position(points[0]);
    window.dispatch_event(WindowEvent::PointerMoved { position: first });
    window.dispatch_event(WindowEvent::PointerPressed { position: first, button });
    for &point in &points[1..] {
        tick(30);
        window.dispatch_event(WindowEvent::PointerMoved { position: position(point) });
    }
    window.dispatch_event(WindowEvent::PointerReleased {
        position: position(*points.last().unwrap()),
        button,
    });
}

#[test]
fn hidden_page_contents_unmount_and_return_with_their_state() {
    init_no_event_loop();
    let screen = CompanionWindow::new().unwrap();
    screen.window().set_size(PhysicalSize::new(1280, 800));
    screen.set_page("home".into());
    screen.set_sounds_library_packs(ModelRc::from(Rc::new(VecModel::from(
        (0..12).map(|index| SoundPackTile {
            id: format!("pack-{index}").into(),
            title: format!("Pack {index}").into(),
            ..Default::default()
        }).collect::<Vec<_>>(),
    ))));
    screen.show().unwrap();
    tick(600);

    let pages = [
        ("sounds-library", "QuackSoundsLibrary"),
        ("airplay", "QuackAirPlayApp"),
        ("quack-settings", "QuackSettingsPage"),
    ];
    for (_, item) in pages {
        assert!(items(&screen, item).is_empty(), "hidden {item} is still instantiated");
    }

    for (page, item) in pages {
        screen.set_page(page.into());
        let mounted = items(&screen, item);
        assert_eq!(mounted.len(), 1, "{page} did not mount for entry");
        let _ = mounted[0].is_visible();
        tick(600);
        assert!(mounted[0].is_visible(), "{page} did not finish entering");
        drop(mounted);
        let scrolled = if page == "sounds-library" {
            let before = first_card_y(&screen);
            touch(&screen, &[(560.0, 440.0), (560.0, 390.0), (560.0, 330.0), (560.0, 260.0)]);
            tick(1000);
            let after = first_card_y(&screen);
            assert!(after < before - 30.0, "Sounds did not scroll");
            Some(after)
        } else {
            None
        };
        touch(&screen, &[(50.0, 50.0)]);
        assert_eq!(screen.get_page(), "home", "{page} Back button");
        assert_eq!(items(&screen, item).len(), 1, "{page} vanished before exit fade");
        tick(600);
        assert!(items(&screen, item).is_empty(), "{page} retained its contents after exit");

        screen.set_page(page.into());
        let mounted = items(&screen, item);
        assert_eq!(mounted.len(), 1);
        let _ = mounted[0].is_visible();
        tick(600);
        assert!(mounted[0].is_visible());
        drop(mounted);
        if let Some(before) = scrolled {
            let after = first_card_y(&screen);
            assert!((after - before).abs() < 1.0, "Sounds lost its scroll position on return");
        }
        touch(&screen, &[(50.0, 50.0)]);
        let _ = items(&screen, item);
        tick(600);
    }
}
