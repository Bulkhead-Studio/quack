// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Desk views, control center, night schedule, DND, screen-off, and undo timers.

use super::*;

impl<S: Screen> Ui<S> {
    /// The controls over the mirrored screen: shown now, hidden [`MIRROR_CHROME`] after the
    /// last touch (the demos keep them).
    pub(super) fn poke_mirror(&self) {
        self.screen.set_mirror_chrome(true);
        if self.opts.demo.is_some() {
            return;
        }
        let ui = self.this.borrow().clone();
        self.mirror_timer
            .start(TimerMode::SingleShot, MIRROR_CHROME, move || {
                if let Some(ui) = ui.upgrade() {
                    ui.screen.set_mirror_chrome(false);
                }
            });
    }

    pub(super) fn hide_volume(&self) {
        self.volume_timer.stop();
        self.volume_hud_dragging.set(false);
        self.screen.set_volume_shown(false);
    }

    pub(super) fn hide_brightness(&self) {
        self.brightness_timer.stop();
        self.brightness_hud_dragging.set(false);
        self.screen.set_brightness_shown(false);
    }

    /// Reveal the last published speaker state until [`VOLUME_BAR`] after the last call.
    /// Suspends the auto-hide timer while the user is actively holding/dragging the VolumeHud slider.
    pub(super) fn show_volume(&self) {
        self.hide_brightness();
        self.screen.set_volume_shown(true);
        if self.volume_hud_dragging.get() {
            self.volume_timer.stop();
            return;
        }
        let ui = self.this.borrow().clone();
        self.volume_timer
            .start(TimerMode::SingleShot, VOLUME_BAR, move || {
                if let Some(ui) = ui.upgrade()
                    && !ui.volume_hud_dragging.get()
                {
                    ui.screen.set_volume_shown(false);
                }
            });
    }

    pub(super) fn toggle_volume_hud(&self) {
        if self.screen.get_volume_shown() && !self.volume_hud_dragging.get() {
            self.volume_timer.stop();
            self.screen.set_volume_shown(false);
        } else {
            self.show_volume();
        }
    }

    /// Handle VolumeHud pointer hold/drag rescue: pressing/holding immediately cancels any in-flight
    /// exit and suspends the auto-hide timer until pointer release/cancel.
    pub(super) fn set_volume_hud_dragging(&self, dragging: bool) {
        self.volume_hud_dragging.set(dragging);
        if dragging {
            self.hide_brightness();
            self.volume_timer.stop();
            self.screen.set_volume_shown(true);
        } else {
            self.show_volume();
        }
    }

    /// Reveal the top BrightnessHud until [`VOLUME_BAR`] after the last call.
    /// Mutually exclusive with VolumeHud and suspends auto-hide while the slider is dragged.
    pub(super) fn show_brightness(&self) {
        self.hide_volume();
        self.screen.set_brightness_shown(true);
        if self.brightness_hud_dragging.get() {
            self.brightness_timer.stop();
            return;
        }
        let ui = self.this.borrow().clone();
        self.brightness_timer
            .start(TimerMode::SingleShot, VOLUME_BAR, move || {
                if let Some(ui) = ui.upgrade()
                    && !ui.brightness_hud_dragging.get()
                {
                    ui.screen.set_brightness_shown(false);
                }
            });
    }

    /// Handle BrightnessHud pointer hold/drag rescue: suspends auto-hide while dragging.
    pub(super) fn set_brightness_hud_dragging(&self, dragging: bool) {
        self.brightness_hud_dragging.set(dragging);
        if dragging {
            self.hide_volume();
            self.brightness_timer.stop();
            self.screen.set_brightness_shown(true);
        } else {
            self.show_brightness();
        }
    }

    /// Toggle speaker mute from VolumeHud's squared mute key (`0% <-> last_nonzero_volume`).
    pub(super) fn toggle_volume_hud_mute(&self) {
        let cur_level = self.volume_hud_level.get();
        let is_muted = self.volume_hud_muted.get() || cur_level == 0;
        let next = if is_muted {
            self.last_nonzero_volume.get().clamp(10, 100)
        } else {
            if cur_level > 0 {
                self.last_nonzero_volume.set(cur_level);
            }
            0
        };
        let _ = self
            .core
            .send(CoreEvent::Volume(crate::volume::VolumeRequest::Set(next)));
        self.show_volume();
    }

    // ---- the desk ---------------------------------------------------------------------------

    /// Night mode now (the schedule) and whether its layout shows (the home, nobody awake);
    /// true when what is drawn must change.
    /// Decodes the night's animations a little before the night, frees them a little after it
    /// (once a minute).
    pub(super) fn night_sheets(&self) {
        if self.opts.demo.is_some()
            || !self.opts.screen.animations
            || self.opts.quack_managed_character
        {
            return;
        }
        let Some(character) = self.character.as_deref() else {
            return;
        };
        let (on, start, end) = self.desk.borrow().night;
        let t = now_unix() as i64;
        let hour = |dt: i64| local_hm(t + dt).0[..2].parse::<u32>().unwrap_or(0);
        let want = [-NIGHT_MARGIN_S, 0, NIGHT_MARGIN_S]
            .iter()
            .any(|dt| is_night(hour(*dt), on, start, end));
        let mut m = self.motion.borrow_mut();
        let have = NIGHT_CLIPS.iter().any(|n| m.clips.contains_key(n));
        if want && !have && m.incoming.is_none() {
            let anims: Vec<Animation> = NIGHT_CLIPS
                .iter()
                .filter_map(|n| character.animation(n).cloned())
                .collect();
            if !anims.is_empty() {
                log::info!(event = "night_sheets", on = true; "night animations: decoding");
                m.incoming = Some(anim::load_in_background(anims, character.background));
            }
        } else if !want && have {
            for n in NIGHT_CLIPS {
                m.clips.remove(n);
                m.seq.remove(n);
            }
            drop(m);
            give_back_memory();
            log::info!(event = "night_sheets", on = false; "night animations freed");
        }
    }

    /// The start-up animation is over for good: its sheet goes (once its frame is off the
    /// screen the memory goes back too: [`give_back_memory`] at the next minute's tick).
    pub(super) fn drop_loading_clip(m: &mut Motion) {
        if m.clips.remove("loading").is_some() {
            m.seq.remove("loading");
            log::info!("start-up animation freed");
        }
    }

    /// Refreshes Control Tray tiles during a live top-edge pull WITHOUT setting `control_open = true`
    /// mid-drag (so the pull `TouchArea` stays mounted until release).
    pub fn refresh_control_preview(&self) {
        *self.wifi_name.borrow_mut() = self.wifi_cache.ssid();
        self.refresh_control();
        self.trigger_wifi_refresh();
    }

    /// The control center comes down (the pull from the top, here or over "Casa").
    /// Uses the background-cached Wi-Fi SSID, Bluetooth proxy state, and camera shutter state
    /// immediately (0 ms UI-thread stall) and kicks off an async refresh in the background.
    pub fn open_control(&self) {
        *self.wifi_name.borrow_mut() = self.wifi_cache.ssid();
        self.wake(WakeSource::Touch);
        self.hide_volume();
        self.hide_brightness();
        self.screen.set_control_open(true);
        self.refresh_control();
        self.trigger_wifi_refresh();
    }

    /// The control center's tiles from what is true now (0 ms UI-thread I/O).
    pub(super) fn refresh_control(&self) {
        if self.opts.demo.is_some() {
            return;
        }
        let bt_status = self.bt_cache.status();
        let lens_covered = self.bt_cache.lens_covered();
        let bluetooth = match bt_status {
            BtStatus::Absent => None,
            BtStatus::BtProxy { active } | BtStatus::BlueZ { active } => Some(active),
        };
        let st = {
            let d = self.desk.borrow();
            crate::ui::control::ControlState {
                wifi: self.wifi_name.borrow().clone(),
                bluetooth,
                airplay: d.control_airplay.clone().map(|s| s.unwrap_or_default()),
                mic_on: d.mic_on,
                mic_switch_off: d.mic_switch_off,
                night_now: d.night_now,
                focus: self.opts.quack_managed_character.then_some(d.focus_mode),
                night_from: format!("{:02}:00", d.night.1),
                dnd: self.dnd_until_hm(),
                ha: self.ha_linked.get().then_some(true),
                camera: self.camera.then(|| {
                    use crate::ui::control::Camera;
                    if self.photo_rx.borrow().is_some() {
                        Camera::Busy
                    } else if lens_covered == Some(true) {
                        Camera::Covered
                    } else {
                        Camera::Ready
                    }
                }),
            }
        };
        let (auto, pct) = {
            let d = self.desk.borrow();
            (d.brightness_manual.is_none(), d.brightness_manual)
        };
        let pct = pct.unwrap_or_else(|| self.brightness_percent());
        let l = self.locale.borrow();
        let w = |k: &str| l.text(k).to_string();
        let mut tiles = crate::ui::control::tiles(&st, &w);

        // The stock tray retains its historical adapter-dependent layout.
        match bt_status {
            BtStatus::BtProxy { active } | BtStatus::BlueZ { active } => {
                if let Some(tile) = tiles.iter_mut().find(|tile| tile.key == "bluetooth") {
                    if matches!(bt_status, BtStatus::BtProxy { .. })
                        && !self.opts.quack_managed_character
                    {
                        tile.label = "Bluetooth Proxy".into();
                    }
                    tile.status = if active { "Active" } else { "Off" }.into();
                }
            }
            BtStatus::Absent if !self.opts.quack_managed_character => {
                if let Some(bt_idx) = tiles.iter().position(|t| t.key == "bluetooth") {
                    if let Some(ha_idx) = tiles.iter().position(|t| t.key == "ha") {
                        let ha_tile = tiles.remove(ha_idx);
                        tiles[bt_idx] = ha_tile;
                    } else {
                        tiles.remove(bt_idx);
                    }
                }
            }
            BtStatus::Absent => {}
        }

        self.screen.set_control(
            self.screen.get_control_open(),
            &tiles,
            pct,
            auto,
            &w("cc_auto"),
        );
    }

    /// The backlight now, as a percentage of the configured full level.
    pub(super) fn brightness_percent(&self) -> u8 {
        let full = self.opts.screen.levels.active.max(1);
        let now = self.motion.borrow().backlight.current().unwrap_or(full);
        ((now as u64 * 100 / full as u64).clamp(5, 100)) as u8
    }

    /// The control center's Night toggle: switches Night mode immediately (closes the tray and
    /// clears the 60 s awake timer when turning Night ON so dim layout + sleeping pose land at once).
    pub(super) fn toggle_night(&self) {
        let next_night = {
            let mut d = self.desk.borrow_mut();
            let next = !d.night_now;
            d.night_override = Some(next);
            log::info!(event = "night", on = next, by = "control"; "night mode {} (control center)", if next { "on" } else { "off" });
            next
        };
        if next_night {
            self.motion.borrow_mut().awake.clear_awake();
            self.screen.set_control_open(false);
        }
        self.update_night(Instant::now());
        self.refresh_control();
        self.step();
        if let Some(cb) = self.night_override_cb.borrow().as_ref() {
            cb(next_night);
        }
    }

    pub(super) fn update_night(&self, now: Instant) -> bool {
        let (on, start, end) = self.desk.borrow().night;
        let hour = local_now().3 as u32;
        let scheduled = self.opts.demo.is_none() && is_night(hour, on, start, end);
        let (night, forced_on) = {
            let mut d = self.desk.borrow_mut();
            // The control center's choice lasts until the schedule says the same.
            if !self.opts.quack_managed_character && d.night_override == Some(scheduled) {
                d.night_override = None;
            }
            let effective = d.night_override.unwrap_or(scheduled);
            (effective, d.night_override == Some(true))
        };
        let awake = {
            let m = self.motion.borrow();
            m.awake.is_awake(now) || m.loading_until.is_some()
        };
        let shown = night
            && (!awake || forced_on)
            && matches!(self.view.get(), Phase::Home | Phase::Offline)
            && self.screen.get_page() == "home";
        let mut d = self.desk.borrow_mut();
        if self.opts.demo.is_some() {
            return false;
        }
        let changed = d.night_shown != shown;
        if d.night_now != night {
            log::info!(event = "night", on = night; "night mode {}", if night { "on" } else { "off" });
        }
        d.night_now = night;
        d.night_shown = shown;
        drop(d);
        if changed {
            self.refresh_night_line();
        }
        changed
    }

    pub(super) fn refresh_night_line(&self) {
        let d = self.desk.borrow();
        if !d.night_shown {
            self.screen.set_night(false, "", false);
            return;
        }
        let now = crate::alarms::Now::at(self.now() as i64);
        let alarms = crate::alarms::Alarms::from_list(d.alarms.clone());
        if let Some((a, _)) = alarms.next_within(now, NIGHT_ALARM_MINUTES) {
            self.screen.set_night(true, &a.time(), true);
        } else if let Some(t) = d.timers.iter().find(|t| !t.paused) {
            self.screen
                .set_night(true, &format!("{} {}", t.name, t.left), false);
        } else {
            self.screen.set_night(true, "", false);
        }
    }

    /// A page was opened: its data, fresh.
    /// The setup page opened: listen for Home Assistant's answer and show the QR code.
    /// The Home Assistant button while Home Assistant is not linked (no token of either kind):
    /// the link page with its QR code instead of a view that cannot log in. True = handled.
    pub fn link_instead_of_home_assistant(&self) -> bool {
        if self.opts.demo.is_some() {
            return false;
        }
        if !self.ha_linked.get() {
            log::info!("Home Assistant button while not linked: the link page");
            self.screen.set_page("setup");
            return true;
        }
        // No view on this device (an image without WPE WebKit, `[web] enabled = false`): the
        // body's own Home Assistant page instead of a button that does nothing.
        if !crate::ui::webview::present() {
            log::info!("Home Assistant button without the view: the Home Assistant page");
            self.screen.set_page("ha");
            return true;
        }
        false
    }

    pub(super) fn start_link(&self) {
        if self.link.borrow().is_some() || self.opts.demo.is_some() {
            return;
        }
        *self.wifi_name.borrow_mut() = self.wifi_cache.ssid();
        self.trigger_wifi_refresh();
        self.refresh_desk();
        let name = helpers::DEVICE_NAME;
        let (setup, no_url) = {
            let l = self.locale.borrow();
            let setup = self.opts.link.clone().map(|mut s| {
                s.name = name.to_owned();
                s.done_text = word(&l, "link_page_done", name);
                s.failed_text = word(&l, "link_page_failed", name);
                s
            });
            (setup, word(&l, "setup_no_url", name))
        };
        let linked = self.ha_linked.get();
        let Some(setup) = setup else {
            self.screen.set_setup_link(None, &no_url, false);
            return;
        };
        match crate::ha::link::Link::start(setup) {
            Ok(link) => {
                let qr = qr_image(&link.authorize_url);
                let status = if linked {
                    word(&self.locale.borrow(), "setup_already", name)
                } else {
                    String::new()
                };
                self.screen.set_setup_link(qr, &status, false);
                *self.link.borrow_mut() = Some(link);
            }
            Err(e) => {
                log::warn!(event = "ha_link"; "Home Assistant link: {e}");
                let l = self.locale.borrow();
                self.screen
                    .set_setup_link(None, &word(&l, "setup_cannot", name), false);
            }
        }
    }

    /// The page the first start opens with, if any (the device only): the QR link when a Home
    /// Assistant URL is configured (until "Later" or linked). Without Home Assistant, boot
    /// straight to the clock.
    pub(super) fn first_page(&self) -> Option<&'static str> {
        if !self.opts.setup_at_start || self.opts.first_start.home_assistant {
            return None;
        }
        let later = self.settings.as_ref().is_some_and(Settings::setup_later);
        if later || self.ha_linked.get() {
            return None;
        }
        Some("setup")
    }

    /// The link's news (from [`Ui::poll`]).
    pub(super) fn poll_link(&self) {
        // The QR code is being scanned with the phone: no touch for a while, but the user is
        // looking at it. Kept bright (every few seconds, not every poll).
        if self.link.borrow().is_some()
            && self
                .ha_keep
                .get()
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.ha_keep.set(Some(Instant::now()));
            self.wake(WakeSource::Setup);
        }
        // "Linked" stays on screen a moment, then "opening Home Assistant…" until its view is
        // ready and slides in over this page (webview.rs).
        if self
            .link_done
            .get()
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(1500))
        {
            self.link_done.set(None);
            if self.screen.get_page() == "setup"
                && self.ha_setup.borrow().is_some()
                && !self.ha_configured()
            {
                // First link: Home Assistant is set up for the body, with the user's yes.
                self.ha_page.borrow_mut().after_link = true;
                self.screen.set_page("ha");
            } else if self.screen.get_page() == "setup" && crate::ui::webview::present() {
                let l = self.locale.borrow();
                self.screen.set_setup_link(
                    None,
                    &word(&l, "setup_opening", helpers::DEVICE_NAME),
                    true,
                );
                drop(l);
                crate::ui::webview::request_open();
            }
        }
        let ev = match self.link.borrow().as_ref() {
            Some(l) => l.poll(),
            None => return,
        };
        let name = helpers::DEVICE_NAME;
        match ev {
            Some(crate::ha::link::LinkEvent::Linked) => {
                self.link.borrow_mut().take();
                self.wake(WakeSource::Setup);
                self.ha_linked.set(true);
                let l = self.locale.borrow();
                self.screen
                    .set_setup_link(None, &word(&l, "setup_linked", name), true);
                drop(l);
                self.refresh_settings();
                crate::ui::webview::request_login();
                self.link_done.set(Some(Instant::now()));
                self.send(UiEvent::HomeAuthChanged);
                self.send(UiEvent::Success);
            }
            Some(crate::ha::link::LinkEvent::Failed(_)) => {
                let l = self.locale.borrow();
                self.screen
                    .set_setup_link(None, &word(&l, "setup_failed", name), false);
            }
            None => {}
        }
    }

    pub(super) fn on_page(self: &Rc<Self>, page: &str) {
        if self.video_keeps_awake() {
            self.step();
        }
        if self
            .back_pending
            .take()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            self.send(if page == "home" {
                UiEvent::Home
            } else {
                UiEvent::Tap
            });
        }
        if page == "setup" {
            self.start_link();
        } else if self.link.borrow().is_some() {
            // Leaving the page closes the port.
            self.link.borrow_mut().take();
        }
        // The camera runs only on its page.
        if page == "camera" {
            self.camera_start();
        } else {
            self.camera_stop();
        }
        if page == "photos" {
            self.refresh_photos();
        }
        match page {
            "chat" => self.refresh_chat(),
            "timers" => self.refresh_timers(),
            "settings" | "screen" => self.refresh_settings(),
            "ha" if self.ha_linked.get() => self.ha_send(crate::ha::setup::SetupCmd::Check, false),
            "ha" => self.render_ha(),
            _ => {}
        }
        // The mirroring card is there only while its page is not.
        if self.desk.borrow().mirror.is_some() {
            self.refresh_home();
        }
        if page == "home" && self.update_night(Instant::now()) {
            self.show(self.view.get());
        }
    }

    /// Everything on the desk (start, language, a setting).
    pub(super) fn refresh_desk(&self) {
        self.refresh_home();
        self.refresh_timers();
        self.refresh_chat();
        self.refresh_settings();
        self.refresh_ringing();
        let l = self.locale.borrow();
        let wifi = std::fs::read_to_string("/sys/class/net/wlan0/operstate")
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        if self.opts.demo.is_none() {
            let ha = self
                .opts
                .ha_host
                .as_deref()
                .map_or(String::new(), |h| l.text("setup_ha").replace("{host}", h));
            let wifi = match (wifi, self.wifi_name.borrow().as_deref()) {
                (true, Some(name)) => l.text("wifi_named").replace("{ssid}", name),
                (true, None) => l.text("wifi_on").to_string(),
                (false, _) => l.text("wifi_off").to_string(),
            };
            self.screen.set_setup(&wifi, &ha);
        }
    }

    /// Timers without the one waiting for its undo chip.
    pub(super) fn visible_timers(&self) -> Vec<TimerView> {
        let d = self.desk.borrow();
        d.timers
            .iter()
            .filter(|t| !matches!(&d.undo, Some(Undo::Timer(id)) if *id == t.id))
            .cloned()
            .collect()
    }

    pub(super) fn refresh_home(&self) {
        if self.opts.demo.as_ref().is_some_and(|d| d.cards) {
            return;
        }
        let l = self.locale.borrow();
        let w = |k: &str| l.text(k).to_string();
        let timers = self.visible_timers();
        let d = self.desk.borrow();
        let offline =
            self.view.get() == Phase::Offline && self.motion.borrow().loading_until.is_none();
        let of = |i: usize, n: usize| {
            w("of")
                .replace("{i}", &i.to_string())
                .replace("{n}", &n.to_string())
        };
        let more = |n: usize| w("more_timers").replace("{n}", &n.to_string());
        let cw = CardWords {
            of: &of,
            more_timers: &more,
            paused: l.text("paused"),
        };
        let reminders: Vec<(String, String)> = d
            .reminders
            .iter()
            .map(|(_, t, x)| (t.clone(), x.clone()))
            .collect();
        let now = self.now() as i64; // the demo clock in screenshots
        let ha_cards = d.ha_cards.views(l.text("ha_card_title"));
        let alarm = crate::alarms::Alarms::from_list(d.alarms.clone())
            .next_within(crate::alarms::Now::at(now), 24 * 60)
            .map(|(a, minutes)| {
                let at = now + minutes as i64 * 60;
                let when = if local_hm(at).1 == local_hm(now).1 {
                    w("when_today").replace("{t}", &a.time())
                } else {
                    w("when_tomorrow").replace("{t}", &a.time())
                };
                // "Una volta" says nothing on a card: only repeating alarms show their days.
                let days = if a.days == 0 {
                    String::new()
                } else {
                    crate::alarms::days_text(a.days, &l.days, |k| l.text(k).to_string())
                };
                (w("next_alarm").replace("{when}", &when), days)
            });
        // The setup in Home Assistant needs the user (found by the check by itself): "Complete"
        // when an AI appeared since, otherwise something to fix. Not while offline.
        let setup = {
            let p = self.ha_page.borrow();
            (p.attention && self.ha_linked.get() && !offline).then(|| {
                let complete = p.rows.iter().any(|r| r.key == "ha_agent_missing");
                let k = if complete {
                    "setup_card_complete"
                } else {
                    "setup_card_fix"
                };
                let name = helpers::DEVICE_NAME;
                (
                    word(&l, &format!("{k}_title"), name),
                    word(&l, &format!("{k}_text"), name),
                )
            })
        };
        // The way back to a mirrored screen, while the user is elsewhere.
        let mirror = d
            .mirror
            .as_ref()
            .filter(|_| self.screen.get_page() != crate::ui::mirror::PAGE)
            .map(|i| crate::ui::mirror::card(l.text("mirror"), l.text("mirror_back"), i));
        let youtube = self.screen.get_youtube_receiver_active().then(|| {
            let name = self.screen.youtube_card_detail();
            (
                "YouTube on TV".to_string(),
                if name.is_empty() {
                    l.text("mirror_back").to_string()
                } else {
                    format!("{name} · {}", l.text("mirror_back"))
                },
            )
        });
        let ready = d.setup_ready.then(|| (w("ready_title"), w("ready_text")));
        // A house command that went through, after its pop-up: the first card.
        let done = {
            let h = self.house.borrow();
            h.done.as_ref().filter(|_| !h.popup()).map(|c| {
                let (line, _, _) = c.texts(l.text("house_and_more"), l.text("house_others"));
                let (name, state) = house::split_line(&line);
                (name.to_string(), state.to_string(), c.undo)
            })
        };
        let music = if self.opts.quack_managed_character && self.screen.get_music_active() {
            d.mirror.is_none().then(|| {
                let title = self.screen.get_music_title();
                let artist = self.screen.get_music_artist();
                let source = self.screen.get_music_source();
                let detail = if artist.is_empty() {
                    source
                } else if source.is_empty() {
                    artist
                } else {
                    format!("{artist} · {source}")
                };
                (title, detail, !self.screen.get_music_paused())
            })
        } else {
            // The sound of a mirrored screen is not music: no card for it.
            d.music.as_ref().filter(|_| d.mirror.is_none()).map(|m| {
                (
                    m.title.clone(),
                    if m.artist.is_empty() {
                        m.source.clone()
                    } else {
                        format!("{} · {}", m.artist, m.source)
                    },
                    !d.music_paused,
                )
            })
        };
        let alive = Alive {
            done,
            status: offline.then(|| (w("offline_title"), w("offline_text"))),
            setup,
            ready,
            mirror,
            youtube,
            alarm,
            upcoming: None,
            shopping: None,
            messages: &reminders,
            ha: &ha_cards,
            timers: &timers,
            music,
        };
        let picked = cards::pick_n(&alive, &cw, self.max_cards());
        *self.card_kinds.borrow_mut() = picked.iter().map(|c| c.kind).collect();
        self.screen.set_cards(&picked);
    }

    pub(super) fn refresh_ringing(&self) {
        let d = self.desk.borrow();
        let l = self.locale.borrow();
        let (name, kind) = d
            .ringing
            .first()
            .cloned()
            .unwrap_or_else(|| ("Timer".into(), "timer".into()));
        let since = d.ringing_since.map_or(0, |t| t.elapsed().as_secs());
        let since = l
            .text("ready_since")
            .replace("{t}", &format!("{}:{:02}", since / 60, since % 60));
        self.screen.set_ringing(&name, &since, kind == "alarm");
    }

    pub(super) fn refresh_timers(&self) {
        let l = self.locale.borrow();
        let timers = self.visible_timers();
        let rows: Vec<TimerLineView> = timers
            .iter()
            .map(|t| TimerLineView {
                id: t.id.clone(),
                name: t.name.clone(),
                detail: if t.paused {
                    l.text("paused").to_string()
                } else {
                    l.text("ends_at")
                        .replace("{t}", &local_hm(t.due_unix as i64).0)
                },
                left: t.left.clone(),
                remaining: t.fraction,
                paused: t.paused,
            })
            .collect();
        self.screen.set_timer_rows(&rows);
        let d = self.desk.borrow();
        let alarms: Vec<AlarmLineView> = d
            .alarms
            .iter()
            .filter(|a| !matches!(d.undo, Some(Undo::Alarm(id)) if id == a.id))
            .map(|a| AlarmLineView {
                id: a.id,
                time: a.time(),
                days: crate::alarms::days_text(a.days, &l.days, |k| l.text(k).to_string()),
                on: a.on,
            })
            .collect();
        self.screen.set_alarm_rows(&alarms);
        let undo = match &d.undo {
            Some(Undo::Timer(_)) => l.text("timer_cancelled"),
            Some(Undo::Alarm(_)) => l.text("alarm_deleted"),
            None => "",
        };
        self.screen.set_undo(undo);
    }

    pub(super) fn refresh_chat(&self) {
        let l = self.locale.borrow();
        let today = local_hm(self.now() as i64).1;
        let lines = self.history.borrow().grouped_rows(|t| {
            let (hm, day) = local_hm(t);
            match today - day {
                0 => format!("{} · {hm}", l.text("today")),
                1 => format!("{} · {hm}", l.text("yesterday")),
                _ => {
                    // SAFETY: localtime_r only writes into the struct we pass.
                    let tm = unsafe {
                        let mut tm: libc::tm = std::mem::zeroed();
                        let tt = t as libc::time_t;
                        libc::localtime_r(&tt, &mut tm);
                        tm
                    };
                    format!(
                        "{} {} · {hm}",
                        tm.tm_mday,
                        l.months[tm.tm_mon.clamp(0, 11) as usize]
                    )
                }
            }
        });
        self.screen.set_chat(&lines);
    }

    pub(super) fn refresh_settings(&self) {
        let l = self.locale.borrow();
        let (on, start, end) = self.desk.borrow().night;
        let ha = if !self.ha_linked.get() {
            l.text("ha_not_linked")
        } else if self.view.get() == Phase::Offline {
            l.text("ha_not_answering")
        } else {
            l.text("ha_connected")
        };
        let screen = if on {
            l.text("night_on")
                .replace("{from}", &format!("{start:02}"))
                .replace("{to}", &format!("{end:02}"))
        } else {
            l.text("night_off").to_string()
        };
        let ha = if self.ha_page.borrow().attention && self.ha_linked.get() {
            l.text("ha_attention")
        } else {
            ha
        };
        self.screen.set_settings_values(&SettingsView {
            brains: BRAIN.into(),
            ha_status: ha.into(),
            version: format!("quack {}", env!("CARGO_PKG_VERSION")),
            screen_status: screen,
            save_chat: self.history.borrow().keeps(),
            night_on: on,
            night_start: start,
            night_end: end,
        });
    }

    /// "Spegni lo schermo": the backlight off until a touch, a key or the wake word (the
    /// panel stays on: only the backlight goes, as Vol+ and Vol− together do). Over Home
    /// Assistant's view the view closes first.
    #[cfg(test)]
    pub(super) fn screen_off(&self) {
        self.screen_off_by("voice");
    }

    pub(super) fn screen_off_by(&self, by: &str) {
        if self.opts.demo.is_some() || self.video_keeps_awake() {
            return;
        }
        if crate::ui::webview::visible() {
            crate::ui::webview::request_home();
        }
        self.screen.set_control_open(false);
        log::info!(event = "screen_sleep", by; "screen: off (asked by {by})");
        self.motion.borrow_mut().awake.sleep(Instant::now());
        self.step();
    }

    /// Put the screen to soft sleep from auto-presence sensing (`backlight 0` without suspend).
    pub fn screen_off_presence(&self, reason: &str) {
        self.screen_off_by(reason);
    }

    /// Wake the screen from auto-presence sensing (honoring Sleep focus dim caps).
    pub fn wake_presence(&self) {
        self.wake(WakeSource::Presence);
    }

    /// True while a timer or alarm is actively ringing on screen.
    pub fn is_ringing(&self) -> bool {
        self.view.get() == Phase::Ringing || !self.desk.borrow().ringing.is_empty()
    }

    /// True while the backlight is at 0 / asleep.
    pub fn is_screen_off(&self) -> bool {
        crate::ui::backlight::screen_off() || self.motion.borrow().awake.is_asleep()
    }

    /// Snooze or stop an active ringing timer/alarm.
    pub fn snooze_or_stop_ringing(&self) {
        if !self.desk.borrow().ringing.is_empty() {
            let _ = self.core.send(CoreEvent::Ui(UiEvent::Snooze));
        } else {
            let _ = self.core.send(CoreEvent::Ui(UiEvent::Stop));
        }
    }

    /// Do not disturb on until `until` (unix s) or off.
    pub(super) fn set_dnd(&self, until: Option<u64>) {
        let mut d = self.dnd.get();
        d.set(until);
        self.dnd.set(d);
        log::info!(event = "dnd", on = until.is_some(); "do not disturb {}", if until.is_some() { "on" } else { "off" });
        self.render_dnd();
    }

    /// The line over the clock, the tile, the backlight's ceiling.
    pub(super) fn render_dnd(&self) {
        let line = match self.dnd_until_hm() {
            Some(hm) => {
                let l = self.locale.borrow();
                format!(
                    "{} · {}",
                    l.text("dnd"),
                    l.text("cc_until").replace("{t}", &hm)
                )
            }
            None => String::new(),
        };
        self.screen.set_dnd(self.dnd_on(), &line);
        self.refresh_control();
        self.step();
    }

    /// Until when do not disturb lasts ("07:00"), None when off.
    pub(super) fn dnd_until_hm(&self) -> Option<String> {
        let d = self.dnd.get();
        if !d.active(now_unix() as u64) {
            return None;
        }
        d.until().map(|u| local_hm(u as i64).0)
    }

    /// The control center's tile: on until the morning (the night's end hour), or off. Through
    /// the core, as the reflex: it answers with UiCommand::DoNotDisturb.
    pub(super) fn toggle_dnd(&self) {
        let until = if self.dnd_on() {
            None
        } else {
            let now = now_unix() as i64;
            let end = self.desk.borrow().night.2;
            Some(house::next_hour(now, local_offset(now), end) as u64)
        };
        self.send(UiEvent::DoNotDisturb(until));
    }

    /// A timer cancelled or an alarm deleted by touch: hidden at once, really gone after
    /// [`UNDO`] unless "Annulla" is pressed.
    pub(super) fn remove_later(&self, what: Undo) {
        self.commit_undo();
        self.desk.borrow_mut().undo = Some(what);
        self.refresh_home();
        self.refresh_timers();
        let ui = self.this.borrow().clone();
        self.undo_timer.start(TimerMode::SingleShot, UNDO, move || {
            if let Some(ui) = ui.upgrade() {
                ui.commit_undo();
            }
        });
    }

    pub(super) fn commit_undo(&self) {
        let Some(what) = self.desk.borrow_mut().undo.take() else {
            return;
        };
        match what {
            Undo::Timer(id) => self.send(UiEvent::TimerCancel(id)),
            Undo::Alarm(id) => self.send(UiEvent::AlarmDelete(id)),
        }
        self.screen.set_undo("");
    }
}
