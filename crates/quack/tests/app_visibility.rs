// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Query the actual item tree, including the elements Slint has made invisible.
#![cfg(feature = "qa")]

use std::{ops::ControlFlow, rc::Rc, time::Duration};

use quack::ui::sw::{CharacterTile, CompanionWindow, MintDevice, MintRoom, SoundPackTile};
use i_slint_backend_testing::{ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time};
use i_slint_core::item_tree::ItemRc;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Image, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, SharedPixelBuffer, VecModel};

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
        assert!(items(&screen, item).is_empty(), "{page} did not unmount on Back");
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

fn tap_element(screen: &CompanionWindow, element: ElementHandle) {
    let pos = element.absolute_position();
    let size = element.size();
    touch(screen, &[(pos.x + size.width / 2.0, pos.y + size.height / 2.0)]);
}

fn settle(screen: &CompanionWindow, component: &str) {
    let _ = items(screen, component).first().expect("page shell").is_visible();
    tick(600);
}

fn open_grid_app(screen: &CompanionWindow, label: &str, width: f32, height: f32) {
    let x = width / 2.0;
    touch(screen, &[(x, height - 18.0), (x, height - 62.0), (x, height - 135.0), (x, height - 252.0)]);
    assert_eq!(screen.get_page(), "apps");
    settle(screen, "QuackAppsLauncher");
    tap_element(screen, ElementHandle::find_by_accessible_label(screen, label)
        .next().unwrap_or_else(|| panic!("missing launcher tile {label}")));
}

fn first_row_y(screen: &CompanionWindow, name: &str) -> f32 {
    let items = items(screen, name);
    let row = items.first().expect("page rows mounted");
    row.map_to_window(row.geometry().origin).y
}

#[test]
fn home_and_character_rows_leave_clock_and_return_at_the_same_scroll() {
    init_no_event_loop();
    // Overflow the character grid in both the five-column and three-column layouts.
    let character_count = 12;
    let mut retained = Vec::new();
    for (width, height) in [(1280, 800), (800, 1280)] {
        let screen = CompanionWindow::new().unwrap();
        screen.window().set_size(PhysicalSize::new(width, height));
        screen.set_page("home".into());
        screen.set_apps_layout("grid".into());
        screen.set_ha_configured(true);
        screen.set_home_connection("ready".into());
        screen.set_home_rooms(ModelRc::from(Rc::new(VecModel::from(vec![MintRoom {
            id: "family-room".into(),
            name: "Family Room".into(),
        }]))));
        screen.set_home_tiles(ModelRc::from(Rc::new(VecModel::from(
            (0..24).map(|i| MintDevice {
                id: format!("light.test_{i}").into(),
                name: format!("Family Room Light {i}").into(),
                room: "family-room".into(),
                kind: "light".into(),
                on: i % 2 == 0,
                level: 60,
                available: true,
                has_controls: true,
                ..Default::default()
            }).collect::<Vec<_>>(),
        ))));
        screen.set_character_library_tiles(ModelRc::from(Rc::new(VecModel::from(
            (0..character_count).map(|i| CharacterTile {
                id: format!("kit-{i}").into(),
                name: format!("Kit {i}").into(),
                enabled: true,
                active: i == 0,
                height_cm: 150,
                thumb: Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::new(200, 240)),
                ..Default::default()
            }).collect::<Vec<_>>(),
        ))));
        screen.show().unwrap();
        for _ in 0..25 {
            tick(16);
            let _ = screen.get_orient_settle_progress();
        }
        assert_eq!(screen.get_orient_settle_progress(), 1.0);

        for (launcher, page, shell, row, expected, scroll_x, scroll_y) in [
            ("Home", "home-app", "QuackMintHomeApp", "MintDeviceTile",
                if width > height { 16 } else { 8 }, 590.0, 520.0),
            ("Settings", "character-library", "QuackCharacterLibrary", "CharacterLibraryCard",
                character_count, 280.0, 435.0),
        ] {
            let open = || {
                open_grid_app(&screen, launcher, width as f32, height as f32);
                if launcher == "Settings" {
                    assert_eq!(screen.get_page(), "quack-settings");
                    settle(&screen, "QuackSettingsPage");
                    tap_element(&screen, ElementHandle::find_by_element_id(
                        &screen, "QuackSettingsPage::lib-touch"
                    ).next().expect("Library & Group button"));
                }
                assert_eq!(screen.get_page(), page);
                settle(&screen, shell);
            };
            open();
            assert_eq!(items(&screen, row).len(), expected);
            if launcher == "Home" {
                tap_element(&screen, ElementHandle::find_by_accessible_label(&screen, "Family Room")
                    .next().expect("Family Room filter"));
                assert_eq!(screen.get_home_room(), "family-room");
            }
            let before = first_row_y(&screen, row);
            // The portrait Home page fits its eight tiles without scrolling.
            if width > height || launcher == "Settings" {
                touch(&screen, &[(scroll_x, scroll_y), (scroll_x, scroll_y - 45.0),
                    (scroll_x, scroll_y - 95.0), (scroll_x, scroll_y - 160.0)]);
                tick(1000);
            }
            let after = first_row_y(&screen, row);
            if width > height || launcher == "Settings" {
                assert!(after < before - 20.0, "{page} did not scroll, {before} -> {after}");
            }

            touch(&screen, &[(50.0, 50.0)]);
            assert_eq!(screen.get_page(), "home");
            assert!(items(&screen, row).is_empty(), "{page} retained its rows on Back");
            settle(&screen, shell);
            let count = items(&screen, row).len();
            eprintln!("{width}x{height} {page} rows after return to Clock: {count}");
            if count > 0 {
                retained.push((width, height, page, count));
            }
            open();
            assert_eq!(items(&screen, row).len(), expected);
            if launcher == "Home" {
                assert_eq!(screen.get_home_room(), "family-room");
            }
            assert!((first_row_y(&screen, row) - after).abs() < 1.0, "{page} lost scroll");
            touch(&screen, &[(50.0, 50.0)]);
            assert_eq!(screen.get_page(), "home");
            settle(&screen, shell);
        }
    }
    assert!(retained.is_empty(), "Clock retained retired rows: {retained:?}");
}
