// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Slint UI callback wiring for `Ui<S>`.

use super::*;

pub(super) struct ShellHistory {
    pages: Vec<String>,
    position: usize,
}

impl ShellHistory {
    pub(super) fn new() -> Self {
        Self {
            pages: vec!["home".into()],
            position: 0,
        }
    }

    pub(super) fn observe(&mut self, page: String) {
        if page == "mirror" {
            return;
        }
        // Home (Clock) is always the shell root, never a child entry in history.
        if page == "home" {
            self.pages.clear();
            self.pages.push("home".into());
            self.position = 0;
            return;
        }
        if self.pages[self.position] == page {
            return;
        }
        self.pages.truncate(self.position + 1);
        if self.pages.len() == 32 {
            self.pages.remove(1); // Keep the initial Clock as the start of history.
        }
        self.pages.push(page);
        self.position = self.pages.len() - 1;
    }

    pub(super) fn visit(&mut self, page: String, direction: i32, commit: bool) -> String {
        self.observe(page);
        // Never swipe Back or Forward out of Home into stale apps.
        if self.pages[self.position] == "home" {
            return String::new();
        }
        // A pointer-down can look up the Back underlay without moving the cursor.
        let position = match direction {
            -1 => self.position.saturating_sub(1),
            1 => (self.position + 1).min(self.pages.len() - 1),
            0 => self.pages[..=self.position]
                .iter()
                .rposition(|page| page == "home")
                .unwrap_or(self.position),
            _ => self.position,
        };
        if position == self.position {
            return String::new();
        }
        let target = self.pages[position].clone();
        if commit {
            if target == "home" {
                self.pages.clear();
                self.pages.push("home".into());
                self.position = 0;
            } else {
                self.position = position;
            }
        }
        target
    }
}

impl<S: Screen> Ui<S> {
    pub(super) fn wire(self: &Rc<Self>) {
        self.screen.set_home_compact(self.home_compact.get());
        let sensitivity = self
            .settings
            .as_ref()
            .map(Settings::wake_sensitivity)
            .unwrap_or_default();
        self.screen.set_wake_step(sensitivity.step());
        let ui = Rc::downgrade(self);
        self.screen.on_state_changed(move |app, s| {
            let Some(ui) = ui.upgrade() else { return };
            let (screen, pose) = view(ui.view.get());
            // The core's view, or a debug key (1-5 in the simulator).
            let state = if s == screen {
                pose
            } else {
                character_state(&s)
            };
            ui.set_pose(app, state);
        });
        let history = Rc::new(RefCell::new(ShellHistory::new()));
        let shell_history = Rc::clone(&history);
        self.screen
            .on_shell_history(move |page, direction, commit| {
                shell_history.borrow_mut().visit(page, direction, commit)
            });
        let ui = Rc::downgrade(self);
        self.screen.on_page_changed(move |page| {
            history.borrow_mut().observe(page.clone());
            record_user_activity();
            if let Some(ui) = ui.upgrade() {
                ui.desk.borrow_mut().touched = Some(Instant::now());
                ui.on_page(&page);
            }
        });
        if self.opts.demo.is_none() {
            self.screen.on_quack_restart_confirmed(crate::signals::request_restart);
        }
        let tx = self.core.clone();
        self.screen.on_talk_clicked(move || {
            record_user_activity();
            let _ = tx.send(CoreEvent::Ui(UiEvent::Talk));
        });
        let ui = Rc::downgrade(self);
        self.screen.on_character_touched(move || {
            record_user_activity();
            if let Some(ui) = ui.upgrade() {
                ui.wake(WakeSource::Touch);
            }
        });
        let tx = self.core.clone();
        self.screen.on_stop_clicked(move |_| {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Stop));
        });
        let tx = self.core.clone();
        self.screen.on_false_wake_clicked(move || {
            let _ = tx.send(CoreEvent::Ui(UiEvent::FalseWake));
        });
        let tx = self.core.clone();
        let ui = Rc::downgrade(self);
        self.screen.on_message_ok(move |i| {
            // A card from Home Assistant: its own OK.
            if let Some(ui) = ui.upgrade()
                && ui.ha_card_ok(i)
            {
                return;
            }
            // The message card on the home is the first reminder while there is one.
            if let Some(ui) = ui.upgrade()
                && ui.ack_reminder()
            {
                return;
            }
            let _ = tx.send(CoreEvent::Ui(UiEvent::MessageOk(i)));
        });
        let (ui, tx) = (Rc::downgrade(self), self.core.clone());
        self.screen.on_home_assistant_clicked(move || {
            if ui
                .upgrade()
                .is_some_and(|ui| ui.link_instead_of_home_assistant())
            {
                return;
            }
            let _ = tx.send(CoreEvent::Ui(UiEvent::HomeAssistant));
        });
        let (ui, tx) = (Rc::downgrade(self), self.core.clone());
        self.screen.on_volume_key(move |dir| {
            record_user_activity();
            if let Some(ui) = ui.upgrade() {
                ui.wake(WakeSource::Key(if dir > 0 {
                    crate::ui::sensors::KEY_VOLUMEUP
                } else {
                    crate::ui::sensors::KEY_VOLUMEDOWN
                }));
            }
            let r = crate::volume::VolumeRequest::Step { dir, repeat: false };
            let _ = tx.send(CoreEvent::Volume(r));
        });
        let (ui, tx) = (Rc::downgrade(self), self.core.clone());
        self.screen.on_control_tile(move |key| {
            record_user_activity();
            let Some(ui) = ui.upgrade() else { return };
            // Do not call wake(Touch) on Night toggle: manual Night must dim immediately, not wait 60s.
            if key != "night" {
                ui.wake(WakeSource::Touch);
            }
            match key.as_str() {
                "airplay" | "mic" => {
                    let _ = tx.send(CoreEvent::Ui(UiEvent::ControlTile(key)));
                }
                "night" => ui.toggle_night(),
                "dnd" => ui.toggle_dnd(),
                "camera" => ui.open_camera(false),
                "ha" => {
                    ui.screen.set_control_open(false);
                    ui.screen
                        .set_page(if ui.ha_linked.get() { "ha" } else { "setup" });
                    ui.on_page(&ui.screen.get_page());
                }
                _ => {}
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_photo_delete(move || {
            if let Some(ui) = ui.upgrade() {
                ui.photo_delete();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_camera_shoot(move || {
            if let Some(ui) = ui.upgrade() {
                ui.camera_countdown();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_photo_open(move |i| {
            if let Some(ui) = ui.upgrade() {
                ui.photo_open(i);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_done_undo(move || {
            if let Some(ui) = ui.upgrade() {
                ui.undo_done();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_ask_cancel(move || {
            if let Some(ui) = ui.upgrade() {
                let now_ms = (ui.now() * 1000.0) as i64;
                let c = ui.house.borrow_mut().cancel(now_ms);
                match c {
                    house::Cancel::No(id) => {
                        log::info!(event = "house_answer", id = id, yes = false; "house: cancel = no to {id}");
                    }
                    house::Cancel::Later => {
                        log::info!(event = "house_cancel"; "house: cancel, undone when done");
                    }
                    house::Cancel::Undo => ui.undo_done(),
                    house::Cancel::Nothing => {}
                }
                ui.render_house();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_done_ok(move || {
            if let Some(ui) = ui.upgrade() {
                if ui.house.borrow_mut().close_popup() {
                    ui.render_house();
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_ask_answered(move |yes| {
            if let Some(ui) = ui.upgrade() {
                let id = ui.house.borrow_mut().answer(ui.now(), yes);
                if let Some(id) = id {
                    log::info!(event = "house_answer", id = id, yes = yes; "house: {} to {id}", if yes { "yes" } else { "no" });
                    ui.render_house();
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_control_opened(move || {
            if let Some(ui) = ui.upgrade() {
                ui.open_control();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_control_refresh(move || {
            if let Some(ui) = ui.upgrade() {
                ui.refresh_control_preview();
            }
        });
        let tx = self.core.clone();
        self.screen.on_control_volume(move |v| {
            let r = crate::volume::VolumeRequest::Set(v.clamp(0, 100) as u8);
            let _ = tx.send(CoreEvent::Volume(r));
        });
        let tx = self.core.clone();
        let ui = Rc::downgrade(self);
        self.screen.on_volume_hud_changed(move |v| {
            let pct = v.clamp(0, 100) as u8;
            let _ = tx.send(CoreEvent::Volume(crate::volume::VolumeRequest::Set(pct)));
            if let Some(ui) = ui.upgrade() {
                ui.volume_hud_level.set(pct);
                ui.volume_hud_muted.set(pct == 0);
                if pct > 0 {
                    ui.last_nonzero_volume.set(pct);
                }
                ui.show_volume();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_volume_hud_toggled(move || {
            if let Some(ui) = ui.upgrade() {
                ui.toggle_volume_hud();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_volume_hud_mute_toggled(move || {
            if let Some(ui) = ui.upgrade() {
                ui.toggle_volume_hud_mute();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_volume_hud_drag_changed(move |dragging| {
            if let Some(ui) = ui.upgrade() {
                ui.set_volume_hud_dragging(dragging);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_brightness_hud_changed(move |v| {
            if let Some(ui) = ui.upgrade() {
                ui.set_brightness_immediate(v.clamp(5, 100) as u8);
                ui.show_brightness();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_brightness_hud_drag_changed(move |dragging| {
            if let Some(ui) = ui.upgrade() {
                ui.set_brightness_hud_dragging(dragging);
            }
        });
        let tx = self.core.clone();
        self.screen.on_control_alarm_volume(move |v| {
            let _ = tx.send(CoreEvent::Ui(UiEvent::ControlAlarmVolume(v.clamp(30, 100) as u8)));
        });
        let ui = Rc::downgrade(self);
        self.screen.on_control_brightness(move |v| {
            if let Some(ui) = ui.upgrade() {
                ui.set_brightness_immediate(v.clamp(5, 100) as u8);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_control_brightness_auto(move || {
            if let Some(ui) = ui.upgrade() {
                let now = ui.brightness_percent();
                {
                    let mut d = ui.desk.borrow_mut();
                    d.brightness_manual = if d.brightness_manual.is_some() {
                        None
                    } else {
                        Some(now)
                    };
                }
                ui.refresh_control();
                ui.step();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_mirror_poked(move || {
            if let Some(ui) = ui.upgrade() {
                ui.poke_mirror();
            }
        });
        use quack_agent::music::MusicTransportAction;
        let music = |action| {
            let ui = Rc::downgrade(self);
            move || {
                if let Some(ui) = ui.upgrade() {
                    let target = ui.screen.get_music_control_target();
                    let _ = ui
                        .core
                        .send(CoreEvent::Ui(UiEvent::MusicTransport { target, action }));
                }
            }
        };
        self.screen
            .on_music_toggle(music(MusicTransportAction::Toggle));
        self.screen.on_music_next(music(MusicTransportAction::Next));
        self.screen
            .on_music_previous(music(MusicTransportAction::Previous));
        self.screen
            .on_airplay_stop(music(MusicTransportAction::Stop));
        let ui = Rc::downgrade(self);
        self.screen.on_ready_dismissed(move || {
            if let Some(ui) = ui.upgrade() {
                ui.desk.borrow_mut().setup_ready = false;
                ui.refresh_home();
            }
        });
        let ui = Rc::downgrade(self);
        let tx = self.core.clone();
        self.screen.on_mirror_stop(move || {
            let seq = ui.upgrade().map(|u| u.mirror_seq.get()).unwrap_or(0);
            if seq != 0 {
                let _ = tx.send(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(seq)));
            }
        });
        let tx = self.core.clone();
        self.screen.on_mirror_action(move |session, action| {
            let _ = tx.send(CoreEvent::Ui(UiEvent::MirrorAction(session, action)));
        });
        let tx = self.core.clone();
        self.screen.on_tap(move || {
            record_user_activity();
            let _ = tx.send(CoreEvent::Ui(UiEvent::Tap));
        });
        let ui = Rc::downgrade(self);
        self.screen.on_back_pressed(move || {
            if let Some(ui) = ui.upgrade() {
                ui.back_pending.set(Some(Instant::now()));
            }
        });
        let tx = self.core.clone();
        self.screen.on_screenshot_requested(move |_| {
            let _ = tx.send(CoreEvent::Ui(UiEvent::Screenshot));
        });
        // Timers and alarms by touch.
        let ui = Rc::downgrade(self);
        self.screen.on_timer_start(move |minutes| {
            if let Some(ui) = ui.upgrade() {
                ui.send(UiEvent::TimerStart(minutes as u64 * 60, None));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_timer_pause(move |id| {
            if let Some(ui) = ui.upgrade() {
                ui.send(UiEvent::TimerPause(id));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_timer_cancel(move |id| {
            if let Some(ui) = ui.upgrade() {
                ui.remove_later(Undo::Timer(id));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_alarm_delete(move |id| {
            if let Some(ui) = ui.upgrade() {
                ui.remove_later(Undo::Alarm(id));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_undo_clicked(move || {
            if let Some(ui) = ui.upgrade() {
                ui.undo_timer.stop();
                ui.desk.borrow_mut().undo = None;
                ui.refresh_desk();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_alarm_save(move |h, m, days| {
            if let Some(ui) = ui.upgrade() {
                ui.send(UiEvent::AlarmSave(h, m, days));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_alarm_toggled(move |id, on| {
            if let Some(ui) = ui.upgrade() {
                ui.send(UiEvent::AlarmToggle(id, on));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_snooze(move || {
            if let Some(ui) = ui.upgrade() {
                ui.send(UiEvent::Snooze);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_notice_ok(move || {
            if let Some(ui) = ui.upgrade() {
                ui.notice_done(false);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_notice_snooze(move || {
            if let Some(ui) = ui.upgrade() {
                ui.notice_done(true);
            }
        });
        // Conversations.
        let ui = Rc::downgrade(self);
        self.screen.on_chat_new(move || {
            if let Some(ui) = ui.upgrade() {
                ui.history.borrow_mut().start_over();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_chat_clear(move || {
            if let Some(ui) = ui.upgrade() {
                ui.history.borrow_mut().clear();
                ui.clear_dialogue();
                log::info!(event = "conversations_cleared"; "conversations cleared");
                ui.refresh_desk();
            }
        });
        // Settings → Home Assistant: the setup thread does the work, the page shows its rows.
        let ui = Rc::downgrade(self);
        self.screen.on_ha_check(move || {
            if let Some(ui) = ui.upgrade() {
                if ui.ha_linked.get() {
                    ui.ha_send(crate::ha::setup::SetupCmd::Repair, true);
                } else {
                    ui.screen.set_page("setup");
                    ui.on_page("setup");
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_ha_repair(move |_id| {
            if let Some(ui) = ui.upgrade() {
                ui.ha_send(crate::ha::setup::SetupCmd::Repair, true);
            }
        });
        let ui = Rc::downgrade(self);
        let ui2 = Rc::downgrade(self);
        self.screen.on_ha_dismiss(move || {
            if let Some(ui) = ui2.upgrade() {
                ui.ha_page.borrow_mut().status.clear();
                ui.render_ha();
            }
        });
        self.screen.on_ha_ok(move || {
            if let Some(ui) = ui.upgrade() {
                let after_link = {
                    let mut p = ui.ha_page.borrow_mut();
                    p.done = false;
                    p.status.clear();
                    std::mem::take(&mut p.after_link)
                };
                ui.render_ha();
                // Right after the QR link: back to the home, where a card says it is done and
                // opens Home Assistant's view.
                if after_link {
                    ui.desk.borrow_mut().setup_ready = true;
                    ui.screen.set_page("home");
                    ui.refresh_home();
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_ha_unlink(move || {
            if let Some(ui) = ui.upgrade() {
                log::info!(event = "ha_setup"; "unlink asked on the screen");
                ui.ha_send(crate::ha::setup::SetupCmd::Unlink, true);
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_save_chat_toggled(move |keep| {
            if let Some(ui) = ui.upgrade() {
                ui.history.borrow_mut().set_keep(keep);
                if !keep {
                    ui.clear_dialogue();
                }
                ui.refresh_desk();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_wake_step_changed(move |step| {
            if let Some(ui) = ui.upgrade() {
                let s = WakeSensitivity::from_step(step);
                ui.screen.set_wake_step(s.step());
                // The core saves it and has the wake word thread apply it.
                ui.send(UiEvent::WakeSensitivity(s));
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_home_compact_changed(move |on| {
            if let Some(ui) = ui.upgrade() {
                ui.home_compact.set(on);
                ui.screen.set_home_compact(on);
                if let Some(s) = &ui.settings {
                    s.save_home_compact(on);
                }
                log::info!(event = "home_compact", on = on; "home: {}", if on { "compact" } else { "normal" });
                ui.refresh_desk();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_night_changed(move |on, start, end| {
            if let Some(ui) = ui.upgrade() {
                ui.desk.borrow_mut().night = (on, start, end);
                if let Some(s) = &ui.settings {
                    s.save_night(on, start, end);
                }
                ui.refresh_desk();
                ui.tick_clock();
            }
        });
        let ui = Rc::downgrade(self);
        self.screen.on_setup_later(move || {
            if let Some(ui) = ui.upgrade()
                && let Some(s) = &ui.settings
            {
                s.save_setup_later();
            }
        });
    }
}
