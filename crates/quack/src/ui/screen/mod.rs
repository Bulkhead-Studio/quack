// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The UI thread's side of the body: character and language on the screen, the commands of
//! the core applied to it, the clock. `load_pose`, `set_character`, `set_language`,
//! `set_mouth`, `set_body_text`, `local_now` and `save_png` are copied from
//! crates/spike-ui/src/bin/companion-sim.rs (a binary: copying is the only way to share them),
//! made generic over [`Screen`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use character::{Animation, Character, Crop, Rgb, State};
use locale::Locale;
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};

use super::anim::{self, Clip, Mode, Playhead, Sequencer, Show, Timing};
use super::backlight::{Awake, Backlight, Fade, Levels, WakeSource};
use super::cards::{self, Alive, CardWords};
use super::house::{self, Dnd, HouseCards};
use super::light::{Auto, Curve};
use super::{AlarmLineView, MusicView, Screen, SettingsView, TimerLineView};
use crate::alarms::Alarm;
use crate::core::{CoreEvent, DialogueUpdate, MirrorInfo, Phase, UiCommand, UiEvent};
use crate::ha::hub::{HubCmd, HubMsg};
use crate::ha::weather::Weather;
use crate::history::History;
use crate::settings::{Settings, WakeSensitivity};
use crate::timers::{TimerView, now_unix};

mod camera_photos;
mod demo;
mod desk;
mod helpers;
mod home_assistant;
mod probes;
#[cfg(test)]
mod tests;
mod wire;

pub use self::demo::{DEMO_STATES, Demo};
pub use self::helpers::{
    PLATE_TOLERANCE, load_pose, local_now, save_png, set_body_text, set_body_text_with_wake,
    set_character, set_language, set_mouth,
};
pub(crate) use self::helpers::qr_image;
pub use self::probes::parse_wifi_level;

use self::helpers::*;
use self::probes::*;

static USER_ACTIVITY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Record a user touch, wake, or navigation event so idle timers (such as the Photo Screen Saver)
/// reset cleanly off the UI thread with zero locking.
pub(crate) fn record_user_activity() {
    USER_ACTIVITY_SEQ.fetch_add(1, Ordering::Release);
}

pub(crate) fn user_activity_seq() -> u64 {
    USER_ACTIVITY_SEQ.load(Ordering::Acquire)
}


/// How long the volume HUD stays after the last key.
pub const VOLUME_BAR: Duration = Duration::from_millis(2400);
/// How long the card of the microphone's switch stays.
pub const MIC_CARD: Duration = Duration::from_millis(2500);
/// The controls over a mirrored screen that fills the panel stay this long after a touch
/// (as the home button over Home Assistant's view).
pub const MIRROR_CHROME: Duration = Duration::from_secs(4);
/// Mirroring on and no frame for this long: the decoder is stuck, the session is closed.
pub const MIRROR_NO_FRAME: Duration = Duration::from_secs(8);
/// A desk page left alone goes back home after this.
pub const PAGE_IDLE: Duration = Duration::from_secs(60);
/// The camera thread's answer: the photo, small enough for the screen, or why not.
type PhotoRx = std::sync::mpsc::Receiver<Result<SharedPixelBuffer<Rgba8Pixel>, String>>;
/// The gallery's thumbnails, from their thread.
type ThumbsRx = std::sync::mpsc::Receiver<Vec<SharedPixelBuffer<Rgba8Pixel>>>;
/// The camera page goes home after this long without a touch or a photo.
pub const CAMERA_IDLE: Duration = Duration::from_secs(120);
/// The countdown before a photo (seconds).
pub const COUNTDOWN: u64 = 3;

/// How long the photo just taken stays in the camera's frame before the mirror comes back.
pub const SHOT_SHOWN: Duration = Duration::from_secs(4);
/// The "Annulla" chip after a timer or an alarm is removed.
pub const UNDO: Duration = Duration::from_secs(5);
/// The next alarm shows at night if it rings within this many minutes.
pub const NIGHT_ALARM_MINUTES: u32 = 12 * 60;
/// The character at night without a pose of its own: its idle pose this bright on the
/// background.
pub const NIGHT_DIM: f32 = 0.18;

/// Backlight, awake period and animations (config `[screen]`).
#[derive(Debug, Clone)]
pub struct ScreenOptions {
    /// `screen.backlight`: "" = none (the level is only logged).
    pub backlight: String,
    pub levels: Levels,
    /// Night mode: the levels never go above these (the bedside clock, and while awake).
    pub night_levels: Levels,
    /// Automatic brightness from the light sensor (light.rs): its curve; None = fixed levels.
    pub auto: Option<Curve>,
    pub awake_seconds: f32,
    pub animations: bool,
    pub loading_seconds: f32,
}

impl Default for ScreenOptions {
    fn default() -> Self {
        ScreenOptions {
            backlight: String::new(),
            levels: Levels {
                idle: 600,
                active: 4095,
            },
            night_levels: Levels {
                idle: 40,
                active: 400,
            },
            auto: None,
            awake_seconds: 16.0,
            animations: true,
            loading_seconds: 30.0,
        }
    }
}

pub struct UiOptions {
    pub locales: PathBuf,
    pub language: String,
    /// Simulator: the sample weather is shown while Home Assistant gives none.
    pub sample_weather: bool,
    pub demo: Option<Demo>,
    pub screen: ScreenOptions,
    /// Where the conversations and the settings are kept (None: nowhere, as in `--state`).
    pub state_dir: Option<PathBuf>,
    /// A Home Assistant token is configured (else the setup page, at the first start).
    pub ha_linked: bool,
    /// Home Assistant's host, for the setup page.
    pub ha_host: Option<String>,
    /// Show the setup page at start when not linked (the device, not the simulator); the
    /// first-start pages too.
    pub setup_at_start: bool,
    /// What the first start still has to ask (the language, Home Assistant's address).
    pub first_start: crate::settings::FirstStart,
    /// The QR-code link of the setup page (None: no Home Assistant address, or `--state`). Its
    /// words are filled in when the page opens.
    pub link: Option<crate::ha::link::LinkSetup>,
    /// Project Quack mode: `QuackUiDriver` + `CharacterSwitcher` own all character poses, props,
    /// and dynamic character switching, so `Ui` does not load or overwrite stage poses with Alfred.
    pub quack_managed_character: bool,
}

/// The animation side of the UI.
struct Motion {
    seq: Sequencer,
    clips: HashMap<&'static str, Arc<Clip>>,
    incoming: Option<Receiver<Clip>>,
    playhead: Option<Playhead>,
    shown: Show,
    awake: Awake,
    backlight: Backlight,
    /// Start-up: until when the loading animation may play (None = over).
    loading_until: Option<Instant>,
    /// Frames presented and their CPU time, for the stats line.
    presented: u64,
    present_time: Duration,
}

/// Something removed by touch, kept for [`UNDO`] before it is really gone.
#[derive(Debug, Clone)]
enum Undo {
    Timer(String),
    Alarm(u32),
}

/// Freed sheets are many small blocks: glibc keeps them for later unless asked (`malloc_trim`).
pub(crate) fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free heap memory; no pointer is involved.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The night's animations: decoded from a little before the night to a little after it, freed
/// by day (their sheet is the largest).
const NIGHT_CLIPS: [&str; 3] = ["fall_asleep", "sleeping", "wake_from_sleep"];
/// How long before and after the night hours its animations are kept.
const NIGHT_MARGIN_S: i64 = 10 * 60;

/// A reminder full screen: its id, since when, the time it was for ("15:00").
struct Notice {
    id: i64,
    since: Instant,
    when: String,
    /// The last time it sounded.
    sounded: Instant,
}

/// The screen stays bright this long for it, and again after each reminding sound (then it
/// dims like the home, the words stay until OK or "in 10 min").
pub const NOTICE_BRIGHT: Duration = Duration::from_secs(60);
/// Until OK (or "stop"), the reminder sounds again this often for its first minutes, then
/// every NOTICE_AGAIN_LATER (nobody home: not every 20 s for hours). By day only; the brain
/// also says it once after two minutes through Home Assistant.
pub const NOTICE_AGAIN: Duration = Duration::from_secs(15);
pub const NOTICE_AGAIN_FOR: Duration = Duration::from_secs(5 * 60);
pub const NOTICE_AGAIN_LATER: Duration = Duration::from_secs(3 * 60);

const LIVE_DIALOGUE_EXCHANGES: usize = 8;

#[derive(Default)]
struct LiveDialogue {
    session_id: Option<u64>,
    heard: String,
    answer: String,
    finalized: VecDeque<(String, String)>,
    playing_finalized: bool,
    spoken_languages: Vec<String>,
}

impl LiveDialogue {
    fn set_spoken_languages(&mut self, spoken_languages: Vec<String>) {
        self.spoken_languages = spoken_languages;
    }

    fn effective_spoken_languages(&self) -> Vec<String> {
        if self.spoken_languages.is_empty() {
            vec!["en".into(), "he".into(), "ru".into()]
        } else {
            self.spoken_languages.clone()
        }
    }

    fn sanitize_heard(&self, raw: &str) -> String {
        let langs = self.effective_spoken_languages();
        quack_agent::sanitize_input_transcript(raw, &langs).unwrap_or_default()
    }

    fn clear_caption(&mut self) {
        self.heard.clear();
        self.answer.clear();
        self.playing_finalized = false;
    }

    fn update(&mut self, session_id: u64, update: DialogueUpdate) -> Option<(String, String)> {
        if update == DialogueUpdate::Start {
            let spoken_languages = std::mem::take(&mut self.spoken_languages);
            *self = Self {
                session_id: Some(session_id),
                spoken_languages,
                ..Self::default()
            };
            return None;
        }
        if self.session_id != Some(session_id) {
            return None;
        }
        match update {
            DialogueUpdate::Heard(text) => {
                self.playing_finalized = false;
                self.heard = self.sanitize_heard(&text);
            }
            DialogueUpdate::Answer(text) => {
                self.playing_finalized = false;
                self.answer = text;
            }
            DialogueUpdate::PlaybackSettled => self.playing_finalized = false,
            DialogueUpdate::Clear => self.clear_caption(),
            DialogueUpdate::ForgetThread => {
                let spoken_languages = std::mem::take(&mut self.spoken_languages);
                *self = Self {
                    spoken_languages,
                    ..Self::default()
                };
            }
            DialogueUpdate::Complete { heard, answer, playback_pending, .. } => {
                let heard = self.sanitize_heard(&heard);
                self.clear_caption();
                if !heard.trim().is_empty() || !answer.trim().is_empty() {
                    if self.finalized.len() == LIVE_DIALOGUE_EXCHANGES {
                        self.finalized.pop_front();
                    }
                    self.finalized.push_back((heard.clone(), answer.clone()));
                    self.playing_finalized = playback_pending;
                    return Some((heard, answer));
                }
            }
            DialogueUpdate::Start => unreachable!(),
        }
        None
    }

    fn caption(&self) -> (&str, &str) {
        if self.playing_finalized && let Some((heard, answer)) = self.finalized.back() {
            return (heard, answer);
        }
        (&self.heard, &self.answer)
    }

    fn end(&mut self) {
        self.session_id = None;
        self.clear_caption();
    }

    fn rows(&self) -> Vec<(String, String)> {
        self.finalized
            .iter()
            .map(|(heard, answer)| (heard, answer))
            .chain(std::iter::once((&self.heard, &self.answer)))
            .flat_map(|(heard, answer)| [("user", heard), ("character", answer)])
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(role, text)| (role.to_owned(), text.trim().to_owned()))
            .collect()
    }
}

/// What the desk shows besides the core's phase.
#[derive(Default)]
struct Desk {
    /// (name, kind) of what rings.
    ringing: Vec<(String, String)>,
    ringing_since: Option<Instant>,
    timers: Vec<TimerView>,
    alarms: Vec<Alarm>,
    undo: Option<Undo>,
    dialogue: LiveDialogue,
    /// When a page was last touched (a page left alone goes home).
    touched: Option<Instant>,
    night: (bool, u32, u32),
    /// Night mode is on now (the schedule).
    night_now: bool,
    /// The night layout is on screen (the dimmed pose with it).
    night_shown: bool,
    music: Option<MusicView>,
    /// Reminder cards from home-companion-brain (id, title, text), oldest first; the first is on the home.
    reminders: Vec<(i64, String, String)>,
    /// The due reminder shown full screen (one of `reminders`), until OK or "in 10 min"
    /// (sounding again every NOTICE_AGAIN).
    notice: Option<Notice>,
    /// Cards sent by Home Assistant (`home_companion_card`).
    ha_cards: cards::HaCards,
    /// The core's tiles of the control center (UiCommand::Control).
    control_airplay: Option<Option<String>>,
    mic_on: bool,
    /// The device's switch is on mute.
    mic_switch_off: bool,
    /// Active wake phrase when dynamically driven by Project Quack (never hardcoded "Okay Alfred").
    wake_phrase: Option<String>,
    /// The control center's Notte: night now (true) or day now (false) against the schedule,
    /// until the schedule itself comes to the same.
    night_override: Option<bool>,
    focus_mode: quack_agent::state::FocusMode,
    /// The control center's brightness by hand, in percent (None: automatic).
    brightness_manual: Option<u8>,
    music_paused: bool,
    /// A phone or a tablet mirrors its screen (UiCommand::Mirror), and the page it opened over.
    mirror: Option<MirrorInfo>,
    mirror_back: String,
    /// The first setup is done: the home's card that opens Home Assistant (closed with its X).
    setup_ready: bool,
}

/// The UI controller (UI thread only).
pub struct Ui<S: Screen> {
    pub screen: S,
    /// AirPlay screen mirroring: the video socket's client while a sender mirrors.
    mirror: RefCell<Option<super::mirror_video::Mirror>>,
    /// Sequence of the active AirPlay mirror session displayed on this UI thread (`0` if none).
    mirror_seq: Cell<u64>,
    /// The sender's picture's aspect ratio: UxPlay reports it before mirroring starts.
    mirror_aspect: Cell<Option<f32>>,
    character: Option<Rc<Character>>,
    opts: UiOptions,
    locale: RefCell<Locale>,
    poses: RefCell<HashMap<State, Image>>,
    /// The character at night (its sleeping pose, or idle dimmed).
    night_pose: RefCell<Option<Image>>,
    /// The memory of the start-up animation given back once (give_back_memory).
    trimmed: Cell<bool>,
    view: Cell<Phase>,
    core: Sender<CoreEvent>,
    motion: RefCell<Motion>,
    /// Runs while the character moves (one tick per frame at the animations' fps).
    frame_timer: Timer,
    /// Hides the volume HUD after [`VOLUME_BAR`] of inactivity.
    volume_timer: Timer,
    /// True while a pointer is holding/dragging the VolumeHud slider (suspends auto-hide).
    volume_hud_dragging: Cell<bool>,
    /// Hides the brightness HUD after [`VOLUME_BAR`] of inactivity.
    brightness_timer: Timer,
    /// True while a pointer is holding/dragging the BrightnessHud slider (suspends auto-hide).
    brightness_hud_dragging: Cell<bool>,
    /// Last published speaker volume percent (0..100) and mute state for VolumeHud mute toggle.
    volume_hud_level: Cell<u8>,
    volume_hud_muted: Cell<bool>,
    /// Last non-zero volume percent restored when unmuting via VolumeHud's squared mute key.
    last_nonzero_volume: Cell<u8>,
    wifi_timer: Timer,
    /// Polls background Wi-Fi cache updates back onto the UI thread without stalling it.
    wifi_sync_timer: Timer,
    /// Lock-free / mutex-cached Wi-Fi SSID and signal bars populated on a background thread
    /// so opening the Control Tray has 0 ms UI-thread stall.
    wifi_cache: Arc<WifiCache>,
    wifi_seen_rev: Cell<u64>,
    /// Background-refreshed cache for Bluetooth (`btproxy.service` / BlueZ) and camera shutter
    /// state so the UI thread never spawns `systemctl` or calls blocking `evdev` ioctls.
    bt_cache: Arc<BtProxyCache>,
    bt_seen_rev: Cell<u64>,
    /// Optional listener notified when Night mode is manually toggled from the Control Tray
    /// so `QuackRuntime` stays single source of truth.
    night_override_cb: RefCell<Option<Box<dyn Fn(bool)>>>,
    mic_timer: Timer,
    /// Hides the controls over a mirrored screen that fills the panel.
    mirror_timer: Timer,
    /// Ends the undo chip.
    undo_timer: Timer,
    /// The backlight's fade, and its 25 Hz steps while it runs.
    fade: Cell<Option<Fade>>,
    fade_timer: Timer,
    /// Automatic brightness (None: the configured levels).
    auto: RefCell<Option<Auto>>,
    lux_seq: Cell<u32>,
    /// The weather from Home Assistant (None = no real data: the box is hidden).
    weather: RefCell<Option<Weather>>,
    desk: RefCell<Desk>,
    history: RefCell<History>,
    settings: Option<Settings>,
    /// Cached household spoken languages loaded once at startup (zero per-turn UI-thread disk I/O).
    spoken_languages: RefCell<Vec<String>>,
    /// Linked to Home Assistant (a token of either kind); starts as `opts.ha_linked`.
    ha_linked: Cell<bool>,
    /// The camera (camera.rs): there is one, a photo is being taken (its result comes here),
    /// and the timer that hides the preview.
    camera: bool,
    photo_rx: RefCell<Option<PhotoRx>>,
    photo_timer: Timer,
    /// The camera page: the live picture, its timer (frames, the countdown, the cover), the
    /// last frame shown, when the countdown started and its last number, and when the page was
    /// last used (it goes home after [`CAMERA_IDLE`]).
    cam_live: RefCell<Option<super::camera::Live>>,
    cam_timer: Timer,
    cam_seq: Cell<u64>,
    cam_count: Cell<Option<(Instant, u64)>>,
    /// A countdown asked (by voice) that starts once the conversation is over and the mirror shows.
    cam_count_wanted: Cell<bool>,
    cam_used: Cell<Instant>,
    /// The gallery: the photos listed (newest first), their thumbnails coming from a thread, the
    /// one shown whole.
    gallery: RefCell<Vec<PathBuf>>,
    thumbs_rx: RefCell<Option<ThumbsRx>>,
    viewing: RefCell<Option<PathBuf>>,
    /// The back of a page was just pressed: the next page change makes the home or tap sound.
    back_pending: Cell<Option<Instant>>,
    /// The link in progress while the setup page is shown.
    link: RefCell<Option<crate::ha::link::Link>>,
    /// Just linked: when "linked" gives way to "opening Home Assistant…".
    link_done: Cell<Option<Instant>>,
    /// The Wi-Fi network's name, read when the setup page opens.
    wifi_name: RefCell<Option<String>>,
    /// Events for Home Assistant's bus, to its thread (crate::ha::hub).
    hub_tx: RefCell<Option<Sender<HubCmd>>>,
    /// The kinds of the cards on the home, in order (what an OK on card `i` means).
    card_kinds: RefCell<Vec<&'static str>>,
    /// The setup of Home Assistant (crate::ha::setup) and what its page shows.
    ha_setup: RefCell<Option<crate::ha::setup::Setup>>,
    ha_page: RefCell<HaPage>,
    /// The last "keep bright" while the QR code page listens.
    ha_keep: Cell<Option<Instant>>,
    /// Settings → Screen → "Home compatta" (the clock higher, four cards).
    home_compact: Cell<bool>,
    /// v0.2: the "done" and Yes/No cards of the brain's house commands.
    house: RefCell<HouseCards>,
    /// Its Yes button blinks (a spoken yes in its confirming second), as last drawn.
    /// The countdown's length last put on screen (it is set again when it moved enough).
    ask_left: Cell<f32>,
    /// Do not disturb (UiCommand::DoNotDisturb).
    dnd: Cell<Dnd>,
    /// Last active media state projected into Home cards (music + YouTube on TV).
    home_media_key: RefCell<(bool, bool, String, String, String, bool, String)>,
    this: RefCell<Weak<Self>>,
}

/// Settings → Home Assistant, as the setup thread last told it.
#[derive(Default)]
struct HaPage {
    rows: Vec<crate::ha::setup::Row>,
    status: String,
    busy: bool,
    /// The page opened right after the QR link: "All set" opens Home Assistant's view.
    after_link: bool,
    /// "All set" is on screen, waiting for its OK (then, after the link, the view opens).
    done: bool,
    /// The last run asked by the user (to say "All set" only after one).
    asked: bool,
    /// Something needs the user (checked by itself): a line on Settings.
    attention: bool,
    /// What the setup is doing right now, for the pop-up while it works ("Passo a ChatGPT…",
    /// then each row as it is done).
    step: String,
    /// `--state ha`: set up already (no state file).
    demo_configured: bool,
}

/// Reads configured `spoken_languages` once during startup (`Ui::new`) so live voice turns
/// never perform blocking disk I/O on the Slint UI thread.
fn read_spoken_languages_from_state_dir(state_dir: Option<&Path>, fallback_code: &str) -> Vec<String> {
    if let Some(dir) = state_dir
        && let Ok(raw) = std::fs::read_to_string(dir.join("settings.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(arr) = val
            .pointer("/current/locale/spoken_languages")
            .and_then(|v| v.as_array())
    {
        let langs: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !langs.is_empty() {
            return langs;
        }
    }
    let code = fallback_code.trim();
    let mut langs = vec!["en".to_string(), "he".to_string(), "ru".to_string()];
    if !code.is_empty() && !langs.iter().any(|l| l.eq_ignore_ascii_case(code)) {
        langs.push(code.to_string());
    }
    langs
}

/// "14:02" of a time in seconds since the epoch, and the day it is on (days since the epoch, local).
pub(crate) fn local_hm(t: i64) -> (String, i64) {
    // SAFETY: localtime_r only writes into the struct we pass.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let tt = t as libc::time_t;
        libc::localtime_r(&tt, &mut tm);
        tm
    };
    let day = (t + tm.tm_gmtoff) / 86400;
    (format!("{:02}:{:02}", tm.tm_hour, tm.tm_min), day)
}

/// The local offset from UTC at `t` (seconds), for the hours of the clock.
fn local_offset(t: i64) -> i64 {
    // SAFETY: localtime_r only writes into the struct we pass.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let tt = t as libc::time_t;
        libc::localtime_r(&tt, &mut tm);
        tm.tm_gmtoff
    }
}


/// Whether `hour` is in the night hours `start..end` (they may cross midnight).
pub fn is_night(hour: u32, on: bool, start: u32, end: u32) -> bool {
    on && if start <= end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

/// A pose drawn on `bg` at `alpha` (night): the same picture, darker, still opaque.
fn dim(image: &Image, bg: Rgb, alpha: f32) -> Image {
    let Some(buf) = image.to_rgba8() else {
        return image.clone();
    };
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(buf.width(), buf.height());
    let mix = |c: u8, b: u8| (b as f32 + (c as f32 - b as f32) * alpha).round() as u8;
    for (o, p) in out.make_mut_slice().iter_mut().zip(buf.as_slice()) {
        *o = Rgba8Pixel {
            r: mix(p.r, bg.0),
            g: mix(p.g, bg.1),
            b: mix(p.b, bg.2),
            a: p.a,
        };
    }
    Image::from_rgba8(out)
}

impl<S: Screen> Ui<S> {
    /// Sets the language, callbacks and first view.
    pub fn new(
        screen: S,
        character: impl Into<Option<Rc<Character>>>,
        opts: UiOptions,
        core: Sender<CoreEvent>,
    ) -> Result<Rc<Self>, String> {
        let character = character.into().filter(|_| !opts.quack_managed_character);
        let locale = set_language(&screen, character.as_deref(), &opts.locales, &opts.language)?;
        screen.set_notifications_hidden(false);
        let now = Instant::now();
        let demo = opts.demo.is_some();
        let animated = character
            .as_deref()
            .filter(|_| opts.screen.animations && !demo);
        let loading = animated.is_some_and(|c| c.animation("loading").is_some());
        let incoming = animated.and_then(|c| {
            // The night's sheet (~19 MB decoded) only around the night: Ui::night_sheets.
            let wanted: Vec<_> = character::ANIMATIONS
                .iter()
                .filter(|name| !NIGHT_CLIPS.contains(name))
                .filter_map(|name| c.animation(name).cloned())
                .collect();
            (!wanted.is_empty()).then(|| anim::load_in_background(wanted, c.background))
        });
        let motion = Motion {
            seq: Sequencer::new(now),
            clips: HashMap::new(),
            incoming,
            playhead: None,
            shown: Show::Pose,
            awake: Awake::new(opts.screen.awake_seconds),
            backlight: Backlight::open(if demo { "" } else { &opts.screen.backlight }),
            loading_until: loading
                .then(|| now + Duration::from_secs_f32(opts.screen.loading_seconds)),
            presented: 0,
            present_time: Duration::ZERO,
        };
        let settings = opts.state_dir.as_deref().map(Settings::in_dir);
        let initial_spoken_languages =
            read_spoken_languages_from_state_dir(opts.state_dir.as_deref(), &locale.code);
        let history = match (&opts.state_dir, &settings) {
            (Some(dir), Some(s)) => History::load(
                &dir.join("conversations.json"),
                s.keep_conversations(),
                now_unix() as i64,
            ),
            _ => History::in_memory(),
        };
        let night = settings.as_ref().map_or((true, 23, 7), Settings::night);
        let compact = match &opts.demo {
            Some(d) => d.compact,
            None => settings.as_ref().is_some_and(Settings::home_compact),
        };
        let opts_auto = opts.screen.auto.filter(|_| !demo).map(Auto::new);
        let opts_linked = opts.ha_linked;
        let has_camera = !demo && super::camera::present();
        let ui = Rc::new(Ui {
            screen,
            mirror: RefCell::new(None),
            mirror_seq: Cell::new(0),
            mirror_aspect: Cell::new(None),
            character,
            opts,
            locale: RefCell::new(locale),
            poses: RefCell::default(),
            night_pose: RefCell::new(None),
            trimmed: Cell::new(false),
            view: Cell::new(Phase::Offline),
            core,
            motion: RefCell::new(motion),
            frame_timer: Timer::default(),
            volume_timer: Timer::default(),
            volume_hud_dragging: Cell::new(false),
            brightness_timer: Timer::default(),
            brightness_hud_dragging: Cell::new(false),
            volume_hud_level: Cell::new(40),
            volume_hud_muted: Cell::new(false),
            last_nonzero_volume: Cell::new(40),
            wifi_timer: Timer::default(),
            wifi_sync_timer: Timer::default(),
            wifi_cache: Arc::new(WifiCache::new()),
            wifi_seen_rev: Cell::new(0),
            bt_cache: Arc::new(BtProxyCache::new()),
            bt_seen_rev: Cell::new(0),
            night_override_cb: RefCell::new(None),
            mic_timer: Timer::default(),
            mirror_timer: Timer::default(),
            undo_timer: Timer::default(),
            fade: Cell::new(None),
            fade_timer: Timer::default(),
            auto: RefCell::new(opts_auto),
            lux_seq: Cell::new(0),
            weather: RefCell::new(None),
            desk: RefCell::new(Desk {
                night,
                ..Default::default()
            }),
            history: RefCell::new(history),
            settings,
            spoken_languages: RefCell::new(initial_spoken_languages),
            ha_linked: Cell::new(opts_linked),
            camera: has_camera,
            photo_rx: RefCell::new(None),
            photo_timer: Timer::default(),
            cam_live: RefCell::new(None),
            cam_timer: Timer::default(),
            cam_seq: Cell::new(0),
            cam_count: Cell::new(None),
            cam_count_wanted: Cell::new(false),
            cam_used: Cell::new(Instant::now()),
            gallery: RefCell::new(Vec::new()),
            thumbs_rx: RefCell::new(None),
            viewing: RefCell::new(None),
            back_pending: Cell::new(None),
            link: RefCell::new(None),
            link_done: Cell::new(None),
            wifi_name: RefCell::new(None),
            hub_tx: RefCell::new(None),
            card_kinds: RefCell::new(Vec::new()),
            ha_setup: RefCell::new(None),
            ha_page: RefCell::new(HaPage::default()),
            ha_keep: Cell::new(None),
            home_compact: Cell::new(compact),
            house: RefCell::new(HouseCards::default()),
            ask_left: Cell::new(0.0),
            dnd: Cell::new(Dnd::default()),
            home_media_key: RefCell::new(Default::default()),
            this: RefCell::new(Weak::new()),
        });
        *ui.this.borrow_mut() = Rc::downgrade(&ui);
        ui.wire();
        ui.start_wifi();
        if ui.character.is_some() {
            ui.screen.set_error_pose(ui.pose(State::Error));
        }
        match ui.opts.demo.clone() {
            Some(d) => ui.show_demo(d),
            None => {
                ui.screen.set_heard("");
                ui.screen.set_answer("");
                ui.screen.set_wave(&[0.0; 72]);
                ui.screen.set_music(None);
                ui.render_weather();
                ui.refresh_desk();
                ui.show(Phase::Offline);
                ui.tick_clock();
                if let Some(page) = ui.first_page() {
                    log::info!(event = "first_start", page = page; "first start: page {page}");
                    ui.screen.set_page(page);
                    ui.on_page(page);
                }
            }
        }
        Ok(ui)
    }

    /// The tap sound for a control the UI drives itself (the home button over Home Assistant's
    /// view, whose touches never reach a Slint control).
    pub fn tap_sound(&self) {
        self.send(UiEvent::Tap);
    }

    /// Back home from Home Assistant's view, by the user (button, swipe, Vol+ Vol−).
    pub fn home_sound(&self) {
        self.send(UiEvent::Home);
    }

    /// A screenshot of the screen as it is (SIGUSR2): the core names the file.
    pub fn request_screenshot(&self) {
        self.send(UiEvent::Screenshot);
    }

    fn send(&self, e: UiEvent) {
        // Do not disturb: the cards' sounds stay quiet (the screen's side of it).
        if matches!(e, UiEvent::Reminder) && self.dnd_on() {
            log::debug!("do not disturb: no card sound");
            return;
        }
        let _ = self.core.send(CoreEvent::Ui(e));
    }

    fn dnd_on(&self) -> bool {
        if self.opts.quack_managed_character {
            self.desk.borrow().focus_mode.is_quiet()
        } else {
            self.dnd.get().active(now_unix() as u64)
        }
    }

    /// The home's cards: three, four on the compact home.
    fn max_cards(&self) -> usize {
        if self.home_compact.get() {
            cards::MAX_CARDS_COMPACT
        } else {
            cards::MAX_CARDS
        }
    }

    fn set_pose(&self, app: &S, state: State) {
        if self.character.is_none() {
            return;
        }
        if state == State::Idle && self.desk.borrow().night_shown {
            let night = self.night_pose();
            app.set_pose(night);
            return;
        }
        app.set_pose(self.pose(state));
    }

    fn pose(&self, state: State) -> Image {
        let Some(character) = self.character.as_deref() else {
            return Image::default();
        };
        let mut cache = self.poses.borrow_mut();
        cache
            .entry(state)
            .or_insert_with(|| {
                let (path, crop) = character.pose(state);
                load_pose(path, crop, character.background).unwrap_or_else(|e| {
                    log::warn!("pose {}: {e}", state.name());
                    Image::default()
                })
            })
            .clone()
    }

    /// The character asleep: its `sleeping` pose, or idle dimmed (made once).
    fn night_pose(&self) -> Image {
        let Some(character) = self.character.as_deref() else {
            return Image::default();
        };
        if let Some(i) = self.night_pose.borrow().as_ref() {
            return i.clone();
        }
        let image = if character.has_pose(State::Sleeping) {
            self.pose(State::Sleeping)
        } else {
            dim(
                &self.pose(State::Idle),
                character.background,
                NIGHT_DIM,
            )
        };
        *self.night_pose.borrow_mut() = Some(image.clone());
        image
    }

    /// Shows a phase: screen state, pose, idle phrase, animation, backlight.
    pub fn show(&self, p: Phase) {
        let prev = self.view.replace(p);
        let now = Instant::now();
        {
            let mut m = self.motion.borrow_mut();
            if m.loading_until.is_some() && p != Phase::Offline {
                // Home Assistant is there: the start-up is over.
                m.loading_until = None;
                Self::drop_loading_clip(&mut m);
                log::info!("start-up animation over: {}", p.name());
                if p == Phase::Home {
                    m.awake.wake(now);
                }
            }
            if p == Phase::Home && prev != Phase::Home && prev != Phase::Offline {
                // The end of a conversation, an announcement or a ringing timer.
                m.awake.wake(now);
            }
            if !matches!(p, Phase::Home | Phase::Offline) {
                // A conversation or a ringing timer needs the screen.
                m.awake.end_sleep();
            }
        }
        if prev.in_conversation() && !p.in_conversation() {
            let mut desk = self.desk.borrow_mut();
            desk.dialogue.end();
            drop(desk);
            self.project_dialogue();
        }
        {
            let mut d = self.desk.borrow_mut();
            if p == Phase::Ringing {
                d.ringing_since.get_or_insert(now);
            } else {
                d.ringing_since = None;
            }
        }
        let loading = self.motion.borrow().loading_until.is_some();
        self.screen.set_starting(loading);
        let (screen, pose) = view(p);
        let pose = if loading { State::Idle } else { pose };
        let locale = self.locale.borrow();
        let idle = self.desk.borrow().wake_phrase.as_ref().map(|wake| format!("Say \"{wake}\""));
        let phrases = self.character.as_deref().map(|c| c.phrases(&locale.code));
        let phrase = match (p, phrases, idle.as_deref()) {
            (Phase::Offline, Some(phrases), _) => Some(phrases.offline.as_str()),
            (_, _, Some(idle)) => Some(idle),
            (_, Some(phrases), _) => Some(phrases.idle.as_str()),
            _ => None,
        };
        if let Some(phrase) = phrase {
            self.screen.set_phrase_idle(phrase);
        }
        drop(locale);
        self.screen.set_state(screen);
        self.update_night(now);
        self.set_pose(&self.screen, pose);
        self.refresh_ringing();
        self.refresh_home();
        let night = self.desk.borrow().night_shown;
        let mode = if self.opts.demo.is_some() {
            Mode::Still
        } else if loading {
            Mode::Loading
        } else {
            match p {
                Phase::Home if night => Mode::Night,
                Phase::Home => Mode::Home,
                Phase::Offline => Mode::Still,
                _ => self
                    .character
                    .as_ref()
                    .and_then(|c| c.state_animation(pose))
                    .and_then(|a| anim::static_name(&a.name))
                    .map_or(Mode::Still, Mode::Loop),
            }
        };
        self.motion.borrow_mut().seq.set_mode(mode, now);
        self.step();
    }

    /// Seconds since the epoch; fixed in demo mode (the golden screenshots).
    fn now(&self) -> f64 {
        if self.opts.demo.is_some() {
            DEMO_NOW
        } else {
            now_unix()
        }
    }

    /// The phase on screen.
    pub fn phase(&self) -> Phase {
        self.view.get()
    }

    pub fn character_name(&self) -> String {
        self.display_name().to_owned()
    }

    fn display_name(&self) -> &str {
        self.character
            .as_deref()
            .map_or(helpers::DEVICE_NAME, |c| c.name.as_str())
    }

    /// The character's face: a square around the mouth of the idle pose for the swipe chip.
    pub fn face(&self) -> Image {
        let Some(c) = self.character.as_deref() else {
            return Image::default();
        };
        let (path, _) = c.pose(State::Idle);
        let m = c.mouth;
        let side = (m.width() * 2).max(64);
        let (w, h) = c.pose_size;
        let cx = (m.x0 + m.x1) / 2;
        let cy = m.y0;
        let x0 = cx.saturating_sub(side / 2).min(w.saturating_sub(side));
        let y0 = cy.saturating_sub(side / 2).min(h.saturating_sub(side));
        let crop = Crop {
            x0,
            y0,
            x1: (x0 + side).min(w),
            y1: (y0 + side).min(h),
        };
        load_pose(path, crop, c.background).unwrap_or_default()
    }

    /// Something woke the screen up (touch, key, movement, SIGUSR1).
    pub fn wake(&self, why: WakeSource) {
        if self.opts.demo.is_some() {
            return;
        }
        if matches!(why, WakeSource::Touch | WakeSource::Key(_) | WakeSource::Signal | WakeSource::Conversation) {
            record_user_activity();
        }
        if matches!(why, WakeSource::Touch | WakeSource::Key(_)) {
            self.send(UiEvent::TouchActivity);
        }
        let now = Instant::now();
        if why == WakeSource::Touch {
            self.desk.borrow_mut().touched = Some(now);
        }
        {
            let mut m = self.motion.borrow_mut();
            if !m.awake.accepts(why, now) {
                return;
            }
            if m.awake.is_asleep() {
                log::info!(event = "screen_wake", source = format!("{why:?}"); "screen: awake again ({why:?})");
            } else if !m.awake.is_awake(now) {
                log::debug!("wake: {why:?}");
            }
            m.awake.wake(now);
        }
        if matches!(
            why,
            WakeSource::Key(_)
                | WakeSource::Signal
                | WakeSource::HomeAssistant
                | WakeSource::Resume
                | WakeSource::Conversation
        ) {
            self.screen.reveal_clock_controls();
        } else if why == WakeSource::Presence {
            self.screen.reveal_clock_controls_from_presence();
        }
        if self.update_night(now) {
            self.show(self.view.get());
            return;
        }
        self.step();
    }

    /// Vol+ and Vol− together outside "Casa": the screen to sleep now (backlight 0), until
    /// the next wake. home-companion keeps listening.
    pub fn sleep(&self) {
        if self.opts.demo.is_some() || super::webview::visible() || self.video_keeps_awake() {
            return;
        }
        log::info!(event = "screen_sleep"; "screen: to sleep (Vol+ and Vol- together)");
        self.motion.borrow_mut().awake.sleep(Instant::now());
        self.step();
    }

    /// New animations, the start-up timeout; then [`Ui::step`]. Called every 20 ms.
    pub fn poll(&self) {
        self.poll_link();
        self.poll_ha();
        self.poll_house();
        let music_active = self.screen.get_music_active();
        let yt_receiver = self.screen.get_youtube_receiver_active();
        if music_active
            || yt_receiver
            || self.home_media_key.borrow().0
            || self.home_media_key.borrow().5
        {
            let media_key = (
                music_active,
                self.screen.get_music_paused(),
                self.screen.get_music_title(),
                self.screen.get_music_artist(),
                self.screen.get_music_source(),
                yt_receiver,
                self.screen.get_youtube_dial_name(),
            );
            if *self.home_media_key.borrow() != media_key {
                *self.home_media_key.borrow_mut() = media_key;
                self.refresh_home();
            }
        }
        let mut added = false;
        {
            let mut m = self.motion.borrow_mut();
            if let Some(rx) = &m.incoming {
                let mut got = Vec::new();
                loop {
                    match rx.try_recv() {
                        Ok(c) => got.push(c),
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            m.incoming = None;
                            break;
                        }
                    }
                }
                for c in got {
                    // The start-up already over (Home Assistant was quick): not needed.
                    if c.anim.name == "loading" && m.loading_until.is_none() {
                        continue;
                    }
                    if let Some(name) = anim::static_name(&c.anim.name) {
                        m.seq.add(name, Timing::of(&c.anim));
                        m.clips.insert(name, Arc::new(c));
                        added = true;
                    }
                }
            }
        }
        let over = self
            .motion
            .borrow()
            .loading_until
            .is_some_and(|t| Instant::now() >= t);
        if over {
            log::info!("start-up animation over: Home Assistant not connected yet");
            {
                let mut m = self.motion.borrow_mut();
                m.loading_until = None;
                Self::drop_loading_clip(&mut m);
            }
            self.wake(WakeSource::Start);
            self.show(self.view.get());
        } else if added {
            self.step();
        }
    }

    /// The frame and the backlight for now; keeps the frame timer running only while the
    /// character moves.
    pub fn step(&self) {
        let now = Instant::now();
        let night = self.desk.borrow().night_now;
        let (show, moving) = {
            let mut m = self.motion.borrow_mut();
            // "Casa" or a mirrored screen covers the home: the character stays still, the
            // backlight bright.
            let video = self.video_keeps_awake();
            if video {
                m.awake.wake(now);
            }
            let casa = super::webview::visible() || video;
            let awake = m.awake.is_awake(now) && !casa;
            let show = m.seq.show(now, awake);
            let screensaver_on = self.opts.quack_managed_character
                && self.screen.get_quack_screensaver_active()
                && !night;
            // A held canvas uses the active light level without extending Awake.
            // Manual sleep, Night and the normal ambient curve still own the panel.
            let dim_home = !casa
                && !screensaver_on
                && !(self.screen.canvas_stay_on() && !night)
                && m.loading_until.is_none()
                && matches!(self.view.get(), Phase::Home | Phase::Offline);
            // Select the manual or ambient level first. Quack caps both in Sleep,
            // while stock Night and DND cap automatic brightness.
            let auto_levels = self.auto.borrow().as_ref().and_then(Auto::levels);
            let mut levels = auto_levels.unwrap_or(self.opts.screen.levels);
            let manual = self.desk.borrow().brightness_manual;
            if let Some(p) = manual {
                levels = manual_levels(self.opts.screen.levels, p);
            }
            // Gentle wake backlight: a passive hands-free wake into `Phase::Listening`
            // (without recent touch/key wake) in a low-lux room respects the ambient sensor's
            // active target instead of blasting a stale manual ceiling (e.g. 4095).
            if self.view.get() == Phase::Listening
                && !awake
                && !casa
                && let Some(ambient) = auto_levels
            {
                levels.active = levels.active.min(ambient.active);
            }
            let capped = if self.opts.quack_managed_character {
                night
            } else {
                manual.is_none() && (night || self.dnd_on())
            };
            if capped && !casa {
                levels = levels.min(self.opts.screen.night_levels);
            }
            let level = if m.awake.is_asleep() && !casa {
                0
            } else {
                levels.level(dim_home, awake)
            };
            (show, (m.seq.moving_now(now, awake), level))
        };
        let (moving, level) = moving;
        if self.opts.demo.is_none() {
            super::backlight::set_screen_off(level == 0);
            self.backlight_to(level);
        }
        self.present(show);
        if moving && !self.frame_timer.running() {
            let ui = self.this.borrow().clone();
            let fps = self
                .motion
                .borrow()
                .clips
                .values()
                .map(|c| c.anim.fps)
                .fold(1.0f32, f32::max);
            self.frame_timer.start(
                TimerMode::Repeated,
                Duration::from_secs_f32(1.0 / fps),
                move || {
                    if let Some(ui) = ui.upgrade() {
                        ui.step();
                    }
                },
            );
        } else if !moving && self.frame_timer.running() {
            self.frame_timer.stop();
        }
    }

    /// Immediately sets manual hardware brightness without restarting the fade on each drag.
    pub fn set_brightness_immediate(&self, percent: u8) {
        let pct = percent.clamp(5, 100);
        self.desk.borrow_mut().brightness_manual = Some(pct);
        self.fade.set(None);
        self.fade_timer.stop();
        let mut levels = manual_levels(self.opts.screen.levels, pct);
        if self.opts.quack_managed_character && self.desk.borrow().focus_mode.is_sleep() {
            levels = levels.min(self.opts.screen.night_levels);
        }
        if self.opts.demo.is_none() {
            super::backlight::set_screen_off(false);
            self.motion.borrow_mut().backlight.set(levels.active);
        }
        self.screen.set_brightness_hud(pct);
        self.refresh_control();
    }

    /// Registers a listener invoked whenever Night mode is manually toggled from the Control Tray.
    pub fn on_night_override_changed(&self, f: impl Fn(bool) + 'static) {
        *self.night_override_cb.borrow_mut() = Some(Box::new(f));
    }

    /// True when Night mode is currently active (scheduled or manually overridden).
    pub fn is_night_active(&self) -> bool {
        self.desk.borrow().night_now
    }

    /// The backlight towards `level`: a fade (backlight.rs, [`FADE`]), at once to and from 0.
    fn backlight_to(&self, level: u32) {
        let now = Instant::now();
        let current = self.motion.borrow().backlight.current();
        let target = self.fade.get().map_or(current, |f| Some(f.to));
        if target == Some(level) {
            return;
        }
        match current {
            Some(c) if c != 0 && level != 0 && self.backlight_known() => {
                let from = self.fade.get().map_or(c, |f| f.at(now).0);
                self.fade.set(Some(Fade {
                    from,
                    to: level,
                    start: now,
                }));
                if !self.fade_timer.running() {
                    let ui = self.this.borrow().clone();
                    self.fade_timer.start(
                        TimerMode::Repeated,
                        Duration::from_millis(40),
                        move || {
                            if let Some(ui) = ui.upgrade() {
                                ui.fade_step();
                            }
                        },
                    );
                }
            }
            _ => {
                self.fade.set(None);
                self.fade_timer.stop();
                self.motion.borrow_mut().backlight.set(level);
            }
        }
    }

    /// A real backlight (a fade on a missing one would only fill the log).
    fn backlight_known(&self) -> bool {
        !self.opts.screen.backlight.is_empty()
    }

    fn fade_step(&self) {
        let Some(f) = self.fade.get() else {
            self.fade_timer.stop();
            return;
        };
        let (level, done) = f.at(Instant::now());
        let mut m = self.motion.borrow_mut();
        m.backlight.set_quiet(level);
        drop(m);
        if done {
            // The end of the fade is the one logged.
            log::info!(event = "backlight", level = level as u64, from = f.from as u64; "backlight {level} (faded from {})", f.from);
        }
        if done {
            self.fade.set(None);
            self.fade_timer.stop();
        }
    }

    /// A new reading of the light sensor, if any (every 2 s): the levels follow it.
    fn feed_light(&self) {
        let Some((seq, lux)) = super::light::lux() else {
            return;
        };
        if seq == self.lux_seq.replace(seq) {
            return;
        }
        let changed = self.auto.borrow_mut().as_mut().and_then(|a| a.feed(lux));
        if let Some(l) = changed {
            log::info!(
                event = "auto_brightness", lux = lux as f64, idle = l.idle, active = l.active;
                "auto brightness: {lux:.1} lux → idle {}, active {}", l.idle, l.active
            );
            self.step();
        }
    }

    /// Puts `show` on the screen if it changed.
    fn present(&self, show: Show) {
        let t = Instant::now();
        let mut guard = self.motion.borrow_mut();
        let m = &mut *guard;
        if show == m.shown {
            return;
        }
        let Show::Frame { clip, index } = show else {
            m.shown = Show::Pose;
            self.screen.set_frame(Image::default());
            return;
        };
        let Some(character) = self.character.as_deref() else {
            return;
        };
        let Some(c) = m.clips.get(clip).cloned() else {
            return;
        };
        let new_clip = !matches!(m.shown, Show::Frame { clip: was, .. } if was == clip)
            || m.playhead.is_none();
        if new_clip {
            m.playhead = Some(Playhead::new(c.clone()));
            let (x, y, w, h) = self.frame_rect(character, &c.anim);
            self.screen.set_frame_rect(x, y, w, h);
        }
        m.shown = show;
        let p = m.playhead.as_mut().expect("set above");
        let changed = p.seek(index) || new_clip;
        if !changed {
            return;
        }
        // A new image per frame: the software renderer redraws only the frame's box; femtovg
        // uploads it as a new texture (measured on the device: the UI thread at 13.8 % of a core
        // while animating, against 12.6 % with a GL texture updated in place, which needs a
        // rendering notifier: see renderer.rs).
        let buf =
            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&p.pixels, c.width(), c.height());
        self.screen.set_frame(Image::from_rgba8(buf));
        m.presented += 1;
        m.present_time += t.elapsed();
    }

    /// True while an AirPlay mirroring video socket is active and needs frame polling.
    pub fn has_active_mirror(&self) -> bool {
        self.mirror.borrow().is_some()
    }

    /// True while startup animation loading or background clip decoding is still in progress.
    pub fn is_loading(&self) -> bool {
        let m = self.motion.borrow();
        m.loading_until.is_some() || m.incoming.is_some()
    }

    /// True while an HA QR link, HA setup step, or house confirmation/undo popup is active.
    pub fn has_pending_background_ui(&self) -> bool {
        self.link.borrow().is_some()
            || self.link_done.get().is_some()
            || self.ha_page.borrow().busy
            || {
                let h = self.house.borrow();
                h.popup() || h.ask.is_some()
            }
    }

    /// Frames presented and their CPU time since the last call (for the stats line).
    pub fn take_frame_stats(&self) -> (u64, Duration) {
        let mut m = self.motion.borrow_mut();
        let sw_frames = m.presented;
        let sw_cpu = m.present_time;
        m.presented = 0;
        m.present_time = Duration::ZERO;
        #[cfg(feature = "gpu")]
        {
            let (gpu_frames, gpu_cpu) =
                i_slint_backend_linuxkms::frame_stats::take_presented_stats();
            if gpu_frames > 0 {
                return (gpu_frames, gpu_cpu);
            }
        }
        (sw_frames, sw_cpu)
    }

    /// At exit: full brightness, so whatever uses the screen next is visible.
    pub fn on_exit(&self) {
        if self.opts.demo.is_none() {
            let level = self.opts.screen.levels.active;
            self.motion.borrow_mut().backlight.set(level);
        }
    }

    /// The backlight level written last (for the stats line and the tests).
    pub fn backlight_level(&self) -> Option<u32> {
        self.motion.borrow().backlight.current()
    }

    /// The animation's rect (pose pixels) on screen, scaled and placed like its pose.
    fn frame_rect(&self, character: &Character, a: &Animation) -> (f32, f32, f32, f32) {
        let state = match a.name.as_str() {
            // The night clips are aligned on idle too (they start or end there).
            "loading" | "wake" | "idle" | "fall_asleep" | "sleeping" | "wake_from_sleep" => {
                State::Idle
            }
            _ => view(self.view.get()).1,
        };
        let (_, crop) = character.pose(state);
        let scale = self.screen.get_character_height() / crop.height() as f32;
        let left = self.screen.get_character_cx() - crop.width() as f32 * scale / 2.0;
        let top = self.screen.get_character_top();
        let [x0, y0, x1, y1] = a.rect;
        (
            left + (x0 - crop.x0 as f32) * scale,
            top + (y0 - crop.y0 as f32) * scale,
            (x1 - x0) * scale,
            (y1 - y0) * scale,
        )
    }

    /// The card of the microphone's switch for [`MIC_CARD`], the screen woken.
    pub fn show_mic_switch(&self, on: bool) {
        self.wake(WakeSource::MicSwitch);
        let text = self
            .locale
            .borrow()
            .text(if on { "mic_hud_on" } else { "mic_hud_off" })
            .to_string();
        self.screen.set_mic_hud(true, on, &text);
        let ui = self.this.borrow().clone();
        self.mic_timer
            .start(TimerMode::SingleShot, MIC_CARD, move || {
                if let Some(ui) = ui.upgrade() {
                    ui.screen.set_mic_hud(false, on, "");
                }
            });
    }

    /// Applies a command of the core (ignored in demo mode, except screenshots).
    /// Takes the mirrored screen's waiting frames (every UI tick while a sender mirrors): the
    /// newest is shown; a new size (the sender rotated) lays the page out again.
    pub fn poll_mirror(&self) {
        let stuck = self
            .mirror
            .borrow()
            .as_ref()
            .is_some_and(|m| m.stuck(MIRROR_NO_FRAME) || m.frames_stalled(MIRROR_NO_FRAME));
        if stuck {
            log::warn!(event = "mirror", state = "stuck"; "mirroring: no frame in {} s, the session is closed (the sender can start again)", MIRROR_NO_FRAME.as_secs());
            let stale = self.mirror.borrow_mut().take();
            let seq = self.mirror_seq.replace(0);
            if let Some(mut m) = stale {
                m.disconnect("no frame");
            }
            if seq != 0 {
                let _ = self.core.send(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(seq)));
            }
            return;
        }
        let frame = self.mirror.borrow_mut().as_mut().and_then(|m| m.poll());
        let Some((img, w, h)) = frame else { return };
        #[cfg(feature = "qa")]
        crate::quack_qa::inc_mirror_frames();
        let info = self.desk.borrow().mirror.clone();
        if let Some(i) = info.filter(|i| (i.width, i.height) != (w, h)) {
            self.set_mirror(Some(MirrorInfo {
                width: w,
                height: h,
                ..i
            }));
        }
        self.screen.set_mirror_frame(img);
    }

    fn configured_spoken_languages(&self) -> Vec<String> {
        let langs = self.spoken_languages.borrow();
        if !langs.is_empty() {
            return langs.clone();
        }
        let code = self.locale.borrow().code.trim().to_string();
        let mut fallback = vec!["en".to_string(), "he".to_string(), "ru".to_string()];
        if !code.is_empty() && !fallback.iter().any(|l| l.eq_ignore_ascii_case(&code)) {
            fallback.push(code);
        }
        fallback
    }

    fn project_dialogue(&self) {
        let desk = self.desk.borrow();
        let (heard, answer) = desk.dialogue.caption();
        self.screen.set_heard(heard);
        self.screen.set_answer(answer);
        self.screen.set_dialogue_thread(&desk.dialogue.rows());
    }

    fn close_dialogue_thread(&self) {
        self.screen.set_voice_keep_reading(false);
        self.screen.set_voice_thread_open(false);
    }

    fn clear_dialogue(&self) {
        let mut desk = self.desk.borrow_mut();
        let spoken_languages = std::mem::take(&mut desk.dialogue.spoken_languages);
        desk.dialogue = LiveDialogue {
            spoken_languages,
            ..LiveDialogue::default()
        };
        drop(desk);
        self.close_dialogue_thread();
        self.project_dialogue();
    }

    pub fn apply(&self, cmd: UiCommand) {
        if self.opts.demo.is_some() && !matches!(cmd, UiCommand::Screenshot(_)) {
            return;
        }
        match cmd {
            UiCommand::View(p) => self.show(p),
            UiCommand::FalseWakeShown(shown) => self.screen.set_false_wake_shown(shown),
            UiCommand::QuackRestartRequested => self.screen.request_quack_restart(),
            UiCommand::Dialogue { session_id, update } => {
                let started = update == DialogueUpdate::Start;
                let reset_thread = started || update == DialogueUpdate::ForgetThread;
                let (save_shared_history, exchange_id) = match &update {
                    DialogueUpdate::Complete {
                        save_shared_history,
                        exchange_id,
                        ..
                    } => (*save_shared_history, *exchange_id),
                    _ => (false, None),
                };
                let spoken_languages = started.then(|| self.configured_spoken_languages());
                let mut desk = self.desk.borrow_mut();
                if !started && desk.dialogue.session_id != Some(session_id) {
                    return;
                }
                if let Some(langs) = spoken_languages {
                    desk.dialogue.set_spoken_languages(langs);
                }
                let finalized = desk.dialogue.update(session_id, update);
                drop(desk);
                if reset_thread {
                    self.close_dialogue_thread();
                }
                if save_shared_history && let Some((heard, answer)) = finalized {
                    self.history.borrow_mut().push_with_id(
                        now_unix() as i64,
                        BRAIN,
                        &heard,
                        &answer,
                        exchange_id,
                    );
                    self.refresh_chat();
                }
                self.project_dialogue();
            }
            UiCommand::Timers(rows) => {
                self.desk.borrow_mut().timers = rows;
                self.refresh_home();
                self.refresh_timers();
            }
            UiCommand::Alarms(list) => {
                self.desk.borrow_mut().alarms = list;
                self.refresh_timers();
            }
            UiCommand::Messages(rows) => {
                self.desk.borrow_mut().ringing = rows;
                self.refresh_ringing();
            }
            UiCommand::Wave(bars) => {
                if !self.screen.get_still() && !self.screen.screensaver_night() {
                    self.screen.set_wave(&bars);
                }
            }
            UiCommand::Volume {
                percent,
                muted,
                reveal,
            } => {
                self.volume_hud_level.set(percent);
                self.volume_hud_muted.set(muted);
                if percent > 0 {
                    self.last_nonzero_volume.set(percent);
                }
                self.screen.set_volume_level(percent);
                self.screen.set_volume_hud(percent, muted);
                if reveal && !self.screen.get_control_open() && !self.screen.get_control_dragging() {
                    self.show_volume();
                }
            }
            UiCommand::AlarmVolume(percent) => {
                self.screen.set_alarm_volume(percent);
            }
            UiCommand::Brightness { percent, reveal } => {
                self.set_brightness_immediate(percent);
                if reveal && !self.screen.get_control_open() && !self.screen.get_control_dragging() {
                    self.show_brightness();
                }
            }
            UiCommand::QuackFocus(mode) => {
                let mut desk = self.desk.borrow_mut();
                desk.focus_mode = mode;
                desk.night_override = Some(mode.is_sleep());
                drop(desk);
                if mode.is_sleep() {
                    self.motion.borrow_mut().awake.clear_awake();
                    self.screen.set_control_open(false);
                }
                self.screen.set_dnd(mode.is_quiet(), super::focus_line(mode));
                self.update_night(Instant::now());
                self.refresh_control();
                self.step();
            }
            UiCommand::QuackWakePhrase(phrase) => {
                let clean = phrase.trim().to_string();
                let next = (!clean.is_empty()).then_some(clean);
                self.desk.borrow_mut().wake_phrase = next.clone();
                let display_name = self.display_name();
                let loc = self.locale.borrow();
                set_body_text_with_wake(
                    &self.screen,
                    &loc,
                    display_name,
                    next.as_deref(),
                );
                drop(loc);
                if let Some(ref w) = next {
                    self.screen.set_phrase_idle(&format!("Say \"{w}\""));
                }
                self.step();
            }
            UiCommand::PackReady(announcement) => self.screen.show_pack_ready(&announcement),
            UiCommand::DoNotDisturb(until) => {
                if !self.opts.quack_managed_character {
                    self.set_dnd(until);
                }
            }
            UiCommand::StopWordEnabled(on) => {
                self.screen.set_stop_word_enabled(on);
            }
            UiCommand::MirrorTransport(transport) => self.screen.set_mirror_transport(transport),
            UiCommand::MirrorAspect(a) => {
                self.mirror_aspect.set(Some(a));
                let mut mirror = self.mirror.borrow_mut();
                if let Some(m) = mirror.as_mut() {
                    m.set_aspect(a);
                }
            }
            UiCommand::MirrorVideo(m) => {
                #[cfg(feature = "qa")]
                crate::quack_qa::reset_mirror_frames();
                match m {
                    // The page opens on its "arriving" line; the first frame gives its size.
                    Some((source, path, seq)) => {
                        let mut m = super::mirror_video::Mirror::new(path);
                        if let Some(a) = self.mirror_aspect.get() {
                            m.set_aspect(a);
                        }
                        *self.mirror.borrow_mut() = Some(m);
                        self.mirror_seq.set(seq);
                        self.screen.set_mirror_frame(Image::default());
                        self.set_mirror(Some(MirrorInfo {
                            source,
                            width: 0,
                            height: 0,
                        }));
                    }
                    None => {
                        let prev = self.mirror.borrow_mut().take();
                        self.mirror_seq.set(0);
                        if let Some(mut m) = prev {
                            m.disconnect("mirroring over");
                        }
                        self.set_mirror(None);
                    }
                }
            }
            UiCommand::Music(n) => {
                let path = n.as_ref().and_then(|n| n.cover.as_deref());
                let cover = if self.opts.quack_managed_character {
                    None
                } else {
                    path.and_then(load_cover)
                };
                // A sender with no track information (a Mac's system sound): a title anyway.
                let untitled = self.locale.borrow().text("music_untitled").to_string();
                {
                    let mut d = self.desk.borrow_mut();
                    d.music_paused = n.as_ref().is_some_and(|n| !n.playing);
                    d.music = n
                        .as_ref()
                        .filter(|n| n.is_audio_session())
                        .map(|n| MusicView {
                        title: if n.title.is_empty() {
                            untitled.clone()
                        } else {
                            n.title.clone()
                        },
                        artist: n.artist.clone(),
                        album: n.album.clone(),
                        source: if n.source.is_empty() {
                            "AirPlay".into()
                        } else {
                            format!("AirPlay · {}", n.source)
                        },
                    });
                }
                if !self.opts.quack_managed_character {
                    let paused = self.desk.borrow().music_paused;
                    self.show_music();
                    self.screen.set_music_layout(2);
                    self.screen.set_music_cover(cover, paused);
                }
                self.refresh_home();
            }
            UiCommand::MusicSpectrum(b, p) => self.screen.set_music_spectrum(&b, &p),
            UiCommand::Mirror(m) => self.set_mirror(m),
            UiCommand::Control {
                airplay,
                mic_on,
                mic_switch_off,
            } => {
                {
                    let mut d = self.desk.borrow_mut();
                    d.control_airplay = airplay;
                    d.mic_on = mic_on;
                    d.mic_switch_off = mic_switch_off;
                }
                let line = self.locale.borrow().text("mic_off_line").to_string();
                self.screen.set_mic_off(!mic_on, &line);
                self.refresh_control();
            }
            UiCommand::MicSwitch(on) => self.show_mic_switch(on),
            UiCommand::ClockStandby(active) => self.screen.set_clock_standby(active),
            UiCommand::Screenshot(path) => {
                if let Err(e) = save_png(&self.screen, &path) {
                    log::warn!("screenshot: {e}");
                }
            }
        }
    }

    /// A screen-mirroring session started, changed size or ended (UiCommand::Mirror): the page
    /// opens over what was on screen (Home Assistant's view and the control center close), and
    /// closes back to it at the end; while the user is home a card brings it back.
    fn set_mirror(&self, m: Option<MirrorInfo>) {
        let page = self.screen.get_page();
        let was = self.desk.borrow().mirror.is_some();
        let back = self.desk.borrow().mirror_back.clone();
        let next = super::mirror::page_on_change(was, m.as_ref(), &page, &back);
        match &m {
            Some(i) => {
                log::info!(event = "mirror"; "mirroring {} {}x{}", i.source, i.width, i.height);
                if !was {
                    self.desk.borrow_mut().mirror_back = super::mirror::back_page(&page);
                    self.screen.set_control_open(false);
                    super::webview::request_close_youtube();
                    if super::webview::visible() {
                        super::webview::request_home();
                    }
                    // The user is looking at the phone's picture: bright at once.
                    self.wake(WakeSource::Setup);
                    self.poke_mirror();
                }
                self.screen.set_mirror(true, &i.source, i.width, i.height);
            }
            None => {
                if was {
                    log::info!(event = "mirror"; "mirroring over");
                }
                self.screen.set_mirror_transport(None);
                self.screen.set_mirror(false, "", 0, 0);
                // The last picture goes: the next session starts on its own "waiting" line.
                self.screen.set_mirror_frame(Image::default());
            }
        }
        self.desk.borrow_mut().mirror = m;
        if !self.opts.quack_managed_character {
            self.show_music();
        }
        if let Some(p) = next {
            self.screen.set_page(&p);
        }
        self.refresh_home();
        self.step();
    }

    /// The music strip: AirPlay music, not the sound of a mirrored screen.
    fn show_music(&self) {
        let d = self.desk.borrow();
        self.screen
            .set_music(d.music.as_ref().filter(|_| d.mirror.is_none()));
    }

    fn video_keeps_awake(&self) -> bool {
        // A covered video page must not reawaken a manually slept board.
        if self.screen.canvas_stay_on() {
            return false;
        }
        matches!(self.screen.get_page().as_str(), "cameras" | "youtube" | "quack-youtube")
            || super::webview::youtube_visible()
            || self.mirror_shown()
    }

    /// The mirrored screen is the page on screen (it keeps the backlight up, like "Casa").
    fn mirror_shown(&self) -> bool {
        self.desk.borrow().mirror.is_some() && self.screen.get_page() == super::mirror::PAGE
    }

    /// The weather from Home Assistant (`None`: no real data, it goes away). Ignored in demo
    /// mode (`--state`: the sample).
    pub fn set_weather(&self, w: Option<Weather>) {
        if self.opts.demo.is_some() {
            return;
        }
        *self.weather.borrow_mut() = w;
        self.render_weather();
    }

    fn render_weather(&self) {
        if self.opts.demo.is_some() {
            return;
        }
        let w = self.weather.borrow();
        let sample = Weather::sample();
        let shown = w.as_ref().or(self.opts.sample_weather.then_some(&sample));
        let l = self.locale.borrow();
        let text = shown.map(|w| (w.condition.clone(), super::weather::text(w, &l)));
        self.screen.set_weather(
            text.as_ref()
                .map(|(c, t)| (c.as_str(), t.condition.as_str(), t.rounded.as_str())),
        );
    }

    /// Clock and date (every second; only a change redraws); the backlight when nothing moves;
    /// the night; a page left alone; the ringing time; the undo chip.
    pub fn tick_clock(&self) {
        if self.opts.demo.is_some() {
            return;
        }
        self.feed_light();
        let now = Instant::now();
        if self.desk.borrow_mut().ha_cards.expire(now) {
            self.refresh_home();
        }
        if self.update_night(now) {
            self.show(self.view.get());
        } else if !self.frame_timer.running() {
            self.step();
        }
        let (wday, day, month, hour, minute) = local_now();
        let clock = format!("{hour:02}:{minute:02}");
        if self.screen.get_clock() != clock {
            self.screen.set_clock(&clock);
            self.night_sheets();
            if self.motion.borrow().loading_until.is_none() && !self.trimmed.replace(true) {
                give_back_memory();
            }
            self.screen
                .set_date(&self.locale.borrow().date(wday, day as u32, month));
            self.refresh_night_line();
        }
        // A page left alone goes home (not the setup page, not with a question open, not the
        // music page while music is actively playing: it is what the screen is for then).
        let page = self.screen.get_page();
        let touched = self.desk.borrow().touched;
        let music_playing = self.screen.get_music_active() && !self.screen.get_music_paused();
        if page != "home"
            && !self.video_keeps_awake()
            && !(self.screen.canvas_stay_on() && !self.is_night_active())
            && !(matches!(page.as_str(), "music" | "airplay") && music_playing)
            && page != "setup"
            && page != super::mirror::PAGE
            && !self.screen.get_quack_screensaver_setup_open()
            && self.screen.get_dialog().is_empty()
            && touched.is_none_or(|t| now.duration_since(t) >= PAGE_IDLE)
        {
            self.screen.set_page("home");
        }
        if self.view.get() == Phase::Ringing {
            self.refresh_ringing();
        }
        // The full-screen reminder until OK: it sounds again every NOTICE_AGAIN (not at night,
        // not over a conversation), bright for a while each time.
        let again = {
            let mut d = self.desk.borrow_mut();
            let night = d.night_now;
            match d.notice.as_mut() {
                Some(n)
                    if !night
                        && now.duration_since(n.sounded)
                            >= if now.duration_since(n.since) < NOTICE_AGAIN_FOR {
                                NOTICE_AGAIN
                            } else {
                                NOTICE_AGAIN_LATER
                            } =>
                {
                    n.sounded = now;
                    Some(now.duration_since(n.since))
                }
                _ => None,
            }
        };
        if let Some(age) = again
            && !self.view.get().in_conversation()
        {
            log::info!(event = "reminder_notice"; "reminder: sounding again after {} s", age.as_secs());
            self.wake(WakeSource::Conversation);
            self.send(UiEvent::Reminder);
        }
        let bright = self
            .desk
            .borrow()
            .notice
            .as_ref()
            .is_some_and(|n| now.duration_since(n.sounded) < NOTICE_BRIGHT);
        if bright {
            self.motion.borrow_mut().awake.wake(now);
        }
    }
}

#[cfg(all(test, feature = "fbdev"))]
mod wake_backlight_tests {
    use super::*;

    #[test]
    fn passive_listening_wake_in_low_lux_uses_ambient_active_not_4095() {
        let dir = std::env::temp_dir().join(format!(
            "quack-gentle-wake-bl-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bl_path = dir.join("brightness");
        std::fs::write(&bl_path, "600").unwrap();
        std::fs::write(dir.join("max_brightness"), "4095").unwrap();

        let prepared = super::super::renderer::prepare_fb(
            super::super::renderer::Kind::Headless,
            Path::new(""),
            0,
        )
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let curve = Curve {
            dark: (0.2, Levels { idle: 40, active: 400 }),
            room: (20.0, Levels { idle: 600, active: 2200 }),
            bright: (100.0, Levels { idle: 1200, active: 4095 }),
        };
        let opts = UiOptions {
            locales: locale::repo_locales(),
            language: "en".into(),
            sample_weather: false,
            demo: None,
            screen: ScreenOptions {
                backlight: dir.display().to_string(),
                auto: Some(curve),
                animations: false,
                ..Default::default()
            },
            state_dir: Some(dir.clone()),
            ha_linked: false,
            ha_host: None,
            setup_at_start: false,
            first_start: crate::settings::FirstStart {
                language: false,
                home_assistant: false,
            },
            link: None,
            quack_managed_character: true,
        };
        let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
        // Feed a 0.2 lux dark/morning room reading -> ambient idle 40, active 400.
        let ambient = ui
            .auto
            .borrow_mut()
            .as_mut()
            .unwrap()
            .feed(0.2)
            .expect("first lux sample updates ambient curve");
        assert_eq!(ambient, Levels { idle: 40, active: 400 });

        // Even if a stale manual 100% brightness was previously set while not awake, a passive
        // wake into `Phase::Listening` must target ambient `active` (400), NOT blinding 4095!
        ui.desk.borrow_mut().brightness_manual = Some(100);
        ui.motion.borrow_mut().awake.clear_awake();
        ui.show(Phase::Listening);
        let fade_target = ui
            .fade
            .get()
            .map(|f| f.to)
            .or_else(|| ui.backlight_level());
        assert_eq!(
            fade_target,
            Some(400),
            "passive wake into Listening in 0.2 lux room must target 400, not 4095"
        );

        drop(ui);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_mirror_watchdog_emits_versioned_mirror_stop_if_seq_and_preserves_replacement() {
        let dir = std::env::temp_dir().join(format!(
            "quack-mirror-watchdog-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bl_path = dir.join("brightness");
        std::fs::write(&bl_path, "600").unwrap();
        std::fs::write(dir.join("max_brightness"), "4095").unwrap();

        let prepared = super::super::renderer::prepare_fb(
            super::super::renderer::Kind::Headless,
            Path::new(""),
            0,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let opts = UiOptions {
            locales: locale::repo_locales(),
            language: "en".into(),
            sample_weather: false,
            demo: None,
            screen: ScreenOptions {
                backlight: dir.display().to_string(),
                auto: None,
                animations: false,
                ..Default::default()
            },
            state_dir: Some(dir.clone()),
            ha_linked: false,
            ha_host: None,
            setup_at_start: false,
            first_start: crate::settings::FirstStart {
                language: false,
                home_assistant: false,
            },
            link: None,
            quack_managed_character: true,
        };
        let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();

        ui.apply(UiCommand::MirrorVideo(Some((
            "iPhone".into(),
            dir.join("mirror-a.sock"),
            11,
        ))));
        assert_eq!(ui.mirror_seq.get(), 11);
        ui.mirror.borrow_mut().as_mut().unwrap().force_stuck_for_test();
        ui.poll_mirror();

        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(events.as_slice(), [CoreEvent::Ui(UiEvent::MirrorStopIfSeq(11))]),
            "poll_mirror watchdog must emit only MirrorStopIfSeq(11) (count={})",
            events.len()
        );
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(UiEvent::MirrorStop))),
            "poll_mirror watchdog must never emit bare MirrorStop"
        );
        assert_eq!(ui.mirror_seq.get(), 0);
        assert!(ui.mirror.borrow().is_none());

        // Second tick must emit nothing.
        ui.poll_mirror();
        assert_eq!(rx.try_iter().count(), 0);

        // Replacement mirror binds new seq=12 and clearing resets to 0.
        ui.apply(UiCommand::MirrorVideo(Some((
            "iPad".into(),
            dir.join("mirror-b.sock"),
            12,
        ))));
        assert_eq!(ui.mirror_seq.get(), 12);
        ui.apply(UiCommand::MirrorVideo(None));
        assert_eq!(ui.mirror_seq.get(), 0);

        drop(ui);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn take_frame_stats_tracks_gpu_presented_frames_and_resets_delta() {
        let prepared = super::super::renderer::prepare_fb(
            super::super::renderer::Kind::Headless,
            Path::new(""),
            0,
        )
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let opts = UiOptions {
            locales: locale::repo_locales(),
            language: "en".into(),
            sample_weather: false,
            demo: None,
            screen: ScreenOptions {
                animations: false,
                ..Default::default()
            },
            state_dir: None,
            ha_linked: false,
            ha_host: None,
            setup_at_start: false,
            first_start: crate::settings::FirstStart {
                language: false,
                home_assistant: false,
            },
            link: None,
            quack_managed_character: true,
        };
        let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
        // Drain any residual counters from earlier tests.
        let _ = ui.take_frame_stats();

        i_slint_backend_linuxkms::frame_stats::record_presented_cpu_ns(3_500_000);
        i_slint_backend_linuxkms::frame_stats::record_presented_cpu_ns(2_500_000);
        let (frames, cpu) = ui.take_frame_stats();
        assert_eq!(frames, 2, "GPU presented frames must be reported by take_frame_stats");
        assert_eq!(
            cpu,
            Duration::from_nanos(6_000_000),
            "GPU render thread CPU duration must be reported by take_frame_stats"
        );
        assert_eq!(
            ui.take_frame_stats(),
            (0, Duration::ZERO),
            "second take_frame_stats call must reset delta to zero"
        );
    }

    #[test]
    fn take_frame_stats_preserves_legacy_software_frame_counts() {
        let prepared = super::super::renderer::prepare_fb(
            super::super::renderer::Kind::Headless,
            Path::new(""),
            0,
        )
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let opts = UiOptions {
            locales: locale::repo_locales(),
            language: "en".into(),
            sample_weather: false,
            demo: None,
            screen: ScreenOptions {
                animations: false,
                ..Default::default()
            },
            state_dir: None,
            ha_linked: false,
            ha_host: None,
            setup_at_start: false,
            first_start: crate::settings::FirstStart {
                language: false,
                home_assistant: false,
            },
            link: None,
            quack_managed_character: true,
        };
        let ui = Ui::new(prepared.screen, None, opts, tx).unwrap();
        let _ = ui.take_frame_stats();
        {
            let mut m = ui.motion.borrow_mut();
            m.presented = 3;
            m.present_time = Duration::from_millis(12);
        }
        assert_eq!(ui.take_frame_stats(), (3, Duration::from_millis(12)));
        assert_eq!(ui.take_frame_stats(), (0, Duration::ZERO));
    }
}
