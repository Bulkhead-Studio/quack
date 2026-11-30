// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Home Assistant setup page, hub event handling, reminders, and house overlay actions.

use super::*;

impl<S: Screen> Ui<S> {
    // ---- Settings → Home Assistant ----------------------------------------------------------

    pub fn set_ha_setup(&self, s: crate::ha::setup::Setup) {
        *self.ha_setup.borrow_mut() = Some(s);
        self.refresh_settings();
    }

    pub(super) fn ha_configured(&self) -> bool {
        self.opts.state_dir.as_ref().is_some_and(|d| {
            crate::ha::setup::State::load(&d.join(crate::ha::setup::STATE_FILE)).configured
        })
    }

    /// A run of the setup thread; `asked` = by the user ("Set up", "Check and repair", "Repair").
    pub(super) fn ha_send(&self, cmd: crate::ha::setup::SetupCmd, asked: bool) {
        // One run at a time: taps while one runs are ignored (the button is off too).
        if asked && self.ha_page.borrow().busy {
            return;
        }
        if let Some(s) = self.ha_setup.borrow().as_ref() {
            if asked {
                // Busy at once, before the thread says so: a second tap finds it busy.
                self.ha_page.borrow_mut().busy = true;
                let mut p = self.ha_page.borrow_mut();
                p.asked = true;
                p.done = false;
                p.status.clear();
            }
            let _ = s.tx.send(cmd);
        }
        self.render_ha();
    }

    pub(super) fn render_ha(&self) {
        use crate::ha::setup::Level;
        let l = self.locale.borrow();
        let name = &self.character.name;
        let p = self.ha_page.borrow();
        let lines = p.rows
            .iter()
            .filter(|r| r.id != "link" || r.level != Level::Ok)
            .map(|r| crate::ui::HaLine {
                id: r.id.clone(),
                label: word(&l, &format!("ha_row_{}", r.id), name),
                detail: r.detail(|k| word(&l, k, name)),
                level: match r.level {
                    Level::Ok => 0,
                    Level::Warn => 1,
                    Level::Bad => 2,
                    Level::Skipped => 3,
                    Level::Unknown => 4,
                },
                repair: r.repair,
            })
            .collect();
        // The line is only a failure now (the pop-up says what it is doing).
        let status = if p.busy {
            String::new()
        } else {
            p.status.clone()
        };
        self.screen.set_ha_page(&crate::ui::HaPageView {
            rows: lines,
            status,
            busy: p.busy,
            configured: p.demo_configured || self.ha_configured(),
            done: p.done && !p.busy,
            step: p.step.clone(),
            // The pop-up only for what the user asked (a check when the page opens is silent).
            popup: p.busy && p.asked,
        });
    }

    pub(super) fn poll_ha(&self) {
        use crate::ha::setup::{Level, SetupEvent};
        let mut got = Vec::new();
        if let Some(s) = self.ha_setup.borrow().as_ref() {
            got.extend(s.rx.try_iter());
        }
        if got.is_empty() {
            return;
        }
        // A step of the setup moved the page on: bright again.
        self.wake(WakeSource::Setup);
        let mut settings = false;
        for ev in got {
            let mut p = self.ha_page.borrow_mut();
            match ev {
                SetupEvent::Busy(b) => {
                    let was = p.busy;
                    p.busy = b;
                    if !b {
                        p.step.clear();
                    }
                    if was && !b && p.asked {
                        p.asked = false;
                        let fine = !p.rows.iter().any(|r| r.level == Level::Bad);
                        if p.status.is_empty() && fine {
                            // No line over the rows (it moved them): the character bows and
                            // says it.
                            p.done = true;
                            drop(p);
                            self.motion.borrow_mut().seq.done(Instant::now());
                            self.send(UiEvent::Success);
                        }
                    }
                }
                SetupEvent::Rows(rows) => {
                    // While it works: the row that just changed says what it did.
                    if p.busy {
                        if let Some(r) = rows.iter().find(|r| !p.rows.contains(r)) {
                            let l = self.locale.borrow();
                            let name = &self.character.name;
                            p.step = format!(
                                "{} · {}",
                                word(&l, &format!("ha_row_{}", r.id), name),
                                r.detail(|k| word(&l, k, name))
                            );
                        }
                    }
                    p.rows = rows;
                }
                SetupEvent::Failed(why) => {
                    let (key, err) = why.split_once('\u{1f}').unwrap_or((why.as_str(), ""));
                    p.status = word(&self.locale.borrow(), key, &self.character.name)
                        .replace("{error}", err);
                }
                SetupEvent::Attention(a) => {
                    p.attention = a;
                    settings = true;
                }
                SetupEvent::Unlinked => {
                    *p = HaPage::default();
                    drop(p);
                    log::info!(event = "ha_setup"; "unlinked: what the body made is removed, the link too");
                    self.ha_linked.set(false);
                    settings = true;
                    if self.screen.get_page() == "ha" {
                        self.screen.set_page("home");
                    }
                }
            }
        }
        self.render_ha();
        if settings {
            self.refresh_settings();
            // The home's "to fix" card follows the attention at once.
            self.refresh_home();
        }
    }

    // ---- Home Assistant hub -------------------------------------------------------------------

    /// Home Assistant's thread (cards, screen events): where events for Home Assistant's bus go.
    pub fn set_hub(&self, tx: Sender<HubCmd>) {
        *self.hub_tx.borrow_mut() = Some(tx);
    }

    /// What Home Assistant's thread says.
    pub fn apply_hub(&self, m: HubMsg) {
        match m {
            HubMsg::Card(ev) => {
                let show = matches!(ev, crate::ha::events::CardEvent::Show(_));
                let changed = self.desk.borrow_mut().ha_cards.apply(ev, Instant::now());
                if changed {
                    // Like a reminder: a soft wake and its sound, by day only.
                    if show && !self.desk.borrow().night_now {
                        self.wake(WakeSource::Conversation);
                        self.send(UiEvent::Reminder);
                    }
                    self.refresh_home();
                }
            }
            HubMsg::Link { up, last_seen } => crate::ui::webview::set_ha_link(up, last_seen),
            HubMsg::Screen(true) => self.wake(WakeSource::HomeAssistant),
            HubMsg::Screen(false) => self.screen_off_by("Home Assistant"),
        }
    }

    /// The OK on card `i` of the home, when it is one of Home Assistant's.
    pub(super) fn ha_card_ok(&self, i: usize) -> bool {
        let nth = {
            let kinds = self.card_kinds.borrow();
            let Some(k) = kinds.get(i) else { return false };
            if !cards::HA_KINDS.contains(k) {
                return false;
            }
            kinds[..i]
                .iter()
                .filter(|k| cards::HA_KINDS.contains(k))
                .count()
        };
        let taken = self.desk.borrow_mut().ha_cards.take_nth(nth);
        let gone = taken.is_some();
        if gone {
            self.refresh_home();
        }
        // Told to Home Assistant (an automation may tick a task off, say): only a real OK, and
        // only for a card that has an id; a channel send, nothing waits for it.
        if let Some(id) = taken.and_then(|card| card.id)
            && let Some(tx) = self.hub_tx.borrow().as_ref()
        {
            let _ = tx.send(HubCmd::Fire {
                event_type: crate::ha::events::CARD_OK_EVENT.into(),
                data: crate::ha::events::card_ok_data(&id),
            });
        }
        gone
    }

    /// The OK on the first reminder card: acknowledged (no voice after it). False: no reminder.
    pub(super) fn ack_reminder(&self) -> bool {
        let first = self.desk.borrow_mut().reminders.first().cloned();
        let Some((id, _, _)) = first else {
            return false;
        };
        {
            let mut d = self.desk.borrow_mut();
            d.reminders.remove(0);
            if d.notice.as_ref().is_some_and(|n| n.id == id) {
                d.notice = None;
            }
        }
        self.refresh_notice();
        self.refresh_home();
        true
    }

    /// The full-screen reminder answered: OK (done) or "in 10 min" (the brain brings it back).
    pub(super) fn notice_done(&self, snooze: bool) {
        let Some(n) = self.desk.borrow_mut().notice.take() else {
            return;
        };
        self.desk.borrow_mut().reminders.retain(|r| r.0 != n.id);
        log::info!(event = "reminder_notice", id = n.id, snooze = snooze, shown_s = n.since.elapsed().as_secs(); "reminder: {}", if snooze { "again in 10 minutes" } else { "OK" });
        self.wake(WakeSource::Touch);
        self.refresh_notice();
        self.refresh_home();
    }

    /// A reminder full screen now (Home Assistant's view gives way to it, webview/mod.rs).
    pub fn noticing(&self) -> bool {
        self.desk.borrow().notice.is_some()
    }

    pub(super) fn refresh_notice(&self) {
        let d = self.desk.borrow();
        let l = self.locale.borrow();
        let shown = d
            .notice
            .as_ref()
            .and_then(|n| d.reminders.iter().find(|r| r.0 == n.id).map(|r| (n, r)));
        let on = shown.is_some();
        if self.notice_told.replace(on) != on {
            self.send(UiEvent::Notice(on));
        }
        match shown {
            Some((n, (_, title, text))) => {
                let when = if n.when.is_empty() {
                    String::new()
                } else {
                    l.text("notice_when").replace("{t}", &n.when)
                };
                self.screen
                    .set_notice(true, title, text, &when, l.text("notice_later"));
            }
            None => self
                .screen
                .set_notice(false, "", "", "", l.text("notice_later")),
        }
    }

    /// The cards' time (every poll): the done card goes, the question expires, the countdown
    /// moves; do not disturb ends at its time.
    pub(super) fn poll_house(&self) {
        if self.opts.demo.is_some() {
            return;
        }
        let now_unix = now_unix();
        if self.house.borrow_mut().tick(Instant::now(), now_unix) {
            self.render_house();
        }
        if self.house.borrow().popup() {
            let left = self.house.borrow().popup_left(Instant::now());
            self.screen.set_done_popup(true, left);
        }
        let left = self.house.borrow().ask_left(now_unix);
        if (left - self.ask_left.get()).abs() >= 0.004 {
            self.ask_left.set(left);
            self.screen.set_ask_left(left);
        }
        let mut dnd = self.dnd.get();
        if dnd.expire(now_unix as u64) {
            self.dnd.set(dnd);
            log::info!(event = "dnd", on = false, by = "time"; "do not disturb: over");
            self.render_dnd();
        }
    }

    /// Both cards as they are now.
    pub(super) fn render_house(&self) {
        let mut house = self.house.borrow_mut();
        house.take_closed();
        let h = house.clone();
        drop(house);
        match &h.done {
            Some(d) => {
                let (line, name, state) = {
                    let l = self.locale.borrow();
                    d.texts(l.text("house_and_more"), l.text("house_others"))
                };
                self.screen.set_done(true, &line, d.undo);
                self.screen.set_done_parts(&name, &state);
            }
            None => self.screen.set_done(false, "", false),
        }
        self.screen
            .set_done_popup(h.popup(), h.popup_left(Instant::now()));
        // On the home the card is one of the context band's (cards.rs).
        self.refresh_home();
        let left = h.ask_left(self.now());
        self.ask_left.set(left);
        match &h.ask {
            Some(a) => {
                self.screen.set_ask(true, &a.text, &a.names_line(), left);
                let title = a.working_title(self.locale.borrow().text("house_others"));
                self.screen
                    .set_ask_working(a.working(), &title, a.undo_wanted());
            }
            None => {
                self.screen.set_ask(false, "", "", 0.0);
                self.screen.set_ask_working(false, "", false);
            }
        }
        self.screen.set_done_from_ask(h.popup_from_ask());
    }

    /// The done card's Undo (or Cancel in the question's window once it is done): newest first,
    /// as an undo goes: a later snapshot (a group's, taken after its lights went off) must not
    /// be put back over the earlier ones.
    pub(super) fn undo_done(&self) {
        let ids = self.house.borrow_mut().undo();
        for id in ids.unwrap_or_default().into_iter().rev() {
            log::info!(event = "house_undo", id = id; "house: undo {id}");
        }
        self.render_house();
    }

    /// A touch at (x, y) is for a card of the house over Home Assistant's view (the Yes/No
    /// question takes every touch; the done strip its own).
    pub fn house_overlay(&self, x: f32, y: f32) -> bool {
        let h = self.house.borrow();
        if h.ask.is_some() {
            return true;
        }
        // The card: 672 x 88 centred at the top, at the bottom during a conversation (its bar
        // is at the top): companion.slint, DoneCard over a full view.
        let y0 = if self.view.get().in_conversation() {
            688.0
        } else {
            24.0
        };
        h.done.is_some() && (304.0..976.0).contains(&x) && (y0..y0 + 88.0).contains(&y)
    }
}
