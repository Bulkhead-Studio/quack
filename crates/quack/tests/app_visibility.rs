// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Query the actual item tree, including the elements Slint has made invisible.
#![cfg(feature = "qa")]

use std::{ops::ControlFlow, rc::Rc, sync::Mutex, time::Duration};

static SLINT_TEST_LOCK: Mutex<()> = Mutex::new(());

use quack::ui::sw::{CompanionWindow, MintDevice, MintRoom, SoundPackTile};
use i_slint_backend_testing::{ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time};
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

fn screen_with_back_route() -> CompanionWindow {
    let screen = CompanionWindow::new().unwrap();
    // The item-tree fixture omits the runtime history owner.
    screen.on_shell_history(|_, direction, _| {
        if direction == -1 { "home".into() } else { "".into() }
    });
    screen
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
    let _guard = SLINT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_no_event_loop();
    let screen = screen_with_back_route();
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
    for _ in 0..25 {
        tick(24);
        let _ = screen.get_qa_transitions_settled();
    }
}

fn open_grid_app(screen: &CompanionWindow, label: &str, width: f32, height: f32) {
    touch(screen, &[(width / 2.0, height / 2.0)]);
    tick(250);
    tap_element(screen, ElementHandle::find_by_accessible_label(screen, "Apps")
        .next().expect("Apps dock button"));
    assert_eq!(screen.get_page(), "apps");
    settle(screen, "QuackAppsLauncher");
    tap_element(screen, ElementHandle::find_by_accessible_label(screen, label)
        .next().unwrap_or_else(|| panic!("missing launcher tile {label}")));
}

#[test]
fn home_rows_leave_clock_and_return_at_the_same_scroll() {
    let _guard = SLINT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_no_event_loop();
    for (width, height) in [(1280, 800), (800, 1280)] {
        let screen = screen_with_back_route();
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
        screen.show().unwrap();
        for _ in 0..25 {
            tick(16);
            let _ = screen.get_orient_settle_progress();
        }
        assert_eq!(screen.get_orient_settle_progress(), 1.0);

        let per_page = if width > height { 6 } else { 8 };
        let device_y = |index| {
            let label = format!("Family Room Light {index}");
            ElementHandle::find_by_accessible_label(&screen, &label)
                .next().map(|el| el.absolute_position().y)
        };
        screen.on_home_tile_toggled(|_| panic!("paging toggled a device"));
        screen.on_home_device_command(|_, _, _| panic!("paging sent a device command"));
        screen.on_home_level_changed(|_, _| panic!("paging changed a level"));
        let open = || {
            open_grid_app(&screen, "Home", width as f32, height as f32);
            assert_eq!(screen.get_page(), "home-app");
            settle(&screen, "QuackMintHomeApp");
        };
        open();
        assert_eq!(items(&screen, "MintDeviceTile").len(), 3, "favorites overview");
        assert!(device_y(0).is_some() && device_y(2).is_some() && device_y(3).is_none());
        let rooms_btn = ElementHandle::find_by_accessible_label(&screen, "Rooms")
            .next().expect("Rooms filter toggle");
        let rpos = rooms_btn.absolute_position();
        let rsz = rooms_btn.size();
        // Tap below the subpage tray drag strip.
        touch(&screen, &[(rpos.x + rsz.width / 2.0, rpos.y + rsz.height - 8.0)]);
        tick(32);
        assert_eq!(items(&screen, "HomeChoice").len(), 2, "All rooms and Family Room");
        tap_element(&screen, ElementHandle::find_by_accessible_label(&screen, "Family Room")
            .next().expect("Family Room filter"));
        tick(32);
        assert_eq!(screen.get_home_room(), "family-room");
        assert_eq!(items(&screen, "MintDeviceTile").len(), per_page);
        let top = device_y(0).expect("first device on the first room page");
        tap_element(&screen, ElementHandle::find_by_accessible_label(&screen, "Next page")
            .next().expect("Home page control"));
        tick(32);
        assert_eq!(items(&screen, "MintDeviceTile").len(), per_page);
        assert!(device_y(0).is_none(), "previous page still mounted");
        assert_eq!(device_y(per_page), Some(top), "second page starts at the same inset");

        // A partial swipe can expose two adjacent pages. Both the device
        // identities and their offsets must survive leaving Home.
        touch(&screen, &[(590.0, 520.0), (590.0, 475.0), (590.0, 425.0), (590.0, 360.0)]);
        tick(1000);
        let after = (0..24).map(device_y).collect::<Vec<_>>();
        assert!(after[per_page].is_none_or(|y| y < top - 20.0), "Home did not scroll");
        let mounted = items(&screen, "MintDeviceTile").len();
        assert!((per_page..=per_page * 2).contains(&mounted));
        assert_eq!(after.iter().flatten().count(), mounted);

        touch(&screen, &[(50.0, 50.0)]);
        assert_eq!(screen.get_page(), "home");
        settle(&screen, "QuackMintHomeApp");
        assert!(items(&screen, "MintDeviceTile").is_empty(), "Clock retained Home tiles");
        open();
        assert_eq!(screen.get_home_room(), "family-room");
        assert_eq!((0..24).map(device_y).collect::<Vec<_>>(), after, "Home lost scroll");
        touch(&screen, &[(50.0, 50.0)]);
        assert_eq!(screen.get_page(), "home");
        settle(&screen, "QuackMintHomeApp");
    }
}

#[test]
fn games_launcher_tile_opens_play_library_in_landscape_and_portrait() {
    let _guard = SLINT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_no_event_loop();
    for (width, height) in [(1280, 800), (800, 1280)] {
        for (ha_configured, cameras_available) in [
            (true, true),
            (true, false),
            (false, true),
            (false, false),
        ] {
            let screen = screen_with_back_route();
            screen.window().set_size(PhysicalSize::new(width, height));
            screen.set_page("home".into());
            screen.set_apps_layout("grid".into());
            screen.set_ha_configured(ha_configured);
            screen.set_cameras_available(cameras_available);
            screen.show().unwrap();
            for _ in 0..25 {
                tick(16);
                let _ = screen.get_orient_settle_progress();
            }
            tap_element(
                &screen,
                ElementHandle::find_by_accessible_label(&screen, "Apps")
                    .next()
                    .expect("Apps dock button"),
            );
            assert_eq!(screen.get_page(), "apps");
            settle(&screen, "QuackAppsLauncher");
            tap_element(
                &screen,
                ElementHandle::find_by_accessible_label(&screen, "Games")
                    .next()
                    .expect("missing launcher tile Games"),
            );
            assert_eq!(
                screen.get_page(),
                "play",
                "tapping Games in Apps launcher must open play page ({width}x{height}, ha={ha_configured}, cam={cameras_available})"
            );
            settle(&screen, "QuackPlayLibrary");
            let mounted = items(&screen, "QuackPlayLibrary");
            assert_eq!(mounted.len(), 1, "QuackPlayLibrary must mount cleanly");
            assert!(mounted[0].is_visible(), "QuackPlayLibrary must be visible");
        }
    }
}

#[test]
fn cameras_launcher_tile_visibility_and_open_in_landscape_and_portrait() {
    let _guard = SLINT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    init_no_event_loop();
    for (width, height) in [(1280, 800), (800, 1280)] {
        // Hidden when no cameras are configured.
        let hidden = screen_with_back_route();
        hidden.window().set_size(PhysicalSize::new(width, height));
        hidden.set_page("home".into());
        hidden.set_apps_layout("grid".into());
        hidden.set_ha_configured(true);
        hidden.set_cameras_available(false);
        hidden.show().unwrap();
        for _ in 0..25 {
            tick(16);
            let _ = hidden.get_orient_settle_progress();
        }
        tap_element(
            &hidden,
            ElementHandle::find_by_accessible_label(&hidden, "Apps")
                .next()
                .expect("Apps dock button"),
        );
        assert_eq!(hidden.get_page(), "apps");
        settle(&hidden, "QuackAppsLauncher");
        assert!(
            ElementHandle::find_by_accessible_label(&hidden, "Cameras")
                .next()
                .is_none(),
            "Cameras tile must stay hidden when cameras_available=false ({width}x{height})"
        );

        // Visible and launchable when cameras are configured.
        let screen = screen_with_back_route();
        let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let opened_cb = Rc::clone(&opened);
        let weak = screen.as_weak();
        screen.on_app_opened(move |app| {
            opened_cb.borrow_mut().push(app.to_string());
            if app == "cameras"
                && let Some(w) = weak.upgrade()
            {
                w.set_page("cameras".into());
            }
        });
        screen.window().set_size(PhysicalSize::new(width, height));
        screen.set_page("home".into());
        screen.set_apps_layout("grid".into());
        screen.set_ha_configured(true);
        screen.set_cameras_available(true);
        screen.show().unwrap();
        for _ in 0..25 {
            tick(16);
            let _ = screen.get_orient_settle_progress();
        }
        tap_element(
            &screen,
            ElementHandle::find_by_accessible_label(&screen, "Apps")
                .next()
                .expect("Apps dock button"),
        );
        assert_eq!(screen.get_page(), "apps");
        settle(&screen, "QuackAppsLauncher");
        tap_element(
            &screen,
            ElementHandle::find_by_accessible_label(&screen, "Cameras")
                .next()
                .unwrap_or_else(|| panic!("missing launcher tile Cameras ({width}x{height})")),
        );
        assert_eq!(
            opened.borrow().as_slice(),
            &["cameras"],
            "tapping Cameras tile must emit app_opened(\"cameras\") ({width}x{height})"
        );
        assert_eq!(screen.get_page(), "cameras");
        settle(&screen, "QuackCamerasApp");
        let mounted = items(&screen, "QuackCamerasApp");
        assert_eq!(mounted.len(), 1, "QuackCamerasApp must mount cleanly ({width}x{height})");
        assert!(mounted[0].is_visible(), "QuackCamerasApp must be visible ({width}x{height})");
    }
}
