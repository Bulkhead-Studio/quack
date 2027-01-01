// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The companion screen: crates/spike-ui/ui/companion.slint compiled once by build.rs, with
//! fonts and icons embedded as files, for both renderers (`gpu` is the same module as `sw`).
//! [`Screen`] is what the body uses of the generated `CompanionWindow`; every other piece of UI
//! code is generic over it.

pub mod anim;
pub mod auto_presence;
pub mod backlight;
pub mod bidi;
pub mod camera;
pub mod cards;
pub mod character_switch;
pub mod control;
pub mod house;
pub mod keycombo;
pub mod light;
pub mod mirror;
pub mod mirror_video;
pub mod orientation;
pub mod platform_fb;
pub mod renderer;
pub mod screen;
mod screensaver_types;
pub mod sensors;
pub use screensaver_types::{NeighborDir, ScreensaverAlbumView, ScreensaverSlideSlotView};
pub mod sounds_bench;
pub mod touch;
pub mod weather;
pub mod webview;

use slint::{Color, ComponentHandle, Image, Model, ModelRc, VecModel};

pub use quack_ui as sw;

/// The GPU path uses the same generated code (femtovg reads the embedded fonts and icons).
#[cfg(feature = "gpu")]
pub mod gpu {
    pub use super::sw::*;
}

/// A card of the home's middle band (cards.rs picks them).
#[derive(Debug, Clone, PartialEq)]
pub struct CardView {
    /// "status", "reminder" (due, with OK), "timer", "more", "alarm", "upcoming" (the next
    /// reminder), "shopping", "music", "answer".
    pub kind: &'static str,
    pub title: String,
    pub text: String,
    pub left: String,
    pub remaining: f32,
    pub paused: bool,
}

/// A timer of the timers page.
#[derive(Debug, Clone, PartialEq)]
pub struct TimerLineView {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub left: String,
    pub remaining: f32,
    pub paused: bool,
}

/// An alarm of the timers page.
#[derive(Debug, Clone, PartialEq)]
pub struct AlarmLineView {
    pub id: u32,
    pub time: String,
    pub days: String,
    pub on: bool,
}

/// The values of the settings page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingsView {
    pub brains: String,
    pub ha_status: String,
    pub version: String,
    pub screen_status: String,
    pub save_chat: bool,
    pub night_on: bool,
    pub night_start: u32,
    pub night_end: u32,
}



/// A check of Settings → Home Assistant, in the screen's words.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HaLine {
    pub id: String,
    pub label: String,
    pub detail: String,
    /// 0 ok, 1 warn, 2 bad, 3 skipped, 4 not checked.
    pub level: i32,
    pub repair: bool,
}


/// What Settings → Home Assistant shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HaPageView {
    pub rows: Vec<HaLine>,
    /// The line over the rows ("" = the introduction).
    pub status: String,
    pub busy: bool,
    pub configured: bool,
    /// Ended well after the user asked: "All set" and an OK.
    pub done: bool,
    /// What the setup is doing right now (the pop-up while busy; "" = "a few seconds").
    pub step: String,
    /// The working pop-up is up: a run the user asked for.
    pub popup: bool,
}

/// What plays (AirPlay later; nothing yet).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicView {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub source: String,
}

/// Framing uses the same source coordinates for the thumbnail and its high-resolution upgrade.
#[derive(Debug, Clone)]
pub struct SoundPackTileView {
    pub focal: [f32; 2],
    pub portrait_mode: String,
    pub category: String,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumb: Image,
    pub pinned: bool,
    pub generated: bool,
    pub generating: bool,
    pub stage: String,
    pub progress: f32,
    pub just_settled: bool,
}

impl SoundPackTileView {
    fn framing(&self) -> sw::SoundPackFraming {
        sw::SoundPackFraming {
            id: self.id.as_str().into(),
            focal_x: self.focal[0],
            focal_y: self.focal[1],
            portrait_mode: self.portrait_mode.as_str().into(),
            category: self.category.as_str().into(),
        }
    }
}

impl Default for SoundPackTileView {
    fn default() -> Self {
        Self {
            focal: quack_agent::state::DEFAULT_SOUND_FOCAL,
            portrait_mode: quack_agent::state::default_portrait_mode(),
            category: String::new(),
            id: String::new(),
            title: String::new(),
            subtitle: String::new(),
            thumb: Image::default(),
            pinned: false,
            generated: false,
            generating: false,
            stage: String::new(),
            progress: 0.0,
            just_settled: false,
        }
    }
}

/// One background creation/generation task row shown on Clock cards and in the Jobs sheet.
#[derive(Debug, Clone, PartialEq)]
pub struct JobCardView {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub status: String,
    pub stage: String,
    pub progress: f32,
    pub action_label: String,
    pub error: String,
}

/// One favorite smart-home device tile on the v0 Home App (`page == "home-app"`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeTileView {
    pub id: String,
    pub name: String,
    pub room: String,
    pub kind: String,
    pub tone: String,
    pub on: bool,
    pub detail: String,
    pub level: i32,
    pub available: bool,
    pub has_controls: bool,
}

/// Active domain control sheet state on the v0 Home App (`MintControlSheet`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeControlSheetView {
    pub open: bool,
    pub id: String,
    pub name: String,
    pub room: String,
    pub kind: String,
    pub on: bool,
    pub available: bool,
    pub hvac_mode: String,
    pub hvac_action: String,
    pub current_temp: String,
    pub target_temp: f32,
    pub min_temp: f32,
    pub max_temp: f32,
    pub temp_step: f32,
    pub fan_mode: String,
    pub swing_mode: String,
    pub level: i32,
    pub supports_color_temp: bool,
    pub color_temp_kelvin: i32,
    pub min_kelvin: i32,
    pub max_kelvin: i32,
    pub supports_rgb: bool,
    pub active_rgb: Option<[u8; 3]>,
    pub supports_position: bool,
    pub percentage_step: i32,
    pub hvac_modes: Vec<String>,
    pub fan_modes: Vec<String>,
    pub swing_modes: Vec<String>,
}

#[derive(Clone)]
pub struct FamilySpriteView {
    pub id: String,
    pub name: String,
    pub image: Image,
    pub slot: crate::presence::GatheringSlot,
    pub leaving: bool,
}

/// One quick scene pill on the v0 Home App.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeSceneView {
    pub active: bool,
    pub id: String,
    pub name: String,
    /// Semantic icon key (`"moon" | "sun" | "bulb" | "climate" | "blinds" | "clock" | "music" | "tv" | "plug" | "sparkle"`).
    pub icon_kind: String,
}

/// One 16:9 browse card on the v0 YouTube App (`page == "youtube"`).
#[derive(Debug, Clone, Default)]
pub struct YouTubeVideoView {
    pub category: String,
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration: String,
    pub thumb: Image,
}

pub(crate) fn focus_line(mode: quack_agent::state::FocusMode) -> &'static str {
    use quack_agent::state::FocusMode;
    match mode {
        FocusMode::Off => "",
        FocusMode::DoNotDisturb => "Focus · Do Not Disturb",
        FocusMode::Sleep => "Focus · Sleep",
    }
}

/// Snapshot of the v0 Quack Settings page (`page == "quack-settings"`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuackSettingsView {
    pub clock_face: String,
    pub apps_layout: String,
    pub speech_pace: String,
    pub volume: i32,
    pub brightness: i32,
    pub focus_mode: quack_agent::state::FocusMode,
    pub focus_subtitle: String,
    pub wake_word_label: String,
    pub wake_word_subtitle: String,
    pub wake_word_switchable: bool,
    pub orientation_mode: quack_agent::state::OrientationMode,
    pub orientation_sensor_available: bool,
    pub ha_status: String,
    pub calendar_status: String,
    pub airplay_status: String,
    pub api_usage_summary: String,
    pub api_usage_has_budget: bool,
    pub api_usage_budget_progress: f32,
    pub api_usage_over_budget: bool,
    pub revision: i32,
    pub can_undo: bool,
}

/// Snapshot of Auto Presence Sensing UI & setup sheet state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuackAutoPresenceView {
    pub near: bool,
    pub zone: String,
    pub auto_wake: bool,
    pub dark_sleep: bool,
    pub wave_gestures: bool,
    pub ultrasonic: bool,
    pub ultrasonic_pet_pause: bool,
    pub empty_sleep_secs: i32,
    pub sensor_status: String,
}

/// One hourly forecast slot on the Apple Weather-grade `QuackWeatherApp` page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuackWeatherHourView {
    pub detail: String,
    pub time: String,
    pub kind: String,
    pub temp: String,
    pub precip: String,
}

/// One daily forecast row on `QuackWeatherApp` with normalized 7-day range-bar fractions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuackWeatherDayView {
    pub sunlight: String,
    pub condition: String,
    pub rain: String,
    pub date: String,
    pub day: String,
    pub kind: String,
    pub precip: String,
    pub low: String,
    pub high: String,
    pub low_frac: f32,
    pub high_frac: f32,
    pub show_current_dot: bool,
    pub current_frac: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuackWeatherDayReadingsView {
    pub date: String,
    pub hours: Vec<QuackWeatherHourView>,
    pub sunlight: String,
    pub wind: String,
    pub uv: String,
    pub feels: String,
    pub cue: String,
}

/// Full projected view state for `QuackWeatherApp` (`page == "weather"`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuackWeatherView {
    pub day_readings: Vec<QuackWeatherDayReadingsView>,
    pub ready: bool,
    pub ambient_moment: bool,
    pub location: String,
    pub condition_kind: String,
    pub condition_label: String,
    pub is_day: bool,
    pub temperature: String,
    pub high_low: String,
    pub summary: String,
    pub feels_like: String,
    pub humidity: String,
    pub wind: String,
    pub uv_sun: String,
    pub ambient_hint: String,
    pub hourly: Vec<QuackWeatherHourView>,
    pub daily: Vec<QuackWeatherDayView>,
}

/// One wake-word card on Settings → Wake Words (`page == "wake-words"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WakeWordItemView {
    pub id: String,
    pub phrase: String,
    pub subtitle: String,
    pub active: bool,
    pub user_recorded: bool,
    pub can_add_voice: bool,
    pub read_only: bool,
}

/// One localized 1-tap preset chip in Step 1 of the Wake Word enrollment overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WakePresetItemView {
    pub language_code: String,
    pub language_label: String,
    pub phrase: String,
}

/// Full snapshot of Settings → Wake Words (`page == "wake-words"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeWordsPageView {
    pub items: Vec<WakeWordItemView>,
    pub active_count: i32,
    pub max_active: i32,
    pub sensitivity: String,
    pub wake_chime: bool,
    pub thinking_chime: bool,
    pub conversation_end_chime: bool,
    pub toast: String,
}

impl Default for WakeWordsPageView {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            active_count: 0,
            max_active: 4,
            sensitivity: "normal".into(),
            wake_chime: true,
            thinking_chime: true,
            conversation_end_chime: false,
            toast: String::new(),
        }
    }
}

/// Full snapshot of the 3-tap guided on-device Wake Word enrollment overlay.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WakeEnrollView {
    pub open: bool,
    pub step: i32,
    pub phase: String,
    pub phrase: String,
    pub status_title: String,
    pub feedback: String,
    pub feedback_error: bool,
    pub takes_done: i32,
    pub takes_total: i32,
    pub voice_clusters: i32,
    pub can_add_voice: bool,
    pub test_hits: i32,
    pub heard_flash: bool,
    pub can_save: bool,
    pub selected_preset: i32,
    pub custom_selected: bool,
    pub presets: Vec<WakePresetItemView>,
    pub wave: Vec<f32>,
}

/// One Pack card in the Play Library (`QuackPlayLibrary`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CanvasLibraryCardView {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub tier: String,
    pub badge: String,
    pub pinned: bool,
    pub builtin: bool,
}

/// One interactive option/card item on `QuackCanvasStage`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CanvasOptionItemView {
    pub id: String,
    pub label: String,
    pub sublabel: String,
    pub art_key: String,
    pub scaled: bool,
    pub selected: bool,
    pub state: String,
}

/// User-facing document state shared by the native stage and its Home resume action.
#[derive(Debug, Clone, Default)]
pub struct BoardView {
    pub rows: Vec<CanvasOptionItemView>,
    pub lang: String,
    pub section: String,
    pub detail: String,
    pub next: String,
    pub timer: String,
    pub timer_command: String,
    pub checklist: String,
    pub scale: String,
    pub units: String,
    pub stay_on: bool,
    pub parked: bool,
    pub loading: bool,
}

/// Snapshot of the active Interactive Canvas Stage (`QuackCanvasStage`).
#[derive(Debug, Clone, Default)]
pub struct CanvasStageView {
    pub active: bool,
    pub title: String,
    pub subtitle: String,
    pub tier: String,
    pub template_kind: String,
    pub prompt: String,
    pub story_body: String,
    pub feedback: String,
    pub hint_text: String,
    pub hint_shown: bool,
    pub has_audio: bool,
    pub audio_quiz: bool,
    pub clue_playing: bool,
    pub revealing: bool,
    pub score: i32,
    pub round_index: i32,
    pub total_rounds: i32,
    pub completed: bool,
    pub pinned: bool,
    pub rtl: bool,
    pub has_wpe_frame: bool,
    pub wpe_frame: Image,
    pub story_illustration: Image,
    pub story_scene: String,
    pub option_art: Vec<Image>,
    pub options: Vec<CanvasOptionItemView>,
    pub board: BoardView,
}

/// Sample the already decoded cover on track changes. Group saturated pixels by
/// their two strongest channels so a small contrasting detail cannot turn the
/// backdrop gray. Limit the brightest channel to keep light type readable.
fn artwork_tint(cover: &Image) -> Color {
    let fallback = Color::from_rgb_u8(19, 75, 88);
    let Some(buf) = cover.to_rgba8() else { return fallback; };
    let (w, h) = (buf.width() as usize, buf.height() as usize);
    let mut groups = [[0_u32; 4]; 6];
    for y in (0..h).step_by(h.div_ceil(24).max(1)) {
        for x in (0..w).step_by(w.div_ceil(24).max(1)) {
            let p = buf.as_slice()[y * w + x];
            if p.a < 128 {
                continue;
            }
            let hi = p.r.max(p.g).max(p.b);
            let lo = p.r.min(p.g).min(p.b);
            if hi < 32 || hi - lo < 18 {
                continue;
            }
            let group = if p.r == hi {
                usize::from(p.g < p.b)
            } else if p.g == hi {
                2 + usize::from(p.r < p.b)
            } else {
                4 + usize::from(p.r < p.g)
            };
            let weight = u32::from(hi - lo);
            let sums = &mut groups[group];
            sums[0] += u32::from(p.r) * weight;
            sums[1] += u32::from(p.g) * weight;
            sums[2] += u32::from(p.b) * weight;
            sums[3] += weight;
        }
    }
    let [r, g, b, mass] = groups.into_iter().max_by_key(|s| s[3]).unwrap();
    if mass == 0 {
        return fallback;
    }
    let max = r.max(g).max(b);
    let channel = |sum: u32| (12 + sum * 80 / max) as u8;
    Color::from_rgb_u8(channel(r), channel(g), channel(b))
}

/// The setters, getters and callbacks of `CompanionWindow` the body uses, with plain Rust
/// types.
pub trait Screen: Sized + 'static + webview::CasaScreen {
    fn create() -> Result<Self, slint::PlatformError>;
    fn window(&self) -> &slint::Window;
    fn run(&self) -> Result<(), slint::PlatformError>;

    fn set_state(&self, s: &str);
    fn get_state(&self) -> String;
    fn set_page(&self, s: &str);
    fn get_page(&self) -> String;
    fn get_screen_overlay(&self) -> String;
    fn get_screen_options(&self) -> Vec<String>;
    /// Restore the route that was visible before the camera wall opened.
    fn camera_wall_closed(&self);
    #[cfg(feature = "qa")]
    fn qa_snapshot(&self) -> serde_json::Value;
    #[cfg(feature = "qa")]
    fn qa_ui_tree(&self) -> (serde_json::Value, std::collections::HashMap<String, [f32; 4]>);
    #[cfg(feature = "qa")]
    fn qa_open_control(&self);
    fn get_dialog(&self) -> String;
    fn set_dialog(&self, s: &str);
    fn request_quack_restart(&self);
    fn on_quack_restart_confirmed(&self, f: impl Fn() + 'static);
    fn set_pose(&self, i: Image);
    fn set_sounds_view(&self, title: &str, background: Color, pose: Image, rect: [f32; 4]);
    fn set_sounds_gesture(&self, image: Image);
    fn set_error_pose(&self, i: Image);
    /// An announcement plays (a due reminder stays on the screen under its voice).
    fn set_announcing(&self, on: bool);
    /// An animation frame drawn instead of the pose (`Image::default()` = the pose).
    fn set_frame(&self, i: Image);
    fn set_frame_rect(&self, x: f32, y: f32, w: f32, h: f32);
    fn set_character_name(&self, s: &str);
    fn set_character_background(&self, c: Color);
    fn set_character_scale(&self, scale: f32);
    fn set_color_listening(&self, c: Color);
    fn set_color_thinking(&self, c: Color);
    fn set_color_speaking(&self, c: Color);
    fn set_color_error(&self, c: Color);
    fn set_phrase_listening(&self, s: &str);
    fn set_phrase_thinking(&self, s: &str);
    fn set_phrase_error(&self, s: &str);
    fn set_phrase_idle(&self, s: &str);
    fn set_phrase_starting(&self, s: &str);
    /// The body's words: `word(key)` for each field of `Words` (locales' `[text]` keys).
    fn set_words(&self, word: &dyn Fn(&str) -> String);
    /// Monday first.
    fn set_day_letters(&self, letters: &[String]);
    fn set_mouth(&self, x: f32, y: f32, w: f32, h: f32);
    fn set_clock(&self, s: &str);
    fn get_clock(&self) -> String;
    fn set_gpu_renderer(&self, gpu: bool);
    fn set_flip_debug(&self, t: f32, prev_minutes: &str);
    fn set_standby_debug_t(&self, t: f32) {
        let _ = t;
    }
    fn set_startup_welcome(&self, t: f32, rms: f32);
    fn on_startup_dismissed(&self, f: impl Fn() + 'static);
    fn set_date(&self, s: &str);
    /// The weather on the date line: (Home Assistant's condition, its words, "14°"); `None`
    /// removes it.
    fn set_weather(&self, w: Option<(&str, &str, &str)>);
    fn set_cards(&self, cards: &[CardView]);
    fn set_starting(&self, starting: bool);
    /// Nothing moves by itself (demo screenshots): the start-up line, the ringing ring.
    fn set_still(&self, still: bool);
    fn get_still(&self) -> bool;
    fn wave_rms(&self) -> f32;
    /// Night mode: on, its one line ("" none), whether that line is an alarm.
    fn set_night(&self, on: bool, line: &str, alarm: bool);
    fn screensaver_night(&self) -> bool;
    fn set_heard(&self, s: &str);
    fn set_answer(&self, s: &str);
    fn set_wave(&self, bars: &[f32]);
    fn set_ringing(&self, name: &str, since: &str, alarm: bool);
    fn set_stop_word_enabled(&self, enabled: bool);
    /// The due reminder full screen (shown, title, its words, when it was for, "in 10 min").
    fn set_notice(&self, shown: bool, title: &str, text: &str, when: &str, later: &str);
    /// (kind, text): "sep", "user", "character".
    fn set_chat(&self, rows: &[(String, String)]);
    /// Live user/character captions for the current session, separate from saved Conversations.
    fn set_dialogue_thread(&self, rows: &[(String, String)]);
    fn set_voice_thread_open(&self, open: bool);
    fn set_voice_keep_reading(&self, keep: bool);
    fn set_timer_rows(&self, rows: &[TimerLineView]);
    fn get_timer_rows_vec(&self) -> Vec<TimerLineView>;
    /// Agent-owned timers, displayed alongside native timers but cancelled through Quack.
    fn set_quack_timer_rows(&self, rows: &[TimerLineView]);
    fn get_quack_timer_rows_vec(&self) -> Vec<TimerLineView>;
    fn set_active_timer_glance(&self, text: &str, urgent: bool);
    fn set_alarm_rows(&self, rows: &[AlarmLineView]);
    fn set_undo(&self, text: &str);
    fn set_settings_values(&self, v: &SettingsView);
    fn set_setup(&self, wifi: &str, ha: &str);
    /// The link page: its QR code (None = leave it), a status line, linked.
    fn set_setup_link(&self, qr: Option<Image>, status: &str, linked: bool);
    fn set_music(&self, m: Option<&MusicView>);
    fn get_music_active(&self) -> bool;
    fn get_music_title(&self) -> String;
    fn get_music_artist(&self) -> String;
    fn get_music_source(&self) -> String;
    fn get_music_paused(&self) -> bool;
    fn get_music_control_target(&self) -> String;
    fn set_music_control_target(&self, target: &str);
    /// The control center: open or not, its tiles, the brightness (percent) and "Auto".
    fn set_control(
        &self,
        open: bool,
        tiles: &[control::ControlTileView],
        brightness: u8,
        auto: bool,
        auto_label: &str,
    );
    fn set_control_open(&self, open: bool);
    fn get_control_open(&self) -> bool;
    /// AirPlay's cover art (None: an empty square) and paused (the play glyph).
    fn set_music_cover(&self, cover: Option<Image>, paused: bool);
    fn on_control_tile(&self, f: impl Fn(String) + 'static);
    /// The photo just taken over everything (None: hidden), with its line ("Saved · 12:47").
    /// One photo of the gallery (its page) and its date.
    fn set_photo(&self, photo: Image, caption: &str);
    fn on_photo_delete(&self, f: impl Fn() + 'static);
    /// The camera page: the live picture (None: keep), its state ("live", "starting", "covered",
    /// "taking") and the countdown ("" none).
    fn set_camera(&self, frame: Option<Image>, state: &str, count: &str);
    fn set_camera_caption(&self, caption: &str);
    fn set_photo_thumbs(&self, thumbs: Vec<(Image, String)>, loading: bool);
    fn on_camera_shoot(&self, f: impl Fn() + 'static);
    fn on_photo_open(&self, f: impl Fn(usize) + 'static);
    fn on_control_refresh(&self, f: impl Fn() + 'static);
    fn on_focus_changed(&self, f: impl Fn(String) + 'static);
    fn set_volume_level(&self, percent: u8);
    fn set_alarm_volume(&self, percent: u8);
    fn set_volume_settings(&self, percent: u8, revision: i32, can_undo: bool);
    fn set_sounds_pinned(&self, pinned: bool);
    fn on_sounds_active_pin_toggled(&self, f: impl Fn() + 'static);
    fn set_dial_name(&self, name: &str);
    fn set_youtube_tv_code(&self, code: &str);
    fn show_pack_ready(&self, announcement: &str);
    fn set_cameras_available(&self, available: bool);
    fn on_camera_action(&self, f: impl Fn(String, i32, String) + 'static);
    #[cfg(target_os = "linux")]
    fn set_camera_wall(&self, view: &crate::cameras::CameraWallView);

    fn on_control_opened(&self, f: impl Fn() + 'static);
    fn on_control_volume(&self, f: impl Fn(i32) + 'static);
    fn on_control_alarm_volume(&self, f: impl Fn(i32) + 'static);
    fn on_control_brightness(&self, f: impl Fn(i32) + 'static);
    fn on_control_brightness_auto(&self, f: impl Fn() + 'static);
    /// Screen mirroring: a session is on, the sender's name, the video frame's size (pixels).
    fn set_mirror(&self, active: bool, source: &str, width: u32, height: u32);
    /// The mirrored video (the transport) or the demos' picture.
    fn set_mirror_frame(&self, frame: Image);
    /// The demos: the page's opening frozen at this point (0..1; below 0 = animated).
    fn set_mirror_freeze(&self, t: f32);
    /// The controls over a mirrored screen that fills the panel are shown.
    fn set_mirror_chrome(&self, shown: bool);
    fn set_mirror_transport(&self, transport: Option<crate::airplay::VideoTransport>);
    fn on_mirror_action(&self, f: impl Fn(u64, crate::airplay::VideoAction) + 'static);
    /// A touch on the mirroring page (its controls stay a while longer).
    fn on_mirror_poked(&self, f: impl Fn() + 'static);
    /// The character's face (the conversation bar over the mirrored video).
    fn on_music_toggle(&self, f: impl Fn() + 'static);
    fn on_music_next(&self, f: impl Fn() + 'static);
    /// "Interrompi" on the mirroring page: the sender's session is closed.
    fn on_mirror_stop(&self, f: impl Fn() + 'static);
    /// The X of the home's "setup complete" card.
    fn on_ready_dismissed(&self, f: impl Fn() + 'static);
    fn on_music_previous(&self, f: impl Fn() + 'static);
    fn set_settings_open(&self, open: bool);
    fn set_notifications_hidden(&self, hidden: bool);
    /// Reveal or dismiss the volume HUD.
    fn get_volume_shown(&self) -> bool;
    fn set_volume_shown(&self, shown: bool);
    fn set_volume_hud(&self, percent: u8, muted: bool);
    fn on_volume_hud_changed(&self, f: impl Fn(i32) + 'static);
    fn on_volume_hud_mute_toggled(&self, f: impl Fn() + 'static);
    fn on_volume_hud_toggled(&self, f: impl Fn() + 'static);
    fn on_volume_hud_drag_changed(&self, f: impl Fn(bool) + 'static);
    /// Reveal or dismiss the brightness HUD (mutually exclusive with VolumeHud).
    fn get_brightness_shown(&self) -> bool;
    fn set_brightness_shown(&self, shown: bool);
    fn set_brightness_hud(&self, percent: u8);
    fn on_brightness_hud_changed(&self, f: impl Fn(i32) + 'static);
    fn on_brightness_hud_drag_changed(&self, f: impl Fn(bool) + 'static);
    fn set_orient_delta_deg(&self, delta_deg: i32);
    fn get_orient_tilt_deg(&self) -> f32;
    fn get_orient_active_angle_deg(&self) -> f32;
    fn get_qa_top_push_inset(&self) -> f32;
    fn get_qa_volume_hud_inset(&self) -> f32;
    fn get_qa_volume_hud_dragging(&self) -> bool;
    fn get_qa_brightness_hud_inset(&self) -> f32;
    fn get_qa_brightness_hud_dragging(&self) -> bool;
    fn get_character_cx(&self) -> f32;
    fn get_character_top(&self) -> f32;
    fn get_character_height(&self) -> f32;

    fn on_state_changed(&self, f: impl Fn(&Self, String) + 'static);
    fn on_page_changed(&self, f: impl Fn(String) + 'static);
    fn on_shell_history(&self, f: impl Fn(String, i32, bool) -> String + 'static);
    fn on_talk_clicked(&self, f: impl Fn() + 'static);
    fn on_character_touched(&self, f: impl Fn() + 'static);
    fn on_stop_clicked(&self, f: impl Fn(&Self) + 'static);
    fn set_false_wake_shown(&self, shown: bool);
    fn get_false_wake_shown(&self) -> bool;
    fn on_false_wake_clicked(&self, f: impl Fn() + 'static);
    fn on_message_ok(&self, f: impl Fn(usize) + 'static);
    fn on_home_assistant_clicked(&self, f: impl Fn() + 'static);
    fn on_screenshot_requested(&self, f: impl Fn(&Self) + 'static);
    /// A control of the screen was pressed (the tap sound).
    fn on_tap(&self, f: impl Fn() + 'static);
    /// The back of a page was pressed (before the page changes).
    fn on_back_pressed(&self, f: impl Fn() + 'static);
    /// Keys + and - of the simulator (+1, -1).
    fn on_volume_key(&self, f: impl Fn(i32) + 'static);
    /// Minutes.
    fn on_timer_start(&self, f: impl Fn(u32) + 'static);
    fn on_timer_pause(&self, f: impl Fn(String) + 'static);
    fn on_timer_cancel(&self, f: impl Fn(String) + 'static);
    fn on_quack_timer_modified(&self, f: impl Fn(String, String) + 'static);
    fn on_quack_timer_created(&self, f: impl Fn(i32) + 'static);
    fn on_palette_selected(&self, f: impl Fn(String) + 'static);
    fn set_ui_language(&self, lang: &str);
    fn on_quack_timer_cancel(&self, f: impl Fn(String) + 'static);
    fn on_undo_clicked(&self, f: impl Fn() + 'static);
    /// Hour, minute, days (bit 0 = Monday).
    fn on_alarm_save(&self, f: impl Fn(u8, u8, u8) + 'static);
    fn on_alarm_toggled(&self, f: impl Fn(u32, bool) + 'static);
    fn on_alarm_delete(&self, f: impl Fn(u32) + 'static);
    fn on_snooze(&self, f: impl Fn() + 'static);
    fn on_notice_ok(&self, f: impl Fn() + 'static);
    fn on_notice_snooze(&self, f: impl Fn() + 'static);
    fn on_chat_new(&self, f: impl Fn() + 'static);
    fn on_chat_clear(&self, f: impl Fn() + 'static);
    fn on_save_chat_toggled(&self, f: impl Fn(bool) + 'static);
    /// On, start hour, end hour.
    fn on_night_changed(&self, f: impl Fn(bool, u32, u32) + 'static);
    fn on_setup_later(&self, f: impl Fn() + 'static);
    /// Settings → Home Assistant.
    fn set_ha_page(&self, v: &HaPageView);
    fn on_ha_check(&self, f: impl Fn() + 'static);
    fn on_ha_repair(&self, f: impl Fn(String) + 'static);
    fn on_ha_unlink(&self, f: impl Fn() + 'static);
    /// The OK after "All set".
    fn on_ha_ok(&self, f: impl Fn() + 'static);
    fn on_ha_dismiss(&self, f: impl Fn() + 'static);
    /// v0.2: a house command went through (the "done" card: shown, its line, with Undo).
    fn set_done(&self, shown: bool, line: &str, undo: bool);
    /// The big Undo pop-up (before the card): up, its time left (1..0).
    fn set_done_popup(&self, popup: bool, left: f32);
    /// The pop-up's two lines: the thing and its state.
    fn set_done_parts(&self, name: &str, state: &str);
    /// A house command waits for a yes: shown, the question, the line under it (the devices'
    /// names, or ""), the time left (1..0).
    fn set_ask(&self, shown: bool, title: &str, text: &str, left: f32);
    fn set_ask_left(&self, left: f32);
    /// A yes came (spoken or touched): the question's window says "Doing it…" under the
    /// devices' names (`title`), Cancel only (gone once touched: `cancelled`), until its done
    /// goes on in the same window.
    fn set_ask_working(&self, on: bool, title: &str, cancelled: bool);
    /// The done pop-up goes on from the question's window (its size and place).
    fn set_done_from_ask(&self, on: bool);
    /// Do not disturb: on, its line.
    fn set_dnd(&self, on: bool, line: &str);
    /// The Wi-Fi signal on every page header and in the control center: 0 not connected,
    /// 1..4 bars, -1 not known.
    fn set_wifi_level(&self, level: i32);
    /// The music page's spectrum: band levels and their peaks, 0..1, low bands first.
    fn set_music_spectrum(&self, bands: &[f32], peaks: &[f32]);
    /// Trying layouts of the music page (0..3).
    fn set_music_layout(&self, layout: i32);
    /// The compact home (the clock higher, four cards) or the normal one.
    fn set_home_compact(&self, on: bool);
    fn on_home_compact_changed(&self, f: impl Fn(bool) + 'static);
    /// Settings → how readily the character answers to his wake word (-1 less, 0, 1 more).
    fn set_wake_step(&self, step: i32);
    fn on_wake_step_changed(&self, f: impl Fn(i32) + 'static);
    /// The microphone off: on, its line over the clock.
    fn set_mic_off(&self, on: bool, line: &str);
    /// The card of the microphone's switch: shown, on or off, its text.
    fn set_mic_hud(&self, shown: bool, on: bool, text: &str);
    fn on_done_undo(&self, f: impl Fn() + 'static);
    /// The pop-up's OK (or a tap around it).
    fn on_done_ok(&self, f: impl Fn() + 'static);
    fn on_ask_answered(&self, f: impl Fn(bool) + 'static);
    /// Cancel in the question's window (after the yes).
    fn on_ask_cancel(&self, f: impl Fn() + 'static);

    // ---- Project Quack shell controls ----
    fn set_character_visible(&self, visible: bool);
    fn set_quack_character_managed(&self, managed: bool);
    fn get_character_visible(&self) -> bool;
    fn set_character_id(&self, id: &str);
    fn get_character_id(&self) -> String;
    fn set_outgoing_pose(&self, i: Image);
    fn set_character_swap_t(&self, t: f32);
    fn set_sounds_library_packs(&self, packs: &[SoundPackTileView]);
    fn sounds_first_visible(&self) -> usize;
    fn sounds_visible_count(&self) -> usize;
    fn set_sounds_library_filters(&self, category: &str, sort_label: &str, source_label: &str);
    fn upsert_sounds_tile(&self, tile: SoundPackTileView) -> usize;
    fn sounds_tile_count(&self) -> usize;
    fn on_sounds_pack_opened(&self, f: impl Fn(String) + 'static);
    fn on_sounds_pin_toggled(&self, f: impl Fn(String) + 'static);
    fn on_sounds_category_selected(&self, f: impl Fn(String) + 'static);
    fn on_sounds_sort_cycled(&self, f: impl Fn() + 'static);
    fn on_sounds_source_cycled(&self, f: impl Fn() + 'static);
    fn set_jobs(&self, jobs: &[JobCardView]);
    fn set_jobs_sheet_open(&self, open: bool);
    fn get_jobs_sheet_open(&self) -> bool;
    fn on_job_tapped(&self, f: impl Fn(String) + 'static);
    fn on_job_action_clicked(&self, f: impl Fn(String) + 'static);
    fn on_job_cancel_clicked(&self, f: impl Fn(String) + 'static);
    fn on_job_retry_clicked(&self, f: impl Fn(String) + 'static);
    fn on_job_dismiss_clicked(&self, f: impl Fn(String) + 'static);
    fn reveal_clock_controls(&self);
    fn reveal_clock_controls_from_presence(&self);
    fn set_clock_standby(&self, _standby: bool) {}
    fn set_clock_face(&self, face: &str);
    fn get_clock_face(&self) -> String;
    fn set_accent_preset(&self, preset: &str);
    fn set_palette(&self, palette: &str);
    fn set_apps_layout(&self, layout: &str);
    fn get_apps_layout(&self) -> String;
    fn on_apps_layout_changed(&self, f: impl Fn(String) + 'static);
    fn set_apps_focus(&self, index: i32);
    fn on_app_opened(&self, f: impl Fn(String) + 'static);
    fn set_ha_configured(&self, configured: bool);
    fn set_voice_tool_pill(&self, text: &str, ok: bool, undo_shown: bool);
    fn get_home_receipt_surface(&self) -> bool;
    fn on_close_receipt(&self, f: impl Fn() + 'static);
    fn on_voice_tool_undo(&self, f: impl Fn() + 'static);
    fn is_voice_bar_settled(&self) -> bool {
        true
    }
    fn is_transitions_settled(&self) -> bool {
        self.is_voice_bar_settled()
    }
    fn is_startup_welcome_active(&self) -> bool {
        false
    }
    fn is_youtube_actively_playing(&self) -> bool {
        false
    }
    fn is_wake_enroll_open(&self) -> bool {
        false
    }
    fn is_canvas_active(&self) -> bool {
        false
    }
    fn canvas_stay_on(&self) -> bool;
    fn is_sounds_overlay_active(&self) -> bool { false }
    fn set_sounds_pending_handoff(&self, pending: bool);
    fn get_sounds_pending_handoff(&self) -> bool;
    fn set_sounds_visual_key(&self, key: &str);
    fn set_sounds_fullbleed(&self, title: &str, subtitle: &str, image: Image, generated: bool, toast: &str);
    fn set_sounds_framing(&self, focal_x: f32, focal_y: f32);
    fn clear_sounds_fullbleed(&self);
    fn set_sounds_controls_visible(&self, visible: bool);
    fn get_sounds_controls_visible(&self) -> bool;
    fn on_sounds_clicked(&self, f: impl Fn() + 'static);
    fn on_sounds_again(&self, f: impl Fn() + 'static);
    fn on_sounds_different(&self, f: impl Fn() + 'static);
    fn set_sound_request(&self, prompt: Option<&quack_agent::sound_requests::RequestPrompt>);
    fn has_sound_request(&self) -> bool;
    fn on_sound_request_answer(&self, f: impl Fn(String, bool) + 'static);
    fn on_sounds_stop(&self, f: impl Fn() + 'static);
    fn on_sounds_back(&self, f: impl Fn() + 'static);

    // ---- Project Quack v0 Apps & Optional Calendar / Family Link Glance ----
    fn set_calendar_glance(&self, shown: bool, title: &str, when: &str);
    fn set_calendar_glance_typed(&self, shown: bool, kind: &str, title: &str, when: &str);
    fn on_calendar_glance_dismissed(&self, f: impl Fn() + 'static);
    fn set_family_stage(&self, sprites: &[FamilySpriteView]);
    fn update_family_motion(&self, sprites: &[(String, crate::presence::MemberMotion, Option<Image>)]);
    fn stage_music_playing(&self) -> bool;
    /// Return and clear one member tapped on the family stage.
    fn take_stage_tap(&self) -> Option<String>;
    fn set_home_presence(&self, roster: Option<&crate::presence::PresenceRoster>, connection: &str);
    fn set_home_rooms(&self, rooms: &[String]);
    fn set_home_guest_available(&self, available: bool);
    fn set_youtube_receiver_available(&self, available: bool, discoverable: bool);
    fn set_youtube_receiver_active(&self, active: bool);
    fn get_youtube_receiver_active(&self) -> bool;
    fn get_youtube_dial_name(&self) -> String;
    fn get_youtube_tv_code(&self) -> String;
    fn get_youtube_current_title(&self) -> String;
    fn youtube_card_detail(&self) -> String {
        let title = self.get_youtube_current_title();
        if title.is_empty() { self.get_youtube_dial_name() } else { title }
    }
    fn home_room(&self) -> String;
    fn on_home_room_selected(&self, f: impl Fn() + 'static);
    fn on_home_level_changed(&self, f: impl Fn(String, i32) + 'static);
    fn on_home_guest_changed(&self, f: impl Fn(bool) + 'static);
    fn on_home_retry(&self, f: impl Fn() + 'static);
    fn set_camera_privacy(&self, state: &crate::camera_ui::CameraUiState);
    fn on_camera_allow_changed(&self, f: impl Fn(bool) + 'static);
    fn camera_allow(&self) -> bool;
    fn on_youtube_viewer_clicked(&self, f: impl Fn() + 'static);
    fn set_home_tiles(&self, tiles: &[HomeTileView]);
    fn set_home_scene_undo_receipt(&self, receipt: &str);
    fn set_home_scenes(&self, scenes: &[HomeSceneView]);
    fn set_home_control_sheet(&self, sheet: &HomeControlSheetView);
    fn on_home_tile_toggled(&self, f: impl Fn(String) + 'static);
    fn on_home_scene_undo(&self, f: impl Fn(String) + 'static);
    fn on_home_scene_clicked(&self, f: impl Fn(String) + 'static);
    fn on_home_sheet_opened(&self, f: impl Fn(String) + 'static);
    fn on_home_sheet_closed(&self, f: impl Fn() + 'static);
    fn on_home_device_command(&self, f: impl Fn(String, String, String) + 'static);
    fn set_youtube_browse(
        &self,
        videos: &[YouTubeVideoView],
        category: &str,
    );
    fn set_youtube_playback(
        &self,
        playing: bool,
        frame: Image,
        title: &str,
        channel: &str,
        position: &str,
        duration: &str,
        progress: f32,
        paused: bool,
    );
    fn set_youtube_poster(&self, poster: Image);
    fn clear_youtube_frame(&self);
    fn on_youtube_video_clicked(&self, f: impl Fn(String) + 'static);
    fn on_youtube_category_changed(&self, f: impl Fn(String) + 'static);
    fn on_youtube_toggle_play(&self, f: impl Fn() + 'static);
    fn on_youtube_seek(&self, f: impl Fn(i32) + 'static);
    fn on_youtube_stop(&self, f: impl Fn() + 'static);
    fn set_youtube_playback_ext(
        &self,
        position_secs: i32,
        duration_secs: i32,
        autoplay_next: Option<bool>,
        eos_countdown: i32,
    );
    fn set_youtube_up_next(&self, videos: &[YouTubeVideoView]);
    fn on_youtube_seek_to(&self, f: impl Fn(i32) + 'static);
    fn on_youtube_next_video(&self, f: impl Fn() + 'static);
    fn on_youtube_previous_video(&self, f: impl Fn() + 'static);
    fn on_youtube_toggle_autoplay(&self, f: impl Fn() + 'static);
    fn on_youtube_play_up_next(&self, f: impl Fn() + 'static);
    fn on_youtube_cancel_autoplay(&self, f: impl Fn() + 'static);
    fn on_youtube_back_to_browse(&self, f: impl Fn() + 'static);
    fn set_youtube_audio_only(&self, _audio_only: bool) {}
    fn set_youtube_captions(&self, _enabled: bool, _text: &str) {}
    fn set_youtube_scrubber_markers(&self, _chapter_ratios: &[f32], _sponsor_bands: &[(f32, f32)]) {}
    fn set_youtube_kids_blocked(&self, _blocked: bool, _reason: &str) {}
    fn on_youtube_toggle_audio_only(&self, _f: impl Fn() + 'static) {}
    fn on_youtube_toggle_captions(&self, _f: impl Fn() + 'static) {}
    fn set_airplay_meta(&self, device_name: &str, hls_enabled: bool);
    fn set_airplay_extended(
        &self,
        progress_ms: i32,
        duration_ms: i32,
        active_account: &str,
        sleep_timer_mins: i32,
        transfer_rooms: &[String],
    );
    fn on_airplay_seek(&self, f: impl Fn(i32) + 'static);
    fn on_airplay_sleep_timer_selected(&self, f: impl Fn(i32) + 'static);
    fn on_airplay_transfer_room_selected(&self, f: impl Fn(String) + 'static);
    fn on_airplay_stop(&self, f: impl Fn() + 'static);
    fn set_music_lyrics_open(&self, open: bool);
    fn get_music_lyrics_open(&self) -> bool;
    fn set_music_lyrics(&self, prev: &str, current: &str, next: &str, next2: &str);
    fn set_music_lyrics_plain(&self, _is_plain: bool, _plain_text: &str) {}
    fn set_music_lyrics_available(&self, _available: bool) {}
    fn set_quack_settings(&self, v: &QuackSettingsView);
    fn on_quack_clock_face_changed(&self, f: impl Fn(String) + 'static);
    fn on_quack_speech_pace_changed(&self, f: impl Fn(String) + 'static);
    fn on_quack_volume_changed(&self, f: impl Fn(i32) + 'static);
    fn on_quack_brightness_changed(&self, f: impl Fn(i32) + 'static);
    fn on_quack_settings_undo(&self, f: impl Fn() + 'static);
    fn on_quack_wake_word_cycled(&self, f: impl Fn() + 'static);
    fn set_wake_words_page(&self, v: &WakeWordsPageView);
    fn set_wake_enroll(&self, v: &WakeEnrollView);
    fn on_wake_word_toggled(&self, f: impl Fn(String, bool) + 'static);
    fn on_wake_word_add_voice_clicked(&self, f: impl Fn(String) + 'static);
    fn on_wake_word_deleted(&self, f: impl Fn(String) + 'static);
    fn on_wake_sensitivity_selected(&self, f: impl Fn(String) + 'static);
    fn on_wake_chime_toggled(&self, f: impl Fn(bool) + 'static);
    fn on_thinking_chime_toggled(&self, f: impl Fn(bool) + 'static);
    fn on_conversation_end_chime_toggled(&self, f: impl Fn(bool) + 'static);
    fn on_wake_record_new_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_preset_selected(&self, f: impl Fn(i32) + 'static);
    fn on_wake_enroll_custom_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_start_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_add_voice_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_rerecord_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_save_clicked(&self, f: impl Fn() + 'static);
    fn on_wake_enroll_cancel_clicked(&self, f: impl Fn() + 'static);

    // ---- Project Quack Photo Screen Saver ----
    fn get_control_dragging(&self) -> bool;
    fn get_clock_editor_open(&self) -> bool;
    fn get_mirror_active(&self) -> bool;
    fn get_mirror_source(&self) -> String;
    fn set_screensaver_active(&self, active: bool);
    fn get_quack_screensaver_active(&self) -> bool;
    fn set_screensaver_paused(&self, paused: bool);
    fn get_quack_screensaver_paused(&self) -> bool;
    fn set_screensaver_motion_paused(&self, paused: bool);
    fn get_quack_screensaver_motion_paused(&self) -> bool;
    #[allow(clippy::too_many_arguments)]
    fn set_screensaver_settings(
        &self,
        enabled: bool,
        summary: &str,
        show_clock: bool,
        show_caption: bool,
        style: &str,
        slide_seconds: i32,
        idle_seconds: i32,
        mix_mode: &str,
        on_this_day: bool,
        slide_ms: i32,
    );
    fn set_screensaver_setup_open(&self, open: bool);
    fn get_quack_screensaver_setup_open(&self) -> bool;
    fn set_screensaver_slot(&self, slot_index: i32, slot: &ScreensaverSlideSlotView);
    fn set_screensaver_neighbor_slot(&self, dir: NeighborDir, slot: &ScreensaverSlideSlotView);
    fn screensaver_browsing(&self) -> bool;
    fn screensaver_committing(&self) -> bool;
    fn screensaver_gliding(&self) -> bool;
    fn screensaver_swipe_pending(&self) -> bool;
    fn set_screensaver_active_slot(&self, slot_index: i32);
    fn set_screensaver_slide_gen(&self, slide_gen: i32);
    fn set_screensaver_transition_ms(&self, ms: i32);
    fn clear_screensaver_slots(&self);
    fn set_screensaver_albums(&self, albums: &[ScreensaverAlbumView]);
    fn set_screensaver_hidden_count(&self, count: i32);
    fn set_screensaver_syncing(&self, syncing: bool);
    fn set_screensaver_toast(&self, msg: &str, undoable: bool);
    fn set_screensaver_qr(&self, open: bool, image: Option<Image>, status: &str);
    fn get_quack_screensaver_qr_open(&self) -> bool;
    fn on_quack_screensaver_exit(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_next(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_prev(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_commit_settled(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_hide_current(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_undo_hide(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_restore_hidden(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_enabled_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_screensaver_open_setup(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_slide_seconds_changed(&self, f: impl Fn(i32) + 'static);
    fn on_quack_screensaver_idle_seconds_changed(&self, f: impl Fn(i32) + 'static);
    fn on_quack_screensaver_style_changed(&self, f: impl Fn(String) + 'static);
    fn on_quack_screensaver_mix_mode_changed(&self, f: impl Fn(String) + 'static);
    fn on_quack_screensaver_show_clock_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_screensaver_show_caption_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_screensaver_on_this_day_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_screensaver_album_toggled(&self, f: impl Fn(String) + 'static);
    fn on_quack_screensaver_album_removed(&self, f: impl Fn(String) + 'static);
    fn on_quack_screensaver_start_qr_link(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_stop_qr_link(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_sync_now(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_preview(&self, f: impl Fn() + 'static);
    fn on_quack_screensaver_setup_closed(&self, f: impl Fn() + 'static);

    // ---- Project Quack Local Web Companion ----
    fn clone_handle(&self) -> Self;
    fn set_companion_open(&self, open: bool);
    fn get_quack_companion_open(&self) -> bool;
    fn set_companion_snapshot(
        &self,
        address: &str,
        status: &str,
        paired_count: i32,
        pending_open: bool,
        pending_device: &str,
        pending_code: &str,
    );
    fn set_companion_display_name(&self, name: &str);
    fn set_companion_linked_count(&self, count: i32);
    fn set_companion_qr(&self, image: Option<Image>);
    fn set_quack_voice_configured(&self, configured: bool);
    fn on_quack_companion_open_requested(&self, f: impl Fn() + 'static);
    fn on_quack_companion_close_requested(&self, f: impl Fn() + 'static);
    fn on_quack_companion_rotate_code(&self, f: impl Fn() + 'static);
    fn on_quack_companion_approve_pairing(&self, f: impl Fn() + 'static);
    fn on_quack_companion_deny_pairing(&self, f: impl Fn() + 'static);
    fn on_quack_companion_unpair_all(&self, f: impl Fn() + 'static);

    // ---- Project Quack Play Library & Interactive Canvas Stage ----
    fn set_play_cards(&self, cards: &[CanvasLibraryCardView]);
    fn set_canvas_stage(&self, stage: &CanvasStageView);
    fn on_quack_play_open_pack(&self, f: impl Fn(String) + 'static);
    fn on_quack_play_toggle_pin(&self, f: impl Fn(String) + 'static);
    fn on_quack_canvas_close(&self, f: impl Fn() + 'static);
    fn on_quack_canvas_save_pack(&self, f: impl Fn() + 'static);
    fn on_quack_canvas_interact(&self, f: impl Fn(String, String) + 'static);
    fn on_quack_canvas_wpe_touch(&self, f: impl Fn(i32, f32, f32) + 'static);

    // ---- Auto Presence Sensing ----
    fn set_quack_auto_presence(&self, v: &QuackAutoPresenceView);
    fn get_quack_presence_near(&self) -> bool;
    fn set_quack_presence_setup_open(&self, open: bool);
    fn get_quack_presence_setup_open(&self) -> bool;
    fn on_quack_presence_open_setup(&self, f: impl Fn() + 'static);
    fn on_quack_presence_setup_closed(&self, f: impl Fn() + 'static);
    fn on_quack_presence_auto_wake_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_presence_dark_sleep_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_presence_wave_gestures_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_presence_ultrasonic_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_presence_ultrasonic_pet_pause_changed(&self, f: impl Fn(bool) + 'static);
    fn on_quack_presence_empty_sleep_secs_changed(&self, f: impl Fn(i32) + 'static);

    // ---- Project Quack Weather & Morning Sight ----
    fn set_quack_weather(&self, _v: &QuackWeatherView) {}
    fn on_quack_weather_engaged(&self, _f: impl Fn() + 'static) {}
    fn on_quack_weather_back(&self, _f: impl Fn() + 'static) {}
}



/// Words of `Words` (companion.slint) and their keys in locales/*.toml (`[text]`).
macro_rules! words {
    ($w:ident, $f:ident, $($k:ident),* $(,)?) => {
        $w { $($k: $f(stringify!($k)).into(),)* }
    };
}

macro_rules! model {
    ($v:expr) => {
        ModelRc::new(VecModel::from($v))
    };
}

// Slint may defer mouse-down in a scrolling list. A new model invalidates
// the pending gesture. Preserve it for live value changes, such as a timer
// ticking, only while the same actions still occupy the same rows.
macro_rules! set_keyed_rows {
    ($m:ident, $screen:expr, $row:ident, $rows:expr, $get:ident, $set:ident, $key:ident $(, $also:ident)*) => {{
        let rows = $rows;
        let current = $m::CompanionWindow::$get($screen);
        if let Some(model) = current.as_any().downcast_ref::<VecModel<$m::$row>>()
            && current.row_count() == rows.len()
            && current.iter().zip(&rows).all(|(old, new)| {
                old.$key == new.$key $(&& old.$also == new.$also)*
            })
        {
            for (index, row) in rows.into_iter().enumerate() {
                if model.row_data(index).as_ref() != Some(&row) {
                    model.set_row_data(index, row);
                }
            }
        } else if !(rows.is_empty() && current.row_count() == 0) {
            $m::CompanionWindow::$set($screen, model!(rows));
        }
    }};
}

macro_rules! set_timer_model {
    ($m:ident, $screen:expr, $rows:expr, $get:ident, $set:ident) => {{
        let rows: Vec<$m::TimerRow> = $rows
            .iter()
            .map(|r| $m::TimerRow {
                id: r.id.as_str().into(),
                name: r.name.as_str().into(),
                detail: r.detail.as_str().into(),
                left: r.left.as_str().into(),
                remaining: r.remaining,
                paused: r.paused,
            })
            .collect();
        set_keyed_rows!($m, $screen, TimerRow, rows, $get, $set, id, paused);
    }};
}

trait StageModelOps<T> {
    fn stage_len(&self) -> usize;
    fn stage_get(&self, index: usize) -> Option<T>;
    fn stage_set(&self, index: usize, data: T);
    fn stage_insert(&self, index: usize, data: T);
    fn stage_push(&self, data: T);
    fn stage_remove(&self, index: usize);
}

impl<T: Clone + 'static> StageModelOps<T> for VecModel<T> {
    fn stage_len(&self) -> usize {
        Model::row_count(self)
    }

    fn stage_get(&self, index: usize) -> Option<T> {
        Model::row_data(self, index)
    }

    fn stage_set(&self, index: usize, data: T) {
        Model::set_row_data(self, index, data);
    }

    fn stage_insert(&self, index: usize, data: T) {
        VecModel::insert(self, index, data);
    }

    fn stage_push(&self, data: T) {
        VecModel::push(self, data);
    }

    fn stage_remove(&self, index: usize) {
        let _ = VecModel::remove(self, index);
    }
}

/// Syncs a keyed stage model to `rows` while preserving row identity by `id` whenever surviving
/// members keep their relative order (arrivals, departures, pose changes, height updates).
/// Falls back to in-place slot updates when surviving members swap relative depth order.
fn sync_family_stage_model<T, M>(model: &M, rows: Vec<T>, id_of: impl Fn(&T) -> &str)
where
    M: StageModelOps<T>,
{
    let current_ids = (0..model.stage_len())
        .filter_map(|index| model.stage_get(index).map(|row| id_of(&row).to_owned()))
        .collect::<Vec<_>>();
    let order_preserved = current_ids
        .iter()
        .filter(|id| rows.iter().any(|row| id_of(row) == id.as_str()))
        .map(String::as_str)
        .eq(rows
            .iter()
            .map(|row| id_of(row))
            .filter(|id| current_ids.iter().any(|cur_id| cur_id == id)));

    if order_preserved {
        for index in (0..model.stage_len()).rev() {
            let keep = model
                .stage_get(index)
                .is_some_and(|row| rows.iter().any(|next| id_of(next) == id_of(&row)));
            if !keep {
                model.stage_remove(index);
            }
        }
        for (index, row) in rows.into_iter().enumerate() {
            let matches_id = index < model.stage_len()
                && model
                    .stage_get(index)
                    .is_some_and(|existing| id_of(&existing) == id_of(&row));
            if matches_id {
                model.stage_set(index, row);
            } else {
                model.stage_insert(index, row);
            }
        }
        return;
    }

    let count = rows.len();
    // Explicit depth-order swap: update mounted slots in place so surviving rows stay mounted.
    for (index, row) in rows.into_iter().enumerate() {
        if index < model.stage_len() {
            model.stage_set(index, row);
        } else {
            model.stage_push(row);
        }
    }
    while model.stage_len() > count {
        model.stage_remove(model.stage_len() - 1);
    }
}

macro_rules! set_yt_video_rows {
    ($m:ident, $screen:expr, $videos:expr, $get:ident, $set:ident) => {{
        let rows = $videos
            .iter()
            .map(|v| $m::YouTubeVideoRow {
                id: v.id.as_str().into(),
                title: v.title.as_str().into(),
                channel: v.channel.as_str().into(),
                duration: v.duration.as_str().into(),
                thumb: v.thumb.clone(),
            })
            .collect::<Vec<$m::YouTubeVideoRow>>();
        let current = $m::CompanionWindow::$get($screen);
        if let Some(model) = current.as_any().downcast_ref::<VecModel<$m::YouTubeVideoRow>>() {
            while model.row_count() > rows.len() {
                model.remove(model.row_count() - 1);
            }
            for (i, row) in rows.into_iter().enumerate() {
                if i == model.row_count() {
                    model.push(row);
                } else if model.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            $m::CompanionWindow::$set($screen, model!(rows));
        }
    }};
}

macro_rules! impl_screen {
    ($m:ident) => {
        fn sync_night_palette(screen: &$m::CompanionWindow) {
            use slint::Global as _;
            $m::Theme::get(screen).set_is_night(screen.get_night_palette());
        }

        impl From<&ScreensaverSlideSlotView> for $m::ScreensaverSlideSlot {
            fn from(slot: &ScreensaverSlideSlotView) -> Self {
                Self {
                    image: slot.image.clone(),
                    image_secondary: slot.image_secondary.clone(),
                    diptych: slot.diptych,
                    caption: slot.caption.as_str().into(),
                    album_label: slot.album_label.as_str().into(),
                    memory_badge: slot.memory_badge.as_str().into(),
                    focal_x: slot.focal_x,
                    focal_y: slot.focal_y,
                    focal_x_secondary: slot.focal_x_secondary,
                    focal_y_secondary: slot.focal_y_secondary,
                    start_scale: slot.start_scale,
                    end_scale: slot.end_scale,
                    start_x: slot.start_x,
                    end_x: slot.end_x,
                    start_y: slot.start_y,
                    end_y: slot.end_y,
                }
            }
        }

        impl Screen for $m::CompanionWindow {
            fn create() -> Result<Self, slint::PlatformError> {
                $m::CompanionWindow::new()
            }
            fn window(&self) -> &slint::Window {
                ComponentHandle::window(self)
            }
            fn run(&self) -> Result<(), slint::PlatformError> {
                ComponentHandle::run(self)
            }
            fn set_state(&self, s: &str) {
                $m::CompanionWindow::set_state(self, s.into());
                $m::CompanionWindow::set_dialog(self, "".into());
                if s == "listening" || !matches!(s, "listening" | "thinking" | "speaking" | "error") {
                    $m::CompanionWindow::set_voice_dismissed(self, false);
                    $m::CompanionWindow::set_voice_error_dismissed(self, false);
                } else if s != "error" {
                    $m::CompanionWindow::set_voice_error_dismissed(self, false);
                }
                if s == "ringing" {
                    $m::CompanionWindow::invoke_dismiss_transient_overlays(self);
                    $m::CompanionWindow::set_voice_thread_open(self, false);
                    $m::CompanionWindow::set_voice_keep_reading(self, false);
                    $m::CompanionWindow::invoke_hide_clock_controls(self);
                }
            }
            fn get_state(&self) -> String {
                $m::CompanionWindow::get_state(self).into()
            }
            fn set_page(&self, s: &str) {
                $m::CompanionWindow::set_page(self, s.into());
                sync_night_palette(self);
            }
            #[cfg(feature = "qa")]
            fn qa_open_control(&self) {
                self.invoke_control_opened();
            }

            #[cfg(feature = "qa")]
            fn qa_snapshot(&self) -> serde_json::Value {
                use slint::Model as _;
                let tiles = self.get_home_tiles();
                let control_sheet = self.get_home_control_sheet();
                let family_sprites: Vec<serde_json::Value> = self
                    .get_family_sprites()
                    .iter()
                    .map(|s| {
                        let base_sz = s.sprite.size();
                        let motion_sz = s.motion_sprite.size();
                        serde_json::json!({
                            "id": s.id.as_str(),
                            "name": s.name.as_str(),
                            "left": s.left,
                            "top": s.top,
                            "w": s.w,
                            "h": s.h,
                            "sx": s.sx,
                            "sy": s.sy,
                            "sprite_w": base_sz.width,
                            "sprite_h": base_sz.height,
                            "motion_w": motion_sz.width,
                            "motion_h": motion_sz.height,
                            "z_order": s.z_order,
                            "leaving": s.leaving,
                        })
                    })
                    .collect();
                let home_tiles: Vec<serde_json::Value> = tiles
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "id": t.id.as_str(),
                            "name": t.name.as_str(),
                            "room": t.room.as_str(),
                            "kind": t.kind.as_str(),
                            "on": t.on,
                            "level": t.level,
                            "detail": t.detail.as_str(),
                            "available": t.available,
                        })
                    })
                    .collect();
                let mut snap = serde_json::json!({
                    "page": self.get_page().as_str(),
                    "state": self.get_state().as_str(),
                    "control_open": self.get_control_open(),
                    "control_dragging": self.get_control_dragging(),
                    "control_drag_y": self.get_control_drag_y(),
                    "control_visible": self.get_qa_control_visible(),
                    "control_y": self.get_qa_control_y(),
                    "control_height": self.get_qa_control_height(),
                    "focus_mode": self.get_quack_focus_mode().as_str(),
                    "night": self.get_quack_focus_mode() == "sleep",
                    "night_layout": self.get_night(),
                    "dnd": self.get_dnd(),
                    "dnd_line": self.get_dnd_line().as_str(),
                    "control_tiles": self.get_control_tiles().iter().map(|tile| tile.key.to_string()).collect::<Vec<_>>(),
                    "volume_shown": self.get_volume_shown(),
                    "brightness_shown": self.get_brightness_shown(),
                    "volume": self.get_quack_volume(),
                    "brightness": self.get_quack_brightness(),
                    "character_visible": self.get_character_visible(),
                    "character_ready": self.get_character_visible() && self.get_pose().size().width > 0,
                    "sounds_thumbnails": self.get_sounds_library_packs().iter().filter(|tile| tile.thumb.size().width > 0).count(),
                    "family_gathering": self.get_qa_gathering_active(),
                    "home_tile_count": tiles.row_count(),
                    "home_entity_types": tiles.iter().filter_map(|tile| {
                        tile.id.split_once('.').map(|(domain, _)| domain.to_string())
                    }).collect::<Vec<_>>(),
                    "home_room": self.get_home_room().as_str(),
                    "home_sheet_open": control_sheet.open,
                    "home_sheet_entity_id": control_sheet.id.as_str(),
                    "presence_names": self.get_home_people().iter().map(|p| p.name.to_string()).collect::<Vec<_>>(),
                    "voice_heard": self.get_heard().as_str(),
                    "voice_answer": self.get_answer().as_str(),
                    "voice_error_visible": self.get_qa_voice_error_visible(),
                    "voice_error": if self.get_qa_voice_error_visible() { self.get_phrase_error().to_string() } else { String::new() },
                    "sounds_title": self.get_sounds_title().as_str(),
                    "sounds_subtitle": self.get_sounds_subtitle().as_str(),
                    "sounds_fullbleed": self.get_sounds_fullbleed(),
                    "sounds_image_ready": self.get_sounds_image().size().width > 0,
                    "youtube_title": self.get_youtube_current_title().as_str(),
                    "youtube_subtitle": self.get_youtube_current_channel().as_str(),
                    "youtube_receiver_available": self.get_youtube_receiver_available(),
                    "youtube_receiver_active": self.get_youtube_receiver_active(),
                    "apps_layout": self.get_apps_layout().as_str(),
                });
                if let Some(obj) = snap.as_object_mut() {
                    let sz = ComponentHandle::window(self).size();
                    obj.insert("youtube_playing".into(), serde_json::json!(self.get_youtube_playing()));
                    obj.insert("youtube_paused".into(), serde_json::json!(self.get_youtube_paused()));
                    obj.insert("youtube_position_secs".into(), serde_json::json!(self.get_youtube_position_secs()));
                    obj.insert("youtube_duration_secs".into(), serde_json::json!(self.get_youtube_duration_secs()));
                    obj.insert("youtube_browse_count".into(), serde_json::json!(self.get_youtube_videos().row_count()));
                    obj.insert("youtube_category".into(), serde_json::json!(self.get_youtube_category().as_str()));
                    obj.insert("youtube_hud_shown".into(), serde_json::json!(self.get_qa_youtube_hud_shown()));
                    obj.insert("youtube_seek_flash".into(), serde_json::json!(self.get_qa_youtube_seek_flash()));
                    obj.insert("youtube_audio_only".into(), serde_json::json!(self.get_youtube_audio_only()));
                    obj.insert("youtube_captions_enabled".into(), serde_json::json!(self.get_youtube_captions_enabled()));
                    obj.insert("youtube_caption_text".into(), serde_json::json!(self.get_youtube_caption_text().as_str()));
                    obj.insert("youtube_chapter_count".into(), serde_json::json!(self.get_youtube_chapter_ratios().row_count()));
                    obj.insert("youtube_sponsor_band_count".into(), serde_json::json!(self.get_youtube_sponsor_bands().row_count()));
                    obj.insert("youtube_kids_blocked".into(), serde_json::json!(self.get_youtube_kids_blocked()));
                    obj.insert("youtube_kids_block_reason".into(), serde_json::json!(self.get_youtube_kids_block_reason().as_str()));
                    obj.insert("speaker_volume_percent".into(), serde_json::json!(self.get_volume_hud_percent()));
                    obj.insert("speaker_muted".into(), serde_json::json!(self.get_volume_hud_muted()));
                    obj.insert("brightness_hud_percent".into(), serde_json::json!(self.get_brightness_hud_percent()));
                    obj.insert("orientation_mode".into(), serde_json::json!(self.get_orientation_mode().as_str()));
                    obj.insert("portrait".into(), serde_json::json!(self.get_portrait()));
                    obj.insert("orient_settle".into(), serde_json::json!(self.get_orient_settle_progress()));
                    obj.insert("viewport_width".into(), serde_json::json!(sz.width));
                    obj.insert("viewport_height".into(), serde_json::json!(sz.height));
                    obj.insert("mirror_active".into(), serde_json::json!(self.get_page().as_str() == "mirror"));
                    obj.insert("mirror_frames".into(), serde_json::json!(crate::quack_qa::mirror_frames_count()));
                    obj.insert("youtube_frames".into(), serde_json::json!(crate::quack_qa::youtube_frames_count()));
                    obj.insert("family_sprites".into(), serde_json::Value::Array(family_sprites));
                    obj.insert("home_tiles".into(), serde_json::Value::Array(home_tiles));
                    obj.insert("cameras_available".into(), serde_json::json!(self.get_cameras_available()));
                    obj.insert("camera_streaming".into(), serde_json::json!(self.get_camera_streaming()));
                    obj.insert("music_playing".into(), serde_json::json!(self.get_music_playing()));
                    obj.insert("music_paused".into(), serde_json::json!(self.get_music_paused()));
                    obj.insert("music_lyrics_open".into(), serde_json::json!(self.get_music_lyrics_open()));
                    obj.insert("music_lyric_current".into(), serde_json::json!(self.get_music_lyric_current().as_str()));
                    obj.insert("music_lyrics_is_plain".into(), serde_json::json!(self.get_music_lyrics_is_plain()));
                    obj.insert("music_lyrics_available".into(), serde_json::json!(self.get_music_lyrics_available()));
                    obj.insert("now_playing_mini_pill_visible".into(), serde_json::json!(self.get_qa_now_playing_mini_pill_visible()));
                    obj.insert("now_playing_mini_pill_text".into(), serde_json::json!(self.get_qa_now_playing_mini_pill_text().as_str()));
                    obj.insert("timer_count".into(), serde_json::json!(
                        self.get_timer_rows().row_count() + self.get_quack_timer_rows().row_count()
                    ));
                    obj.insert("active_timer_glance_text".into(), serde_json::json!(self.get_active_timer_glance_text().as_str()));
                    obj.insert("active_timer_glance_urgent".into(), serde_json::json!(self.get_active_timer_glance_urgent()));
                    obj.insert("active_timer_glance_visible".into(), serde_json::json!(self.get_qa_timer_glance_visible()));
                    obj.insert("stop_word_enabled".into(), serde_json::json!(self.get_stop_word_enabled()));
                    let active_slot_obj = if self.get_quack_screensaver_active_slot() == 0 {
                        self.get_quack_screensaver_slot_a()
                    } else {
                        self.get_quack_screensaver_slot_b()
                    };
                    obj.insert("screensaver_active".into(), serde_json::json!(self.get_quack_screensaver_active()));
                    obj.insert("screensaver_paused".into(), serde_json::json!(self.get_quack_screensaver_paused()));
                    obj.insert("screensaver_motion_paused".into(), serde_json::json!(self.get_quack_screensaver_motion_paused()));
                    obj.insert("screensaver_enabled".into(), serde_json::json!(self.get_quack_screensaver_enabled()));
                    obj.insert("screensaver_setup_open".into(), serde_json::json!(self.get_quack_screensaver_setup_open()));
                    obj.insert("screensaver_style".into(), serde_json::json!(self.get_quack_screensaver_style().as_str()));
                    obj.insert("screensaver_slide_gen".into(), serde_json::json!(self.get_quack_screensaver_slide_gen()));
                    obj.insert("screensaver_transition_ms".into(), serde_json::json!(self.get_quack_screensaver_transition_ms()));
                    obj.insert("screensaver_album_count".into(), serde_json::json!(self.get_quack_screensaver_albums().row_count()));
                    obj.insert("screensaver_hidden_count".into(), serde_json::json!(self.get_quack_screensaver_hidden_count()));
                    obj.insert("screensaver_qr_open".into(), serde_json::json!(self.get_quack_screensaver_qr_open()));
                    obj.insert("screensaver_qr_ready".into(), serde_json::json!(
                        self.get_quack_screensaver_qr_open() && self.get_quack_screensaver_qr_image().size().width > 0
                    ));
                    obj.insert("screensaver_summary".into(), serde_json::json!(self.get_quack_screensaver_summary().as_str()));
                    obj.insert("screensaver_on_this_day".into(), serde_json::json!(self.get_quack_screensaver_on_this_day()));
                    obj.insert("screensaver_toast".into(), serde_json::json!(self.get_quack_screensaver_toast().as_str()));
                    obj.insert("screensaver_toast_undoable".into(), serde_json::json!(self.get_quack_screensaver_toast_undoable()));
                    obj.insert("screensaver_memory_badge".into(), serde_json::json!(active_slot_obj.memory_badge.as_str()));
                    obj.insert("screensaver_subtitle".into(), serde_json::json!(active_slot_obj.album_label.as_str()));
                    obj.insert("presence_zone".into(), serde_json::json!(self.get_quack_presence_zone().as_str()));
                    obj.insert("presence_near".into(), serde_json::json!(self.get_quack_presence_near()));
                    obj.insert("standby".into(), serde_json::json!(self.get_standby()));
                    obj.insert("presence_setup_open".into(), serde_json::json!(self.get_quack_presence_setup_open()));
                    obj.insert("presence_auto_wake".into(), serde_json::json!(self.get_quack_presence_auto_wake()));
                    obj.insert("presence_dark_sleep".into(), serde_json::json!(self.get_quack_presence_dark_sleep()));
                    obj.insert("presence_wave_gestures".into(), serde_json::json!(self.get_quack_presence_wave_gestures()));
                    obj.insert("presence_ultrasonic".into(), serde_json::json!(self.get_quack_presence_ultrasonic()));
                    obj.insert("presence_ultrasonic_pet_pause".into(), serde_json::json!(self.get_quack_presence_ultrasonic_pet_pause()));
                    obj.insert("presence_empty_sleep_secs".into(), serde_json::json!(self.get_quack_presence_empty_sleep_secs()));
                    obj.insert("wake_chime".into(), serde_json::json!(self.get_wake_words_chime()));
                    obj.insert("thinking_chime".into(), serde_json::json!(self.get_thinking_chime()));
                    obj.insert("conversation_end_chime".into(), serde_json::json!(self.get_conversation_end_chime()));
                    obj.insert("companion_open".into(), serde_json::json!(self.get_quack_companion_open()));
                    obj.insert("companion_qr_ready".into(), serde_json::json!(self.get_quack_companion_qr_image().size().width > 0));
                    obj.insert("companion_address".into(), serde_json::json!(self.get_quack_companion_address().as_str()));
                    obj.insert("companion_paired_count".into(), serde_json::json!(self.get_quack_companion_paired_count()));
                    obj.insert("companion_linked_count".into(), serde_json::json!(self.get_quack_companion_linked_count()));
                    obj.insert("companion_pending_open".into(), serde_json::json!(self.get_quack_companion_pending_open()));
                    obj.insert("companion_pending_code".into(), serde_json::json!(self.get_quack_companion_pending_code().as_str()));
                    obj.insert("companion_pending_device".into(), serde_json::json!(self.get_quack_companion_pending_device().as_str()));
                    obj.insert("voice_configured".into(), serde_json::json!(self.get_quack_voice_configured()));
                    // A recording keeps live content (such as the voice wave) animating.
                    // Report completed panel transitions independently of the render loop.
                    obj.insert("transitions_settled".into(), serde_json::json!(self.get_qa_transitions_settled()));
                    obj.insert("voice_bar_height".into(), serde_json::json!(self.get_qa_voice_bar_height()));
                    obj.insert("voice_bar_settled".into(), serde_json::json!(self.get_qa_voice_bar_settled()));
                    obj.insert("voice_tool_text".into(), serde_json::json!(self.get_voice_tool_text().as_str()));
                    obj.insert("voice_tool_ok".into(), serde_json::json!(self.get_voice_tool_ok()));
                    obj.insert("voice_tool_undo_shown".into(), serde_json::json!(self.get_voice_tool_undo_shown()));
                    obj.insert("voice_tool_pill_visible".into(), serde_json::json!(self.get_qa_voice_tool_pill_visible()));
                    obj.insert("calendar_glance_shown".into(), serde_json::json!(self.get_calendar_glance_shown()));
                    obj.insert("calendar_glance_kind".into(), serde_json::json!(self.get_calendar_glance_kind().as_str()));
                    obj.insert("calendar_glance_title".into(), serde_json::json!(self.get_calendar_glance_title().as_str()));
                    obj.insert("calendar_glance_when".into(), serde_json::json!(self.get_calendar_glance_when().as_str()));
                    obj.insert("canvas_active".into(), serde_json::json!(self.get_quack_canvas_active()));
                    obj.insert("canvas_title".into(), serde_json::json!(self.get_quack_canvas_title().as_str()));
                    obj.insert("canvas_tier".into(), serde_json::json!(self.get_quack_canvas_tier().as_str()));
                    obj.insert("canvas_template_kind".into(), serde_json::json!(self.get_quack_canvas_template_kind().as_str()));
                    obj.insert("canvas_score".into(), serde_json::json!(self.get_quack_canvas_score()));
                    obj.insert("canvas_total_rounds".into(), serde_json::json!(self.get_quack_canvas_total_rounds()));
                    obj.insert("canvas_completed".into(), serde_json::json!(self.get_quack_canvas_completed()));
                    obj.insert("canvas_stay_on".into(), serde_json::json!(self.canvas_stay_on()));
                    obj.insert("canvas_parked".into(), serde_json::json!(self.get_quack_board().parked));
                    obj.insert("canvas_loading".into(), serde_json::json!(self.get_quack_board().loading));
                    obj.insert("screen_overlay".into(), serde_json::json!(self.get_screen_overlay().as_str()));
                    obj.insert("play_cards_count".into(), serde_json::json!(self.get_quack_play_cards().row_count()));
                    obj.insert("weather_ready".into(), serde_json::json!(self.get_quack_weather_ready()));
                    obj.insert("weather_ambient_moment".into(), serde_json::json!(self.get_quack_weather_ambient_moment()));
                    obj.insert("weather_condition".into(), serde_json::json!(self.get_quack_weather_condition_kind().to_string()));
                    obj.insert("weather_location".into(), serde_json::json!(self.get_quack_weather_location().to_string()));
                }
                snap
            }

            #[cfg(feature = "qa")]
            fn qa_ui_tree(&self) -> (serde_json::Value, std::collections::HashMap<String, [f32; 4]>) {
                crate::quack_qa::collect_ui_tree(self)
            }

            fn get_page(&self) -> String {
                $m::CompanionWindow::get_page(self).into()
            }
            fn get_screen_overlay(&self) -> String {
                $m::CompanionWindow::get_screen_overlay(self).into()
            }
            fn get_screen_options(&self) -> Vec<String> {
                (0..self.get_screen_option_count().min(12))
                    .map(|i| self.invoke_screen_option(i))
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            }
            fn camera_wall_closed(&self) {
                $m::CompanionWindow::invoke_camera_wall_closed(self);
            }
            fn get_dialog(&self) -> String {
                $m::CompanionWindow::get_dialog(self).into()
            }
            fn set_dialog(&self, s: &str) {
                $m::CompanionWindow::set_dialog(self, s.into())
            }
            fn request_quack_restart(&self) {
                self.invoke_request_quack_restart();
            }
            fn on_quack_restart_confirmed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_restart_confirmed(self, f)
            }
            fn set_pose(&self, i: Image) {
                $m::CompanionWindow::set_pose(self, i)
            }
            fn set_sounds_view(&self, title: &str, background: Color, pose: Image, rect: [f32; 4]) {
                self.set_sounds_title(title.into());
                self.set_sounds_background(background);
                self.set_sounds_pose(pose);
                self.set_sounds_x(rect[0]);
                self.set_sounds_y(rect[1]);
                self.set_sounds_width(rect[2]);
                self.set_sounds_height(rect[3]);
            }
            fn set_sounds_gesture(&self, image: Image) {
                self.set_sounds_frame(image);
            }
            fn set_error_pose(&self, i: Image) {
                $m::CompanionWindow::set_error_pose(self, i)
            }
            fn set_announcing(&self, on: bool) {
                $m::CompanionWindow::set_announcing(self, on)
            }
            fn set_frame(&self, i: Image) {
                $m::CompanionWindow::set_frame(self, i)
            }
            fn set_frame_rect(&self, x: f32, y: f32, w: f32, h: f32) {
                $m::CompanionWindow::set_frame_x(self, x);
                $m::CompanionWindow::set_frame_y(self, y);
                $m::CompanionWindow::set_frame_width(self, w);
                $m::CompanionWindow::set_frame_height(self, h);
            }
            fn set_character_name(&self, s: &str) {
                $m::CompanionWindow::set_character_name(self, s.into())
            }
            fn set_character_background(&self, c: Color) {
                $m::CompanionWindow::set_character_background(self, c)
            }
            fn set_character_scale(&self, scale: f32) {
                $m::CompanionWindow::set_character_scale(self, scale)
            }
            fn set_color_listening(&self, c: Color) {
                $m::CompanionWindow::set_color_listening(self, c)
            }
            fn set_color_thinking(&self, c: Color) {
                $m::CompanionWindow::set_color_thinking(self, c)
            }
            fn set_color_speaking(&self, c: Color) {
                $m::CompanionWindow::set_color_speaking(self, c)
            }
            fn set_color_error(&self, c: Color) {
                $m::CompanionWindow::set_color_error(self, c)
            }
            fn set_phrase_listening(&self, s: &str) {
                $m::CompanionWindow::set_phrase_listening(self, s.into())
            }
            fn set_phrase_thinking(&self, s: &str) {
                $m::CompanionWindow::set_phrase_thinking(self, s.into())
            }
            fn set_phrase_error(&self, s: &str) {
                $m::CompanionWindow::set_phrase_error(self, s.into())
            }
            fn set_phrase_idle(&self, s: &str) {
                $m::CompanionWindow::set_phrase_idle(self, s.into())
            }
            fn set_phrase_starting(&self, s: &str) {
                $m::CompanionWindow::set_phrase_starting(self, s.into())
            }
            fn set_words(&self, f: &dyn Fn(&str) -> String) {
                use $m::Words;
                let w = words!(
                    Words,
                    f,
                    talk,
                    stop,
                    ok,
                    conversations,
                    current_thread,
                    read_thread,
                    keep_reading,
                    music,
                    timers_alarms,
                    new_timer,
                    new_alarm,
                    start,
                    save,
                    cancel,
                    restart_quack,
                    restart,
                    restart_question,
                    restart_text,
                    close,
                    retry,
                    later,
                    start_over,
                    clear,
                    clear_conversations,
                    clear_question,
                    clear_text,
                    chat_empty,
                    timers_section,
                    alarms_section,
                    timers_empty,
                    alarms_empty,
                    minutes,
                    undo,
                    plus_minute,
                    timer_finished,
                    touch_to_stop,
                    say_or_touch_to_stop,
                    section_device,
                    brains,
                    save_conversations,
                    save_conversations_help,
                    chat_saving_off,
                    volume,
                    screen,
                    info,
                    suspend_row,
                    suspend_hint,
                    night_mode,
                    night_from,
                    night_to,
                    night_hint,
                    home_compact,
                    false_wake,
                    home_compact_off,
                    home_compact_on,
                    wake_sensitivity,
                    wake_less,
                    wake_normal,
                    wake_more,
                    setup_title,
                    setup_subtitle,
                    setup_step1,
                    setup_step2,
                    setup_step3,
                    ha_unavailable,
                    ha_unavailable_text,
                    error_hint,
                    alarm,
                    reminders_section,
                    ha_intro,
                    ha_configure,
                    ha_check,
                    ha_repair,
                    ha_unlink,
                    ha_unlink_question,
                    ha_working_short,
                    ha_working,
                    ha_working_wait,
                    mirror,
                    mirror_back,
                    mirror_waiting,
                    mirror_stop,
                    first_welcome,
                    yes,
                    no,
                    ask_executing,
                    camera,
                    camera_shoot,
                    camera_covered,
                    camera_starting,
                    photos,
                    photos_empty,
                    photo_delete,
                    photo_delete_question,
                    dnd,
                );
                $m::CompanionWindow::set_t(self, w)
            }
            fn set_day_letters(&self, letters: &[String]) {
                let v: Vec<slint::SharedString> = letters.iter().map(|s| s.into()).collect();
                $m::CompanionWindow::set_day_letters(self, model!(v))
            }
            fn set_mouth(&self, x: f32, y: f32, w: f32, h: f32) {
                $m::CompanionWindow::set_mouth_x(self, x);
                $m::CompanionWindow::set_mouth_y(self, y);
                $m::CompanionWindow::set_mouth_width(self, w);
                $m::CompanionWindow::set_mouth_height(self, h);
            }
            fn set_clock(&self, s: &str) {
                $m::CompanionWindow::set_clock(self, s.into());
                if let Some((hh, mm)) = s.split_once(':') {
                    $m::CompanionWindow::set_clock_hours(self, hh.into());
                    $m::CompanionWindow::set_clock_minutes(self, mm.into());
                }
            }
            fn get_clock(&self) -> String {
                $m::CompanionWindow::get_clock(self).into()
            }
            fn set_gpu_renderer(&self, gpu: bool) {
                $m::CompanionWindow::set_gpu_renderer(self, gpu)
            }
            fn set_flip_debug(&self, t: f32, prev_minutes: &str) {
                $m::CompanionWindow::set_flip_debug_t(self, t);
                $m::CompanionWindow::set_flip_debug_prev_minutes(self, prev_minutes.into());
            }
            fn set_standby_debug_t(&self, t: f32) {
                $m::CompanionWindow::set_standby_debug_t(self, t);
            }
            fn set_startup_welcome(&self, t: f32, rms: f32) {
                $m::CompanionWindow::set_startup_t(self, t);
                $m::CompanionWindow::set_startup_rms(self, rms);
            }
            fn on_startup_dismissed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_startup_dismissed(self, f);
            }
            fn set_date(&self, s: &str) {
                $m::CompanionWindow::set_date(self, s.into())
            }
            fn set_weather(&self, w: Option<(&str, &str, &str)>) {
                $m::CompanionWindow::set_weather_shown(self, w.is_some());
                if let Some((kind, condition, temperature)) = w {
                    $m::CompanionWindow::set_weather_kind(self, kind.into());
                    $m::CompanionWindow::set_weather_condition(self, condition.into());
                    $m::CompanionWindow::set_temperature(self, temperature.into());
                }
            }
            fn set_cards(&self, cards: &[CardView]) {
                let v: Vec<$m::CardRow> = cards
                    .iter()
                    .map(|c| $m::CardRow {
                        kind: c.kind.into(),
                        title: c.title.as_str().into(),
                        text: c.text.as_str().into(),
                        left: c.left.as_str().into(),
                        remaining: c.remaining,
                        paused: c.paused,
                    })
                    .collect();
                set_keyed_rows!($m, self, CardRow, v, get_cards, set_cards, kind, title, text);
            }
            fn set_starting(&self, starting: bool) {
                $m::CompanionWindow::set_starting(self, starting)
            }
            fn set_still(&self, still: bool) {
                $m::CompanionWindow::set_still(self, still)
            }
            fn get_still(&self) -> bool {
                $m::CompanionWindow::get_still(self)
            }
            fn wave_rms(&self) -> f32 {
                let current = $m::CompanionWindow::get_wave(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<f32>>() {
                    let count = vm.row_count();
                    if count == 0 {
                        return 0.0;
                    }
                    let sum: f32 = (0..count).filter_map(|i| vm.row_data(i)).sum();
                    return (sum / count as f32).clamp(0.0, 1.0);
                }
                0.0
            }
            fn screensaver_night(&self) -> bool {
                self.get_is_night()
            }
            fn set_night(&self, on: bool, line: &str, alarm: bool) {
                $m::CompanionWindow::set_night(self, on);
                sync_night_palette(self);
                $m::CompanionWindow::set_night_line(self, line.into());
                $m::CompanionWindow::set_night_alarm(self, alarm);
            }
            fn set_heard(&self, s: &str) {
                $m::CompanionWindow::set_heard(self, format_voice_bar_preview(s).into())
            }
            fn set_answer(&self, s: &str) {
                $m::CompanionWindow::set_answer(self, format_voice_bar_preview(s).into())
            }
            fn set_wave(&self, bars: &[f32]) {
                // Update the existing model row by row (only the bars redraw); replace it when
                // its length differs.
                let current = $m::CompanionWindow::get_wave(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<f32>>() {
                    if vm.row_count() == bars.len() {
                        for (i, v) in bars.iter().enumerate() {
                            if vm.row_data(i) != Some(*v) {
                                vm.set_row_data(i, *v);
                            }
                        }
                        return;
                    }
                }
                $m::CompanionWindow::set_wave(self, model!(bars.to_vec()))
            }
            fn set_notice(&self, shown: bool, title: &str, text: &str, when: &str, later: &str) {
                $m::CompanionWindow::set_notice_title(self, title.into());
                $m::CompanionWindow::set_notice_text(self, text.into());
                $m::CompanionWindow::set_notice_when(self, when.into());
                $m::CompanionWindow::set_notice_later(self, later.into());
                $m::CompanionWindow::set_notice_shown(self, shown);
            }
            fn set_ringing(&self, name: &str, since: &str, alarm: bool) {
                $m::CompanionWindow::set_ringing_name(self, name.into());
                $m::CompanionWindow::set_ringing_since(self, since.into());
                $m::CompanionWindow::set_ringing_alarm(self, alarm);
            }
            fn set_stop_word_enabled(&self, enabled: bool) {
                $m::CompanionWindow::set_stop_word_enabled(self, enabled);
            }
            fn set_chat(&self, rows: &[(String, String)]) {
                let open_id = $m::CompanionWindow::get_chat_open_session_id(self);
                if !open_id.is_empty() && rows.first().is_some_and(|(k, _)| k == "card") {
                    let matched_meta = rows
                        .chunks(4)
                        .take_while(|chunk| chunk.len() == 4 && chunk[0].0 == "card")
                        .find(|chunk| chunk[3].0 == "card-id" && chunk[3].1 == open_id.as_str())
                        .map(|chunk| chunk[1].1.as_str());
                    if let Some(meta) = matched_meta {
                        $m::CompanionWindow::set_chat_open_session_meta(
                            self,
                            format_thread_text(meta).into(),
                        );
                    } else {
                        $m::CompanionWindow::set_chat_open_session_id(self, "".into());
                        $m::CompanionWindow::set_chat_open_session_title(self, "".into());
                        $m::CompanionWindow::set_chat_open_session_meta(self, "".into());
                    }
                }
                let formatted: Vec<$m::ChatRow> = rows
                    .iter()
                    .map(|(k, t)| $m::ChatRow {
                        kind: k.into(),
                        text: if k == "card-id" {
                            t.into()
                        } else {
                            format_thread_text(t).into()
                        },
                    })
                    .collect();
                let current = $m::CompanionWindow::get_chat(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<$m::ChatRow>>() {
                    sync_chat_row_model(vm, formatted);
                } else {
                    $m::CompanionWindow::set_chat(self, model!(formatted));
                }
            }
            fn set_dialogue_thread(&self, rows: &[(String, String)]) {
                let formatted: Vec<$m::ChatRow> = rows
                    .iter()
                    .map(|(kind, text)| $m::ChatRow {
                        kind: kind.into(),
                        text: format_thread_text(text).into(),
                    })
                    .collect();
                let current = $m::CompanionWindow::get_dialogue_thread(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<$m::ChatRow>>() {
                    sync_chat_row_model(vm, formatted);
                } else {
                    $m::CompanionWindow::set_dialogue_thread(self, model!(formatted));
                }
            }
            fn set_voice_thread_open(&self, open: bool) {
                $m::CompanionWindow::set_voice_thread_open(self, open);
            }
            fn set_voice_keep_reading(&self, keep: bool) {
                $m::CompanionWindow::set_voice_keep_reading(self, keep);
            }
            fn is_voice_bar_settled(&self) -> bool {
                $m::CompanionWindow::get_qa_voice_bar_settled(self)
            }
            fn is_transitions_settled(&self) -> bool {
                $m::CompanionWindow::get_qa_transitions_settled(self)
            }
            fn is_startup_welcome_active(&self) -> bool {
                $m::CompanionWindow::get_startup_t(self) >= 0.0
            }
            fn is_youtube_actively_playing(&self) -> bool {
                $m::CompanionWindow::get_youtube_playing(self)
                    && !$m::CompanionWindow::get_youtube_paused(self)
            }
            fn is_wake_enroll_open(&self) -> bool {
                $m::CompanionWindow::get_wake_enroll_open(self)
            }
            fn is_canvas_active(&self) -> bool {
                $m::CompanionWindow::get_quack_canvas_active(self)
            }
            fn canvas_stay_on(&self) -> bool {
                self.get_quack_canvas_active() && self.get_quack_canvas_stay_on()
                    && !self.get_is_night() && self.get_quack_focus_mode() != "sleep"
            }
            fn is_sounds_overlay_active(&self) -> bool {
                $m::CompanionWindow::get_sounds_fullbleed(self)
            }
            fn set_timer_rows(&self, rows: &[TimerLineView]) {
                set_timer_model!($m, self, rows, get_timer_rows, set_timer_rows);
                let quack_rows = self.get_quack_timer_rows_vec();
                let (index, urgent_dock) = home_timer(rows, &quack_rows);
                self.set_primary_index(index);
                self.set_home_timer_urgent(urgent_dock);
                let (text, urgent) = format_active_timer_glance(rows, &quack_rows);
                self.set_active_timer_glance(&text, urgent);
            }
            fn get_timer_rows_vec(&self) -> Vec<TimerLineView> {
                $m::CompanionWindow::get_timer_rows(self)
                    .iter()
                    .map(|r| TimerLineView {
                        id: r.id.into(),
                        name: r.name.into(),
                        detail: r.detail.into(),
                        left: r.left.into(),
                        remaining: r.remaining,
                        paused: r.paused,
                    })
                    .collect()
            }
            fn set_quack_timer_rows(&self, rows: &[TimerLineView]) {
                set_timer_model!($m, self, rows, get_quack_timer_rows, set_quack_timer_rows);
                let core_rows = self.get_timer_rows_vec();
                let (index, urgent_dock) = home_timer(&core_rows, rows);
                self.set_primary_index(index);
                self.set_home_timer_urgent(urgent_dock);
                let (text, urgent) = format_active_timer_glance(&core_rows, rows);
                self.set_active_timer_glance(&text, urgent);
            }
            fn get_quack_timer_rows_vec(&self) -> Vec<TimerLineView> {
                $m::CompanionWindow::get_quack_timer_rows(self)
                    .iter()
                    .map(|r| TimerLineView {
                        id: r.id.into(),
                        name: r.name.into(),
                        detail: r.detail.into(),
                        left: r.left.into(),
                        remaining: r.remaining,
                        paused: r.paused,
                    })
                    .collect()
            }
            fn set_active_timer_glance(&self, text: &str, urgent: bool) {
                $m::CompanionWindow::set_active_timer_glance_text(self, text.into());
                $m::CompanionWindow::set_active_timer_glance_urgent(self, urgent);
            }
            fn set_alarm_rows(&self, rows: &[AlarmLineView]) {
                let v: Vec<$m::AlarmRow> = rows
                    .iter()
                    .map(|r| $m::AlarmRow {
                        id: r.id as i32,
                        time: r.time.as_str().into(),
                        days: r.days.as_str().into(),
                        on: r.on,
                    })
                    .collect();
                set_keyed_rows!($m, self, AlarmRow, v, get_alarm_rows, set_alarm_rows, id, on);
            }
            fn set_undo(&self, text: &str) {
                $m::CompanionWindow::set_undo_text(self, text.into())
            }
            fn set_settings_values(&self, v: &SettingsView) {
                $m::CompanionWindow::set_brains(self, v.brains.as_str().into());
                $m::CompanionWindow::set_ha_status(self, v.ha_status.as_str().into());
                $m::CompanionWindow::set_version(self, v.version.as_str().into());
                $m::CompanionWindow::set_screen_status(self, v.screen_status.as_str().into());
                $m::CompanionWindow::set_save_chat(self, v.save_chat);
                $m::CompanionWindow::set_night_on(self, v.night_on);
                $m::CompanionWindow::set_night_start(self, v.night_start as i32);
                $m::CompanionWindow::set_night_end(self, v.night_end as i32);
            }
            fn set_setup(&self, wifi: &str, ha: &str) {
                $m::CompanionWindow::set_setup_wifi(self, wifi.into());
                $m::CompanionWindow::set_setup_ha(self, ha.into());
            }
            fn set_setup_link(&self, qr: Option<Image>, status: &str, linked: bool) {
                if let Some(q) = qr {
                    $m::CompanionWindow::set_setup_qr(self, q);
                }
                $m::CompanionWindow::set_setup_status(self, status.into());
                $m::CompanionWindow::set_setup_linked(self, linked);
            }
            fn get_music_active(&self) -> bool {
                $m::CompanionWindow::get_music_playing(self)
            }
            fn get_music_title(&self) -> String {
                $m::CompanionWindow::get_music_title(self).into()
            }
            fn get_music_artist(&self) -> String {
                $m::CompanionWindow::get_music_artist(self).into()
            }
            fn get_music_source(&self) -> String {
                $m::CompanionWindow::get_music_source(self).into()
            }
            fn get_music_paused(&self) -> bool {
                $m::CompanionWindow::get_music_paused(self)
            }
            fn get_music_control_target(&self) -> String {
                $m::CompanionWindow::get_music_control_target(self).into()
            }
            fn set_music_control_target(&self, target: &str) {
                $m::CompanionWindow::set_music_control_target(self, target.into())
            }
            fn set_music(&self, m: Option<&MusicView>) {
                $m::CompanionWindow::set_music_playing(self, m.is_some());
                if let Some(m) = m {
                    $m::CompanionWindow::set_music_title(self, m.title.as_str().into());
                    $m::CompanionWindow::set_music_artist(self, m.artist.as_str().into());
                    $m::CompanionWindow::set_music_album(self, m.album.as_str().into());
                    $m::CompanionWindow::set_music_source(self, m.source.as_str().into());
                }
            }
            fn set_settings_open(&self, open: bool) {
                $m::CompanionWindow::set_settings_open(self, open);
                if !open {
                    $m::CompanionWindow::set_dialog(self, "".into());
                }
            }
            fn set_notifications_hidden(&self, hidden: bool) {
                $m::CompanionWindow::set_notifications_hidden(self, hidden)
            }
            fn set_control(
                &self,
                open: bool,
                tiles: &[control::ControlTileView],
                brightness: u8,
                auto: bool,
                auto_label: &str,
            ) {
                use $m::ControlRow;
                let rows: Vec<ControlRow> = tiles
                    .iter()
                    .map(|t| ControlRow {
                        key: t.key.into(),
                        label: t.label.as_str().into(),
                        status: t.status.as_str().into(),
                        on: t.on,
                        enabled: t.enabled,
                        tappable: t.tappable,
                    })
                    .collect();
                // A late status refresh should not rebuild every visible
                // ControlTile or invalidate its render resources.
                let current = $m::CompanionWindow::get_control_tiles(self);
                if let Some(model) = current.as_any().downcast_ref::<VecModel<ControlRow>>()
                    && current.row_count() == rows.len()
                    && current.iter().zip(&rows).all(|(old, new)| old.key == new.key)
                {
                    for (index, row) in rows.into_iter().enumerate() {
                        if model.row_data(index).as_ref() != Some(&row) {
                            model.set_row_data(index, row);
                        }
                    }
                } else {
                    $m::CompanionWindow::set_control_tiles(self, model!(rows));
                }
                $m::CompanionWindow::set_brightness(self, brightness as i32);
                $m::CompanionWindow::set_brightness_auto(self, auto);
                $m::CompanionWindow::set_brightness_label(self, auto_label.into());
                $m::CompanionWindow::set_control_open(self, open);
            }
            fn set_control_open(&self, open: bool) {
                $m::CompanionWindow::set_control_open(self, open)
            }
            fn get_control_open(&self) -> bool {
                $m::CompanionWindow::get_control_open(self)
            }
            fn set_music_cover(&self, cover: Option<Image>, paused: bool) {
                let cover = cover.unwrap_or_default();
                $m::CompanionWindow::set_music_tint(self, artwork_tint(&cover));
                $m::CompanionWindow::set_music_cover(self, cover);
                $m::CompanionWindow::set_music_paused(self, paused);
            }
            fn set_photo(&self, photo: Image, caption: &str) {
                $m::CompanionWindow::set_photo(self, photo);
                $m::CompanionWindow::set_photo_caption(self, caption.into());
            }
            fn on_photo_delete(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_photo_delete(self, f)
            }
            fn set_camera(&self, frame: Option<Image>, state: &str, count: &str) {
                if let Some(f) = frame {
                    $m::CompanionWindow::set_camera_frame(self, f);
                }
                $m::CompanionWindow::set_camera_state(self, state.into());
                $m::CompanionWindow::set_camera_count(self, count.into());
            }
            fn set_camera_caption(&self, caption: &str) {
                $m::CompanionWindow::set_camera_caption(self, caption.into())
            }
            fn set_photo_thumbs(&self, thumbs: Vec<(Image, String)>, loading: bool) {
                let rows = thumbs.into_iter().map(|(picture, caption)| $m::LocalPhotoThumb {
                    picture, caption: caption.into(),
                }).collect::<Vec<_>>();
                $m::CompanionWindow::set_photo_thumbs(self, model!(rows));
                $m::CompanionWindow::set_photos_loading(self, loading);
            }
            fn on_camera_shoot(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_camera_shoot(self, f)
            }
            fn on_photo_open(&self, f: impl Fn(usize) + 'static) {
                $m::CompanionWindow::on_photo_open(self, move |i| f(i.max(0) as usize))
            }
            fn on_control_tile(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_control_tile(self, move |k| f(k.into()))
            }
            fn on_control_refresh(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_control_refresh(self, f);
            }
            fn on_focus_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_focus_changed(self, move |mode| f(mode.into()));
            }
            fn set_volume_level(&self, percent: u8) {
                $m::CompanionWindow::set_volume(self, i32::from(percent));
            }
            fn set_alarm_volume(&self, percent: u8) {
                $m::CompanionWindow::set_alarm_volume(self, i32::from(percent.clamp(30, 100)));
            }
            fn set_volume_settings(&self, percent: u8, revision: i32, can_undo: bool) {
                $m::CompanionWindow::set_quack_volume(self, i32::from(percent));
                $m::CompanionWindow::set_quack_settings_revision(self, revision);
                $m::CompanionWindow::set_quack_settings_can_undo(self, can_undo);
            }
            fn set_sounds_pinned(&self, pinned: bool) {
                $m::CompanionWindow::set_sounds_pinned(self, pinned);
            }
            fn on_sounds_active_pin_toggled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_sounds_active_pin_toggled(self, f);
            }
            fn set_cameras_available(&self, available: bool) {
                $m::CompanionWindow::set_cameras_available(self, available);
            }
            fn on_camera_action(&self, f: impl Fn(String, i32, String) + 'static) {
                $m::CompanionWindow::on_camera_action(self, move |action, slot, name| {
                    f(action.to_string(), slot, name.to_string());
                });
            }
            #[cfg(target_os = "linux")]
            fn set_camera_wall(&self, view: &crate::cameras::CameraWallView) {
                let rows = view.tiles.iter().map(|tile| $m::CameraTile {
                    id: tile.id.as_str().into(),
                    name: tile.name.as_str().into(),
                    status: tile.status.as_str().into(),
                    frame: tile.frame.clone().map(Image::from_rgba8).unwrap_or_default(),
                    has_frame: tile.frame.is_some(),
                    has_audio: tile.has_audio,
                    unmuted: tile.unmuted,
                    retry_seconds: tile.retry_seconds,
                }).collect::<Vec<_>>();
                let choices = view.choices.iter().map(|choice| $m::CameraChoice {
                    id: choice.id.as_str().into(),
                    name: choice.name.as_str().into(),
                    room: choice.room.as_str().into(),
                    show_room_header: choice.show_room_header,
                    badge: choice.badge.as_str().into(),
                    status: choice.status.as_str().into(),
                    thumbnail: choice.thumbnail.clone().map(Image::from_rgba8).unwrap_or_default(),
                    has_thumbnail: choice.thumbnail.is_some(),
                }).collect::<Vec<_>>();
                let presets = view.presets.iter().map(|preset| $m::CameraPresetItem {
                    id: preset.id.as_str().into(),
                    name: preset.name.as_str().into(),
                    count: preset.slots.iter().filter(|slot| !slot.is_empty()).count() as i32,
                }).collect::<Vec<_>>();
                $m::CompanionWindow::set_camera_wall_tiles(self, model!(rows));
                $m::CompanionWindow::set_camera_wall_choices(self, model!(choices));
                $m::CompanionWindow::set_camera_wall_presets(self, model!(presets));
                $m::CompanionWindow::set_camera_wall_layout(self, view.layout as i32);
                $m::CompanionWindow::set_camera_wall_monitor(self, view.constant_monitor);
            }
            fn show_pack_ready(&self, announcement: &str) {
                $m::CompanionWindow::invoke_show_pack_ready(self, announcement.into());
            }
            fn set_dial_name(&self, name: &str) {
                $m::CompanionWindow::set_youtube_dial_name(self, name.into());
            }
            fn set_youtube_tv_code(&self, code: &str) {
                if $m::CompanionWindow::get_youtube_tv_code(self).as_str() == code { return; }
                let digits: String = code.chars().filter(|c| !c.is_whitespace()).collect();
                let groups = if digits.len() == 12 && digits.bytes().all(|b| b.is_ascii_digit()) {
                    (0..12).step_by(3).map(|i| slint::SharedString::from(&digits[i..i + 3])).collect()
                } else if digits.is_empty() {
                    Vec::new()
                } else {
                    vec![slint::SharedString::from(code)]
                };
                $m::CompanionWindow::set_youtube_code_groups(self, model!(groups));
                $m::CompanionWindow::set_youtube_tv_code(self, code.into());
            }
            fn on_control_opened(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_control_opened(self, f)
            }
            fn on_control_volume(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_control_volume(self, f)
            }
            fn on_control_alarm_volume(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_control_alarm_volume(self, f)
            }
            fn on_control_brightness(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_control_brightness(self, f)
            }
            fn on_control_brightness_auto(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_control_brightness_auto(self, f)
            }
            fn set_mirror(&self, active: bool, source: &str, width: u32, height: u32) {
                $m::CompanionWindow::set_mirror_active(self, active);
                $m::CompanionWindow::set_mirror_source(self, source.into());
                if width > 0 && height > 0 {
                    $m::CompanionWindow::set_mirror_frame_width(self, width as f32);
                    $m::CompanionWindow::set_mirror_frame_height(self, height as f32);
                }
            }
            fn set_mirror_frame(&self, frame: Image) {
                $m::CompanionWindow::set_mirror_frame(self, frame)
            }
            fn set_mirror_freeze(&self, t: f32) {
                $m::CompanionWindow::set_mirror_freeze(self, t)
            }
            fn set_mirror_chrome(&self, shown: bool) {
                $m::CompanionWindow::set_mirror_chrome(self, shown)
            }
            fn set_mirror_transport(&self, transport: Option<crate::airplay::VideoTransport>) {
                let Some(v) = transport else {
                    $m::CompanionWindow::set_mirror_session(self, "".into());
                    $m::CompanionWindow::set_mirror_seekable(self, false);
                    return;
                };
                $m::CompanionWindow::set_mirror_session(self, v.session.to_string().into());
                $m::CompanionWindow::set_mirror_seekable(self, v.seekable);
                $m::CompanionWindow::set_mirror_playing(self, v.playing);
                $m::CompanionWindow::set_mirror_progress(self, v.position / v.duration);
                $m::CompanionWindow::set_mirror_elapsed(self, mirror::format_time(v.position).into());
                $m::CompanionWindow::set_mirror_duration(self, mirror::format_time(v.duration).into());
            }
            fn on_mirror_action(&self, f: impl Fn(u64, crate::airplay::VideoAction) + 'static) {
                use crate::airplay::VideoAction;
                $m::CompanionWindow::on_mirror_action(self, move |session, action, fraction| {
                    let Ok(session) = session.parse() else { return };
                    let action = match action {
                        0 => VideoAction::Toggle,
                        -10 => VideoAction::BackTen,
                        10 => VideoAction::ForwardTen,
                        1 if fraction.is_finite() && (0.0..=1.0).contains(&fraction) => {
                            VideoAction::Seek((fraction * 10_000.0).round() as u16)
                        }
                        _ => return,
                    };
                    f(session, action);
                });
            }
            fn on_mirror_poked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_mirror_poked(self, f)
            }
            fn on_music_toggle(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_music_toggle(self, f)
            }
            fn on_music_next(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_music_next(self, f)
            }
            fn on_ready_dismissed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ready_dismissed(self, f)
            }
            fn on_mirror_stop(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_mirror_stop(self, f)
            }
            fn on_music_previous(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_music_previous(self, f)
            }
            fn get_volume_shown(&self) -> bool {
                $m::CompanionWindow::get_volume_shown(self)
            }
            fn set_volume_shown(&self, shown: bool) {
                $m::CompanionWindow::set_volume_shown(self, shown);
            }
            fn set_volume_hud(&self, percent: u8, muted: bool) {
                $m::CompanionWindow::set_volume_hud_percent(self, i32::from(percent));
                $m::CompanionWindow::set_volume_hud_muted(self, muted);
            }
            fn on_volume_hud_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_volume_hud_changed(self, f)
            }
            fn on_volume_hud_mute_toggled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_volume_hud_mute_toggled(self, f)
            }
            fn on_volume_hud_toggled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_volume_hud_toggled(self, f)
            }
            fn on_volume_hud_drag_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_volume_hud_drag_changed(self, f)
            }
            fn get_brightness_shown(&self) -> bool {
                $m::CompanionWindow::get_brightness_shown(self)
            }
            fn set_brightness_shown(&self, shown: bool) {
                $m::CompanionWindow::set_brightness_shown(self, shown);
            }
            fn set_brightness_hud(&self, percent: u8) {
                $m::CompanionWindow::set_brightness_hud_percent(self, i32::from(percent));
            }
            fn on_brightness_hud_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_brightness_hud_changed(self, f)
            }
            fn on_brightness_hud_drag_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_brightness_hud_drag_changed(self, f)
            }
            fn set_orient_delta_deg(&self, delta_deg: i32) {
                $m::CompanionWindow::set_orient_delta_deg(self, delta_deg);
            }
            fn get_orient_tilt_deg(&self) -> f32 {
                $m::CompanionWindow::get_orient_tilt_deg(self)
            }
            fn get_orient_active_angle_deg(&self) -> f32 {
                $m::CompanionWindow::get_orient_active_angle_deg(self)
            }
            fn get_qa_top_push_inset(&self) -> f32 {
                $m::CompanionWindow::get_qa_top_push_inset(self)
            }
            fn get_qa_volume_hud_inset(&self) -> f32 {
                $m::CompanionWindow::get_qa_volume_hud_inset(self)
            }
            fn get_qa_volume_hud_dragging(&self) -> bool {
                $m::CompanionWindow::get_qa_volume_hud_dragging(self)
            }
            fn get_qa_brightness_hud_inset(&self) -> f32 {
                $m::CompanionWindow::get_qa_brightness_hud_inset(self)
            }
            fn get_qa_brightness_hud_dragging(&self) -> bool {
                $m::CompanionWindow::get_qa_brightness_hud_dragging(self)
            }
            fn get_character_cx(&self) -> f32 {
                $m::CompanionWindow::get_character_cx(self)
            }
            fn get_character_top(&self) -> f32 {
                $m::CompanionWindow::get_character_top(self)
            }
            fn get_character_height(&self) -> f32 {
                $m::CompanionWindow::get_character_height(self)
            }
            fn on_state_changed(&self, f: impl Fn(&Self, String) + 'static) {
                let weak = self.as_weak();
                $m::CompanionWindow::on_state_changed(self, move |s| {
                    if let Some(app) = weak.upgrade() {
                        f(&app, s.into());
                    }
                })
            }
            fn on_page_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_page_changed(self, move |s| f(s.into()))
            }
            fn on_shell_history(&self, f: impl Fn(String, i32, bool) -> String + 'static) {
                $m::CompanionWindow::on_shell_history(self, move |page, direction, commit| {
                    f(page.into(), direction, commit).into()
                })
            }
            fn on_talk_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_talk_clicked(self, f)
            }
            fn on_character_touched(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_character_touched(self, f)
            }
            fn on_stop_clicked(&self, f: impl Fn(&Self) + 'static) {
                let weak = self.as_weak();
                $m::CompanionWindow::on_stop_clicked(self, move || {
                    if let Some(screen) = weak.upgrade() {
                        f(&screen);
                    }
                })
            }
            fn set_false_wake_shown(&self, shown: bool) {
                $m::CompanionWindow::set_false_wake_shown(self, shown)
            }
            fn get_false_wake_shown(&self) -> bool {
                $m::CompanionWindow::get_false_wake_shown(self)
            }
            fn on_false_wake_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_false_wake_clicked(self, f)
            }
            fn on_message_ok(&self, f: impl Fn(usize) + 'static) {
                $m::CompanionWindow::on_message_ok(self, move |i| f(i.max(0) as usize))
            }
            fn on_home_assistant_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_home_assistant_clicked(self, f)
            }
            fn on_volume_key(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_volume_key(self, f)
            }
            fn on_tap(&self, f: impl Fn() + 'static) {
                self.global::<$m::Feedback>().on_tap(f)
            }
            fn on_back_pressed(&self, f: impl Fn() + 'static) {
                self.global::<$m::Feedback>().on_back(f)
            }
            fn on_screenshot_requested(&self, f: impl Fn(&Self) + 'static) {
                let weak = self.as_weak();
                $m::CompanionWindow::on_screenshot_requested(self, move || {
                    if let Some(app) = weak.upgrade() {
                        f(&app);
                    }
                })
            }
            fn on_timer_start(&self, f: impl Fn(u32) + 'static) {
                $m::CompanionWindow::on_timer_start(self, move |m| f(m.max(1) as u32))
            }
            fn on_timer_pause(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_timer_pause(self, move |id| f(id.into()))
            }
            fn on_timer_cancel(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_timer_cancel(self, move |id| f(id.into()))
            }
            fn on_quack_timer_modified(&self, f: impl Fn(String, String) + 'static) {
                $m::CompanionWindow::on_quack_timer_modified(self, move |id, action| f(id.into(), action.into()))
            }
            fn on_quack_timer_created(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_timer_created(self, f)
            }
            fn on_palette_selected(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_palette_selected(self, move |palette| f(palette.into()))
            }
            fn set_ui_language(&self, lang: &str) {
                $m::CompanionWindow::set_ui_lang(self, lang.into());
            }
            fn on_quack_timer_cancel(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_timer_cancel(self, move |id| f(id.into()))
            }
            fn on_undo_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_undo_clicked(self, f)
            }
            fn on_alarm_save(&self, f: impl Fn(u8, u8, u8) + 'static) {
                $m::CompanionWindow::on_alarm_save(self, move |h, m, d| {
                    f(
                        h.clamp(0, 23) as u8,
                        m.clamp(0, 59) as u8,
                        d.clamp(0, 127) as u8,
                    )
                })
            }
            fn on_alarm_toggled(&self, f: impl Fn(u32, bool) + 'static) {
                $m::CompanionWindow::on_alarm_toggled(self, move |id, on| f(id.max(0) as u32, on))
            }
            fn on_alarm_delete(&self, f: impl Fn(u32) + 'static) {
                $m::CompanionWindow::on_alarm_delete(self, move |id| f(id.max(0) as u32))
            }
            fn on_snooze(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_snooze(self, f)
            }
            fn on_notice_ok(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_notice_ok(self, f)
            }
            fn on_notice_snooze(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_notice_snooze(self, f)
            }
            fn on_chat_new(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_chat_new(self, f)
            }
            fn on_chat_clear(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_chat_clear(self, f)
            }
            fn on_save_chat_toggled(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_save_chat_toggled(self, f)
            }
            fn on_night_changed(&self, f: impl Fn(bool, u32, u32) + 'static) {
                $m::CompanionWindow::on_night_changed(self, move |on, a, b| {
                    f(on, a.rem_euclid(24) as u32, b.rem_euclid(24) as u32)
                })
            }
            fn on_setup_later(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_setup_later(self, f)
            }
            fn set_ha_page(&self, v: &HaPageView) {
                let rows: Vec<$m::HaRow> = v
                    .rows
                    .iter()
                    .map(|r| $m::HaRow {
                        id: r.id.as_str().into(),
                        label: r.label.as_str().into(),
                        detail: r.detail.as_str().into(),
                        level: r.level,
                        repair: r.repair,
                    })
                    .collect();
                $m::CompanionWindow::set_ha_rows(self, model!(rows));
                $m::CompanionWindow::set_ha_line(self, v.status.as_str().into());
                $m::CompanionWindow::set_ha_busy(self, v.busy);
                $m::CompanionWindow::set_ha_step(self, v.step.as_str().into());
                $m::CompanionWindow::set_ha_popup(self, v.popup);
                $m::CompanionWindow::set_ha_configured(self, v.configured);
                $m::CompanionWindow::set_ha_done(self, v.done);
            }
            fn on_ha_check(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ha_check(self, f)
            }
            fn on_ha_repair(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_ha_repair(self, move |id| f(id.into()))
            }
            fn on_ha_unlink(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ha_unlink(self, f)
            }
            fn set_done(&self, shown: bool, line: &str, undo: bool) {
                $m::CompanionWindow::set_done_line(self, line.into());
                $m::CompanionWindow::set_done_undo(self, undo);
                $m::CompanionWindow::set_done_shown(self, shown);
            }
            fn set_done_popup(&self, popup: bool, left: f32) {
                $m::CompanionWindow::set_done_left(self, left);
                $m::CompanionWindow::set_done_popup(self, popup);
            }
            fn set_done_parts(&self, name: &str, state: &str) {
                $m::CompanionWindow::set_done_name(self, name.into());
                $m::CompanionWindow::set_done_state(self, state.into());
            }
            fn set_ask(&self, shown: bool, title: &str, text: &str, left: f32) {
                // Only reuse an entire short command verbatim. Longer or conversational
                // questions keep the full prompt and use the localized Confirm action.
                let action = title
                    .strip_suffix('?')
                    .filter(|line| {
                        line.chars().count() <= 24
                            && !line.contains('\n')
                            && ["Open ", "Close ", "Turn on ", "Turn off ", "Lock ", "Unlock "]
                                .iter()
                                .any(|verb| line.starts_with(verb))
                    })
                    .unwrap_or_default();
                $m::CompanionWindow::set_ask_action(self, action.into());
                $m::CompanionWindow::set_ask_text(self, title.into());
                $m::CompanionWindow::set_ask_names(self, text.into());
                $m::CompanionWindow::set_ask_left(self, left);
                $m::CompanionWindow::set_ask_shown(self, shown);
            }
            fn set_ask_left(&self, left: f32) {
                $m::CompanionWindow::set_ask_left(self, left)
            }
            fn set_ask_working(&self, on: bool, title: &str, cancelled: bool) {
                $m::CompanionWindow::set_ask_working_title(self, title.into());
                $m::CompanionWindow::set_ask_cancelled(self, cancelled);
                $m::CompanionWindow::set_ask_working(self, on)
            }
            fn set_done_from_ask(&self, on: bool) {
                $m::CompanionWindow::set_done_from_ask(self, on)
            }
            fn set_dnd(&self, on: bool, line: &str) {
                $m::CompanionWindow::set_dnd_line(self, line.into());
                $m::CompanionWindow::set_dnd(self, on);
            }
            fn set_wifi_level(&self, level: i32) {
                self.global::<$m::Status>().set_wifi_level(level)
            }
            fn set_music_spectrum(&self, bands: &[f32], peaks: &[f32]) {
                $m::CompanionWindow::set_music_bands(self, model!(bands.to_vec()));
                $m::CompanionWindow::set_music_peaks(self, model!(peaks.to_vec()));
            }
            fn set_music_layout(&self, layout: i32) {
                $m::CompanionWindow::set_music_layout(self, layout);
            }
            fn set_home_compact(&self, on: bool) {
                self.global::<$m::Grid>().set_compact(on);
                $m::CompanionWindow::set_home_compact(self, on);
            }
            fn on_home_compact_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_home_compact_changed(self, f)
            }
            fn set_wake_step(&self, step: i32) {
                $m::CompanionWindow::set_wake_step(self, step);
            }
            fn on_wake_step_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_wake_step_changed(self, f)
            }
            fn set_mic_off(&self, on: bool, line: &str) {
                $m::CompanionWindow::set_mic_off_line(self, line.into());
                $m::CompanionWindow::set_mic_off(self, on);
            }
            fn set_mic_hud(&self, shown: bool, on: bool, text: &str) {
                $m::CompanionWindow::set_mic_hud_text(self, text.into());
                $m::CompanionWindow::set_mic_hud_on(self, on);
                $m::CompanionWindow::set_mic_hud_shown(self, shown);
            }
            fn on_done_undo(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_done_undo_clicked(self, f)
            }
            fn on_done_ok(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_done_ok_clicked(self, f)
            }
            fn on_ask_answered(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_ask_answered(self, f)
            }
            fn on_ask_cancel(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ask_cancel(self, f)
            }
            fn on_ha_dismiss(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ha_dismiss(self, f)
            }
            fn on_ha_ok(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_ha_ok(self, f)
            }
            fn set_character_visible(&self, visible: bool) {
                $m::CompanionWindow::set_character_visible(self, visible)
            }
            fn set_quack_character_managed(&self, managed: bool) {
                $m::CompanionWindow::set_quack_character_managed(self, managed);
            }
            fn get_character_visible(&self) -> bool {
                $m::CompanionWindow::get_character_visible(self)
            }
            fn set_character_id(&self, id: &str) {
                $m::CompanionWindow::set_character_id(self, id.into())
            }
            fn get_character_id(&self) -> String {
                $m::CompanionWindow::get_character_id(self).into()
            }
            fn set_outgoing_pose(&self, i: Image) {
                $m::CompanionWindow::set_outgoing_pose(self, i)
            }
            fn set_character_swap_t(&self, t: f32) {
                $m::CompanionWindow::set_character_swap_t(self, t)
            }
            fn sounds_first_visible(&self) -> usize {
                $m::CompanionWindow::get_sounds_first_visible(self).max(0) as usize
            }
            fn sounds_visible_count(&self) -> usize {
                $m::CompanionWindow::get_sounds_visible_count(self).clamp(1, 6) as usize
            }
            fn set_sounds_library_packs(&self, packs: &[SoundPackTileView]) {
                let framing: Vec<_> = packs.iter().map(SoundPackTileView::framing).collect();
                set_keyed_rows!(
                    $m, self, SoundPackFraming, framing,
                    get_sounds_pack_framing, set_sounds_pack_framing, id
                );
                let rows: Vec<$m::SoundPackTile> = packs
                    .iter()
                    .map(|p| $m::SoundPackTile {
                        id: p.id.as_str().into(),
                        title: p.title.as_str().into(),
                        subtitle: p.subtitle.as_str().into(),
                        thumb: p.thumb.clone(),
                        pinned: p.pinned,
                        generated: p.generated,
                        generating: p.generating,
                        stage: p.stage.as_str().into(),
                        progress: p.progress.clamp(0.0, 1.0),
                        just_settled: p.just_settled,
                    })
                    .collect();
                set_keyed_rows!(
                    $m, self, SoundPackTile, rows, get_sounds_library_packs, set_sounds_library_packs, id
                );
            }
            fn upsert_sounds_tile(&self, tile: SoundPackTileView) -> usize {
                let frame = tile.framing();
                let current = $m::CompanionWindow::get_sounds_pack_framing(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<$m::SoundPackFraming>>() {
                    if let Some(index) = current.iter().position(|f| f.id == frame.id) {
                        vm.set_row_data(index, frame);
                    } else {
                        vm.push(frame);
                    }
                } else {
                    $m::CompanionWindow::set_sounds_pack_framing(self, model!(vec![frame]));
                }
                let row = $m::SoundPackTile {
                    id: tile.id.as_str().into(),
                    title: tile.title.as_str().into(),
                    subtitle: tile.subtitle.as_str().into(),
                    thumb: tile.thumb,
                    pinned: tile.pinned,
                    generated: tile.generated,
                    generating: tile.generating,
                    stage: tile.stage.as_str().into(),
                    progress: tile.progress.clamp(0.0, 1.0),
                    just_settled: tile.just_settled,
                };
                let current = $m::CompanionWindow::get_sounds_library_packs(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<$m::SoundPackTile>>() {
                    for idx in 0..vm.row_count() {
                        if let Some(existing) = vm.row_data(idx) {
                            if existing.id == row.id {
                                vm.set_row_data(idx, row);
                                return idx;
                            }
                        }
                    }
                    let idx = vm.row_count();
                    vm.push(row);
                    return idx;
                }
                $m::CompanionWindow::set_sounds_library_packs(self, model!(vec![row]));
                0
            }
            fn sounds_tile_count(&self) -> usize {
                $m::CompanionWindow::get_sounds_library_packs(self).row_count()
            }
            fn set_sounds_library_filters(&self, category: &str, sort_label: &str, source_label: &str) {
                $m::CompanionWindow::set_sounds_active_category(self, category.into());
                $m::CompanionWindow::set_sounds_sort_label(self, sort_label.into());
                $m::CompanionWindow::set_sounds_source_label(self, source_label.into());
            }
            fn on_sounds_pack_opened(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_sounds_pack_opened(self, move |s| f(s.into()))
            }
            fn on_sounds_pin_toggled(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_sounds_pin_toggled(self, move |s| f(s.into()))
            }
            fn on_sounds_category_selected(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_sounds_category_selected(self, move |s| f(s.into()))
            }
            fn on_sounds_sort_cycled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_sounds_sort_cycled(self, f)
            }
            fn on_sounds_source_cycled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_sounds_source_cycled(self, f)
            }
            fn set_jobs(&self, jobs: &[JobCardView]) {
                let mut badge_count = 0i32;
                let mut running = 0;
                let mut ready = 0;
                let mut failed = 0;
                let mut top_progress = 0.0f32;
                for j in jobs {
                    match j.status.as_str() {
                        "running" | "queued" => {
                            badge_count += 1;
                            if running == 0 {
                                top_progress = j.progress.clamp(0.0, 1.0);
                            }
                            running += 1;
                        }
                        "ready" => {
                            badge_count += 1;
                            ready += 1;
                        }
                        "failed" => {
                            badge_count += 1;
                            failed += 1;
                        }
                        _ => {}
                    }
                }
                let rows: Vec<$m::JobCardRow> = jobs
                    .iter()
                    .map(|j| $m::JobCardRow {
                        id: j.id.as_str().into(),
                        kind: j.kind.as_str().into(),
                        label: j.label.as_str().into(),
                        status: j.status.as_str().into(),
                        stage: j.stage.as_str().into(),
                        progress: j.progress.clamp(0.0, 1.0),
                        action_label: j.action_label.as_str().into(),
                        error: j.error.as_str().into(),
                    })
                    .collect();
                // A newer drawing or other task can precede the active sound.
                let sound_job = rows.iter().find(|row| {
                    row.kind == "sounds.create" && matches!(row.status.as_str(), "queued" | "running")
                });
                $m::CompanionWindow::set_sound_job(self, sound_job.cloned().unwrap_or_default());
                set_keyed_rows!(
                    $m, self, JobCardRow, rows, get_jobs, set_jobs, id, kind, status, action_label
                );
                $m::CompanionWindow::set_jobs_badge_count(self, badge_count);
                $m::CompanionWindow::set_running_job_count(self, running);
                $m::CompanionWindow::set_ready_job_count(self, ready);
                $m::CompanionWindow::set_failed_job_count(self, failed);
                $m::CompanionWindow::set_jobs_any_running(self, running > 0);
                $m::CompanionWindow::set_jobs_any_ready(self, ready > 0);
                $m::CompanionWindow::set_jobs_top_progress(self, top_progress);
            }
            fn set_jobs_sheet_open(&self, open: bool) {
                $m::CompanionWindow::set_jobs_sheet_open(self, open)
            }
            fn get_jobs_sheet_open(&self) -> bool {
                $m::CompanionWindow::get_jobs_sheet_open(self)
            }
            fn on_job_tapped(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_job_tapped(self, move |id| f(id.into()))
            }
            fn on_job_action_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_job_action_clicked(self, move |id| f(id.into()))
            }
            fn on_job_cancel_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_job_cancel_clicked(self, move |id| f(id.into()))
            }
            fn on_job_retry_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_job_retry_clicked(self, move |id| f(id.into()))
            }
            fn on_job_dismiss_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_job_dismiss_clicked(self, move |id| f(id.into()))
            }
            fn reveal_clock_controls(&self) {
                $m::CompanionWindow::invoke_reveal_clock_controls(self);
            }
            fn reveal_clock_controls_from_presence(&self) {
                $m::CompanionWindow::invoke_reveal_clock_controls_from_presence(self);
            }
            fn set_clock_standby(&self, standby: bool) {
                $m::CompanionWindow::set_standby(self, standby);
                if standby {
                    $m::CompanionWindow::set_clock_controls_hide_cooldown(self, 0);
                }
            }
            fn set_clock_face(&self, face: &str) {
                $m::CompanionWindow::set_clock_face(self, face.into());
                sync_night_palette(self);
            }
            fn get_clock_face(&self) -> String {
                $m::CompanionWindow::get_clock_face(self).into()
            }
            fn set_accent_preset(&self, preset: &str) {
                $m::CompanionWindow::set_accent_preset(self, preset.into())
            }
            fn set_palette(&self, palette: &str) {
                $m::CompanionWindow::set_palette(self, palette.into())
            }
            fn set_apps_layout(&self, layout: &str) {
                $m::CompanionWindow::set_apps_layout(self, layout.into())
            }
            fn get_apps_layout(&self) -> String {
                $m::CompanionWindow::get_apps_layout(self).into()
            }
            fn on_apps_layout_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_apps_layout_changed(self, move |s| f(s.into()))
            }
            fn set_apps_focus(&self, index: i32) {
                $m::CompanionWindow::set_apps_focus(self, index)
            }
            fn on_app_opened(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_app_opened(self, move |s| f(s.into()))
            }
            fn set_ha_configured(&self, configured: bool) {
                $m::CompanionWindow::set_ha_configured(self, configured)
            }
            fn set_voice_tool_pill(&self, text: &str, ok: bool, undo_shown: bool) {
                let changed = $m::CompanionWindow::get_voice_tool_text(self).as_str() != text
                    || $m::CompanionWindow::get_voice_tool_ok(self) != ok
                    || $m::CompanionWindow::get_voice_tool_undo_shown(self) != undo_shown;
                if changed && !text.is_empty() {
                    $m::CompanionWindow::set_receipt_hidden(self, false);
                }
                $m::CompanionWindow::set_voice_tool_text(self, text.into());
                $m::CompanionWindow::set_voice_tool_ok(self, ok);
                $m::CompanionWindow::set_voice_tool_undo_shown(self, undo_shown);
            }
            fn get_home_receipt_surface(&self) -> bool {
                $m::CompanionWindow::get_home_receipt_surface(self)
            }
            fn on_close_receipt(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_close_receipt(self, f)
            }
            fn on_voice_tool_undo(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_voice_tool_undo(self, f)
            }
            fn set_sounds_pending_handoff(&self, pending: bool) { $m::CompanionWindow::set_sounds_pending_handoff(self, pending); }
            fn get_sounds_pending_handoff(&self) -> bool { $m::CompanionWindow::get_sounds_pending_handoff(self) }
            fn set_sounds_visual_key(&self, key: &str) { $m::CompanionWindow::set_sounds_visual_key(self, key.into()); }
            fn set_sounds_fullbleed(&self, title: &str, subtitle: &str, image: Image, generated: bool, toast: &str) {
                $m::CompanionWindow::set_sounds_fullbleed(self, true);
                $m::CompanionWindow::set_sounds_image(self, image);
                $m::CompanionWindow::set_sounds_subtitle(self, subtitle.into());
                $m::CompanionWindow::set_sounds_generated(self, generated);
                $m::CompanionWindow::set_sounds_toast(self, toast.into());
                $m::CompanionWindow::set_sounds_title(self, title.into());
            }
            fn set_sounds_framing(&self, focal_x: f32, focal_y: f32) {
                $m::CompanionWindow::set_sounds_focal_x(self, focal_x.clamp(0.0, 1.0));
                $m::CompanionWindow::set_sounds_focal_y(self, focal_y.clamp(0.0, 1.0));
            }
            fn clear_sounds_fullbleed(&self) {
                $m::CompanionWindow::set_sounds_pending_handoff(self, false);
                $m::CompanionWindow::set_sounds_fullbleed(self, false);
                $m::CompanionWindow::set_sounds_title(self, "".into());
                $m::CompanionWindow::set_sounds_visual_key(self, "".into());
                $m::CompanionWindow::set_sounds_subtitle(self, "".into());
                $m::CompanionWindow::set_sounds_toast(self, "".into());
                $m::CompanionWindow::set_sounds_focal_x(self, 0.5);
                $m::CompanionWindow::set_sounds_focal_y(self, 0.25);
                $m::CompanionWindow::set_sounds_generated(self, false);
                $m::CompanionWindow::set_sounds_controls_visible(self, false);
                $m::CompanionWindow::set_sounds_image(self, Image::default());
            }
            fn set_sounds_controls_visible(&self, visible: bool) { $m::CompanionWindow::set_sounds_controls_visible(self, visible) }
            fn get_sounds_controls_visible(&self) -> bool { $m::CompanionWindow::get_sounds_controls_visible(self) }
            fn on_sounds_clicked(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_sounds_clicked(self, f) }
            fn on_sounds_again(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_sounds_again(self, f) }
            fn set_sound_request(&self, prompt: Option<&quack_agent::sound_requests::RequestPrompt>) {
                if let Some(p) = prompt {
                    self.set_sound_offer_title(p.title.as_str().into());
                    self.set_sound_offer_question(p.question.as_str().into());
                    self.set_sound_offer_send(p.send.as_str().into());
                    self.set_sound_offer_cancel(p.cancel.as_str().into());
                    self.set_sound_offer_rtl(p.rtl);
                    self.set_sound_offer_id(p.id.to_string().into());
                } else if self.has_sound_request() {
                    self.set_sound_offer_id("".into());
                    self.set_sound_offer_title("".into());
                    self.set_sound_offer_question("".into());
                    self.set_sound_offer_send("".into());
                    self.set_sound_offer_cancel("".into());
                }
            }
            fn has_sound_request(&self) -> bool { !self.get_sound_offer_id().is_empty() }
            fn on_sound_request_answer(&self, f: impl Fn(String, bool) + 'static) {
                self.on_sound_offer_answered(move |token, send| f(token.to_string(), send));
            }
            fn on_sounds_different(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_sounds_different(self, f) }
            fn on_sounds_stop(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_sounds_stop(self, f) }
            fn on_sounds_back(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_sounds_back(self, f)
            }
            fn set_calendar_glance(&self, shown: bool, title: &str, when: &str) {
                self.set_calendar_glance_typed(shown, "calendar", title, when);
            }
            fn set_calendar_glance_typed(&self, shown: bool, kind: &str, title: &str, when: &str) {
                $m::CompanionWindow::set_calendar_glance_shown(self, shown);
                $m::CompanionWindow::set_calendar_glance_kind(self, kind.into());
                $m::CompanionWindow::set_calendar_glance_title(self, title.into());
                $m::CompanionWindow::set_calendar_glance_when(self, when.into());
            }
            fn on_calendar_glance_dismissed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_calendar_glance_dismissed(self, f)
            }
            fn set_family_stage(&self, sprites: &[FamilySpriteView]) {
                let rows = sprites.iter().map(|sprite| $m::FamilySprite {
                    id: sprite.id.as_str().into(), name: sprite.name.as_str().into(),
                    sprite: sprite.image.clone(), left: sprite.slot.x as f32, top: sprite.slot.y as f32,
                    w: sprite.slot.width as f32, h: sprite.slot.height as f32,
                    z_order: sprite.slot.z_order, leaving: sprite.leaving,
                    dx: 0.0, dy: 0.0, sx: 1.0, sy: 1.0, motion_sprite: Image::default(),
                }).collect::<Vec<_>>();
                let current = $m::CompanionWindow::get_family_sprites(self);
                if let Some(model) = current.as_any().downcast_ref::<VecModel<$m::FamilySprite>>() {
                    sync_family_stage_model(model, rows, |row| row.id.as_str());
                    return;
                }
                $m::CompanionWindow::set_family_sprites(self, model!(rows));
            }
            fn update_family_motion(&self, sprites: &[(String, crate::presence::MemberMotion, Option<Image>)]) {
                let current = $m::CompanionWindow::get_family_sprites(self);
                if let Some(vm) = current.as_any().downcast_ref::<VecModel<$m::FamilySprite>>() {
                    for (id, motion, clip) in sprites {
                        for idx in 0..vm.row_count() {
                            if let Some(mut row) = vm.row_data(idx) {
                                if row.id == id.as_str() {
                                    let motion_sprite = clip.clone().unwrap_or_default();
                                    if row.dx == motion.dx
                                        && row.dy == motion.dy
                                        && row.sx == motion.scale_x
                                        && row.sy == motion.scale_y
                                        && row.motion_sprite == motion_sprite
                                    {
                                        break;
                                    }
                                    row.dx = motion.dx;
                                    row.dy = motion.dy;
                                    row.sx = motion.scale_x;
                                    row.sy = motion.scale_y;
                                    row.motion_sprite = motion_sprite;
                                    vm.set_row_data(idx, row);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            fn stage_music_playing(&self) -> bool {
                $m::CompanionWindow::get_music_playing(self) && !$m::CompanionWindow::get_music_paused(self)
            }
            fn take_stage_tap(&self) -> Option<String> {
                let id = $m::CompanionWindow::get_stage_tap_pending(self);
                if id.is_empty() { None } else {
                    $m::CompanionWindow::set_stage_tap_pending(self, "".into());
                    Some(id.into())
                }
            }
            fn set_home_presence(&self, roster: Option<&crate::presence::PresenceRoster>, connection: &str) {
                use crate::presence::PresenceSource;
                let rows = roster.into_iter().flat_map(|roster| roster.display_entries()).map(|entry| $m::MintPresence {
                    id: entry.entity_id.as_str().into(), name: entry.name.as_str().into(),
                    kind: if entry.source == PresenceSource::PetFlag { "pet" } else { "person" }.into(),
                    home: entry.home,
                }).collect::<Vec<_>>();
                $m::CompanionWindow::set_home_people(self, model!(rows));
                $m::CompanionWindow::set_home_connection(self, connection.into());
                $m::CompanionWindow::set_home_guest_mode(self, roster.is_some_and(|roster| roster.guest_mode));
            }
            fn set_home_rooms(&self, rooms: &[String]) {
                let rows = rooms.iter().map(|room| $m::MintRoom {
                    id: room.as_str().into(), name: room.as_str().into(),
                }).collect::<Vec<_>>();
                set_keyed_rows!($m, self, MintRoom, rows, get_home_rooms, set_home_rooms, id);
            }
            fn set_home_guest_available(&self, available: bool) {
                $m::CompanionWindow::set_home_guest_available(self, available);
            }
            fn set_youtube_receiver_available(&self, available: bool, discoverable: bool) {
                $m::CompanionWindow::set_youtube_receiver_available(self, available);
                $m::CompanionWindow::set_youtube_discoverable(self, discoverable);
            }
            fn set_youtube_receiver_active(&self, active: bool) {
                $m::CompanionWindow::set_youtube_receiver_active(self, active);
            }
            fn get_youtube_receiver_active(&self) -> bool {
                $m::CompanionWindow::get_youtube_receiver_active(self)
            }
            fn get_youtube_current_title(&self) -> String {
                $m::CompanionWindow::get_youtube_current_title(self).into()
            }
            fn get_youtube_dial_name(&self) -> String {
                $m::CompanionWindow::get_youtube_dial_name(self).into()
            }
            fn get_youtube_tv_code(&self) -> String {
                $m::CompanionWindow::get_youtube_tv_code(self).into()
            }
            fn home_room(&self) -> String {
                $m::CompanionWindow::get_home_room(self).into()
            }
            fn on_home_room_selected(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_home_room_selected(self, f)
            }
            fn on_home_level_changed(&self, f: impl Fn(String, i32) + 'static) {
                $m::CompanionWindow::on_home_level_changed(self, move |id, level| f(id.into(), level))
            }
            fn on_home_guest_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_home_guest_changed(self, f)
            }
            fn on_home_retry(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_home_retry(self, f)
            }
            fn set_camera_privacy(&self, state: &crate::camera_ui::CameraUiState) {
                $m::CompanionWindow::set_camera_streaming(self, state.streaming_active);
                $m::CompanionWindow::set_camera_cover_closed(self, state.shutter_closed);
                $m::CompanionWindow::set_camera_toast(self, state.toast_message.as_deref().unwrap_or("").into());
                $m::CompanionWindow::set_camera_privacy_available(self, state.hardware_present);
                $m::CompanionWindow::set_camera_allow(self, state.allow_camera);
                $m::CompanionWindow::set_camera_privacy_status(self, state.status_label.as_str().into());
            }
            fn on_camera_allow_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_camera_allow_changed(self, f)
            }
            fn camera_allow(&self) -> bool {
                $m::CompanionWindow::get_camera_allow(self)
            }
            fn on_youtube_viewer_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_viewer_clicked(self, f)
            }
            fn set_home_tiles(&self, tiles: &[HomeTileView]) {
                let first_light = tiles.iter().position(|tile| tile.kind == "light");
                self.set_kitchen_light_index(first_light.map_or(-1, |i| i as i32));
                let rows: Vec<$m::MintDevice> = tiles.iter().map(|tile| $m::MintDevice {
                    id: tile.id.as_str().into(), name: tile.name.as_str().into(),
                    room: tile.room.as_str().into(), kind: tile.kind.as_str().into(),
                    tone: tile.tone.as_str().into(),
                    on: tile.on, detail: tile.detail.as_str().into(), level: tile.level,
                    available: tile.available, pending: false, has_controls: tile.has_controls,
                }).collect();
                set_keyed_rows!(
                    $m, self, MintDevice, rows, get_home_tiles, set_home_tiles, id, kind, available, has_controls
                );
            }
            fn set_home_scene_undo_receipt(&self, receipt: &str) {
                $m::CompanionWindow::set_home_scene_undo_receipt(self, receipt.into())
            }
            fn set_home_scenes(&self, scenes: &[HomeSceneView]) {
                let rows: Vec<$m::MintScene> = scenes.iter().map(|scene| $m::MintScene {
                    id: scene.id.as_str().into(),
                    name: scene.name.as_str().into(),
                    icon_kind: scene.icon_kind.as_str().into(),
                    active: scene.active,
                }).collect();
                set_keyed_rows!(
                    $m, self, MintScene, rows, get_home_scenes, set_home_scenes, id
                );
            }
            fn set_home_control_sheet(&self, sheet: &HomeControlSheetView) {
                use slint::Model;
                let mint = $m::MintControlSheet {
                    open: sheet.open,
                    id: sheet.id.as_str().into(),
                    name: sheet.name.as_str().into(),
                    room: sheet.room.as_str().into(),
                    kind: sheet.kind.as_str().into(),
                    on: sheet.on,
                    available: sheet.available,
                    hvac_mode: sheet.hvac_mode.as_str().into(),
                    hvac_action: sheet.hvac_action.as_str().into(),
                    current_temp: sheet.current_temp.as_str().into(),
                    target_temp: sheet.target_temp,
                    min_temp: sheet.min_temp,
                    max_temp: sheet.max_temp,
                    temp_step: sheet.temp_step,
                    fan_mode: sheet.fan_mode.as_str().into(),
                    swing_mode: sheet.swing_mode.as_str().into(),
                    level: sheet.level,
                    supports_color_temp: sheet.supports_color_temp,
                    color_temp_kelvin: sheet.color_temp_kelvin,
                    min_kelvin: sheet.min_kelvin,
                    max_kelvin: sheet.max_kelvin,
                    supports_rgb: sheet.supports_rgb,
                    active_rgb: sheet.active_rgb.map_or_else(Default::default, |[r, g, b]| {
                        format!("{r},{g},{b}").into()
                    }),
                    supports_position: sheet.supports_position,
                    percentage_step: sheet.percentage_step,
                };
                if $m::CompanionWindow::get_home_control_sheet(self) != mint {
                    $m::CompanionWindow::set_home_control_sheet(self, mint);
                }
                macro_rules! update_modes {
                    ($get:ident, $set:ident, $modes:expr) => {{
                        let modes = $modes.iter().map(|mode| slint::SharedString::from(mode.as_str()));
                        if !$m::CompanionWindow::$get(self).iter().eq(modes.clone()) {
                            $m::CompanionWindow::$set(self, model!(modes.collect::<Vec<_>>()));
                        }
                    }};
                }
                update_modes!(get_home_sheet_hvac_modes, set_home_sheet_hvac_modes, sheet.hvac_modes);
                update_modes!(get_home_sheet_fan_modes, set_home_sheet_fan_modes, sheet.fan_modes);
                update_modes!(get_home_sheet_swing_modes, set_home_sheet_swing_modes, sheet.swing_modes);
            }
            fn on_home_tile_toggled(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_home_tile_toggled(self, move |id| f(id.into()))
            }
            fn on_home_scene_undo(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_home_scene_undo(self, move |receipt| f(receipt.into()))
            }
            fn on_home_scene_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_home_scene_clicked(self, move |id| f(id.into()))
            }
            fn on_home_sheet_opened(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_home_sheet_opened(self, move |id| f(id.into()))
            }
            fn on_home_sheet_closed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_home_sheet_closed(self, f)
            }
            fn on_home_device_command(&self, f: impl Fn(String, String, String) + 'static) {
                $m::CompanionWindow::on_home_device_command(self, move |id, action, arg| {
                    f(id.into(), action.into(), arg.into())
                })
            }
            fn set_youtube_browse(
                &self,
                videos: &[YouTubeVideoView],
                category: &str,
            ) {
                let categories: Vec<_> = videos.iter().map(|video| $m::VideoCategory {
                    id: video.id.as_str().into(),
                    label: video.category.as_str().into(),
                }).collect();
                set_keyed_rows!(
                    $m, self, VideoCategory, categories,
                    get_youtube_video_categories, set_youtube_video_categories, id
                );
                set_yt_video_rows!($m, self, videos, get_youtube_videos, set_youtube_videos);
                $m::CompanionWindow::set_youtube_category(self, category.into());
            }
            fn set_youtube_playback(
                &self,
                playing: bool,
                frame: Image,
                title: &str,
                channel: &str,
                position: &str,
                duration: &str,
                progress: f32,
                paused: bool,
            ) {
                $m::CompanionWindow::set_youtube_playing(self, playing);
                let previous_title = $m::CompanionWindow::get_youtube_current_title(self);
                if !playing || previous_title.as_str() != title {
                    $m::CompanionWindow::set_youtube_poster(self, Image::default());
                }
                if !playing || frame.size().width > 0 || previous_title.as_str() != title {
                    $m::CompanionWindow::set_youtube_frame(self, frame);
                }
                $m::CompanionWindow::set_youtube_current_title(self, title.into());
                $m::CompanionWindow::set_youtube_current_channel(self, channel.into());
                $m::CompanionWindow::set_youtube_position(self, position.into());
                $m::CompanionWindow::set_youtube_duration(self, duration.into());
                $m::CompanionWindow::set_youtube_progress(self, progress.clamp(0.0, 1.0));
                $m::CompanionWindow::set_youtube_paused(self, paused);
            }
            fn set_youtube_poster(&self, poster: Image) {
                $m::CompanionWindow::set_youtube_poster(self, poster);
            }
            fn clear_youtube_frame(&self) {
                $m::CompanionWindow::set_youtube_frame(self, Image::default());
                $m::CompanionWindow::set_youtube_poster(self, Image::default());
            }
            fn set_youtube_playback_ext(
                &self,
                position_secs: i32,
                duration_secs: i32,
                autoplay_next: Option<bool>,
                eos_countdown: i32,
            ) {
                $m::CompanionWindow::set_youtube_position_secs(self, position_secs.max(0));
                $m::CompanionWindow::set_youtube_duration_secs(self, duration_secs.max(0));
                if let Some(ap) = autoplay_next {
                    $m::CompanionWindow::set_youtube_autoplay_next(self, ap);
                }
                $m::CompanionWindow::set_youtube_eos_countdown(self, eos_countdown.max(0));
            }
            fn set_youtube_up_next(&self, videos: &[YouTubeVideoView]) {
                set_yt_video_rows!($m, self, videos, get_youtube_up_next, set_youtube_up_next);
            }
            fn on_youtube_video_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_youtube_video_clicked(self, move |id| f(id.into()))
            }
            fn on_youtube_category_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_youtube_category_changed(self, move |c| f(c.into()))
            }
            fn on_youtube_toggle_play(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_toggle_play(self, f)
            }
            fn on_youtube_seek(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_youtube_seek(self, f)
            }
            fn on_youtube_seek_to(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_youtube_seek_to(self, f)
            }
            fn on_youtube_next_video(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_next_video(self, f)
            }
            fn on_youtube_previous_video(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_previous_video(self, f)
            }
            fn on_youtube_toggle_autoplay(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_toggle_autoplay(self, f)
            }
            fn on_youtube_play_up_next(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_play_up_next(self, f)
            }
            fn on_youtube_cancel_autoplay(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_cancel_autoplay(self, f)
            }
            fn on_youtube_back_to_browse(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_back_to_browse(self, f)
            }
            fn on_youtube_stop(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_stop(self, f)
            }
            fn set_youtube_audio_only(&self, audio_only: bool) {
                $m::CompanionWindow::set_youtube_audio_only(self, audio_only);
            }
            fn set_youtube_kids_blocked(&self, blocked: bool, reason: &str) {
                if $m::CompanionWindow::get_youtube_kids_blocked(self) != blocked {
                    $m::CompanionWindow::set_youtube_kids_blocked(self, blocked);
                }
                if $m::CompanionWindow::get_youtube_kids_block_reason(self).as_str() != reason {
                    $m::CompanionWindow::set_youtube_kids_block_reason(self, reason.into());
                }
            }
            fn set_youtube_captions(&self, enabled: bool, text: &str) {
                if $m::CompanionWindow::get_youtube_captions_enabled(self) != enabled {
                    $m::CompanionWindow::set_youtube_captions_enabled(self, enabled);
                }
                let formatted = format_thread_text(text);
                if $m::CompanionWindow::get_youtube_caption_text(self).as_str() != formatted.as_str() {
                    $m::CompanionWindow::set_youtube_caption_text(self, formatted.into());
                }
            }
            fn set_youtube_scrubber_markers(
                &self,
                chapter_ratios: &[f32],
                sponsor_bands: &[(f32, f32)],
            ) {
                let ratios: Vec<f32> = chapter_ratios
                    .iter()
                    .copied()
                    .filter(|r| r.is_finite())
                    .map(|r| r.clamp(0.0, 1.0))
                    .collect();
                let cur_ratios = $m::CompanionWindow::get_youtube_chapter_ratios(self);
                let ratios_same = cur_ratios.row_count() == ratios.len()
                    && cur_ratios
                        .iter()
                        .zip(&ratios)
                        .all(|(a, b)| (a - b).abs() < 1e-5);
                if !ratios_same {
                    $m::CompanionWindow::set_youtube_chapter_ratios(self, model!(ratios));
                }

                let bands: Vec<$m::ScrubberBand> = sponsor_bands
                    .iter()
                    .copied()
                    .filter(|(s, e)| s.is_finite() && e.is_finite())
                    .map(|(s, e)| {
                        let start = s.clamp(0.0, 1.0);
                        let end = e.clamp(start, 1.0);
                        $m::ScrubberBand { start, end }
                    })
                    .filter(|b| b.end > b.start)
                    .collect();
                let cur_bands = $m::CompanionWindow::get_youtube_sponsor_bands(self);
                let bands_same = cur_bands.row_count() == bands.len()
                    && cur_bands
                        .iter()
                        .zip(&bands)
                        .all(|(a, b)| {
                            (a.start - b.start).abs() < 1e-5 && (a.end - b.end).abs() < 1e-5
                        });
                if !bands_same {
                    $m::CompanionWindow::set_youtube_sponsor_bands(self, model!(bands));
                }
            }
            fn on_youtube_toggle_audio_only(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_toggle_audio_only(self, f)
            }
            fn on_youtube_toggle_captions(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_youtube_toggle_captions(self, f)
            }
            fn set_airplay_meta(&self, device_name: &str, hls_enabled: bool) {
                $m::CompanionWindow::set_airplay_device_name(self, device_name.into());
                $m::CompanionWindow::set_airplay_hls_enabled(self, hls_enabled);
            }
            fn set_airplay_extended(
                &self,
                progress_ms: i32,
                duration_ms: i32,
                active_account: &str,
                sleep_timer_mins: i32,
                transfer_rooms: &[String],
            ) {
                $m::CompanionWindow::set_airplay_progress_ms(self, progress_ms.max(0));
                $m::CompanionWindow::set_airplay_duration_ms(self, duration_ms.max(0));
                $m::CompanionWindow::set_airplay_active_account(self, active_account.into());
                $m::CompanionWindow::set_airplay_sleep_timer_mins(self, sleep_timer_mins.max(0));
                // Most updates only advance the track. Keep the open room picker
                // and its active touch intact until the ordered destinations change.
                let current = $m::CompanionWindow::get_airplay_transfer_rooms(self);
                if !current.iter().eq(transfer_rooms.iter().map(String::as_str)) {
                    let rooms: Vec<slint::SharedString> =
                        transfer_rooms.iter().map(|name| name.as_str().into()).collect();
                    $m::CompanionWindow::set_airplay_transfer_rooms(self, model!(rooms));
                }
            }
            fn on_airplay_seek(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_airplay_seek(self, f)
            }
            fn on_airplay_sleep_timer_selected(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_airplay_sleep_timer_selected(self, f)
            }
            fn on_airplay_transfer_room_selected(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_airplay_transfer_room_selected(self, move |room| f(room.into()))
            }
            fn on_airplay_stop(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_airplay_stop(self, f)
            }
            fn set_music_lyrics_open(&self, open: bool) {
                $m::CompanionWindow::set_music_lyrics_open(self, open)
            }
            fn get_music_lyrics_open(&self) -> bool {
                $m::CompanionWindow::get_music_lyrics_open(self)
            }
            fn set_music_lyrics(&self, prev: &str, current: &str, next: &str, next2: &str) {
                $m::CompanionWindow::set_music_lyric_prev(self, prev.into());
                $m::CompanionWindow::set_music_lyric_current(self, current.into());
                $m::CompanionWindow::set_music_lyric_next(self, next.into());
                $m::CompanionWindow::set_music_lyric_next2(self, next2.into());
            }
            fn set_music_lyrics_plain(&self, is_plain: bool, plain_text: &str) {
                $m::CompanionWindow::set_music_lyrics_is_plain(self, is_plain);
                $m::CompanionWindow::set_music_plain_lyrics(self, plain_text.into());
            }
            fn set_music_lyrics_available(&self, available: bool) {
                $m::CompanionWindow::set_music_lyrics_available(self, available);
            }
            fn set_quack_settings(&self, v: &QuackSettingsView) {
                $m::CompanionWindow::set_clock_face(self, v.clock_face.as_str().into());
                $m::CompanionWindow::set_apps_layout(self, v.apps_layout.as_str().into());
                $m::CompanionWindow::set_quack_speech_pace(self, v.speech_pace.as_str().into());
                $m::CompanionWindow::set_quack_volume(self, v.volume.clamp(0, 100));
                $m::CompanionWindow::set_quack_brightness(self, v.brightness.clamp(0, 100));
                $m::CompanionWindow::set_quack_focus_mode(self, v.focus_mode.as_str().into());
                sync_night_palette(self);
                $m::CompanionWindow::set_quack_focus_subtitle(self, v.focus_subtitle.as_str().into());
                $m::CompanionWindow::set_quack_wake_word_label(self, v.wake_word_label.as_str().into());
                $m::CompanionWindow::set_quack_wake_word_subtitle(self, v.wake_word_subtitle.as_str().into());
                $m::CompanionWindow::set_quack_wake_word_switchable(self, v.wake_word_switchable);
                $m::CompanionWindow::set_orientation_mode(self, v.orientation_mode.as_str().into());
                $m::CompanionWindow::set_orientation_sensor_available(self, v.orientation_sensor_available);
                $m::CompanionWindow::set_quack_ha_status(self, v.ha_status.as_str().into());
                $m::CompanionWindow::set_quack_calendar_status(self, v.calendar_status.as_str().into());
                $m::CompanionWindow::set_quack_airplay_status(self, v.airplay_status.as_str().into());
                $m::CompanionWindow::set_quack_api_usage_summary(self, v.api_usage_summary.as_str().into());
                $m::CompanionWindow::set_quack_api_usage_has_budget(self, v.api_usage_has_budget);
                $m::CompanionWindow::set_quack_api_usage_budget_progress(
                    self,
                    v.api_usage_budget_progress.clamp(0.0, 1.0),
                );
                $m::CompanionWindow::set_quack_api_usage_over_budget(self, v.api_usage_over_budget);
                $m::CompanionWindow::set_quack_settings_revision(self, v.revision);
                $m::CompanionWindow::set_quack_settings_can_undo(self, v.can_undo);
            }
            fn on_quack_clock_face_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_clock_face_changed(self, move |s| f(s.into()))
            }
            fn on_quack_speech_pace_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_speech_pace_changed(self, move |s| f(s.into()))
            }
            fn on_quack_volume_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_volume_changed(self, f)
            }
            fn on_quack_brightness_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_brightness_changed(self, f)
            }
            fn on_quack_settings_undo(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_settings_undo(self, f)
            }
            fn on_quack_wake_word_cycled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_wake_word_cycled(self, f)
            }
            fn set_wake_words_page(&self, v: &WakeWordsPageView) {
                let rows: Vec<$m::WakeWordRow> = v
                    .items
                    .iter()
                    .map(|item| $m::WakeWordRow {
                        id: item.id.as_str().into(),
                        phrase: bidi::wrap_rtl_isolate(&item.phrase).into(),
                        subtitle: item.subtitle.as_str().into(),
                        active: item.active,
                        user_recorded: item.user_recorded,
                        can_add_voice: item.can_add_voice,
                        read_only: item.read_only,
                    })
                    .collect();
                set_keyed_rows!(
                    $m,
                    self,
                    WakeWordRow,
                    rows,
                    get_wake_words_list,
                    set_wake_words_list, id
                );
                $m::CompanionWindow::set_wake_words_active_count(self, v.active_count);
                $m::CompanionWindow::set_wake_words_max_active(self, v.max_active);
                $m::CompanionWindow::set_wake_words_sensitivity(self, v.sensitivity.as_str().into());
                $m::CompanionWindow::set_wake_words_chime(self, v.wake_chime);
                $m::CompanionWindow::set_thinking_chime(self, v.thinking_chime);
                $m::CompanionWindow::set_conversation_end_chime(self, v.conversation_end_chime);
                $m::CompanionWindow::set_wake_words_toast(self, v.toast.as_str().into());
            }
            fn set_wake_enroll(&self, v: &WakeEnrollView) {
                $m::CompanionWindow::set_wake_enroll_open(self, v.open);
                if !v.open {
                    return;
                }
                $m::CompanionWindow::set_wake_enroll_step(self, v.step);
                $m::CompanionWindow::set_wake_enroll_phase(self, v.phase.as_str().into());
                $m::CompanionWindow::set_wake_enroll_phrase(
                    self,
                    bidi::wrap_rtl_isolate(&v.phrase).into(),
                );
                $m::CompanionWindow::set_wake_enroll_status(self, v.status_title.as_str().into());
                $m::CompanionWindow::set_wake_enroll_feedback(self, v.feedback.as_str().into());
                $m::CompanionWindow::set_wake_enroll_feedback_error(self, v.feedback_error);
                $m::CompanionWindow::set_wake_enroll_takes_done(self, v.takes_done);
                $m::CompanionWindow::set_wake_enroll_takes_total(self, v.takes_total);
                $m::CompanionWindow::set_wake_enroll_voice_clusters(self, v.voice_clusters);
                $m::CompanionWindow::set_wake_enroll_can_add_voice(self, v.can_add_voice);
                $m::CompanionWindow::set_wake_enroll_test_hits(self, v.test_hits);
                $m::CompanionWindow::set_wake_enroll_heard_flash(self, v.heard_flash);
                $m::CompanionWindow::set_wake_enroll_can_save(self, v.can_save);
                $m::CompanionWindow::set_wake_enroll_selected_preset(self, v.selected_preset);
                $m::CompanionWindow::set_wake_enroll_custom_selected(self, v.custom_selected);
                let presets: Vec<$m::WakePresetRow> = v
                    .presets
                    .iter()
                    .map(|p| $m::WakePresetRow {
                        language_code: p.language_code.as_str().into(),
                        language_label: p.language_label.as_str().into(),
                        phrase: bidi::wrap_rtl_isolate(&p.phrase).into(),
                    })
                    .collect();
                let current_presets = $m::CompanionWindow::get_wake_enroll_presets(self);
                let presets_unchanged = current_presets.row_count() == presets.len()
                    && current_presets
                        .iter()
                        .zip(&presets)
                        .all(|(old, new)| old == *new);
                if !presets_unchanged {
                    $m::CompanionWindow::set_wake_enroll_presets(self, model!(presets));
                }
                let safe_wave: Vec<f32> = v
                    .wave
                    .iter()
                    .map(|&val| if val.is_finite() { val.clamp(0.0, 1.0) } else { 0.04 })
                    .collect();
                let current_wave = $m::CompanionWindow::get_wake_enroll_wave(self);
                if let Some(vm) = current_wave.as_any().downcast_ref::<VecModel<f32>>()
                    && vm.row_count() == safe_wave.len()
                {
                    for (i, val) in safe_wave.iter().enumerate() {
                        if vm.row_data(i) != Some(*val) {
                            vm.set_row_data(i, *val);
                        }
                    }
                } else {
                    $m::CompanionWindow::set_wake_enroll_wave(self, model!(safe_wave));
                }
            }
            fn on_wake_word_toggled(&self, f: impl Fn(String, bool) + 'static) {
                $m::CompanionWindow::on_wake_word_toggled(self, move |id, on| f(id.into(), on))
            }
            fn on_wake_word_add_voice_clicked(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_wake_word_add_voice_clicked(self, move |id| f(id.into()))
            }
            fn on_wake_word_deleted(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_wake_word_deleted(self, move |id| f(id.into()))
            }
            fn on_wake_sensitivity_selected(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_wake_sensitivity_selected(self, move |s| f(s.into()))
            }
            fn on_wake_chime_toggled(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_wake_chime_toggled(self, f)
            }
            fn on_thinking_chime_toggled(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_thinking_chime_toggled(self, f)
            }
            fn on_conversation_end_chime_toggled(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_conversation_end_chime_toggled(self, f)
            }
            fn on_wake_record_new_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_record_new_clicked(self, f)
            }
            fn on_wake_enroll_preset_selected(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_wake_enroll_preset_selected(self, f)
            }
            fn on_wake_enroll_custom_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_custom_clicked(self, f)
            }
            fn on_wake_enroll_start_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_start_clicked(self, f)
            }
            fn on_wake_enroll_add_voice_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_add_voice_clicked(self, f)
            }
            fn on_wake_enroll_rerecord_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_rerecord_clicked(self, f)
            }
            fn on_wake_enroll_save_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_save_clicked(self, f)
            }
            fn on_wake_enroll_cancel_clicked(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_wake_enroll_cancel_clicked(self, f)
            }
            fn get_control_dragging(&self) -> bool {
                $m::CompanionWindow::get_control_dragging(self)
            }
            fn get_clock_editor_open(&self) -> bool {
                $m::CompanionWindow::get_clock_editor_open(self)
            }
            fn get_mirror_active(&self) -> bool {
                $m::CompanionWindow::get_mirror_active(self)
            }
            fn get_mirror_source(&self) -> String {
                $m::CompanionWindow::get_mirror_source(self).into()
            }
            fn set_screensaver_active(&self, active: bool) {
                $m::CompanionWindow::set_quack_screensaver_active(self, active);
                sync_night_palette(self);
            }
            fn get_quack_screensaver_active(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_active(self)
            }
            fn set_screensaver_paused(&self, paused: bool) {
                $m::CompanionWindow::set_quack_screensaver_paused(self, paused)
            }
            fn get_quack_screensaver_paused(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_paused(self)
            }
            fn set_screensaver_motion_paused(&self, paused: bool) {
                $m::CompanionWindow::set_quack_screensaver_motion_paused(self, paused)
            }
            fn get_quack_screensaver_motion_paused(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_motion_paused(self)
            }
            fn set_screensaver_settings(
                &self,
                enabled: bool,
                summary: &str,
                show_clock: bool,
                show_caption: bool,
                style: &str,
                slide_seconds: i32,
                idle_seconds: i32,
                mix_mode: &str,
                on_this_day: bool,
                slide_ms: i32,
            ) {
                $m::CompanionWindow::set_quack_screensaver_enabled(self, enabled);
                $m::CompanionWindow::set_quack_screensaver_summary(self, summary.into());
                $m::CompanionWindow::set_quack_screensaver_show_clock(self, show_clock);
                $m::CompanionWindow::set_quack_screensaver_show_caption(self, show_caption);
                $m::CompanionWindow::set_quack_screensaver_style(self, style.into());
                $m::CompanionWindow::set_quack_screensaver_slide_seconds(self, slide_seconds);
                $m::CompanionWindow::set_quack_screensaver_idle_seconds(self, idle_seconds);
                $m::CompanionWindow::set_quack_screensaver_mix_mode(self, mix_mode.into());
                $m::CompanionWindow::set_quack_screensaver_on_this_day(self, on_this_day);
                $m::CompanionWindow::set_quack_screensaver_slide_ms(self, slide_ms);
            }
            fn set_screensaver_setup_open(&self, open: bool) {
                $m::CompanionWindow::set_quack_screensaver_setup_open(self, open)
            }
            fn get_quack_screensaver_setup_open(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_setup_open(self)
            }
            fn set_screensaver_slot(&self, slot_index: i32, slot: &ScreensaverSlideSlotView) {
                let s = slot.into();
                if slot_index == 0 {
                    $m::CompanionWindow::set_quack_screensaver_slot_a(self, s);
                } else {
                    $m::CompanionWindow::set_quack_screensaver_slot_b(self, s);
                }
            }
            fn set_screensaver_neighbor_slot(&self, dir: NeighborDir, slot: &ScreensaverSlideSlotView) {
                match dir {
                    NeighborDir::Prev => $m::CompanionWindow::set_quack_screensaver_slot_prev(self, slot.into()),
                    NeighborDir::Next => $m::CompanionWindow::set_quack_screensaver_slot_next(self, slot.into()),
                }
            }
            fn screensaver_browsing(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_browsing(self)
            }
            fn screensaver_committing(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_committing(self)
            }
            fn screensaver_gliding(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_gliding(self)
            }
            fn screensaver_swipe_pending(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_swipe_pending(self)
            }
            fn set_screensaver_active_slot(&self, slot_index: i32) {
                $m::CompanionWindow::set_quack_screensaver_active_slot(self, slot_index)
            }
            fn set_screensaver_slide_gen(&self, slide_gen: i32) {
                $m::CompanionWindow::set_quack_screensaver_slide_gen(self, slide_gen)
            }
            fn set_screensaver_transition_ms(&self, ms: i32) {
                $m::CompanionWindow::set_quack_screensaver_transition_ms(self, ms)
            }
            fn clear_screensaver_slots(&self) {
                $m::CompanionWindow::set_quack_screensaver_slot_a(self, $m::ScreensaverSlideSlot::default());
                $m::CompanionWindow::set_quack_screensaver_slot_b(self, $m::ScreensaverSlideSlot::default());
                $m::CompanionWindow::set_quack_screensaver_slot_prev(self, $m::ScreensaverSlideSlot::default());
                $m::CompanionWindow::set_quack_screensaver_slot_next(self, $m::ScreensaverSlideSlot::default());
            }
            fn set_screensaver_albums(&self, albums: &[ScreensaverAlbumView]) {
                let samples = albums.iter()
                    .filter(|a| a.selected && a.cover.size().width > 0)
                    .take(2)
                    .map(|a| a.cover.clone())
                    .collect::<Vec<_>>();
                $m::CompanionWindow::set_quack_screensaver_samples(self, model!(samples));
                let rows: Vec<$m::ScreensaverAlbumRow> = albums
                    .iter()
                    .map(|a| $m::ScreensaverAlbumRow {
                        id: a.id.as_str().into(),
                        label: a.label.as_str().into(),
                        photo_count: a.photo_count,
                        cover: a.cover.clone(),
                        selected: a.selected,
                        status: a.status.as_str().into(),
                        removable: a.removable,
                    })
                    .collect();
                $m::CompanionWindow::set_quack_screensaver_albums(self, model!(rows));
            }
            fn set_screensaver_hidden_count(&self, count: i32) {
                $m::CompanionWindow::set_quack_screensaver_hidden_count(self, count)
            }
            fn set_screensaver_syncing(&self, syncing: bool) {
                $m::CompanionWindow::set_quack_screensaver_syncing(self, syncing)
            }
            fn set_screensaver_toast(&self, msg: &str, undoable: bool) {
                $m::CompanionWindow::set_quack_screensaver_toast(self, msg.into());
                $m::CompanionWindow::set_quack_screensaver_toast_undoable(self, undoable);
            }
            fn set_screensaver_qr(&self, open: bool, image: Option<Image>, status: &str) {
                $m::CompanionWindow::set_quack_screensaver_qr_image(self, image.unwrap_or_default());
                $m::CompanionWindow::set_quack_screensaver_qr_status(self, status.into());
                $m::CompanionWindow::set_quack_screensaver_qr_open(self, open);
            }
            fn get_quack_screensaver_qr_open(&self) -> bool {
                $m::CompanionWindow::get_quack_screensaver_qr_open(self)
            }
            fn on_quack_screensaver_exit(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_exit(self, f)
            }
            fn on_quack_screensaver_next(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_next(self, f)
            }
            fn on_quack_screensaver_prev(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_prev(self, f)
            }
            fn on_quack_screensaver_commit_settled(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_commit_settled(self, f)
            }
            fn on_quack_screensaver_hide_current(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_hide_current(self, f)
            }
            fn on_quack_screensaver_undo_hide(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_undo_hide(self, f)
            }
            fn on_quack_screensaver_restore_hidden(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_restore_hidden(self, f)
            }
            fn on_quack_screensaver_enabled_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_enabled_changed(self, f)
            }
            fn on_quack_screensaver_open_setup(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_open_setup(self, f)
            }
            fn on_quack_screensaver_slide_seconds_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_slide_seconds_changed(self, f)
            }
            fn on_quack_screensaver_idle_seconds_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_idle_seconds_changed(self, f)
            }
            fn on_quack_screensaver_style_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_style_changed(self, move |s| f(s.into()))
            }
            fn on_quack_screensaver_mix_mode_changed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_mix_mode_changed(self, move |s| f(s.into()))
            }
            fn on_quack_screensaver_show_clock_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_show_clock_changed(self, f)
            }
            fn on_quack_screensaver_show_caption_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_show_caption_changed(self, f)
            }
            fn on_quack_screensaver_on_this_day_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_on_this_day_changed(self, f)
            }
            fn on_quack_screensaver_album_toggled(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_album_toggled(self, move |s| f(s.into()))
            }
            fn on_quack_screensaver_album_removed(&self, f: impl Fn(String) + 'static) {
                $m::CompanionWindow::on_quack_screensaver_album_removed(self, move |s| f(s.into()))
            }
            fn on_quack_screensaver_start_qr_link(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_start_qr_link(self, f)
            }
            fn on_quack_screensaver_stop_qr_link(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_stop_qr_link(self, f)
            }
            fn on_quack_screensaver_sync_now(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_sync_now(self, f)
            }
            fn on_quack_screensaver_preview(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_preview(self, f)
            }
            fn on_quack_screensaver_setup_closed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_screensaver_setup_closed(self, f)
            }
            fn clone_handle(&self) -> Self {
                self.clone_strong()
            }
            fn set_companion_open(&self, open: bool) {
                $m::CompanionWindow::set_quack_companion_open(self, open)
            }
            fn get_quack_companion_open(&self) -> bool {
                $m::CompanionWindow::get_quack_companion_open(self)
            }
            fn set_companion_snapshot(
                &self,
                address: &str,
                status: &str,
                paired_count: i32,
                pending_open: bool,
                pending_device: &str,
                pending_code: &str,
            ) {
                $m::CompanionWindow::set_quack_companion_address(self, address.into());
                $m::CompanionWindow::set_quack_companion_status(self, status.into());
                $m::CompanionWindow::set_quack_companion_paired_count(self, paired_count);
                $m::CompanionWindow::set_quack_companion_pending_open(self, pending_open);
                $m::CompanionWindow::set_quack_companion_pending_device(self, pending_device.into());
                if $m::CompanionWindow::get_quack_companion_pending_code(self).as_str() != pending_code {
                    $m::CompanionWindow::set_quack_companion_pending_code(self, pending_code.into());
                    let digits: Vec<slint::SharedString> = pending_code
                        .chars()
                        .filter(|c| c.is_ascii_digit())
                        .map(|digit| digit.to_string().into())
                        .collect();
                    $m::CompanionWindow::set_quack_companion_digits(self, model!(digits));
                }
            }
            fn set_companion_display_name(&self, name: &str) {
                $m::CompanionWindow::set_quack_companion_display_name(self, name.into());
            }
            fn set_companion_linked_count(&self, count: i32) {
                $m::CompanionWindow::set_quack_companion_linked_count(self, count);
            }
            fn set_companion_qr(&self, image: Option<Image>) {
                $m::CompanionWindow::set_quack_companion_qr_image(self, image.unwrap_or_default())
            }
            fn set_quack_voice_configured(&self, configured: bool) {
                $m::CompanionWindow::set_quack_voice_configured(self, configured)
            }
            fn on_quack_companion_open_requested(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_open_requested(self, f)
            }
            fn on_quack_companion_close_requested(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_close_requested(self, f)
            }
            fn on_quack_companion_rotate_code(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_rotate_code(self, f)
            }
            fn on_quack_companion_approve_pairing(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_approve_pairing(self, f)
            }
            fn on_quack_companion_deny_pairing(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_deny_pairing(self, f)
            }
            fn on_quack_companion_unpair_all(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_companion_unpair_all(self, f)
            }
            fn set_play_cards(&self, cards: &[CanvasLibraryCardView]) {
                let rows: Vec<$m::CanvasLibraryCard> = cards
                    .iter()
                    .map(|c| $m::CanvasLibraryCard {
                        id: c.id.as_str().into(),
                        title: c.title.as_str().into(),
                        subtitle: c.subtitle.as_str().into(),
                        tier: c.tier.as_str().into(),
                        badge: c.badge.as_str().into(),
                        pinned: c.pinned,
                        builtin: c.builtin,
                    })
                    .collect();
                set_keyed_rows!(
                    $m, self, CanvasLibraryCard, rows, get_quack_play_cards, set_quack_play_cards, id
                );
            }
            fn set_canvas_stage(&self, stage: &CanvasStageView) {
                let board = &stage.board;
                if board.parked && !self.get_quack_board().parked { self.set_standby(false); }
                let (was_active, was_wpe) = (self.get_quack_canvas_active(), self.get_quack_canvas_has_wpe_frame());
                let active_now = stage.active && !board.parked;
                self.set_quack_canvas_active(active_now);
                self.set_quack_canvas_stay_on(board.stay_on);
                if !active_now {
                    $m::CompanionWindow::set_quack_canvas_has_wpe_frame(self, false);
                    $m::CompanionWindow::set_quack_canvas_wpe_frame(self, Image::default());
                    if !was_wpe && !self.get_still() && !self.get_night()
                        && (was_active || (board.parked && !$m::CompanionWindow::get_quack_canvas_template_kind(self).is_empty()))
                    {
                        if board.parked {
                            let mut cur = self.get_quack_board();
                            cur.parked = true;
                            cur.lang = board.lang.as_str().into();
                            self.set_quack_board(cur);
                            $m::CompanionWindow::set_quack_canvas_title(self, stage.title.as_str().into());
                        }
                        return;
                    }
                }
                self.set_quack_board($m::BoardDetails {
                    lang: board.lang.as_str().into(),
                    section: board.section.as_str().into(),
                    detail: board.detail.as_str().into(),
                    next: board.next.as_str().into(),
                    timer: board.timer.as_str().into(),
                    timer_command: board.timer_command.as_str().into(),
                    checklist: board.checklist.as_str().into(),
                    scale: board.scale.as_str().into(),
                    units: board.units.as_str().into(),
                    parked: board.parked,
                    loading: board.loading,
                });
                $m::CompanionWindow::set_quack_canvas_title(self, stage.title.as_str().into());
                $m::CompanionWindow::set_quack_canvas_subtitle(self, stage.subtitle.as_str().into());
                $m::CompanionWindow::set_quack_canvas_tier(self, stage.tier.as_str().into());
                $m::CompanionWindow::set_quack_canvas_template_kind(self, stage.template_kind.as_str().into());
                $m::CompanionWindow::set_quack_canvas_prompt(self, stage.prompt.as_str().into());
                $m::CompanionWindow::set_quack_canvas_story_body(self, stage.story_body.as_str().into());
                $m::CompanionWindow::set_quack_canvas_feedback(self, stage.feedback.as_str().into());
                $m::CompanionWindow::set_quack_canvas_hint_text(self, stage.hint_text.as_str().into());
                $m::CompanionWindow::set_quack_canvas_hint_shown(self, stage.hint_shown);
                $m::CompanionWindow::set_quack_canvas_has_audio(self, stage.has_audio);
                $m::CompanionWindow::set_quack_canvas_audio_quiz(self, stage.audio_quiz);
                $m::CompanionWindow::set_quack_canvas_clue_playing(self, stage.clue_playing);
                $m::CompanionWindow::set_quack_canvas_revealing(self, stage.revealing);
                $m::CompanionWindow::set_quack_canvas_score(self, stage.score);
                $m::CompanionWindow::set_quack_canvas_round_index(self, stage.round_index);
                $m::CompanionWindow::set_quack_canvas_total_rounds(self, stage.total_rounds);
                $m::CompanionWindow::set_quack_canvas_completed(self, stage.completed);
                $m::CompanionWindow::set_quack_canvas_pinned(self, stage.pinned);
                $m::CompanionWindow::set_quack_canvas_rtl(self, stage.rtl);
                $m::CompanionWindow::set_quack_canvas_has_wpe_frame(self, stage.has_wpe_frame);
                $m::CompanionWindow::set_quack_canvas_wpe_frame(self, stage.wpe_frame.clone());
                $m::CompanionWindow::set_quack_canvas_story_illustration(self, stage.story_illustration.clone());
                $m::CompanionWindow::set_quack_canvas_story_scene(self, stage.story_scene.as_str().into());
                let options = if stage.template_kind == "board" { &board.rows } else { &stage.options };
                let rows: Vec<$m::CanvasOptionItem> = options
                    .iter()
                    .enumerate()
                    .map(|(index, o)| $m::CanvasOptionItem {
                        art: stage.option_art.get(index).cloned().unwrap_or_default(),
                        id: o.id.as_str().into(),
                        label: o.label.as_str().into(),
                        sublabel: o.sublabel.as_str().into(),
                        art_key: o.art_key.as_str().into(),
                        scaled: o.scaled,
                        selected: o.selected,
                        state: o.state.as_str().into(),
                    })
                    .collect();
                set_keyed_rows!(
                    $m, self, CanvasOptionItem, rows, get_quack_canvas_options, set_quack_canvas_options, id
                );
            }
            fn on_quack_play_open_pack(&self, f: impl Fn(String) + 'static) { $m::CompanionWindow::on_quack_play_open_pack(self, move |s| f(s.into())) }
            fn on_quack_play_toggle_pin(&self, f: impl Fn(String) + 'static) { $m::CompanionWindow::on_quack_play_toggle_pin(self, move |s| f(s.into())) }
            fn on_quack_canvas_close(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_quack_canvas_close(self, f) }
            fn on_quack_canvas_save_pack(&self, f: impl Fn() + 'static) { $m::CompanionWindow::on_quack_canvas_save_pack(self, f) }
            fn on_quack_canvas_interact(&self, f: impl Fn(String, String) + 'static) { $m::CompanionWindow::on_quack_canvas_interact(self, move |cmd, arg| f(cmd.into(), arg.into())) }
            fn on_quack_canvas_wpe_touch(&self, f: impl Fn(i32, f32, f32) + 'static) { $m::CompanionWindow::on_quack_canvas_wpe_touch(self, f) }
            fn set_quack_auto_presence(&self, v: &QuackAutoPresenceView) {
                $m::CompanionWindow::set_quack_presence_near(self, v.near);
                $m::CompanionWindow::set_quack_presence_zone(self, v.zone.as_str().into());
                $m::CompanionWindow::set_quack_presence_auto_wake(self, v.auto_wake);
                $m::CompanionWindow::set_quack_presence_dark_sleep(self, v.dark_sleep);
                $m::CompanionWindow::set_quack_presence_wave_gestures(self, v.wave_gestures);
                $m::CompanionWindow::set_quack_presence_ultrasonic(self, v.ultrasonic);
                $m::CompanionWindow::set_quack_presence_ultrasonic_pet_pause(self, v.ultrasonic_pet_pause);
                $m::CompanionWindow::set_quack_presence_empty_sleep_secs(self, v.empty_sleep_secs);
                $m::CompanionWindow::set_quack_presence_sensor_status(self, v.sensor_status.as_str().into());
            }
            fn get_quack_presence_near(&self) -> bool {
                $m::CompanionWindow::get_quack_presence_near(self)
            }
            fn set_quack_presence_setup_open(&self, open: bool) {
                $m::CompanionWindow::set_quack_presence_setup_open(self, open)
            }
            fn get_quack_presence_setup_open(&self) -> bool {
                $m::CompanionWindow::get_quack_presence_setup_open(self)
            }
            fn on_quack_presence_open_setup(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_presence_open_setup(self, f)
            }
            fn on_quack_presence_setup_closed(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_presence_setup_closed(self, f)
            }
            fn on_quack_presence_auto_wake_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_presence_auto_wake_changed(self, f)
            }
            fn on_quack_presence_dark_sleep_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_presence_dark_sleep_changed(self, f)
            }
            fn on_quack_presence_wave_gestures_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_presence_wave_gestures_changed(self, f)
            }
            fn on_quack_presence_ultrasonic_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_presence_ultrasonic_changed(self, f)
            }
            fn on_quack_presence_ultrasonic_pet_pause_changed(&self, f: impl Fn(bool) + 'static) {
                $m::CompanionWindow::on_quack_presence_ultrasonic_pet_pause_changed(self, f)
            }
            fn on_quack_presence_empty_sleep_secs_changed(&self, f: impl Fn(i32) + 'static) {
                $m::CompanionWindow::on_quack_presence_empty_sleep_secs_changed(self, f)
            }
            fn set_quack_weather(&self, v: &QuackWeatherView) {
                $m::CompanionWindow::set_quack_weather_ready(self, v.ready);
                $m::CompanionWindow::set_quack_weather_ambient_moment(self, v.ambient_moment);
                $m::CompanionWindow::set_quack_weather_location(self, v.location.as_str().into());
                $m::CompanionWindow::set_quack_weather_condition_kind(self, v.condition_kind.as_str().into());
                $m::CompanionWindow::set_quack_weather_condition_label(self, v.condition_label.as_str().into());
                $m::CompanionWindow::set_quack_weather_is_day(self, v.is_day);
                $m::CompanionWindow::set_quack_weather_temperature(self, v.temperature.as_str().into());
                $m::CompanionWindow::set_quack_weather_high_low(self, v.high_low.as_str().into());
                $m::CompanionWindow::set_quack_weather_summary(self, v.summary.as_str().into());
                $m::CompanionWindow::set_quack_weather_feels_like(self, v.feels_like.as_str().into());
                $m::CompanionWindow::set_quack_weather_humidity(self, v.humidity.as_str().into());
                $m::CompanionWindow::set_quack_weather_wind(self, v.wind.as_str().into());
                $m::CompanionWindow::set_quack_weather_uv_sun(self, v.uv_sun.as_str().into());
                $m::CompanionWindow::set_quack_weather_ambient_hint(self, v.ambient_hint.as_str().into());
                let hours = |values: &[QuackWeatherHourView]| model!(values.iter().map(|h| $m::QuackWeatherHour {
                    time: h.time.as_str().into(),
                    detail: h.detail.as_str().into(),
                    kind: h.kind.as_str().into(),
                    temp: h.temp.as_str().into(),
                    precip: h.precip.as_str().into(),
                }).collect::<Vec<_>>());
                $m::CompanionWindow::set_quack_weather_hourly(self, hours(&v.hourly));
                let readings = v.day_readings.iter().map(|d| $m::WeatherDayReadings {
                    date: d.date.as_str().into(),
                    hours: hours(&d.hours),
                    sunlight: d.sunlight.as_str().into(),
                    wind: d.wind.as_str().into(),
                    uv: d.uv.as_str().into(),
                    feels: d.feels.as_str().into(),
                    cue: d.cue.as_str().into(),
                }).collect::<Vec<_>>();
                $m::CompanionWindow::set_quack_weather_day_readings(self, model!(readings));
                let daily: Vec<$m::QuackWeatherDay> = v
                    .daily
                    .iter()
                    .map(|d| $m::QuackWeatherDay {
                        day: d.day.as_str().into(),
                        condition: d.condition.as_str().into(),
                        rain: d.rain.as_str().into(),
                        date: d.date.as_str().into(),
                        sunlight: d.sunlight.as_str().into(),
                        kind: d.kind.as_str().into(),
                        precip: d.precip.as_str().into(),
                        low: d.low.as_str().into(),
                        high: d.high.as_str().into(),
                        low_frac: d.low_frac,
                        high_frac: d.high_frac,
                        show_current_dot: d.show_current_dot,
                        current_frac: d.current_frac,
                    })
                    .collect();
                $m::CompanionWindow::set_quack_weather_daily(
                    self,
                    ModelRc::from(std::rc::Rc::new(VecModel::from(daily))),
                );
            }
            fn on_quack_weather_engaged(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_weather_engaged(self, f)
            }
            fn on_quack_weather_back(&self, f: impl Fn() + 'static) {
                $m::CompanionWindow::on_quack_weather_back(self, f)
            }
        }
    };
}

/// Parse a formatted timer countdown (`MM:SS` or `H:MM:SS`) into remaining whole seconds.
pub fn parse_timer_left_secs(left: &str) -> Option<u64> {
    let parts: Vec<&str> = left.trim().split(':').collect();
    match parts.as_slice() {
        [mm, ss] => Some(mm.parse::<u64>().ok()? * 60 + ss.parse::<u64>().ok()?),
        [hh, mm, ss] => Some(
            hh.parse::<u64>().ok()? * 3600
                + mm.parse::<u64>().ok()? * 60
                + ss.parse::<u64>().ok()?,
        ),
        _ => None,
    }
}

// Keep the compact clock row and its action on the same running timer. Slint
// indexes Quack timers before core timers, regardless of which model changed.
fn home_timer(core: &[TimerLineView], quack: &[TimerLineView]) -> (i32, bool) {
    quack.iter().chain(core).enumerate()
        .map(|(index, row)| (row.paused, parse_timer_left_secs(&row.left).unwrap_or(u64::MAX), index))
        .min()
        .map_or((0, false), |(paused, secs, index)| (index as i32, !paused && secs <= 10))
}

/// Compute the soonest-first active timer glance label and `<= 60 s` urgency flag across
/// both core `timer_rows` and Quack agent `quack_timer_rows`.
pub fn format_active_timer_glance(
    timer_rows: &[TimerLineView],
    quack_timer_rows: &[TimerLineView],
) -> (String, bool) {
    let mut entries: Vec<(bool, u64, &str, &str)> = timer_rows
        .iter()
        .chain(quack_timer_rows.iter())
        .map(|row| {
            let secs = parse_timer_left_secs(&row.left).unwrap_or(u64::MAX);
            (row.paused, secs, row.name.as_str(), row.left.as_str())
        })
        .collect();
    if entries.is_empty() {
        return (String::new(), false);
    }
    entries.sort_by_key(|(paused, secs, _, _)| (*paused, *secs));
    let (paused, soonest_secs, name, left) = entries[0];
    let text = if entries.len() == 1 {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            left.to_string()
        } else {
            format!("{trimmed} · {left}")
        }
    } else {
        format!("{left} +{}", entries.len() - 1)
    };
    let urgent = !paused && soonest_secs <= 60;
    (text, urgent)
}

/// Collapse line breaks and excess whitespace for the compact 2-line upper voice bar
/// while applying UAX #9 Right-to-Left Isolate wrapping when RTL text is present.
pub(crate) fn format_voice_bar_preview(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    crate::ui::bidi::wrap_rtl_isolate(&collapsed)
}

/// Format multi-line thread or chat copy with per-line UAX #9 RTL isolation while preserving
/// explicit `\n` paragraph breaks.
pub(crate) fn format_thread_text(text: &str) -> String {
    if text.is_empty() || !crate::ui::bidi::contains_rtl(text) {
        return text.to_string();
    }
    if !text.contains('\n') {
        return crate::ui::bidi::wrap_rtl_isolate(text);
    }
    let stripped = text
        .strip_prefix(crate::ui::bidi::RLI)
        .and_then(|s| s.strip_suffix(crate::ui::bidi::PDI))
        .unwrap_or(text);
    stripped
        .split('\n')
        .map(crate::ui::bidi::wrap_rtl_isolate)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Update an existing Slint `VecModel` of chat/dialogue rows incrementally so Slint Flickables
/// keep their scroll viewport and untouched row delegates during streaming updates.
fn sync_chat_row_model<R: Clone + PartialEq + 'static>(vm: &VecModel<R>, rows: Vec<R>) {
    let target_len = rows.len();
    let common = vm.row_count().min(target_len);
    for (i, row) in rows.iter().take(common).enumerate() {
        if vm.row_data(i).as_ref() != Some(row) {
            vm.set_row_data(i, row.clone());
        }
    }
    for row in rows.into_iter().skip(common) {
        vm.push(row);
    }
    while vm.row_count() > target_len {
        let last = vm.row_count() - 1;
        vm.remove(last);
    }
}

impl_screen!(sw);

#[cfg(test)]
mod tests {
    use super::{
        Screen, StageModelOps, TimerLineView, control::ControlTileView,
        format_active_timer_glance, parse_timer_left_secs, renderer, sync_family_stage_model,
    };
    use slint::{Model as _, VecModel};
    use std::cell::RefCell;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct StageTestRow {
        id: &'static str,
        slot: i32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ModelOp {
        Set(usize, &'static str),
        Insert(usize, &'static str),
        Push(&'static str),
        Remove(usize, &'static str),
    }

    struct RecordingStageModel {
        rows: RefCell<Vec<StageTestRow>>,
        ops: RefCell<Vec<ModelOp>>,
    }

    impl RecordingStageModel {
        fn new(initial: &[(&'static str, i32)]) -> Self {
            Self {
                rows: RefCell::new(
                    initial
                        .iter()
                        .map(|&(id, slot)| StageTestRow { id, slot })
                        .collect(),
                ),
                ops: RefCell::new(Vec::new()),
            }
        }

        fn rows(&self) -> Vec<StageTestRow> {
            self.rows.borrow().clone()
        }

        fn ops(&self) -> Vec<ModelOp> {
            self.ops.borrow().clone()
        }
    }

    impl StageModelOps<StageTestRow> for RecordingStageModel {
        fn stage_len(&self) -> usize {
            self.rows.borrow().len()
        }

        fn stage_get(&self, index: usize) -> Option<StageTestRow> {
            self.rows.borrow().get(index).cloned()
        }

        fn stage_set(&self, index: usize, data: StageTestRow) {
            self.ops.borrow_mut().push(ModelOp::Set(index, data.id));
            self.rows.borrow_mut()[index] = data;
        }

        fn stage_insert(&self, index: usize, data: StageTestRow) {
            self.ops.borrow_mut().push(ModelOp::Insert(index, data.id));
            self.rows.borrow_mut().insert(index, data);
        }

        fn stage_push(&self, data: StageTestRow) {
            self.ops.borrow_mut().push(ModelOp::Push(data.id));
            self.rows.borrow_mut().push(data);
        }

        fn stage_remove(&self, index: usize) {
            let removed = self.rows.borrow_mut().remove(index);
            self.ops
                .borrow_mut()
                .push(ModelOp::Remove(index, removed.id));
        }
    }

    fn test_rows(spec: &[(&'static str, i32)]) -> Vec<StageTestRow> {
        spec.iter()
            .map(|&(id, slot)| StageTestRow { id, slot })
            .collect()
    }

    #[test]
    fn stage_sync_arrival_at_front_middle_and_end_only_inserts_newcomer() {
        // Front arrival: surviving rows update in place without removal/re-insertion.
        let front_rec = RecordingStageModel::new(&[("b", 10), ("c", 20)]);
        let front_next = test_rows(&[("a", 5), ("b", 15), ("c", 25)]);
        sync_family_stage_model(&front_rec, front_next.clone(), |r| r.id);
        assert_eq!(front_rec.rows(), front_next);
        assert_eq!(
            front_rec.ops(),
            vec![
                ModelOp::Insert(0, "a"),
                ModelOp::Set(1, "b"),
                ModelOp::Set(2, "c"),
            ]
        );
        let front_vec = VecModel::from(test_rows(&[("b", 10), ("c", 20)]));
        sync_family_stage_model(&front_vec, front_next.clone(), |r| r.id);
        assert_eq!(front_vec.iter().collect::<Vec<_>>(), front_next);

        // Middle arrival.
        let mid_rec = RecordingStageModel::new(&[("a", 10), ("c", 20)]);
        let mid_next = test_rows(&[("a", 12), ("b", 18), ("c", 28)]);
        sync_family_stage_model(&mid_rec, mid_next.clone(), |r| r.id);
        assert_eq!(mid_rec.rows(), mid_next);
        assert_eq!(
            mid_rec.ops(),
            vec![
                ModelOp::Set(0, "a"),
                ModelOp::Insert(1, "b"),
                ModelOp::Set(2, "c"),
            ]
        );
        let mid_vec = VecModel::from(test_rows(&[("a", 10), ("c", 20)]));
        sync_family_stage_model(&mid_vec, mid_next.clone(), |r| r.id);
        assert_eq!(mid_vec.iter().collect::<Vec<_>>(), mid_next);

        // End arrival.
        let end_rec = RecordingStageModel::new(&[("a", 10), ("b", 20)]);
        let end_next = test_rows(&[("a", 8), ("b", 16), ("c", 24)]);
        sync_family_stage_model(&end_rec, end_next.clone(), |r| r.id);
        assert_eq!(end_rec.rows(), end_next);
        assert_eq!(
            end_rec.ops(),
            vec![
                ModelOp::Set(0, "a"),
                ModelOp::Set(1, "b"),
                ModelOp::Insert(2, "c"),
            ]
        );
        let end_vec = VecModel::from(test_rows(&[("a", 10), ("b", 20)]));
        sync_family_stage_model(&end_vec, end_next.clone(), |r| r.id);
        assert_eq!(end_vec.iter().collect::<Vec<_>>(), end_next);
    }

    #[test]
    fn stage_sync_departure_removes_only_vanished_member() {
        let rec = RecordingStageModel::new(&[("a", 10), ("b", 20), ("c", 30)]);
        let next = test_rows(&[("a", 14), ("c", 26)]);
        sync_family_stage_model(&rec, next.clone(), |r| r.id);
        assert_eq!(rec.rows(), next);
        assert_eq!(
            rec.ops(),
            vec![
                ModelOp::Remove(1, "b"),
                ModelOp::Set(0, "a"),
                ModelOp::Set(1, "c"),
            ]
        );

        let vec_model = VecModel::from(test_rows(&[("a", 10), ("b", 20), ("c", 30)]));
        sync_family_stage_model(&vec_model, next.clone(), |r| r.id);
        assert_eq!(vec_model.iter().collect::<Vec<_>>(), next);
    }

    #[test]
    fn stage_sync_depth_swap_updates_in_place() {
        let rec = RecordingStageModel::new(&[("a", 10), ("b", 20), ("c", 30)]);
        let swapped = test_rows(&[("b", 10), ("a", 20), ("c", 30)]);
        sync_family_stage_model(&rec, swapped.clone(), |r| r.id);
        assert_eq!(rec.rows(), swapped);
        assert_eq!(
            rec.ops(),
            vec![
                ModelOp::Set(0, "b"),
                ModelOp::Set(1, "a"),
                ModelOp::Set(2, "c"),
            ]
        );

        let vec_model = VecModel::from(test_rows(&[("a", 10), ("b", 20), ("c", 30)]));
        sync_family_stage_model(&vec_model, swapped.clone(), |r| r.id);
        assert_eq!(vec_model.iter().collect::<Vec<_>>(), swapped);
    }

    #[test]
    fn control_tray_status_refresh_keeps_visible_rows_mounted() {
        let prepared = renderer::prepare_fb(
            renderer::Kind::Headless,
            std::path::Path::new(""),
            0,
        )
        .unwrap();
        let screen = &prepared.screen;
        let mut tiles = [ControlTileView {
            key: "wifi",
            label: "Wi-Fi".into(),
            status: "Connecting".into(),
            on: true,
            enabled: true,
            tappable: false,
        }];
        screen.set_control(true, &tiles, 62, true, "Auto");
        let mounted = screen.get_control_tiles();
        screen.set_control(true, &tiles, 62, true, "Auto");
        assert!(mounted == screen.get_control_tiles());

        tiles[0].status = "Connected".into();
        screen.set_control(true, &tiles, 62, true, "Auto");
        assert!(mounted == screen.get_control_tiles());
        assert_eq!(mounted.row_data(0).unwrap().status.as_str(), "Connected");

        tiles[0].key = "airplay";
        screen.set_control(true, &tiles, 62, true, "Auto");
        assert!(mounted != screen.get_control_tiles());
        assert_eq!(screen.get_control_tiles().row_data(0).unwrap().key.as_str(), "airplay");
    }

    #[test]
    fn active_timer_glance_formats_single_multi_and_urgent_soonest_first() {
        let row = |name: &str, left: &str, paused: bool| TimerLineView {
            id: name.into(),
            name: name.into(),
            detail: String::new(),
            left: left.into(),
            remaining: 0.5,
            paused,
        };
        assert_eq!(format_active_timer_glance(&[], &[]), (String::new(), false));
        let paused = row("Paused", "00:02", true);
        assert_eq!(super::home_timer(&[row("Core", "00:10", false)], &[paused]), (1, true));
        assert_eq!(super::home_timer(&[], &[row("Tea", "00:11", false)]), (0, false));
        assert_eq!(super::home_timer(&[], &[row("Paused", "00:03", true)]), (0, false));
        assert_eq!(parse_timer_left_secs("07:42"), Some(462));
        assert_eq!(parse_timer_left_secs("1:02:03"), Some(3723));
        assert_eq!(
            format_active_timer_glance(&[row("Pasta", "07:42", false)], &[]),
            ("Pasta · 07:42".to_string(), false)
        );
        assert_eq!(
            format_active_timer_glance(
                &[row("Pasta", "07:42", false), row("Tea", "03:10", false)],
                &[row("Eggs", "00:45", false)],
            ),
            ("00:45 +2".to_string(), true)
        );
        assert_eq!(
            format_active_timer_glance(
                &[row("Paused", "00:20", true)],
                &[row("Soup", "05:00", false)],
            ),
            ("05:00 +1".to_string(), false)
        );
    }

    #[test]
    fn voice_bar_and_thread_text_preserve_semantics_and_isolate_rtl() {
        use super::{format_thread_text, format_voice_bar_preview};

        assert_eq!(
            format_voice_bar_preview("Line one\n  line   two\n\tthree"),
            "Line one line two three"
        );
        assert_eq!(
            format_voice_bar_preview("שלום\nYouTube מוכן"),
            "\u{2067}שלום YouTube מוכן\u{2069}"
        );
        assert_eq!(
            format_thread_text("First paragraph.\nSecond paragraph."),
            "First paragraph.\nSecond paragraph."
        );
        assert_eq!(
            format_thread_text("שורה ראשונה\nYouTube מוכן"),
            "\u{2067}שורה ראשונה\u{2069}\n\u{2067}YouTube מוכן\u{2069}"
        );
    }

    #[test]
    fn chat_and_dialogue_models_update_incrementally_and_clear_missing_session() {
        let prepared = renderer::prepare_fb(
            renderer::Kind::Headless,
            std::path::Path::new(""),
            0,
        )
        .unwrap();
        let screen = &prepared.screen;

        Screen::set_dialogue_thread(
            screen,
            &[
                ("user".into(), "מה השעה?".into()),
                ("character".into(), "השעה\nשלוש".into()),
            ],
        );
        let mounted_thread = screen.get_dialogue_thread();
        assert_eq!(mounted_thread.row_count(), 2);
        assert_eq!(
            mounted_thread.row_data(0).unwrap().text.as_str(),
            "\u{2067}מה השעה?\u{2069}"
        );
        assert_eq!(
            mounted_thread.row_data(1).unwrap().text.as_str(),
            "\u{2067}השעה\u{2069}\n\u{2067}שלוש\u{2069}"
        );

        Screen::set_dialogue_thread(
            screen,
            &[
                ("user".into(), "מה השעה?".into()),
                ("character".into(), "השעה\nשלוש וארבעים".into()),
            ],
        );
        assert!(mounted_thread == screen.get_dialogue_thread());

        let rows_with_session_1 = vec![
            ("card".into(), "Weather".into()),
            ("card-meta".into(), "Today · 09:00 · 1 turn".into()),
            ("card-preview".into(), "Sunny".into()),
            ("card-id".into(), "1".into()),
            ("hdr:1".into(), "Today · 09:00 · Quack".into()),
            ("usr:1".into(), "Weather?".into()),
            ("bot:1".into(), "Sunny.".into()),
        ];
        Screen::set_chat(screen, &rows_with_session_1);
        let mounted_chat = screen.get_chat();
        screen.set_chat_open_session_id("1".into());
        screen.set_chat_open_session_title("Weather".into());
        screen.set_chat_open_session_meta("Today · 09:00 · 1 turn".into());

        // Refreshing the same session syncs updated meta without discarding VecModel.
        let mut updated_session_1 = rows_with_session_1.clone();
        updated_session_1[1].1 = "Today · 09:00 · 2 turns".into();
        Screen::set_chat(screen, &updated_session_1);
        assert!(mounted_chat == screen.get_chat());
        assert_eq!(screen.get_chat_open_session_id().as_str(), "1");
        assert_eq!(
            screen.get_chat_open_session_meta().as_str(),
            "Today · 09:00 · 2 turns"
        );

        // Removing the open session clears open session state cleanly instead of stranding an empty view.
        Screen::set_chat(
            screen,
            &[
                ("card".into(), "Timers".into()),
                ("card-meta".into(), "Today · 10:00 · 1 turn".into()),
                ("card-preview".into(), "Done".into()),
                ("card-id".into(), "2".into()),
            ],
        );
        assert_eq!(screen.get_chat_open_session_id().as_str(), "");
        assert_eq!(screen.get_chat_open_session_title().as_str(), "");
        assert_eq!(screen.get_chat_open_session_meta().as_str(), "");
    }

    #[test]
    fn youtube_audio_only_captions_and_scrubber_markers_sync_cleanly() {
        let prepared = renderer::prepare_fb(
            renderer::Kind::Headless,
            std::path::Path::new(""),
            0,
        )
        .unwrap();
        let screen = &prepared.screen;

        Screen::set_youtube_audio_only(screen, true);
        assert!(screen.get_youtube_audio_only());

        assert_eq!(Screen::get_youtube_tv_code(screen), "");
        Screen::set_youtube_tv_code(screen, "123 456 789 012");
        assert_eq!(Screen::get_youtube_tv_code(screen), "123 456 789 012");
        Screen::set_youtube_tv_code(screen, "");
        assert_eq!(Screen::get_youtube_tv_code(screen), "");

        Screen::set_youtube_kids_blocked(screen, true, "daily_limit");
        assert!(screen.get_youtube_kids_blocked());
        assert_eq!(screen.get_youtube_kids_block_reason().as_str(), "daily_limit");

        Screen::set_youtube_captions(screen, true, "שלום YouTube");
        assert!(screen.get_youtube_captions_enabled());
        assert_eq!(
            screen.get_youtube_caption_text().as_str(),
            "\u{2067}שלום YouTube\u{2069}"
        );

        Screen::set_youtube_scrubber_markers(
            screen,
            &[0.25, 1.5, f32::NAN],
            &[(0.1, 0.2), (0.8, 0.7), (f32::NAN, 0.5)],
        );
        let ratios = screen.get_youtube_chapter_ratios();
        assert_eq!(ratios.row_count(), 2);
        assert!((ratios.row_data(0).unwrap() - 0.25).abs() < 1e-5);
        assert!((ratios.row_data(1).unwrap() - 1.0).abs() < 1e-5);

        let bands = screen.get_youtube_sponsor_bands();
        assert_eq!(bands.row_count(), 1);
        assert!((bands.row_data(0).unwrap().start - 0.1).abs() < 1e-5);
        assert!((bands.row_data(0).unwrap().end - 0.2).abs() < 1e-5);

        // Identical markers keep existing VecModels mounted without redundant redraw churn.
        Screen::set_youtube_scrubber_markers(screen, &[0.25, 1.0], &[(0.1, 0.2)]);
        assert!(ratios == screen.get_youtube_chapter_ratios());
        assert!(bands == screen.get_youtube_sponsor_bands());

        let audio_toggles = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let audio_toggles_cb = audio_toggles.clone();
        Screen::on_youtube_toggle_audio_only(screen, move || {
            audio_toggles_cb.set(audio_toggles_cb.get() + 1);
        });
        let caption_toggles = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let caption_toggles_cb = caption_toggles.clone();
        Screen::on_youtube_toggle_captions(screen, move || {
            caption_toggles_cb.set(caption_toggles_cb.get() + 1);
        });
        screen.invoke_youtube_toggle_audio_only();
        screen.invoke_youtube_toggle_captions();
        assert_eq!(audio_toggles.get(), 1);
        assert_eq!(caption_toggles.get(), 1);

        #[cfg(feature = "qa")]
        {
            let snap = Screen::qa_snapshot(screen);
            assert_eq!(snap["youtube_audio_only"], serde_json::json!(true));
            assert_eq!(snap["youtube_kids_blocked"], serde_json::json!(true));
            assert_eq!(snap["youtube_kids_block_reason"], serde_json::json!("daily_limit"));
            assert_eq!(snap["youtube_captions_enabled"], serde_json::json!(true));
            assert_eq!(snap["youtube_chapter_count"], serde_json::json!(2));
            assert_eq!(snap["youtube_sponsor_band_count"], serde_json::json!(1));
        }
    }

    #[test]
    fn screen_options_follow_visible_rows_and_overlay_priority() {
        let w = renderer::prepare_fb(renderer::Kind::Headless, std::path::Path::new(""), 0)
            .unwrap()
            .screen;
        w.set_still(true);
        w.set_page("youtube".into());
        let videos = (0..8)
            .map(|i| super::YouTubeVideoView {
                id: format!("video{i}"),
                title: format!("Title {i}"),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        Screen::set_youtube_browse(&w, &videos, "Music");
        assert_eq!(
            w.get_screen_options(),
            ["Title 0", "Title 1", "Title 2", "Title 3"]
        );
        Screen::set_youtube_kids_blocked(&w, true, "daily_limit");
        assert!(w.get_screen_options().is_empty());
        Screen::set_youtube_kids_blocked(&w, false, "");
        w.set_page("timers".into());
        w.set_canvas_stage(&super::CanvasStageView {
            active: true,
            ..Default::default()
        });
        assert_eq!(Screen::get_screen_overlay(&w), "canvas");
        w.set_dialog("new-timer".into());
        assert_eq!(Screen::get_screen_overlay(&w), "confirmation");
        Screen::set_state(&w, "ringing");
        assert_eq!(Screen::get_screen_overlay(&w), "timer_ringing");
        Screen::set_state(&w, "home");
        assert_eq!(Screen::get_screen_overlay(&w), "canvas");
        w.set_page("apps".into());
        assert!(w.get_screen_options().is_empty());
        w.set_canvas_stage(&Default::default());
        assert!(w.get_screen_options().contains(&"YouTube".to_string()));
        w.set_quack_companion_open(true);
        assert_eq!(Screen::get_screen_overlay(&w), "companion");
        assert!(w.get_screen_options().is_empty());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wpe_touch_follows_canvas_when_the_voice_bar_pushes_it_down() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{LogicalPosition, LogicalSize};
        use std::rc::Rc;

        let w = renderer::prepare_fb(renderer::Kind::Headless, std::path::Path::new(""), 0)
            .unwrap()
            .screen;
        w.set_still(true);
        let taps = Rc::new(RefCell::new(Vec::new()));
        let received = taps.clone();
        Screen::on_quack_canvas_wpe_touch(&w, move |kind, x, y| {
            if kind == 0 {
                received.borrow_mut().push((x, y));
            }
        });
        w.set_canvas_stage(&super::CanvasStageView {
            active: true,
            template_kind: "board".into(),
            has_wpe_frame: true,
            ..Default::default()
        });
        Screen::set_state(&w, "listening");
        for (width, height) in [(1280., 800.), (800., 1280.)] {
            w.window().set_size(LogicalSize::new(width, height));
            let inset = w.get_qa_top_push_inset();
            assert!(inset > 0.);
            let position = LogicalPosition::new(width / 2., (height + inset) / 2.);
            let button = PointerEventButton::Left;
            w.window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            w.window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
            let taps = taps.take();
            assert_eq!(taps.len(), 1);
            assert!((taps[0].0 - width / 2.).abs() < 0.5);
            assert!(
                (taps[0].1 - height / 2.).abs() < 0.5,
                "{height}, {inset}, {taps:?}"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn board_controls_work_in_both_orientations() {
        use super::{BoardView, CanvasOptionItemView, CanvasStageView};
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{LogicalPosition, LogicalSize};
        use std::rc::Rc;

        let w = renderer::prepare_fb(renderer::Kind::Headless, std::path::Path::new(""), 0)
            .unwrap()
            .screen;
        w.set_still(true);
        let commands = Rc::new(RefCell::new(Vec::new()));
        let received = commands.clone();
        Screen::on_quack_canvas_interact(&w, move |cmd, value| {
            received.borrow_mut().push((cmd, value));
        });
        let touch = |label: &str| {
            let (tree, _) = w.qa_ui_tree();
            let bounds = &tree["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|el| el["label"] == label && el["role"] == "Button")
                .unwrap_or_else(|| panic!("missing board control {label}"))["bounds"];
            let [x, y, width, height]: [f32; 4] = serde_json::from_value(bounds.clone()).unwrap();
            assert!(width >= 56. && height >= 56., "{label} too small {bounds}");
            let position = LogicalPosition::new(x + width / 2., y + height / 2.);
            let button = PointerEventButton::Left;
            w.window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            w.window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            w.window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let tap = |label: &str, cmd: &str, arg: &str| {
            touch(label);
            assert_eq!(
                commands.take(),
                [(cmd.to_string(), arg.to_string())],
                "{label}"
            );
        };
        for (width, height) in [(1280., 800.), (800., 1280.)] {
            w.window().set_size(LogicalSize::new(width, height));
            let mut stage = CanvasStageView {
                active: true,
                template_kind: "board".into(),
                title: "Morning".into(),
                prompt: "Mix".into(),
                story_body: "Stir until combined.".into(),
                round_index: 1,
                total_rounds: 3,
                board: BoardView {
                    rows: (1..=7)
                        .map(|i| CanvasOptionItemView {
                            id: format!("row{i}"),
                            label: format!("Item {i}"),
                            sublabel: format!("{i} g"),
                            state: "check".into(),
                            ..Default::default()
                        })
                        .collect(),
                    section: "Ingredients".into(),
                    timer: "Start 2:00".into(),
                    units: "g / ml".into(),
                    scale: "1×".into(),
                    ..Default::default()
                },
                ..Default::default()
            };
            w.set_canvas_stage(&stage);
            tap("Item 1", "check", "row1");
            tap("Item 7", "check", "row7");
            tap("Use g / ml", "units", "");
            tap("1×", "scale", "");
            tap("Start 2:00", "start_timer", "");
            tap("Previous", "prev_step", "");
            tap("Next step", "next_step", "");
            tap("Stay on", "stay_on", "true");
            stage.board.stay_on = true;
            stage.board.timer = "Pause".into();
            stage.board.timer_command = "pause_timer".into();
            w.set_canvas_stage(&stage);
            assert!(w.canvas_stay_on());
            tap("Pause", "pause_timer", "");
            Screen::set_quack_timer_rows(
                &w,
                &[TimerLineView {
                    id: "t".into(),
                    name: "Break".into(),
                    left: "02:00".into(),
                    remaining: 1.,
                    paused: false,
                    detail: String::new(),
                }],
            );
            for web in [false, true] {
                stage.has_wpe_frame = web;
                w.set_canvas_stage(&stage);
                assert!(w.get_qa_timer_glance_visible());
                touch("Timers: 02:00");
                assert_eq!(w.get_screen_overlay(), "controls");
                w.set_control_open(false);
                assert_eq!(w.get_screen_overlay(), "canvas");
            }
            stage.has_wpe_frame = false;
            w.set_canvas_stage(&stage);
            tap("Stay on", "stay_on", "false");
            Screen::set_quack_timer_rows(&w, &[]);
            stage.board.parked = true;
            w.set_canvas_stage(&stage);
            assert!(!w.canvas_stay_on());
            tap("Resume", "resume", "");
        }
    }

    #[test]
    fn idle_projection_setters_do_not_dirty_window_redraw() {
        use super::{QuackSettingsView, WakeEnrollView, WakeWordItemView, WakeWordsPageView};

        let prepared = renderer::prepare_fb(
            renderer::Kind::Headless,
            std::path::Path::new(""),
            0,
        )
        .unwrap();
        let fb_window = prepared.fb_window().expect("headless fb window");
        let screen = &prepared.screen;
        Screen::set_state(screen, "home");
        Screen::set_page(screen, "home");
        Screen::set_still(screen, false);

        let wake_page = WakeWordsPageView {
            items: vec![WakeWordItemView {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                subtitle: "Built-in".into(),
                active: true,
                user_recorded: false,
                can_add_voice: false,
                read_only: true,
            }],
            active_count: 1,
            ..Default::default()
        };
        let settings = QuackSettingsView {
            clock_face: "minimal".into(),
            apps_layout: "grid".into(),
            speech_pace: "Normal".into(),
            volume: 45,
            brightness: 60,
            focus_mode: quack_agent::state::FocusMode::Off,
            focus_subtitle: String::new(),
            wake_word_label: "Hey Quack".into(),
            wake_word_subtitle: "1 of 4 active".into(),
            wake_word_switchable: true,
            orientation_mode: quack_agent::state::OrientationMode::Auto,
            orientation_sensor_available: true,
            ha_status: "Connected".into(),
            calendar_status: "Linked".into(),
            airplay_status: "HLS ready".into(),
            api_usage_summary: "$0.00".into(),
            api_usage_has_budget: false,
            api_usage_budget_progress: 0.0,
            api_usage_over_budget: false,
            revision: 1,
            can_undo: false,
        };
        let privacy = crate::camera_ui::CameraUiState {
            hardware_present: true,
            shutter_closed: false,
            allow_camera: false,
            streaming_active: false,
            status_label: "Off".into(),
            toast_message: None,
        };
        let project_idle = || {
            Screen::set_wake_words_page(screen, &wake_page);
            Screen::set_wake_enroll(screen, &WakeEnrollView::default());
            Screen::set_quack_settings(screen, &settings);
            Screen::set_jobs(screen, &[]);
            Screen::set_cards(screen, &[]);
            Screen::set_quack_timer_rows(screen, &[]);
            Screen::set_youtube_playback(
                screen,
                false,
                slint::Image::default(),
                "",
                "",
                "0:00",
                "",
                0.0,
                false,
            );
            Screen::clear_sounds_fullbleed(screen);
            Screen::set_calendar_glance_typed(screen, false, "calendar", "", "");
            Screen::set_camera_privacy(screen, &privacy);
            Screen::set_music_lyrics_available(screen, false);
            Screen::set_music_lyrics_plain(screen, false, "");
            Screen::set_music_lyrics(screen, "", "", "", "");
        };

        // First projection establishes idle state and consumes initial redraw.
        project_idle();
        slint::platform::update_timers_and_animations();
        let _ = fb_window.draw_if_needed(|_| {});
        let _ = fb_window.draw_if_needed(|_| {});
        let jobs_model = screen.get_jobs();
        let wake_model = screen.get_wake_words_list();

        // Second identical idle projection must NOT replace models or request a redraw.
        project_idle();
        assert!(
            jobs_model == screen.get_jobs(),
            "set_jobs must keep existing ModelRc mounted when rows are unchanged"
        );
        assert!(
            wake_model == screen.get_wake_words_list(),
            "set_wake_words_page must keep existing ModelRc mounted when items are unchanged"
        );
        assert!(
            !fb_window.draw_if_needed(|_| {}),
            "identical idle projection must not dirty window or trigger GPU redraw"
        );
        assert!(
            !screen.window().has_active_animations(),
            "idle home screen must not keep Slint animations running continuously"
        );
    }
}
