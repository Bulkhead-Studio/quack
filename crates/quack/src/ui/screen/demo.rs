// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deterministic `--state` demo fixtures and preview rendering (`Ui::show_demo`).

use super::*;

/// Fixed data for `--state` (golden screenshots and docs): nothing from the core is shown.
#[derive(Debug, Clone, Default)]
pub struct Demo {
    pub phase: Phase,
    /// The volume HUD shown at this percentage (`--state volume`).
    pub volume: Option<u8>,
    /// A desk page ("chat", "timers", "settings", "music", "setup", "screen", "ha").
    pub page: &'static str,
    /// A dialog over it ("new-timer", "new-alarm").
    pub dialog: &'static str,
    pub cards: bool,
    /// `--state cards-N`: the home with exactly N cards (message, timer, alarm, music).
    pub cards_n: Option<usize>,
    /// The compact home (Settings → Screen).
    pub compact: bool,
    /// `--state music-video`: the music page with a 16:9 picture (a video's thumbnail).
    pub music_wide: bool,
    /// `--state music-big|music-ambient|music-inbar`: a layout of the music page to try.
    pub music_layout: i32,
    pub night: bool,
    pub starting: bool,
    /// The Home Assistant page: 1 = a run in progress, 2 = "All set".
    pub ha: u8,
    /// `--state cards-setup`: the "Complete" card of the setup in Home Assistant on top.
    pub setup_card: bool,
    /// `--state reminder-due`: a reminder due now, full screen.
    pub notice: bool,
    /// `--state control` / `control-music`: the control center pulled down.
    pub control: bool,
    /// `--state mirror-*` / `home-mirroring`: a screen mirrored, its frame's size.
    pub mirror: Option<(u32, u32)>,
    /// `--state mirror-opening-NN`: the page's opening frozen at NN % (animation frames).
    pub mirror_at: Option<f32>,
    pub mirror_hls: bool,
    /// `--state ha-home`: v0.2's Home Assistant card on sample data.
    pub v02: &'static str,
    /// v0.2 `--state house-done*` / `house-ask*`: the brain's "done" card (1) or question (2).
    pub house: u8,
    /// `--state dnd`: do not disturb on.
    pub dnd: bool,
    /// `--state house-done-card`: the small "done" card, after the Undo pop-up.
    pub house_card_only: bool,
    /// `--state house-done-group*`: four lights off by one sentence, one card.
    pub house_group: bool,
    /// The question's window after a spoken yes: "Doing it…", Cancel only.
    pub house_pending: bool,
    /// `--state house-done-asked`: the done going on in the question's window.
    pub house_from_ask: bool,
    /// `--state mic-*`: the microphone off by the switch (line and tile); `mic_hud` = the
    /// switch's card, Some(on).
    pub mic_switch_off: bool,
    pub mic_hud: Option<bool>,
    /// `--state thinking-answer`: Home Assistant's written answer is in, its voice not yet.
    pub answer_early: bool,
}

/// The screens `--state` knows, for the golden screenshots (tools/shoot-golden.sh).
pub const DEMO_STATES: [&str; 60] = [
    "home",
    "cards",
    "cards-setup",
    "listening",
    "thinking",
    "thinking-answer",
    "speaking",
    "error",
    "offline",
    "ringing",
    "reminder-due",
    "volume",
    "chat",
    "timers",
    "settings",
    "screen",
    "music",
    "setup",
    "ha",
    "ha-working",
    "ha-done",
    "night",
    "starting",
    "new-timer",
    "new-alarm",
    "control",
    "control-music",
    "mirror-portrait",
    "mirror-landscape",
    "mirror-hls-landscape",
    "mirror-hls-portrait",
    "mirror-ipad",
    "mirror-listening",
    "home-mirroring",
    "house-done",
    "house-done-card",
    "house-done-group",
    "house-done-group-card",
    "house-done-speaking",
    "house-ask",
    "house-ask-pending",
    "house-done-asked",
    "dnd",
    "control-dnd",
    "mic-switch-off",
    "mic-switch-on",
    "mic-off",
    "control-mic-switch",
    "mic-off-dnd",
    "cards-quiet",
    "music-video",
    "music-big",
    "music-ambient",
    "music-inbar",
    "music-inbar-video",
    "cards-0",
    "cards-1",
    "cards-2",
    "cards-3",
    "cards-4",
];

impl Demo {
    /// `--state S`: a phase, a page, a dialog or a system state on fixed sample data.
    pub fn parse(s: &str) -> Option<Demo> {
        let home = Demo {
            phase: Phase::Home,
            page: "home",
            ..Default::default()
        };
        let page = |page: &'static str| Demo {
            page,
            ..home.clone()
        };
        let d = match s {
            "volume" => Demo {
                volume: Some(40),
                ..home.clone()
            },
            "cards" => Demo {
                cards: true,
                ..home.clone()
            },
            "reminder-due" => Demo {
                notice: true,
                ..home.clone()
            },
            "control" => Demo {
                control: true,
                ..home.clone()
            },
            "control-music" => Demo {
                control: true,
                cards: true,
                ..home.clone()
            },
            "mirror-portrait" | "mirror-hls-portrait" => Demo {
                mirror: Some((368, 800)),
                mirror_hls: s == "mirror-hls-portrait",
                ..page("mirror")
            },
            "mirror-landscape" | "mirror-hls-landscape" => Demo {
                mirror: Some((1280, 592)),
                mirror_hls: s == "mirror-hls-landscape",
                ..page("mirror")
            },
            "mirror-ipad" => Demo {
                mirror: Some((1066, 800)),
                ..page("mirror")
            },
            "mirror-listening" => Demo {
                phase: Phase::Listening,
                mirror: Some((368, 800)),
                ..page("mirror")
            },
            // Not a golden one: the conversation bar over a landscape sender.
            "mirror-landscape-speaking" => Demo {
                phase: Phase::Speaking,
                mirror: Some((1280, 592)),
                ..page("mirror")
            },
            "home-mirroring" => Demo {
                mirror: Some((368, 800)),
                ..home.clone()
            },
            // Frames of the opening (not golden screenshots): mirror-opening-40 = 40 %, a
            // portrait phone; mirror-opening-landscape-40 the same with a landscape one.
            s if s.starts_with("mirror-opening-") => {
                let rest = &s["mirror-opening-".len()..];
                let (size, pct) = match rest.strip_prefix("landscape-") {
                    Some(p) => ((1280, 592), p),
                    None => ((368, 800), rest),
                };
                let pct: f32 = pct.parse().ok()?;
                Demo {
                    mirror: Some(size),
                    mirror_at: Some((pct / 100.0).clamp(0.0, 1.0)),
                    ..page("mirror")
                }
            }
            "ha-home" => Demo {
                v02: "home",
                ..home.clone()
            },
            "house-done" => Demo {
                house: 1,
                cards: true,
                ..home.clone()
            },
            "house-done-card" => Demo {
                house: 1,
                cards: true,
                house_card_only: true,
                ..home.clone()
            },
            "house-done-group" => Demo {
                house: 1,
                cards: true,
                house_group: true,
                ..home.clone()
            },
            "house-done-group-card" => Demo {
                house: 1,
                cards: true,
                house_group: true,
                house_card_only: true,
                ..home.clone()
            },
            "house-done-speaking" => Demo {
                house: 1,
                phase: Phase::Speaking,
                ..home.clone()
            },
            "house-ask-pending" => Demo {
                house: 2,
                house_pending: true,
                ..home.clone()
            },
            "house-ask" => Demo {
                house: 2,
                ..home.clone()
            },
            "house-done-asked" => Demo {
                house: 1,
                house_from_ask: true,
                ..home.clone()
            },
            "house-ask-mirror" => Demo {
                house: 2,
                mirror: Some((1280, 592)),
                ..page("mirror")
            },
            "house-done-mirror" => Demo {
                house: 1,
                mirror: Some((1280, 592)),
                ..page("mirror")
            },
            "dnd" => Demo {
                dnd: true,
                ..home.clone()
            },
            "mic-switch-off" => Demo {
                mic_switch_off: true,
                mic_hud: Some(false),
                ..home.clone()
            },
            "mic-switch-on" => Demo {
                mic_hud: Some(true),
                ..home.clone()
            },
            "mic-off" => Demo {
                mic_switch_off: true,
                ..home.clone()
            },
            "mic-off-dnd" => Demo {
                mic_switch_off: true,
                dnd: true,
                ..home.clone()
            },
            "cards-0" | "cards-1" | "cards-2" | "cards-3" | "cards-4" => Demo {
                cards: true,
                compact: true,
                cards_n: s[6..].parse().ok(),
                ..home.clone()
            },
            "music-video" => Demo {
                music_wide: true,
                ..page("music")
            },
            "music-big" | "music-ambient" | "music-inbar" | "music-inbar-video" => Demo {
                music_layout: match s {
                    "music-big" => 1,
                    "music-ambient" => 2,
                    _ => 3,
                },
                music_wide: s.ends_with("-video"),
                ..page("music")
            },
            "cards-quiet" => Demo {
                cards: true,
                compact: true,
                mic_switch_off: true,
                dnd: true,
                ..home.clone()
            },
            "control-mic-switch" => Demo {
                control: true,
                mic_switch_off: true,
                ..home.clone()
            },
            "thinking-answer" => Demo {
                phase: Phase::Thinking,
                answer_early: true,
                ..home.clone()
            },
            "dnd-night" => Demo {
                dnd: true,
                night: true,
                ..home.clone()
            },
            "control-dnd" => Demo {
                control: true,
                dnd: true,
                ..home.clone()
            },
            "cards-setup" => Demo {
                cards: true,
                setup_card: true,
                ..home.clone()
            },
            "night" => Demo {
                night: true,
                ..home.clone()
            },
            "starting" => Demo {
                starting: true,
                phase: Phase::Offline,
                ..home.clone()
            },
            "chat" | "timers" | "settings" | "screen" | "music" | "setup" | "ha" => {
                page(DEMO_STATES.into_iter().find(|x| *x == s)?)
            }
            "ha-working" => Demo {
                ha: 1,
                ..page("ha")
            },
            "ha-done" => Demo {
                ha: 2,
                ..page("ha")
            },
            "new-timer" => Demo {
                dialog: "new-timer",
                ..page("timers")
            },
            "new-alarm" => Demo {
                dialog: "new-alarm",
                ..page("timers")
            },
            _ => Demo {
                phase: Phase::parse(s)?,
                ..home
            },
        };
        Some(d)
    }
}

impl<S: Screen> Ui<S> {
    /// v0.2's Home Assistant screen on sample data (`Demo::v02`): the home with a card from
    /// Home Assistant.
    pub(super) fn show_demo_v02(&self, d: &Demo, l: &Locale) {
        if d.v02 == "home" {
            self.desk.borrow_mut().ha_cards.apply(
                crate::ha::events::CardEvent::Show(crate::ha::events::HaCard {
                    id: Some("washing".into()),
                    title: Some(l.sample("ha_card_title_sample").into()),
                    text: l.sample("ha_card_text").into(),
                    icon: Some("mdi:washing-machine".into()),
                    seconds: None,
                }),
                Instant::now(),
            );
        }
    }

    pub(super) fn show_demo(&self, d: Demo) {
        let l = self.locale.borrow().clone();
        let w = |k: &str| l.text(k).to_string();
        self.screen
            .set_clock(if d.night { "23:48" } else { "14:25" });
        self.screen.set_date(&l.date(2, 3, 10));
        // Home Assistant unreachable: no weather either.
        self.screen.set_weather(
            (d.phase != Phase::Offline)
                .then(|| ("partlycloudy", l.text("weather_partlycloudy"), "14°")),
        );
        self.screen.set_heard(l.sample("heard"));
        // While thinking the answer is not in yet, unless the demo is about the written answer
        // coming before its voice.
        if d.phase != Phase::Thinking || d.answer_early {
            self.screen.set_answer(l.sample("answer"));
        } else {
            self.screen.set_answer("");
        }
        let demo_wave: Vec<f32> = (0..72)
            .map(|i| {
                let k = (i as f32 - 35.5).abs() / 36.0;
                let a = match d.phase {
                    Phase::Listening => 0.55,
                    Phase::Speaking => 0.8,
                    Phase::Thinking => 0.15,
                    _ => 0.0,
                };
                a * (1.0 - k).powf(1.5) * (0.6 + 0.4 * ((i as f32) * 0.9).sin().abs())
            })
            .collect();
        self.screen.set_wave(&demo_wave);
        let timer = |id: &str, name: &str, left: &str, fraction: f32, paused: bool| TimerView {
            id: id.into(),
            name: name.into(),
            left: left.into(),
            fraction,
            paused,
            due_unix: DEMO_NOW + 462.0,
        };
        let eggs = l.sample("timer_name").to_string();
        {
            let mut desk = self.desk.borrow_mut();
            desk.timers = vec![timer("a", &eggs, "07:42", 0.77, false)];
            if d.page == "timers" {
                desk.timers.push(timer("b", "Pasta", "11:05", 0.55, true));
            }
            desk.alarms = vec![
                Alarm {
                    id: 1,
                    hour: 7,
                    minute: 0,
                    days: crate::alarms::WEEKDAYS,
                    on: true,
                    rung_minute: 0,
                    label: None,
                    sunrise_mins: 0,
                    tone: None,
                },
                Alarm {
                    id: 2,
                    hour: 9,
                    minute: 30,
                    days: crate::alarms::WEEKEND,
                    on: false,
                    rung_minute: 0,
                    label: None,
                    sunrise_mins: 0,
                    tone: None,
                },
            ];
            desk.ringing = vec![(eggs.clone(), "timer".into())];
            desk.ringing_since = Some(Instant::now() - Duration::from_secs(12));
            if d.cards {
                desk.music = Some(MusicView {
                    title: "Clair de lune".into(),
                    artist: "Claude Debussy".into(),
                    album: "Suite bergamasque".into(),
                    source: "AirPlay".into(),
                });
            }
            if d.page == "music" {
                // A still of the spectrum: a song's bass, a voice, the cymbals.
                const BANDS: [f32; 16] = [
                    0.62, 0.70, 0.86, 0.95, 0.74, 0.58, 0.66, 0.80, 0.52, 0.47, 0.55, 0.40, 0.33,
                    0.26, 0.20, 0.12,
                ];
                const PEAKS: [f32; 16] = [
                    0.72, 0.80, 0.93, 1.0, 0.84, 0.66, 0.74, 0.93, 0.60, 0.57, 0.62, 0.50, 0.40,
                    0.33, 0.27, 0.20,
                ];
                self.screen.set_music_spectrum(&BANDS, &PEAKS);
                let design =
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../spike-ui/ui/design");
                if d.music_wide {
                    self.screen
                        .set_music_cover(load_cover(&design.join("cover-sample-wide.png")), false);
                }
                let layout = if d.music_layout > 0 {
                    d.music_layout
                } else {
                    2
                };
                self.screen.set_music_layout(layout);
                desk.music = Some(MusicView {
                    title: "Clair de lune".into(),
                    artist: "Claude Debussy".into(),
                    album: "Suite bergamasque".into(),
                    source: "AirPlay · iPhone".into(),
                });
            }
        }
        {
            // Yesterday evening, then today.
            let t = DEMO_NOW as i64 - SESSION_DEMO;
            let mut h = self.history.borrow_mut();
            h.push(t, BRAIN, l.sample("chat_q1"), l.sample("chat_a1"));
            h.push(
                t + SESSION_DEMO - 600,
                BRAIN,
                l.sample("heard"),
                l.sample("answer"),
            );
            h.push(
                t + SESSION_DEMO - 540,
                BRAIN,
                l.sample("chat_q2"),
                l.sample("chat_a2"),
            );
        }
        self.screen.set_music(self.desk.borrow().music.as_ref());
        self.show_demo_v02(&d, &l);
        if let Some((w, h)) = d.mirror {
            let info = MirrorInfo {
                source: l.sample("mirror_source").to_string(),
                width: w,
                height: h,
            };
            self.screen.set_mirror(true, &info.source, w, h);
            self.screen.set_mirror_transport(d.mirror_hls.then_some(crate::airplay::VideoTransport {
                session: 42,
                position: 34.0,
                duration: 180.0,
                seekable: true,
                playing: true,
            }));
            self.screen
                .set_mirror_frame(crate::ui::mirror::placeholder(w, h));
            self.screen.set_mirror_freeze(d.mirror_at.unwrap_or(-1.0));
            // The bar over a landscape sender as it is in its first seconds; the tablet clean.
            self.screen.set_mirror_chrome(w == 1280);
            self.desk.borrow_mut().mirror = Some(info);
        }
        if d.control {
            let st = crate::ui::control::ControlState {
                wifi: Some("Home".into()),
                bluetooth: None,
                airplay: Some(if d.cards {
                    "iPhone".into()
                } else {
                    String::new()
                }),
                mic_on: !d.mic_switch_off,
                mic_switch_off: d.mic_switch_off,
                night_now: false,
                focus: self.opts.quack_managed_character.then_some(Default::default()),
                night_from: "23:00".into(),
                dnd: d.dnd.then(|| "07:00".into()),
                ha: Some(true),
                camera: Some(crate::ui::control::Camera::Ready),
            };
            let tiles = crate::ui::control::tiles(&st, &w);
            self.screen
                .set_control(true, &tiles, 62, true, &w("cc_auto"));
        }
        self.screen.set_setup(
            &w("wifi_named").replace("{ssid}", "Home"),
            &w("setup_ha").replace("{host}", "ha.example.org"),
        );
        // A real code of the link, to a sample address (screenshots, docs).
        let sample = crate::ha::link::authorize_url(
            "http://ha.example.org:8123",
            "http://192.0.2.20:8124/",
            "0123456789abcdef0123456789abcdef",
        );
        self.screen.set_setup_link(qr_image(&sample), "", false);
        self.refresh_desk();
        if d.cards {
            let msgs = vec![(
                l.sample("message_title").to_string(),
                l.sample("message_text").to_string(),
            )];
            let timers = self.desk.borrow().timers.clone();
            let m = self.desk.borrow().music.clone().unwrap_or_default();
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
            let name = self.display_name();
            // house-done-card(s): the "done" card first in the band, after its pop-up.
            let done = (d.house == 1 && d.house_card_only).then(|| {
                let first = if d.house_group {
                    l.text("house_and_more")
                        .replace("{name}", "Studio sinistra")
                        .replace("{n}", "3")
                } else {
                    l.sample("house_light").to_string()
                };
                (first, l.text("house_state_off").to_string(), true)
            });
            let alive = Alive {
                done,
                setup: d.setup_card.then(|| {
                    (
                        word(&l, "setup_card_complete_title", name),
                        word(&l, "setup_card_complete_text", name),
                    )
                }),
                messages: &msgs,
                timers: &timers,
                music: Some((
                    m.title.clone(),
                    format!("{} · {}", m.artist, m.source),
                    true,
                )),
                // The band full (four cards): the next alarm too.
                alarm: ((d.dnd && d.mic_switch_off) || d.cards_n.is_some()).then(|| {
                    (
                        l.text("next_alarm").replace("{when}", "07:00"),
                        l.text("weekdays").to_string(),
                    )
                }),
                ..Default::default()
            };
            let mut shown = cards::pick_n(&alive, &cw, self.max_cards());
            if let Some(n) = d.cards_n {
                shown.truncate(n);
            }
            self.screen.set_cards(&shown);
        }
        if d.notice {
            {
                let mut desk = self.desk.borrow_mut();
                desk.reminders = vec![(
                    1,
                    l.text("reminder_title").to_string(),
                    l.sample("reminder_text").to_string(),
                )];
                desk.notice = Some(Notice {
                    id: 1,
                    since: Instant::now(),
                    when: "14:25".into(),
                    sounded: Instant::now(),
                });
            }
            self.refresh_notice();
        }
        if d.night {
            let mut desk = self.desk.borrow_mut();
            desk.night_now = true;
            desk.night_shown = true;
        }
        if d.night {
            self.screen.set_night(true, "07:00", true);
        }
        self.screen.set_still(true);
        if d.starting {
            // The start-up screen: as `show` draws it while the loading animation plays.
            self.motion.borrow_mut().loading_until =
                Some(Instant::now() + Duration::from_secs(3600));
        }
        self.show(d.phase);
        if d.night {
            self.screen.set_night(true, "07:00", true);
        }
        if d.page == "ha" && d.ha <= 2 {
            use crate::ha::setup::{Level, Row};
            let row = |id: &str, level, what: &str, args: &[(&str, &str)], repair| Row {
                id: id.into(),
                level,
                key: format!("ha_{id}_{what}"),
                args: args
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                repair,
            };
            let mut p = self.ha_page.borrow_mut();
            p.demo_configured = true;
            p.rows = vec![row("link", Level::Ok, "ok", &[], false)];
            if d.ha == 1 {
                p.busy = true;
                p.asked = true;
            }
            if d.ha == 2 {
                p.done = true;
                p.status = word(&l, "ha_ready", self.display_name());
            }
            drop(p);
            self.render_ha();
        }
        self.screen.set_page(d.page);
        if !d.dialog.is_empty() {
            self.screen.set_dialog(d.dialog);
        }
        if let Some(v) = d.volume {
            self.screen.set_volume_level(v);
            self.screen.set_volume_hud(v, false);
            self.screen.set_volume_shown(true);
        }
        if d.dnd {
            self.screen.set_dnd(
                true,
                &format!("{} · {}", w("dnd"), w("cc_until").replace("{t}", "07:00")),
            );
        }
        if d.mic_switch_off {
            self.screen.set_mic_off(true, &w("mic_off_line"));
        }
        if let Some(on) = d.mic_hud {
            self.screen
                .set_mic_hud(true, on, &w(if on { "mic_hud_on" } else { "mic_hud_off" }));
        }
        match d.house {
            1 => {
                let word = |k: &str| {
                    let x = l.text(k);
                    (x != k).then(|| x.to_string())
                };
                // One light, or (house-done-group) four switched off by one sentence.
                let names: Vec<String> = if d.house_from_ask {
                    vec![l.sample("house_blind").to_string()]
                } else if d.house_group {
                    l.sample("house_lights")
                        .split(", ")
                        .map(str::to_string)
                        .collect()
                } else {
                    vec![l.sample("house_light").to_string()]
                };
                let mut cards = house::HouseCards::default();
                let t0 = Instant::now();
                for (i, n) in names.iter().enumerate() {
                    let line = if d.house_from_ask {
                        house::done_line(n, Some("closed"), "close_cover", &word)
                    } else {
                        house::done_line(n, Some("off"), "turn_off", &word)
                    };
                    cards.changed(i as i64, line, true, t0);
                }
                let card = cards.done.expect("a card");
                let (line, name, state) =
                    card.texts(l.text("house_and_more"), l.text("house_others"));
                self.screen.set_done(true, &line, true);
                self.screen.set_done_parts(&name, &state);
                self.screen.set_done_popup(!d.house_card_only, 0.62);
                self.screen.set_done_from_ask(d.house_from_ask);
            }
            2 => {
                self.screen
                    .set_ask(true, l.sample("house_question"), "", 0.62);
                self.screen
                    .set_ask_working(d.house_pending, l.sample("house_blind"), false);
            }
            _ => {}
        }
    }
}
